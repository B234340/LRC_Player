pub mod build_app_vm;
pub mod device_eq;
pub mod diagnostic_report;
pub mod eq_presets;
pub mod play_track;
pub mod playlist_files;
pub mod redact;
pub mod scan_library;

pub mod add_to_playlist;
pub mod select_album;
pub mod select_artist;
pub mod toggle_pause;
pub mod queue_navigation;

// Explicitly expose usecase modules; avoid glob re-exports to prevent name collisions.
