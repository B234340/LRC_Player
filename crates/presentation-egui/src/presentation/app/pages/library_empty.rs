//! The Library page without tracks: no folder yet, the first scan running, or folders in which
//! nothing was found (or whose tracks were cleared).

use eframe::egui::{self, Ui};

use super::loading;
use crate::presentation::app::{
    scan::{quiet_scan_row_delay, scan_phase, ScanPhase},
    GuiApp,
};
use crate::presentation::ui::{
    format::format_count,
    i18n::Tr,
    theme,
    widgets::{button, empty_state, empty_state_with, stepped_spinner, ButtonKind},
    Icon, Page, UiAction,
};

pub(super) fn show(app: &mut GuiApp, ui: &mut Ui, tr: Tr) -> Vec<UiAction> {
    let mut actions = Vec::new();
    if app.scan_targets.is_empty() {
        if empty_state(ui, Icon::Library, tr.t("library.empty"), tr.t("library.empty_hint"), Some((Icon::Plus, tr.t("library.add_folder")))) {
            actions.push(UiAction::AddFolder);
        }
        return actions;
    }
    // (an automatic scan is usually over before its progress could be read)
    let brief = || quiet_scan_row_delay(app.scan_quiet, app.scan_started_at.map(|t| t.elapsed())).is_some();
    if app.scanning && !brief() {
        if scanning(app, ui, tr) {
            app.request_scan_cancel();
        }
    } else if app.library.loading {
        loading(ui, tr.t("library.loading"));
    } else {
        let buttons = [(Icon::Refresh, tr.t("folders.rescan")), (Icon::Folder, tr.t("library.check_folders"))];
        match empty_state_with(ui, Icon::Library, tr.t("library.no_tracks"), tr.t("library.no_tracks_hint"), &buttons) {
            Some(0) => actions.push(UiAction::Rescan),
            Some(_) => actions.push(UiAction::Navigate(Page::Folders)),
            None => {}
        }
    }
    actions
}

/// Progress of the scan. Returns whether it is to be cancelled.
fn scanning(app: &GuiApp, ui: &mut Ui, tr: Tr) -> bool {
    let pal = theme::palette(ui);
    let phase = app.last_scan_status.as_deref().map_or(ScanPhase::Other, scan_phase);
    let cancelling = phase == ScanPhase::Cancelled;
    // Before the scan reports, the counts are those of the last one.
    let counts = matches!(phase, ScanPhase::Started | ScanPhase::Progress).then_some(app.scan_counts);
    let text = match counts {
        Some((Some(found), done, _)) if found > 0 => {
            let count = |n: u64| format_count(n as usize);
            tr.f("library.scanning_files", &[&count(done.unwrap_or(0)), &count(found)])
        }
        _ => tr.t(if cancelling { "library.scan_cancelling" } else { "library.scanning_folders" }).to_owned(),
    };
    let mut cancel = false;
    ui.add_space((ui.available_height() * 0.3).max(16.0));
    ui.vertical_centered(|ui| {
        stepped_spinner(ui, 32.0, pal.accent_fg);
        ui.add_space(12.0);
        ui.label(theme::title(ui, tr.t("library.scanning")).color(pal.text));
        ui.add_space(2.0);
        ui.label(egui::RichText::new(text).color(pal.text_muted));
        ui.add(egui::Label::new(theme::caption(ui, tr.t("library.scanning_hint"))).wrap());
        ui.add_space(14.0);
        ui.add_enabled_ui(!cancelling, |ui| {
            cancel = button(ui, ButtonKind::Secondary, Some(Icon::Close), tr.t("folders.cancel_scan")).clicked();
        });
    });
    cancel
}
