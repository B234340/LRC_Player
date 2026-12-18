//! Album art from online catalogues when the playing track's own artwork is small or missing.
//!
//! When "Fetch better album art" is on (off by default) and the Now Playing cover was made
//! from an image whose short side is under [`LOW_RES_SIDE`] px (a small embedded picture or
//! cover file), or the track has no artwork at all, the album title + artist are looked up once per album and session
//! (`online_cover`: iTunes Search API, then MusicBrainz + Cover Art Archive). A found cover is
//! kept only when it decodes and is clearly larger ([`MIN_FETCHED_SIDE`] px and more than the
//! current one), and is saved to `data/cache/online_covers/<key>.<ext>`; the audio files and
//! their folders are never changed. Albums without a usable cover are remembered there too
//! (`<key>.miss`) and not looked up again for [`MISS_RETRY`]. Network errors are not
//! remembered (tried again next session).
//!
//! A cached cover is used for the Now Playing page (cover, sharper copy and backdrop), the
//! desktop lyrics window and the OS media overlay, only while the setting is on.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crossbeam_channel::{Receiver, TryRecvError};
use eframe::egui;
use lrc_player_application::config::Language;
use lrc_player_application::infrastructure::artwork::online_cover::{self, CoverQuery, CoverSource};

use crate::presentation::app::artwork_loader::{OnlineArt, ALBUM_COVER_CANDIDATES};
use crate::presentation::app::library_index::LibraryIndex;
use crate::presentation::app::GuiApp;

/// Artwork whose source is smaller than this (short side, px) gets a lookup.
pub(crate) const LOW_RES_SIDE: u32 = 600;
/// A downloaded cover smaller than this (short side, px) is not worth using.
const MIN_FETCHED_SIDE: u32 = 800;
/// Size asked from the iTunes artwork server (the Now Playing page shows up to 2048 px).
pub(crate) const REQUEST_SIDE: u32 = 2048;
/// How long a "no usable cover" result stops new lookups of the album.
const MISS_RETRY: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Cached covers (and miss markers) kept at most; the oldest are deleted beyond this. Large
/// enough for a bulk run over a big library (`cover_batch.rs`) not to evict its own results.
const MAX_CACHED: usize = 5000;
const COVER_EXTS: [&str; 3] = ["jpg", "png", "webp"];

/// Result of a lookup (computed on the worker, including writing the cache file).
#[derive(Debug)]
pub(crate) enum CoverOutcome {
    Saved { path: PathBuf, side: u32, source: CoverSource },
    /// No catalogue has a matching album with artwork.
    NotFound,
    /// Found, but not larger than what the track has (or not a readable image).
    NotLarger { side: u32 },
}

pub(crate) struct CoverJob {
    track: String,
    key: String,
    rx: Receiver<Result<CoverOutcome, String>>,
}

/// `data/cache/online_covers` next to the executable.
pub(crate) fn online_covers_dir() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.join("data").join("cache").join("online_covers"))
}

/// Cache key of an album: its normalized artist and title (so "BLUE HOUR (Deluxe)" and
/// "Blue Hour" share a cover). `None` when either is missing (nothing is looked up).
pub(crate) fn cover_key(artist: Option<&str>, album: Option<&str>) -> Option<String> {
    let query = CoverQuery { artist: artist?.to_owned(), album: album?.to_owned() };
    if !query.is_searchable() {
        return None;
    }
    let id = format!("{}\n{}", online_cover::normalize_name(&query.artist), online_cover::normalize_name(&query.album));
    Some(blake3::hash(id.as_bytes()).to_hex()[..24].to_string())
}

/// The cached cover of `key`, if any.
pub(crate) fn cached_cover(dir: &Path, key: &str) -> Option<PathBuf> {
    COVER_EXTS.iter().map(|ext| dir.join(format!("{key}.{ext}"))).find(|p| p.is_file())
}

fn miss_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.miss"))
}

/// Whether `key` was looked up without a usable result less than [`MISS_RETRY`] ago.
pub(crate) fn recent_miss(dir: &Path, key: &str, now: SystemTime) -> bool {
    std::fs::metadata(miss_path(dir, key))
        .and_then(|m| m.modified())
        .is_ok_and(|at| now.duration_since(at).map_or(true, |age| age < MISS_RETRY))
}

pub(crate) fn mark_miss(dir: &Path, key: &str) {
    if std::fs::create_dir_all(dir).is_ok() {
        let _ = std::fs::write(miss_path(dir, key), b"");
        prune(dir, MAX_CACHED);
    }
}

/// Keeps a downloaded cover when it decodes and is larger than `current_side` (and at least
/// [`MIN_FETCHED_SIDE`]); otherwise records a miss.
pub(crate) fn store_cover(dir: &Path, key: &str, bytes: &[u8], current_side: u32, source: CoverSource) -> Result<CoverOutcome, String> {
    let side = image::load_from_memory(bytes).map(|img| img.width().min(img.height())).unwrap_or(0);
    if side < MIN_FETCHED_SIDE.max(current_side.saturating_add(1)) {
        mark_miss(dir, key);
        return Ok(CoverOutcome::NotLarger { side });
    }
    let ext = match image::guess_format(bytes) {
        Ok(image::ImageFormat::Png) => "png",
        Ok(image::ImageFormat::WebP) => "webp",
        _ => "jpg",
    };
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join(format!("{key}.{ext}"));
    // Written under a temporary name and renamed, so a reader never sees half a file.
    let tmp = dir.join(format!("{key}.{ext}.tmp"));
    std::fs::write(&tmp, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
    let _ = std::fs::remove_file(miss_path(dir, key));
    prune(dir, MAX_CACHED);
    Ok(CoverOutcome::Saved { path, side, source })
}

/// Deletes the oldest files so that at most `keep` remain.
fn prune(dir: &Path, keep: usize) {
    let Ok(read) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(SystemTime, PathBuf)> = read
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x != "tmp"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort();
    for (_, path) in &files[..files.len() - keep] {
        let _ = std::fs::remove_file(path);
    }
}

/// The downloaded cover of the album (`artist`, `album`) for a thumbnail request; `dir` is
/// [`GuiApp::online_art_dir`] (`None` while the setting is off: then nothing).
pub(crate) fn online_art(dir: Option<&Path>, artist: &str, album: &str) -> OnlineArt {
    let Some(dir) = dir else { return OnlineArt::default() };
    let Some(key) = cover_key(Some(artist), Some(album)) else { return OnlineArt::default() };
    OnlineArt { path: cached_cover(dir, &key), key: Some(key) }
}

/// What an album card of the library album `key` asks the artwork loader for: the track files
/// searched for its cover and its downloaded cover (keyed by its first track's artist + album,
/// like the playback lookup).
pub(crate) fn album_art_request(library: &LibraryIndex, key: &str, dir: Option<&Path>) -> (Vec<String>, OnlineArt) {
    let online = library.album_rows(key).first().map_or_else(OnlineArt::default, |&i| {
        let row = &library.rows[i];
        online_art(dir, &row.artist, &row.album)
    });
    (library.album_paths(key, ALBUM_COVER_CANDIDATES), online)
}

/// iTunes store countries to search, the UI language's first.
pub(crate) fn countries(language: Language) -> [&'static str; 2] {
    match language {
        Language::Ja => ["JP", "US"],
        _ => ["US", "JP"],
    }
}

impl GuiApp {
    /// Cover cache folder (none without persistence, e.g. in tests).
    pub(crate) fn online_covers_dir(&self) -> Option<PathBuf> {
        if self.persist { online_covers_dir() } else { None }
    }

    /// Cover cache folder for thumbnails: `None` while the setting is off (downloaded covers are
    /// shown only while it is on) or without persistence.
    pub(crate) fn online_art_dir(&self) -> Option<PathBuf> {
        if self.config.fetch_artwork_online { self.online_covers_dir() } else { None }
    }

    /// The downloaded cover of the playing track's album, when the setting is on and one is
    /// cached.
    pub(crate) fn cached_online_cover(&self) -> Option<PathBuf> {
        if !self.config.fetch_artwork_online {
            return None;
        }
        let key = cover_key(self.play_artist.as_deref(), self.play_album.as_deref())?;
        cached_cover(&self.online_covers_dir()?, &key)
    }

    /// Shows `path` as the playing track's artwork (the current cover stays until it is ready).
    pub(crate) fn use_online_cover(&mut self, path: PathBuf) {
        self.play_online_cover = Some(path.clone());
        self.artwork.request_play_artwork(&self.play_path, Some(path));
    }

    /// The playing track's artwork is small and could be replaced: returns the album key.
    fn better_cover_wanted(&self) -> Option<String> {
        let wanted = self.config.fetch_artwork_online
            && !self.play_path.is_empty()
            // Tags of files outside the library arrive with the probe.
            && self.lyrics_discovered_for == self.play_path
            && self.play_online_cover.is_none()
            // Small artwork, or none at all (0).
            && self.play_art_source_side.is_some_and(|s| s < LOW_RES_SIDE);
        if !wanted {
            return None;
        }
        cover_key(self.play_artist.as_deref(), self.play_album.as_deref()).filter(|k| !self.ui.cover_tried.contains(k))
    }

    /// Starts a lookup when the playing track's artwork is small, and applies finished ones
    /// (called every frame).
    pub(crate) fn poll_cover_fetch(&mut self, ctx: &egui::Context) {
        if let Some(job) = &self.ui.cover_job {
            let result = match job.rx.try_recv() {
                Ok(r) => r,
                Err(TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(300));
                    return;
                }
                Err(TryRecvError::Disconnected) => Err("worker stopped".to_string()),
            };
            let job = self.ui.cover_job.take().expect("checked");
            self.apply_cover_fetch(&job.track, &job.key, result);
            return;
        }
        let Some(key) = self.better_cover_wanted() else { return };
        self.ui.cover_tried.insert(key.clone());
        let Some(dir) = self.online_covers_dir() else { return };
        if let Some(path) = cached_cover(&dir, &key) {
            self.use_online_cover(path);
            return;
        }
        if recent_miss(&dir, &key, SystemTime::now()) {
            return;
        }
        let query = CoverQuery {
            artist: self.play_artist.clone().unwrap_or_default(),
            album: self.play_album.clone().unwrap_or_default(),
        };
        let current_side = self.play_art_source_side.unwrap_or(0);
        let countries = countries(self.config.language);
        let (tx, rx) = crossbeam_channel::bounded(1);
        let wake = ctx.clone();
        let job_key = key.clone();
        let spawned = std::thread::Builder::new().name("cover-fetch".into()).spawn(move || {
            let outcome = match online_cover::fetch(&query, &countries, REQUEST_SIDE) {
                Ok(Some(found)) => store_cover(&dir, &job_key, &found.bytes, current_side, found.source),
                Ok(None) => {
                    mark_miss(&dir, &job_key);
                    Ok(CoverOutcome::NotFound)
                }
                Err(e) => Err(format!("{e:#}")),
            };
            let _ = tx.send(outcome);
            wake.request_repaint();
        });
        if spawned.is_ok() {
            self.ui.cover_job = Some(CoverJob { track: self.play_path.clone(), key, rx });
        }
    }

    pub(crate) fn apply_cover_fetch(&mut self, track: &str, key: &str, result: Result<CoverOutcome, String>) {
        match result {
            Ok(CoverOutcome::Saved { path, side, source }) => {
                tracing::info!("album art: {side} px cover from {source:?} for {track}");
                self.artwork.forget_online_key(key);
                // Still the same album playing (the track may have changed to another of it).
                let same_album = cover_key(self.play_artist.as_deref(), self.play_album.as_deref()).as_deref() == Some(key);
                if self.config.fetch_artwork_online && same_album && self.play_online_cover.is_none() {
                    self.use_online_cover(path);
                }
            }
            Ok(CoverOutcome::NotLarger { side }) => tracing::info!("album art: the cover found ({side} px) is not larger, for {track}"),
            Ok(CoverOutcome::NotFound) => tracing::info!("album art: no matching album found for {track}"),
            Err(err) => tracing::warn!("album art lookup failed: {err}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(w, h, image::Rgb([10, 20, 30]));
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80).encode_image(&img).unwrap();
        out
    }

    #[test]
    fn keys_ignore_case_and_editions_and_need_both_names() {
        let a = cover_key(Some("SORAMICHI"), Some("Blue Hour (Deluxe Edition)")).unwrap();
        assert_eq!(Some(a.clone()), cover_key(Some("soramichi"), Some("ＢＬＵＥ ＨＯＵＲ")));
        assert_ne!(Some(a), cover_key(Some("soramichi"), Some("Red Hour")));
        assert!(cover_key(None, Some("Blue Hour")).is_none());
        assert!(cover_key(Some("Artist"), Some("  ")).is_none());
    }

    #[test]
    fn only_clearly_larger_covers_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let key = "k";
        // Too small to be worth it: a miss is recorded.
        let out = store_cover(dir.path(), key, &jpeg(640, 640), 300, CoverSource::ITunes).unwrap();
        assert!(matches!(out, CoverOutcome::NotLarger { side: 640 }));
        assert!(cached_cover(dir.path(), key).is_none());
        assert!(recent_miss(dir.path(), key, SystemTime::now()));
        // Not an image.
        assert!(matches!(store_cover(dir.path(), key, b"<html>", 300, CoverSource::ITunes).unwrap(), CoverOutcome::NotLarger { side: 0 }));
        // Large: saved, the miss is forgotten.
        let out = store_cover(dir.path(), key, &jpeg(1000, 900), 300, CoverSource::CoverArtArchive).unwrap();
        let CoverOutcome::Saved { path, side, .. } = out else { panic!("{out:?}") };
        assert_eq!(side, 900);
        assert_eq!(cached_cover(dir.path(), key), Some(path.clone()));
        assert_eq!(path.extension().unwrap(), "jpg");
        assert!(!recent_miss(dir.path(), key, SystemTime::now()));
        assert!(!dir.path().join("k.jpg.tmp").exists());
    }

    #[test]
    fn misses_expire() {
        let dir = tempfile::tempdir().unwrap();
        mark_miss(dir.path(), "k");
        let later = SystemTime::now() + MISS_RETRY + Duration::from_secs(60);
        assert!(recent_miss(dir.path(), "k", SystemTime::now()));
        assert!(!recent_miss(dir.path(), "k", later));
        assert!(!recent_miss(dir.path(), "other", SystemTime::now()));
    }

    #[test]
    fn the_cache_stays_bounded() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            std::fs::write(dir.path().join(format!("{i}.miss")), b"").unwrap();
        }
        prune(dir.path(), 3);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn lookups_are_opt_in_and_only_for_small_or_missing_artwork() {
        use crate::presentation::app::tests::test_app;
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        app.play_path = dir.path().join("song.flac").to_string_lossy().into_owned();
        app.play_artist = Some("Artist".into());
        app.play_album = Some("Album".into());
        app.lyrics_discovered_for = app.play_path.clone();
        app.play_art_source_side = Some(300);
        assert!(!app.config.fetch_artwork_online);
        assert!(app.better_cover_wanted().is_none(), "off by default");

        app.config.fetch_artwork_online = true;
        let key = app.better_cover_wanted().expect("small artwork, setting on");
        for side in [LOW_RES_SIDE, 1400] {
            app.play_art_source_side = Some(side);
            assert!(app.better_cover_wanted().is_none(), "large enough: {side}");
        }
        app.play_art_source_side = Some(0);
        assert!(app.better_cover_wanted().is_some(), "no artwork at all");
        app.play_art_source_side = None;
        assert!(app.better_cover_wanted().is_none(), "artwork not loaded yet");
        app.play_art_source_side = Some(300);
        app.play_album = None;
        assert!(app.better_cover_wanted().is_none(), "album unknown");
        app.play_album = Some("Album".into());
        app.ui.cover_tried.insert(key);
        assert!(app.better_cover_wanted().is_none(), "once per album and session");
        // Without persistence (tests) nothing is started or written.
        app.ui.cover_tried.clear();
        app.poll_cover_fetch(&ctx);
        assert!(app.ui.cover_job.is_none());
    }

    #[test]
    fn a_found_cover_replaces_the_small_one_for_the_same_album_only() {
        use crate::presentation::app::tests::test_app;
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        app.config.fetch_artwork_online = true;
        app.play_path = dir.path().join("song.flac").to_string_lossy().into_owned();
        app.play_artist = Some("Artist".into());
        app.play_album = Some("Album".into());
        let cover = dir.path().join("cover.jpg");
        let saved = || Ok(CoverOutcome::Saved { path: cover.clone(), side: 1400, source: CoverSource::ITunes });
        let track = app.play_path.clone();

        app.apply_cover_fetch(&track, "another album", saved());
        assert!(app.play_online_cover.is_none());
        let key = cover_key(Some("Artist"), Some("Album")).unwrap();
        app.apply_cover_fetch(&track, &key, saved());
        assert_eq!(app.play_online_cover.as_deref(), Some(cover.as_path()));
    }
}
