use crate::dto::{EqPresetLibrary, EQ_PRESETS_VERSION};
use crate::infrastructure::persistence::{EqPresetsFile, VersionedLoad};
use anyhow::Result;

/// Application-level repository for the EQ presets and the per-device EQ.
pub trait EqPresetRepository {
    /// The stored library, normalised. Start with `EqPresetLibrary::default()` for every other
    /// result; for `Newer` (and `Unreadable` with `kept: None`) saving is refused.
    fn load_eq_presets(&self) -> VersionedLoad<EqPresetLibrary>;
    fn save_eq_presets(&self, library: &EqPresetLibrary) -> Result<()>;
}

/// `data/eq_presets.json` next to the executable.
pub fn open_eq_presets() -> Result<EqPresetsFile> {
    EqPresetsFile::open("eq_presets.json", EQ_PRESETS_VERSION)
}

impl EqPresetRepository for EqPresetsFile {
    fn load_eq_presets(&self) -> VersionedLoad<EqPresetLibrary> {
        let found = match self.load() {
            VersionedLoad::Loaded(library) => VersionedLoad::Loaded(library.normalized()),
            other => other,
        };
        if let Some(reason) = self.save_blocked() {
            tracing::warn!("{reason}; it will not be overwritten");
        }
        found
    }

    fn save_eq_presets(&self, library: &EqPresetLibrary) -> Result<()> {
        self.save(library)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ParametricEqSetting, PeqChannelModeSetting, PeqChannelSetting, PeqFilterSetting};
    use crate::dto::{DeviceEqAssignment, EqDto, EqSetup};

    fn open(dir: &tempfile::TempDir) -> EqPresetsFile {
        EqPresetsFile::open_with_path(dir.path().join("eq_presets.json"), EQ_PRESETS_VERSION).unwrap()
    }

    #[test]
    fn everything_survives_a_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let file = open(&dir);
        assert_eq!(file.load_eq_presets(), VersionedLoad::Missing);
        let filter = |freq_hz, gain_db| PeqFilterSetting { freq_hz, gain_db, q: 1.1, ..Default::default() };
        let live = EqSetup {
            graphic: EqDto { enabled: true, preamp_db: -2.3, bands_db: [0.1, -0.7, 3.3, 0.0, 0.0, 1.9, 0.0, 0.0, -11.7, 5.1] },
            parametric: ParametricEqSetting {
                enabled: false,
                preamp_db: -6.2,
                filters: vec![filter(105.3, 4.2), filter(8_123.4, -3.1)],
                channel_mode: PeqChannelModeSetting::Separate,
                right: PeqChannelSetting { preamp_db: 1.7, filters: vec![filter(33.3, 0.3)] },
            },
        };
        let mut library = EqPresetLibrary::default();
        library.device_changed(Some("DAC"), &live);
        let id = library.save_new("ヘッドホン", &live).unwrap();
        library.set_device_assignment("DAC", DeviceEqAssignment::Preset(id.clone()), &live).unwrap();
        library.device_changed(Some("Speakers"), &live);
        file.save_eq_presets(&library).unwrap();

        let VersionedLoad::Loaded(back) = open(&dir).load_eq_presets() else { panic!("not loaded") };
        assert_eq!(back, library);
        assert_eq!(back.active_id(), Some(id.as_str()));
        assert!(!back.is_edited(&live), "exact to the last bit after a round trip");
        assert_eq!(back.preset(&id).unwrap().setup, live);
    }

    #[test]
    fn a_newer_file_loads_nothing_and_stays() {
        let dir = tempfile::tempdir().unwrap();
        let file = open(&dir);
        let text = r#"{"version": 99, "presets": "different"}"#;
        std::fs::write(file.path(), text).unwrap();
        assert_eq!(file.load_eq_presets(), VersionedLoad::Newer { version: 99 });
        assert!(file.save_eq_presets(&EqPresetLibrary::default()).is_err());
        assert_eq!(std::fs::read_to_string(file.path()).unwrap(), text);
    }

    #[test]
    fn a_broken_file_is_kept_aside() {
        let dir = tempfile::tempdir().unwrap();
        let file = open(&dir);
        std::fs::write(file.path(), r#"{"version": 1, "presets": [{"id": "#).unwrap();
        assert!(matches!(file.load_eq_presets(), VersionedLoad::Unreadable { kept: Some(_), .. }));
        file.save_eq_presets(&EqPresetLibrary::default()).unwrap();
        assert_eq!(file.load_eq_presets(), VersionedLoad::Loaded(EqPresetLibrary::default()));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
