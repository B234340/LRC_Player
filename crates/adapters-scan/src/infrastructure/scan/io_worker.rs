use lrc_player_domain::services::compute_partial_hash;
use lrc_player_adapters_lyrics::infrastructure::lyrics::Lyrics;
use lrc_player_adapters_persistence::persistence::{FileStamp, MetaCache, ScanSync, ScanWrite};
use crate::infrastructure::scan::file_scanner::FileScanner;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, StandardTagKey, Tag};
use symphonia::core::probe::Hint;
use symphonia::default::get_probe;
use tokio::sync::{broadcast, mpsc, oneshot, Mutex};

/// Progress updates are sent at most this often (plus once at the end).
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// The DB thread commits its pending rows in one transaction once this many have arrived...
const COMMIT_ROWS: usize = 512;
/// ...or this long after the first of them, so the library fills in while a scan runs.
const COMMIT_AFTER: Duration = Duration::from_secs(1);
/// Queued DB commands (one per track) before a scan job waits for the DB thread.
const DB_QUEUE: usize = 1024;
/// Threads reading audio files (hash + tags). More only add seeks on a spinning disk; on an
/// SSD the tag probe is CPU-bound and four already hide most of the I/O latency.
const MAX_READERS: usize = 4;

type AudioTagMeta = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

#[derive(Clone, Debug, Default)]
pub struct ScanOptions {
    pub fast: bool,
    pub excludes: Vec<std::path::PathBuf>,
    /// The scanned paths are the whole library: when the scan completes, remove every
    /// track and lyrics file outside them (folders removed from the library). Without it
    /// only files missing under the scanned paths are removed.
    pub prune_outside_roots: bool,
}

#[derive(Clone, Debug)]
pub struct ScanHandle {
    pub id: u64,
}

/// Cumulative counts for one scan job. The progress channel closes when the job has
/// finished (or was cancelled) and everything it found has been committed to the database.
#[derive(Clone, Debug, Default)]
pub struct Progress {
    /// Supported files (audio + lyrics) found so far.
    pub scanned: u64,
    /// Files read successfully (hashed / parsed).
    pub parsed: u64,
    /// Audio tracks and lyrics files written to the database.
    pub registered: u64,
    /// Library rows added, updated, removed or hidden (0 = the library did not change;
    /// unchanged files are skipped without being rewritten).
    pub changed: u64,
}

enum WorkerCommand {
    Start {
        id: u64,
        paths: Vec<PathBuf>,
        options: ScanOptions,
    },
    Cancel {
        id: u64,
    },
}

enum DBCommand {
    /// Rows to write (one track or one lyrics file); committed in batches.
    Write(Vec<ScanWrite>),
    /// Commit what is pending now.
    Checkpoint,
    /// Commit everything pending, then acknowledge.
    Flush(oneshot::Sender<()>),
}

/// Handle to control the IO worker. Cloneable.
#[derive(Clone)]
pub struct IoWorkerHandle {
    cmd_tx: mpsc::Sender<WorkerCommand>,
    progress_senders: ProgressSenders,
    db_tx: crossbeam_channel::Sender<DBCommand>,
    _inner: Arc<Mutex<()>>, // placeholder for possible shared state
}

/// The tags the library stores for a track. The first non-empty value of each wins.
#[derive(Default, Debug, PartialEq, Eq)]
struct TagSet {
    title: Option<String>,
    artist: Option<String>,
    album_artist: Option<String>,
    composer: Option<String>,
    album: Option<String>,
}

impl TagSet {
    /// Maps tags by symphonia's standard key (set for ID3 frames, MP4 atoms, Vorbis comments
    /// and RIFF INFO alike), falling back to the plain key name for unmapped ones.
    fn add(&mut self, tags: &[Tag]) {
        for tag in tags {
            let value = tag.value.to_string();
            let value = value.trim_matches(|c: char| c == '\0' || c.is_whitespace());
            if value.is_empty() {
                continue;
            }
            let slot = match tag.std_key {
                Some(StandardTagKey::TrackTitle) => &mut self.title,
                Some(StandardTagKey::Artist) | Some(StandardTagKey::Performer) => &mut self.artist,
                Some(StandardTagKey::AlbumArtist) => &mut self.album_artist,
                Some(StandardTagKey::Composer) => &mut self.composer,
                Some(StandardTagKey::Album) => &mut self.album,
                _ => match tag.key.to_lowercase().as_str() {
                    "title" | "tracktitle" | "track title" | "tit2" => &mut self.title,
                    "artist" | "performer" | "tpe1" => &mut self.artist,
                    "album artist" | "albumartist" | "tpe2" => &mut self.album_artist,
                    "composer" | "tcom" => &mut self.composer,
                    "album" | "album title" | "talb" => &mut self.album,
                    _ => continue,
                },
            };
            slot.get_or_insert_with(|| value.to_string());
        }
    }
}

/// Tags of `path`, or none when the file cannot be read. symphonia panics on some malformed
/// files; that must cost one file its tags, not the whole scan (a panic in the job would
/// leave the scan "running" forever).
fn extract_audio_tags(path: &Path) -> AudioTagMeta {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| extract_audio_tags_unguarded(path)))
        .unwrap_or_else(|_| {
            log_warn(&format!("reading the tags of {} panicked; skipped", path.display()));
            (None, None, None, None, None)
        })
}

fn extract_audio_tags_unguarded(path: &Path) -> AudioTagMeta {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return (None, None, None, None, None),
    };

    // Symphonia probe search has a hard 1 MiB limit. Large ID3v2 headers can exceed it,
    // causing noisy "reached probe limit" logs for valid files. Skip probing in that case.
    let mut header = [0_u8; 10];
    if file.read_exact(&mut header).is_ok() && &header[0..3] == b"ID3" {
        let id3_size = ((header[6] as u32 & 0x7F) << 21)
            | ((header[7] as u32 & 0x7F) << 14)
            | ((header[8] as u32 & 0x7F) << 7)
            | (header[9] as u32 & 0x7F);
        let total_id3_bytes = 10_u32.saturating_add(id3_size);
        if total_id3_bytes > 1_048_576 {
            return (None, None, None, None, None);
        }
    }
    // Same handle, back to the start (no second open).
    if file.seek(SeekFrom::Start(0)).is_err() {
        return (None, None, None, None, None);
    }

    // The extension lets the probe try the right format first; only tags are read, so no
    // seek index or gapless information is built.
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let format_opts = FormatOptions { prebuild_seek_index: false, enable_gapless: false, ..Default::default() };
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut probe = match get_probe().format(&hint, mss, &format_opts, &MetadataOptions::default()) {
        Ok(p) => p,
        Err(_) => return (None, None, None, None, None),
    };

    // ID3v2 (MP3, and any file with a leading tag) is read by the probe before the
    // container; Vorbis comments, MP4 atoms and RIFF INFO live in the container. Take the
    // probe's tags first, then fill the gaps from the container.
    let mut tags = TagSet::default();
    if let Some(mut metadata) = probe.metadata.get() {
        if let Some(revision) = metadata.skip_to_latest() {
            tags.add(revision.tags());
        }
    }
    if let Some(revision) = probe.format.metadata().current() {
        tags.add(revision.tags());
    }
    let TagSet { title, artist, mut album_artist, composer, album } = tags;

    if album_artist.is_none() {
        album_artist = artist.clone();
    }

    (title, artist, album_artist, composer, album)
}

impl IoWorkerHandle {
    pub async fn start_scan(
        &self,
        paths: Vec<PathBuf>,
        options: ScanOptions,
    ) -> Result<ScanHandle> {
        let id = rand::random::<u64>();
        let (progress_tx, _progress_rx) = broadcast::channel(32);
        lock(&self.progress_senders).insert(id, progress_tx);

        let cmd = WorkerCommand::Start { id, paths, options };
        self.cmd_tx
            .send(cmd)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        Ok(ScanHandle { id })
    }

    pub async fn cancel(&self, handle: &ScanHandle) -> Result<()> {
        let cmd = WorkerCommand::Cancel { id: handle.id };
        self.cmd_tx
            .send(cmd)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        Ok(())
    }

    pub fn subscribe(&self, handle: &ScanHandle) -> broadcast::Receiver<Progress> {
        if let Some(sender) = lock(&self.progress_senders).get(&handle.id) {
            sender.subscribe()
        } else {
            // The job already finished: hand out a closed channel holding one empty update,
            // so the subscriber sees the end of the scan right away.
            let (tx, rx) = broadcast::channel(1);
            let _ = tx.send(Progress::default());
            rx
        }
    }

    pub async fn checkpoint_now(&self) -> Result<()> {
        // The queue is bounded; never block the async runtime on it.
        let tx = self.db_tx.clone();
        tokio::task::spawn_blocking(move || tx.send(DBCommand::Checkpoint))
            .await?
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        Ok(())
    }
}

pub fn spawn_io_worker(db_path: Option<std::path::PathBuf>) -> IoWorkerHandle {
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<WorkerCommand>(64);

    // DB command channel
    let (db_tx, db_rx) = crossbeam_channel::bounded::<DBCommand>(DB_QUEUE);

    // Progress sender map
    let progress_senders: ProgressSenders = Arc::new(StdMutex::new(HashMap::new()));

    // Active job cancellation senders
    let active_jobs: ActiveJobs = Arc::new(StdMutex::new(HashMap::new()));
    let job_db_path = db_path.clone();

    // DB thread: SQLite calls block, so they get their own OS thread instead of a runtime
    // worker. It exits when every sender is gone.
    let spawned = std::thread::Builder::new()
        .name("scan-db".into())
        .spawn(move || run_db_thread(db_path, db_rx));
    if let Err(err) = spawned {
        log_warn(&format!("cannot start the scan database thread: {err}"));
    }

    let jobs = active_jobs.clone();
    let progress_senders_clone = progress_senders.clone();
    let db_tx_clone = db_tx.clone();
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                WorkerCommand::Start { id, paths, options } => {
                    let (cancel_tx, cancel_rx) = oneshot::channel();
                    lock(&jobs).insert(id, cancel_tx);
                    let sender = lock(&progress_senders_clone)
                        .get(&id)
                        .cloned()
                        .unwrap_or_else(|| broadcast::channel(1).0);
                    let job = ScanJob {
                        id,
                        paths,
                        excludes: options.excludes,
                        prune_outside_roots: options.prune_outside_roots,
                        known_audio: HashMap::new(),
                        known_lyrics: HashMap::new(),
                        cancel_rx,
                        cancelled: false,
                        sender,
                        db_tx: db_tx_clone.clone(),
                        db_path: job_db_path.clone(),
                        progress_senders: progress_senders_clone.clone(),
                        jobs: jobs.clone(),
                    };
                    // The job is blocking file I/O from start to end; keep it off the runtime.
                    tokio::task::spawn_blocking(move || job.run());
                }
                WorkerCommand::Cancel { id } => {
                    if let Some(tx) = lock(&jobs).remove(&id) {
                        let _ = tx.send(());
                    }
                }
            }
        }
    });

    IoWorkerHandle {
        cmd_tx,
        progress_senders,
        db_tx,
        _inner: Arc::new(Mutex::new(())),
    }
}



type ProgressSenders = Arc<StdMutex<HashMap<u64, broadcast::Sender<Progress>>>>;
type ActiveJobs = Arc<StdMutex<HashMap<u64, oneshot::Sender<()>>>>;

fn lock<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Opens the library database, retrying a few times: another connection may hold a lock
/// while it creates the schema.
fn open_db_with_retry(path: &Path) -> Option<MetaCache> {
    let mut last_err = None;
    for attempt in 0..10u64 {
        match MetaCache::new(path) {
            Ok(db) => return Some(db),
            Err(err) => last_err = Some(err),
        }
        std::thread::sleep(Duration::from_millis(50 * (attempt + 1)));
    }
    if let Some(err) = last_err {
        log_warn(&format!("cannot open the library database {}: {err:#}", path.display()));
    }
    None
}

/// The DB thread: collects scan rows and commits them in batches of [`COMMIT_ROWS`] (or
/// [`COMMIT_AFTER`] after the first pending row), each batch one transaction.
fn run_db_thread(db_path: Option<PathBuf>, rx: crossbeam_channel::Receiver<DBCommand>) {
    // Without a database every write is dropped, so a failure to open is retried and
    // reported instead of silently losing the whole scan.
    let meta = match db_path {
        Some(p) => open_db_with_retry(&p),
        None => MetaCache::new(":memory:").ok(),
    };
    // Rows a previous version left in the staging tables (it crashed mid-scan).
    if let Some(m) = meta.as_ref() {
        if let Err(err) = m.checkpoint() {
            log_warn(&format!("moving staged scan rows failed: {err:#}"));
        }
    }
    let mut pending: Vec<ScanWrite> = Vec::with_capacity(COMMIT_ROWS * 4);
    let mut first_pending: Option<Instant> = None;
    let commit = |pending: &mut Vec<ScanWrite>, first: &mut Option<Instant>| {
        *first = None;
        if let Some(m) = meta.as_ref() {
            if let Err(err) = m.apply_scan_batch(pending) {
                log_warn(&format!("writing {} scan rows failed: {err:#}", pending.len()));
            }
        }
        pending.clear();
    };
    loop {
        let cmd = match first_pending {
            Some(t) => match rx.recv_timeout(COMMIT_AFTER.saturating_sub(t.elapsed())) {
                Ok(cmd) => cmd,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    commit(&mut pending, &mut first_pending);
                    continue;
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            },
            None => match rx.recv() {
                Ok(cmd) => cmd,
                Err(_) => break,
            },
        };
        match cmd {
            DBCommand::Write(rows) => {
                pending.extend(rows);
                first_pending.get_or_insert_with(Instant::now);
                if pending.len() >= COMMIT_ROWS {
                    commit(&mut pending, &mut first_pending);
                }
            }
            DBCommand::Checkpoint => commit(&mut pending, &mut first_pending),
            DBCommand::Flush(ack) => {
                commit(&mut pending, &mut first_pending);
                let _ = ack.send(());
            }
        }
    }
    commit(&mut pending, &mut first_pending);
}

fn log_warn(msg: &str) {
    eprintln!("[scan] {msg}");
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn size_and_mtime(path: &Path) -> Option<(i64, i64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    Some((meta.len() as i64, mtime))
}

/// Key matching a lyrics file to its track: file stem and parent folder name.
type StemKey = (String, String);

fn stem_of(path: &Path) -> String {
    path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string()
}

fn stem_key(path: &Path) -> StemKey {
    let parent = path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("");
    (stem_of(path), parent.to_string())
}

/// Every track in the library, to find the one a lyrics file belongs to. Built once per scan
/// instead of walking all locations for each lyrics file.
#[derive(Default)]
struct TrackIndex {
    /// Same folder, same file stem (`Album/01 Song.flac` + `Album/01 Song.lrc`).
    same_folder: HashMap<(PathBuf, String), String>,
    /// Same stem in a folder of the same *name* (a separate lyrics tree that mirrors the
    /// music tree). First location wins, as in
    /// `MetaCache::find_track_content_id_by_file_stem_and_parent`.
    mirrored_folder: HashMap<StemKey, String>,
}

impl TrackIndex {
    fn load(db: &MetaCache) -> Self {
        let mut index = Self::default();
        let Ok(mut stmt) = db.connection().prepare(
            "SELECT l.content_id, l.path FROM locations l JOIN tracks t ON t.content_id = l.content_id ORDER BY l.id",
        ) else {
            return index;
        };
        let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) else {
            return index;
        };
        for (content_id, path) in rows.flatten() {
            let path = Path::new(&path);
            if let Some(dir) = path.parent() {
                index.same_folder.entry((dir.to_path_buf(), stem_of(path))).or_insert_with(|| content_id.clone());
            }
            index.mirrored_folder.entry(stem_key(path)).or_insert(content_id);
        }
        index
    }

    /// The track a lyrics file belongs to. A track right next to the file wins: matching by
    /// folder name alone would attach `Album/CD1/01 Song.lrc` to the same-named track of
    /// `Album (Remaster)/CD1/` whenever that one was registered first, with lyrics timed for
    /// different audio.
    fn find(&self, file: &Path) -> Option<String> {
        if let Some(dir) = file.parent() {
            if let Some(id) = self.same_folder.get(&(dir.to_path_buf(), stem_of(file))) {
                return Some(id.clone());
            }
        }
        self.mirrored_folder.get(&stem_key(file)).cloned()
    }
}

/// What reading one audio file found (on a reader thread).
enum AudioRead {
    /// Gone or not statable: not counted.
    Missing,
    /// Size and mtime match the library: nothing to write.
    Unchanged,
    /// Could not be hashed: only its file record is written.
    Unreadable(Vec<ScanWrite>),
    /// Read: the rows of the track.
    Read(Vec<ScanWrite>),
}

/// Stat, hash and tags of one audio file. Pure apart from reading the file, so files are read
/// in parallel.
fn read_audio(file: &Path, known: &HashMap<String, FileStamp>) -> AudioRead {
    let Some((size, mtime)) = size_and_mtime(file) else { return AudioRead::Missing };
    let path = file.to_string_lossy().into_owned();
    if known.get(&path) == Some(&(size, mtime)) {
        return AudioRead::Unchanged;
    }
    let now = unix_now();
    let stable_key = compute_partial_hash(file, 16).ok();
    let file_row = ScanWrite::File {
        path: path.clone(),
        norm_path: path.clone(),
        size,
        mtime,
        stable_key: stable_key.clone(),
        parsed_at: now,
    };
    let Some(partial) = stable_key else { return AudioRead::Unreadable(vec![file_row]) };
    let (title, artist, album_artist, composer, album) = extract_audio_tags(file);
    AudioRead::Read(vec![
        file_row,
        ScanWrite::Track { content_id: path.clone(), title, artist, album_artist, composer, album, created_at: now },
        ScanWrite::Location { content_id: path.clone(), path: path.clone(), size, mtime, last_seen: now },
        ScanWrite::Hash { content_id: path, algo: "blake3-partial".to_string(), partial_hash: Some(partial), computed_at: now },
    ])
}

/// One scan job, run on a blocking thread.
struct ScanJob {
    id: u64,
    paths: Vec<PathBuf>,
    excludes: Vec<PathBuf>,
    prune_outside_roots: bool,
    /// Size + mtime of the files already in the library; matching files are not re-read.
    known_audio: HashMap<String, FileStamp>,
    /// Lyrics: stamp and whether the file is associated with a track.
    known_lyrics: HashMap<String, (FileStamp, bool)>,
    cancel_rx: oneshot::Receiver<()>,
    cancelled: bool,
    sender: broadcast::Sender<Progress>,
    db_tx: crossbeam_channel::Sender<DBCommand>,
    db_path: Option<PathBuf>,
    progress_senders: ProgressSenders,
    jobs: ActiveJobs,
}

impl ScanJob {
    fn is_cancelled(&mut self) -> bool {
        if !self.cancelled && matches!(self.cancel_rx.try_recv(), Ok(())) {
            self.cancelled = true;
        }
        self.cancelled
    }

    fn db(&self, rows: Vec<ScanWrite>) {
        let _ = self.db_tx.send(DBCommand::Write(rows));
    }

    /// Commits everything staged so far and waits until the DB worker has done it.
    fn flush(&self) {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.db_tx.send(DBCommand::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.blocking_recv();
        }
    }

    fn run(mut self) {
        let scanner = FileScanner::new();
        let mut counts = Progress::default();
        let mut last_emit: Option<Instant> = None;
        let emit = |counts: &Progress, last: &mut Option<Instant>, sender: &broadcast::Sender<Progress>, force: bool| {
            if force || last.is_none_or(|t| t.elapsed() >= PROGRESS_INTERVAL) {
                let _ = sender.send(counts.clone());
                *last = Some(Instant::now());
            }
        };

        // One connection for the job's reads and the final sync (the DB thread has its own
        // for the writes).
        let db = self.db_path.as_ref().and_then(|p| match MetaCache::new(p) {
            Ok(db) => Some(db),
            Err(err) => {
                log_warn(&format!("cannot open the library database: {err:#}"));
                None
            }
        });
        if let Some(db) = db.as_ref() {
            self.known_audio = db.known_audio_stamps().unwrap_or_default();
            self.known_lyrics = db.known_lyrics_stamps().unwrap_or_default();
        }

        // 1. Find every supported file under every root.
        let mut audio = Vec::new();
        let mut lyrics = Vec::new();
        let mut unreadable = Vec::new();
        for root in self.paths.clone() {
            if self.is_cancelled() {
                break;
            }
            let found = scanner.enumerate_checked(&root, &self.excludes);
            for file in found.files {
                if scanner.is_audio_file(&file) {
                    audio.push(file);
                } else if scanner.is_lyrics_file(&file) {
                    lyrics.push(file);
                }
            }
            unreadable.extend(found.unreadable);
            counts.scanned = (audio.len() + lyrics.len()) as u64;
            emit(&counts, &mut last_emit, &self.sender, false);
        }

        // Files that exist keep their library entry even when they cannot be read this time.
        let mut seen: HashSet<String> = audio.iter().map(|f| f.to_string_lossy().into_owned()).collect();

        // 2. Audio files: stable key + tags, read in parallel and written by the DB thread.
        if !self.is_cancelled() {
            let known = std::mem::take(&mut self.known_audio);
            let readers = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, MAX_READERS).min(audio.len().max(1));
            let next = AtomicUsize::new(0);
            let stop = AtomicBool::new(false);
            std::thread::scope(|scope| {
                let (tx, rx) = std::sync::mpsc::sync_channel::<AudioRead>(256);
                for _ in 0..readers {
                    let tx = tx.clone();
                    let (audio, known, next, stop) = (&audio, &known, &next, &stop);
                    scope.spawn(move || {
                        while !stop.load(Ordering::Relaxed) {
                            let Some(file) = audio.get(next.fetch_add(1, Ordering::Relaxed)) else { break };
                            if tx.send(read_audio(file, known)).is_err() {
                                break;
                            }
                        }
                    });
                }
                drop(tx);
                for read in rx {
                    if self.is_cancelled() {
                        // Readers stop at their next file; dropping `rx` unblocks their send.
                        stop.store(true, Ordering::Relaxed);
                        break;
                    }
                    match read {
                        AudioRead::Missing => {}
                        AudioRead::Unchanged => {
                            counts.parsed += 1;
                            counts.registered += 1;
                        }
                        AudioRead::Unreadable(rows) => self.db(rows),
                        AudioRead::Read(rows) => {
                            self.db(rows);
                            counts.parsed += 1;
                            counts.changed += 1;
                            counts.registered += 1;
                        }
                    }
                    emit(&counts, &mut last_emit, &self.sender, false);
                }
            });
        }

        // 3. Lyrics files, after the tracks are committed so they can be associated.
        if !lyrics.is_empty() && !self.is_cancelled() {
            self.flush();
            let tracks = db.as_ref().map(TrackIndex::load).unwrap_or_default();
            for file in &lyrics {
                if self.is_cancelled() {
                    break;
                }
                if self.register_lyrics(file, &tracks, &mut counts) {
                    seen.insert(file.to_string_lossy().into_owned());
                }
                emit(&counts, &mut last_emit, &self.sender, false);
            }
        }

        // 4. Commit; then, if the whole walk finished, drop what is no longer on disk.
        self.flush();
        if !self.is_cancelled() {
            if let Some(db) = db.as_ref() {
                let sync = ScanSync {
                    roots: &self.paths,
                    unreachable: &unreadable,
                    seen: &seen,
                    prune_outside_roots: self.prune_outside_roots,
                };
                match db.sync_after_scan(&sync) {
                    Ok(stats) => counts.changed += stats.changed() as u64,
                    Err(err) => log_warn(&format!("removing missing files from the library failed: {err:#}")),
                }
            }
        }

        // 5. Report the final counts, then close the channel (= scan finished).
        emit(&counts, &mut last_emit, &self.sender, true);
        lock(&self.progress_senders).remove(&self.id);
        lock(&self.jobs).remove(&self.id);
    }

    /// Returns whether the file is (still) a lyrics entry of the library.
    fn register_lyrics(&self, file: &Path, tracks: &TrackIndex, counts: &mut Progress) -> bool {
        let Some((size, mtime)) = size_and_mtime(file) else { return false };
        let path = file.to_string_lossy().to_string();
        let unchanged = self.known_lyrics.get(&path).filter(|(stamp, _)| *stamp == (size, mtime));
        if let Some(&(_, associated)) = unchanged {
            // Unchanged; an unassociated file is only rewritten once a matching track exists.
            if associated || tracks.find(file).is_none() {
                counts.parsed += 1;
                counts.registered += 1;
                return true;
            }
        }
        let has_timestamps = Lyrics::from_lrc(file)
            .map(|lyrics| !lyrics.lines.is_empty())
            .unwrap_or(false);
        if !has_timestamps {
            return false;
        }
        counts.parsed += 1;
        let content_id = tracks.find(file);
        self.db(vec![ScanWrite::Lyrics { content_id, path, size, mtime, last_seen: unix_now() }]);
        counts.registered += 1;
        counts.changed += 1;
        true
    }
}
