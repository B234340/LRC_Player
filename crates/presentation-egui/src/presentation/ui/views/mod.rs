//! Page views.

pub mod album_grid;
pub mod ambient;
pub mod desktop_lyrics;
pub mod eq_auto;
pub mod eq_compare;
pub mod eq_graph;
pub mod eq_panel;
pub mod eq_presets;
pub mod lyric_editor;
pub mod lyric_files;
pub mod lyrics_view;
pub mod now_playing;
pub mod queue_panel;
pub mod search;
pub mod settings;
pub mod signal_path;
pub mod track_table;

pub use album_grid::{album_grid, AlbumGridProps, AlbumItem};
pub use eq_graph::{response_graph, EqCurve};
pub use eq_panel::{eq_panel, matching_preset, EqPanelProps, EqPreset, EqTab, EQ_PRESETS};
pub use signal_path::{quality_badge, signal_path_view, QualityBadge};
pub use lyrics_view::{lyrics_view, LyricLine, LyricsProps, LyricsViewState};
pub use now_playing::{make_backdrop, now_playing, NowPlayingProps, NowPlayingState};
pub use queue_panel::{apply_block_reorder, apply_reorder, queue_empty, queue_panel, queue_rows, QueueItem, QueueProps};
pub use search::{filter_and_sort, normalize};
pub use settings::{settings_row, settings_section};
pub use track_table::{track_table, Column, IndexMode, TableLinks, TrackDragPayload, TrackRow, TrackTableProps, TrackTableState};
