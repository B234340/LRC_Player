pub mod config_file;pub mod json_store;
pub mod meta_cache;
pub mod playlists_file;
pub mod sqlite_store;
pub mod state_file;
use crate::dto::{EqPresetLibrary, PlaylistDto, StateDto};

pub use lrc_player_adapters_persistence::persistence::{
    JsonStore, MetaCache, SharedMetaCache, SqliteStore, TrackMetadataRow, VersionedLoad, DEFAULT_STATE_SAVE_DEBOUNCE,
};
pub use lrc_player_adapters_persistence::persistence::{m3u, state_saver::write_atomic};
pub type PlaylistsFile = lrc_player_adapters_persistence::persistence::PlaylistsFile<PlaylistDto>;
pub type StateFile = lrc_player_adapters_persistence::persistence::StateFile<StateDto>;
/// `data/eq_presets.json`; opened with `repositories::open_eq_presets`.
pub type EqPresetsFile = lrc_player_adapters_persistence::persistence::VersionedFile<EqPresetLibrary>;
/// Debounced background saver for `state.json` (see adapters-persistence
/// `state_saver`). `StateSaver::open_default()` targets the same file as
/// `StateFile::open()`.
pub type StateSaver = lrc_player_adapters_persistence::persistence::StateSaver<StateDto>;
pub use config_file::ConfigFile;
