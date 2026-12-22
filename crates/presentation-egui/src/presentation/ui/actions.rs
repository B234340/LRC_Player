//! User intents emitted by the `ui` components.
//!
//! Components never call into the application; they return [`UiAction`]s that the app
//! interprets. All payloads are plain data so the enum stays independent of other crates
//! (except the engine's [`EqSettings`] / [`ParametricEq`], whose APIs are stable).

use std::path::PathBuf;

pub use lrc_player_application::dto::DeviceEqAssignment;
pub use lrc_player_application::infrastructure::audio::engine::{
    AutoEqOptions, EqSettings, ParametricEq, PeqChannelMode, PeqSide,
};
pub use crate::presentation::ui::views::eq_auto::CurveSlot;
pub use crate::presentation::ui::views::lyric_editor::LyricEditorAction;

/// Top-level pages reachable from the sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Page {
    #[default]
    NowPlaying,
    Library,
    /// Full-page play queue (now playing + up next).
    Queue,
    Albums,
    Artists,
    Playlists,
    Folders,
    Settings,
}

impl Page {
    /// Pages in sidebar order (Settings is pinned to the bottom separately).
    pub const MAIN: [Page; 7] = [
        Page::NowPlaying,
        Page::Queue,
        Page::Library,
        Page::Albums,
        Page::Artists,
        Page::Playlists,
        Page::Folders,
    ];
}

/// Content of the toggleable right-hand panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RightPanel {
    Queue,
    Lyrics,
}

/// Repeat mode shown by the transport bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

/// Sortable track-table columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum SortColumn {
    /// Original (library / playlist) order.
    #[default]
    Index,
    Title,
    Artist,
    Album,
    Duration,
    Year,
    Genre,
}

/// Sort column + direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct SortSpec {
    pub column: SortColumn,
    pub descending: bool,
}

/// Sleep timer setting chosen in the transport bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SleepTimerChoice {
    Off,
    /// Pause after this many minutes.
    Minutes(u32),
    /// Stop when the playing track ends.
    EndOfTrack,
}

impl SleepTimerChoice {
    /// The choices offered in the menu (after "Off").
    pub const MINUTES: [u32; 6] = [15, 30, 45, 60, 90, 120];
}

/// Playback speeds offered in the play button menu and Settings.
pub const SPEED_CHOICES: [f32; 8] = [0.5, 0.75, 0.9, 1.0, 1.1, 1.25, 1.5, 2.0];

/// "1.25×".
pub fn speed_label(speed: f32) -> String {
    let s = format!("{speed:.2}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    format!("{s}×")
}

/// What the transport bar shows about a running sleep timer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepTimerStatus {
    /// Seconds left (rounded up).
    Remaining(u64),
    EndOfTrack,
}

/// What one side of an EQ comparison plays.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EqCompareSource {
    /// The user's EQ as it is now, saved or not.
    Current,
    /// Both EQs off.
    Off,
    /// The preset with this id.
    Preset(String),
}

/// One of the two buttons of an EQ comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EqCompareSlot {
    A,
    B,
}

/// Answer to a round of a blind comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EqCompareVote {
    Prefer(EqCompareSlot),
    NoDifference,
}

/// The comparison being prepared in the EQ popover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EqCompareSetup {
    pub a: EqCompareSource,
    pub b: EqCompareSource,
    pub blind: bool,
}

/// What the UI may show about a running EQ comparison.
#[derive(Clone, Debug, PartialEq)]
pub struct EqCompareStatus {
    /// Slot that is audible.
    pub playing: EqCompareSlot,
    /// What A and B are; `None` during a blind round, which must not reveal it.
    pub candidates: Option<[EqCompareCandidate; 2]>,
    /// Blind rounds answered so far.
    pub rounds: u32,
    /// Answers of the blind rounds, once the user asked for them.
    pub results: Option<EqCompareResults>,
}

impl EqCompareStatus {
    /// A blind round is running.
    pub fn blind(&self) -> bool {
        self.candidates.is_none()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct EqCompareCandidate {
    pub source: EqCompareSource,
    /// Name of a preset.
    pub name: Option<String>,
    /// Attenuation that makes A and B equally loud (dB, <= 0).
    pub trim_db: f32,
}

/// Outcome of the blind rounds; `votes` is in the order of [`EqCompareStatus::candidates`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EqCompareResults {
    pub votes: [u32; 2],
    pub ties: u32,
}

impl EqCompareResults {
    pub fn rounds(&self) -> u32 {
        self.votes[0] + self.votes[1] + self.ties
    }
}

/// What became of an imported playlist file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaylistImportSummary {
    /// Name of the new playlist, or of the file when there was nothing to add.
    pub name: String,
    pub playlist_id: Option<String>,
    pub added: usize,
    /// Entries whose file was not found, as written in the playlist.
    pub missing: Vec<String>,
    pub streams: usize,
    pub unsupported: usize,
    pub duplicates: usize,
}

impl PlaylistImportSummary {
    /// Entries that did not get into the playlist.
    pub fn left_out(&self) -> usize {
        self.missing.len() + self.streams + self.unsupported + self.duplicates
    }
}

/// Every user intent the `ui` components can emit.
#[derive(Clone, Debug, PartialEq)]
pub enum UiAction {
    // ----- transport -----
    PlayPause,
    Next,
    Previous,
    /// Absolute seek, in ms.
    Seek(u64),
    /// Relative seek, in ms (keyboard ←/→).
    SeekRelative(i64),
    /// New volume as a *linear gain* `0.0..=1.0` (already mapped with `ui_to_gain`).
    SetVolume(f32),
    /// Louder / quieter by this many steps of `VOLUME_STEP` (↑/↓, mouse wheel), from the stored
    /// volume also while muted. Louder unmutes.
    StepVolume(f32),
    ToggleMute,
    ToggleShuffle,
    CycleRepeat,
    /// Set / cancel the sleep timer.
    SetSleepTimer(SleepTimerChoice),
    /// Playback speed (1 = normal).
    SetSpeed(f32),

    // ----- navigation / chrome -----
    Navigate(Page),
    /// Go back to the previous location (← button, mouse back button, Alt+←).
    Back,
    ToggleSidebar,
    ToggleRightPanel(RightPanel),
    /// Toggle the EQ popover/window.
    ToggleEq,
    /// Focus the page's search box (Ctrl/Cmd+F).
    FocusSearch,
    OpenPlaylist(String),
    /// Open the album page (key from `AlbumCard::key`).
    OpenAlbum(String),
    /// Open the artist page by artist name.
    OpenArtist(String),
    /// Open the artist page in a given grouping (`album_artist` = Album artist mode), e.g.
    /// from the artist shown on an album card.
    OpenArtistAs { name: String, album_artist: bool },

    // ----- library / tracks -----
    /// Replace the queue with `paths` and start at `start`.
    PlayTracks { paths: Vec<PathBuf>, start: usize },
    /// Play the whole album (key from `AlbumCard::key`).
    PlayAlbum(String),
    /// Insert right after the current track.
    PlayNext(Vec<PathBuf>),
    /// Append to the end of the queue.
    Enqueue(Vec<PathBuf>),
    AddToPlaylist { playlist_id: String, paths: Vec<PathBuf> },
    /// Ask for the name of a new playlist with these tracks (may be none).
    NewPlaylist(Vec<PathBuf>),
    /// Add the tracks to / remove them from the favorites list.
    SetFavorite { paths: Vec<PathBuf>, favorite: bool },
    /// Toggle the favorite state of the playing track.
    ToggleFavoriteCurrent,
    /// Show the album the track belongs to (album name, artist).
    ShowAlbum { album: String, artist: String },
    /// Open the artist page of a track's artist (switches the Artists view to "Artist").
    ShowArtist(String),
    /// Open the album page of the album `path` belongs to.
    ShowAlbumOfTrack(PathBuf),
    OpenContainingFolder(PathBuf),
    ShowDetails(PathBuf),
    /// Table header clicked.
    Sort(SortSpec),
    /// Search query changed.
    Search(String),
    /// Rows of a reorderable track table were dragged: `rows` (ascending) and `to` are indices
    /// into the table's *source rows* (`to` is the insertion index before removal). The rows
    /// move together, keeping their order.
    ReorderRows { rows: Vec<usize>, to: usize },
    /// Remove rows (source-row indices) from the list the table shows (e.g. a playlist).
    RemoveRows(Vec<usize>),
    /// Show / hide an optional track-table column (header context menu).
    SetColumnVisible { column: crate::presentation::ui::views::Column, visible: bool },

    // ----- playlist files -----
    /// Choose M3U / M3U8 files to import (native dialog).
    ImportPlaylists,
    /// Stop reading them.
    CancelPlaylistImport,
    /// Show what an import left out.
    ShowPlaylistImport(std::sync::Arc<PlaylistImportSummary>),
    /// Save a playlist as an M3U8 / M3U file (native dialog).
    ExportPlaylist(String),

    // ----- queue -----
    /// (queue index, like `QueueRemove`)
    QueuePlayIndex(usize),
    /// Move a row: `from` and `to` (insertion index before the removal) are positions in the
    /// shown order, which is the shuffled one while shuffling.
    QueueReorder { from: usize, to: usize },
    QueueRemove(usize),
    QueueClear,
    QueueSaveAsPlaylist,
    /// Insert tracks before position `at` of the shown order (drag & drop onto the queue).
    QueueInsert { paths: Vec<PathBuf>, at: usize },

    // ----- lyrics -----
    /// Seek to the start of lyric line `index` (`start_ms` is the line's lyric time,
    /// before offsets; prefer `LyricsTimeline::seek_position_for_line(index)`).
    SeekToLyricLine { index: usize, start_ms: u64 },
    LyricOffsetDelta(i64),
    LyricOffsetReset,
    SaveLyricOffset,
    /// Shift the lyric text by this many lines (relative; positive = later).
    LyricShiftLines(i32),
    /// Shift the karaoke text by this many characters (relative; positive = later).
    LyricShiftChars(i32),
    /// Undo the text shift.
    LyricShiftReset,
    /// Generate per-character timing with the external command (settings).
    GenerateLyricTiming,
    /// Look the playing track's lyrics up online (LRCLIB).
    FetchLyricsOnline,
    /// Use these lyrics for the track (`path` = the track itself: those in its tags).
    ChooseLyrics { track: String, path: PathBuf },
    /// Take an assigned `.lrc` off the playing track (the file stays).
    UnassignLyrics(PathBuf),
    /// The lyric timing editor (`app/lyric_editor.rs`).
    LyricEditor(LyricEditorAction),
    /// New lyric font size (points of the *active* line).
    SetLyricFontSize(f32),
    /// Show / hide the desktop lyrics window.
    ToggleDesktopLyrics,
    /// Start / leave the always-on display (full screen).
    ToggleAmbient,
    /// Lock (click-through) / unlock the desktop lyrics window.
    SetDesktopLyricsLocked(bool),

    // ----- EQ -----
    SetEq(EqSettings),
    /// New parametric-EQ settings (full replacement).
    SetParametricEq(ParametricEq),
    /// Switch the EQ popover tab.
    SetEqTab(crate::presentation::ui::views::EqTab),
    /// Open the AutoEq / Equalizer APO profile file dialog.
    ImportAutoEqFile,
    /// Import an AutoEq / Equalizer APO profile from text (clipboard paste).
    ImportAutoEqText(String),
    /// L+R (one filter set) or L・R 別.
    SetPeqChannelMode(PeqChannelMode),
    /// Channel shown / edited in L・R 別.
    SetPeqEditSide(PeqSide),
    /// Copy this channel's filters + preamp to the other channel.
    CopyPeqChannel(PeqSide),
    /// Expand / collapse the 自動作成 section.
    ToggleAutoEqSection,
    /// Open the file dialog for a target / measurement curve.
    PickAutoEqCurve(CurveSlot),
    ClearAutoEqCurve(CurveSlot),
    SetAutoEqTargetFlat(bool),
    SetAutoEqSameSource(bool),
    SetAutoEqOptions(AutoEqOptions),
    /// Fit the filters (worker thread).
    RunAutoEq,
    /// Restore the filters from before the last auto-create.
    UndoAutoEq,
    /// Save the parametric EQ as an Equalizer APO file (native dialog).
    ExportPeqFile,

    // ----- EQ presets -----
    /// Save the EQ in use as a new preset with this name; it becomes the active one.
    SaveEqPreset(String),
    /// `SaveEqPreset`, then `then` if it was saved.
    SaveEqPresetThen { name: String, then: Box<UiAction> },
    /// Store the EQ in use in the active preset.
    OverwriteEqPreset,
    /// `OverwriteEqPreset`, then this if it was saved.
    OverwriteEqPresetThen(Box<UiAction>),
    RenameEqPreset { id: String, name: String },
    DuplicateEqPreset(String),
    DeleteEqPreset(String),
    /// Replace the EQ in use with a preset (see `GuiApp::eq_unsaved` for a warning).
    ApplyEqPreset(String),
    /// Undo the edits since the active preset was saved.
    RevertEqPreset,
    /// What the output device does to the EQ when it comes into use (at once if it is in use).
    SetDeviceEq { device: String, assignment: DeviceEqAssignment },

    /// Ask for a name, then `SaveEqPreset`.
    AskSaveEqPreset,
    AskRenameEqPreset(String),
    AskDeleteEqPreset(String),
    /// Run this action, after a confirmation if it would lose EQ settings no preset holds.
    ConfirmEqReplace(Box<UiAction>),

    // ----- EQ comparison -----
    /// Show the choice of A and B in the EQ popover.
    OpenEqCompareSetup,
    /// Change that choice / leave it.
    SetEqCompareSetup(Option<EqCompareSetup>),
    /// Start comparing (a running comparison is replaced).
    StartEqCompare { a: EqCompareSource, b: EqCompareSource, blind: bool },
    /// Listen to A or B.
    PlayEqCompare(EqCompareSlot),
    /// Answer the blind round and start the next one.
    VoteEqCompare(EqCompareVote),
    /// End the blind rounds and show what A and B are and the answers.
    RevealEqCompare,
    /// End the comparison and keep this side as the EQ in use.
    AdoptEqCompare(EqCompareSlot),
    /// End the comparison with the EQ from before it.
    EndEqCompare,
    /// Toggle the signal-path popover (transport quality indicator).
    ToggleSignalPath,

    /// Take back the edit a toast offers to undo (`app/undo.rs`).
    Undo(u64),

    // ----- folders / scan -----
    AddFolder,
    /// Remove a folder from the music (`lyrics: false`) or the lyrics list.
    RemoveFolder { path: PathBuf, lyrics: bool },
    Rescan,
    DropFiles(Vec<PathBuf>),

    // ----- appearance -----
    SetTheme(crate::presentation::ui::theme::ThemeMode),
    SetAccent(crate::presentation::ui::theme::Accent),
}
