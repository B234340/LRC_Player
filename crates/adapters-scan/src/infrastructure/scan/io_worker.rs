use lrc_player_domain::services::compute_partial_hash;
use lrc_player_adapters_lyrics::infrastructure::lyrics::Lyrics;
use lrc_player_adapters_persistence::persistence::{FileStamp, MetaCache, ScanSync};
use crate::infrastructure::scan::file_scanner::FileScanner;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, StandardTagKey, Tag};
use symphonia::default::get_probe;
use tokio::sync::{broadcast, mpsc, oneshot, Mutex};

/// Progress updates are sent at most this often (plus once at the end).
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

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
    UpsertFile {
        path: String,
        norm_path: String,
        size: i64,
        mtime: i64,
        device: Option<i64>,
        inode: Option<i64>,
        stable_key: Option<String>,
    },
    UpsertTrack {
        content_id: String,
        title: Option<String>,
        artist: Option<String>,
        album_artist: Option<String>,
        composer: Option<String>,
        album: Option<String>,
        canonical_location_id: Option<i64>,
        created_at: i64,
    },
    UpsertHash {
        content_id: String,
        algo: String,
        full_hash: Option<String>,
        partial_hash: Option<String>,
        computed_at: i64,
    },
    UpsertLocation {
        content_id: String,
        path: String,
        device: Option<i64>,
        inode: Option<i64>,
        size: i64,
        mtime: i64,
        last_seen: i64,
        preferred: bool,
        available: bool,
    },
    UpsertLyricsLocation {
        content_id: Option<String>,
        path: String,
        size: i64,
        mtime: i64,
        last_seen: i64,
    },
    Checkpoint,
    /// Commit everything staged so far, then acknowledge.
    Flush(oneshot::Sender<()>),
}

/// Handle to control the IO worker. Cloneable.
#[derive(Clone)]
pub struct IoWorkerHandle {
    cmd_tx: mpsc::Sender<WorkerCommand>,
    progress_senders: ProgressSenders,
    db_tx: mpsc::Sender<DBCommand>,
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
fn extract_audio_tags(path: &PathBuf) -> AudioTagMeta {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| extract_audio_tags_unguarded(path)))
        .unwrap_or_else(|_| {
            log_warn(&format!("reading the tags of {} panicked; skipped", path.display()));
            (None, None, None, None, None)
        })
}

fn extract_audio_tags_unguarded(
    path: &PathBuf,
) -> AudioTagMeta {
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

    let file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return (None, None, None, None, None),
    };

    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut probe = match get_probe().format(
        &Default::default(),
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    ) {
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
        let cmd = DBCommand::Checkpoint;
        self.db_tx
            .send(cmd)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        Ok(())
    }
}

pub fn spawn_io_worker(db_path: Option<std::path::PathBuf>) -> IoWorkerHandle {
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<WorkerCommand>(64);

    // DB command channel
    let (db_tx, mut db_rx) = mpsc::channel::<DBCommand>(64);

    // Progress sender map
    let progress_senders: ProgressSenders = Arc::new(StdMutex::new(HashMap::new()));

    // Active job cancellation senders
    let active_jobs: ActiveJobs = Arc::new(StdMutex::new(HashMap::new()));
    let job_db_path = db_path.clone();

    // Spawn DB worker
    tokio::spawn(async move {
        // Open MetaCache (in-memory if None). Without it every write below is dropped, so a
        // failure is retried and reported instead of silently losing the whole scan.
        let meta = match db_path {
            Some(p) => open_db_with_retry(&p).await,
            None => MetaCache::new(":memory:").ok(),
        };

        // checkpoint policy
        let mut staged_count: usize = 0;
        const CHECKPOINT_N: usize = 500;
        const CHECKPOINT_SEC: u64 = 5;

        let mut interval = tokio::time::interval(std::time::Duration::from_secs(CHECKPOINT_SEC));

        loop {
            tokio::select! {
                biased;
                maybe_cmd = db_rx.recv() => {
                    match maybe_cmd {
                        Some(db_cmd) => {
                            let db_cmd = match (db_cmd, meta.as_ref()) {
                                (DBCommand::Flush(ack), None) => {
                                    let _ = ack.send(());
                                    continue;
                                }
                                (cmd, _) => cmd,
                            };
                            if let Some(m) = meta.as_ref() {
                                match db_cmd {
                                    DBCommand::UpsertFile { path, norm_path, size, mtime, device, inode, stable_key } => {
                                        let _ = m.upsert_file_staging(&path, &norm_path, size, mtime, device, inode, stable_key.as_deref());
                                        staged_count += 1;
                                    }
                                    DBCommand::UpsertTrack {
                                        content_id,
                                        title,
                                        artist,
                                        album_artist,
                                        composer,
                                        album,
                                        canonical_location_id,
                                        created_at,
                                    } => {
                                        let _ = m.upsert_track_staging(
                                            &content_id,
                                            title.as_deref(),
                                            artist.as_deref(),
                                            album_artist.as_deref(),
                                            composer.as_deref(),
                                            album.as_deref(),
                                            canonical_location_id,
                                            created_at,
                                        );
                                        staged_count += 1;
                                    }
                                    DBCommand::UpsertHash { content_id, algo, full_hash, partial_hash, computed_at } => {
                                        let _ = m.upsert_hash_staging(&content_id, &algo, full_hash.as_deref(), partial_hash.as_deref(), computed_at);
                                        staged_count += 1;
                                    }
                                    DBCommand::UpsertLocation { content_id, path, device, inode, size, mtime, last_seen, preferred, available } => {
                                        let _ = m.upsert_location_staging(
                                            &content_id,
                                            &path,
                                            device,
                                            inode,
                                            size,
                                            mtime,
                                            last_seen,
                                            preferred,
                                            available,
                                        );
                                        staged_count += 1;
                                    }
                                    DBCommand::UpsertLyricsLocation { content_id, path, size, mtime, last_seen } => {
                                        let _ = m.upsert_lyrics_location(
                                            content_id.as_deref(),
                                            &path,
                                            size,
                                            mtime,
                                            last_seen,
                                        );
                                        staged_count += 1;
                                    }
                                    DBCommand::Checkpoint => {
                                        let _ = m.checkpoint();
                                        staged_count = 0;
                                    }
                                    DBCommand::Flush(ack) => {
                                        if let Err(err) = m.checkpoint() {
                                            log_warn(&format!("scan checkpoint failed: {err:#}"));
                                        }
                                        staged_count = 0;
                                        let _ = ack.send(());
                                    }
                                }
                                if staged_count >= CHECKPOINT_N {
                                    let _ = m.checkpoint();
                                    staged_count = 0;
                                }
                            }
                        }
                        None => break, // channel closed
                    }
                }
                _ = interval.tick() => {
                    if staged_count > 0 {
                        if let Some(m) = meta.as_ref() {
                            let _ = m.checkpoint();
                            staged_count = 0;
                        }
                    }
                }
            }
        }
    });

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
async fn open_db_with_retry(path: &Path) -> Option<MetaCache> {
    let mut last_err = None;
    for attempt in 0..10u64 {
        match MetaCache::new(path) {
            Ok(db) => return Some(db),
            Err(err) => last_err = Some(err),
        }
        tokio::time::sleep(Duration::from_millis(50 * (attempt + 1))).await;
    }
    if let Some(err) = last_err {
        log_warn(&format!("cannot open the library database {}: {err:#}", path.display()));
    }
    None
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
    db_tx: mpsc::Sender<DBCommand>,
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

    fn db(&self, cmd: DBCommand) {
        let _ = self.db_tx.blocking_send(cmd);
    }

    /// Commits everything staged so far and waits until the DB worker has done it.
    fn flush(&self) {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.db_tx.blocking_send(DBCommand::Flush(ack_tx)).is_ok() {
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

        if let Some(db) = self.db_path.as_ref().and_then(|p| MetaCache::new(p).ok()) {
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

        // 2. Audio files: stable key + tags, staged into the database.
        for file in &audio {
            if self.is_cancelled() {
                break;
            }
            self.register_audio(file, &mut counts);
            emit(&counts, &mut last_emit, &self.sender, false);
        }

        // 3. Lyrics files, after the tracks are committed so they can be associated.
        if !lyrics.is_empty() && !self.is_cancelled() {
            self.flush();
            let tracks = self.db_path.as_ref().and_then(|p| MetaCache::new(p).ok()).map(|db| TrackIndex::load(&db)).unwrap_or_default();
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
            let db = self.db_path.as_ref().and_then(|p| match MetaCache::new(p) {
                Ok(db) => Some(db),
                Err(err) => {
                    log_warn(&format!("cannot open the library database to remove missing files: {err:#}"));
                    None
                }
            });
            if let Some(db) = db {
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

    fn register_audio(&self, file: &Path, counts: &mut Progress) {
        let Some((size, mtime)) = size_and_mtime(file) else { return };
        let path = file.to_string_lossy().to_string();
        if self.known_audio.get(&path) == Some(&(size, mtime)) {
            counts.parsed += 1;
            counts.registered += 1;
            return;
        }
        let stable_key = compute_partial_hash(file, 16).ok();
        self.db(DBCommand::UpsertFile {
            path: path.clone(),
            norm_path: path.clone(),
            size,
            mtime,
            device: None,
            inode: None,
            stable_key: stable_key.clone(),
        });
        let Some(partial) = stable_key else { return };
        counts.parsed += 1;

        let (title, artist, album_artist, composer, album) = extract_audio_tags(&file.to_path_buf());
        let now = unix_now();
        self.db(DBCommand::UpsertTrack {
            content_id: path.clone(),
            title,
            artist,
            album_artist,
            composer,
            album,
            canonical_location_id: None,
            created_at: now,
        });
        counts.changed += 1;
        self.db(DBCommand::UpsertLocation {
            content_id: path.clone(),
            path: path.clone(),
            device: None,
            inode: None,
            size,
            mtime,
            last_seen: now,
            preferred: false,
            available: true,
        });
        self.db(DBCommand::UpsertHash {
            content_id: path,
            algo: "blake3-partial".to_string(),
            full_hash: None,
            partial_hash: Some(partial),
            computed_at: now,
        });
        counts.registered += 1;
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
        self.db(DBCommand::UpsertLyricsLocation {
            content_id,
            path,
            size,
            mtime,
            last_seen: unix_now(),
        });
        counts.registered += 1;
        counts.changed += 1;
        true
    }
}
