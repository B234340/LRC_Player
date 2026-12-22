//! Top of the lyrics' ⋮ menu: the lyrics in use, the others the track has, and the online search.

use std::path::{Path, PathBuf};

use eframe::egui::{self, pos2, vec2, CursorIcon, FontId, Rect, Sense, Ui, Vec2, WidgetInfo, WidgetType};

use crate::presentation::ui::{
    actions::UiAction,
    i18n::Tr,
    icons::{icon_button_ex, paint_icon, Icon, IconButtonStyle},
    theme,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LyricFileKind {
    /// A file found next to the track or in a lyrics folder.
    Found,
    /// A file assigned to the track (dropped or downloaded); can be taken off again.
    Assigned,
    /// The lyrics in the audio file's tags.
    Tags,
}

/// One of the lyrics a track has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LyricFile {
    pub name: String,
    /// The `.lrc`, or the audio file for its tags.
    pub path: PathBuf,
    pub kind: LyricFileKind,
    pub in_use: bool,
    /// Has timed lines.
    pub usable: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct LyricFilesProps<'a> {
    pub track: &'a str,
    pub files: &'a [LyricFile],
    /// An online search is running.
    pub searching: bool,
}

const ROW_H: f32 = 40.0;
/// Rows before the list scrolls.
const MAX_ROWS: f32 = 4.5;

/// Path as the user knows it (without the prefix Windows puts before resolved paths).
fn shown_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None => text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned(),
    }
}

impl LyricFile {
    fn title(&self, tr: Tr) -> &str {
        if self.kind == LyricFileKind::Tags { tr.t("lyrics.from_tags") } else { &self.name }
    }

    /// Where it is and what it is to the track.
    fn details(&self, tr: Tr) -> String {
        let folder = self.path.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let place = match self.kind {
            LyricFileKind::Tags => self.name.clone(),
            LyricFileKind::Assigned if folder.is_empty() => tr.t("lyrics.assigned").to_owned(),
            LyricFileKind::Assigned => format!("{} · {folder}", tr.t("lyrics.assigned")),
            LyricFileKind::Found => folder,
        };
        if self.usable { place } else { format!("{} · {place}", tr.t("lyrics.no_timed_lines")) }
    }
}

pub(super) fn lyric_files(ui: &mut Ui, props: &LyricFilesProps<'_>, tr: Tr, actions: &mut Vec<UiAction>) {
    let pal = theme::palette(ui);
    if let Some(current) = props.files.iter().find(|f| f.in_use) {
        let text = tr.f("lyrics.in_use", &[&current.title(tr)]);
        ui.add(egui::Label::new(egui::RichText::new(text).strong().color(pal.text)).truncate())
            .on_hover_text(shown_path(&current.path));
    }
    if props.files.len() > 1 || props.files.iter().any(|f| f.kind == LyricFileKind::Assigned) {
        let height = (props.files.len() as f32).min(MAX_ROWS) * ROW_H;
        egui::ScrollArea::vertical().id_salt("lyric_files").max_height(height).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for file in props.files {
                row(ui, props.track, file, tr, actions);
            }
        });
    }
    let label = tr.t(if props.searching { "lyrics.searching_online" } else { "lyrics.search_again" });
    let button = egui::Button::new(label).min_size(vec2(ui.available_width(), 28.0));
    if ui.add_enabled(!props.searching, button).on_hover_text(tr.t("lyrics.search_again_hint")).clicked() {
        actions.push(UiAction::FetchLyricsOnline);
    }
}

fn row(ui: &mut Ui, track: &str, file: &LyricFile, tr: Tr, actions: &mut Vec<UiAction>) {
    let pal = theme::palette(ui);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::hover());
    let removable = file.kind == LyricFileKind::Assigned;
    let hit = rect.with_max_x(rect.right() - if removable { 30.0 } else { 0.0 });
    let sense = if file.usable { Sense::click() } else { Sense::hover() };
    let (title, details) = (file.title(tr), file.details(tr));
    let mut resp = ui.interact(hit, ui.id().with(("lyric_file", &file.path, file.kind == LyricFileKind::Tags)), sense);
    resp.widget_info(|| WidgetInfo::selected(WidgetType::RadioButton, file.usable, file.in_use, format!("{title}, {details}")));
    if file.usable {
        resp = resp.on_hover_cursor(CursorIcon::PointingHand);
        if resp.hovered() || resp.has_focus() {
            ui.painter().rect_filled(hit, 6.0, pal.hover);
        }
    }
    if file.in_use {
        let mark = Rect::from_center_size(pos2(rect.left() + 12.0, rect.center().y), Vec2::splat(14.0));
        paint_icon(ui.painter(), mark, Icon::Check, pal.accent_fg);
    }
    let left = rect.left() + 26.0;
    let width = (hit.right() - left - 6.0).max(20.0);
    let line = |text: &str, size: f32, color| {
        let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), FontId::proportional(size), color);
        job.wrap = egui::text::TextWrapping::truncate_at_width(width);
        ui.fonts_mut(|f| f.layout_job(job))
    };
    let name = line(title, 13.0, if !file.usable { pal.text_faint } else if file.in_use { pal.accent_fg } else { pal.text });
    let below = line(&details, 11.0, if file.usable { pal.text_muted } else { pal.text_faint });
    let top = rect.center().y - (name.size().y + below.size().y) / 2.0;
    let below_y = top + name.size().y;
    ui.painter().galley(pos2(left, top), name, pal.text);
    ui.painter().galley(pos2(left, below_y), below, pal.text_muted);
    let clicked = resp.clicked();
    resp.on_hover_text(shown_path(&file.path));
    if clicked {
        actions.push(UiAction::ChooseLyrics { track: track.to_owned(), path: file.path.clone() });
    }
    if removable {
        let place = Rect::from_center_size(pos2(rect.right() - 15.0, rect.center().y), Vec2::splat(26.0));
        let mut ui = ui.new_child(egui::UiBuilder::new().max_rect(place));
        let style = IconButtonStyle { padding: Some(6.0), ..Default::default() };
        if icon_button_ex(&mut ui, Icon::Close, 14.0, style, tr.t("lyrics.unassign")).clicked() {
            actions.push(UiAction::UnassignLyrics(file.path.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolved_windows_paths_are_shown_without_their_prefix() {
        assert_eq!(shown_path(Path::new(r"\\?\C:\Music\a.lrc")), r"C:\Music\a.lrc");
        assert_eq!(shown_path(Path::new(r"\\?\UNC\nas\Music\a.lrc")), r"\\nas\Music\a.lrc");
        assert_eq!(shown_path(Path::new("/music/a.lrc")), "/music/a.lrc");
    }
}
