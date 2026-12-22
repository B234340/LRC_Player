//! Albums: searchable card grid, and the album page (header + track table).

use std::path::Path;

use crate::presentation::app::cover_fetch::album_art_request;
use eframe::egui::{self, Ui};
use lrc_player_application::dto::AlbumSort;

use super::{back_nav, hash_key, loading};
use crate::presentation::app::{shell::playlist_entries, GuiApp};
use crate::presentation::ui::{
    format::format_count,
    i18n::Tr,
    icons::{paint_icon, Icon},
    theme,
    views::album_grid::{ALBUM_CARD_MAX, ALBUM_CARD_MIN},
    views::{album_grid, track_table, AlbumGridProps, Column, IndexMode, TableLinks, TrackTableProps},
    widgets::{artwork, button, search_box_with_hint, section_header, segmented, slim_slider, ButtonKind, SlimSliderStyle, Tex},
    Page, UiAction,
};

/// Size of the detail header's art square: `max` on wide pages, shrinking (down to 96 px)
/// when the central area is narrow (e.g. with the right panel open).
pub(super) fn detail_art_size(ui: &Ui, max: f32) -> f32 {
    (ui.available_width() * 0.24).clamp(96.0, max)
}

/// Header shared by the album / artist / playlist pages: `art` draws the square on the left.
pub(super) fn detail_header(
    ui: &mut Ui,
    art: impl FnOnce(&mut Ui),
    kicker: &str,
    title: &str,
    // (link text, tooltip)
    subtitle_link: Option<(&str, &str)>,
    meta: &str,
    buttons: impl FnOnce(&mut Ui),
) -> bool {
    let pal = theme::palette(ui);
    let mut link_clicked = false;
    ui.horizontal(|ui| {
        art(ui);
        ui.add_space(20.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.add_space(8.0);
            ui.label(theme::caption(ui, kicker));
            ui.add(egui::Label::new(crate::presentation::ui::text::rich(title, theme::size::DISPLAY, true).color(pal.text)).truncate());
            if let Some((link, link_tip)) = subtitle_link.filter(|l| !l.0.is_empty()) {
                // Link styled like the track-table links: accent + underline on hover.
                let id = ui.id().with("detail_subtitle_link");
                let hovered = ui.ctx().read_response(id).is_some_and(|r| r.contains_pointer());
                let color = if hovered { pal.accent_fg } else { pal.text };
                let resp = ui
                    .add(egui::Label::new(crate::presentation::ui::text::rich(link, 15.0, false).color(color)).truncate());
                let resp = ui.interact(resp.rect, id, egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text_at_pointer(link_tip);
                if resp.contains_pointer() {
                    ui.painter().hline(resp.rect.x_range(), resp.rect.bottom(), egui::Stroke::new(1.0, color));
                }
                link_clicked = resp.clicked();
            }
            ui.label(theme::muted(ui, meta));
            ui.add_space(8.0);
            // Wrap the buttons onto a second line when the page is narrow.
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
                buttons(ui);
            });
        });
    });
    link_clicked
}

pub(super) fn show(app: &mut GuiApp, ui: &mut Ui, tr: Tr) -> Vec<UiAction> {
    if let Some(key) = app.ui.album_detail.clone() {
        return detail(app, ui, tr, &key);
    }
    let total = app.library.albums.len();
    let to_top = app.ui.album_filter.update(&app.library.albums, app.library.revision, app.ui.album_sort, &app.ui.album_query);
    let shown = app.ui.album_filter.visible().len();
    let count = if shown == total {
        format!("{} {}", format_count(total), tr.t("albums.count"))
    } else {
        format!("{} / {} {}", format_count(shown), format_count(total), tr.t("albums.count"))
    };
    let focus = app.ui.focus_search;
    let query = &mut app.ui.album_query;
    section_header(ui, tr.t("nav.albums"), Some(&count), |ui| {
        let w = (ui.available_width() * 0.5).clamp(140.0, 320.0);
        if search_box_with_hint(ui, egui::Id::new("album_search"), query, w, focus, &tr, tr.t("search.albums")).changed {
            ui.ctx().request_repaint(); // the matches were looked up above
        }
    });
    ui.add_space(10.0);
    // Order on the left, card size on the right.
    let mut size = app.ui.album_card_size;
    let mut save = false;
    ui.horizontal(|ui| {
        const SORTS: [AlbumSort; 3] = [AlbumSort::Title, AlbumSort::Artist, AlbumSort::Year];
        let labels = [tr.t("albums.sort_title"), tr.t("albums.sort_artist"), tr.t("albums.sort_year")];
        let current = SORTS.iter().position(|s| *s == app.ui.album_sort).unwrap_or(0);
        if let Some(i) = segmented(ui, egui::Id::new("album_sort"), &labels, current) {
            app.ui.album_sort = SORTS[i];
            save = true;
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // Big icon on the right, small on the left of a slim slider.
            let pal = theme::palette(ui);
            ui.spacing_mut().item_spacing.x = 6.0;
            let (r, _) = ui.allocate_exact_size(egui::Vec2::splat(16.0), egui::Sense::hover());
            paint_icon(ui.painter(), r, Icon::Album, pal.text_muted);
            let t = (size - ALBUM_CARD_MIN) / (ALBUM_CARD_MAX - ALBUM_CARD_MIN);
            let w = (ui.available_width() - 30.0).clamp(50.0, 110.0);
            let out = slim_slider(ui, egui::Id::new("album_card_size"), t, w, SlimSliderStyle::themed(&pal));
            if let Some(v) = out.dragging.or(out.committed) {
                size = ALBUM_CARD_MIN + v * (ALBUM_CARD_MAX - ALBUM_CARD_MIN);
            }
            save |= out.committed.is_some();
            out.response.on_hover_text(tr.t("albums.card_size"));
            let (r, _) = ui.allocate_exact_size(egui::Vec2::splat(12.0), egui::Sense::hover());
            paint_icon(ui.painter(), r, Icon::Album, pal.text_faint);
        });
    });
    app.ui.album_card_size = size;
    if save {
        app.save_state();
    }
    ui.add_space(12.0);
    if !app.library.loaded {
        loading(ui, tr.t("library.loading"));
        return Vec::new();
    }
    let now_key = app.library.album_key_of(Path::new(&app.play_path));
    let library = &app.library;
    let online_dir = app.online_art_dir();
    let loader = &mut app.artwork;
    album_grid(
        ui,
        &AlbumGridProps {
            id_salt: "albums",
            albums: &library.albums,
            view: Some(app.ui.album_filter.visible()),
            to_top,
            now_playing: now_key.as_deref(),
            card_size: app.ui.album_card_size,
            tr,
        },
        &mut |key| loader.album_cover(key, || album_art_request(library, key, online_dir.as_deref())).as_ref().map(Tex::from),
    )
}

fn detail(app: &mut GuiApp, ui: &mut Ui, tr: Tr, key: &str) -> Vec<UiAction> {
    let mut actions = Vec::new();
    if let Some(a) = back_nav(app, ui, &tr, Page::Albums) {
        actions.push(a);
        return actions;
    }
    ui.add_space(8.0);
    let Some(album) = app.library.album(key).cloned() else {
        if app.library.loaded {
            ui.label(theme::muted(ui, tr.t("albums.not_found")));
        } else {
            loading(ui, tr.t("library.loading"));
        }
        return actions;
    };
    let rows_idx = app.library.album_rows(key).to_vec();
    let library = &app.library;
    app.ui.detail_rows.ensure(hash_key(("album", key, library.revision)), || {
        rows_idx.iter().map(|&i| library.rows[i].clone()).collect()
    });
    let online_dir = app.online_art_dir();
    let cover = app.artwork.album_cover(&album.key, || album_art_request(&app.library, &album.key, online_dir.as_deref()));
    let mut meta = app.ui.detail_rows.summary(&tr);
    if let Some(y) = album.year {
        meta = format!("{y} · {meta}");
    }
    let rows = &app.ui.detail_rows;
    let link = detail_header(
        ui,
        |ui| {
            artwork(ui, cover.as_ref().map(Tex::from), detail_art_size(ui, 200.0), 12, &album.title);
        },
        tr.t("albums.kicker"),
        &album.title,
        Some((album.artist.as_str(), tr.t("menu.show_artist"))),
        &meta,
        |ui| {
            if button(ui, ButtonKind::Primary, Some(Icon::Play), tr.t("albums.play")).clicked() {
                actions.push(UiAction::PlayAlbum(album.key.clone()));
            }
            if button(ui, ButtonKind::Secondary, Some(Icon::Next), tr.t("menu.play_next")).clicked() {
                actions.push(UiAction::PlayNext(rows.paths()));
            }
            if button(ui, ButtonKind::Secondary, Some(Icon::Queue), tr.t("menu.add_to_queue")).clicked() {
                actions.push(UiAction::Enqueue(rows.paths()));
            }
        },
    );
    if link {
        actions.push(UiAction::OpenArtistAs { name: album.artist.clone(), album_artist: album.album_artist });
    }
    ui.add_space(16.0);
    let entries = playlist_entries(&app.playlists, &tr);
    let now = (!app.play_path.is_empty()).then(|| Path::new(app.play_path.as_str()));
    let columns = [Column::Index, Column::Title, Column::Artist, Column::Duration];
    let favorites = crate::presentation::app::playlists::favorite_lookup(&app.favorites);
    actions.extend(track_table(
        ui,
        &TrackTableProps {
            id_salt: "album_detail",
            rows: &app.ui.detail_rows.rows,
            rows_revision: app.ui.detail_rows.revision,
            keys: None,
            query: "",
            columns: &columns,
            now_playing: now,
            playing: app.is_playing(),
            index_mode: IndexMode::TrackNumber,
            reorderable: false,
            playlists: &entries,
            removable: false,
            optional_columns: &[],
            // The album column would point to this page.
            links: TableLinks { title: true, artist: true, album: false },
            favorites: Some(&favorites),
            tr,
        },
        &mut app.ui.detail_table,
    ));
    actions
}
