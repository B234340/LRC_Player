//! Controls for the user's EQ presets: the row at the top of the EQ popover ([`preset_row`]),
//! the quick menu of the transport's EQ button ([`quick_menu`]) and the choice of what an
//! output device does to the EQ ([`device_eq_control`], [`device_eq_combo`]).
//!
//! Everything that replaces the EQ is emitted as [`UiAction::ConfirmEqReplace`]: the app asks
//! first when settings that no preset holds would be lost.

use eframe::egui::{self, vec2, Align, Color32, FontId, Layout, RichText, ScrollArea, Sense, Ui};
use lrc_player_application::dto::EqPreset;

use crate::presentation::ui::{
    actions::{DeviceEqAssignment, UiAction},
    i18n::Tr,
    icons::{icon_button_ex, paint_icon, Icon, IconButtonStyle},
    text,
    theme,
    views::settings::with_max_width,
    widgets::{badge, button, ButtonKind},
};

/// The presets as the controls show them.
#[derive(Clone, Copy, Debug, Default)]
pub struct EqPresetView<'a> {
    pub presets: &'a [EqPreset],
    /// Id of the preset the EQ in use was taken from.
    pub active: Option<&'a str>,
    /// The EQ in use differs from it.
    pub edited: bool,
}

impl<'a> EqPresetView<'a> {
    pub fn preset(&self, id: &str) -> Option<&'a EqPreset> {
        self.presets.iter().find(|p| p.id == id)
    }

    fn active(&self) -> Option<&'a EqPreset> {
        self.preset(self.active?)
    }
}

/// Emits `action` after a confirmation if it would lose unsaved settings.
fn replacing(action: UiAction) -> UiAction {
    UiAction::ConfirmEqReplace(Box::new(action))
}

/// Menu / combo entry with a preset name (cut with "…", full name in the tooltip).
pub(crate) fn name_item(ui: &mut Ui, selected: bool, name: &str) -> bool {
    let item = egui::Button::selectable(selected, text::rich(name, theme::size::BODY, false)).truncate();
    ui.add(item).on_hover_text(name).clicked()
}

/// Combo popups are at most this wide, whatever the names.
pub(crate) fn limit_popup_width(ui: &mut Ui) {
    ui.set_max_width((ui.ctx().content_rect().width() * 0.6).min(320.0));
}

/// `[preset ▾] 編集済み 💾 ⋮ … [A/B 比較]`. The combo shrinks; when narrow the "edited" badge
/// becomes a dot before the name.
pub fn preset_row(ui: &mut Ui, v: &EqPresetView<'_>, tr: Tr) -> Vec<UiAction> {
    let mut actions = Vec::new();
    let pal = theme::palette(ui);
    let active = v.active();
    let edited = active.is_some() && v.edited;
    ui.horizontal(|ui| {
        ui.set_min_height(32.0);
        ui.spacing_mut().item_spacing.x = 6.0;
        let text_w = |s: &str, size: f32| ui.painter().layout_no_wrap(s.to_owned(), FontId::proportional(size), Color32::PLACEHOLDER).size().x;
        let compare = tr.t("eq_compare.open");
        let compare_w = text_w(compare, theme::size::BODY) + 28.0;
        let badge_w = text_w(tr.t("eq_preset.edited"), 10.5) + 10.0;
        let wide = ui.available_width() >= 400.0;
        // Save and menu buttons (31 px each) and the gaps.
        let fixed = compare_w + 2.0 * 31.0 + 5.0 * 6.0 + if wide && edited { badge_w } else { 0.0 };
        let combo_w = (ui.available_width() - fixed).clamp(72.0, 250.0);

        let name = active.map_or(tr.t("eq_preset.none"), |p| p.name.as_str());
        let shown = if edited && !wide { format!("● {name}") } else { name.to_owned() };
        let mut selected = text::rich(shown, theme::size::BODY, false);
        if active.is_none() {
            selected = selected.color(pal.text_muted);
        }
        // (a combo cuts its text at the width of its ui, not at its own)
        let combo = with_max_width(ui, combo_w, |ui| {
            egui::ComboBox::from_id_salt("eq_user_preset").selected_text(selected).width(combo_w).truncate().show_ui(ui, |ui| {
                limit_popup_width(ui);
                if v.presets.is_empty() {
                    ui.add(egui::Label::new(theme::muted(ui, tr.t("eq_preset.empty"))).wrap());
                }
                for p in v.presets {
                    if name_item(ui, Some(p.id.as_str()) == v.active, &p.name) {
                        actions.push(replacing(UiAction::ApplyEqPreset(p.id.clone())));
                    }
                }
            })
        });
        let tip = match active {
            Some(p) if edited => format!("{}\n{}", p.name, tr.t("eq_preset.edited_hint")),
            Some(p) => p.name.clone(),
            None => tr.t("eq_preset.hint").to_owned(),
        };
        combo.response.on_hover_text(tip);
        if wide && edited {
            badge(ui, tr.t("eq_preset.edited"), theme::with_alpha(pal.accent, 0.18), pal.accent_fg).on_hover_text(tr.t("eq_preset.edited_hint"));
        }

        // Save: into the active preset, or as a new one.
        let (enabled, tip) = match active {
            Some(p) if edited => (true, tr.f("eq_preset.overwrite_tip", &[&p.name])),
            Some(_) => (false, tr.t("eq_preset.saved_tip").to_owned()),
            None => (true, tr.t("eq_preset.save_as").to_owned()),
        };
        if icon_button_ex(ui, Icon::Save, 17.0, IconButtonStyle { enabled, ..Default::default() }, &tip).clicked() {
            actions.push(if active.is_some() { UiAction::OverwriteEqPreset } else { UiAction::AskSaveEqPreset });
        }
        let more = icon_button_ex(ui, Icon::MoreVertical, 17.0, IconButtonStyle::default(), tr.t("eq_preset.menu"));
        egui::Popup::menu(&more).show(|ui| preset_menu(ui, active, edited, tr, &mut actions));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if button(ui, ButtonKind::Secondary, None, compare).on_hover_text(tr.t("eq_compare.hint")).clicked() {
                actions.push(UiAction::OpenEqCompareSetup);
            }
        });
    });
    actions
}

/// What can be done with the EQ in use and the active preset.
fn preset_menu(ui: &mut Ui, active: Option<&EqPreset>, edited: bool, tr: Tr, actions: &mut Vec<UiAction>) {
    let mut item = |ui: &mut Ui, enabled: bool, label: &str, action: &dyn Fn(&str) -> UiAction| {
        if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
            actions.push(action(active.map_or("", |p| p.id.as_str())));
            ui.close();
        }
    };
    item(ui, true, tr.t("eq_preset.save_as"), &|_| UiAction::AskSaveEqPreset);
    item(ui, edited, tr.t("eq_preset.overwrite"), &|_| UiAction::OverwriteEqPreset);
    item(ui, edited, tr.t("eq_preset.revert"), &|_| replacing(UiAction::RevertEqPreset));
    ui.separator();
    let any = active.is_some();
    item(ui, any, tr.t("eq_preset.rename"), &|id| UiAction::AskRenameEqPreset(id.to_owned()));
    item(ui, any, tr.t("eq_preset.duplicate"), &|id| UiAction::DuplicateEqPreset(id.to_owned()));
    item(ui, any, tr.t("eq_preset.delete"), &|id| UiAction::AskDeleteEqPreset(id.to_owned()));
}

/// Context menu of the transport's EQ button: the presets, one click each. During a comparison
/// (`comparing`) it can only be ended.
pub fn quick_menu(ui: &mut Ui, v: &EqPresetView<'_>, comparing: bool, tr: Tr, actions: &mut Vec<UiAction>) {
    limit_popup_width(ui);
    let mut pick = None;
    if comparing {
        ui.label(RichText::new(tr.t("eq_compare.running")).strong());
        ui.separator();
        if ui.button(tr.t("eq_compare.end")).clicked() {
            pick = Some(UiAction::EndEqCompare);
        }
    } else {
        ui.label(RichText::new(tr.t("eq_preset.title")).strong());
        ui.separator();
        if v.presets.is_empty() {
            ui.label(theme::muted(ui, tr.t("eq_preset.empty")));
        }
        ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
            for p in v.presets {
                let active = Some(p.id.as_str()) == v.active;
                let clicked = if active && v.edited {
                    name_item(ui, true, &tr.f("eq_preset.name_edited", &[&p.name]))
                } else {
                    name_item(ui, active, &p.name)
                };
                if clicked {
                    pick = Some(replacing(UiAction::ApplyEqPreset(p.id.clone())));
                }
            }
        });
        ui.separator();
        if ui.button(tr.t("eq_preset.save_as")).clicked() {
            pick = Some(UiAction::AskSaveEqPreset);
        }
    }
    if let Some(action) = pick {
        actions.push(action);
        ui.close();
    }
}

/// Combo with the choices for one output device. Returns a new choice.
pub fn device_eq_combo(ui: &mut Ui, id_salt: impl egui::AsIdSalt, presets: &[EqPreset], current: &DeviceEqAssignment, width: f32, tr: Tr) -> Option<DeviceEqAssignment> {
    let mut picked = None;
    let name = match current {
        DeviceEqAssignment::Keep => tr.t("device_eq.keep"),
        DeviceEqAssignment::Off => tr.t("eq_compare.off"),
        DeviceEqAssignment::Preset(id) => presets.iter().find(|p| p.id == *id).map_or("?", |p| p.name.as_str()),
    };
    let combo = with_max_width(ui, width, |ui| {
        egui::ComboBox::from_id_salt(id_salt).selected_text(text::rich(name, theme::size::BODY, false)).width(width).truncate().show_ui(ui, |ui| {
            limit_popup_width(ui);
            for (choice, key) in [(DeviceEqAssignment::Keep, "device_eq.keep"), (DeviceEqAssignment::Off, "eq_compare.off")] {
                if ui.selectable_label(*current == choice, tr.t(key)).clicked() {
                    picked = Some(choice);
                }
            }
            for p in presets {
                if name_item(ui, matches!(current, DeviceEqAssignment::Preset(id) if *id == p.id), &p.name) {
                    picked = Some(DeviceEqAssignment::Preset(p.id.clone()));
                }
            }
        })
    });
    combo.response.on_hover_text(name);
    picked.filter(|p| p != current)
}

/// The action for a new choice for `device`.
pub fn set_device_eq(device: &str, assignment: DeviceEqAssignment) -> UiAction {
    replacing(UiAction::SetDeviceEq { device: device.to_owned(), assignment })
}

/// `🔈 device [EQ ▾]` for the output in use, in at most the available width less `reserve`.
/// The device name is cut first, then left out.
pub fn device_eq_control(ui: &mut Ui, device: &str, current: &DeviceEqAssignment, presets: &[EqPreset], reserve: f32, tr: Tr) -> Option<UiAction> {
    let pal = theme::palette(ui);
    ui.spacing_mut().item_spacing.x = 6.0;
    let tip = tr.f("device_eq.tip", &[&device]);
    let (r, icon) = ui.allocate_exact_size(vec2(16.0, 28.0), Sense::hover());
    paint_icon(ui.painter(), egui::Rect::from_center_size(r.center(), vec2(15.0, 15.0)), Icon::Speaker, pal.text_muted);
    icon.on_hover_text(&tip);
    let room = (ui.available_width() - reserve).max(0.0);
    let combo_w = (room - 6.0).clamp(72.0, 190.0);
    let name_w = room - combo_w - 12.0;
    if name_w >= 60.0 {
        ui.scope(|ui| {
            ui.set_max_width(name_w);
            let label = egui::Label::new(text::rich(device, theme::size::CAPTION, false).color(pal.text_muted)).truncate();
            ui.add(label).on_hover_text(&tip);
        });
    }
    device_eq_combo(ui, "eq_device_choice", presets, current, combo_w, tr).map(|a| set_device_eq(device, a))
}
