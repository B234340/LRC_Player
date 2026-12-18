//! Background artwork loading for list rows, the album grid and the Now Playing page
//! (cover + blurred backdrop made with `make_backdrop` on the worker).
//!
//! Before: every visible row scanned its folder (`read_dir` + stats) on every frame, the
//! egui temp-data texture cache was deep-cloned on each lookup, album covers were decoded
//! at full resolution on the UI thread (and artless albums were retried every frame), and
//! the Play tab re-probed the audio file every frame when a track had no artwork.
//!
//! Now:
//! * one worker thread resolves cover files (directory listings cached per folder), probes
//!   embedded pictures, decodes and downscales; the UI thread only uploads finished RGBA
//!   images (`ctx.load_texture`) and requests a repaint when results arrive;
//! * results are cached per track / album, **including negative results** ("no artwork"),
//!   so nothing is retried until the library changes ([`ArtworkLoader::clear`]);
//! * textures are shared per source image (many tracks of an album share `cover.jpg`) and
//!   evicted least-recently-used beyond a budget;
//! * row and album thumbnails of large JPEG covers are decoded already downscaled in the DCT
//!   (`decode_jpeg_scaled`, ~1.7–1.9x faster); the play artwork and row thumbnails are
//!   mipmapped, since they are drawn well below their pixel size;
//! * the worker serves the newest request first and drops stale backlog when the user
//!   scrolls quickly;
//! * the Now Playing page may ask for a sharper copy of the current cover
//!   ([`ArtworkLoader::play_artwork_hires`], 1536 / 2048 px) when the cover is shown larger
//!   than 1024 physical px; only one such texture exists and it is dropped shortly after
//!   the page stops asking (page left, window shrunk, track changed);
//! * the Play-tab artwork may come from a larger cover downloaded for the album
//!   (`cover_fetch.rs`), passed with the request; the size of the source it was made from is
//!   reported back ([`PlayArtwork::source_side`]) so a small cover can be replaced;
//! * queue thumbnails and album cards use that downloaded cover too ([`OnlineArt`], passed
//!   with the request) when the album's own artwork is small or missing; their slots are
//!   rebuilt when a cover is downloaded for the album ([`ArtworkLoader::forget_online_key`]).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use crossbeam_channel::{Receiver, Sender};
use eframe::egui;
use image::{imageops::FilterType, DynamicImage, GenericImageView};

use super::cover_fetch::LOW_RES_SIDE;
use crate::presentation::ui::views::make_backdrop;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, StandardVisualKey};
use symphonia::core::probe::Hint;
use symphonia::default::get_probe;

/// Max side of list-row thumbnails (rows are ~50-70 px; 2x for HiDPI).
const ROW_THUMB_SIDE: u32 = 128;
/// Max side of album-grid covers (cards are ~194 px).
const ALBUM_THUMB_SIDE: u32 = 256;
/// Max side of the Play-tab artwork.
const PLAY_ART_SIDE: u32 = 1024;
/// Intermediate and max side of the on-demand sharper Now Playing artwork (16 MiB RGBA).
const PLAY_ART_HIRES_MID: u32 = 1536;
const PLAY_ART_HIRES_MAX: u32 = 2048;
/// Frames the sharper artwork survives without being asked for (then it is freed).
const HIRES_GRACE_FRAMES: u64 = 30;
/// Textures drawn smaller than their pixel size (the 1024 px play artwork at 40–160 pt in the
/// transport bar, queue card and desktop lyrics; 128 px row thumbnails at 36 pt): trilinear
/// mipmaps instead of aliased bilinear minification. glow only (egui-wgpu ignores it).
const MIPMAPPED: egui::TextureOptions = egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear));
/// Texture budget for row/album thumbnails before LRU eviction.
const MAX_TEXTURES: usize = 384;
/// Backlog limit; older requests are dropped (they are re-requested when visible again).
const MAX_PENDING_JOBS: usize = 256;
/// Cached directory listings on the worker.
const MAX_DIR_CACHE: usize = 1024;

/// Lookup order for a track's artwork.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArtworkMode {
    /// Cover file next to the track only.
    FileOnly,
    /// Cover file, then embedded picture.
    FileFirst,
    /// Embedded picture, then cover file.
    #[allow(dead_code)]
    EmbeddedFirst,
}

/// How many track files of an album are searched for its cover.
pub(crate) const ALBUM_COVER_CANDIDATES: usize = 32;

type TrackKey = (String, ArtworkMode);

/// The downloaded cover of a track's or album card's album, passed with thumbnail requests.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct OnlineArt {
    /// Cache key of the album (`cover_fetch::cover_key`): the thumbnail is rebuilt when a cover
    /// is downloaded for it ([`ArtworkLoader::forget_online_key`]).
    pub(crate) key: Option<String>,
    /// The cached cover, when the setting is on and one exists; used when the album's own
    /// artwork is under [`LOW_RES_SIDE`] px or missing.
    pub(crate) path: Option<PathBuf>,
}

/// Thumbnail slots that depend on an album's downloaded cover.
#[derive(Default)]
struct OnlineSlots {
    tracks: Vec<TrackKey>,
    albums: Vec<String>,
}

enum Job {
    /// `online`: the album's downloaded cover (used when its own artwork is small or missing).
    Track { key: TrackKey, online: Option<PathBuf> },
    /// Cover of the album `key` (title + owner), searched in these track files.
    Album { key: String, tracks: Vec<String>, online: Option<PathBuf> },
    /// `online`: a downloaded cover tried before the track's own artwork.
    Play { track: String, online: Option<PathBuf> },
    PlayHires { track: String, side: u32, online: Option<PathBuf> },
    ClearCaches,
}

enum Done {
    /// The source is already uploaded (worker-side bookkeeping); just link it.
    TrackLinked { key: TrackKey, source: String },
    TrackDecoded { key: TrackKey, source: String, image: egui::ColorImage },
    TrackMissing { key: TrackKey },
    TrackDropped { key: TrackKey },
    Album { key: String, image: Option<egui::ColorImage> },
    AlbumDropped { key: String },
    Play {
        track: String,
        regular: Option<egui::ColorImage>,
        blur: Option<egui::ColorImage>,
        /// Short side of the source image (0 = no artwork).
        source_side: u32,
        /// The downloaded cover was used (the track's own artwork is small).
        used_online: bool,
    },
    /// `image` is `None` when the source is not larger than the regular Play artwork.
    PlayHires { track: String, side: u32, image: Option<egui::ColorImage> },
    PlayHiresDropped { track: String, side: u32 },
}

enum TrackSlot {
    Pending,
    Missing,
    Source(String),
}

enum AlbumSlot {
    Pending,
    Missing,
    Ready(egui::TextureHandle, u64),
}

struct SourceTexture {
    texture: egui::TextureHandle,
    last_used: u64,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    shutdown: bool,
}

/// The sharper Now Playing artwork (see [`ArtworkLoader::play_artwork_hires`]).
struct HiresArt {
    track: String,
    /// Side requested last; `u32::MAX` once the source is known to be no larger.
    side: u32,
    pending: bool,
    texture: Option<egui::TextureHandle>,
    last_used: u64,
}

/// Side to request for a cover shown at `needed_px` physical pixels; `None` when the
/// regular 1024 px texture is sharp enough.
fn hires_side(needed_px: f32) -> Option<u32> {
    if needed_px.is_nan() || needed_px <= PLAY_ART_SIDE as f32 {
        None
    } else if needed_px <= PLAY_ART_HIRES_MID as f32 {
        Some(PLAY_ART_HIRES_MID)
    } else {
        Some(PLAY_ART_HIRES_MAX)
    }
}

/// Play-tab artwork result.
pub(crate) struct PlayArtwork {
    pub(crate) track: String,
    pub(crate) regular: Option<egui::TextureHandle>,
    /// Blurred, darkened backdrop.
    pub(crate) blur: Option<egui::TextureHandle>,
    /// Short side in pixels of the image it was made from (0 = the track has no artwork).
    pub(crate) source_side: u32,
    /// Made from the downloaded cover passed with the request (the track's own artwork is
    /// small); `false` when the track's own artwork was large enough or the file unreadable.
    pub(crate) used_online: bool,
}

/// Per-track slots by artwork mode, so a lookup borrows the track path instead of building a
/// `(String, mode)` key for every visible row every frame.
#[derive(Default)]
struct TrackSlots(HashMap<ArtworkMode, HashMap<String, TrackSlot>>);

impl TrackSlots {
    fn get(&self, track: &str, mode: ArtworkMode) -> Option<&TrackSlot> {
        self.0.get(&mode)?.get(track)
    }

    fn insert(&mut self, (track, mode): TrackKey, slot: TrackSlot) {
        self.0.entry(mode).or_default().insert(track, slot);
    }

    fn remove(&mut self, (track, mode): &TrackKey) {
        if let Some(m) = self.0.get_mut(mode) {
            m.remove(track);
        }
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

pub(crate) struct ArtworkLoader {
    queue: Arc<(Mutex<Queue>, Condvar)>,
    rx: Receiver<Done>,
    /// Sources uploaded (or being decoded) — shared with the worker to skip re-decoding.
    known_sources: Arc<Mutex<HashSet<String>>>,
    tracks: TrackSlots,
    sources: HashMap<String, SourceTexture>,
    albums: HashMap<String, AlbumSlot>,
    /// `AlbumSlot::Ready` entries in `albums` (textures held), kept in step by
    /// [`Self::set_album`] / [`Self::remove_album`].
    ready_albums: usize,
    play_result: Option<PlayArtwork>,
    /// The track whose Play-tab artwork was requested last; results for others are stale.
    play_wanted: String,
    /// Downloaded cover passed with that request (also used for the sharper copy).
    play_online: Option<PathBuf>,
    /// Slots to rebuild when a cover is downloaded for an album, by cover key.
    online_slots: HashMap<String, OnlineSlots>,
    hires: Option<HiresArt>,
    frame: u64,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl ArtworkLoader {
    pub(crate) fn new(ctx: egui::Context) -> Self {
        let queue: Arc<(Mutex<Queue>, Condvar)> = Arc::default();
        let known_sources: Arc<Mutex<HashSet<String>>> = Arc::default();
        let (tx, rx) = crossbeam_channel::unbounded();
        let worker = {
            let queue = Arc::clone(&queue);
            let known = Arc::clone(&known_sources);
            std::thread::Builder::new()
                .name("artwork-loader".into())
                .spawn(move || Worker::new(queue, known, tx, ctx).run())
                .ok()
        };
        Self {
            queue,
            rx,
            known_sources,
            tracks: TrackSlots::default(),
            sources: HashMap::new(),
            albums: HashMap::new(),
            ready_albums: 0,
            play_result: None,
            play_wanted: String::new(),
            play_online: None,
            online_slots: HashMap::new(),
            hires: None,
            frame: 0,
            worker,
        }
    }

    fn push(&self, job: Job) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut q) = lock.lock() {
            q.jobs.push_back(job);
            cvar.notify_one();
        }
    }

    /// Thumbnail for a list row; `None` while loading or when the track has no artwork.
    /// `online` (the album's downloaded cover) is only called when the thumbnail is requested.
    pub(crate) fn track_thumbnail(&mut self, track: &str, mode: ArtworkMode, online: impl FnOnce() -> OnlineArt) -> Option<egui::TextureHandle> {
        match self.tracks.get(track, mode) {
            Some(TrackSlot::Pending) | Some(TrackSlot::Missing) => return None,
            Some(TrackSlot::Source(source)) => {
                if let Some(entry) = self.sources.get_mut(source) {
                    entry.last_used = self.frame;
                    return Some(entry.texture.clone());
                }
                // Evicted: ask again.
            }
            None => {}
        }
        let key = (track.to_string(), mode);
        self.tracks.insert(key.clone(), TrackSlot::Pending);
        let online = online();
        if let Some(cover_key) = online.key {
            self.online_slots.entry(cover_key).or_default().tracks.push(key.clone());
        }
        self.push(Job::Track { key, online: online.path });
        None
    }

    /// Cover for an album card; `None` while loading or when the album has no artwork.
    /// `key` identifies the album (title + owner: two albums may share a title); `request`
    /// gives its track files and its downloaded cover, only called when the cover has to be
    /// requested.
    pub(crate) fn album_cover(&mut self, key: &str, request: impl FnOnce() -> (Vec<String>, OnlineArt)) -> Option<egui::TextureHandle> {
        match self.albums.get_mut(key) {
            Some(AlbumSlot::Ready(texture, last_used)) => {
                *last_used = self.frame;
                Some(texture.clone())
            }
            Some(_) => None,
            None => {
                self.set_album(key.to_string(), AlbumSlot::Pending);
                let (tracks, online) = request();
                if let Some(cover_key) = online.key {
                    self.online_slots.entry(cover_key).or_default().albums.push(key.to_string());
                }
                self.push(Job::Album { key: key.to_string(), tracks, online: online.path });
                None
            }
        }
    }

    /// Requests the Play-tab artwork (full + blurred) for `track`; `online` is a downloaded
    /// cover to use instead of the track's own artwork (when it decodes).
    pub(crate) fn request_play_artwork(&mut self, track: &str, online: Option<PathBuf>) {
        self.play_result = None;
        self.hires = None;
        self.play_wanted = track.to_string();
        self.play_online = online.clone();
        let (lock, cvar) = &*self.queue;
        if let Ok(mut q) = lock.lock() {
            // Only the newest request matters: an older one finishing last would otherwise
            // replace the cover of the track now playing.
            q.jobs.retain(|j| !matches!(j, Job::Play { .. }));
            q.jobs.push_back(Job::Play { track: track.to_string(), online });
            cvar.notify_one();
        }
    }

    /// Takes the finished Play-tab artwork if it belongs to `track`.
    pub(crate) fn take_play_artwork(&mut self, track: &str) -> Option<PlayArtwork> {
        match &self.play_result {
            Some(art) if art.track == track => self.play_result.take(),
            _ => None,
        }
    }

    /// Sharper artwork for the Now Playing page when the cover is shown at `needed_px`
    /// physical pixels (> 1024). Call every frame while it is needed: it is decoded once
    /// (1536 or 2048 px, never upscaled) and freed [`HIRES_GRACE_FRAMES`] frames after the
    /// last call. `None` while loading, when not needed, or when the source is not larger
    /// than the regular texture (then use the regular one).
    pub(crate) fn play_artwork_hires(&mut self, track: &str, needed_px: f32) -> Option<egui::TextureHandle> {
        let side = hires_side(needed_px)?;
        let frame = self.frame;
        if let Some(h) = self.hires.as_mut().filter(|h| h.track == track) {
            h.last_used = frame;
            if h.side < side {
                // Needs more than requested so far: ask again, keep showing the old copy.
                h.side = side;
                h.pending = true;
                let job = Job::PlayHires { track: track.to_string(), side, online: self.play_online.clone() };
                let texture = h.texture.clone();
                self.push(job);
                return texture;
            }
            return h.texture.clone();
        }
        self.hires = Some(HiresArt { track: track.to_string(), side, pending: true, texture: None, last_used: frame });
        self.push(Job::PlayHires { track: track.to_string(), side, online: self.play_online.clone() });
        None
    }

    /// Size of the sharper Now Playing texture currently held (tests).
    #[cfg(test)]
    pub(crate) fn hires_texture_size(&self) -> Option<[usize; 2]> {
        self.hires.as_ref()?.texture.as_ref().map(|t| t.size())
    }

    /// Uploads finished images. Call once per frame on the UI thread.
    pub(crate) fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(done) = self.rx.try_recv() {
            match done {
                Done::TrackLinked { key, source } => {
                    if self.sources.contains_key(&source) {
                        self.tracks.insert(key, TrackSlot::Source(source));
                    } else {
                        // Raced with eviction; it is requested again when visible.
                        self.tracks.remove(&key);
                    }
                }
                Done::TrackDecoded { key, source, image } => {
                    let texture = ctx.load_texture(format!("artwork:{source}"), image, MIPMAPPED);
                    self.sources.insert(
                        source.clone(),
                        SourceTexture {
                            texture,
                            last_used: self.frame,
                        },
                    );
                    self.tracks.insert(key, TrackSlot::Source(source));
                }
                Done::TrackMissing { key } => {
                    self.tracks.insert(key, TrackSlot::Missing);
                }
                Done::TrackDropped { key } => {
                    self.tracks.remove(&key);
                }
                Done::Album { key, image } => {
                    let slot = match image {
                        Some(image) => AlbumSlot::Ready(
                            ctx.load_texture(format!("album:{key}"), image, egui::TextureOptions::LINEAR),
                            self.frame,
                        ),
                        None => AlbumSlot::Missing,
                    };
                    self.set_album(key, slot);
                }
                Done::AlbumDropped { key } => {
                    self.remove_album(&key);
                }
                Done::Play { track, regular, blur, source_side, used_online } => {
                    let regular = regular.map(|img| {
                        ctx.load_texture("play_artwork", img, MIPMAPPED)
                    });
                    let blur = blur.map(|img| {
                        ctx.load_texture("play_artwork_blur", img, egui::TextureOptions::LINEAR)
                    });
                    if track == self.play_wanted {
                        self.play_result = Some(PlayArtwork { track, regular, blur, source_side, used_online });
                    }
                }
                Done::PlayHires { track, side, image } => {
                    let Some(h) = self.hires.as_mut().filter(|h| h.track == track && h.side == side) else {
                        continue; // stale (track changed or a larger copy was asked for)
                    };
                    h.pending = false;
                    match image {
                        Some(img) => {
                            if (img.size[0] as u32) < side {
                                // The source is smaller than asked: nothing more to gain.
                                h.side = u32::MAX;
                            }
                            h.texture = Some(ctx.load_texture("play_artwork_hires", img, egui::TextureOptions::LINEAR));
                        }
                        None => h.side = u32::MAX,
                    }
                }
                Done::PlayHiresDropped { track, side } => {
                    if self.hires.as_ref().is_some_and(|h| h.track == track && h.side == side && h.pending) {
                        self.hires = None; // asked again next frame
                    }
                }
            }
        }
    }

    fn set_album(&mut self, key: String, slot: AlbumSlot) {
        let ready = matches!(slot, AlbumSlot::Ready(..));
        let was_ready = matches!(self.albums.insert(key, slot), Some(AlbumSlot::Ready(..)));
        self.ready_albums = self.ready_albums + usize::from(ready) - usize::from(was_ready);
    }

    fn remove_album(&mut self, key: &str) {
        if matches!(self.albums.remove(key), Some(AlbumSlot::Ready(..))) {
            self.ready_albums -= 1;
        }
    }

    /// A cover was downloaded for the album `cover_key`: its queue thumbnails and album cards
    /// are requested again (and pick it up when their own artwork is small or missing).
    pub(crate) fn forget_online_key(&mut self, cover_key: &str) {
        let Some(slots) = self.online_slots.remove(cover_key) else { return };
        for key in &slots.tracks {
            self.tracks.remove(key);
        }
        for key in &slots.albums {
            self.remove_album(key);
        }
    }

    /// Advances the LRU clock and evicts textures beyond the budget.
    pub(crate) fn end_frame(&mut self) {
        self.frame += 1;
        if self.hires.as_ref().is_some_and(|h| h.last_used + HIRES_GRACE_FRAMES < self.frame) {
            self.hires = None;
        }
        debug_assert_eq!(self.ready_albums, self.albums.values().filter(|s| matches!(s, AlbumSlot::Ready(..))).count());
        let total = self.sources.len() + self.ready_albums;
        if total <= MAX_TEXTURES {
            return;
        }
        let mut excess = total - MAX_TEXTURES;
        // Oldest first; never evict what was drawn in the last two frames.
        let mut candidates: Vec<(u64, bool, String)> = self
            .sources
            .iter()
            .map(|(k, v)| (v.last_used, false, k.clone()))
            .chain(self.albums.iter().filter_map(|(k, v)| match v {
                AlbumSlot::Ready(_, used) => Some((*used, true, k.clone())),
                _ => None,
            }))
            .filter(|(used, _, _)| *used + 2 < self.frame)
            .collect();
        candidates.sort_unstable_by_key(|(used, _, _)| *used);
        let mut known = self.known_sources.lock().ok();
        for (_, is_album, key) in candidates {
            if excess == 0 {
                break;
            }
            if is_album {
                // Forget it entirely so it is reloaded when visible again (a candidate is
                // always a ready album).
                if matches!(self.albums.remove(&key), Some(AlbumSlot::Ready(..))) {
                    self.ready_albums -= 1;
                }
            } else {
                self.sources.remove(&key);
                if let Some(known) = known.as_mut() {
                    known.remove(&key);
                }
            }
            excess -= 1;
        }
    }

    /// Forgets everything (after a scan / library clear); the worker drops its folder cache.
    pub(crate) fn clear(&mut self) {
        self.hires = None;
        self.online_slots.clear();
        self.tracks.clear();
        self.sources.clear();
        self.albums.clear();
        self.ready_albums = 0;
        if let Ok(mut known) = self.known_sources.lock() {
            known.clear();
        }
        let (lock, cvar) = &*self.queue;
        if let Ok(mut q) = lock.lock() {
            // Everything but the pending Play-tab request, which is asked for only once per
            // track (dropping it would leave Now Playing without a cover).
            q.jobs.retain(|j| matches!(j, Job::Play { .. }));
            q.jobs.push_back(Job::ClearCaches);
            cvar.notify_one();
        }
    }
}

impl Drop for ArtworkLoader {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut q) = lock.lock() {
            q.shutdown = true;
            q.jobs.clear();
            cvar.notify_one();
        }
        // Not joined: a long probe/decode must not delay exit; the worker stops at its next
        // queue check (or when its result channel is gone).
        drop(self.worker.take());
    }
}

// ----------------------------------------------------------------------------------------
// Worker
// ----------------------------------------------------------------------------------------

struct DirEntryInfo {
    lower_name: String,
    path: PathBuf,
    size: u64,
}

struct Worker {
    queue: Arc<(Mutex<Queue>, Condvar)>,
    known_sources: Arc<Mutex<HashSet<String>>>,
    tx: Sender<Done>,
    ctx: egui::Context,
    dirs: HashMap<PathBuf, Arc<Vec<DirEntryInfo>>>,
    dir_order: VecDeque<PathBuf>,
}

impl Worker {
    fn new(
        queue: Arc<(Mutex<Queue>, Condvar)>,
        known_sources: Arc<Mutex<HashSet<String>>>,
        tx: Sender<Done>,
        ctx: egui::Context,
    ) -> Self {
        Self {
            queue,
            known_sources,
            tx,
            ctx,
            dirs: HashMap::new(),
            dir_order: VecDeque::new(),
        }
    }

    fn next_job(&self) -> Option<Job> {
        let (lock, cvar) = &*self.queue;
        let mut q = lock.lock().ok()?;
        loop {
            if q.shutdown {
                return None;
            }
            // Drop stale backlog (oldest first); the UI re-requests visible items.
            while q.jobs.len() > MAX_PENDING_JOBS {
                if let Some(job) = q.jobs.pop_front() {
                    let dropped = match job {
                        Job::Track { key, .. } => Some(Done::TrackDropped { key }),
                        Job::Album { key, .. } => Some(Done::AlbumDropped { key }),
                        Job::PlayHires { track, side, .. } => Some(Done::PlayHiresDropped { track, side }),
                        Job::Play { .. } | Job::ClearCaches => None,
                    };
                    if let Some(d) = dropped {
                        let _ = self.tx.send(d);
                    }
                }
            }
            // Play-tab requests first, otherwise newest first (what the user looks at now).
            if let Some(pos) = q.jobs.iter().rposition(|j| matches!(j, Job::Play { .. } | Job::ClearCaches)) {
                return q.jobs.remove(pos);
            }
            if let Some(pos) = q.jobs.iter().rposition(|j| matches!(j, Job::PlayHires { .. })) {
                return q.jobs.remove(pos);
            }
            if let Some(job) = q.jobs.pop_back() {
                return Some(job);
            }
            q = cvar.wait(q).ok()?;
        }
    }

    fn run(mut self) {
        while let Some(job) = self.next_job() {
            let done = match job {
                Job::Track { key, online } => self.load_track(key, online.as_deref()),
                Job::Album { key, tracks, online } => Done::Album { image: self.load_album(&tracks, online.as_deref()), key },
                Job::Play { track, online } => self.load_play(track, online.as_deref()),
                Job::PlayHires { track, side, online } => {
                    let image = self.load_play_hires(&track, side, online.as_deref());
                    Done::PlayHires { track, side, image }
                }
                Job::ClearCaches => {
                    self.dirs.clear();
                    self.dir_order.clear();
                    continue;
                }
            };
            if self.tx.send(done).is_err() {
                return;
            }
            self.ctx.request_repaint();
        }
    }

    fn dir_listing(&mut self, dir: &Path) -> Arc<Vec<DirEntryInfo>> {
        if let Some(listing) = self.dirs.get(dir) {
            return Arc::clone(listing);
        }
        let listing = Arc::new(list_image_files(dir));
        if self.dirs.len() >= MAX_DIR_CACHE {
            if let Some(old) = self.dir_order.pop_front() {
                self.dirs.remove(&old);
            }
        }
        self.dirs.insert(dir.to_path_buf(), Arc::clone(&listing));
        self.dir_order.push_back(dir.to_path_buf());
        listing
    }

    /// Cover file next to `track`: cover/folder/front.* first, then `<track stem>.*`;
    /// the largest file wins within a priority.
    fn cover_file(&mut self, track: &Path) -> Option<PathBuf> {
        let parent = track.parent()?;
        let stem = track.file_stem()?.to_string_lossy().to_lowercase();
        let listing = self.dir_listing(parent);
        let own = pick_cover_file(&listing, Some(&stem));
        let Some(album_dir) = album_dir_of_disc(parent) else { return own };
        let listing = self.dir_listing(album_dir);
        larger_cover(own, pick_cover_file(&listing, None))
    }

    /// Short side of a track's own artwork as `mode` would find it (headers only; 0 = none).
    fn own_side(&mut self, track: &Path, mode: ArtworkMode) -> u32 {
        let file = self.cover_file(track).map_or(0, |f| file_image_side(&f));
        if mode == ArtworkMode::FileOnly || file >= LOW_RES_SIDE {
            return file;
        }
        file.max(extract_embedded_bytes(track).map_or(0, |b| bytes_image_side(&b)))
    }

    fn load_track(&mut self, key: TrackKey, online: Option<&Path>) -> Done {
        let track = PathBuf::from(&key.0);
        let file_source = |w: &mut Worker| {
            w.cover_file(&track)
                .map(|p| (p.to_string_lossy().into_owned(), Some(p)))
        };
        let embedded_source = || (format!("embedded:{}", key.0), None::<PathBuf>);
        let mut order: Vec<Option<(String, Option<PathBuf>)>> = match key.1 {
            ArtworkMode::FileOnly => vec![file_source(self)],
            ArtworkMode::FileFirst => vec![file_source(self), Some(embedded_source())],
            ArtworkMode::EmbeddedFirst => vec![Some(embedded_source()), file_source(self)],
        };
        // The album's downloaded cover first when the track's own artwork is small or missing.
        if let Some(online) = online.filter(|_| self.own_side(&track, key.1) < LOW_RES_SIDE) {
            order.insert(0, Some((online.to_string_lossy().into_owned(), Some(online.to_path_buf()))));
        }
        for (source, file) in order.into_iter().flatten() {
            let already = self
                .known_sources
                .lock()
                .map(|mut known| !known.insert(source.clone()))
                .unwrap_or(false);
            if already {
                return Done::TrackLinked { key, source };
            }
            let image = match &file {
                Some(path) => decode_file_thumb(path, ROW_THUMB_SIDE),
                None => extract_embedded_thumb(&track, ROW_THUMB_SIDE),
            };
            match image.map(|img| to_color_image(square_thumbnail(img, ROW_THUMB_SIDE))) {
                Some(image) => return Done::TrackDecoded { key, source, image },
                None => {
                    if let Ok(mut known) = self.known_sources.lock() {
                        known.remove(&source);
                    }
                }
            }
        }
        Done::TrackMissing { key }
    }

    fn load_album(&mut self, candidates: &[String], online: Option<&Path>) -> Option<egui::ColorImage> {
        if let Some(online) = online {
            // The downloaded cover when the album's own artwork is small or missing.
            let own = candidates
                .iter()
                .find_map(|t| self.cover_file(Path::new(t)))
                .map(|f| file_image_side(&f))
                .filter(|&s| s >= LOW_RES_SIDE)
                .unwrap_or_else(|| candidates.first().map_or(0, |t| self.own_side(Path::new(t), ArtworkMode::FileFirst)));
            if own < LOW_RES_SIDE {
                if let Some(img) = decode_file_thumb(online, ALBUM_THUMB_SIDE) {
                    return Some(to_color_image(square_thumbnail(img, ALBUM_THUMB_SIDE)));
                }
            }
        }
        for location in candidates {
            if let Some(cover) = self.cover_file(Path::new(location)) {
                if let Some(img) = decode_file_thumb(&cover, ALBUM_THUMB_SIDE) {
                    return Some(to_color_image(square_thumbnail(img, ALBUM_THUMB_SIDE)));
                }
            }
        }
        let first = candidates.first()?;
        extract_embedded_thumb(Path::new(first), ALBUM_THUMB_SIDE).map(|img| to_color_image(square_thumbnail(img, ALBUM_THUMB_SIDE)))
    }

    /// Full-size Play-tab source and whether it is the downloaded cover: the larger of the
    /// track's cover file and embedded picture (the embedded one is only read when the file is
    /// smaller than the regular Play artwork), or the downloaded cover when given, readable
    /// and the track's own artwork is under [`LOW_RES_SIDE`].
    fn play_source(&mut self, track: &str, online: Option<&Path>) -> Option<(DynamicImage, bool)> {
        let path = PathBuf::from(track);
        let file = self.cover_file(&path).and_then(|cover| decode_file(&cover));
        let own = match file {
            Some(img) if short_side(&img) >= PLAY_ART_SIDE => Some(img),
            file => match (file, extract_embedded(&path)) {
                (Some(f), Some(e)) => Some(if short_side(&e) > short_side(&f) { e } else { f }),
                (f, e) => f.or(e),
            },
        };
        if own.as_ref().is_none_or(|img| short_side(img) < LOW_RES_SIDE) {
            if let Some(image) = online.and_then(decode_file) {
                return Some((image, true));
            }
        }
        own.map(|img| (img, false))
    }

    /// Sharper Now Playing cover (≤ `side`), or `None` when the source is not larger than
    /// the regular [`PLAY_ART_SIDE`] copy. Re-decodes the source (worker thread only).
    fn load_play_hires(&mut self, track: &str, side: u32, online: Option<&Path>) -> Option<egui::ColorImage> {
        let (image, _) = self.play_source(track, online)?;
        let (w, h) = image.dimensions();
        if w.min(h) <= PLAY_ART_SIDE {
            return None;
        }
        Some(to_color_image(square_thumbnail(image, side)))
    }

    fn load_play(&mut self, track: String, online: Option<&Path>) -> Done {
        let Some((image, used_online)) = self.play_source(&track, online) else {
            return Done::Play {
                track,
                regular: None,
                blur: None,
                source_side: 0,
                used_online: false,
            };
        };
        let source_side = short_side(&image);
        let regular = to_color_image(square_thumbnail(image, PLAY_ART_SIDE));
        // Small, blurred, darkened backdrop for the Now Playing page (GPU upscales it).
        let backdrop = make_backdrop(&regular);
        Done::Play {
            track,
            regular: Some(regular),
            blur: Some(backdrop),
            source_side,
            used_online,
        }
    }
}

/// Image files (jpg / jpeg / png / webp) directly in `dir`.
fn list_image_files(dir: &Path) -> Vec<DirEntryInfo> {
    let mut entries = Vec::new();
    if let Ok(read) = fs::read_dir(dir) {
        for entry in read.flatten() {
            let Some(name) = entry.file_name().to_str().map(|s| s.to_lowercase()) else {
                continue;
            };
            if !(name.ends_with(".jpg") || name.ends_with(".jpeg") || name.ends_with(".png") || name.ends_with(".webp")) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            entries.push(DirEntryInfo { lower_name: name, path: entry.path(), size: meta.len() });
        }
    }
    entries
}

/// Whether a folder name is a disc folder of a multi-disc album ("Disc 1", "CD2", "disk_01",
/// "ディスク1"): a disc word followed by a number.
pub(crate) fn is_disc_folder(name: &str) -> bool {
    let name = name.trim().to_lowercase();
    ["disc", "disk", "cd", "ディスク"].iter().any(|word| {
        name.strip_prefix(word).is_some_and(|rest| {
            rest.trim_start_matches([' ', '\u{3000}', '_', '-', '.', '#']).chars().next().is_some_and(char::is_numeric)
        })
    })
}

/// The album folder above a disc folder (`Album/Disc 1` → `Album`), where multi-disc albums
/// usually keep their `cover.jpg`.
pub(crate) fn album_dir_of_disc(dir: &Path) -> Option<&Path> {
    dir.file_name().and_then(|n| n.to_str()).filter(|n| is_disc_folder(n))?;
    dir.parent()
}

/// Cover file of `track` without the worker's folder cache (see [`Worker::cover_file`]):
/// `cover` / `folder` / `front` or `<stem>.*` next to it, else `cover` / `folder` / `front`
/// in the album folder when the track sits in a disc folder.
pub(crate) fn find_cover_file(track: &Path) -> Option<PathBuf> {
    let parent = track.parent()?;
    let stem = track.file_stem()?.to_string_lossy().to_lowercase();
    let own = pick_cover_file(&list_image_files(parent), Some(&stem));
    let Some(album_dir) = album_dir_of_disc(parent) else { return own };
    larger_cover(own, pick_cover_file(&list_image_files(album_dir), None))
}

/// A disc folder's own cover or the album folder's, whichever has more pixels (header only):
/// disc folders often hold only the 200 px `Folder.jpg` Windows Media Player made, next to a
/// full-size `cover.jpg` one level up. The disc's own wins a tie (a disc-specific cover).
fn larger_cover(disc: Option<PathBuf>, album: Option<PathBuf>) -> Option<PathBuf> {
    match (disc, album) {
        (Some(d), Some(a)) => Some(if file_image_side(&a) > file_image_side(&d) { a } else { d }),
        (d, a) => d.or(a),
    }
}

/// Short side (px) of an image file from its header; 0 when unreadable.
pub(crate) fn file_image_side(path: &Path) -> u32 {
    image::io::Reader::open(path)
        .ok()
        .and_then(|r| r.with_guessed_format().ok())
        .and_then(|r| r.into_dimensions().ok())
        .map_or(0, |(w, h)| w.min(h))
}

/// Short side (px) of encoded image bytes from their header; 0 when unreadable.
pub(crate) fn bytes_image_side(bytes: &[u8]) -> u32 {
    image::io::Reader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|r| r.into_dimensions().ok())
        .map_or(0, |(w, h)| w.min(h))
}

fn short_side(image: &DynamicImage) -> u32 {
    image.width().min(image.height())
}

/// The cover file among `listing`: `cover` / `folder` / `front` first, then (with `stem`, a
/// lowercased file stem) a picture named like the track; the largest file among equals.
fn pick_cover_file(listing: &[DirEntryInfo], stem: Option<&str>) -> Option<PathBuf> {
    let mut best: Option<(u8, u64, &PathBuf)> = None;
    for entry in listing {
        let (base, _ext) = entry.lower_name.rsplit_once('.').unwrap_or((&entry.lower_name, ""));
        let priority = if matches!(base, "cover" | "folder" | "front") {
            1
        } else if Some(base) == stem {
            2
        } else {
            continue;
        };
        let better = match best {
            None => true,
            Some((bp, bs, _)) => priority < bp || (priority == bp && entry.size > bs),
        };
        if better {
            best = Some((priority, entry.size, &entry.path));
        }
    }
    best.map(|(_, _, p)| p.clone())
}

/// Short side (px) of the artwork the Now Playing page would show for `track` without a
/// downloaded cover (the larger of its cover file and embedded picture, as in
/// `Worker::play_source`), read from the image headers only; 0 when it has none. Blocking: for
/// worker threads (bulk album-art lookup).
pub(crate) fn own_artwork_side(track: &Path) -> u32 {
    let from_file = find_cover_file(track).map_or(0, |cover| file_image_side(&cover));
    if from_file >= PLAY_ART_SIDE {
        return from_file;
    }
    from_file.max(extract_embedded_bytes(track).map_or(0, |b| bytes_image_side(&b)))
}

fn decode_file(path: &Path) -> Option<DynamicImage> {
    image::io::Reader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()
}

/// [`decode_file`] for a thumbnail of `target` px: a large JPEG is decoded already downscaled
/// ([`decode_jpeg_scaled`]); anything else (or a JPEG that cannot be scaled) is decoded in full
/// exactly as `decode_file` does (format from the content, else from the extension).
fn decode_file_thumb(path: &Path, target: u32) -> Option<DynamicImage> {
    let bytes = fs::read(path).ok()?;
    if let Some(image) = decode_jpeg_scaled(&bytes, target) {
        return Some(image);
    }
    let mut reader = image::io::Reader::new(std::io::Cursor::new(&bytes));
    if let Ok(format) = image::ImageFormat::from_path(path) {
        reader.set_format(format);
    }
    reader.with_guessed_format().ok()?.decode().ok()
}

/// JPEG only: decodes with the DCT-domain downscale (1/2, 1/4 or 1/8) that still leaves the
/// short side at least `2 * target` px, so the Triangle downscale in [`square_thumbnail`] keeps
/// its quality. `None` (decode it in full instead) for anything else: not a JPEG, a short side
/// under `4 * target` (little to gain), lossless JPEG (whose decoder ignores the scale), or any
/// decoding error.
fn decode_jpeg_scaled(bytes: &[u8], target: u32) -> Option<DynamicImage> {
    use image::{codecs::jpeg::JpegDecoder, ImageDecoder};
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 || target == 0 {
        return None;
    }
    if jpeg_is_lossless(bytes)? {
        return None;
    }
    let mut decoder = JpegDecoder::new(std::io::Cursor::new(bytes)).ok()?;
    let (w, h) = decoder.dimensions();
    let short = u64::from(w.min(h).max(1));
    let want = 2 * u64::from(target);
    if short < 2 * want {
        return None;
    }
    // The decoder picks the smallest scale at which EITHER axis reaches the request, so ask for
    // the aspect-correct size whose short side is `want`.
    let rw = (want * u64::from(w)).div_ceil(short).min(u64::from(u16::MAX)) as u16;
    let rh = (want * u64::from(h)).div_ceil(short).min(u64::from(u16::MAX)) as u16;
    decoder.scale(rw, rh).ok()?;
    // image 0.24 panics (instead of failing) when the decoded size differs from the scaled
    // size it announced (lossless JPEG is filtered above; this guards any other such case),
    // which would end the artwork worker for the session. Fall back to the full decode instead.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| DynamicImage::from_decoder(decoder))).ok()?.ok()
}

/// Whether the frame header of a JPEG is lossless (SOF3 / SOF7 / SOF11 / SOF15), walking the
/// marker segments up to the first scan. `None` when the header cannot be read.
fn jpeg_is_lossless(bytes: &[u8]) -> Option<bool> {
    let mut i = 2; // after SOI
    loop {
        if *bytes.get(i)? != 0xFF {
            return None;
        }
        // Fill bytes before the marker.
        while *bytes.get(i)? == 0xFF {
            i += 1;
        }
        let marker = bytes[i];
        i += 1;
        match marker {
            0xC3 | 0xC7 | 0xCB | 0xCF => return Some(true),
            // Any other frame header, or the first scan: not lossless.
            0xC0..=0xC2 | 0xC5 | 0xC6 | 0xC9 | 0xCA | 0xCD | 0xCE | 0xDA => return Some(false),
            // Standalone markers (no length).
            0x01 | 0xD0..=0xD7 => {}
            0xD8 | 0xD9 => return None,
            _ => {
                let len = usize::from(u16::from_be_bytes([*bytes.get(i)?, *bytes.get(i + 1)?]));
                if len < 2 {
                    return None;
                }
                i += len;
            }
        }
    }
}

/// Front cover (or the largest picture) embedded in an audio file.
pub(crate) fn extract_embedded(path: &Path) -> Option<DynamicImage> {
    image::load_from_memory(&extract_embedded_bytes(path)?).ok()
}

/// [`extract_embedded`] for a thumbnail of `target` px (see [`decode_file_thumb`]).
fn extract_embedded_thumb(path: &Path, target: u32) -> Option<DynamicImage> {
    let bytes = extract_embedded_bytes(path)?;
    decode_jpeg_scaled(&bytes, target).or_else(|| image::load_from_memory(&bytes).ok())
}

/// Encoded bytes of the front cover (or the largest picture) embedded in an audio file.
pub(crate) fn extract_embedded_bytes(path: &Path) -> Option<Vec<u8>> {
    let src = File::open(path).ok()?;
    let mss = MediaSourceStream::new(Box::new(src), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mut probe = get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .ok()?;
    let pick = |visuals: &[symphonia::core::meta::Visual]| -> Option<Vec<u8>> {
        visuals
            .iter()
            .find(|v| v.usage == Some(StandardVisualKey::FrontCover))
            .or_else(|| {
                visuals.iter().max_by_key(|v| {
                    v.dimensions
                        .map(|d| d.width.saturating_mul(d.height))
                        .unwrap_or(0)
                })
            })
            .map(|v| v.data.to_vec())
    };
    // ID3v2 (MP3) lives in the probe metadata; others in the format metadata.
    let mut data = probe
        .metadata
        .get()
        .and_then(|m| m.current().and_then(|rev| pick(rev.visuals())));
    if data.is_none() {
        let mut format = probe.format;
        let meta = format.metadata();
        data = meta.current().and_then(|rev| pick(rev.visuals()));
    }
    data
}

/// Center-crops to a square and downscales to at most `max_side`.
fn square_thumbnail(image: DynamicImage, max_side: u32) -> DynamicImage {
    let (w, h) = image.dimensions();
    let side = w.min(h);
    let cropped = if w != h {
        image.crop_imm((w - side) / 2, (h - side) / 2, side, side)
    } else {
        image
    };
    if side > max_side {
        cropped.resize_exact(max_side, max_side, FilterType::Triangle)
    } else {
        cropped
    }
}

fn to_color_image(image: DynamicImage) -> egui::ColorImage {
    let rgba = image.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disc_folders_are_recognised() {
        for name in ["Disc 1", "DISC2", "disc_01", "Disk 3", "CD1", "cd 2", "CD-1", "Disc 1 - Live", "ディスク1", "Disc １"] {
            assert!(is_disc_folder(name), "{name}");
        }
        for name in ["Discography", "CDs", "Disco Hits", "1", "Bonus", "cd", "Disc One"] {
            assert!(!is_disc_folder(name), "{name}");
        }
    }

    #[test]
    fn multi_disc_albums_use_the_cover_of_the_album_folder() {
        let dir = tempfile::tempdir().unwrap();
        let album = dir.path().join("繁殖");
        for disc in ["Disc 1", "Disc 2", "Extras"] {
            std::fs::create_dir_all(album.join(disc)).unwrap();
            std::fs::write(album.join(disc).join("01.flac"), b"x").unwrap();
        }
        let cover = album.join("cover.jpg");
        std::fs::write(&cover, b"jpg").unwrap();
        assert_eq!(find_cover_file(&album.join("Disc 1/01.flac")), Some(cover.clone()));
        assert_eq!(find_cover_file(&album.join("Disc 2/01.flac")), Some(cover.clone()));
        assert_eq!(find_cover_file(&album.join("Extras/01.flac")), None, "only disc folders look one level up");
        // A cover of the disc itself wins.
        let disc_cover = album.join("Disc 2/folder.png");
        std::fs::write(&disc_cover, b"png").unwrap();
        assert_eq!(find_cover_file(&album.join("Disc 2/01.flac")), Some(disc_cover));
        // The cached worker lookup follows the same rule.
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut worker = Worker::new(Arc::default(), Arc::default(), tx, egui::Context::default());
        assert_eq!(worker.cover_file(&album.join("Disc 1/01.flac")), Some(cover));
    }

    /// `Album/cover.jpg` 1500 px, `Album/Disc 1/Folder.jpg` 200 px (made by Windows Media
    /// Player) and `AlbumArtSmall.jpg` 75 px: the album folder's large cover is used, and a
    /// downloaded cover does not replace it.
    #[test]
    fn a_small_disc_folder_jpg_does_not_hide_the_large_album_cover() {
        let dir = tempfile::tempdir().unwrap();
        let album = dir.path().join("繁殖");
        let disc = album.join("Disc 1");
        std::fs::create_dir_all(&disc).unwrap();
        let save = |path: &Path, side: u32, rgb: [u8; 3]| image::RgbImage::from_pixel(side, side, image::Rgb(rgb)).save(path).unwrap();
        let cover = album.join("cover.jpg");
        save(&cover, 1500, [200, 0, 0]);
        save(&disc.join("Folder.jpg"), 200, [0, 200, 0]);
        save(&disc.join("AlbumArtSmall.jpg"), 75, [0, 0, 200]);
        let track = disc.join("01. 歯車.flac");
        std::fs::write(&track, b"x").unwrap();

        assert_eq!(find_cover_file(&track), Some(cover.clone()));
        assert_eq!(own_artwork_side(&track), 1500);
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut worker = Worker::new(Arc::default(), Arc::default(), tx, egui::Context::default());
        assert_eq!(worker.cover_file(&track), Some(cover));

        let online = dir.path().join("online.png");
        save(&online, 2048, [9, 9, 9]);
        let Done::Play { source_side, used_online, regular, .. } = worker.load_play(track.to_string_lossy().into_owned(), Some(&online)) else { panic!() };
        assert_eq!((source_side, used_online), (1500, false), "the track's own large cover wins");
        let px = regular.unwrap().pixels[0];
        assert!(px.r() > 150 && px.g() < 50, "{px:?}");
        // Sharper copy from the same 1500 px cover.
        assert_eq!(worker.load_play_hires(&track.to_string_lossy(), 1536, Some(&online)).unwrap().size, [1500, 1500]);

        // A disc-specific cover at least as large as the album's still wins.
        save(&disc.join("cover.png"), 1500, [0, 0, 255]);
        assert_eq!(find_cover_file(&track), Some(disc.join("cover.png")));
    }

    /// Album cards and queue thumbnails use the album's downloaded cover when its own artwork
    /// is small or missing, and keep a large own cover.
    #[test]
    fn thumbnails_use_the_downloaded_cover_only_for_small_or_missing_art() {
        let dir = tempfile::tempdir().unwrap();
        let save = |path: &Path, side: u32, rgb: [u8; 3]| image::RgbImage::from_pixel(side, side, image::Rgb(rgb)).save(path).unwrap();
        let online = dir.path().join("online.png");
        save(&online, 900, [0, 0, 255]);
        let blue = egui::Color32::from_rgb(0, 0, 255);
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut worker = Worker::new(Arc::default(), Arc::default(), tx, egui::Context::default());
        for (name, own, expect_online) in [("small", Some(300), true), ("large", Some(800), false), ("none", None, true)] {
            let album = dir.path().join(name);
            std::fs::create_dir_all(&album).unwrap();
            if let Some(side) = own {
                save(&album.join("cover.png"), side, [255, 0, 0]);
            }
            let track = album.join("01.flac").to_string_lossy().into_owned();
            let card = worker.load_album(std::slice::from_ref(&track), Some(&online));
            assert_eq!(card.map(|c| c.pixels[0] == blue), Some(expect_online), "album {name}");
            assert!(worker.load_album(std::slice::from_ref(&track), None).is_some() == own.is_some(), "without download: {name}");
            match worker.load_track((track.clone(), ArtworkMode::FileFirst), Some(&online)) {
                Done::TrackDecoded { source, image, .. } => {
                    assert_eq!(source == online.to_string_lossy(), expect_online, "track {name}");
                    assert_eq!(image.pixels[0] == blue, expect_online);
                }
                Done::TrackLinked { source, .. } => assert!(expect_online && source == online.to_string_lossy(), "shared source: {name}"),
                _ => panic!("track {name}: no thumbnail"),
            }
        }
    }

    #[test]
    fn a_downloaded_cover_rebuilds_the_albums_thumbnails() {
        let ctx = egui::Context::default();
        let mut loader = ArtworkLoader::new(ctx);
        let art = || OnlineArt { key: Some("k".into()), path: None };
        loader.album_cover("album", || (vec![], art()));
        loader.track_thumbnail("/m/t.flac", ArtworkMode::FileFirst, art);
        loader.album_cover("other", || (vec![], OnlineArt::default()));
        assert!(loader.albums.contains_key("album") && loader.tracks.get("/m/t.flac", ArtworkMode::FileFirst).is_some());
        loader.forget_online_key("unknown");
        assert!(loader.albums.contains_key("album"));
        loader.forget_online_key("k");
        assert!(!loader.albums.contains_key("album"), "requested again when drawn");
        assert!(loader.tracks.get("/m/t.flac", ArtworkMode::FileFirst).is_none());
        assert!(loader.albums.contains_key("other"), "other albums keep theirs");
    }

    #[test]
    fn hires_side_policy() {
        assert_eq!(hires_side(0.0), None);
        assert_eq!(hires_side(f32::NAN), None);
        assert_eq!(hires_side(1024.0), None);
        assert_eq!(hires_side(1025.0), Some(1536));
        assert_eq!(hires_side(1536.0), Some(1536));
        assert_eq!(hires_side(1537.0), Some(2048));
        assert_eq!(hires_side(5000.0), Some(2048));
    }

    #[test]
    fn albums_with_the_same_title_get_their_own_covers() {
        let root = std::env::temp_dir().join(format!("lrc_covers_{}", std::process::id()));
        let mut tracks = Vec::new();
        for (artist, color) in [("queen", [255u8, 0, 0, 255]), ("abba", [0, 0, 255, 255])] {
            let dir = root.join(artist).join("Greatest Hits");
            std::fs::create_dir_all(&dir).unwrap();
            image::RgbaImage::from_pixel(8, 8, image::Rgba(color)).save(dir.join("cover.png")).unwrap();
            tracks.push(vec![dir.join("01.flac").to_string_lossy().into_owned()]);
        }
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut worker = Worker::new(Arc::default(), Arc::default(), tx, egui::Context::default());
        let queen = worker.load_album(&tracks[0], None).expect("cover of the first album");
        let abba = worker.load_album(&tracks[1], None).expect("cover of the second album");
        assert_ne!(queen.pixels[0], abba.pixels[0], "same title, different albums: different covers");
        assert_eq!(queen.pixels[0], egui::Color32::from_rgb(255, 0, 0));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_the_latest_play_artwork_request_counts() {
        let root = std::env::temp_dir().join(format!("lrc_play_art_{}", std::process::id()));
        let mut tracks = Vec::new();
        for (name, color) in [("a", [255u8, 0, 0, 255]), ("b", [0, 0, 255, 255]), ("c", [0, 255, 0, 255])] {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            image::RgbaImage::from_pixel(8, 8, image::Rgba(color)).save(dir.join("cover.png")).unwrap();
            tracks.push(dir.join("t.flac").to_string_lossy().into_owned());
        }
        let ctx = egui::Context::default();
        let mut loader = ArtworkLoader::new(ctx.clone());
        // A fast skip through three tracks, then a library reload in the middle of it.
        loader.request_play_artwork(&tracks[0], None);
        loader.request_play_artwork(&tracks[1], None);
        loader.clear();
        loader.request_play_artwork(&tracks[2], None);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut got = None;
        while got.is_none() && std::time::Instant::now() < deadline {
            loader.poll(&ctx);
            assert!(
                loader.play_result.as_ref().is_none_or(|art| art.track == tracks[2]),
                "a stale result replaced the cover of the track now playing"
            );
            got = loader.take_play_artwork(&tracks[2]);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(got.is_some(), "the cover of the newest track arrives");
        // Older results that may still be in flight are ignored.
        std::thread::sleep(std::time::Duration::from_millis(200));
        loader.poll(&ctx);
        assert!(loader.play_result.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_downloaded_cover_replaces_the_tracks_own_and_sizes_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        image::RgbaImage::from_pixel(300, 300, image::Rgba([255, 0, 0, 255])).save(dir.path().join("cover.png")).unwrap();
        let online = dir.path().join("online.png");
        image::RgbaImage::from_pixel(1200, 1000, image::Rgba([0, 0, 255, 255])).save(&online).unwrap();
        let track = dir.path().join("t.flac").to_string_lossy().into_owned();
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut worker = Worker::new(Arc::default(), Arc::default(), tx, egui::Context::default());

        let Done::Play { source_side, regular, .. } = worker.load_play(track.clone(), None) else { panic!() };
        assert_eq!(source_side, 300, "the small cover file");
        assert_eq!(regular.unwrap().pixels[0], egui::Color32::from_rgb(255, 0, 0));

        let Done::Play { source_side, regular, used_online, .. } = worker.load_play(track.clone(), Some(&online)) else { panic!() };
        assert_eq!((source_side, used_online), (1000, true), "the track's own cover is small");
        let regular = regular.unwrap();
        assert_eq!(regular.size, [1000, 1000]);
        assert_eq!(regular.pixels[0], egui::Color32::from_rgb(0, 0, 255));
        // Sharper copy from the downloaded cover too (the small file alone has none).
        assert!(worker.load_play_hires(&track, 1536, None).is_none());
        assert!(worker.load_play_hires(&track, 1536, Some(&online)).is_none(), "1000 px is not above 1024");

        // An unreadable download falls back to the track's own artwork.
        let broken = dir.path().join("broken.jpg");
        std::fs::write(&broken, b"not an image").unwrap();
        let Done::Play { source_side, .. } = worker.load_play(track, Some(&broken)) else { panic!() };
        assert_eq!(source_side, 300);

        let Done::Play { source_side, regular, .. } = worker.load_play(dir.path().join("x/none.flac").to_string_lossy().into_owned(), None) else { panic!() };
        assert_eq!((source_side, regular.is_none()), (0, true), "no artwork");
        drop(rx);
    }

    #[test]
    fn clear_keeps_a_pending_play_request() {
        let ctx = egui::Context::default();
        let mut loader = ArtworkLoader::new(ctx);
        {
            let (lock, cvar) = &*loader.queue;
            let mut q = lock.lock().unwrap();
            q.jobs.push_back(Job::Play { track: "x".into(), online: None });
            q.jobs.push_back(Job::Album { key: "k".into(), tracks: vec![], online: None });
            cvar.notify_one();
        }
        loader.clear();
        let (lock, _) = &*loader.queue;
        let q = lock.lock().unwrap();
        assert!(!q.jobs.iter().any(|j| matches!(j, Job::Album { .. })), "list jobs are dropped");
        // (The worker may already have taken the Play job; if not, it must still be queued.)
        assert!(q.jobs.iter().all(|j| matches!(j, Job::Play { .. } | Job::ClearCaches)));
    }

    #[test]
    fn square_thumbnail_never_upscales() {
        let img = DynamicImage::new_rgba8(1400, 1200);
        assert_eq!(square_thumbnail(img.clone(), 2048).dimensions(), (1200, 1200));
        assert_eq!(square_thumbnail(img, 1024).dimensions(), (1024, 1024));
    }

    /// A smooth gradient with some detail, encoded as JPEG (quality 90).
    fn jpeg_bytes(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbImage::from_fn(w, h, |x, y| {
            image::Rgb([(x * 255 / w) as u8, (y * 255 / h) as u8, (((x / 37) + (y / 23)) % 2 * 160) as u8])
        });
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90).encode_image(&img).unwrap();
        out
    }

    fn temp_file(name: &str, bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        (dir, path)
    }

    #[test]
    fn wide_jpeg_thumbnails_keep_their_full_size() {
        // 3:1 cover: a square scale request would stop at 1/8 (375 x 125) and the row thumbnail
        // would come out 125 px. The aspect-correct request keeps the short side >= 256.
        let bytes = jpeg_bytes(3000, 1000);
        let scaled = decode_jpeg_scaled(&bytes, ROW_THUMB_SIDE).expect("a large JPEG is decoded scaled");
        assert_eq!(scaled.dimensions(), (1500, 500), "1/2 scale: the smallest with a short side >= 2 x 128");
        let (_dir, path) = temp_file("cover.jpg", &bytes);
        let thumb = square_thumbnail(decode_file_thumb(&path, ROW_THUMB_SIDE).unwrap(), ROW_THUMB_SIDE);
        assert_eq!(thumb.dimensions(), (ROW_THUMB_SIDE, ROW_THUMB_SIDE));

        // Same picture as the full decode, within JPEG noise.
        let full = square_thumbnail(decode_file(&path).unwrap(), ROW_THUMB_SIDE).to_rgb8();
        let thumb = thumb.to_rgb8();
        let diff: u64 = full.as_raw().iter().zip(thumb.as_raw()).map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
        let mean = diff as f64 / full.as_raw().len() as f64;
        assert!(mean < 4.0, "mean abs difference {mean}");
    }

    #[test]
    fn scaled_decode_only_when_it_pays() {
        // Short side under 4 x target: decoded in full.
        assert!(decode_jpeg_scaled(&jpeg_bytes(1000, 1000), ALBUM_THUMB_SIDE).is_none());
        let s = decode_jpeg_scaled(&jpeg_bytes(1024, 1024), ALBUM_THUMB_SIDE).expect("4 x target");
        assert_eq!(s.dimensions(), (512, 512));
        let s = decode_jpeg_scaled(&jpeg_bytes(3000, 3000), ROW_THUMB_SIDE).expect("large");
        assert!(s.width() >= 2 * ROW_THUMB_SIDE && s.width() < 3000, "{:?}", s.dimensions());
        // Tall covers too.
        let s = decode_jpeg_scaled(&jpeg_bytes(800, 2400), ROW_THUMB_SIDE).unwrap();
        assert!(s.width() >= 2 * ROW_THUMB_SIDE, "{:?}", s.dimensions());
    }

    #[test]
    fn corrupt_jpegs_fall_back_to_the_full_decode() {
        let good = jpeg_bytes(2000, 1500);
        let mut truncated = good.clone();
        truncated.truncate(good.len() * 3 / 5);
        let mut scrambled = good.clone();
        let mid = scrambled.len() / 2;
        for b in &mut scrambled[mid..mid + 64] {
            *b ^= 0x5A;
        }
        let header_only = good[..40].to_vec();
        let garbage = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x02, 0x13, 0x37, 0x00];
        for (name, bytes) in [("truncated", &truncated[..]), ("scrambled", &scrambled[..]), ("header", &header_only[..]), ("garbage", &garbage[..])] {
            let (_dir, path) = temp_file("cover.jpg", bytes);
            // Never "no artwork" where the plain decode finds a picture.
            assert_eq!(decode_file_thumb(&path, ROW_THUMB_SIDE).is_some(), decode_file(&path).is_some(), "{name}");
        }
        // A JPEG whose header cannot be walked is decoded in full.
        let mut bad_segment = good[..2].to_vec();
        bad_segment.extend_from_slice(&[0xFF, 0xE1, 0x00, 0x01]); // APP1 with an impossible length
        bad_segment.extend_from_slice(&good[2..]);
        assert!(decode_jpeg_scaled(&bad_segment, ROW_THUMB_SIDE).is_none());
    }

    #[test]
    fn lossless_jpegs_are_never_scaled() {
        // SOI, an APP1 segment whose payload contains FF C3, then the frame header.
        let header = |sof: u8| {
            let mut b = vec![0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0x06, 0xFF, 0xC3, 0xFF, 0xC3];
            b.extend_from_slice(&[0xFF, 0xFF, sof, 0x00, 0x0B, 0x08, 0x10, 0x00, 0x10, 0x00, 0x01, 0x01, 0x11, 0x00]);
            b.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);
            b
        };
        for sof in [0xC3, 0xC7, 0xCB, 0xCF] {
            assert_eq!(jpeg_is_lossless(&header(sof)), Some(true), "{sof:#x}");
            assert!(decode_jpeg_scaled(&header(sof), 1).is_none());
        }
        for sof in [0xC0, 0xC1, 0xC2] {
            assert_eq!(jpeg_is_lossless(&header(sof)), Some(false), "{sof:#x}");
        }
        assert_eq!(jpeg_is_lossless(&header(0xC3)[..8]), None, "truncated header");
        assert_eq!(jpeg_is_lossless(&jpeg_bytes(64, 64)), Some(false));
    }

    #[test]
    fn other_formats_decode_unchanged() {
        let img = image::RgbaImage::from_fn(3000, 1000, |x, y| image::Rgba([(x % 251) as u8, (y % 241) as u8, 7, 255]));
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageOutputFormat::Png).unwrap();
        assert!(decode_jpeg_scaled(&png, ROW_THUMB_SIDE).is_none());
        let (_dir, path) = temp_file("cover.png", &png);
        let thumb = decode_file_thumb(&path, ROW_THUMB_SIDE).unwrap();
        let full = decode_file(&path).unwrap();
        assert_eq!(thumb.dimensions(), (3000, 1000));
        assert_eq!(thumb.to_rgba8().as_raw(), full.to_rgba8().as_raw());
    }
}
