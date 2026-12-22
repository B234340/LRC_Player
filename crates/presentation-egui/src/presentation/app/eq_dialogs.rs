//! UI side of the EQ presets, the per-device EQ and the A/B comparison: dialogs (preset names,
//! deleting, losing unsaved settings), what the comparison starts with and the device rows in
//! Settings. The operations themselves are in `app/eq_presets.rs` and `app/eq_compare.rs`.

use eframe::egui::{self, Id, Ui};
use lrc_player_application::dto::{DeviceEqAssignment, EQ_PRESET_NAME_MAX_CHARS};
use lrc_player_application::usecases::eq_presets::clean_preset_name;

use super::{GuiApp, Modal};
use crate::presentation::ui::{
    actions::{EqCompareSetup, EqCompareSlot, EqCompareSource},
    i18n::Tr,
    icons::icon_button,
    theme,
    views::{
        eq_presets::{device_eq_combo, set_device_eq, EqPresetView},
        settings::combo_width,
        settings_row,
    },
    widgets::{dialog, dialog_error, dialog_text, dialog_text_field, ButtonKind, DialogButton, DialogResult, DialogSpec},
    Icon, UiAction,
};

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum EqModal {
    /// Name for the EQ in use; `then` follows once it is saved.
    SaveAs { name: String, then: Option<Box<UiAction>> },
    Rename { id: String, name: String },
    Delete { id: String, name: String },
    /// `then` would replace settings that no preset holds.
    Replace { then: Box<UiAction> },
}

impl GuiApp {
    pub(crate) fn eq_preset_view(&self) -> EqPresetView<'_> {
        let library = self.eq_preset_library();
        EqPresetView { presets: &library.presets, active: library.active_id(), edited: self.eq_preset_edited() }
    }

    // ---- opening ----

    fn save_as_dialog(&self, then: Option<Box<UiAction>>) -> Modal {
        let name = self.eq_preset_library().active().map(|p| p.name.clone()).unwrap_or_default();
        Modal::Eq(EqModal::SaveAs { name, then })
    }

    pub(crate) fn ask_save_eq_preset(&mut self) {
        if !self.refuse_during_eq_compare() {
            self.ui.modal = Some(self.save_as_dialog(None));
        }
    }

    /// Opens the rename or the delete dialog for a preset.
    pub(crate) fn ask_about_eq_preset(&mut self, id: String, dialog: fn(String, String) -> EqModal) {
        if self.refuse_during_eq_compare() {
            return;
        }
        if let Some(name) = self.eq_preset_library().preset(&id).map(|p| p.name.clone()) {
            self.ui.modal = Some(Modal::Eq(dialog(id, name)));
        }
    }

    /// Runs `action`, after a confirmation if it would lose settings that no preset holds.
    pub(crate) fn confirm_eq_replace(&mut self, ctx: &egui::Context, action: Box<UiAction>) {
        if self.eq_unsaved() && self.replaces_eq(&action) {
            self.ui.modal = Some(Modal::Eq(EqModal::Replace { then: action }));
        } else {
            self.dispatch(ctx, *action);
        }
    }

    /// Whether `action` replaces the values of the EQ in use ("EQ off" only switches it off).
    fn replaces_eq(&self, action: &UiAction) -> bool {
        match action {
            // (refused during a comparison, so there is nothing to ask then)
            UiAction::ApplyEqPreset(_) | UiAction::RevertEqPreset => self.eq_compare.is_none(),
            UiAction::SetDeviceEq { device, assignment: DeviceEqAssignment::Preset(_) } => {
                self.eq_compare.is_none() && self.eq_preset_library().device_eq.last_device.as_ref() == Some(device)
            }
            UiAction::AdoptEqCompare(slot) => self
                .eq_compare_status()
                .and_then(|s| s.candidates)
                .is_some_and(|c| matches!(c[usize::from(*slot == EqCompareSlot::B)].source, EqCompareSource::Preset(_))),
            _ => false,
        }
    }

    // ---- comparison ----

    /// Opens the choice of A and B: the EQ in use against its preset if it was edited, else
    /// against another preset, else against EQ off.
    pub(crate) fn open_eq_compare_setup(&mut self) {
        let library = self.eq_preset_library();
        let other = if self.eq_preset_edited() {
            library.active()
        } else {
            library.presets.iter().find(|p| Some(p.id.as_str()) != library.active_id())
        };
        let b = other.map_or(EqCompareSource::Off, |p| EqCompareSource::Preset(p.id.clone()));
        self.ui.eq_compare_setup = Some(EqCompareSetup { a: EqCompareSource::Current, b, blind: false });
    }

    // ---- dialogs ----

    /// Draws `modal`. Returns what it becomes (`None` = closed).
    pub(crate) fn eq_modal_ui(&mut self, ctx: &egui::Context, modal: EqModal, tr: Tr, actions: &mut Vec<UiAction>) -> Option<EqModal> {
        let id = Id::new(("eq_modal", std::mem::discriminant(&modal)));
        let spec = |title, width, confirm, extra| DialogSpec { id, title, width, confirm, cancel: Some(tr.t("dialog.cancel")), extra };
        match modal {
            EqModal::SaveAs { mut name, then } => {
                let spec = spec(tr.t("eq_preset.save_title"), 400.0, DialogButton::primary(tr.t("eq_preset.save")), None);
                match self.preset_name_dialog(ctx, &spec, &mut name, None, tr) {
                    DialogResult::Confirm => {
                        actions.push(match then {
                            Some(then) => UiAction::SaveEqPresetThen { name, then },
                            None => UiAction::SaveEqPreset(name),
                        });
                        None
                    }
                    DialogResult::Cancel => None,
                    _ => Some(EqModal::SaveAs { name, then }),
                }
            }
            EqModal::Rename { id: preset, mut name } => {
                let spec = spec(tr.t("eq_preset.rename_title"), 400.0, DialogButton::primary(tr.t("playlist.rename_ok")), None);
                match self.preset_name_dialog(ctx, &spec, &mut name, Some(&preset), tr) {
                    DialogResult::Confirm => {
                        actions.push(UiAction::RenameEqPreset { id: preset, name });
                        None
                    }
                    DialogResult::Cancel => None,
                    _ => Some(EqModal::Rename { id: preset, name }),
                }
            }
            EqModal::Delete { id: preset, name } => {
                let spec = spec(tr.t("eq_preset.delete_title"), 420.0, DialogButton::danger(tr.t("playlist.delete")), None);
                let used = self.eq_preset_library().device_eq.assignments.values().filter(|a| matches!(a, DeviceEqAssignment::Preset(p) if *p == preset)).count();
                let result = dialog(ctx, &spec, |ui, _| {
                    dialog_text(ui, &tr.f("eq_preset.delete_body", &[&name]));
                    if used > 0 {
                        dialog_text(ui, &tr.f("eq_preset.delete_devices", &[&used]));
                    }
                    true
                });
                match result {
                    DialogResult::Confirm => {
                        actions.push(UiAction::DeleteEqPreset(preset));
                        None
                    }
                    DialogResult::Cancel => None,
                    _ => Some(EqModal::Delete { id: preset, name }),
                }
            }
            EqModal::Replace { then } => {
                let edited = self.eq_preset_library().active().map(|p| p.name.clone());
                let revert = *then == UiAction::RevertEqPreset;
                // Presets cannot be saved during a comparison.
                let can_save = !revert && self.eq_compare.is_none();
                let (title, confirm) = if revert { ("eq_preset.revert_title", "eq_preset.revert_ok") } else { ("eq_preset.replace_title", "eq_preset.replace_ok") };
                let save = if edited.is_some() { "eq_preset.overwrite_first" } else { "eq_preset.save_first" };
                let extra = can_save.then(|| DialogButton::secondary(None, tr.t(save)));
                // (it throws the unsaved EQ away)
                let confirm = DialogButton { kind: ButtonKind::DangerSolid, icon: None, label: tr.t(confirm) };
                let spec = spec(tr.t(title), 500.0, confirm, extra);
                let result = dialog(ctx, &spec, |ui, _| {
                    match &edited {
                        Some(name) => dialog_text(ui, &tr.f("eq_preset.lose_edits", &[name])),
                        None => dialog_text(ui, tr.t("eq_preset.lose_unsaved")),
                    }
                    if let Some(name) = edited.as_ref().filter(|_| can_save) {
                        dialog_text(ui, &tr.f("eq_preset.overwrite_first_note", &[name]));
                    }
                    if !can_save && !revert {
                        dialog_text(ui, tr.t("eq_preset.lose_in_compare"));
                    }
                    true
                });
                match result {
                    DialogResult::Confirm => {
                        actions.push(*then);
                        None
                    }
                    DialogResult::Extra if edited.is_some() => {
                        actions.push(UiAction::OverwriteEqPresetThen(then));
                        None
                    }
                    DialogResult::Extra => match self.save_as_dialog(Some(then)) {
                        Modal::Eq(next) => Some(next),
                        _ => None,
                    },
                    DialogResult::Cancel => None,
                    DialogResult::Open => Some(EqModal::Replace { then }),
                }
            }
        }
    }

    /// Dialog with a name field; `own` is the preset being renamed.
    fn preset_name_dialog(&self, ctx: &egui::Context, spec: &DialogSpec<'_>, name: &mut String, own: Option<&str>, tr: Tr) -> DialogResult {
        let presets = &self.eq_preset_library().presets;
        dialog(ctx, spec, |ui, opened| {
            dialog_text_field(ui, name, opened, tr.t("eq_preset.name_hint"));
            let clean = clean_preset_name(name);
            let too_long = name.trim().chars().count() > EQ_PRESET_NAME_MAX_CHARS;
            if too_long {
                dialog_error(ui, &tr.f("eq_preset.name_too_long", &[&EQ_PRESET_NAME_MAX_CHARS]));
            } else if clean.as_ref().is_some_and(|n| presets.iter().any(|p| Some(p.id.as_str()) != own && p.name.to_lowercase() == n.to_lowercase())) {
                dialog_text(ui, tr.t("eq_preset.name_taken"));
            }
            clean.is_some() && !too_long
        })
    }

    // ---- Settings ----

    /// Settings → 再生: the EQ of the device in use and of every device that has one, plugged
    /// in or not.
    pub(crate) fn device_eq_rows(&self, ui: &mut Ui, tr: Tr) -> Vec<UiAction> {
        let mut actions = Vec::new();
        let library = self.eq_preset_library();
        let in_use = self.active_output_device.as_deref();
        let assigned = library.device_eq.assignments.keys().map(String::as_str).filter(|d| Some(*d) != in_use);
        let devices: Vec<&str> = in_use.into_iter().chain(assigned).collect();
        let pal = theme::palette(ui);
        let r = ui.available_rect_before_wrap();
        ui.painter().hline(r.x_range(), r.top(), egui::Stroke::new(1.0, pal.border));
        ui.add_space(12.0);
        ui.label(egui::RichText::new(tr.t("device_eq.title")).color(pal.text).strong());
        ui.add_space(2.0);
        ui.add(egui::Label::new(theme::caption(ui, tr.t("device_eq.hint"))).wrap());
        ui.add_space(4.0);
        for (i, device) in devices.into_iter().enumerate() {
            let current = library.device_assignment(device);
            let note = if Some(device) == in_use { "device_eq.in_use" } else { "device_eq.not_in_use" };
            settings_row(ui, i == 0, device, Some(tr.t(note)), |ui| {
                ui.add_enabled_ui(self.eq_compare.is_none(), |ui| {
                    let mut room = ui.available_width();
                    // Removing the assignment is the same as "do not switch".
                    if current != DeviceEqAssignment::Keep {
                        let remove = icon_button(ui, Icon::Close, 13.0, false, tr.t("device_eq.remove"));
                        if remove.clicked() {
                            actions.push(set_device_eq(device, DeviceEqAssignment::Keep));
                        }
                        // The combo shares its line (a stacked row wraps what does not fit).
                        room -= remove.rect.width() + ui.spacing().item_spacing.x;
                    }
                    let w = combo_width(ui, 210.0).min(room);
                    if let Some(choice) = device_eq_combo(ui, ("settings_device_eq", device), &library.presets, &current, w, tr) {
                        actions.push(set_device_eq(device, choice));
                    }
                })
                .response
                .on_disabled_hover_text(tr.t("toast.eq_compare_locked"));
            });
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::app::tests::test_app;
    use lrc_player_application::infrastructure::audio::engine::{FilterKind, ParametricEq, PeqFilter};

    fn peq(gain_db: f32) -> ParametricEq {
        ParametricEq {
            enabled: true,
            filters: vec![PeqFilter { kind: FilterKind::Peak, freq_hz: 1000.0, gain_db, q: 1.0 }],
            ..Default::default()
        }
    }

    fn frame(ctx: &egui::Context, app: &mut GuiApp, events: Vec<egui::Event>) {
        let screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0)));
        let _ = ctx.run_ui(egui::RawInput { screen_rect, events, ..Default::default() }, |ui| app.draw_shell(ui));
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() }
    }

    /// Where this text is drawn.
    fn find_text(ctx: &egui::Context, app: &mut GuiApp, text: &str) -> Option<egui::Pos2> {
        frame(ctx, app, vec![]);
        let screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0)));
        let out = ctx.run_ui(egui::RawInput { screen_rect, ..Default::default() }, |ui| app.draw_shell(ui));
        out.shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Text(t) if t.galley.text() == text => Some(t.visual_bounding_rect().center()),
            _ => None,
        })
    }

    fn eq_modal(app: &GuiApp) -> Option<&EqModal> {
        match &app.ui.modal {
            Some(Modal::Eq(m)) => Some(m),
            None => None,
            other => panic!("{other:?}"),
        }
    }

    fn confirm(action: UiAction) -> UiAction {
        UiAction::ConfirmEqReplace(Box::new(action))
    }

    /// Typing a name does not reach the global shortcuts; Enter saves, Esc leaves everything.
    #[test]
    fn typing_a_preset_name_triggers_no_shortcut() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        app.set_parametric_eq(peq(3.0));
        app.ui.eq_open = true;
        let volume = app.volume;
        app.dispatch(&ctx, UiAction::AskSaveEqPreset);
        for _ in 0..3 {
            frame(&ctx, &mut app, vec![]);
        }
        frame(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        assert!(eq_modal(&app).is_some(), "an empty name cannot be saved");
        for (k, text) in [(egui::Key::M, "m"), (egui::Key::Space, " "), (egui::Key::M, "m")] {
            frame(&ctx, &mut app, vec![key(k), egui::Event::Text(text.into())]);
        }
        frame(&ctx, &mut app, vec![key(egui::Key::ArrowUp)]);
        assert!(matches!(eq_modal(&app), Some(EqModal::SaveAs { name, .. }) if name == "m m"), "{:?}", app.ui.modal);
        assert_eq!((app.muted, app.volume, app.is_playing()), (false, volume, false));
        frame(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        assert!(app.ui.modal.is_none());
        assert_eq!(app.eq_preset_library().active().unwrap().name, "m m");

        // Esc closes an open list or menu, not the popover around it; the next one does.
        egui::Popup::open_id(&ctx, Id::new("some list"));
        frame(&ctx, &mut app, vec![key(egui::Key::Escape)]);
        assert!(app.ui.eq_open);
        frame(&ctx, &mut app, vec![]);
        frame(&ctx, &mut app, vec![key(egui::Key::Escape)]);
        assert!(!app.ui.eq_open);
        app.ui.eq_open = true;

        // Deleting asks first; Esc keeps the preset (and the popover).
        let id = app.eq_preset_library().presets[0].id.clone();
        app.dispatch(&ctx, UiAction::AskDeleteEqPreset(id));
        frame(&ctx, &mut app, vec![]);
        frame(&ctx, &mut app, vec![key(egui::Key::Escape)]);
        assert!(app.ui.modal.is_none() && app.ui.eq_open);
        assert_eq!(app.eq_preset_library().presets.len(), 1);
        let id = app.eq_preset_library().presets[0].id.clone();
        app.dispatch(&ctx, UiAction::AskDeleteEqPreset(id));
        frame(&ctx, &mut app, vec![]);
        frame(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        assert!(app.eq_preset_library().presets.is_empty());
        assert_eq!(app.peq, peq(3.0), "the EQ in use stays");
    }

    /// Whatever would lose an unsaved EQ asks, and nothing else does.
    #[test]
    fn only_losing_unsaved_settings_asks() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        app.active_output_device = Some("DAC".into());
        app.switch_eq_for_device();
        app.set_parametric_eq(peq(3.0));
        app.save_eq_preset("One");
        app.set_parametric_eq(peq(6.0));
        app.save_eq_preset("Two");
        let [one, two] = [0, 1].map(|i| app.eq_preset_library().presets[i].id.clone());
        let assign = |device: &str, assignment| confirm(UiAction::SetDeviceEq { device: device.into(), assignment });

        app.dispatch(&ctx, confirm(UiAction::ApplyEqPreset(one.clone())));
        assert!(app.ui.modal.is_none());
        assert_eq!(app.peq, peq(3.0), "saved settings: switched at once");

        app.set_parametric_eq(peq(4.0));
        for action in [
            confirm(UiAction::ApplyEqPreset(two.clone())),
            confirm(UiAction::RevertEqPreset),
            assign("DAC", DeviceEqAssignment::Preset(two.clone())),
        ] {
            app.dispatch(&ctx, action.clone());
            assert!(matches!(eq_modal(&app), Some(EqModal::Replace { .. })), "{action:?}");
            assert_eq!(app.peq, peq(4.0));
            app.ui.modal = None;
        }
        app.dispatch(&ctx, assign("Other", DeviceEqAssignment::Preset(two.clone())));
        assert!(app.ui.modal.is_none(), "not in use: the EQ stays");
        app.dispatch(&ctx, assign("DAC", DeviceEqAssignment::Off));
        assert!(app.ui.modal.is_none() && !app.peq.enabled && app.peq.filters == peq(4.0).filters, "off keeps the values");

        // "Save and switch": the edits get a name, then the switch goes on.
        app.set_parametric_eq(peq(4.0));
        app.dispatch(&ctx, confirm(UiAction::ApplyEqPreset(two)));
        let Some(Modal::Eq(EqModal::Replace { then })) = app.ui.modal.take() else { panic!("asks") };
        app.ui.modal = Some(Modal::Eq(EqModal::SaveAs { name: "Edits".into(), then: Some(then) }));
        frame(&ctx, &mut app, vec![]);
        frame(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        assert!(app.ui.modal.is_none());
        assert_eq!(app.peq, peq(6.0));
        let edits = app.eq_preset_library().presets.iter().find(|p| p.name == "Edits").unwrap().id.clone();

        // Edits of a preset are saved in it: no name is asked, no copy is made.
        app.dispatch(&ctx, UiAction::ApplyEqPreset(one.clone()));
        app.set_parametric_eq(peq(2.0));
        let count = app.eq_preset_library().presets.len();
        app.dispatch(&ctx, confirm(UiAction::ApplyEqPreset(edits.clone())));
        assert!(eq_modal(&app).is_some());
        let save = find_text(&ctx, &mut app, "上書き保存して切り替え").expect("the button");
        let button = |pressed| egui::Event::PointerButton { pos: save, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        frame(&ctx, &mut app, vec![egui::Event::PointerMoved(save), button(true)]);
        frame(&ctx, &mut app, vec![button(false)]);
        assert!(app.ui.modal.is_none());
        assert_eq!((app.eq_preset_library().presets.len(), app.eq_preset_library().active_id()), (count, Some(edits.as_str())));
        app.dispatch(&ctx, UiAction::ApplyEqPreset(one.clone()));
        assert_eq!(app.peq, peq(2.0), "stored in the preset it came from");

        // Keeping a preset from a comparison loses the edits too; the EQ in use does not.
        app.set_parametric_eq(peq(5.0));
        app.dispatch(&ctx, UiAction::OpenEqCompareSetup);
        let setup = app.ui.eq_compare_setup.clone().unwrap();
        assert_eq!(setup.a, EqCompareSource::Current);
        app.dispatch(&ctx, UiAction::StartEqCompare { a: setup.a.clone(), b: setup.a, blind: false });
        assert!(app.ui.eq_compare_setup.is_some(), "refused: the choice stays");
        app.dispatch(&ctx, UiAction::StartEqCompare { a: EqCompareSource::Current, b: EqCompareSource::Preset(one), blind: false });
        assert!(app.eq_compare.is_some() && app.ui.eq_compare_setup.is_none());
        app.dispatch(&ctx, confirm(UiAction::AdoptEqCompare(EqCompareSlot::B)));
        assert!(eq_modal(&app).is_some() && app.eq_compare.is_some());
        app.ui.modal = None;
        app.dispatch(&ctx, confirm(UiAction::AdoptEqCompare(EqCompareSlot::A)));
        assert!(app.ui.modal.is_none() && app.eq_compare.is_none());
        assert_eq!(app.peq, peq(5.0));
    }

    /// While a comparison runs, closing the popover only hides it, and the button says so.
    #[test]
    fn hiding_a_comparison_says_that_it_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        app.set_parametric_eq(peq(3.0));
        app.ui.eq_open = true;
        let (close, hide) = (Tr::JA.t("dialog.close"), Tr::JA.t("eq_compare.hide"));
        assert!(find_text(&ctx, &mut app, close).is_some() && find_text(&ctx, &mut app, hide).is_none());
        for blind in [false, true] {
            app.ui.eq_open = true;
            app.dispatch(&ctx, UiAction::StartEqCompare { a: EqCompareSource::Current, b: EqCompareSource::Off, blind });
            app.ui.toasts = Default::default(); // the one on the end would lie over the button
            assert!(find_text(&ctx, &mut app, close).is_none());
            let pos = find_text(&ctx, &mut app, hide).expect("the button");
            assert!(find_text(&ctx, &mut app, Tr::JA.t("eq_compare.end")).is_some());
            for pressed in [true, false] {
                let button = egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
                frame(&ctx, &mut app, vec![egui::Event::PointerMoved(pos), button]);
            }
            assert!(!app.ui.eq_open, "blind {blind}, {pos}");
            assert!(app.eq_compare.is_some(), "the comparison goes on");
            app.dispatch(&ctx, UiAction::EndEqCompare);
        }
    }
}
