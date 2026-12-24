//! GUIアプリケーションのメイン構造体と App トレイト実装を提供するモジュール。
//!
//! Playback is driven by one long-lived [`AudioEngine`] (see `app/playback.rs`). The public
//! transport/volume/queue methods the UI calls are documented there
//! (`GuiApp::toggle_play_pause`, `seek_to`, `set_volume`, ...).
//!
//! The window is composed from the `ui` component library (`app/shell.rs`): sidebar,
//! transport bar, optional right panel (queue / lyrics), the selected page (`app/pages`),
//! toasts and the file-drop overlay. Components return [`UiAction`]s which
//! `app/dispatch.rs` applies.
//!
//! Repaint policy (see [`GuiApp::schedule_repaint`]): the UI is event driven. Engine events
//! and workers wake it through `request_repaint`. While audio is playing it ticks at ~4 fps
//! for the transport time, and at ~30 fps only while something on screen moves with the
//! position: a karaoke line still filling (Now Playing or the lyrics panel) or the spectrum
//! strip (wide Now Playing). Between lines it wakes just after the next line starts
//! ([`time_based_interval`]). Buffering and seeking tick at ~4 fps (the position is frozen,
//! engine events end them). Nothing is scheduled while paused or stopped; while minimized or
//! occluded (including a locked session or a display that is off on Windows) only a 1 s
//! background tick runs. Animations (lyrics scroll easing, toasts, hover fades) request their
//! own frames only while they run. The always-on display (`app/ambient.rs`) has its own tick
//! ([`GuiApp::ambient_tick`]).
//!
//! [`UiAction`]: crate::presentation::ui::UiAction

pub(crate) mod ambient;
mod artwork;
mod cover_batch;
mod cover_fetch;
mod audio_quality;
mod auto_eq;
mod artwork_loader;
pub(crate) mod desktop_lyrics;
pub mod diagnostics;
mod dispatch;
mod drop;
mod eq_compare;
mod eq_dialogs;
mod eq_presets;
mod peq_export;
pub(crate) mod keep_awake;
pub(crate) mod library_index;
#[cfg(feature = "bench-internals")]
#[doc(hidden)]
pub use library_index::bench_support as library_bench;
mod library_watch;
mod loudness;
mod lyric_align;
mod lyric_batch;
mod lyric_choice;
mod lyric_editor;
mod lyric_editor_dialogs;
mod lyric_fetch;
pub(crate) mod lyrics;
mod media_controls;
mod native_dialog;
mod pages;
mod play_history;
mod playback;
mod playlist_files;
mod playlists;
mod queue_ops;
mod saver_feed;
#[cfg(target_os = "macos")]
mod saver_install;
mod scan;
pub mod scan_status;
mod seek;
mod shell;
mod sleep_timer;
mod sound_tools;
mod spectrum;
mod state;
mod system_info;
mod track_info;
mod undo;
mod frame_pacer;
pub(crate) mod startup_cloak;
mod window_scale;

#[cfg(test)]
mod screenshot_tests;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use eframe::{egui, App};
use lrc_player_application::config::Config;
use lrc_player_application::dto::PlaylistDto;
use lrc_player_application::infrastructure::audio::engine::{AudioEngine, EngineSnapshot, EqSettings, ParametricEq};
use lrc_player_application::infrastructure::lyrics::{LyricsCandidate, LyricsTimeline};
use lrc_player_application::infrastructure::persistence::{SharedMetaCache, StateSaver};
use lrc_player_application::usecases::queue_navigation::QueueNavigator;
use lrc_player_domain::model::PlaybackState;

pub use lrc_player_application::config::ArtistViewMode;
pub use lrc_player_application::dto::{AlbumSort, RepeatMode};
pub use diagnostics::LogFiles;
pub use playback::PlaybackView;
pub use state::{initial_window, AppOptions};

pub use artwork_loader::ArtworkMode;
pub(crate) use artwork_loader::ArtworkLoader;
pub(crate) use audio_quality::EXCLUSIVE_SUPPORTED;

use crate::presentation::ui::{
    shell::SidebarState,
    views::{Column, EqCurve, EqTab, LyricsViewState, NowPlayingState, TrackTableState},
    widgets::Toasts,
    Accent, Lang, Page, RightPanel, ThemeMode, Tr,
};

/// Repaint interval while playing and time-based content (lyrics / spectrum) is visible.
const REPAINT_TIME_BASED: Duration = Duration::from_millis(33);
/// Repaint interval while playing elsewhere (enough for the transport time label).
const REPAINT_IDLE_PLAYING: Duration = Duration::from_millis(250);
/// Wake-up while minimized and playing (logic only: media overlay position, state saving).
const REPAINT_BACKGROUND_PLAYING: Duration = Duration::from_secs(1);
/// Time display and marked line of the lyric timing editor.
const REPAINT_LYRIC_EDITOR: Duration = Duration::from_millis(100);
/// Main-window tick while playing with the lyrics (Now Playing, lyrics panel) or the spectrum
/// visible: [`REPAINT_TIME_BASED`] while a karaoke line fills or the spectrum moves, otherwise
/// just after the next line starts (the same rule as the desktop lyrics overlay), but at least
/// every [`REPAINT_IDLE_PLAYING`] for the transport time.
fn time_based_interval(karaoke_line: bool, spectrum: bool, to_next_line: Option<u64>) -> Duration {
    match desktop_lyrics::next_repaint(true, karaoke_line || spectrum, to_next_line) {
        Some(d) if d.is_zero() => REPAINT_TIME_BASED,
        Some(d) => d.min(REPAINT_IDLE_PLAYING),
        None => REPAINT_IDLE_PLAYING,
    }
}

/// How long a hot-path state change may stay unsaved before it is handed to the saver.
const STATE_SUBMIT_INTERVAL: Duration = Duration::from_millis(1000);
/// While playing, the position is persisted this often so a crash resumes nearby.
const POSITION_PERSIST_INTERVAL: Duration = Duration::from_secs(10);

/// A confirmation / input dialog shown over the shell.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Modal {
    /// New playlist (optionally pre-filled with tracks, e.g. "save queue as playlist").
    CreatePlaylist { name: String, tracks: Vec<String>, from_queue: bool },
    RenamePlaylist { id: String, name: String },
    DeletePlaylist { id: String, name: String },
    /// What a playlist import left out (`app/playlist_files.rs`).
    PlaylistImport(std::sync::Arc<crate::presentation::ui::actions::PlaylistImportSummary>),
    /// Remove every track from the library database.
    ClearLibrary,
    /// Forget the play counts / recently played list.
    ClearPlayHistory,
    /// Save a diagnostic report (`app/diagnostics.rs`).
    Report { include_private: bool },
    /// EQ presets (`app/eq_dialogs.rs`).
    Eq(eq_dialogs::EqModal),
    /// Lyric timing editor (`app/lyric_editor_dialogs.rs`).
    LyricEditor(lyric_editor_dialogs::LyricEditorModal),
}

/// A place in the app (page + detail view), for "Back".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NavLocation {
    pub(crate) page: Page,
    pub(crate) album: Option<String>,
    pub(crate) artist: Option<String>,
    pub(crate) playlist: Option<String>,
}

/// The "Details" dialog for one track.
#[derive(Debug, Clone)]
pub(crate) struct DetailsDialog {
    pub(crate) path: String,
}

/// Shell / navigation state that only the UI uses.
pub(crate) struct UiShell {
    pub(crate) page: Page,
    pub(crate) album_detail: Option<String>,
    pub(crate) artist_detail: Option<String>,
    pub(crate) playlist_detail: Option<String>,
    pub(crate) right_panel: Option<RightPanel>,
    /// The user's setting; what is drawn is [`Self::arrangement`].
    pub(crate) sidebar: SidebarState,
    /// How the last frame was laid out.
    pub(crate) arrangement: crate::presentation::ui::shell::Arrangement,
    /// The sidebar was unfolded by hand where it had been folded for lack of room.
    pub(crate) keep_sidebar: bool,
    /// The right panel was open when the lyric timing editor was opened: it does not cover the
    /// editor until it is asked for.
    pub(crate) panel_waits: bool,
    pub(crate) eq_open: bool,
    /// The volume is shown in numbers until then (after a key or wheel step).
    pub(crate) show_volume_until: Option<std::time::Instant>,
    /// Tab shown in the EQ popover.
    pub(crate) eq_tab: EqTab,
    /// Choosing what to compare, in the EQ popover.
    pub(crate) eq_compare_setup: Option<crate::presentation::ui::actions::EqCompareSetup>,
    /// Cached frequency response for the EQ popover graph.
    pub(crate) eq_curve: Option<EqCurve>,
    /// Signal-path popover (opened from the transport's quality indicator).
    pub(crate) signal_open: bool,
    pub(crate) settings_tabs: pages::SettingsTabs,
    /// Pending AutoEq file picker (see `app/audio_quality.rs`).
    pub(crate) autoeq_picker: Option<Receiver<audio_quality::AutoEqPick>>,
    /// PEQ channel shown / edited in L・R 別 mode.
    pub(crate) peq_side: lrc_player_application::infrastructure::audio::engine::PeqSide,
    pub(crate) toasts: Toasts,
    pub(crate) library_table: TrackTableState,
    pub(crate) library_query: String,
    /// Optional library columns that are shown (Year / Genre; persisted).
    pub(crate) library_columns: Vec<Column>,
    /// Previous locations (most recent last) for "Back".
    pub(crate) history: Vec<NavLocation>,
    /// Album grid card width (px, persisted).
    pub(crate) album_card_size: f32,
    /// Order of the album grid (persisted) and its search.
    pub(crate) album_sort: AlbumSort,
    pub(crate) album_query: String,
    /// Table of the album / artist / playlist detail page (reset on navigation).
    pub(crate) detail_table: TrackTableState,
    pub(crate) detail_query: String,
    pub(crate) artist_query: String,
    pub(crate) focus_search: bool,
    pub(crate) now: NowPlayingState,
    pub(crate) side_lyrics: LyricsViewState,
    pub(crate) theme: ThemeMode,
    pub(crate) accent: Accent,
    pub(crate) modal: Option<Modal>,
    pub(crate) details: Option<DetailsDialog>,
    /// Pending native folder picker: (is lyrics folder, result channel).
    pub(crate) folder_picker: Option<(bool, Receiver<Option<PathBuf>>)>,
    /// Fonts being built on a worker.
    pub(crate) fonts_rx: Option<Receiver<egui::FontDefinitions>>,
    /// Pending folder expansion of dropped files (play now?, result channel).
    pub(crate) drop_rx: Option<(bool, Receiver<Vec<String>>)>,
    /// Playlist files being chosen or read, and a running export (see `app/playlist_files.rs`).
    pub(crate) playlist_import: Option<playlist_files::PlaylistImportJob>,
    pub(crate) playlist_export: Option<Receiver<Option<playlist_files::PlaylistExport>>>,
    /// Running online lyrics lookup (see `app/lyric_fetch.rs`).
    pub(crate) fetch_job: Option<lyric_fetch::FetchJob>,
    /// Tracks already looked up automatically this session.
    pub(crate) fetch_tried: std::collections::HashSet<String>,
    /// Running online album-art lookup (see `app/cover_fetch.rs`).
    pub(crate) cover_job: Option<cover_fetch::CoverJob>,
    /// Albums (cover keys) already looked up this session.
    pub(crate) cover_tried: std::collections::HashSet<String>,
    /// Bulk lyrics download for library tracks without lyrics (see `app/lyric_batch.rs`).
    pub(crate) lyric_batch: lyric_batch::LyricBatch,
    /// Bulk album-art download for albums with small artwork (see `app/cover_batch.rs`).
    pub(crate) cover_batch: cover_batch::CoverBatch,
    /// Open lyric timing editor; it takes the place of the page (see `app/lyric_editor.rs`).
    pub(crate) lyric_editor: Option<lyric_editor::LyricEditor>,
    /// Lyrics in the tags of a track (path, text), timed or not.
    pub(crate) tag_lyrics: Option<(String, std::sync::Arc<str>)>,
    /// Running external lyric-timing job (see `app/lyric_align.rs`).
    pub(crate) align_job: Option<lyric_align::AlignJob>,
    /// Settings "Check" for the timing command.
    pub(crate) align_check: Option<Receiver<Result<String, lyric_align::AlignError>>>,
    pub(crate) exclude_input: String,
    /// Last (message, time) toast, to drop identical repeats.
    pub(crate) last_toast: Option<(String, Instant)>,
    pub(crate) window: Option<lrc_player_application::dto::WindowStateDto>,
    /// Always-on display in the main window (see `app/ambient.rs`).
    pub(crate) ambient: ambient::Ambient,
    /// Desktop lyrics window (see `app/desktop_lyrics.rs`).
    pub(crate) desktop_lyrics: desktop_lyrics::DesktopLyrics,
    /// Rows of the current detail page (album / artist / playlist), rebuilt on change.
    pub(crate) detail_rows: pages::DetailRows,
    pub(crate) artist_filter: pages::ArtistFilter,
    pub(crate) album_filter: pages::AlbumFilter,
}

pub struct GuiApp {
    // ---- Audio engine ----
    /// The one playback engine (None only if its thread could not be spawned / disabled).
    pub(crate) engine: Option<AudioEngine>,
    /// Snapshot taken at the start of the current frame.
    pub(crate) engine_snapshot: Option<EngineSnapshot>,
    /// Output device names for the device combo (refreshed on demand).
    pub(crate) device_names: Vec<String>,
    /// The startup enumeration of `device_names`, run off the UI thread (CoreAudio / WASAPI
    /// take ~50 ms); `None` once it has arrived.
    pub(crate) devices_rx: Option<Receiver<Vec<String>>>,
    /// The engine could not open any audio output (no device). Shown as a quiet indicator;
    /// cleared when `DeviceChanged` reports a device.
    pub(crate) no_output_device: bool,
    /// Sleep timer (not persisted).
    pub(crate) sleep_timer: Option<sleep_timer::SleepTimer>,
    /// The engine volume is lowered by the sleep timer's fade-out.
    pub(crate) sleep_fade_active: bool,
    /// Play counts / recently played (`data/play_history.json`).
    pub(crate) play_history: play_history::PlayHistory,
    /// This start of the playing track has been counted.
    pub(crate) play_counted: bool,
    /// Crossfade length last sent to the engine (it starts at 0).
    pub(crate) crossfade_sent: u32,
    /// Configured output device; `None` follows the system default.
    pub(crate) preferred_output_device: Option<String>,
    /// Device the engine currently renders to (from `DeviceChanged`).
    pub(crate) active_output_device: Option<String>,
    /// Settings file contents (saved on change when persistence is on).
    pub(crate) config: Config,

    // ---- Transport ----
    pub(crate) play_path: String,
    pub(crate) playback_state: PlaybackState,
    pub(crate) navigator: QueueNavigator,
    pub(crate) current_queue_index: Option<usize>,
    /// Track handed to `AudioEngine::set_next` (queue index, path) for gapless playback.
    pub(crate) pending_next: Option<(usize, String)>,
    /// Consecutive load errors (guards against skipping forever through broken files).
    pub(crate) consecutive_errors: usize,
    /// The current track reported an error; skip it once the engine reports Stopped.
    pub(crate) pending_error_skip: bool,
    /// 0..=1 perceptual volume (UI value, persisted).
    pub(crate) volume: f32,
    pub(crate) muted: bool,
    pub(crate) eq: EqSettings,
    /// Parametric EQ (mirrors `config.parametric_eq`).
    pub(crate) peq: ParametricEq,
    /// Automatic PEQ creation: imported curves, running fit, undo (`app/auto_eq.rs`).
    pub(crate) auto_eq: auto_eq::AutoEqState,
    /// Named EQ presets and per-device EQ (`app/eq_presets.rs`).
    pub(crate) eq_presets: eq_presets::EqPresetState,
    /// Running A/B comparison (`app/eq_compare.rs`). Meanwhile `eq` / `peq` stay the user's
    /// and cannot be changed; only the engine gets the candidates.
    pub(crate) eq_compare: Option<eq_compare::EqCompare>,
    /// Running "save as" dialog of the PEQ export (`app/peq_export.rs`).
    pub(crate) peq_export: Option<Receiver<peq_export::PeqExportResult>>,
    /// Diagnostic report being saved (`app/diagnostics.rs`).
    pub(crate) report_job: Option<Receiver<Option<diagnostics::SavedReport>>>,
    /// Log files a diagnostic report quotes.
    pub(crate) log_files: LogFiles,
    /// Last `ExclusiveUnavailable` reason while exclusive mode is requested (shown in
    /// Settings; one toast per distinct reason).
    pub(crate) exclusive_unavailable: Option<String>,
    /// A debounced `config.json` write is pending (see `GuiApp::save_config_soon`).
    pub(crate) config_save_due: Option<Instant>,

    // ---- Seeking ----
    pub(crate) pending_seek_ms: Option<u64>,
    pub(crate) seek_last_change_at: Option<Instant>,
    /// Target of the last seek sent to the engine, shown until the engine reports it.
    pub(crate) seek_display_hold: Option<(u64, Instant)>,

    pub(crate) play_position_ms: u64,
    pub(crate) play_duration_ms: Option<u64>,
    pub(crate) play_title: Option<String>,
    pub(crate) play_artist: Option<String>,
    pub(crate) play_album: Option<String>,
    /// Background probe + lyrics discovery for the current track.
    pub(crate) track_info: track_info::TrackInfoLoader,
    /// EBU R128 measurement of untagged files -> engine loudness hints (`app/loudness.rs`).
    pub(crate) loudness: loudness::LoudnessAnalyzer,

    pub(crate) play_artwork_handle: Option<egui::TextureHandle>,
    pub(crate) play_backdrop_handle: Option<egui::TextureHandle>,
    /// Track whose artwork was requested from the worker (also caches "none").
    pub(crate) play_artwork_requested_for: Option<String>,
    /// Cover image file for the OS media overlay (cover file or extracted embedded art).
    pub(crate) play_cover_path: Option<PathBuf>,
    /// Larger cover downloaded for the playing track's album, in use instead of its own
    /// artwork (see `app/cover_fetch.rs`).
    pub(crate) play_online_cover: Option<PathBuf>,
    /// Short side (px) of the image the current Play artwork was made from (0 = none);
    /// `None` until it is loaded.
    pub(crate) play_art_source_side: Option<u32>,

    // ---- Lyrics ----
    pub(crate) lyrics_candidates: Vec<LyricsCandidate>,
    pub(crate) selected_lyrics_index: Option<usize>,
    /// Timeline of the loaded lyrics; owns the `[offset:]` tag + user offset (applied once).
    pub(crate) loaded_timeline: Option<LyricsTimeline>,
    /// Bumped when `loaded_timeline` is replaced (lyrics view galley cache key).
    pub(crate) lyrics_revision: u64,
    pub(crate) lyrics_offset_ms: i64,
    /// Track whose lyrics discovery (worker) has finished.
    pub(crate) lyrics_discovered_for: String,
    /// Lyric text shift of the current track.
    pub(crate) lyrics_shift: lrc_player_application::dto::LyricsShiftDto,
    /// Per-track lyric text shifts (persisted).
    pub(crate) lyrics_shifts: HashMap<String, lrc_player_application::dto::LyricsShiftDto>,
    /// Per-track user lyrics offsets (persisted).
    pub(crate) lyrics_offsets: HashMap<String, i64>,
    /// Lyrics chosen per track (see `app/lyric_choice.rs`; persisted).
    pub(crate) lyrics_overrides: HashMap<String, String>,
    /// `.lrc` files assigned to tracks (persisted).
    pub(crate) lyrics_attached: HashMap<String, Vec<String>>,
    /// Tracks whose assigned lyrics were removed: no automatic download for them (persisted).
    pub(crate) lyrics_declined: std::collections::HashSet<String>,
    /// The playing track's lyrics as the ⋮ menu lists them.
    pub(crate) lyric_files: lyric_choice::LyricFiles,
    pub(crate) spectrum: spectrum::FftAnalyzer,

    // ---- Library / scan ----
    pub(crate) scan_targets: Vec<String>,
    pub(crate) scan_lrc_targets: Vec<String>,
    pub(crate) scan_excludes: Vec<String>,
    pub(crate) last_scan_status: Option<String>,
    pub(crate) scan_counts: (Option<u64>, Option<u64>, Option<u64>),
    pub(crate) scanning: bool,
    /// The running scan was started by the app itself (startup, folder watch, folder
    /// settings): no "scan completed" toast.
    pub(crate) scan_quiet: bool,
    /// When this app last requested a scan (see `scan::quiet_scan_row_delay`).
    pub(crate) scan_started_at: Option<std::time::Instant>,
    /// When to run the startup scan (a moment after launch, once the scan server is up).
    pub(crate) startup_sync_at: Option<std::time::Instant>,
    pub(crate) library_watch: library_watch::LibraryWatcher,
    /// Persisted for older builds (no longer shown).
    pub(crate) favorite_directories: Vec<String>,
    pub(crate) artist_view_mode: ArtistViewMode,

    pub(crate) playlists: Vec<PlaylistDto>,
    /// Paths in the favorites list (rebuilt whenever the playlists are saved).
    pub(crate) favorites: std::collections::HashSet<String>,
    pub(crate) queue: Vec<String>,
    /// Bumped by every queue edit ([`GuiApp::queue_changed`]).
    pub(crate) queue_revision: u64,
    /// `ui` ran after the last `logic` (see `App::logic`).
    ui_ran_since_logic: bool,
    /// Bumped by every playlist edit ([`GuiApp::save_playlists`]).
    pub(crate) playlists_revision: u64,
    pub(crate) queue_rows: shell::QueueRowsCache,
    /// Edits a toast offers to undo (`app/undo.rs`).
    pub(crate) undo: undo::UndoState,

    // ---- Data layer ----
    /// One long-lived SQLite connection for UI reads/writes.
    pub(crate) meta: Option<SharedMetaCache>,
    pub(crate) library: library_index::LibraryIndex,
    /// Background artwork decoding / thumbnail cache.
    pub(crate) artwork: ArtworkLoader,

    // ---- UI ----
    pub(crate) ui: UiShell,
    pub(crate) media: media_controls::MediaControlsBridge,
    /// Tells the screen saver what is playing (`app/saver_feed.rs`).
    pub(crate) saver_feed: saver_feed::SaverFeed,

    // ---- Persistence ----
    /// False in tests / screenshots: nothing is written to the data directory.
    pub(crate) persist: bool,
    state_saver: Option<StateSaver>,
    state_dirty: bool,
    state_last_submit: Option<Instant>,
}

impl GuiApp {
    /// Translator for the configured language.
    pub(crate) fn tr(&self) -> Tr {
        Tr::new(match self.config.language {
            lrc_player_application::config::Language::Ja => Lang::Ja,
            _ => Lang::En,
        })
    }

    /// Currently shown page.
    pub fn page(&self) -> Page {
        self.ui.page
    }

    /// Repaint policy: event-driven with a low-rate tick only while audio plays.
    /// Media overlay sync, state saving and the next wake-up (after logic and after ui).
    fn after_frame(&mut self, ctx: &egui::Context) {
        if self.media.is_active() {
            let view = self.playback_view();
            let cover = self.play_online_cover.as_deref().or(self.play_cover_path.as_deref());
            self.media.sync(&view, cover);
        }
        self.sync_saver_feed();
        self.maybe_submit_state();
        self.flush_config_if_due(false);
        // Also from `logic`, so the desktop lyrics window lives on while this one is minimized.
        self.sync_desktop_lyrics(ctx);
        self.sync_keep_awake(ctx);
        self.schedule_repaint(ctx);
    }

    /// Whether the main window is minimized or hidden. Windows reports no occlusion through
    /// winit: a locked session, a display that is off or another virtual desktop count as
    /// minimized too (`window_scale::root_hidden`).
    fn window_hidden(ctx: &egui::Context) -> bool {
        ctx.input(|i| {
            let vp = i.viewport();
            vp.minimized.unwrap_or(false) || vp.occluded.unwrap_or(false)
        }) || window_scale::root_hidden()
    }

    fn schedule_repaint(&self, ctx: &egui::Context) {
        if Self::window_hidden(ctx) {
            // Only `logic` runs. Engine events, workers and media keys wake it; a pending seek
            // (media keys) needs its debounce, and while playing a slow tick keeps the OS media
            // overlay position and the saved state current.
            if self.pending_seek_ms.is_some() {
                ctx.request_repaint_after(seek::SEEK_DEBOUNCE);
            } else if self.playback_state == PlaybackState::Playing {
                ctx.request_repaint_after(REPAINT_BACKGROUND_PLAYING);
            }
            // A debounced config save (e.g. the desktop lyrics' opacity slider) still lands.
            if let Some(due) = self.config_save_due {
                ctx.request_repaint_after(due.saturating_duration_since(Instant::now()));
            }
            return;
        }
        if self.pending_seek_ms.is_some() {
            ctx.request_repaint_after(seek::SEEK_DEBOUNCE);
            return;
        }
        if self.ui.folder_picker.is_some() || self.ui.fonts_rx.is_some() || self.ui.drop_rx.is_some() || self.ui.autoeq_picker.is_some()
            || self.auto_eq.picker.is_some()
            || self.auto_eq.job.is_some()
            || self.peq_export.is_some()
            || self.report_job.is_some()
            || self.ui.playlist_import.is_some()
            || self.ui.playlist_export.is_some()
        {
            // Results also wake the UI; this is only a safety net.
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        if let Some(due) = self.config_save_due {
            ctx.request_repaint_after(due.saturating_duration_since(Instant::now()));
        }
        match self.playback_state {
            PlaybackState::Playing => {
                // The signal path (Settings → 音質, transport popover) and the transport time
                // are refreshed by the ~4 fps tick; nothing extra is scheduled for them.
                let time_based_visible = (self.ui.page == Page::NowPlaying && self.ui.lyric_editor.is_none())
                    || self.ui.right_panel == Some(RightPanel::Lyrics);
                let tick = if self.ui.ambient.is_active() {
                    self.ambient_tick().unwrap_or(REPAINT_TIME_BASED)
                } else if time_based_visible { self.time_based_tick() } else { REPAINT_IDLE_PLAYING };
                let tick = if self.ui.lyric_editor.is_some() { tick.min(REPAINT_LYRIC_EDITOR) } else { tick };
                if tick == REPAINT_TIME_BASED {
                    // Animating: frames on the refresh-aligned clock shared with the desktop
                    // lyrics (see `frame_pacer`).
                    ctx.request_repaint_after(frame_pacer::animation_delay(frame_pacer::Window::Main, tick, ctx.input(|i| i.predicted_dt)));
                } else {
                    frame_pacer::still(frame_pacer::Window::Main);
                    ctx.request_repaint_after(tick);
                }
            }
            // The position is frozen; the engine event that ends the state wakes the UI.
            PlaybackState::Buffering | PlaybackState::Seeking => ctx.request_repaint_after(REPAINT_IDLE_PLAYING),
            PlaybackState::Paused | PlaybackState::Stopped => {
                // The clock of the always-on display goes on.
                if let Some(tick) = self.ambient_tick().filter(|_| self.ui.ambient.is_active()) {
                    ctx.request_repaint_after(tick);
                }
            }
        }
    }

    /// [`time_based_interval`] for the current position, lyrics and spectrum.
    fn time_based_tick(&self) -> Duration {
        let pos = self.play_position_ms;
        let (karaoke, to_next) = self.loaded_timeline.as_ref().filter(|t| !t.is_empty()).map_or((false, None), |t| {
            // Same rule as the lyrics views: a karaoke line fills while its highlight is short
            // of the whole line (line-based lines are always fully highlighted).
            let karaoke = self.config.karaoke
                && t.position_at(pos).is_some_and(|p| {
                    let line = &t.lines()[p.line_index];
                    line.is_karaoke() && p.highlighted_chars < line.char_count as f32
                });
            (karaoke, desktop_lyrics::ms_to_next_line(t, pos))
        });
        // Last frame's layout: on the frame the layout turns wide the strip may miss one fast
        // frame; the next pass corrects it.
        let spectrum = self.config.show_spectrum
            && !self.play_path.is_empty()
            && self.ui.page == Page::NowPlaying
            && self.ui.now.layout.is_some_and(|l| l.wide);
        time_based_interval(karaoke, spectrum, to_next)
    }

    /// Hands the state to the background saver when it changed (rate limited).
    fn maybe_submit_state(&mut self) {
        let now = Instant::now();
        if self.playback_state == PlaybackState::Playing
            && self
                .state_last_submit
                .is_none_or(|t| now.duration_since(t) >= POSITION_PERSIST_INTERVAL)
        {
            self.state_dirty = true;
        }
        if !self.state_dirty {
            return;
        }
        if let Some(last) = self.state_last_submit {
            if now.duration_since(last) < STATE_SUBMIT_INTERVAL {
                return;
            }
        }
        self.submit_state_now();
    }
}

impl App for GuiApp {
    /// Everything that is not drawing. eframe calls this before every `ui`, and also while the
    /// window is minimized / hidden (then `ui` is skipped) whenever a repaint was requested
    /// (engine events, workers and media keys request one). So playback keeps advancing,
    /// the gapless successor is queued and the OS media overlay stays current in the
    /// background.
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        frame_pacer::begin(frame_pacer::Window::Main);
        self.poll_fonts(ctx);
        self.poll_device_names();
        crate::presentation::ui::theme::sync(ctx, self.ui.theme, self.ui.accent);
        self.poll_scan_status();
        self.poll_library_sync(ctx);
        self.poll_engine();
        if let Some(wake) = self.poll_sleep_timer() {
            ctx.request_repaint_after(wake);
        }
        self.poll_play_count();
        self.poll_track_info();
        self.poll_library();
        self.poll_loudness();
        self.poll_folder_picker();
        self.poll_autoeq_picker();
        self.poll_peq_export();
        self.poll_report();
        self.poll_auto_eq_curve_picker();
        self.poll_auto_eq();
        self.poll_lyric_alignment(ctx);
        self.poll_lyrics_fetch(ctx);
        self.poll_lyric_batch();
        self.poll_dropped();
        self.poll_playlist_files(ctx);
        self.artwork.poll(ctx);
        self.ensure_play_artwork();
        self.poll_cover_fetch(ctx);
        self.poll_cover_batch();
        self.media.ensure_attached(frame, ctx);
        self.poll_media_controls();
        self.guard_quit_during_lyric_edit(ctx);
        window_scale::install(frame);
        self.track_window_geometry(ctx);
        // `ui` runs `after_frame` once it has drawn. Here it runs only when `ui` will be
        // skipped: the window is hidden, or the previous `logic` was not followed by a `ui`
        // (whatever eframe's reason), so the wake-up is never lost.
        if Self::window_hidden(ctx) || !self.ui_ran_since_logic {
            self.after_frame(ctx);
        }
        self.ui_ran_since_logic = false;
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.ui.ambient.is_active() {
            self.ambient_ui(ui);
        } else {
            self.draw_shell(ui);
        }
        startup_cloak::reveal_when_ready(&ctx);
        // After drawing, so actions from this frame's UI are reflected right away.
        self.after_frame(&ctx);
        self.ui_ran_since_logic = true;
        self.artwork.end_frame();
    }

    /// Transparent, so the desktop lyrics window (same GL context) can be see-through; the main
    /// window paints its whole area itself.
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.shutdown();
    }
}

impl Drop for GuiApp {
    fn drop(&mut self) {
        // `on_exit` normally ran already; this covers other teardown paths.
        self.shutdown();
    }
}

#[cfg(test)]
mod repaint_tick_tests {
    use super::*;

    #[test]
    fn time_based_interval_runs_fast_only_while_something_moves() {
        let ms = Duration::from_millis;
        // A karaoke line still filling, or the spectrum: ~30 fps.
        assert_eq!(time_based_interval(true, false, Some(10_000)), ms(33));
        assert_eq!(time_based_interval(false, true, None), ms(33));
        assert_eq!(time_based_interval(true, true, Some(40)), ms(33));
        // Static lyrics: wake just after the next line starts (+5 ms) ...
        assert_eq!(time_based_interval(false, false, Some(40)), ms(45));
        assert_eq!(time_based_interval(false, false, Some(0)), ms(5));
        // ... but at least every 250 ms for the transport time.
        assert_eq!(time_based_interval(false, false, None), ms(250));
        assert_eq!(time_based_interval(false, false, Some(10_000)), ms(250));
        assert_eq!(time_based_interval(false, false, Some(245)), ms(250));
    }
}
