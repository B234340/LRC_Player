//! Library: every track in a virtualized, sortable, searchable table.

use std::path::Path;

use eframe::egui::{self, Ui};

use super::loading;
use crate::presentation::app::{shell::playlist_entries, GuiApp};
use crate::presentation::ui::{
    format::format_count,
    i18n::Tr,
    views::{track_table, Column, IndexMode, TableLinks, TrackTableProps},
    widgets::{search_box, section_header, ButtonKind},
    UiAction,
};

/// Columns the header context menu can add to the library table.
const OPTIONAL_COLUMNS: [Column; 2] = [Column::Year, Column::Genre];

/// Default columns plus the enabled optional ones (Year / Genre before Time).
fn library_columns(optional: &[Column]) -> Vec<Column> {
    let mut cols = vec![Column::Index, Column::Title, Column::Artist, Column::Album];
    cols.extend(OPTIONAL_COLUMNS.iter().copied().filter(|c| optional.contains(c)));
    cols.push(Column::Duration);
    cols
}

pub(super) fn show(app: &mut GuiApp, ui: &mut Ui, tr: Tr) -> Vec<UiAction> {
    let total = app.library.rows.len();
    let shown = if app.ui.library_query.trim().is_empty() {
        total
    } else {
        let keys = Some(app.library.keys.as_slice());
        app.ui.library_table.view_with_keys(&app.library.rows, keys, app.library.revision, &app.ui.library_query).len()
    };
    let count = if shown == total {
        format!("{} {}", format_count(total), tr.t("table.tracks_count"))
    } else {
        format!("{} / {} {}", format_count(shown), format_count(total), tr.t("table.tracks_count"))
    };
    let focus = app.ui.focus_search;
    let scanning = app.scanning;
    let query = &mut app.ui.library_query;
    let mut rescan = None;
    // Header actions are laid out right to left: [search] [rescan].
    section_header(ui, tr.t("nav.library"), Some(&count), |ui| {
        rescan = super::rescan_button(ui, &tr, ButtonKind::Ghost, scanning);
        // (beside a right panel there may be less room than its usual minimum)
        let room = ui.available_width();
        let w = (room * 0.5).clamp(180.0, 320.0).min(room - 12.0).max(100.0);
        search_box(ui, egui::Id::new("library_search"), query, w, focus, &tr);
    });
    let mut actions = Vec::new();
    super::apply_rescan_click(app, rescan, &mut actions);
    ui.add_space(12.0);
    if !app.library.loaded {
        loading(ui, tr.t("library.loading"));
        return actions;
    }
    if total == 0 {
        actions.extend(super::library_empty::show(app, ui, tr));
        return actions;
    }
    let columns = library_columns(&app.ui.library_columns);
    let playing = app.is_playing();
    let entries = playlist_entries(&app.playlists, &tr);
    let now = (!app.play_path.is_empty()).then(|| Path::new(app.play_path.as_str()));
    let favorites = crate::presentation::app::playlists::favorite_lookup(&app.favorites);
    actions.extend(track_table(
        ui,
        &TrackTableProps {
            id_salt: "library",
            rows: &app.library.rows,
            rows_revision: app.library.revision,
            keys: Some(&app.library.keys),
            query: &app.ui.library_query,
            columns: &columns,
            now_playing: now,
            playing,
            index_mode: IndexMode::Position,
            reorderable: false,
            playlists: &entries,
            removable: false,
            optional_columns: &OPTIONAL_COLUMNS,
            links: TableLinks::ALL,
            favorites: Some(&favorites),
            tr,
        },
        &mut app.ui.library_table,
    ));
    actions
}
