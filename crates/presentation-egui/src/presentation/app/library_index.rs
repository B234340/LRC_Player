//! In-memory library index for the track table, album grid and artist pages.
//!
//! One worker thread (its own SQLite connection) loads every available track with its tags
//! ([`load_library_tracks`]), then fills in what the database does not store — duration,
//! year, genre, track/disc number — from a persistent [`TrackDetailsCache`], probing only
//! files that are new or changed (headers only, no decoding). Results arrive in batches and
//! are applied on the UI thread, which bumps [`LibraryIndex::revision`] so the track table
//! re-filters. The worker also probes paths outside the library on request (queue items,
//! dropped files) so they get titles and durations too ([`LibraryIndex::extra_revision`]).
//!
//! The search and collation keys of every row ([`RowKeys`], plus the album-artist key) are
//! built once per load on the worker: title, artist and album never change while details
//! stream in, so a details batch only patches the genre key, re-sorts on the prebuilt keys
//! and hands the same keys to the library track table.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use eframe::egui;
use lrc_player_application::infrastructure::decode::probe_track_info;
use lrc_player_application::infrastructure::library_tracks::{
    file_stamp, load_library_tracks, LibraryTrackRow, TrackDetails, TrackDetailsCache,
};
use lrc_player_application::infrastructure::persistence::MetaCache;

use crate::presentation::app::ArtistViewMode;
use crate::presentation::ui::collate::SortKey;
use crate::presentation::ui::views::search::{build_keys, RowKeys};
use crate::presentation::ui::views::{AlbumItem, TrackRow};

/// Batch size / interval for detail updates sent to the UI.
const DETAIL_BATCH: usize = 400;
const DETAIL_INTERVAL: Duration = Duration::from_millis(700);

/// Separator between album title and owner in album keys.
const KEY_SEP: char = '\u{1f}';

pub(crate) fn album_key(album: &str, owner: &str) -> String {
    format!("{album}{KEY_SEP}{owner}")
}

/// Title shown for a path that has no tags.
pub(crate) fn file_title(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
        .to_string()
}

fn row_from_db(r: LibraryTrackRow) -> (TrackRow, String) {
    let owner = if r.album_artist.trim().is_empty() { r.artist.clone() } else { r.album_artist.clone() };
    let title = if r.title.trim().is_empty() { file_title(&r.path) } else { r.title };
    (
        TrackRow {
            path: PathBuf::from(r.path),
            title,
            artist: r.artist,
            album: r.album,
            ..Default::default()
        },
        owner,
    )
}

/// Collation key of the album owner when it differs from the track artist (`None`: sort by the
/// track artist's key, `RowKeys::artist_sort`). A blank owner means the track artist, as in
/// [`default_order`].
fn owner_sort_key(owner: &str, artist: &str) -> Option<SortKey> {
    (!owner.trim().is_empty() && owner != artist).then(|| SortKey::new(owner))
}

fn owner_sort_keys(rows: &[TrackRow], owners: &[String]) -> Vec<Option<SortKey>> {
    rows.iter()
        .enumerate()
        .map(|(i, r)| owners.get(i).and_then(|o| owner_sort_key(o, &r.artist)))
        .collect()
}

/// A freshly loaded library, prepared on the worker.
struct LoadedRows {
    rows: Vec<TrackRow>,
    /// Album owner of each row (see [`LibraryIndex`]'s `owners`).
    owners: Vec<String>,
    owner_tagged: Vec<bool>,
    keys: Vec<RowKeys>,
    owner_sort: Vec<Option<SortKey>>,
}

impl LoadedRows {
    fn new(db_rows: Vec<LibraryTrackRow>) -> Self {
        let owner_tagged = db_rows.iter().map(|r| !r.album_artist.trim().is_empty()).collect();
        let (rows, owners): (Vec<TrackRow>, Vec<String>) = db_rows.into_iter().map(row_from_db).unzip();
        let keys = build_keys(&rows);
        let owner_sort = owner_sort_keys(&rows, &owners);
        Self { rows, owners, owner_tagged, keys, owner_sort }
    }
}

fn apply_details(row: &mut TrackRow, d: &TrackDetails) {
    if d.duration_ms.is_some() {
        row.duration_ms = d.duration_ms;
    }
    row.year = d.year.or(row.year);
    if let Some(g) = &d.genre {
        row.genre = g.clone();
    }
    row.track_no = d.track_no.or(row.track_no);
    row.disc_no = d.disc_no.or(row.disc_no);
}

/// Default library order: album artist (track artist when the album has none) → album →
/// disc → track number → title → path, with the shared collation for text. Rows without an
/// artist / album go after the tagged ones; missing disc / track numbers go last.
///
/// `keys[i]` are the row's [`RowKeys`] and `owner_sort[i]` its album owner's key when that
/// differs from the track artist ([`owner_sort_key`]); both are built once per load.
pub(crate) fn default_order(rows: &[TrackRow], keys: &[RowKeys], owner_sort: &[Option<SortKey>]) -> Vec<usize> {
    debug_assert_eq!(keys.len(), rows.len());
    debug_assert_eq!(owner_sort.len(), rows.len());
    let owner = |i: usize| owner_sort[i].as_ref().unwrap_or(&keys[i].artist_sort);
    let opt_last = |a: Option<u32>, b: Option<u32>| match (a, b) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    };
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by(|&a, &b| {
        let (ka, kb) = (&keys[a], &keys[b]);
        let (oa, ob) = (owner(a), owner(b));
        (oa.is_empty(), oa)
            .cmp(&(ob.is_empty(), ob))
            .then_with(|| (ka.album_sort.is_empty(), &ka.album_sort).cmp(&(kb.album_sort.is_empty(), &kb.album_sort)))
            .then_with(|| opt_last(rows[a].disc_no, rows[b].disc_no))
            .then_with(|| opt_last(rows[a].track_no, rows[b].track_no))
            .then_with(|| ka.title_sort.cmp(&kb.title_sort))
            .then_with(|| rows[a].path.cmp(&rows[b].path))
    });
    order
}

/// An artist with the rows and albums that belong to them.
#[derive(Debug, Clone, Default)]
pub(crate) struct ArtistEntry {
    pub name: String,
    pub tracks: Vec<usize>,
    pub albums: Vec<String>,
}

enum Request {
    Reload(PathBuf),
    Probe(Vec<String>),
}

enum Done {
    Rows(Box<LoadedRows>),
    Details(Vec<(String, TrackDetails)>),
    Extra(Vec<TrackRow>),
    Failed(String),
}

#[derive(Default)]
struct Slot {
    reload: Option<PathBuf>,
    probes: Vec<String>,
    shutdown: bool,
    generation: u64,
}

struct Worker {
    slot: Arc<(Mutex<Slot>, Condvar)>,
    rx: Receiver<Done>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Worker {
    fn new(ctx: egui::Context, persist: bool) -> Self {
        let slot: Arc<(Mutex<Slot>, Condvar)> = Arc::default();
        let (tx, rx) = crossbeam_channel::unbounded();
        let worker_slot = Arc::clone(&slot);
        let handle = std::thread::Builder::new()
            .name("library-index".into())
            .spawn(move || worker_loop(worker_slot, tx, ctx, persist))
            .ok();
        Self { slot, rx, handle }
    }

    fn send(&self, req: Request) {
        let (lock, cvar) = &*self.slot;
        if let Ok(mut slot) = lock.lock() {
            match req {
                Request::Reload(p) => {
                    slot.reload = Some(p);
                    slot.generation += 1;
                }
                Request::Probe(paths) => slot.probes.extend(paths),
            }
            cvar.notify_one();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.slot;
        if let Ok(mut slot) = lock.lock() {
            slot.shutdown = true;
            cvar.notify_one();
        }
        // Not joined: a slow probe must not delay exit.
        drop(self.handle.take());
    }
}

fn worker_loop(slot: Arc<(Mutex<Slot>, Condvar)>, tx: Sender<Done>, ctx: egui::Context, persist: bool) {
    let (lock, cvar) = &*slot;
    let mut details: Option<(PathBuf, TrackDetailsCache)> = None;
    loop {
        let (reload, probes, generation) = {
            let Ok(mut guard) = lock.lock() else { return };
            loop {
                if guard.shutdown {
                    if let Some((_, cache)) = details.as_mut() {
                        let _ = cache.save();
                    }
                    return;
                }
                if guard.reload.is_some() || !guard.probes.is_empty() {
                    break (guard.reload.take(), std::mem::take(&mut guard.probes), guard.generation);
                }
                guard = match cvar.wait(guard) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
        };
        let cancelled = || lock.lock().map(|g| g.shutdown || g.generation != generation).unwrap_or(true);

        if !probes.is_empty() {
            let rows: Vec<TrackRow> = probes
                .iter()
                .map(|p| {
                    let info = probe_track_info(p).ok().unwrap_or_default();
                    TrackRow {
                        path: PathBuf::from(p),
                        title: info.title.clone().filter(|t| !t.trim().is_empty()).unwrap_or_else(|| file_title(p)),
                        artist: info.artist.clone().unwrap_or_default(),
                        album: info.album.clone().unwrap_or_default(),
                        duration_ms: info.duration_ms,
                        track_no: info.track_number,
                        disc_no: info.disc_number,
                        year: info.year,
                        genre: info.genre.clone().unwrap_or_default(),
                    }
                })
                .collect();
            if tx.send(Done::Extra(rows)).is_err() {
                return;
            }
            ctx.request_repaint();
        }

        let Some(db_path) = reload else { continue };
        let rows = match MetaCache::new(&db_path).and_then(|db| load_library_tracks(&db)) {
            Ok(rows) => rows,
            Err(err) => {
                let _ = tx.send(Done::Failed(format!("{err:#}")));
                ctx.request_repaint();
                continue;
            }
        };
        let paths: Vec<String> = rows.iter().map(|r| r.path.clone()).collect();
        if tx.send(Done::Rows(Box::new(LoadedRows::new(rows)))).is_err() {
            return;
        }
        ctx.request_repaint();

        let cache_path = TrackDetailsCache::path_for_db(&db_path);
        if details.as_ref().is_none_or(|(p, _)| *p != cache_path) {
            let cache = if persist { TrackDetailsCache::load(cache_path.clone()) } else { TrackDetailsCache::in_memory() };
            details = Some((cache_path, cache));
        }
        let Some((_, cache)) = details.as_mut() else { continue };
        {
            let keep: HashSet<&str> = paths.iter().map(String::as_str).collect();
            cache.retain_paths(&keep);
        }

        // Cached entries first (cheap), then probe the rest.
        let mut batch = Vec::new();
        let mut missing = Vec::new();
        for path in &paths {
            if let Some(stamp) = file_stamp(Path::new(path)) {
                match cache.get(path, stamp) {
                    Some(d) => batch.push((path.clone(), d.clone())),
                    None => missing.push((path.clone(), stamp)),
                }
            }
        }
        if !batch.is_empty() && tx.send(Done::Details(std::mem::take(&mut batch))).is_err() {
            return;
        }
        ctx.request_repaint();
        let mut last_send = Instant::now();
        let mut since_save = 0usize;
        for (path, stamp) in missing {
            if cancelled() {
                break;
            }
            let info = probe_track_info(&path).ok().unwrap_or_default();
            let d = TrackDetails {
                duration_ms: info.duration_ms,
                year: info.year,
                genre: info.genre.filter(|g| !g.trim().is_empty()),
                track_no: info.track_number,
                disc_no: info.disc_number,
            };
            cache.insert(path.clone(), stamp, d.clone());
            batch.push((path, d));
            since_save += 1;
            if batch.len() >= DETAIL_BATCH || last_send.elapsed() >= DETAIL_INTERVAL {
                if tx.send(Done::Details(std::mem::take(&mut batch))).is_err() {
                    return;
                }
                ctx.request_repaint();
                last_send = Instant::now();
            }
            if since_save >= 2_000 {
                let _ = cache.save();
                since_save = 0;
            }
        }
        if !batch.is_empty() {
            let _ = tx.send(Done::Details(batch));
            ctx.request_repaint();
        }
        if let Err(err) = cache.save() {
            tracing::debug!("saving track details cache failed: {err:#}");
        }
    }
}

/// UI-side library data.
pub(crate) struct LibraryIndex {
    pub rows: Arc<Vec<TrackRow>>,
    /// Album key of each row.
    owners: Vec<String>,
    /// Whether each row's owner comes from an album-artist tag (else the track artist).
    owner_tagged: Vec<bool>,
    /// Search / collation keys of each row (same order as `rows`), built once per load; only
    /// the genre key is patched as details arrive. Shared with the library track table.
    pub keys: Arc<Vec<RowKeys>>,
    /// Key of each row's owner when it differs from the track artist ([`owner_sort_key`]).
    owner_sort: Vec<Option<SortKey>>,
    /// Bumped whenever `rows` changes.
    pub revision: u64,
    /// Bumped whenever probed rows for paths outside the library arrive (`display_row`
    /// changes for them, `rows` does not).
    pub extra_revision: u64,
    pub albums: Vec<AlbumItem>,
    /// Album key -> index in `albums`.
    album_pos: HashMap<String, usize>,
    /// Album key -> rows (disc / track number / path order).
    album_rows: HashMap<String, Vec<usize>>,
    /// Artists grouped by track artist.
    pub artists: Vec<ArtistEntry>,
    artist_pos: HashMap<String, usize>,
    /// Artists grouped by album artist (falling back to the track artist).
    pub album_artists: Vec<ArtistEntry>,
    album_artist_pos: HashMap<String, usize>,
    by_path: HashMap<PathBuf, usize>,
    /// Probed rows for paths outside the library.
    extra: HashMap<PathBuf, TrackRow>,
    requested_extra: HashSet<PathBuf>,
    pub loaded: bool,
    pub loading: bool,
    pub error: Option<String>,
    worker: Worker,
}

impl LibraryIndex {
    pub(crate) fn new(ctx: egui::Context, persist: bool) -> Self {
        Self {
            rows: Arc::new(Vec::new()),
            owners: Vec::new(),
            owner_tagged: Vec::new(),
            keys: Arc::new(Vec::new()),
            owner_sort: Vec::new(),
            revision: 1,
            extra_revision: 1,
            albums: Vec::new(),
            album_pos: HashMap::new(),
            album_rows: HashMap::new(),
            artists: Vec::new(),
            artist_pos: HashMap::new(),
            album_artists: Vec::new(),
            album_artist_pos: HashMap::new(),
            by_path: HashMap::new(),
            extra: HashMap::new(),
            requested_extra: HashSet::new(),
            loaded: false,
            loading: false,
            error: None,
            worker: Worker::new(ctx, persist),
        }
    }

    /// (Re)loads the library from the database at `db_path` on the worker.
    pub(crate) fn reload(&mut self, db_path: &Path) {
        self.loading = true;
        self.worker.send(Request::Reload(db_path.to_path_buf()));
    }

    /// Applies finished worker results. Returns true when rows changed (probed rows outside
    /// the library only bump `extra_revision`).
    pub(crate) fn poll(&mut self) -> bool {
        let mut changed = false;
        let mut rows_replaced = false;
        let mut details: Vec<(String, TrackDetails)> = Vec::new();
        while let Ok(done) = self.worker.rx.try_recv() {
            match done {
                Done::Rows(loaded) => {
                    let LoadedRows { rows, owners, owner_tagged, keys, owner_sort } = *loaded;
                    self.rows = Arc::new(rows);
                    self.owners = owners;
                    self.owner_tagged = owner_tagged;
                    self.keys = Arc::new(keys);
                    self.owner_sort = owner_sort;
                    self.loaded = true;
                    self.loading = false;
                    self.error = None;
                    details.clear();
                    rows_replaced = true;
                    changed = true;
                }
                Done::Details(batch) => details.extend(batch),
                Done::Extra(rows) => {
                    // Library rows are unchanged: no rebuild, no new `revision`.
                    for row in rows {
                        self.extra.insert(row.path.clone(), row);
                    }
                    self.extra_revision += 1;
                }
                Done::Failed(err) => {
                    tracing::warn!("loading the library failed: {err}");
                    self.loading = false;
                    self.loaded = true;
                    self.error = Some(err);
                }
            }
        }
        if !changed && details.is_empty() {
            return false;
        }
        if rows_replaced {
            if !details.is_empty() {
                self.by_path = self.rows.iter().enumerate().map(|(i, r)| (r.path.clone(), i)).collect();
                self.apply_details_batch(&details);
            }
            self.reindex();
        } else {
            self.apply_details(&details);
        }
        self.revision += 1;
        true
    }

    /// Applies a batch of track details to the indexed rows. Only disc and track numbers move
    /// rows (default order, album order); a batch that changes neither — the common case,
    /// mostly durations — keeps every index and only refreshes the album years, instead of
    /// re-sorting and regrouping the whole library every few hundred milliseconds.
    fn apply_details(&mut self, details: &[(String, TrackDetails)]) {
        if self.apply_details_batch(details) {
            self.reindex();
        } else {
            self.refresh_album_years();
        }
    }

    /// Writes `details` into the rows (and the genre keys). Returns whether a disc or track
    /// number changed.
    fn apply_details_batch(&mut self, details: &[(String, TrackDetails)]) -> bool {
        let rows = Arc::make_mut(&mut self.rows);
        let keys_aligned = self.keys.len() == rows.len();
        let mut reorder = false;
        for (path, d) in details {
            if let Some(&i) = self.by_path.get(Path::new(path)) {
                let genre_changed = d.genre.as_ref().is_some_and(|g| *g != rows[i].genre);
                let before = (rows[i].disc_no, rows[i].track_no);
                apply_details(&mut rows[i], d);
                reorder |= before != (rows[i].disc_no, rows[i].track_no);
                // Genre is the only key a details batch can change.
                if genre_changed && keys_aligned {
                    Arc::make_mut(&mut self.keys)[i].genre_sort = SortKey::new(&rows[i].genre);
                }
            }
        }
        reorder
    }

    /// Album years (the latest year of their tracks) from the current rows.
    fn refresh_album_years(&mut self) {
        for album in &mut self.albums {
            let rows = self.album_rows.get(&album.key).map(Vec::as_slice).unwrap_or(&[]);
            album.year = rows.iter().filter_map(|&i| self.rows[i].year).max();
        }
    }

    /// Rebuilds the keys from `rows` / `owners` (they may have been edited in place), then
    /// recomputes lookups, albums and artists and puts everything into the default library
    /// order (see [`default_order`]). Tests and screenshots that edit `rows` directly use it.
    #[cfg(test)]
    pub(crate) fn rebuild(&mut self) {
        self.keys = Arc::new(build_keys(&self.rows));
        self.owner_sort = owner_sort_keys(&self.rows, &self.owners);
        self.reindex();
    }

    /// [`Self::rebuild`] on the current keys (title, artist and album unchanged since they
    /// were built).
    fn reindex(&mut self) {
        if self.keys.len() != self.rows.len() || self.owner_sort.len() != self.rows.len() {
            // Not built for these rows (defensive: every path that replaces rows sets them).
            self.keys = Arc::new(build_keys(&self.rows));
            self.owner_sort = owner_sort_keys(&self.rows, &self.owners);
        }
        self.sort_rows_default();
        self.by_path = self.rows.iter().enumerate().map(|(i, r)| (r.path.clone(), i)).collect();
        let mut album_rows: HashMap<String, Vec<usize>> = HashMap::new();
        let mut album_meta: HashMap<String, (String, String, Option<i32>, bool)> = HashMap::new();
        let mut artist_map: HashMap<String, ArtistEntry> = HashMap::new();
        let mut album_artist_map: HashMap<String, ArtistEntry> = HashMap::new();
        let add = |map: &mut HashMap<String, ArtistEntry>, name: &str, i: usize, album_key: Option<&String>| {
            let entry = map
                .entry(name.to_string())
                .or_insert_with(|| ArtistEntry { name: name.to_string(), ..Default::default() });
            if entry.tracks.last() != Some(&i) {
                entry.tracks.push(i);
            }
            if let Some(key) = album_key {
                // Rows arrive grouped by album, so the last album is almost always the match.
                if entry.albums.last() != Some(key) && !entry.albums.contains(key) {
                    entry.albums.push(key.clone());
                }
            }
        };
        for (i, row) in self.rows.iter().enumerate() {
            let owner = self.owners.get(i).map(String::as_str).unwrap_or("");
            let key = (!row.album.trim().is_empty()).then(|| album_key(&row.album, owner));
            if let Some(key) = &key {
                album_rows.entry(key.clone()).or_default().push(i);
                let meta = album_meta
                    .entry(key.clone())
                    .or_insert_with(|| (row.album.clone(), owner.to_string(), None, false));
                if let Some(y) = row.year {
                    meta.2 = Some(meta.2.map_or(y, |m: i32| m.max(y)));
                }
                meta.3 |= self.owner_tagged.get(i).copied().unwrap_or(false);
            }
            // Artist view: the track artist (album artist when the track has none).
            let artist = if row.artist.trim().is_empty() { owner } else { row.artist.as_str() };
            if !artist.trim().is_empty() {
                add(&mut artist_map, artist, i, key.as_ref());
            }
            // Album artist view: the album artist (track artist when the album has none).
            if !owner.trim().is_empty() {
                add(&mut album_artist_map, owner, i, key.as_ref());
            }
        }
        for rows in album_rows.values_mut() {
            let (r, k) = (&self.rows, &self.keys);
            rows.sort_by(|&a, &b| {
                let ka = (r[a].disc_no.unwrap_or(0), r[a].track_no.unwrap_or(u32::MAX));
                let kb = (r[b].disc_no.unwrap_or(0), r[b].track_no.unwrap_or(u32::MAX));
                // `collate(title a, title b)` on the prebuilt keys: key order, then raw text.
                ka.cmp(&kb)
                    .then_with(|| k[a].title_sort.cmp(&k[b].title_sort).then_with(|| r[a].title.cmp(&r[b].title)))
                    .then_with(|| r[a].path.cmp(&r[b].path))
            });
        }
        let mut albums: Vec<(SortKey, SortKey, AlbumItem)> = album_meta
            .into_iter()
            .map(|(key, (title, artist, year, album_artist))| {
                let item = AlbumItem { track_count: album_rows.get(&key).map_or(0, Vec::len), key, title, artist, year, album_artist };
                (SortKey::new(&item.title), SortKey::new(&item.artist), item)
            })
            .collect();
        albums.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.key.cmp(&b.2.key)));
        let album_order: HashMap<&str, usize> = albums.iter().enumerate().map(|(i, a)| (a.2.key.as_str(), i)).collect();
        let finish = |map: HashMap<String, ArtistEntry>| -> (Vec<ArtistEntry>, HashMap<String, usize>) {
            let mut list: Vec<(SortKey, ArtistEntry)> = map.into_values().map(|mut a| {
                a.albums.sort_by_key(|k| album_order.get(k.as_str()).copied().unwrap_or(usize::MAX));
                (SortKey::new(&a.name), a)
            }).collect();
            list.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name.cmp(&b.1.name)));
            let list: Vec<ArtistEntry> = list.into_iter().map(|(_, a)| a).collect();
            let pos = list.iter().enumerate().map(|(i, a)| (a.name.clone(), i)).collect();
            (list, pos)
        };
        let (artists, artist_pos) = finish(artist_map);
        let (album_artists, album_artist_pos) = finish(album_artist_map);
        self.albums = albums.into_iter().map(|(_, _, a)| a).collect();
        self.album_pos = self.albums.iter().enumerate().map(|(i, a)| (a.key.clone(), i)).collect();
        self.album_rows = album_rows;
        self.artists = artists;
        self.artist_pos = artist_pos;
        self.album_artists = album_artists;
        self.album_artist_pos = album_artist_pos;
    }

    /// Sorts `rows` / `owners` / `owner_tagged` / `keys` / `owner_sort` (one permutation, so
    /// they stay aligned) into [`default_order`] (no-op when already sorted).
    fn sort_rows_default(&mut self) {
        if self.owners.len() != self.rows.len() {
            self.owners.resize(self.rows.len(), String::new());
        }
        if self.owner_tagged.len() != self.rows.len() {
            self.owner_tagged.resize(self.rows.len(), false);
        }
        let order = default_order(&self.rows, &self.keys, &self.owner_sort);
        if order.iter().enumerate().all(|(i, &j)| i == j) {
            return;
        }
        fn permute<T: Default>(v: &mut Vec<T>, order: &[usize]) {
            let mut taken: Vec<Option<T>> = v.drain(..).map(Some).collect();
            v.extend(order.iter().map(|&i| taken[i].take().unwrap_or_default()));
        }
        permute(Arc::make_mut(&mut self.rows), &order);
        permute(&mut self.owners, &order);
        permute(&mut self.owner_tagged, &order);
        // The index holds the only reference (the track table borrows it per frame), so this
        // does not copy the keys.
        permute(Arc::make_mut(&mut self.keys), &order);
        permute(&mut self.owner_sort, &order);
        debug_assert_eq!(self.keys.len(), self.rows.len());
        debug_assert_eq!(self.owners.len(), self.rows.len());
        debug_assert_eq!(self.owner_tagged.len(), self.rows.len());
        debug_assert_eq!(self.owner_sort.len(), self.rows.len());
    }

    pub(crate) fn row_index(&self, path: &Path) -> Option<usize> {
        self.by_path.get(path).copied()
    }

    /// Display row for any path: library row, probed extra row, or a file-name fallback.
    pub(crate) fn display_row(&self, path: &str) -> TrackRow {
        let p = Path::new(path);
        if let Some(&i) = self.by_path.get(p) {
            return self.rows[i].clone();
        }
        if let Some(row) = self.extra.get(p) {
            return row.clone();
        }
        TrackRow { path: PathBuf::from(path), title: file_title(path), ..Default::default() }
    }

    /// Asks the worker to probe paths that are neither in the library nor probed yet.
    pub(crate) fn ensure_probed<'a>(&mut self, paths: impl IntoIterator<Item = &'a String>) {
        let missing: Vec<String> = paths
            .into_iter()
            .filter(|p| {
                let pb = Path::new(p.as_str());
                !self.by_path.contains_key(pb) && !self.requested_extra.contains(pb)
            })
            .cloned()
            .collect();
        if missing.is_empty() || !self.loaded {
            return;
        }
        for p in &missing {
            self.requested_extra.insert(PathBuf::from(p));
        }
        self.worker.send(Request::Probe(missing));
    }

    pub(crate) fn album(&self, key: &str) -> Option<&AlbumItem> {
        self.album_pos.get(key).map(|&i| &self.albums[i])
    }

    pub(crate) fn album_rows(&self, key: &str) -> &[usize] {
        self.album_rows.get(key).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Track files of the album `key` (in album order), at most `limit`: where its cover is
    /// looked for.
    pub(crate) fn album_paths(&self, key: &str, limit: usize) -> Vec<String> {
        self.album_rows(key).iter().take(limit).map(|&i| self.rows[i].path.to_string_lossy().into_owned()).collect()
    }

    /// Key of the album `path` belongs to.
    pub(crate) fn album_key_of(&self, path: &Path) -> Option<String> {
        let i = self.row_index(path)?;
        let row = &self.rows[i];
        (!row.album.trim().is_empty()).then(|| album_key(&row.album, &self.owners[i]))
    }

    /// Best album for a title (+ artist hint) from a context menu / Now Playing link.
    pub(crate) fn find_album(&self, title: &str, artist: &str) -> Option<String> {
        let mut candidates = self.albums.iter().filter(|a| a.title == title);
        let first = candidates.next()?;
        if first.artist == artist {
            return Some(first.key.clone());
        }
        Some(
            candidates
                .find(|a| a.artist == artist)
                .unwrap_or(first)
                .key
                .clone(),
        )
    }

    /// Artist list for the view mode (`AlbumArtist` groups by album artist; `Artist` and
    /// the legacy `Composer` group by track artist).
    pub(crate) fn artists_for(&self, mode: ArtistViewMode) -> &[ArtistEntry] {
        match mode {
            ArtistViewMode::AlbumArtist => &self.album_artists,
            _ => &self.artists,
        }
    }

    pub(crate) fn artist(&self, name: &str, mode: ArtistViewMode) -> Option<&ArtistEntry> {
        match mode {
            ArtistViewMode::AlbumArtist => self.album_artist_pos.get(name).map(|&i| &self.album_artists[i]),
            _ => self.artist_pos.get(name).map(|&i| &self.artists[i]),
        }
    }

    pub(crate) fn paths_of(&self, rows: &[usize]) -> Vec<String> {
        rows.iter().map(|&i| self.rows[i].path.to_string_lossy().into_owned()).collect()
    }
}

/// Driver for `benches/` only (feature `bench-internals`; not part of the API): preparing a
/// loaded library (worker thread) and re-indexing it (UI thread, on every load and every batch
/// of track details).
#[cfg(feature = "bench-internals")]
#[doc(hidden)]
pub mod bench_support {
    use super::*;
    use crate::presentation::ui::views::search::RowKeys;

    /// Rows as the worker hands them to the UI thread (keys already built).
    pub struct Prepared(LoadedRows);

    /// What the worker does after reading the rows from the database: convert them and build
    /// their search / collation keys.
    pub fn prepare(rows: Vec<LibraryTrackRow>) -> Prepared {
        Prepared(LoadedRows::new(rows))
    }

    pub struct LibraryBench {
        index: LibraryIndex,
    }

    impl Default for LibraryBench {
        fn default() -> Self {
            Self { index: LibraryIndex::new(egui::Context::default(), false) }
        }
    }

    impl LibraryBench {
        /// Takes prepared rows as `LibraryIndex::poll` does for a finished load (in database
        /// order, not yet indexed).
        pub fn set_loaded(&mut self, prepared: Prepared) {
            let LoadedRows { rows, owners, owner_tagged, keys, owner_sort } = prepared.0;
            let ix = &mut self.index;
            ix.rows = Arc::new(rows);
            ix.owners = owners;
            ix.owner_tagged = owner_tagged;
            ix.keys = Arc::new(keys);
            ix.owner_sort = owner_sort;
        }

        /// The UI-thread part of `LibraryIndex::poll`: default order, lookups, albums and
        /// artists.
        pub fn reindex(&mut self) {
            self.index.reindex();
        }

        /// The UI-thread part of `LibraryIndex::poll` for a batch of track details (durations,
        /// years and genres of `paths`; disc / track numbers unchanged).
        pub fn apply_details(&mut self, paths: &[String], seed: u64) {
            let batch: Vec<(String, TrackDetails)> = paths
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let n = seed.wrapping_add(i as u64);
                    let details = TrackDetails {
                        duration_ms: Some(180_000 + n % 60_000),
                        year: Some(1990 + (n % 30) as i32),
                        genre: Some(["Pop", "Rock", "J-Pop"][(n % 3) as usize].to_string()),
                        ..Default::default()
                    };
                    (p.clone(), details)
                })
                .collect();
            self.index.apply_details(&batch);
        }

        pub fn rows(&self) -> &Arc<Vec<TrackRow>> {
            &self.index.rows
        }

        pub fn keys(&self) -> &Arc<Vec<RowKeys>> {
            &self.index.keys
        }

        pub fn album_count(&self) -> usize {
            self.index.albums.len()
        }

        pub fn artist_count(&self) -> usize {
            self.index.artists.len()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::ui::collate::collate;

    fn db_row(path: &str, title: &str, artist: &str, album: &str, album_artist: &str) -> LibraryTrackRow {
        LibraryTrackRow {
            path: path.into(),
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            album_artist: album_artist.into(),
            composer: String::new(),
        }
    }

    #[test]
    fn default_order_is_artist_album_disc_track_title() {
        let ctx = egui::Context::default();
        let mut index = LibraryIndex::new(ctx, false);
        let rows = vec![
            db_row("/z/1.flac", "Track 10", "米津玄師", "STRAY SHEEP", ""),
            db_row("/z/2.flac", "Song", "", "", ""),
            db_row("/z/3.flac", "Track 2", "米津玄師", "STRAY SHEEP", ""),
            db_row("/z/4.flac", "Blinding Lights", "The Weeknd", "After Hours", ""),
            db_row("/z/5.flac", "アイドル", "YOASOBI", "THE BOOK 3", ""),
            db_row("/z/6.flac", "夜に駆ける", "YOASOBI", "THE BOOK", ""),
            db_row("/z/7.flac", "Levitating", "Dua Lipa", "Future Nostalgia", ""),
            db_row("/z/8.flac", "Feat", "Guest", "THE BOOK", "YOASOBI"),
            db_row("/z/9.flac", "あいうえお", "あいみょん", "", ""),
        ];
        let (rows, owners): (Vec<TrackRow>, Vec<String>) = rows.into_iter().map(row_from_db).unzip();
        index.rows = Arc::new(rows);
        index.owners = owners;
        index.rebuild();
        let titles: Vec<&str> = index.rows.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Levitating",      // Dua Lipa
                "Blinding Lights", // (The) Weeknd
                "Feat",            // YOASOBI / THE BOOK (album artist), no track numbers -> title
                "夜に駆ける",
                "アイドル",        // THE BOOK 3
                "あいうえお",      // kana artist (kana sort after Latin)
                "Track 2",         // kanji artist, natural number order
                "Track 10",
                "Song",            // no artist -> last
            ]
        );
        let names: Vec<&str> = index.artists_for(ArtistViewMode::Artist).iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["Dua Lipa", "Guest", "The Weeknd", "YOASOBI", "あいみょん", "米津玄師"]);
        let names: Vec<&str> = index.artists_for(ArtistViewMode::AlbumArtist).iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["Dua Lipa", "The Weeknd", "YOASOBI", "あいみょん", "米津玄師"]);
        let albums: Vec<&str> = index.albums.iter().map(|a| a.title.as_str()).collect();
        // "THE BOOK" files under B (leading "The" ignored)
        assert_eq!(albums, vec!["After Hours", "THE BOOK", "THE BOOK 3", "Future Nostalgia", "STRAY SHEEP"]);
    }

    #[test]
    fn groups_albums_and_artists_and_applies_details() {
        let ctx = egui::Context::default();
        let mut index = LibraryIndex::new(ctx, false);
        let rows = vec![
            db_row("/m/a/2.flac", "Two", "X", "A", ""),
            db_row("/m/a/1.flac", "", "X feat. Y", "A", "X"),
            db_row("/m/b/1.flac", "B1", "Y", "B", ""),
        ];
        let (rows, owners): (Vec<TrackRow>, Vec<String>) = rows.into_iter().map(row_from_db).unzip();
        index.rows = Arc::new(rows);
        index.owners = owners;
        index.rebuild();
        assert_eq!(index.albums.len(), 2);
        let a = index.find_album("A", "X").unwrap();
        assert_eq!(index.album(&a).unwrap().track_count, 2);
        assert_eq!(index.display_row("/m/a/1.flac").title, "1", "untagged title falls back to the file stem");
        assert!(index.artist("X", ArtistViewMode::Artist).is_some());
        assert_eq!(index.artist("X", ArtistViewMode::Artist).unwrap().tracks.len(), 1);
        assert_eq!(index.artist("X feat. Y", ArtistViewMode::Artist).unwrap().tracks.len(), 1);
        assert_eq!(index.artist("X", ArtistViewMode::AlbumArtist).unwrap().tracks.len(), 2);
        assert!(index.artist("X feat. Y", ArtistViewMode::AlbumArtist).is_none());
        assert_eq!(index.display_row("/elsewhere/song.mp3").title, "song");

        // Track numbers order the album (and the default library order).
        let i2 = index.row_index(Path::new("/m/a/2.flac")).unwrap();
        let i1 = index.row_index(Path::new("/m/a/1.flac")).unwrap();
        let rows = Arc::make_mut(&mut index.rows);
        apply_details(&mut rows[i2], &TrackDetails { track_no: Some(1), duration_ms: Some(1000), ..Default::default() });
        apply_details(&mut rows[i1], &TrackDetails { track_no: Some(2), year: Some(2001), ..Default::default() });
        index.rebuild();
        let order = index.paths_of(index.album_rows(&a));
        assert_eq!(order, vec!["/m/a/2.flac".to_string(), "/m/a/1.flac".to_string()]);
        let all: Vec<String> = index.rows.iter().map(|r| r.path.to_string_lossy().into_owned()).collect();
        assert_eq!(all, vec!["/m/a/2.flac", "/m/a/1.flac", "/m/b/1.flac"]);
        assert_eq!(index.album(&a).unwrap().year, Some(2001));
    }

    #[test]
    fn details_batches_reindex_only_when_track_numbers_change() {
        let mut index = LibraryIndex::new(egui::Context::default(), false);
        let rows = vec![
            db_row("/m/a/2.flac", "Two", "X", "A", ""),
            db_row("/m/a/1.flac", "One", "X", "A", ""),
            db_row("/m/b/1.flac", "B1", "Y", "B", ""),
        ];
        let (rows, owners): (Vec<TrackRow>, Vec<String>) = rows.into_iter().map(row_from_db).unzip();
        index.rows = Arc::new(rows);
        index.owners = owners;
        index.rebuild();
        let a = index.find_album("A", "X").unwrap();
        let detail = |path: &str, d: TrackDetails| (path.to_string(), d);

        // Durations, years, genres: rows stay put, the album year follows.
        index.apply_details(&[
            detail("/m/a/1.flac", TrackDetails { duration_ms: Some(1000), year: Some(1999), genre: Some("Pop".into()), ..Default::default() }),
            detail("/m/a/2.flac", TrackDetails { year: Some(2003), ..Default::default() }),
        ]);
        let first: Vec<String> = index.rows.iter().map(|r| r.path.to_string_lossy().into_owned()).collect();
        assert_eq!(first, ["/m/a/1.flac", "/m/a/2.flac", "/m/b/1.flac"], "title order without track numbers");
        assert_eq!(index.album(&a).unwrap().year, Some(2003));
        let i = index.row_index(Path::new("/m/a/1.flac")).unwrap();
        assert_eq!(index.rows[i].duration_ms, Some(1000));
        assert_eq!(index.keys[i].genre_sort, SortKey::new("Pop"));

        // Track numbers reorder the album and the library.
        index.apply_details(&[
            detail("/m/a/2.flac", TrackDetails { track_no: Some(1), ..Default::default() }),
            detail("/m/a/1.flac", TrackDetails { track_no: Some(2), ..Default::default() }),
        ]);
        assert_eq!(index.paths_of(index.album_rows(&a)), ["/m/a/2.flac", "/m/a/1.flac"]);
        let all: Vec<String> = index.rows.iter().map(|r| r.path.to_string_lossy().into_owned()).collect();
        assert_eq!(all, ["/m/a/2.flac", "/m/a/1.flac", "/m/b/1.flac"]);
        assert_eq!(index.row_index(Path::new("/m/a/2.flac")), Some(0), "lookups follow the new order");
        assert_eq!(index.album(&a).unwrap().year, Some(2003));
    }

    /// The order before the keys were prebuilt (keys built from the rows on every call),
    /// kept verbatim as the reference.
    fn reference_default_order(rows: &[TrackRow], owners: &[String]) -> Vec<usize> {
        struct Key {
            owner: SortKey,
            album: SortKey,
            title: SortKey,
        }
        let keys: Vec<Key> = rows
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let owner = owners.get(i).map(String::as_str).filter(|o| !o.trim().is_empty()).unwrap_or(&r.artist);
                Key { owner: SortKey::new(owner), album: SortKey::new(&r.album), title: SortKey::new(&r.title) }
            })
            .collect();
        let opt_last = |a: Option<u32>, b: Option<u32>| match (a, b) {
            (Some(a), Some(b)) => a.cmp(&b),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        };
        let mut order: Vec<usize> = (0..rows.len()).collect();
        order.sort_by(|&a, &b| {
            let (ka, kb) = (&keys[a], &keys[b]);
            (ka.owner.is_empty(), &ka.owner)
                .cmp(&(kb.owner.is_empty(), &kb.owner))
                .then_with(|| (ka.album.is_empty(), &ka.album).cmp(&(kb.album.is_empty(), &kb.album)))
                .then_with(|| opt_last(rows[a].disc_no, rows[b].disc_no))
                .then_with(|| opt_last(rows[a].track_no, rows[b].track_no))
                .then_with(|| ka.title.cmp(&kb.title))
                .then_with(|| rows[a].path.cmp(&rows[b].path))
        });
        order
    }

    /// Deterministic pseudo-random numbers (xorshift) for the shuffled fixture.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
            items[(self.next() % items.len() as u64) as usize]
        }
    }

    /// A shuffled library with the cases the order cares about: blank / whitespace-only album
    /// artists, an album artist equal to the track artist, "The" prefixes, kana / kanji /
    /// full-width text, natural numbers, duplicate titles and blank albums and titles.
    fn shuffled_fixture(n: usize, seed: u64) -> Vec<LibraryTrackRow> {
        let artists = ["YOASOBI", "The Weeknd", "米津玄師", "あいみょん", "ＹＯＡＳＯＢＩ", "Dua Lipa", "", " ", "dua lipa", "Ado"];
        let album_artists = ["", "", " ", "YOASOBI", "Various Artists", "The Weeknd", "ado", "米津玄師"];
        let albums = ["THE BOOK", "THE BOOK 3", "After Hours", "", "STRAY SHEEP", "Future Nostalgia", "ｶﾞﾗｽ", "Album 10", "Album 2", "  "];
        let titles = ["Track 10", "Track 2", "track 1", "夜に駆ける", "アイドル", "Lemon", "", "Song", "song", "Ｓｏｎｇ", "The Song"];
        let mut rng = Rng(seed);
        let mut rows: Vec<LibraryTrackRow> = (0..n)
            .map(|i| {
                let artist = rng.pick(&artists);
                let album_artist = if rng.next().is_multiple_of(5) { artist } else { rng.pick(&album_artists) };
                db_row(&format!("/lib/{:03}/{}.flac", rng.next() % 50, i), rng.pick(&titles), artist, rng.pick(&albums), album_artist)
            })
            .collect();
        // Fisher-Yates
        for i in (1..rows.len()).rev() {
            let j = (rng.next() % (i as u64 + 1)) as usize;
            rows.swap(i, j);
        }
        rows
    }

    fn paths(rows: &[TrackRow]) -> Vec<String> {
        rows.iter().map(|r| r.path.to_string_lossy().into_owned()).collect()
    }

    /// The index with its worker's results replaced by a channel the test feeds.
    fn fed_index() -> (LibraryIndex, Sender<Done>) {
        let mut index = LibraryIndex::new(egui::Context::default(), false);
        let (tx, rx) = crossbeam_channel::unbounded();
        index.worker.rx = rx;
        (index, tx)
    }

    /// Checks everything the prebuilt keys feed against the reference computed from scratch.
    fn assert_matches_reference(index: &LibraryIndex) {
        let fresh = build_keys(&index.rows);
        // Rows are in the reference order (already sorted: the identity).
        let order = reference_default_order(&index.rows, &index.owners);
        assert!(order.iter().enumerate().all(|(i, &j)| i == j), "library order differs from the reference");
        // Keys stayed aligned with their rows through every permutation and patch.
        assert_eq!(index.keys.len(), index.rows.len());
        for (i, (k, f)) in index.keys.iter().zip(&fresh).enumerate() {
            assert_eq!((&k.title, &k.artist, &k.album), (&f.title, &f.artist, &f.album), "row {i}");
            assert_eq!(k.title_sort.cmp(&f.title_sort), std::cmp::Ordering::Equal, "row {i}");
            assert_eq!(k.artist_sort.cmp(&f.artist_sort), std::cmp::Ordering::Equal, "row {i}");
            assert_eq!(k.album_sort.cmp(&f.album_sort), std::cmp::Ordering::Equal, "row {i}");
            assert_eq!(k.genre_sort.cmp(&f.genre_sort), std::cmp::Ordering::Equal, "row {i} genre");
        }
        assert_eq!(index.owner_sort.len(), index.rows.len());
        // Album rows in the reference (collate) order.
        for rows in index.album_rows.values() {
            let r = &index.rows;
            let mut expected = rows.clone();
            expected.sort_by(|&a, &b| {
                let ka = (r[a].disc_no.unwrap_or(0), r[a].track_no.unwrap_or(u32::MAX));
                let kb = (r[b].disc_no.unwrap_or(0), r[b].track_no.unwrap_or(u32::MAX));
                ka.cmp(&kb).then_with(|| collate(&r[a].title, &r[b].title)).then_with(|| r[a].path.cmp(&r[b].path))
            });
            assert_eq!(*rows, expected);
        }
        // Search and every sort column of the table give the same view on the shared keys.
        use crate::presentation::ui::actions::{SortColumn, SortSpec};
        use crate::presentation::ui::views::search::filter_and_sort_with_keys;
        for column in [SortColumn::Index, SortColumn::Title, SortColumn::Artist, SortColumn::Album, SortColumn::Year, SortColumn::Genre] {
            for query in ["", "yoasobi", "song", "the book"] {
                let spec = SortSpec { column, descending: false };
                assert_eq!(
                    filter_and_sort_with_keys(&index.rows, &index.keys, query, spec),
                    filter_and_sort_with_keys(&index.rows, &fresh, query, spec),
                    "{column:?} {query:?}"
                );
            }
        }
    }

    #[test]
    fn prebuilt_keys_give_the_reference_order_on_a_shuffled_library() {
        let db = shuffled_fixture(600, 0x9e37_79b9_7f4a_7c15);
        // Reference: the old path, keys built from the rows.
        let (ref_rows, ref_owners): (Vec<TrackRow>, Vec<String>) = db.clone().into_iter().map(row_from_db).unzip();
        let reference: Vec<String> =
            reference_default_order(&ref_rows, &ref_owners).into_iter().map(|i| ref_rows[i].path.to_string_lossy().into_owned()).collect();

        let (mut index, tx) = fed_index();
        tx.send(Done::Rows(Box::new(LoadedRows::new(db)))).unwrap();
        assert!(index.poll());
        assert_eq!(paths(&index.rows), reference, "byte-identical default order");
        assert_matches_reference(&index);

        // Details batches: track / disc numbers move rows, genres change the genre key.
        let all = paths(&index.rows);
        let mut rng = Rng(7);
        let genres = ["J-Pop", "Rock", "rock", "", "Ｊ－ＰＯＰ"];
        for batch in all.chunks(150) {
            let details: Vec<(String, TrackDetails)> = batch
                .iter()
                .map(|p| {
                    let d = TrackDetails {
                        duration_ms: Some(rng.next() % 400_000),
                        year: (!rng.next().is_multiple_of(3)).then(|| 1990 + (rng.next() % 30) as i32),
                        genre: Some(rng.pick(&genres).to_string()).filter(|g| !g.is_empty()),
                        track_no: (!rng.next().is_multiple_of(4)).then(|| (rng.next() % 15) as u32),
                        disc_no: rng.next().is_multiple_of(3).then(|| (rng.next() % 3) as u32),
                    };
                    (p.clone(), d)
                })
                .collect();
            let revision = index.revision;
            tx.send(Done::Details(details)).unwrap();
            assert!(index.poll());
            assert_eq!(index.revision, revision + 1);
            assert_matches_reference(&index);
        }
        // Rewriting a genre (a re-probed file) patches its key again.
        let first = all[0].clone();
        tx.send(Done::Details(vec![(first, TrackDetails { genre: Some("Ambient".into()), ..Default::default() })])).unwrap();
        assert!(index.poll());
        assert_matches_reference(&index);
    }

    #[test]
    fn rows_and_details_in_one_poll_stay_aligned() {
        let db = shuffled_fixture(200, 42);
        let first = db[0].path.clone();
        let (mut index, tx) = fed_index();
        tx.send(Done::Rows(Box::new(LoadedRows::new(db)))).unwrap();
        tx.send(Done::Details(vec![(first.clone(), TrackDetails { genre: Some("Jazz".into()), track_no: Some(1), ..Default::default() })])).unwrap();
        assert!(index.poll());
        assert_eq!(index.display_row(&first).genre, "Jazz");
        assert_matches_reference(&index);
    }

    #[test]
    fn probed_rows_outside_the_library_do_not_rebuild_it() {
        let (mut index, tx) = fed_index();
        tx.send(Done::Rows(Box::new(LoadedRows::new(shuffled_fixture(20, 3))))).unwrap();
        assert!(index.poll());
        let (revision, extra) = (index.revision, index.extra_revision);
        let row = TrackRow { path: "/elsewhere/a.mp3".into(), title: "Probed".into(), ..Default::default() };
        tx.send(Done::Extra(vec![row])).unwrap();
        assert!(!index.poll(), "library rows unchanged");
        assert_eq!(index.revision, revision);
        assert_eq!(index.extra_revision, extra + 1);
        assert_eq!(index.display_row("/elsewhere/a.mp3").title, "Probed");
    }
}
