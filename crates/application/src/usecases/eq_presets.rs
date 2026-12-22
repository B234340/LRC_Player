//! Operations on the named EQ presets. Pure logic, no I/O.
//!
//! The caller owns the EQ in use ("live"): it passes it in, and applies the [`EqSetup`]s it
//! gets back. Everything that returns `Ok` / `Some` may have changed the library, which is
//! then to be saved (`EqPresetRepository`).

use crate::config::ParametricEqSetting;
use crate::dto::{
    DeviceEqAssignment, EqDto, EqPreset, EqPresetLibrary, EqSetup, EQ_PRESETS_VERSION, EQ_PRESET_NAME_MAX_CHARS,
    REMEMBERED_DEVICE_EQ_MAX,
};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EqPresetError {
    /// The name is empty (or only white space).
    EmptyName,
    /// No preset with that id.
    NotFound,
    /// No preset is active.
    NoActivePreset,
}

impl std::fmt::Display for EqPresetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            EqPresetError::EmptyName => "the preset name is empty",
            EqPresetError::NotFound => "the preset does not exist",
            EqPresetError::NoActivePreset => "no preset is active",
        })
    }
}

impl std::error::Error for EqPresetError {}

/// `name` on one line, trimmed and at most [`EQ_PRESET_NAME_MAX_CHARS`] long; `None` if
/// nothing is left.
pub fn clean_preset_name(name: &str) -> Option<String> {
    let line: String = name.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let name = truncated(line.trim(), EQ_PRESET_NAME_MAX_CHARS);
    (!name.is_empty()).then_some(name)
}

pub(crate) fn truncated(s: &str, chars: usize) -> String {
    s.chars().take(chars).collect::<String>().trim_end().to_string()
}

/// `name` if it is free, else with the first free number: "Name (2)", "Name (3)", ...
/// Upper and lower case count as the same name.
fn unique_name<'a>(name: &str, taken: impl Iterator<Item = &'a EqPreset>) -> String {
    let taken: HashSet<String> = taken.map(|p| p.name.to_lowercase()).collect();
    numbered_name(name, EQ_PRESET_NAME_MAX_CHARS, |name| taken.contains(&name.to_lowercase()))
}

/// `name` if it is free, else with the first free number, at most `max_chars` long.
pub(crate) fn numbered_name(name: &str, max_chars: usize, taken: impl Fn(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_string();
    }
    // "Name (2)" counts on as "Name (3)", not "Name (2) (2)".
    let base = name
        .strip_suffix(')')
        .and_then(|s| s.rsplit_once(" ("))
        .filter(|(base, n)| !base.is_empty() && !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
        .map_or(name, |(base, _)| base);
    (2..)
        .map(|n| {
            let suffix = format!(" ({n})");
            truncated(base, max_chars - suffix.len()) + &suffix
        })
        .find(|candidate| !taken(candidate))
        .expect("some number is free")
}

fn new_id(presets: &[EqPreset]) -> String {
    loop {
        let id = format!("{:016x}", rand::random::<u64>());
        if presets.iter().all(|p| p.id != id) {
            return id;
        }
    }
}

impl EqPresetLibrary {
    /// A loaded library brought into a valid state (the file may have been edited by hand):
    /// values in range, ids and names present and unique, no reference to a missing preset.
    pub fn normalized(self) -> Self {
        let mut presets: Vec<EqPreset> = Vec::with_capacity(self.presets.len());
        for p in self.presets {
            let id = if p.id.is_empty() || presets.iter().any(|q| q.id == p.id) { new_id(&presets) } else { p.id };
            let name = clean_preset_name(&p.name).unwrap_or_else(|| "Preset".to_string());
            let name = unique_name(&name, presets.iter());
            presets.push(EqPreset { id, name, setup: p.setup.normalized() });
        }
        let mut library = Self { version: EQ_PRESETS_VERSION, presets, ..self };
        let store = &mut library.device_eq;
        store.automatic = store.automatic.take().map(|s| s.normalized());
        // One entry per device: the newest.
        let mut seen = HashSet::new();
        store.remembered.reverse();
        store.remembered.retain(|r| seen.insert(r.device.clone()));
        store.remembered.truncate(REMEMBERED_DEVICE_EQ_MAX);
        store.remembered.reverse();
        for r in &mut store.remembered {
            r.setup = r.setup.normalized();
        }
        library.drop_dangling_references();
        library
    }

    /// Clears every reference to a preset that does not exist.
    fn drop_dangling_references(&mut self) {
        let ids: HashSet<&str> = self.presets.iter().map(|p| p.id.as_str()).collect();
        let dangling = |a: &DeviceEqAssignment| matches!(a, DeviceEqAssignment::Preset(id) if !ids.contains(id.as_str()));
        let known = |id: &String| ids.contains(id.as_str());
        self.active_preset = self.active_preset.take().filter(known);
        self.device_eq.assignments.retain(|_, a| *a != DeviceEqAssignment::Keep && !dangling(a));
        for r in &mut self.device_eq.remembered {
            r.active_preset = r.active_preset.take().filter(known);
            if dangling(&r.assignment) {
                r.assignment = DeviceEqAssignment::Keep;
            }
        }
    }

    pub fn preset(&self, id: &str) -> Option<&EqPreset> {
        self.presets.iter().find(|p| p.id == id)
    }

    fn index_of(&self, id: &str) -> Result<usize, EqPresetError> {
        self.presets.iter().position(|p| p.id == id).ok_or(EqPresetError::NotFound)
    }

    pub fn active(&self) -> Option<&EqPreset> {
        self.preset(self.active_preset.as_deref()?)
    }

    pub fn active_id(&self) -> Option<&str> {
        self.active().map(|p| p.id.as_str())
    }

    /// The live EQ differs from the active preset (`false` without one). A right channel tuned
    /// before going back to linked mode counts, although it is not heard.
    pub fn is_edited(&self, live: &EqSetup) -> bool {
        self.active().is_some_and(|p| !p.setup.holds(live))
    }

    /// Replacing the live EQ would lose settings that no preset holds. An EQ without any
    /// effect on the sound (whatever its switches) is not worth a warning.
    pub fn is_unsaved(&self, live: &EqSetup) -> bool {
        let EqSetup { graphic, parametric } = live.normalized();
        let blank = graphic == EqDto { enabled: graphic.enabled, ..Default::default() }
            && parametric
                == ParametricEqSetting {
                    enabled: parametric.enabled,
                    channel_mode: parametric.channel_mode,
                    ..Default::default()
                };
        !blank && !self.presets.iter().any(|p| p.setup.holds(live))
    }

    /// Saves `live` as a new preset, which becomes the active one. Returns its id; the name
    /// gets a number when it is taken.
    pub fn save_new(&mut self, name: &str, live: &EqSetup) -> Result<String, EqPresetError> {
        let name = clean_preset_name(name).ok_or(EqPresetError::EmptyName)?;
        let name = unique_name(&name, self.presets.iter());
        let id = new_id(&self.presets);
        self.presets.push(EqPreset { id: id.clone(), name, setup: live.normalized() });
        self.active_preset = Some(id.clone());
        Ok(id)
    }

    /// Stores `live` in the active preset.
    pub fn overwrite_active(&mut self, live: &EqSetup) -> Result<(), EqPresetError> {
        let id = self.active_id().ok_or(EqPresetError::NoActivePreset)?.to_string();
        let index = self.index_of(&id)?;
        let old = std::mem::replace(&mut self.presets[index].setup, live.normalized());
        // Devices that were left with this preset unedited get the new version when they
        // return, not the old one as an "edit".
        for r in &mut self.device_eq.remembered {
            if r.active_preset.as_deref() == Some(id.as_str()) && old.holds(&r.setup) {
                r.setup = live.normalized();
            }
        }
        Ok(())
    }

    /// Renames a preset and returns the name it got (numbered when taken by another one).
    pub fn rename(&mut self, id: &str, name: &str) -> Result<String, EqPresetError> {
        let index = self.index_of(id)?;
        let name = clean_preset_name(name).ok_or(EqPresetError::EmptyName)?;
        let name = unique_name(&name, self.presets.iter().filter(|p| p.id != id));
        self.presets[index].name = name.clone();
        Ok(name)
    }

    /// Adds a copy right after the original and returns its id. The active preset stays.
    pub fn duplicate(&mut self, id: &str) -> Result<String, EqPresetError> {
        let index = self.index_of(id)?;
        let mut copy = self.presets[index].clone();
        copy.id = new_id(&self.presets);
        copy.name = unique_name(&copy.name, self.presets.iter());
        let new = copy.id.clone();
        self.presets.insert(index + 1, copy);
        Ok(new)
    }

    /// Deletes a preset and every reference to it: devices it was assigned to no longer
    /// switch. The live EQ is not affected.
    pub fn delete(&mut self, id: &str, live: &EqSetup) -> Result<EqPreset, EqPresetError> {
        let index = self.index_of(id)?;
        // The device in use may lose its assignment; what is live now still came from it.
        if self.live_is_automatic(live) {
            self.device_eq.automatic = Some(live.normalized());
        }
        let removed = self.presets.remove(index);
        self.drop_dangling_references();
        Ok(removed)
    }

    /// Makes a preset the active one and returns the EQ to apply.
    pub fn apply(&mut self, id: &str) -> Result<EqSetup, EqPresetError> {
        let setup = self.preset(id).ok_or(EqPresetError::NotFound)?.setup.clone();
        self.active_preset = Some(id.to_string());
        Ok(setup)
    }

    /// The EQ to apply to undo the edits since the active preset was saved.
    pub fn revert(&self) -> Result<EqSetup, EqPresetError> {
        self.active().map(|p| p.setup.clone()).ok_or(EqPresetError::NoActivePreset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PeqFilterSetting;
    use crate::dto::RememberedEq;

    fn eq(gain: f32) -> EqSetup {
        let mut s = EqSetup::default();
        s.graphic.enabled = true;
        s.graphic.bands_db[2] = gain;
        s.parametric.enabled = true;
        s.parametric.filters = vec![PeqFilterSetting { gain_db: gain, ..Default::default() }];
        s
    }

    fn names(l: &EqPresetLibrary) -> Vec<&str> {
        l.presets.iter().map(|p| p.name.as_str()).collect()
    }

    #[test]
    fn a_new_library_has_no_active_preset() {
        let l = EqPresetLibrary::default();
        assert_eq!(l.active_id(), None);
        assert!(!l.is_edited(&eq(3.0)));
        assert_eq!(l.revert(), Err(EqPresetError::NoActivePreset));
    }

    #[test]
    fn save_edit_overwrite_revert() {
        let mut l = EqPresetLibrary::default();
        assert_eq!(l.overwrite_active(&eq(1.0)), Err(EqPresetError::NoActivePreset));
        let a = l.save_new("  A \n", &eq(1.0)).unwrap();
        assert_eq!((l.active_id(), names(&l)), (Some(a.as_str()), vec!["A"]));
        assert!(!l.is_edited(&eq(1.0)));
        assert!(l.is_edited(&eq(2.0)));
        assert_eq!(l.revert().unwrap(), eq(1.0));
        l.overwrite_active(&eq(2.0)).unwrap();
        assert!(!l.is_edited(&eq(2.0)));
        assert_eq!(l.revert().unwrap(), eq(2.0));

        let b = l.save_new("B", &eq(3.0)).unwrap();
        assert_eq!(l.active_id(), Some(b.as_str()));
        assert_eq!(l.apply(&a).unwrap(), eq(2.0));
        assert_eq!(l.active_id(), Some(a.as_str()));
        assert_eq!(l.apply("nope"), Err(EqPresetError::NotFound));
        assert_eq!(l.active_id(), Some(a.as_str()));
    }

    #[test]
    fn edited_compares_clamped_values() {
        let mut l = EqPresetLibrary::default();
        l.save_new("Loud", &eq(99.0)).unwrap();
        assert!(!l.is_edited(&eq(99.0)));
        assert!(!l.is_edited(&l.revert().unwrap()));
        let mut off = eq(99.0);
        off.graphic.enabled = false;
        assert!(l.is_edited(&off), "the switches are part of the preset");
    }

    /// Linked again after tuning the right channel: heard like the preset, but the right
    /// channel would be gone.
    #[test]
    fn a_right_channel_kept_while_linked_is_an_edit() {
        use crate::config::{PeqChannelModeSetting, PeqChannelSetting};
        let mut l = EqPresetLibrary::default();
        l.save_new("P", &eq(1.0)).unwrap();
        let mut live = eq(1.0);
        live.parametric.right = PeqChannelSetting { preamp_db: -2.0, filters: eq(4.0).parametric.filters };
        assert!(l.is_edited(&live) && l.is_unsaved(&live));
        l.overwrite_active(&live).unwrap();
        assert!(!l.is_edited(&live) && !l.is_unsaved(&live));
        assert_eq!(l.revert().unwrap(), live);
        live.parametric.channel_mode = PeqChannelModeSetting::Separate;
        assert!(l.is_edited(&live));
    }

    #[test]
    fn unsaved_means_no_preset_holds_it() {
        let mut l = EqPresetLibrary::default();
        assert!(!l.is_unsaved(&EqSetup::default()));
        let mut on_but_flat = EqSetup::default();
        on_but_flat.graphic.enabled = true;
        assert!(!l.is_unsaved(&on_but_flat));
        assert!(l.is_unsaved(&eq(1.0)));
        let a = l.save_new("A", &eq(1.0)).unwrap();
        l.save_new("B", &eq(2.0)).unwrap();
        assert!(!l.is_unsaved(&eq(1.0)), "held by A although B is active");
        l.delete(&a, &eq(2.0)).unwrap();
        assert!(l.is_unsaved(&eq(1.0)));
    }

    #[test]
    fn names_are_cleaned_and_unique() {
        let mut l = EqPresetLibrary::default();
        let e = EqSetup::default();
        for bad in ["", "   ", "\n\t"] {
            assert_eq!(l.save_new(bad, &e), Err(EqPresetError::EmptyName));
        }
        assert!(l.presets.is_empty() && l.active_id().is_none());
        for name in ["HD 600", "hd 600", "HD 600", "HD 600 (2)"] {
            l.save_new(name, &e).unwrap();
        }
        assert_eq!(names(&l), ["HD 600", "hd 600 (2)", "HD 600 (3)", "HD 600 (4)"]);

        let long = "長".repeat(200);
        l.save_new(&long, &e).unwrap();
        l.save_new(&long, &e).unwrap();
        let last = l.presets.last().unwrap();
        assert_eq!(last.name.chars().count(), EQ_PRESET_NAME_MAX_CHARS);
        assert!(last.name.ends_with(" (2)"));
    }

    #[test]
    fn rename_keeps_the_id_and_does_not_collide_with_itself() {
        let mut l = EqPresetLibrary::default();
        let a = l.save_new("A", &eq(1.0)).unwrap();
        l.save_new("B", &eq(2.0)).unwrap();
        assert_eq!(l.rename(&a, "a").unwrap(), "a", "only the case changed");
        assert_eq!(l.rename(&a, "b").unwrap(), "b (2)");
        assert_eq!(l.rename(&a, " "), Err(EqPresetError::EmptyName));
        assert_eq!(l.rename("nope", "x"), Err(EqPresetError::NotFound));
        assert_eq!(l.preset(&a).unwrap().name, "b (2)");
    }

    #[test]
    fn duplicate_is_independent_and_leaves_the_active_preset() {
        let mut l = EqPresetLibrary::default();
        let a = l.save_new("A", &eq(1.0)).unwrap();
        let b = l.save_new("B", &eq(2.0)).unwrap();
        let copy = l.duplicate(&a).unwrap();
        assert_eq!(names(&l), ["A", "A (2)", "B"]);
        assert_eq!(l.active_id(), Some(b.as_str()));
        l.apply(&copy).unwrap();
        l.overwrite_active(&eq(5.0)).unwrap();
        assert_eq!(l.preset(&a).unwrap().setup, eq(1.0));
    }

    #[test]
    fn delete_clears_every_reference() {
        let mut l = EqPresetLibrary::default();
        let a = l.save_new("A", &eq(1.0)).unwrap();
        let b = l.save_new("B", &eq(2.0)).unwrap();
        for (device, id) in [("DAC", &a), ("TV", &b)] {
            l.set_device_assignment(device, DeviceEqAssignment::Preset(id.clone()), &eq(1.0)).unwrap();
        }
        l.apply(&a).unwrap();
        l.device_eq.remembered = [&a, &b]
            .map(|id| RememberedEq {
                device: format!("was {id}"),
                assignment: DeviceEqAssignment::Preset(id.clone()),
                active_preset: Some(id.clone()),
                automatic: false,
                setup: eq(9.0),
            })
            .to_vec();
        assert_eq!(l.delete(&a, &eq(1.0)).unwrap().name, "A");
        assert_eq!(l.active_id(), None);
        assert_eq!(l.device_assignment("DAC"), DeviceEqAssignment::Keep);
        assert_eq!(l.device_assignment("TV"), DeviceEqAssignment::Preset(b.clone()));
        let [ra, rb] = &l.device_eq.remembered[..] else { panic!() };
        assert_eq!((&ra.assignment, &ra.active_preset), (&DeviceEqAssignment::Keep, &None));
        assert_eq!(ra.setup, eq(9.0), "the remembered EQ itself is kept");
        assert_eq!(rb.active_preset.as_ref(), Some(&b));
        assert_eq!(l.delete(&a, &eq(1.0)), Err(EqPresetError::NotFound));
    }

    #[test]
    fn a_hand_edited_library_is_repaired() {
        let l: EqPresetLibrary = serde_json::from_str(
            r#"{"presets": [{"id": "x", "name": " A "}, {"id": "x", "name": "a"}, {"name": ""},
                            {"id": "y", "name": "Y", "graphic": {"bands_db": [99, 0, 0, 0, 0, 0, 0, 0, 0, 0]}}],
                "active_preset": "gone",
                "device_eq": {"assignments": {"D": {"preset": "gone"}, "E": "off", "F": "keep", "G": {"preset": "y"}},
                              "remembered": [{"device": "D", "active_preset": "gone", "assignment": {"preset": "gone"}},
                                             {"device": "E"}, {"device": "D", "active_preset": "y"}]}}"#,
        )
        .unwrap();
        let l = l.normalized();
        assert_eq!(names(&l), ["A", "a (2)", "Preset", "Y"]);
        let ids: HashSet<_> = l.presets.iter().map(|p| p.id.clone()).collect();
        assert_eq!(ids.len(), 4);
        assert!(!ids.contains("") && l.presets[0].id == "x");
        assert_eq!(l.presets[3].setup.graphic.bands_db[0], 12.0);
        assert_eq!(l.active_preset, None);
        assert_eq!(l.device_eq.assignments.keys().collect::<Vec<_>>(), ["E", "G"]);
        let r = &l.device_eq.remembered;
        assert_eq!(r.iter().map(|r| r.device.as_str()).collect::<Vec<_>>(), ["E", "D"]);
        assert_eq!(r[1].active_preset.as_deref(), Some("y"), "the newest entry of a device wins");
        assert_eq!(l.clone().normalized(), l);
    }
}
