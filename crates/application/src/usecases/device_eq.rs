//! Per-device EQ: what happens to the EQ when another output device comes into use. Pure
//! logic, no I/O; see `usecases::eq_presets` for who owns the live EQ.
//!
//! * Only a different device NAME counts. The last device is remembered while no device is
//!   open and over a restart, so reopening the same one never touches the user's EQ.
//! * The EQ a device had is remembered when it is left, edits included. It comes back with the
//!   device as long as the device's assignment is the same as then; a new assignment starts
//!   from what was assigned.
//! * Devices without an assignment share the user's EQ: it stays as it is, unless it was put
//!   there by an automatic switch, in which case the device gets back what it had.

use super::eq_presets::EqPresetError;
use crate::dto::{DeviceEqAssignment, EqPresetLibrary, EqSetup, RememberedEq, REMEMBERED_DEVICE_EQ_MAX};

/// What a device that comes into use does to the EQ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceEqDecision {
    /// No device, or still the same one: nothing to do, nothing to record.
    SameDevice,
    /// Another device, the EQ stays.
    KeepEq,
    /// Apply the device's assignment.
    ApplyAssignment,
    /// Bring back the EQ the device had when it was left.
    Restore,
}

/// An automatic switch: apply `setup` and tell the user.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceEqSwitch {
    pub device: String,
    pub setup: EqSetup,
    /// Name of the preset that is now active (none for "EQ off" and unnamed settings).
    pub preset_name: Option<String>,
    /// `setup` has edits on top of that preset.
    pub edited: bool,
}

/// Result of [`EqPresetLibrary::device_changed`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeviceChange {
    /// The library changed and must be saved.
    pub save: bool,
    /// `None` = the EQ stays as it is.
    pub switch: Option<DeviceEqSwitch>,
}

impl EqPresetLibrary {
    pub fn device_assignment(&self, device: &str) -> DeviceEqAssignment {
        self.device_eq.assignments.get(device).cloned().unwrap_or_default()
    }

    fn remembered(&self, device: &str) -> Option<&RememberedEq> {
        self.device_eq.remembered.iter().find(|r| r.device == device)
    }

    /// The live EQ belongs to an automatic switch rather than being the user's EQ for
    /// unassigned devices: the device in use has an assignment (edits made there are that
    /// device's), or the EQ was left over from such a device and not touched since.
    pub(crate) fn live_is_automatic(&self, live: &EqSetup) -> bool {
        let store = &self.device_eq;
        store.last_device.as_deref().is_some_and(|d| store.assignments.contains_key(d))
            || store.automatic.as_ref().is_some_and(|s| s.same_as(live))
    }

    /// What `device` (the really opened one, `None` = none) coming into use means.
    pub fn decide_device_change(&self, device: Option<&str>, live: &EqSetup) -> DeviceEqDecision {
        let Some(device) = device else { return DeviceEqDecision::SameDevice };
        if self.device_eq.last_device.as_deref() == Some(device) {
            return DeviceEqDecision::SameDevice;
        }
        let assignment = self.device_assignment(device);
        let remembered = self.remembered(device);
        if assignment != DeviceEqAssignment::Keep {
            match remembered {
                Some(r) if r.assignment == assignment => DeviceEqDecision::Restore,
                _ => DeviceEqDecision::ApplyAssignment,
            }
        } else if remembered.is_some() && self.live_is_automatic(live) {
            DeviceEqDecision::Restore
        } else {
            DeviceEqDecision::KeepEq
        }
    }

    /// Call when the engine reports the opened device. `live` must be the user's EQ: end a
    /// comparison first.
    pub fn device_changed(&mut self, device: Option<&str>, live: &EqSetup) -> DeviceChange {
        let decision = self.decide_device_change(device, live);
        let (Some(device), false) = (device, decision == DeviceEqDecision::SameDevice) else {
            return DeviceChange::default();
        };
        let was_automatic = self.live_is_automatic(live);
        // Taken out before the old device is recorded, which may push out the oldest entry.
        let remembered = self.remembered(device).cloned();
        if let Some(old) = self.device_eq.last_device.replace(device.to_string()) {
            self.remember(old, live, was_automatic);
        }
        let switch = match (decision, remembered) {
            (DeviceEqDecision::ApplyAssignment, _) => self.apply_assignment(device, live),
            (DeviceEqDecision::Restore, Some(r)) => {
                let automatic = r.automatic || self.device_eq.assignments.contains_key(device);
                self.device_eq.automatic = automatic.then(|| r.setup.clone());
                self.switch_to(device, r.setup, r.active_preset, live)
            }
            _ => {
                self.device_eq.automatic = was_automatic.then(|| live.normalized());
                None
            }
        };
        DeviceChange { save: true, switch }
    }

    /// Assigns `device`. For the device in use (or last used, while none is open) the new
    /// assignment takes effect at once: the returned switch is to be applied. That replaces
    /// the live EQ; ask first if [`EqPresetLibrary::is_unsaved`].
    pub fn set_device_assignment(
        &mut self,
        device: &str,
        assignment: DeviceEqAssignment,
        live: &EqSetup,
    ) -> Result<Option<DeviceEqSwitch>, EqPresetError> {
        if matches!(&assignment, DeviceEqAssignment::Preset(id) if self.preset(id).is_none()) {
            return Err(EqPresetError::NotFound);
        }
        if self.device_assignment(device) == assignment {
            return Ok(None);
        }
        let in_use = self.device_eq.last_device.as_deref() == Some(device);
        if assignment == DeviceEqAssignment::Keep {
            // The EQ stays, but it is still the one the assignment brought.
            if in_use {
                self.device_eq.automatic = Some(live.normalized());
            }
            self.device_eq.assignments.remove(device);
            return Ok(None);
        }
        self.device_eq.assignments.insert(device.to_string(), assignment);
        Ok(if in_use { self.apply_assignment(device, live) } else { None })
    }

    fn apply_assignment(&mut self, device: &str, live: &EqSetup) -> Option<DeviceEqSwitch> {
        let (setup, preset) = match self.device_assignment(device) {
            DeviceEqAssignment::Keep => return None,
            // The values stay, so switching the EQ on again brings them back.
            DeviceEqAssignment::Off => (live.switched_off(), None),
            DeviceEqAssignment::Preset(id) => (self.preset(&id)?.setup.clone(), Some(id)),
        };
        self.device_eq.automatic = Some(setup.clone());
        self.switch_to(device, setup, preset, live)
    }

    /// Makes `preset` the active one; `None` when nothing changes for the user.
    fn switch_to(
        &mut self,
        device: &str,
        setup: EqSetup,
        preset: Option<String>,
        live: &EqSetup,
    ) -> Option<DeviceEqSwitch> {
        let same_preset = self.active_preset == preset;
        self.active_preset = preset;
        if same_preset && setup.same_as(live) {
            return None;
        }
        Some(DeviceEqSwitch {
            device: device.to_string(),
            preset_name: self.active().map(|p| p.name.clone()),
            edited: self.is_edited(&setup),
            setup,
        })
    }

    fn remember(&mut self, device: String, live: &EqSetup, automatic: bool) {
        let entry = RememberedEq {
            assignment: self.device_assignment(&device),
            active_preset: self.active_id().map(str::to_string),
            automatic,
            setup: live.normalized(),
            device,
        };
        let list = &mut self.device_eq.remembered;
        list.retain(|r| r.device != entry.device);
        list.push(entry);
        let surplus = list.len().saturating_sub(REMEMBERED_DEVICE_EQ_MAX);
        list.drain(..surplus);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DeviceEqAssignment::{Keep, Off, Preset};

    fn eq(gain: f32) -> EqSetup {
        let mut s = EqSetup::default();
        s.graphic.enabled = true;
        s.graphic.bands_db[4] = gain;
        s.parametric.preamp_db = -gain;
        s
    }

    /// The library plus the live EQ, driven like the app does, restarting (a JSON round trip)
    /// at every device event.
    struct App {
        lib: EqPresetLibrary,
        live: EqSetup,
        toast: Option<DeviceEqSwitch>,
    }

    impl App {
        fn new(live: EqSetup) -> Self {
            Self { lib: EqPresetLibrary::default(), live, toast: None }
        }

        fn take(&mut self, switch: Option<DeviceEqSwitch>) {
            if let Some(s) = &switch {
                self.live = s.setup.clone();
            }
            self.toast = switch;
        }

        fn device<'a>(&mut self, name: impl Into<Option<&'a str>>) -> &mut Self {
            let json = serde_json::to_string(&self.lib).unwrap();
            self.lib = serde_json::from_str::<EqPresetLibrary>(&json).unwrap().normalized();
            let before = self.lib.clone();
            let change = self.lib.device_changed(name.into(), &self.live);
            assert_eq!(change.save, self.lib != before);
            self.take(change.switch);
            self
        }

        fn assign(&mut self, device: &str, a: DeviceEqAssignment) {
            let switch = self.lib.set_device_assignment(device, a, &self.live).unwrap();
            self.take(switch);
        }

        /// A preset that is stored but not in use.
        fn preset(&mut self, name: &str, setup: &EqSetup) -> String {
            let active = self.lib.active_preset.clone();
            let id = self.lib.save_new(name, setup).unwrap();
            self.lib.active_preset = active;
            id
        }
    }

    #[test]
    fn without_assignments_nothing_ever_switches() {
        let mut app = App::new(eq(1.0));
        for device in ["DAC", "TV", "DAC"] {
            app.device(device);
            assert_eq!((app.toast.as_ref(), &app.live), (None, &eq(1.0)));
        }
        app.live = eq(2.0);
        for device in ["TV", "DAC", "New"] {
            app.device(device);
            assert_eq!((app.toast.as_ref(), &app.live), (None, &eq(2.0)), "{device}");
        }
    }

    #[test]
    fn reopening_the_same_device_keeps_manual_edits() {
        let mut app = App::new(eq(1.0));
        app.device("TV");
        let x = app.preset("X", &eq(5.0));
        app.assign("DAC", Preset(x));
        app.device("DAC");
        assert_eq!(app.live, eq(5.0));
        app.live = eq(6.0);
        for device in [Some("DAC"), None, Some("DAC"), None, None, Some("DAC")] {
            assert_eq!(app.lib.decide_device_change(device, &app.live), DeviceEqDecision::SameDevice);
            app.device(device);
            assert_eq!((app.toast.as_ref(), &app.live), (None, &eq(6.0)));
        }
    }

    #[test]
    fn an_assigned_device_switches_and_the_users_eq_comes_back() {
        let mut app = App::new(eq(1.0));
        app.device("Speakers");
        let x = app.preset("X", &eq(5.0));
        app.assign("DAC", Preset(x.clone()));
        assert_eq!(app.live, eq(1.0), "not the device in use");

        app.device("DAC");
        let toast = app.toast.clone().unwrap();
        assert_eq!((toast.device.as_str(), toast.preset_name.as_deref(), toast.edited), ("DAC", Some("X"), false));
        assert_eq!((&app.live, app.lib.active_id()), (&eq(5.0), Some(x.as_str())));

        app.device("Speakers");
        let toast = app.toast.clone().unwrap();
        assert_eq!((toast.preset_name, toast.edited), (None, false));
        assert_eq!((&app.live, app.lib.active_id()), (&eq(1.0), None));
    }

    #[test]
    fn unsaved_edits_on_both_devices_survive_going_back_and_forth() {
        let mut app = App::new(eq(1.0));
        app.device("Speakers");
        let x = app.preset("X", &eq(5.0));
        app.assign("DAC", Preset(x.clone()));
        app.live = eq(1.5);
        app.device("DAC");
        app.live = eq(5.5);
        app.device("Speakers");
        assert_eq!(app.live, eq(1.5));
        app.device("DAC");
        assert_eq!((&app.live, app.lib.active_id()), (&eq(5.5), Some(x.as_str())));
        assert!(app.toast.as_ref().unwrap().edited);
    }

    #[test]
    fn an_automatic_eq_left_over_on_a_third_device_does_not_stick() {
        let mut app = App::new(eq(1.0));
        app.device("Speakers");
        let x = app.preset("X", &eq(5.0));
        app.assign("DAC", Preset(x));
        // The third device was never seen: the EQ stays, but is not the user's.
        app.device("DAC").device("Monitor");
        assert_eq!((app.toast.as_ref(), &app.live), (None, &eq(5.0)));
        app.device("Speakers");
        assert_eq!(app.live, eq(1.0));
        // The same when the third device's remembered EQ is only such a leftover.
        app.device("DAC").device("Monitor");
        assert_eq!(app.live, eq(5.0));
        app.device("Speakers");
        assert_eq!(app.live, eq(1.0));
    }

    #[test]
    fn an_eq_edited_on_an_unassigned_device_is_the_users_again() {
        let mut app = App::new(eq(1.0));
        app.device("Speakers");
        let x = app.preset("X", &eq(5.0));
        app.assign("DAC", Preset(x));
        app.device("DAC").device("Monitor");
        app.live = eq(3.0);
        app.device("Speakers");
        assert_eq!((app.toast.as_ref(), &app.live), (None, &eq(3.0)));
    }

    #[test]
    fn eq_off_keeps_the_values() {
        let mut app = App::new(eq(1.0));
        app.device("Speakers");
        app.assign("TV", Off);
        app.device("TV");
        assert!(app.live.is_off());
        assert_eq!(app.live.graphic.bands_db, eq(1.0).graphic.bands_db);
        assert_eq!(app.toast.as_ref().unwrap().preset_name, None);
        app.device("Speakers");
        assert_eq!(app.live, eq(1.0));
    }

    #[test]
    fn a_changed_assignment_replaces_the_remembered_eq() {
        let mut app = App::new(eq(1.0));
        app.device("Speakers");
        let x = app.preset("X", &eq(5.0));
        let y = app.preset("Y", &eq(7.0));
        app.assign("DAC", Preset(x));
        app.device("DAC");
        app.live = eq(5.5);
        app.device("Speakers");
        app.assign("DAC", Preset(y));
        app.device("DAC");
        assert_eq!(app.live, eq(7.0));
    }

    #[test]
    fn assigning_the_device_in_use_applies_at_once() {
        let mut app = App::new(eq(1.0));
        app.device("DAC");
        let x = app.preset("X", &eq(5.0));
        app.assign("DAC", Preset(x.clone()));
        assert_eq!((&app.live, app.lib.active_id()), (&eq(5.0), Some(x.as_str())));
        app.live = eq(5.5);
        app.assign("DAC", Preset(x));
        assert_eq!((app.toast.as_ref(), &app.live), (None, &eq(5.5)), "not a change");
        app.assign("DAC", Keep);
        assert_eq!((app.toast.as_ref(), &app.live), (None, &eq(5.5)));
        assert!(app.lib.device_eq.assignments.is_empty());
        // While it is unplugged too: plugging it in again is no device change.
        app.device(None);
        app.assign("DAC", Off);
        assert!(app.live.is_off());

        let missing = app.lib.set_device_assignment("DAC", Preset("gone".into()), &app.live);
        assert_eq!(missing, Err(EqPresetError::NotFound));
        assert_eq!(app.lib.device_assignment("DAC"), Off);
    }

    #[test]
    fn overwriting_a_preset_updates_devices_that_had_it_unedited() {
        let mut app = App::new(eq(1.0));
        app.device("Speakers");
        let x = app.preset("X", &eq(5.0));
        app.assign("DAC", Preset(x.clone()));
        app.assign("Edited", Preset(x.clone()));
        app.device("DAC").device("Edited");
        app.live = eq(5.5);
        app.device("Speakers");
        app.live = app.lib.apply(&x).unwrap();
        app.live = eq(6.0);
        app.lib.overwrite_active(&eq(6.0)).unwrap();
        app.device("DAC");
        assert_eq!((&app.live, app.lib.is_edited(&app.live)), (&eq(6.0), false));
        app.device("Edited");
        assert_eq!((&app.live, app.lib.is_edited(&app.live)), (&eq(5.5), true));
    }

    #[test]
    fn deleting_the_assigned_preset_leaves_the_live_eq_but_not_for_other_devices() {
        let mut app = App::new(eq(1.0));
        app.device("Speakers");
        let x = app.preset("X", &eq(5.0));
        app.assign("DAC", Preset(x.clone()));
        app.device("DAC");
        app.lib.delete(&x, &app.live).unwrap();
        assert_eq!((&app.live, app.lib.active_id()), (&eq(5.0), None));
        app.device("Speakers");
        assert_eq!(app.live, eq(1.0));
        app.device("DAC");
        assert_eq!(app.live, eq(1.0), "DAC no longer switches");
    }

    #[test]
    fn remembered_devices_are_bounded_oldest_first() {
        let mut app = App::new(eq(1.0));
        for i in 0..REMEMBERED_DEVICE_EQ_MAX + 5 {
            app.device(format!("D{i}").as_str());
        }
        let list = &app.lib.device_eq.remembered;
        assert_eq!(list.len(), REMEMBERED_DEVICE_EQ_MAX);
        assert_eq!(list[0].device, "D4");
        // Returning to the oldest one while the list is full still finds its EQ.
        app.lib.device_eq.remembered[0].setup = eq(9.0);
        app.assign(&format!("D{}", REMEMBERED_DEVICE_EQ_MAX + 4), Off);
        app.device("D4");
        assert_eq!(app.live, eq(9.0));
    }
}
