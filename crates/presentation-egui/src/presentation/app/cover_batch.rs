//! Bulk download of larger album art for every library album whose own artwork is small
//! (Settings → 表示 → 「アルバムアートをまとめて取得」).
//!
//! - **Same albums, same cache as playback:** albums are the library's distinct (artist, album)
//!   pairs, keyed with [`cover_key`] exactly like the Now Playing lookup (`cover_fetch.rs`), so
//!   a cover saved here is found when a track of the album plays. Covers go to
//!   `data/cache/online_covers`; music files are never changed.
//! - **Which albums:** those whose artwork (cover file next to the track, else the embedded
//!   picture; read from the image header only) is under [`LOW_RES_SIDE`] px, or that have no
//!   artwork at all, as in the single lookup. Albums with a cached cover, or
//!   looked up without success less than 30 days ago, are skipped.
//! - **Explicit action, setting on:** the row is enabled only while "Fetch better album art"
//!   is on (covers are shown only then), and nothing is sent until the dialog is confirmed.
//! - **Worker:** ONE background thread looks up one album at a time, at most one lookup per
//!   [`MIN_INTERVAL`] (iTunes allows about 20 searches a minute). Lookups use
//!   [`online_cover::fetch_strict`], so a failed request is an error, never a "not found"
//!   remembered for 30 days. Rate limiting / server errors (HTTP 403 / 429 / 5xx) back off
//!   and retry the album; after [`MAX_CONSECUTIVE_FAILURES`] failed lookups in a row the run
//!   stops with the last error. Cancel wakes the worker from any wait at once.
//!
//! The run itself ([`run_cover_batch`]) only talks to a [`CoverIo`], so tests drive it
//! without network or timing.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use eframe::egui::{self, Sense, Ui, Vec2};
use lrc_player_application::infrastructure::artwork::online_cover::{self, CoverQuery, FoundCover};

use crate::presentation::app::artwork_loader::own_artwork_side;
use crate::presentation::app::cover_fetch::{cached_cover, countries, cover_key, mark_miss, recent_miss, store_cover, CoverOutcome, LOW_RES_SIDE, REQUEST_SIDE};
use crate::presentation::app::GuiApp;
use crate::presentation::ui::{
    format::format_count,
    i18n::Tr,
    icons::paint_icon,
    theme,
    views::{settings_row, TrackRow},
    widgets::{button, dialog, dialog_text, stepped_spinner_default, ButtonKind, DialogButton, DialogResult, DialogSpec},
    Icon, Page,
};

/// Minimum time between the starts of two lookups (a lookup is 1–6 requests, mostly iTunes).
pub(crate) const MIN_INTERVAL: Duration = Duration::from_secs(3);
/// Lookups that failed in a row before the run gives up.
pub(crate) const MAX_CONSECUTIVE_FAILURES: u32 = 5;
/// Retries of one album after rate limiting / a server error, waiting `BUSY_BACKOFF * 2^n`.
const BUSY_RETRIES: u32 = 3;
const BUSY_BACKOFF: Duration = Duration::from_secs(15);
const BUSY_BACKOFF_MAX: Duration = Duration::from_secs(120);
/// Pause after a network failure (times the failures in a row).
const NETWORK_BACKOFF: Duration = Duration::from_secs(3);
/// Tracks of an album probed for artwork (the first one that has any counts).
const PROBE_TRACKS: usize = 3;

// ---------------------------------------------------------------------------------------------
// Candidates
// ---------------------------------------------------------------------------------------------

/// One album to look up.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AlbumItem {
    pub key: String,
    pub query: CoverQuery,
    /// Short side of the album's own artwork (px, < [`LOW_RES_SIDE`]; 0 = none).
    pub side: u32,
}

/// The library's albums, sorted by what a run would do with them.
#[derive(Debug, Clone, Default)]
pub(crate) struct AlbumCandidates {
    /// Albums a run looks up.
    pub items: Vec<AlbumItem>,
    /// A larger cover is already downloaded.
    pub cached: usize,
    /// Looked up without success in the last 30 days.
    pub recent: usize,
}

/// Groups `rows` into albums (by [`cover_key`]; tracks without artist or album are left out)
/// and checks each album's cache state and artwork size. Blocking (reads files).
pub(crate) fn find_candidates(rows: &[TrackRow], dir: &Path, now: SystemTime, side_of: &mut dyn FnMut(&Path) -> u32) -> AlbumCandidates {
    let mut order: Vec<String> = Vec::new();
    let mut albums: HashMap<String, (CoverQuery, Vec<&Path>)> = HashMap::new();
    for row in rows {
        let Some(key) = cover_key(Some(&row.artist), Some(&row.album)) else { continue };
        let entry = albums.entry(key.clone()).or_insert_with(|| {
            order.push(key);
            (CoverQuery { artist: row.artist.clone(), album: row.album.clone() }, Vec::new())
        });
        if entry.1.len() < PROBE_TRACKS {
            entry.1.push(&row.path);
        }
    }
    let mut out = AlbumCandidates::default();
    for key in order {
        let (query, tracks) = albums.remove(&key).expect("grouped above");
        if cached_cover(dir, &key).is_some() {
            out.cached += 1;
            continue;
        }
        if recent_miss(dir, &key, now) {
            out.recent += 1;
            continue;
        }
        let side = tracks.iter().map(|t| side_of(t)).find(|&s| s > 0).unwrap_or(0);
        if side < LOW_RES_SIDE {
            out.items.push(AlbumItem { key, query, side });
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Run
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CoverCounts {
    pub total: usize,
    pub done: usize,
    pub saved: usize,
    pub not_found: usize,
    /// Found, but not larger than the album's own artwork.
    pub not_larger: usize,
    pub errors: usize,
    /// Got a cover or a miss meanwhile (e.g. from playback), not looked up.
    pub skipped: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CoverEnd {
    Completed,
    Cancelled,
    Aborted(String),
}

#[derive(Debug)]
pub(crate) enum CoverEvent {
    Progress(CoverCounts),
    Saved { key: String, path: PathBuf },
    Finished(CoverCounts, CoverEnd),
}

/// What the run needs from the outside world.
pub(crate) trait CoverIo {
    fn fetch(&mut self, query: &CoverQuery) -> Result<Option<FoundCover>, String>;
    /// Waits `d`; `false` when cancelled meanwhile.
    fn wait(&mut self, d: Duration) -> bool;
    fn cancelled(&mut self) -> bool;
    fn min_interval(&self) -> Duration {
        MIN_INTERVAL
    }
}

/// Rate limiting (iTunes answers 403) or a server error: worth waiting and retrying.
fn is_busy(err: &str) -> bool {
    ["HTTP 403", "HTTP 429", "HTTP 5"].iter().any(|m| err.contains(m))
}

/// Looks up `items` one by one, saving covers into `dir` (see the module docs).
pub(crate) fn run_cover_batch(items: &[AlbumItem], dir: &Path, io: &mut dyn CoverIo, emit: &mut dyn FnMut(CoverEvent)) -> (CoverCounts, CoverEnd) {
    let mut c = CoverCounts { total: items.len(), ..Default::default() };
    let mut last_start: Option<Instant> = None;
    let mut failures = 0u32;
    let end = 'items: {
        for item in items {
            if io.cancelled() {
                break 'items CoverEnd::Cancelled;
            }
            if cached_cover(dir, &item.key).is_some() || recent_miss(dir, &item.key, SystemTime::now()) {
                c.skipped += 1;
                c.done += 1;
                emit(CoverEvent::Progress(c));
                continue;
            }
            let mut busy_retries = 0;
            loop {
                if let Some(at) = last_start {
                    let left = io.min_interval().saturating_sub(at.elapsed());
                    if !left.is_zero() && !io.wait(left) {
                        break 'items CoverEnd::Cancelled;
                    }
                }
                last_start = Some(Instant::now());
                match io.fetch(&item.query) {
                    Ok(Some(found)) => {
                        failures = 0;
                        match store_cover(dir, &item.key, &found.bytes, item.side, found.source) {
                            Ok(CoverOutcome::Saved { path, side, source }) => {
                                tracing::info!("album art (bulk): {side} px cover from {source:?} for {} / {}", item.query.artist, item.query.album);
                                c.saved += 1;
                                emit(CoverEvent::Saved { key: item.key.clone(), path });
                            }
                            Ok(_) => c.not_larger += 1,
                            // The cache folder is not writable: every album would fail.
                            Err(e) => break 'items CoverEnd::Aborted(e),
                        }
                    }
                    Ok(None) => {
                        failures = 0;
                        mark_miss(dir, &item.key);
                        c.not_found += 1;
                    }
                    Err(err) => {
                        let busy = is_busy(&err);
                        if busy && busy_retries < BUSY_RETRIES {
                            let pause = (BUSY_BACKOFF * 2u32.pow(busy_retries)).min(BUSY_BACKOFF_MAX);
                            busy_retries += 1;
                            tracing::warn!("album art (bulk): {err}; retrying in {} s", pause.as_secs());
                            if !io.wait(pause) {
                                break 'items CoverEnd::Cancelled;
                            }
                            continue;
                        }
                        tracing::warn!("album art (bulk) lookup failed for {} / {}: {err}", item.query.artist, item.query.album);
                        c.errors += 1;
                        failures += 1;
                        if failures >= MAX_CONSECUTIVE_FAILURES {
                            c.done += 1;
                            emit(CoverEvent::Progress(c));
                            break 'items CoverEnd::Aborted(err);
                        }
                        if !busy && !io.wait(NETWORK_BACKOFF * failures) {
                            break 'items CoverEnd::Cancelled;
                        }
                    }
                }
                break;
            }
            c.done += 1;
            emit(CoverEvent::Progress(c));
        }
        CoverEnd::Completed
    };
    emit(CoverEvent::Finished(c, end.clone()));
    (c, end)
}

pub(crate) type CoverFetchFn = Box<dyn FnMut(&CoverQuery) -> Result<Option<FoundCover>, String> + Send>;

struct LiveIo {
    cancel: Receiver<()>,
    cancelled: bool,
    fetch: CoverFetchFn,
    interval: Duration,
}

impl CoverIo for LiveIo {
    fn fetch(&mut self, query: &CoverQuery) -> Result<Option<FoundCover>, String> {
        (self.fetch)(query)
    }

    fn wait(&mut self, d: Duration) -> bool {
        if self.cancelled {
            return false;
        }
        match self.cancel.recv_timeout(d) {
            Err(RecvTimeoutError::Timeout) => true,
            // Cancel sent, or the app dropped the job.
            _ => {
                self.cancelled = true;
                false
            }
        }
    }

    fn cancelled(&mut self) -> bool {
        if !self.cancelled && !matches!(self.cancel.try_recv(), Err(TryRecvError::Empty)) {
            self.cancelled = true;
        }
        self.cancelled
    }

    fn min_interval(&self) -> Duration {
        self.interval
    }
}

// ---------------------------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------------------------

struct CoverJob {
    /// Dropping it (or sending) cancels the worker.
    cancel: Option<Sender<()>>,
    rx: Receiver<CoverEvent>,
    counts: CoverCounts,
}

/// State of the bulk album-art download (in `UiState`).
#[derive(Default)]
pub(crate) struct CoverBatch {
    count: Option<(u64, AlbumCandidates)>,
    counting: Option<(u64, Receiver<AlbumCandidates>)>,
    generation: u64,
    /// Hash of the library's (path, artist, album) and the library revision it was made for.
    library_hash: (u64, u64),
    job: Option<CoverJob>,
    /// The confirmation dialog is open.
    pub(crate) confirm: bool,
    /// Result of the last run (shown under the row).
    last: Option<(CoverCounts, CoverEnd)>,
}

impl GuiApp {
    fn cover_count_key(&mut self) -> u64 {
        use std::hash::{Hash, Hasher};
        let revision = self.library.revision;
        if self.ui.cover_batch.library_hash.1 != revision {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            for r in self.library.rows.iter() {
                (&r.path, &r.artist, &r.album).hash(&mut h);
            }
            self.ui.cover_batch.library_hash = (h.finish(), revision);
        }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (self.ui.cover_batch.library_hash.0, self.ui.cover_batch.generation).hash(&mut h);
        h.finish()
    }

    /// The albums a run would look up (`None` while they are counted). Starts the count on a
    /// worker when the library changed (call while the row is shown).
    pub(crate) fn album_candidates(&mut self, ctx: &egui::Context) -> Option<&AlbumCandidates> {
        let key = self.cover_count_key();
        let b = &self.ui.cover_batch;
        let stale = b.count.as_ref().is_none_or(|(k, _)| *k != key);
        if stale && b.counting.is_none() && b.job.is_none() && self.library.loaded {
            if let Some(dir) = self.online_covers_dir() {
                let rows: Arc<Vec<TrackRow>> = self.library.rows.clone();
                let (tx, rx) = crossbeam_channel::bounded(1);
                let wake = ctx.clone();
                let spawned = std::thread::Builder::new().name("cover-count".into()).spawn(move || {
                    let found = find_candidates(&rows, &dir, SystemTime::now(), &mut |p| own_artwork_side(p));
                    let _ = tx.send(found);
                    wake.request_repaint();
                });
                if spawned.is_ok() {
                    self.ui.cover_batch.counting = Some((key, rx));
                }
            }
        }
        self.ui.cover_batch.count.as_ref().map(|(_, c)| c)
    }

    /// `Some((counts, stopping))` while a run is going.
    pub(crate) fn cover_batch_progress(&self) -> Option<(CoverCounts, bool)> {
        self.ui.cover_batch.job.as_ref().map(|j| (j.counts, j.cancel.is_none()))
    }

    /// Starts the run for the counted albums (after the confirmation).
    pub(crate) fn start_cover_batch(&mut self, ctx: &egui::Context) {
        let countries = countries(self.config.language);
        let fetch: CoverFetchFn = Box::new(move |q: &CoverQuery| online_cover::fetch_strict(q, &countries, REQUEST_SIDE).map_err(|e| format!("{e:#}")));
        self.start_cover_batch_with(ctx, fetch, MIN_INTERVAL);
    }

    pub(crate) fn start_cover_batch_with(&mut self, ctx: &egui::Context, fetch: CoverFetchFn, interval: Duration) {
        if self.ui.cover_batch.job.is_some() {
            return;
        }
        let Some((_, found)) = &self.ui.cover_batch.count else { return };
        let items = found.items.clone();
        let Some(dir) = self.online_covers_dir() else { return };
        if items.is_empty() {
            return;
        }
        let (cancel_tx, cancel_rx) = crossbeam_channel::bounded(1);
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut io = LiveIo { cancel: cancel_rx, cancelled: false, fetch, interval };
        let total = items.len();
        let wake = ctx.clone();
        let spawned = std::thread::Builder::new().name("cover-batch".into()).spawn(move || {
            let mut emit = |e: CoverEvent| {
                let _ = tx.send(e);
                wake.request_repaint();
            };
            run_cover_batch(&items, &dir, &mut io, &mut emit);
        });
        match spawned {
            Ok(_) => {
                let b = &mut self.ui.cover_batch;
                b.last = None;
                b.job = Some(CoverJob { cancel: Some(cancel_tx), rx, counts: CoverCounts { total, ..Default::default() } });
            }
            Err(e) => {
                let tr = self.tr();
                self.toast_error(tr.f("toast.cover_batch_failed", &[&e]));
            }
        }
    }

    /// Asks the worker to stop (it finishes at once unless a request is on the wire).
    pub(crate) fn cancel_cover_batch(&mut self) {
        if let Some(job) = &mut self.ui.cover_batch.job {
            if let Some(tx) = job.cancel.take() {
                let _ = tx.try_send(());
            }
        }
    }

    /// Applies worker results (called every frame).
    pub(crate) fn poll_cover_batch(&mut self) {
        if self.ui.cover_batch.confirm && self.ui.page != Page::Settings {
            self.ui.cover_batch.confirm = false;
        }
        if let Some((key, rx)) = &self.ui.cover_batch.counting {
            match rx.try_recv() {
                Ok(found) => {
                    let key = *key;
                    let b = &mut self.ui.cover_batch;
                    b.count = Some((key, found));
                    b.counting = None;
                }
                Err(TryRecvError::Disconnected) => self.ui.cover_batch.counting = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        let mut finished = None;
        let mut saved = Vec::new();
        if let Some(job) = &mut self.ui.cover_batch.job {
            loop {
                match job.rx.try_recv() {
                    Ok(CoverEvent::Progress(c)) => job.counts = c,
                    Ok(CoverEvent::Saved { key, path }) => saved.push((key, path)),
                    Ok(CoverEvent::Finished(c, end)) => {
                        finished = Some((c, end));
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        finished = Some((job.counts, CoverEnd::Aborted("worker stopped".into())));
                        break;
                    }
                }
            }
        }
        // Thumbnails of the album are rebuilt; the playing track's album shows it now.
        for (key, path) in saved {
            self.artwork.forget_online_key(&key);
            let playing = cover_key(self.play_artist.as_deref(), self.play_album.as_deref());
            if self.config.fetch_artwork_online && playing.as_deref() == Some(key.as_str()) && self.play_online_cover.is_none() {
                self.use_online_cover(path);
            }
        }
        if let Some((counts, end)) = finished {
            let b = &mut self.ui.cover_batch;
            b.job = None;
            b.generation += 1;
            b.last = Some((counts, end.clone()));
            let tr = self.tr();
            let summary = cover_summary(&counts, tr, false);
            match end {
                CoverEnd::Completed => self.toast_success(tr.f("toast.cover_batch_done", &[&summary])),
                CoverEnd::Cancelled => self.toast_info(tr.f("toast.cover_batch_cancelled", &[&summary])),
                CoverEnd::Aborted(err) => self.toast_error(tr.f("toast.cover_batch_aborted", &[&summary, &err])),
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// UI
// ---------------------------------------------------------------------------------------------

/// "保存 3・見つからない 2・…" (`all`: every count, else only those above zero; "saved" always).
pub(crate) fn cover_summary(c: &CoverCounts, tr: Tr, all: bool) -> String {
    let parts = [
        ("cover_batch.saved", c.saved, true),
        ("cover_batch.not_found", c.not_found, all),
        ("cover_batch.not_larger", c.not_larger, all),
        ("lyrics_batch.errors", c.errors, all),
        ("cover_batch.skipped", c.skipped, false),
    ];
    parts
        .iter()
        .filter(|(_, n, always)| *always || *n > 0)
        .map(|(key, n, _)| tr.f(key, &[&format_count(*n)]))
        .collect::<Vec<_>>()
        .join(tr.t("lyrics_batch.sep"))
}

/// Rough duration of a run of `n` lookups.
fn estimate(n: usize, tr: Tr) -> String {
    let minutes = (n as u64 * MIN_INTERVAL.as_millis() as u64).div_ceil(60_000);
    if minutes <= 1 { tr.t("lyrics_batch.about_a_minute").to_string() } else { tr.f("lyrics_batch.minutes", &[&format_count(minutes as usize)]) }
}

/// Settings → 表示: the bulk album-art row, its status line and the confirmation dialog.
pub(crate) fn cover_batch_row(app: &mut GuiApp, ui: &mut Ui, tr: Tr) {
    let pal = theme::palette(ui);
    let ctx = ui.ctx().clone();
    let enabled = app.config.fetch_artwork_online;
    let found = if enabled { app.album_candidates(&ctx).cloned() } else { None };
    let progress = app.cover_batch_progress();
    settings_row(ui, false, tr.t("settings.cover_batch"), Some(tr.t("settings.cover_batch_hint")), |ui| {
        let rtl = ui.layout().prefer_right_to_left();
        let status = |ui: &mut Ui, text: String, spin: bool, mono: bool| {
            let text = egui::RichText::new(text).color(pal.text_muted);
            let text = if mono { text.monospace() } else { text };
            if spin && !rtl {
                stepped_spinner_default(ui, 14.0);
            }
            ui.label(text);
            if spin && rtl {
                stepped_spinner_default(ui, 14.0);
            }
        };
        match progress {
            Some((c, stopping)) => {
                let text = if stopping { tr.t("settings.lyrics_batch_stopping").to_string() } else { format!("{} / {}", format_count(c.done), format_count(c.total)) };
                let mut cancel = |ui: &mut Ui| {
                    if !stopping && button(ui, ButtonKind::Ghost, Some(Icon::Close), tr.t("settings.lyrics_batch_cancel")).clicked() {
                        app.cancel_cover_batch();
                    }
                };
                if rtl {
                    cancel(ui);
                    status(ui, text, true, !stopping);
                } else {
                    status(ui, text, true, !stopping);
                    cancel(ui);
                }
            }
            None => {
                let can_start = found.as_ref().is_some_and(|f| !f.items.is_empty());
                let counting = enabled && found.is_none();
                let text = match &found {
                    _ if !enabled => String::new(),
                    None => tr.t("settings.lyrics_batch_counting").to_string(),
                    Some(f) => tr.f("settings.cover_batch_count", &[&format_count(f.items.len())]),
                };
                let mut start = |ui: &mut Ui| {
                    let r = ui.add_enabled_ui(can_start, |ui| button(ui, ButtonKind::Secondary, Some(Icon::ArrowDownToLine), tr.t("settings.lyrics_batch_start"))).inner;
                    let r = match &found {
                        _ if !enabled => r.on_disabled_hover_text(tr.t("settings.cover_batch_off")),
                        Some(f) if f.items.is_empty() => r.on_disabled_hover_text(tr.t("settings.cover_batch_none")),
                        _ => r,
                    };
                    if r.clicked() {
                        app.ui.cover_batch.confirm = true;
                    }
                };
                if rtl {
                    start(ui);
                    status(ui, text, counting, false);
                } else {
                    status(ui, text, counting, false);
                    start(ui);
                }
            }
        }
    });

    // Status line: live counts, the last result, or what a run would skip.
    let line = match (progress, &app.ui.cover_batch.last, &found) {
        (Some((c, _)), _, _) => Some((cover_summary(&c, tr, true), None)),
        (None, Some((c, end)), _) => {
            let icon = match end {
                CoverEnd::Completed => (Icon::Success, pal.success),
                CoverEnd::Cancelled => (Icon::Info, pal.text_muted),
                CoverEnd::Aborted(_) => (Icon::Warning, pal.warning),
            };
            let summary = cover_summary(c, tr, false);
            let text = match end {
                CoverEnd::Completed => tr.f("settings.lyrics_batch_last", &[&summary]),
                CoverEnd::Cancelled => tr.f("settings.lyrics_batch_last_cancelled", &[&summary]),
                CoverEnd::Aborted(err) => tr.f("settings.lyrics_batch_last_aborted", &[&summary, err]),
            };
            Some((text, Some(icon)))
        }
        (None, None, Some(f)) if f.cached + f.recent > 0 => Some((tr.f("settings.cover_batch_skips", &[&format_count(f.cached), &format_count(f.recent)]), None)),
        _ => None,
    };
    if let Some((text, icon)) = line {
        ui.add_space(-8.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if let Some((icon, color)) = icon {
                let (r, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                paint_icon(ui.painter(), r, icon, color);
            }
            ui.add(egui::Label::new(theme::caption(ui, text)).wrap());
        });
        ui.add_space(12.0);
    }

    if app.ui.cover_batch.confirm {
        cover_batch_dialog(app, &ctx, tr, found.as_ref().filter(|_| enabled));
    }
}

fn cover_batch_dialog(app: &mut GuiApp, ctx: &egui::Context, tr: Tr, found: Option<&AlbumCandidates>) {
    let Some(f) = found.filter(|f| !f.items.is_empty()) else {
        app.ui.cover_batch.confirm = false;
        return;
    };
    let n = f.items.len();
    let spec = DialogSpec {
        id: egui::Id::new("cover_batch_confirm"),
        title: tr.t("dialog.cover_batch_title"),
        width: 460.0,
        confirm: DialogButton { kind: ButtonKind::Primary, icon: Some(Icon::ArrowDownToLine), label: tr.t("settings.lyrics_batch_start") },
        cancel: Some(tr.t("dialog.cancel")),
        extra: None,
    };
    let result = dialog(ctx, &spec, |ui, _| {
        ui.spacing_mut().item_spacing.y = 10.0;
        dialog_text(ui, &tr.f("dialog.cover_batch_body", &[&format_count(n)]));
        dialog_text(ui, tr.t("dialog.cover_batch_save"));
        dialog_text(ui, &tr.f("dialog.cover_batch_time", &[&estimate(n, tr)]));
        true
    });
    match result {
        DialogResult::Confirm => {
            app.ui.cover_batch.confirm = false;
            app.start_cover_batch(ctx);
        }
        DialogResult::Cancel | DialogResult::Extra => app.ui.cover_batch.confirm = false,
        DialogResult::Open => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lrc_player_application::infrastructure::artwork::online_cover::CoverSource;
    use std::collections::VecDeque;

    fn jpeg(side: u32) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(side, side, image::Rgb([10, 20, 30]));
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80).encode_image(&img).unwrap();
        out
    }

    fn row(path: &str, artist: &str, album: &str) -> TrackRow {
        TrackRow { path: PathBuf::from(path), artist: artist.into(), album: album.into(), ..Default::default() }
    }

    fn item(artist: &str, album: &str, side: u32) -> AlbumItem {
        AlbumItem { key: cover_key(Some(artist), Some(album)).unwrap(), query: CoverQuery { artist: artist.into(), album: album.into() }, side }
    }

    /// Scripted answers; waits are recorded, not slept.
    struct FakeIo {
        answers: VecDeque<Result<Option<FoundCover>, String>>,
        queries: Vec<String>,
        waits: Vec<Duration>,
        cancel_after: Option<usize>,
    }

    impl FakeIo {
        fn new(answers: Vec<Result<Option<FoundCover>, String>>) -> Self {
            Self { answers: answers.into(), queries: Vec::new(), waits: Vec::new(), cancel_after: None }
        }
    }

    impl CoverIo for FakeIo {
        fn fetch(&mut self, query: &CoverQuery) -> Result<Option<FoundCover>, String> {
            self.queries.push(query.album.clone());
            self.answers.pop_front().expect("unexpected lookup")
        }
        fn wait(&mut self, d: Duration) -> bool {
            self.waits.push(d);
            !self.cancelled()
        }
        fn cancelled(&mut self) -> bool {
            self.cancel_after.is_some_and(|n| self.queries.len() >= n)
        }
        fn min_interval(&self) -> Duration {
            Duration::ZERO
        }
    }

    fn found(side: u32) -> Result<Option<FoundCover>, String> {
        Ok(Some(FoundCover { bytes: jpeg(side), source: CoverSource::ITunes }))
    }

    fn run(items: &[AlbumItem], dir: &Path, io: &mut FakeIo) -> (CoverCounts, CoverEnd, Vec<String>) {
        let mut saved = Vec::new();
        let (c, end) = run_cover_batch(items, dir, io, &mut |e| {
            if let CoverEvent::Saved { key, .. } = e {
                saved.push(key);
            }
        });
        (c, end, saved)
    }

    #[test]
    fn candidates_are_small_or_missing_art_albums_without_cache_or_recent_miss() {
        let dir = tempfile::tempdir().unwrap();
        let rows = [
            row("/m/a1.flac", "A", "Small"),
            row("/m/a2.flac", "A", "Small"),
            row("/m/b.flac", "B", "Large"),
            row("/m/c.flac", "C", "No Art"),
            row("/m/d.flac", "D", "Cached"),
            row("/m/e.flac", "E", "Missed"),
            row("/m/f.flac", "", "No Artist"),
            row("/m/g1.flac", "G", "Second Track Has Art"),
            row("/m/g2.flac", "G", "Second Track Has Art"),
        ];
        let d = dir.path();
        std::fs::write(d.join(format!("{}.jpg", cover_key(Some("D"), Some("Cached")).unwrap())), jpeg(900)).unwrap();
        mark_miss(d, &cover_key(Some("E"), Some("Missed")).unwrap());
        let mut probed = Vec::new();
        let mut side_of = |p: &Path| {
            probed.push(p.to_string_lossy().into_owned());
            match p.to_str().unwrap() {
                "/m/a1.flac" | "/m/g2.flac" => 300,
                "/m/b.flac" => 1200,
                _ => 0,
            }
        };
        let f = find_candidates(&rows, d, SystemTime::now(), &mut side_of);
        assert_eq!(f.items, vec![item("A", "Small", 300), item("C", "No Art", 0), item("G", "Second Track Has Art", 300)]);
        assert_eq!((f.cached, f.recent), (1, 1));
        assert!(!probed.contains(&"/m/a2.flac".to_string()), "one track with artwork is enough");
        assert!(!probed.iter().any(|p| p.contains("/m/d") || p.contains("/m/e")), "cached / missed albums are not probed");
    }

    #[test]
    fn a_run_saves_larger_covers_and_remembers_misses() {
        let dir = tempfile::tempdir().unwrap();
        let items = [item("A", "One", 300), item("A", "Two", 300), item("A", "Three", 300)];
        let mut io = FakeIo::new(vec![found(1000), Ok(None), found(500)]);
        let (c, end, saved) = run(&items, dir.path(), &mut io);
        assert_eq!(end, CoverEnd::Completed);
        assert_eq!((c.total, c.done, c.saved, c.not_found, c.not_larger, c.errors), (3, 3, 1, 1, 1, 0));
        assert_eq!(saved, vec![items[0].key.clone()]);
        assert!(cached_cover(dir.path(), &items[0].key).is_some());
        assert!(recent_miss(dir.path(), &items[1].key, SystemTime::now()));
        assert!(recent_miss(dir.path(), &items[2].key, SystemTime::now()), "a cover that is not larger is a miss");
    }

    #[test]
    fn albums_that_got_a_cover_meanwhile_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let items = [item("A", "One", 300), item("A", "Two", 300)];
        std::fs::write(dir.path().join(format!("{}.jpg", items[0].key)), jpeg(900)).unwrap();
        let mut io = FakeIo::new(vec![Ok(None)]);
        let (c, _, _) = run(&items, dir.path(), &mut io);
        assert_eq!((c.skipped, c.not_found, c.done), (1, 1, 2));
        assert_eq!(io.queries, vec!["Two"]);
    }

    #[test]
    fn errors_are_not_remembered_and_rate_limits_are_retried() {
        let dir = tempfile::tempdir().unwrap();
        let items = [item("A", "One", 300), item("A", "Two", 300)];
        let mut io = FakeIo::new(vec![Err("iTunes search: HTTP 403".into()), found(1000), Err("connection refused".into())]);
        let (c, end, _) = run(&items, dir.path(), &mut io);
        assert_eq!(end, CoverEnd::Completed);
        assert_eq!((c.saved, c.errors), (1, 1));
        assert_eq!(io.queries, vec!["One", "One", "Two"], "the rate-limited album is retried");
        assert_eq!(io.waits, vec![BUSY_BACKOFF, NETWORK_BACKOFF]);
        assert!(!recent_miss(dir.path(), &items[1].key, SystemTime::now()), "a failure is not a miss");
    }

    #[test]
    fn repeated_failures_stop_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let items: Vec<_> = (0..10).map(|i| item("A", &format!("Album {i}"), 300)).collect();
        let mut io = FakeIo::new((0..10).map(|_| Err("offline".to_string())).collect());
        let (c, end, _) = run(&items, dir.path(), &mut io);
        assert_eq!(end, CoverEnd::Aborted("offline".into()));
        assert_eq!((c.errors, c.done), (MAX_CONSECUTIVE_FAILURES as usize, MAX_CONSECUTIVE_FAILURES as usize));
    }

    #[test]
    fn cancel_stops_before_the_next_album() {
        let dir = tempfile::tempdir().unwrap();
        let items = [item("A", "One", 300), item("A", "Two", 300)];
        let mut io = FakeIo::new(vec![Ok(None), Ok(None)]);
        io.cancel_after = Some(1);
        let (c, end, _) = run(&items, dir.path(), &mut io);
        assert_eq!(end, CoverEnd::Cancelled);
        assert_eq!(c.done, 1);
        assert_eq!(io.queries, vec!["One"]);
    }

    #[test]
    fn own_artwork_side_reads_cover_files_and_headers_only() {
        let dir = tempfile::tempdir().unwrap();
        let track = dir.path().join("01 Song.flac");
        std::fs::write(&track, b"not audio").unwrap();
        assert_eq!(own_artwork_side(&track), 0, "no artwork");
        std::fs::write(dir.path().join("cover.jpg"), jpeg(320)).unwrap();
        assert_eq!(own_artwork_side(&track), 320);
    }
}
