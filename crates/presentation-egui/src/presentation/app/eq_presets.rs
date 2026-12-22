//! Named EQ presets and the EQ per output device: applies the pure logic of
//! `application::usecases::{eq_presets, device_eq}` to the EQ in use and stores the library in
//! `data/eq_presets.json`.
//!
//! | method | effect |
//! |---|---|
//! | [`GuiApp::save_eq_preset`], [`GuiApp::overwrite_eq_preset`] | the EQ in use -> a new / the active preset |
//! | [`GuiApp::rename_eq_preset`], [`GuiApp::duplicate_eq_preset`], [`GuiApp::delete_eq_preset`] | the EQ in use stays |
//! | [`GuiApp::apply_eq_preset`], [`GuiApp::revert_eq_preset`] | replace the EQ in use |
//! | [`GuiApp::set_device_eq`] | what a device does to the EQ |
//! | [`GuiApp::switch_eq_for_device`] | on `DeviceChanged` |
//! | [`GuiApp::eq_preset_library`], [`GuiApp::eq_preset_edited`], [`GuiApp::eq_unsaved`] | for drawing |
//!
//! None of the changes is available while an EQ comparison runs (`app/eq_compare.rs`).

use anyhow::anyhow;
use lrc_player_application::dto::{DeviceEqAssignment, EqPresetLibrary, EqSetup};
use lrc_player_application::infrastructure::audio::engine::{EqSettings, ParametricEq, PeqChannelMode, PeqSide};
use lrc_player_application::infrastructure::persistence::{EqPresetsFile, VersionedLoad};
use lrc_player_application::repositories::{open_eq_presets, EqPresetRepository};
use lrc_player_application::usecases::device_eq::DeviceEqSwitch;
use lrc_player_application::usecases::eq_presets::EqPresetError;

use super::audio_quality::{peq_from_config, peq_to_config};
use super::playback::{eq_from_dto, eq_to_dto};
use super::eq_dialogs::EqModal;
use super::{GuiApp, Modal};

/// Why the stored presets are neither loaded nor overwritten.
enum Blocked {
    NewerVersion,
    Unreadable(String),
}

#[derive(Default)]
pub(crate) struct EqPresetState {
    pub(crate) library: EqPresetLibrary,
    /// `None` without persistence, or when the data folder cannot be used.
    pub(crate) file: Option<EqPresetsFile>,
    blocked: Option<Blocked>,
    /// The library has changes that could not be written; tried again on exit.
    unwritten: bool,
}

impl EqPresetState {
    pub(crate) fn load(persist: bool) -> Self {
        if !persist {
            return Self::default();
        }
        match open_eq_presets() {
            Ok(file) => Self::from_file(file),
            Err(err) => {
                tracing::warn!("EQ presets unavailable: {err:#}");
                Self::default()
            }
        }
    }

    fn from_file(file: EqPresetsFile) -> Self {
        let (library, blocked) = match file.load_eq_presets() {
            VersionedLoad::Loaded(library) => (library, None),
            VersionedLoad::Newer { .. } => (Default::default(), Some(Blocked::NewerVersion)),
            VersionedLoad::Unreadable { reason, kept: None } => (Default::default(), Some(Blocked::Unreadable(reason))),
            // (a file moved aside is reported with the other data files)
            VersionedLoad::Missing | VersionedLoad::Unreadable { .. } => Default::default(),
        };
        Self { library, file: Some(file), blocked, unwritten: false }
    }
}

/// The engine's form of `setup`, in range.
pub(crate) fn engine_eqs(setup: &EqSetup) -> (EqSettings, ParametricEq) {
    let setup = setup.normalized();
    (eq_from_dto(&setup.graphic), peq_from_config(&setup.parametric))
}

impl GuiApp {
    // ---- for drawing ----

    pub fn eq_preset_library(&self) -> &EqPresetLibrary {
        &self.eq_presets.library
    }

    /// The EQ in use differs from the active preset.
    pub fn eq_preset_edited(&self) -> bool {
        self.eq_presets.library.is_edited(&self.live_eq())
    }

    /// Applying a preset, reverting or assigning the device in use would lose settings that no
    /// preset holds.
    pub fn eq_unsaved(&self) -> bool {
        self.eq_presets.library.is_unsaved(&self.live_eq())
    }

    // ---- the EQ in use ----

    /// The user's EQ (also during a comparison).
    pub(crate) fn live_eq(&self) -> EqSetup {
        EqSetup { graphic: eq_to_dto(&self.eq), parametric: peq_to_config(&self.peq) }
    }

    /// Replaces the whole EQ in one step, live and saved. Drops a running auto-create and its
    /// undo: both belong to the EQ that is gone.
    pub(crate) fn replace_eq(&mut self, setup: &EqSetup) {
        let (eq, peq) = engine_eqs(setup);
        if let Some(engine) = &self.engine {
            engine.set_eq_chain(eq, peq.clone(), 0.0);
        }
        if peq.channel_mode == PeqChannelMode::Linked {
            self.ui.peq_side = PeqSide::Left;
        }
        self.config.parametric_eq = peq_to_config(&peq);
        self.eq = eq;
        self.peq = peq;
        self.auto_eq.job = None;
        self.auto_eq.undo = None;
        self.auto_eq.last.clear();
        self.save_state();
        self.save_config_soon();
    }

    // ---- storage ----

    /// Startup notice for presets that could not be loaded and are left alone.
    pub(crate) fn warn_if_eq_presets_blocked(&mut self) {
        let tr = self.tr();
        match &self.eq_presets.blocked {
            None => {}
            Some(Blocked::NewerVersion) => self.toast_warning(tr.t("toast.eq_presets_newer").to_owned()),
            Some(Blocked::Unreadable(reason)) => {
                let text = tr.f("toast.eq_presets_unreadable", &[reason]);
                self.toast_warning(text);
            }
        }
    }

    /// Writes the library, and with it any pending save of the EQ in use: the active preset is
    /// in one file, the EQ it is compared with in two others.
    fn store_eq_presets(&mut self) -> anyhow::Result<()> {
        self.submit_state_now();
        self.flush_config_if_due(true);
        let result = match &self.eq_presets.file {
            Some(file) => file.save_eq_presets(&self.eq_presets.library),
            None if self.persist => Err(anyhow!("the data folder cannot be used")),
            None => Ok(()),
        };
        self.eq_presets.unwritten = result.is_err();
        result
    }

    /// Exit: a last attempt at what could not be written before.
    pub(crate) fn flush_eq_presets(&mut self) {
        if !self.eq_presets.unwritten {
            return;
        }
        if let Err(err) = self.store_eq_presets() {
            tracing::warn!("saving the EQ presets failed: {err:#}");
        }
    }

    /// Saves after an operation of the user; `done` is toasted unless saving failed. Returns
    /// whether it was saved.
    pub(crate) fn save_eq_presets(&mut self, done: Option<String>) -> bool {
        let tr = self.tr();
        let result = self.store_eq_presets();
        let saved = result.is_ok();
        match (result, done) {
            (Err(err), _) => {
                tracing::warn!("saving the EQ presets failed: {err:#}");
                self.toast_error(tr.f("toast.eq_presets_save_failed", &[&format!("{err:#}")]));
            }
            (Ok(()), Some(text)) => self.toast_success(text),
            (Ok(()), None) => {}
        }
        saved
    }

    pub(crate) fn toast_eq_preset_error(&mut self, err: EqPresetError) {
        let key = match err {
            EqPresetError::EmptyName => "toast.eq_preset_empty_name",
            EqPresetError::NotFound => "toast.eq_preset_not_found",
            EqPresetError::NoActivePreset => "toast.eq_preset_none_active",
        };
        self.toast_error(self.tr().t(key).to_owned());
    }

    fn eq_preset_name(&self, id: &str) -> String {
        self.eq_presets.library.preset(id).map(|p| p.name.clone()).unwrap_or_default()
    }

    // ---- presets ----

    /// Runs `op` on the library (with the EQ in use), then saves and toasts the text it gives.
    /// Refused during a comparison. If saving fails, the library goes back to what it was (so
    /// an EQ does not pass for saved), unless `op` changed the EQ in use. Returns whether it
    /// was done and saved.
    fn edit_eq_presets(
        &mut self,
        op: impl FnOnce(&mut GuiApp, &EqSetup) -> Result<Option<String>, EqPresetError>,
    ) -> bool {
        if self.refuse_during_eq_compare() {
            return false;
        }
        let live = self.live_eq();
        let before = (self.eq_presets.library.clone(), self.eq_presets.unwritten);
        let saved = match op(self, &live) {
            Ok(done) => self.save_eq_presets(done),
            Err(err) => {
                self.toast_eq_preset_error(err);
                return false;
            }
        };
        if !saved && self.live_eq() == live {
            (self.eq_presets.library, self.eq_presets.unwritten) = before;
        }
        saved
    }

    /// Saves the EQ in use as a new preset (numbered when the name is taken). Returns whether
    /// it is on disk.
    pub fn save_eq_preset(&mut self, name: &str) -> bool {
        self.edit_eq_presets(|app, live| {
            let id = app.eq_presets.library.save_new(name, live)?;
            Ok(Some(app.tr().f("toast.eq_preset_saved", &[&app.eq_preset_name(&id)])))
        })
    }

    /// Stores the EQ in use in the active preset. Returns whether it is on disk.
    pub fn overwrite_eq_preset(&mut self) -> bool {
        self.edit_eq_presets(|app, live| {
            app.eq_presets.library.overwrite_active(live)?;
            let name = app.eq_presets.library.active().map(|p| p.name.clone()).unwrap_or_default();
            Ok(Some(app.tr().f("toast.eq_preset_saved", &[&name])))
        })
    }

    pub fn rename_eq_preset(&mut self, id: &str, name: &str) {
        self.edit_eq_presets(|app, _| app.eq_presets.library.rename(id, name).map(|_| None));
    }

    pub fn duplicate_eq_preset(&mut self, id: &str) {
        self.edit_eq_presets(|app, _| {
            let copy = app.eq_presets.library.duplicate(id)?;
            Ok(Some(app.tr().f("toast.eq_preset_saved", &[&app.eq_preset_name(&copy)])))
        });
    }

    /// Deletes a preset; devices it was assigned to no longer switch.
    pub fn delete_eq_preset(&mut self, id: &str) {
        self.edit_eq_presets(|app, live| {
            let removed = app.eq_presets.library.delete(id, live)?;
            Ok(Some(app.tr().f("toast.eq_preset_deleted", &[&removed.name])))
        });
    }

    /// Replaces the EQ in use with a preset (check [`GuiApp::eq_unsaved`] first).
    pub fn apply_eq_preset(&mut self, id: &str) {
        self.edit_eq_presets(|app, _| {
            let setup = app.eq_presets.library.apply(id)?;
            app.replace_eq(&setup);
            Ok(None)
        });
    }

    /// Back to the active preset as it was saved.
    pub fn revert_eq_preset(&mut self) {
        self.edit_eq_presets(|app, _| {
            let setup = app.eq_presets.library.revert()?;
            app.replace_eq(&setup);
            Ok(None)
        });
    }

    // ---- per device ----

    /// Assigns an EQ to a device. For the one in use it takes effect at once (check
    /// [`GuiApp::eq_unsaved`] first).
    pub fn set_device_eq(&mut self, device: &str, assignment: DeviceEqAssignment) {
        self.edit_eq_presets(|app, live| {
            if let Some(switch) = app.eq_presets.library.set_device_assignment(device, assignment, live)? {
                app.apply_device_switch(switch);
            }
            Ok(None)
        });
    }

    /// `DeviceChanged` (with `active_output_device` up to date): another device may bring its
    /// own EQ. The same one reopened (rate change, exclusive mode, reconnected) changes
    /// nothing, not even a running comparison.
    pub(crate) fn switch_eq_for_device(&mut self) {
        let Some(device) = self.active_output_device.clone() else { return };
        if self.eq_presets.library.device_eq.last_device.as_deref() == Some(device.as_str()) {
            return;
        }
        // The EQ to remember for the old device is the user's, not a candidate.
        let compared = self.eq_compare.is_some();
        self.stop_eq_compare("toast.eq_compare_device");
        let live = self.live_eq();
        let unsaved = self.eq_unsaved();
        let change = self.eq_presets.library.device_changed(Some(&device), &live);
        let switched = change.switch.is_some();
        if let Some(switch) = change.switch {
            self.apply_device_switch(switch);
        }
        // An open dialog about the EQ that is gone would now act on another one.
        if (switched || compared) && matches!(self.ui.modal, Some(Modal::Eq(EqModal::SaveAs { .. } | EqModal::Replace { .. }))) {
            self.ui.modal = None;
        }
        if change.save {
            if let Err(err) = self.store_eq_presets() {
                tracing::warn!("saving the EQ of the output devices failed: {err:#}");
                // Not an operation of the user, so quiet unless settings are at stake: the
                // old device's EQ is now in memory only.
                if switched && unsaved {
                    let text = self.tr().f("toast.device_eq_not_stored", &[&format!("{err:#}")]);
                    self.toast_error(text);
                }
            }
        }
    }

    fn apply_device_switch(&mut self, switch: DeviceEqSwitch) {
        self.replace_eq(&switch.setup);
        let tr = self.tr();
        let device = &switch.device;
        let text = match &switch.preset_name {
            Some(name) if switch.edited => tr.f("toast.device_eq_preset_edited", &[device, name]),
            Some(name) => tr.f("toast.device_eq_preset", &[device, name]),
            None if switch.setup.is_off() => tr.f("toast.device_eq_off", &[device]),
            None => tr.f("toast.device_eq_restored", &[device]),
        };
        self.toast_info(text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::app::tests::test_app;
    use crate::presentation::ui::UiAction;
    use eframe::egui;
    use lrc_player_application::dto::EQ_PRESETS_VERSION;
    use lrc_player_application::infrastructure::audio::engine::{
        DeviceInfo, EngineEvent, FilterKind, PeqChannel, PeqFilter,
    };
    use std::path::Path;

    fn peq(gain_db: f32) -> ParametricEq {
        ParametricEq {
            enabled: true,
            preamp_db: -2.0,
            filters: vec![PeqFilter { kind: FilterKind::Peak, freq_hz: 1000.0, gain_db, q: 1.0 }],
            ..Default::default()
        }
    }

    fn open_file(dir: &Path) -> EqPresetsFile {
        EqPresetsFile::open_with_path(dir.join("eq_presets.json"), EQ_PRESETS_VERSION).unwrap()
    }

    /// App whose presets are stored in `dir` (nothing else is).
    fn app_in(dir: &Path) -> (egui::Context, GuiApp) {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx, dir, false);
        app.eq_presets = EqPresetState::from_file(open_file(dir));
        (ctx, app)
    }

    fn stored(dir: &Path) -> EqPresetLibrary {
        match open_file(dir).load_eq_presets() {
            VersionedLoad::Loaded(library) => library,
            other => panic!("{other:?}"),
        }
    }

    fn device(app: &mut GuiApp, name: Option<&str>) {
        let device = name.map(|name| DeviceInfo { name: name.into(), sample_rate: 48_000, channels: 2, ..Default::default() });
        app.handle_engine_event(EngineEvent::DeviceChanged { device });
    }

    fn last_toast(app: &GuiApp) -> String {
        app.ui.last_toast.as_ref().map(|t| t.0.clone()).unwrap_or_default()
    }

    fn id_of(app: &GuiApp, name: &str) -> String {
        app.eq_preset_library().presets.iter().find(|p| p.name == name).unwrap_or_else(|| panic!("no {name}")).id.clone()
    }

    #[test]
    fn preset_actions_change_the_live_eq_and_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, mut app) = app_in(dir.path());
        assert!(app.eq_preset_library().active().is_none() && !app.eq_unsaved());
        // Save as new: graphic + parametric EQ, with L / R apart.
        let mut eq = EqSettings { enabled: true, preamp_db: -3.0, ..Default::default() };
        eq.bands_db[2] = 4.0;
        let lr = ParametricEq {
            channel_mode: PeqChannelMode::Separate,
            right: PeqChannel { preamp_db: -1.0, filters: peq(-4.0).filters },
            ..peq(3.0)
        };
        app.set_eq(eq);
        app.set_parametric_eq(lr.clone());
        assert!(app.eq_unsaved());
        app.dispatch(&ctx, UiAction::SaveEqPreset("  IEM ".into()));
        assert!(last_toast(&app).contains("「IEM」"), "{}", last_toast(&app));
        assert!(!app.eq_unsaved() && !app.eq_preset_edited());
        assert_eq!(stored(dir.path()), *app.eq_preset_library());
        let iem = id_of(&app, "IEM");

        // Edited, then reverted.
        app.set_parametric_eq(peq(9.0));
        app.auto_eq.undo = Some(peq(1.0));
        assert!(app.eq_preset_edited() && app.eq_unsaved());
        app.dispatch(&ctx, UiAction::RevertEqPreset);
        assert_eq!((app.eq, &app.peq), (eq, &lr));
        assert_eq!(app.config.parametric_eq, peq_to_config(&lr));
        assert!(app.auto_eq.undo.is_none(), "the undo belonged to the replaced EQ");

        // A second preset; overwrite it; back to the first.
        app.set_parametric_eq(peq(5.0));
        app.dispatch(&ctx, UiAction::SaveEqPreset("iem".into()));
        let second = id_of(&app, "iem (2)");
        app.set_parametric_eq(peq(6.0));
        app.dispatch(&ctx, UiAction::OverwriteEqPreset);
        assert!(!app.eq_preset_edited());
        app.dispatch(&ctx, UiAction::ApplyEqPreset(iem.clone()));
        assert_eq!(app.peq, lr);
        assert_eq!(app.eq_preset_library().active_id(), Some(iem.as_str()));
        app.dispatch(&ctx, UiAction::ApplyEqPreset(second.clone()));
        assert_eq!(app.peq, peq(6.0));

        // Rename, duplicate, delete: the live EQ stays.
        app.dispatch(&ctx, UiAction::RenameEqPreset { id: second.clone(), name: "Speakers".into() });
        app.dispatch(&ctx, UiAction::DuplicateEqPreset(second.clone()));
        assert_eq!(app.eq_preset_library().presets.len(), 3);
        app.dispatch(&ctx, UiAction::DeleteEqPreset(second.clone()));
        assert!(app.eq_preset_library().active().is_none());
        assert_eq!(app.peq, peq(6.0));
        assert_eq!(stored(dir.path()), *app.eq_preset_library());

        // Errors are said and change nothing.
        let before = app.eq_preset_library().clone();
        app.dispatch(&ctx, UiAction::SaveEqPreset(" \n".into()));
        assert!(last_toast(&app).contains("名前"));
        app.dispatch(&ctx, UiAction::ApplyEqPreset(second));
        assert!(last_toast(&app).contains("見つかりません"));
        app.dispatch(&ctx, UiAction::OverwriteEqPreset);
        assert!(last_toast(&app).contains("選択中"));
        assert_eq!((app.eq_preset_library(), &app.peq), (&before, &peq(6.0)));
    }

    /// Reopening the same device never touches the EQ; edits come back with their device.
    #[test]
    fn devices_bring_their_own_eq() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, mut app) = app_in(dir.path());
        app.set_parametric_eq(peq(3.0));
        app.dispatch(&ctx, UiAction::SaveEqPreset("IEM".into()));
        let iem = id_of(&app, "IEM");
        app.set_parametric_eq(peq(1.0));
        device(&mut app, Some("Speakers"));
        assert_eq!(app.peq, peq(1.0), "no assignment: nothing changes");
        app.dispatch(&ctx, UiAction::SetDeviceEq { device: "DAC".into(), assignment: DeviceEqAssignment::Preset(iem.clone()) });
        assert_eq!(app.peq, peq(1.0), "not in use yet");

        device(&mut app, Some("DAC"));
        assert_eq!(app.peq, peq(3.0));
        let toast = last_toast(&app);
        assert!(toast.contains("DAC") && toast.contains("「IEM」"), "{toast}");
        assert_eq!(app.config.parametric_eq, peq_to_config(&app.peq));
        assert!(app.config_save_due.is_none(), "saved together with the library");
        // An edit survives reopening (rate change, exclusive mode) and a disconnect.
        app.set_parametric_eq(peq(4.0));
        let toasts = app.ui.toasts.len();
        for name in [Some("DAC"), None, None, Some("DAC")] {
            device(&mut app, name);
            assert_eq!(app.peq, peq(4.0));
        }
        assert_eq!(app.ui.toasts.len(), toasts);
        // Another device: the EQ from before the DAC; back: the DAC's edited one.
        device(&mut app, None);
        device(&mut app, Some("Speakers"));
        assert_eq!(app.peq, peq(1.0));
        device(&mut app, Some("DAC"));
        assert_eq!(app.peq, peq(4.0));
        assert!(app.eq_preset_edited() && last_toast(&app).contains("編集済み"), "{}", last_toast(&app));

        // A restart on the same device keeps the live EQ (whatever it is).
        let (_, mut again) = app_in(dir.path());
        assert_eq!(again.eq_preset_library(), app.eq_preset_library());
        again.set_parametric_eq(peq(7.0));
        device(&mut again, Some("DAC"));
        assert_eq!(again.peq, peq(7.0));

        // The assignment of the device in use applies at once.
        app.dispatch(&ctx, UiAction::SetDeviceEq { device: "DAC".into(), assignment: DeviceEqAssignment::Off });
        assert!(!app.peq.enabled && !app.eq.enabled);
        assert!(last_toast(&app).contains("オフ"), "{}", last_toast(&app));
        app.dispatch(&ctx, UiAction::SetDeviceEq { device: "DAC".into(), assignment: DeviceEqAssignment::Preset(iem) });
        assert_eq!(app.peq, peq(3.0));
        assert_eq!(stored(dir.path()), *app.eq_preset_library());
    }

    /// While the file cannot be written: an unsaved EQ does not pass for saved, "save and
    /// switch" does not switch, and an automatic switch that leaves it in memory only says so.
    /// It is written on exit if that works again.
    #[test]
    fn a_failed_save_loses_nothing_silently() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, mut app) = app_in(dir.path());
        device(&mut app, Some("Speakers"));
        app.set_parametric_eq(peq(3.0));
        assert!(app.save_eq_preset("IEM"));
        let iem = id_of(&app, "IEM");
        app.set_device_eq("DAC", DeviceEqAssignment::Preset(iem.clone()));
        app.set_parametric_eq(peq(1.0));
        let path = dir.path().join("eq_presets.json");
        std::fs::rename(&path, dir.path().join("away")).unwrap();
        std::fs::create_dir(&path).unwrap();

        let before = app.eq_preset_library().clone();
        let then = Box::new(UiAction::ApplyEqPreset(iem));
        app.dispatch(&ctx, UiAction::SaveEqPresetThen { name: "Edits".into(), then });
        assert!(last_toast(&app).contains("保存できませんでした"), "{}", last_toast(&app));
        assert_eq!((app.eq_preset_library(), &app.peq), (&before, &peq(1.0)));
        assert!(app.eq_unsaved());
        // The same with a preset to overwrite.
        app.eq_presets.library.presets[0].name = "Base".into();
        app.eq_presets.library.apply(&before.presets[0].id).unwrap();
        assert!(app.eq_preset_edited());
        let then = Box::new(UiAction::RevertEqPreset);
        app.dispatch(&ctx, UiAction::OverwriteEqPresetThen(then));
        assert!(app.eq_preset_edited(), "the preset keeps its values");
        assert_eq!(app.peq, peq(1.0), "not switched");

        app.ui.modal = Some(Modal::Eq(EqModal::SaveAs { name: "Speakers".into(), then: None }));
        device(&mut app, Some("DAC"));
        assert_eq!(app.peq, peq(3.0));
        assert!(app.ui.modal.is_none(), "the dialog was about the other EQ");
        assert!(last_toast(&app).contains("記録できませんでした"), "{}", last_toast(&app));

        std::fs::remove_dir(&path).unwrap();
        app.shutdown();
        assert_eq!(stored(dir.path()), *app.eq_preset_library());
        assert_eq!(stored(dir.path()).device_eq.remembered[0].setup.parametric, peq_to_config(&peq(1.0)));
    }

    /// A file of a newer version: a notice, the app works, the file stays, failed saves are said.
    #[test]
    fn a_newer_preset_file_is_not_touched() {
        let dir = tempfile::tempdir().unwrap();
        let text = r#"{"version": 99, "presets": "different"}"#;
        std::fs::write(dir.path().join("eq_presets.json"), text).unwrap();
        let (_, mut app) = app_in(dir.path());
        app.warn_if_eq_presets_blocked();
        assert!(last_toast(&app).contains("新しいバージョン"), "{}", last_toast(&app));
        let toasts = app.ui.toasts.len();
        device(&mut app, Some("DAC"));
        assert_eq!(app.ui.toasts.len(), toasts, "bookkeeping fails quietly");
        app.save_eq_preset("X");
        assert!(last_toast(&app).contains("保存できませんでした"), "{}", last_toast(&app));
        assert!(app.eq_preset_library().presets.is_empty(), "not saved: not in the list either");
        assert_eq!(std::fs::read_to_string(dir.path().join("eq_presets.json")).unwrap(), text);
    }
}
