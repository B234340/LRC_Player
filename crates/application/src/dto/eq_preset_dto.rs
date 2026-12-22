//! Named EQ presets and the per-device EQ, as stored in `data/eq_presets.json`.
//!
//! The operations are in `usecases::eq_presets` (save, rename, ...) and `usecases::device_eq`
//! (switching with the output device). The EQ in use is not stored here: it stays in
//! `state.json` ([`EqDto`]) and `config.json` ([`ParametricEqSetting`]).

use super::EqDto;
use crate::config::{ParametricEqSetting, PeqChannelModeSetting, PeqChannelSetting, PeqFilterSetting};
use crate::infrastructure::audio::engine::{EQ_MAX_GAIN_DB, PEQ_MAX_FILTERS, PEQ_MAX_GAIN_DB};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Format of `eq_presets.json` written by this version.
pub const EQ_PRESETS_VERSION: u32 = 1;

/// Longest preset name (characters).
pub const EQ_PRESET_NAME_MAX_CHARS: usize = 60;

/// Remembered device EQs kept; the ones left longest ago go first.
pub const REMEMBERED_DEVICE_EQ_MAX: usize = 32;

/// Parametric-EQ frequency range (the PEQ editor's).
const PEQ_FREQ_RANGE_HZ: (f32, f32) = (20.0, 20_000.0);
/// Parametric-EQ Q range (the PEQ editor's).
const PEQ_Q_RANGE: (f32, f32) = (0.1, 10.0);

/// The complete EQ: 10-band graphic EQ and parametric EQ, with their on/off switches.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EqSetup {
    #[serde(default)]
    pub graphic: EqDto,
    #[serde(default)]
    pub parametric: ParametricEqSetting,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EqPreset {
    /// Never changes and is never shown; references use it, so renaming is safe.
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(flatten)]
    pub setup: EqSetup,
}

/// What an output device does to the EQ when it becomes the one in use.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceEqAssignment {
    /// Do not switch.
    #[default]
    Keep,
    /// Both EQs off.
    Off,
    /// The preset with this id.
    Preset(String),
}

/// The EQ a device had when another one took over.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RememberedEq {
    pub device: String,
    /// The device's assignment at that time.
    #[serde(default)]
    pub assignment: DeviceEqAssignment,
    #[serde(default)]
    pub active_preset: Option<String>,
    /// The EQ was only left over from an automatic switch for another device.
    #[serde(default)]
    pub automatic: bool,
    #[serde(flatten)]
    pub setup: EqSetup,
}

/// Per-device EQ. Devices are identified by name: two devices with the same name share an
/// entry.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceEqStore {
    /// Devices without an entry do not switch the EQ.
    pub assignments: BTreeMap<String, DeviceEqAssignment>,
    /// The last device that was in use (kept while none is open, and over a restart).
    pub last_device: Option<String>,
    /// The EQ as the last automatic switch left it, until the user's own EQ is back. While it
    /// equals the EQ in use, that one is not the user's choice for an unassigned device.
    pub automatic: Option<EqSetup>,
    /// Oldest first.
    pub remembered: Vec<RememberedEq>,
}

/// Content of `eq_presets.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EqPresetLibrary {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub presets: Vec<EqPreset>,
    /// Id of the preset the EQ in use was taken from.
    #[serde(default)]
    pub active_preset: Option<String>,
    #[serde(default)]
    pub device_eq: DeviceEqStore,
}

fn default_version() -> u32 {
    EQ_PRESETS_VERSION
}

impl Default for EqPresetLibrary {
    fn default() -> Self {
        Self {
            version: EQ_PRESETS_VERSION,
            presets: Vec::new(),
            active_preset: None,
            device_eq: DeviceEqStore::default(),
        }
    }
}

fn clamp_or(v: f32, (lo, hi): (f32, f32), default: f32) -> f32 {
    if v.is_finite() { v.clamp(lo, hi) } else { default }
}

fn graphic_db(v: f32) -> f32 {
    clamp_or(v, (-EQ_MAX_GAIN_DB, EQ_MAX_GAIN_DB), 0.0)
}

fn peq_db(v: f32) -> f32 {
    clamp_or(v, (-PEQ_MAX_GAIN_DB, PEQ_MAX_GAIN_DB), 0.0)
}

fn peq_filter(f: &PeqFilterSetting) -> PeqFilterSetting {
    let default = PeqFilterSetting::default();
    PeqFilterSetting {
        kind: f.kind,
        freq_hz: clamp_or(f.freq_hz, PEQ_FREQ_RANGE_HZ, default.freq_hz),
        gain_db: peq_db(f.gain_db),
        q: clamp_or(f.q, PEQ_Q_RANGE, default.q),
    }
}

/// The filters in use, in range.
fn peq_filters(filters: &[PeqFilterSetting]) -> impl Iterator<Item = PeqFilterSetting> + '_ {
    filters.iter().take(PEQ_MAX_FILTERS).map(peq_filter)
}

impl EqSetup {
    /// Values brought into the range the app and the engine use, surplus filters dropped.
    pub fn normalized(&self) -> EqSetup {
        let (g, p) = (&self.graphic, &self.parametric);
        EqSetup {
            graphic: EqDto {
                enabled: g.enabled,
                preamp_db: graphic_db(g.preamp_db),
                bands_db: g.bands_db.map(graphic_db),
            },
            parametric: ParametricEqSetting {
                enabled: p.enabled,
                preamp_db: peq_db(p.preamp_db),
                filters: peq_filters(&p.filters).collect(),
                channel_mode: p.channel_mode,
                right: PeqChannelSetting {
                    preamp_db: peq_db(p.right.preamp_db),
                    filters: peq_filters(&p.right.filters).collect(),
                },
            },
        }
    }

    /// Same settings after normalisation. The right channel's set counts only in separate
    /// mode (linked, it is neither shown nor heard). Does not allocate: used every frame.
    pub fn same_as(&self, other: &EqSetup) -> bool {
        let (ga, gb) = (&self.graphic, &other.graphic);
        let (pa, pb) = (&self.parametric, &other.parametric);
        ga.enabled == gb.enabled
            && graphic_db(ga.preamp_db) == graphic_db(gb.preamp_db)
            && ga.bands_db.iter().zip(&gb.bands_db).all(|(a, b)| graphic_db(*a) == graphic_db(*b))
            && pa.enabled == pb.enabled
            && pa.channel_mode == pb.channel_mode
            && peq_db(pa.preamp_db) == peq_db(pb.preamp_db)
            && peq_filters(&pa.filters).eq(peq_filters(&pb.filters))
            && (pa.channel_mode == PeqChannelModeSetting::Linked
                || (peq_db(pa.right.preamp_db) == peq_db(pb.right.preamp_db)
                    && peq_filters(&pa.right.filters).eq(peq_filters(&pb.right.filters))))
    }

    /// Nothing of `live` is lost when `self` takes its place: [`EqSetup::same_as`], and a right
    /// channel that `live` keeps for the next switch to separate mode is in `self` too (or is
    /// what that switch would start from anyway). Does not allocate: used every frame.
    pub fn holds(&self, live: &EqSetup) -> bool {
        let same_set = |a: (f32, &[PeqFilterSetting]), b: (f32, &[PeqFilterSetting])| {
            peq_db(a.0) == peq_db(b.0) && peq_filters(a.1).eq(peq_filters(b.1))
        };
        let (saved, p) = (&self.parametric, &live.parametric);
        let right = (p.right.preamp_db, &p.right.filters[..]);
        self.same_as(live)
            && (p.channel_mode == PeqChannelModeSetting::Separate
                || same_set(right, (0.0, &[]))
                || same_set(right, (p.preamp_db, &p.filters))
                || same_set(right, (saved.right.preamp_db, &saved.right.filters)))
    }

    /// The same values with both EQs switched off.
    pub fn switched_off(&self) -> EqSetup {
        let mut off = self.normalized();
        off.graphic.enabled = false;
        off.parametric.enabled = false;
        off
    }

    /// Both EQs are switched off.
    pub fn is_off(&self) -> bool {
        !self.graphic.enabled && !self.parametric.enabled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter(freq_hz: f32, gain_db: f32, q: f32) -> PeqFilterSetting {
        PeqFilterSetting { freq_hz, gain_db, q, ..Default::default() }
    }

    #[test]
    fn normalisation_clamps_and_drops_surplus_filters() {
        let mut setup = EqSetup::default();
        setup.graphic.preamp_db = f32::NAN;
        setup.graphic.bands_db[0] = 40.0;
        setup.parametric.preamp_db = -99.0;
        setup.parametric.filters = vec![filter(5.0, 99.0, 50.0); PEQ_MAX_FILTERS + 3];
        setup.parametric.right.filters = vec![filter(f32::INFINITY, f32::NAN, f32::NAN)];
        let n = setup.normalized();
        assert_eq!(n.graphic.preamp_db, 0.0);
        assert_eq!(n.graphic.bands_db[0], EQ_MAX_GAIN_DB);
        assert_eq!(n.parametric.preamp_db, -PEQ_MAX_GAIN_DB);
        assert_eq!(n.parametric.filters, vec![filter(20.0, PEQ_MAX_GAIN_DB, 10.0); PEQ_MAX_FILTERS]);
        assert_eq!(n.parametric.right.filters, [PeqFilterSetting::default()]);
        assert_eq!(n.normalized(), n);
        assert!(setup.same_as(&n) && n.same_as(&setup));
    }

    #[test]
    fn every_audible_or_visible_setting_counts_as_a_difference() {
        let mut base = EqSetup::default();
        base.parametric.channel_mode = PeqChannelModeSetting::Separate;
        base.parametric.filters = vec![filter(100.0, 1.0, 1.0)];
        base.parametric.right.filters = vec![filter(200.0, 1.0, 1.0)];
        let edits: [fn(&mut EqSetup); 10] = [
            |s| s.graphic.enabled = true,
            |s| s.graphic.preamp_db = -0.1,
            |s| s.graphic.bands_db[9] = 0.1,
            |s| s.parametric.enabled = true,
            |s| s.parametric.preamp_db = 0.1,
            |s| s.parametric.filters[0].q = 1.1,
            |s| s.parametric.filters.push(PeqFilterSetting::default()),
            |s| s.parametric.channel_mode = PeqChannelModeSetting::Linked,
            |s| s.parametric.right.preamp_db = 0.1,
            |s| s.parametric.right.filters.clear(),
        ];
        for (i, edit) in edits.iter().enumerate() {
            let mut edited = base.clone();
            edit(&mut edited);
            assert!(!edited.same_as(&base) && !base.same_as(&edited), "edit {i}");
        }
        // Linked: the unused right set does not count.
        base.parametric.channel_mode = PeqChannelModeSetting::Linked;
        let mut other = base.clone();
        other.parametric.right = PeqChannelSetting::default();
        assert!(other.same_as(&base));
        // ... to the ear. But it is lost with a setup that does not have it.
        assert!(!other.holds(&base), "a tuned right channel");
        assert!(base.holds(&base) && base.holds(&other), "the same one, none");
        base.parametric.right = PeqChannelSetting { preamp_db: 0.0, filters: base.parametric.filters.clone() };
        assert!(other.holds(&base), "a copy of the shared set");
    }

    #[test]
    fn minimal_and_partial_json_loads() {
        let empty: EqPresetLibrary = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, EqPresetLibrary::default());
        let some: EqPresetLibrary = serde_json::from_str(
            r#"{"version": 1, "presets": [{"id": "a", "name": "A", "parametric": {"enabled": true}}],
                "device_eq": {"assignments": {"DAC": {"preset": "a"}, "TV": "off"}}}"#,
        )
        .unwrap();
        assert!(some.presets[0].setup.parametric.enabled);
        assert_eq!(some.presets[0].setup.graphic, EqDto::default());
        assert_eq!(some.device_eq.assignments["DAC"], DeviceEqAssignment::Preset("a".into()));
        assert_eq!(some.device_eq.assignments["TV"], DeviceEqAssignment::Off);
        assert_eq!(some.device_eq.last_device, None);
    }
}
