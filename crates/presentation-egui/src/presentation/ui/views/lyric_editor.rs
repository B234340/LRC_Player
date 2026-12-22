//! Lyric timing editor: one row per lyric line, a button (and Space) that stamps the selected
//! line with what is heard now, and tools for the selected line.
//!
//! Only the rows in view are laid out, so a long lyric costs no more than a short one. The
//! view shows an `EditLine` list and reports [`LyricEditorAction`]s; the document, playback and
//! dialogs are in `app/lyric_editor.rs`.

use std::sync::Arc;

use eframe::egui::{
    self, pos2, text::CCursor, text::LayoutJob, text_selection::CCursorRange, vec2, Align, Align2, Color32, FontId, Layout, Rect,
    Sense, Stroke, Ui, UiBuilder, Vec2, WidgetInfo, WidgetType,
};
use lrc_player_application::infrastructure::lyrics::EditLine;

use super::lyrics_view::line_text;
use crate::presentation::ui::{
    actions::UiAction,
    format::{format_count, format_lyric_time},
    i18n::Tr,
    icons::{icon_button_ex, paint_icon, Icon, IconButtonStyle},
    shortcuts::{platform_keys, LYRIC_EDITOR_SHORTCUTS},
    text::{self, TextLang},
    theme::{self, metrics::ROW_HEIGHT, radius},
    widgets::{button, button_sized, ButtonKind},
};

/// Page width the tools need beside each other; with less, a side panel is not shown.
pub const MIN_WIDTH: f32 = 440.0;

/// Below this width the header and the tap bar take two rows.
const NARROW: f32 = 430.0;
/// Lines that are always in view.
const MIN_ROWS: f32 = 4.0;
const NUMBER_W: f32 = 40.0;
const TIME_W: f32 = 82.0;

/// Everything the editor's buttons and keys can ask for. "The line" is the selected one.
#[derive(Clone, Debug, PartialEq)]
pub enum LyricEditorAction {
    /// Edit the playing track's lyrics, or ask for text when it has none.
    Open,
    Close,
    Save,
    /// The line starts now; on to the next one. Starts playback while paused.
    Tap,
    Select(usize),
    /// Up / down by this many lines.
    MoveSelection(i32),
    /// Move the line's start (ms).
    Nudge(i64),
    ClearTime,
    PlayLine,
    /// Back one line, with playback a little before it.
    RedoPrevious,
    StartEdit,
    SetText { index: usize, text: String },
    EndEdit,
    InsertAbove,
    InsertBelow,
    DeleteLine,
    SortByTime,
    Undo,
    Redo,
    /// Load the edited track again after another one was played.
    ReturnToTrack,
}

pub struct LyricEditorProps<'a> {
    /// Title of the edited track.
    pub title: &'a str,
    pub lines: &'a [Arc<EditLine>],
    /// For each line, whether it starts before the timed line above it.
    pub late: &'a [bool],
    pub late_count: usize,
    /// Lines with text but no time.
    pub untimed: usize,
    /// Dominant language of the lyrics (font of ambiguous lines).
    pub context: TextLang,
    pub selected: Option<usize>,
    /// Line that is heard now.
    pub sounding: Option<usize>,
    pub playing: bool,
    pub position_ms: u64,
    /// Another track (or none) is loaded: nothing can be stamped.
    pub away: bool,
    pub dirty: bool,
    pub can_undo: bool,
    pub can_redo: bool,
    /// A line / character shift is set for the track; it is not part of the edited text.
    pub shifted: bool,
    pub tr: Tr,
}

/// A line whose text is being edited.
#[derive(Debug)]
pub struct EditingLine {
    /// `EditLine::id`.
    pub id: u64,
    pub text: String,
    opened: bool,
}

impl EditingLine {
    pub fn new(line: &EditLine) -> Self {
        Self { id: line.id(), text: line.text().to_owned(), opened: false }
    }
}

#[derive(Debug, Default)]
pub struct LyricEditorViewState {
    pub editing: Option<EditingLine>,
    /// Scroll the selected line into view.
    pub reveal: bool,
    /// Last frame's scroll offset, list height and height of what is below the list.
    offset: f32,
    list_h: f32,
    footer_h: Option<f32>,
}

impl LyricEditorViewState {
    /// Starts with the selected line in view.
    pub fn new() -> Self {
        Self { reveal: true, ..Default::default() }
    }
}

pub fn lyric_editor(ui: &mut Ui, props: &LyricEditorProps<'_>, state: &mut LyricEditorViewState) -> Vec<UiAction> {
    let mut out = Vec::new();
    // Scrolls as a whole where the list would get too low (small window, several notices).
    let page_h = ui.available_height();
    egui::ScrollArea::vertical().id_salt("lyric_editor_page").auto_shrink(false).show(ui, |ui| page(ui, page_h, props, state, &mut out));
    out.into_iter().map(UiAction::LyricEditor).collect()
}

fn page(ui: &mut Ui, page_h: f32, props: &LyricEditorProps<'_>, state: &mut LyricEditorViewState, out: &mut Vec<LyricEditorAction>) {
    let bottom = ui.cursor().top() + page_h;
    ui.spacing_mut().item_spacing = vec2(4.0, 6.0);
    header(ui, props, out);
    notices(ui, props, out);
    tap_bar(ui, props, out);
    ui.add_space(2.0);

    let list_h = (bottom - ui.cursor().top() - state.footer_h.unwrap_or(90.0) - 6.0).max(ROW_HEIGHT * MIN_ROWS);
    let list = Rect::from_min_size(ui.cursor().min, vec2(ui.available_width(), list_h));
    let mut list_ui = ui.new_child(UiBuilder::new().max_rect(list).id_salt("lyric_editor_list"));
    line_list(&mut list_ui, props, state, out);
    ui.allocate_rect(list, Sense::hover());

    let footer = ui
        .vertical(|ui| {
            tools(ui, props, out);
            // (rows as tall as their text)
            ui.spacing_mut().interact_size.y = 0.0;
            key_list(ui, props.tr);
        })
        .response
        .rect
        .height();
    if state.footer_h.is_none_or(|h| (h - footer).abs() > 0.5) {
        state.footer_h = Some(footer);
        ui.ctx().request_repaint();
    }
}

fn header(ui: &mut Ui, props: &LyricEditorProps<'_>, out: &mut Vec<LyricEditorAction>) {
    let narrow = ui.available_width() < NARROW;
    if narrow {
        title(ui, props);
    }
    let height = if narrow { 32.0 } else { 44.0 };
    ui.allocate_ui_with_layout(vec2(ui.available_width(), height), Layout::right_to_left(Align::Center), |ui| {
        let tr = props.tr;
        if button(ui, ButtonKind::Ghost, None, tr.t("dialog.close")).clicked() {
            out.push(LyricEditorAction::Close);
        }
        let save = ui.add_enabled_ui(props.dirty, |ui| button(ui, ButtonKind::Primary, Some(Icon::Save), tr.t("lyric_edit.save"))).inner;
        if save.clicked() {
            out.push(LyricEditorAction::Save);
        }
        ui.add_space(4.0);
        let style = |enabled| IconButtonStyle { enabled, ..Default::default() };
        if icon_button_ex(ui, Icon::Redo, 16.0, style(props.can_redo), &platform_keys(tr.t("lyric_edit.redo"))).clicked() {
            out.push(LyricEditorAction::Redo);
        }
        if icon_button_ex(ui, Icon::Undo, 16.0, style(props.can_undo), &platform_keys(tr.t("lyric_edit.undo"))).clicked() {
            out.push(LyricEditorAction::Undo);
        }
        if !narrow {
            ui.with_layout(Layout::top_down(Align::Min), |ui| title(ui, props));
        }
    });
}

fn title(ui: &mut Ui, props: &LyricEditorProps<'_>) {
    let (tr, pal) = (props.tr, theme::palette(ui));
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        ui.add(egui::Label::new(theme::title(ui, tr.t("lyric_edit.title")).color(pal.text)).truncate());
        let mut sub = LayoutJob::default();
        if props.dirty {
            text::append(&mut sub, tr.t("lyric_edit.unsaved"), theme::size::CAPTION, false, pal.warning);
            text::append(&mut sub, "  ", theme::size::CAPTION, false, pal.text_muted);
        }
        text::append(&mut sub, props.title, theme::size::CAPTION, false, pal.text_muted);
        ui.add(egui::Label::new(sub).truncate());
    });
}

/// Another track is playing, lines out of order, a text shift that is left out.
fn notices(ui: &mut Ui, props: &LyricEditorProps<'_>, out: &mut Vec<LyricEditorAction>) {
    let tr = props.tr;
    if props.away && notice(ui, tr.t("lyric_edit.away"), Some(tr.t("lyric_edit.return"))) {
        out.push(LyricEditorAction::ReturnToTrack);
    }
    if props.late_count > 0 && notice(ui, &tr.f("lyric_edit.late_notice", &[&format_count(props.late_count)]), Some(tr.t("lyric_edit.sort"))) {
        out.push(LyricEditorAction::SortByTime);
    }
    if props.shifted {
        notice(ui, tr.t("lyric_edit.shift_notice"), None);
    }
}

/// A warning strip; returns whether its button was clicked.
fn notice(ui: &mut Ui, message: &str, action: Option<&str>) -> bool {
    let pal = theme::palette(ui);
    let mut clicked = false;
    egui::Frame::new().fill(theme::with_alpha(pal.warning, 0.12)).corner_radius(radius::MD).inner_margin(egui::Margin::symmetric(10, 4)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let label = |ui: &mut Ui| {
            ui.horizontal(|ui| {
                ui.set_min_height(24.0);
                let (r, _) = ui.allocate_exact_size(Vec2::splat(15.0), Sense::hover());
                paint_icon(ui.painter(), r, Icon::Warning, pal.warning);
                ui.add(egui::Label::new(egui::RichText::new(message).size(12.5).color(pal.text)).wrap());
            });
        };
        match action {
            Some(action) => {
                // The button beside the text, or below it when the text would get too narrow.
                let action_w = ui.painter().layout_no_wrap(action.to_owned(), FontId::proportional(theme::size::BODY), Color32::PLACEHOLDER).size().x + 28.0;
                if ui.available_width() - action_w >= 240.0 {
                    ui.allocate_ui_with_layout(vec2(ui.available_width(), 32.0), Layout::right_to_left(Align::Center), |ui| {
                        clicked = button(ui, ButtonKind::Secondary, None, action).clicked();
                        ui.add_space(4.0);
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            let (r, _) = ui.allocate_exact_size(Vec2::splat(15.0), Sense::hover());
                            paint_icon(ui.painter(), r, Icon::Warning, pal.warning);
                            ui.add(egui::Label::new(egui::RichText::new(message).size(12.5).color(pal.text)).wrap());
                        });
                    });
                } else {
                    label(ui);
                    clicked = button(ui, ButtonKind::Secondary, None, action).clicked();
                }
            }
            None => label(ui),
        }
    });
    clicked
}

fn tap_bar(ui: &mut Ui, props: &LyricEditorProps<'_>, out: &mut Vec<LyricEditorAction>) {
    if ui.available_width() < NARROW {
        tap_button(ui, props, out);
        ui.horizontal(|ui| tap_status(ui, props));
    } else {
        ui.horizontal(|ui| {
            tap_button(ui, props, out);
            ui.add_space(6.0);
            tap_status(ui, props);
        });
    }
}

fn tap_button(ui: &mut Ui, props: &LyricEditorProps<'_>, out: &mut Vec<LyricEditorAction>) {
    let tr = props.tr;
    let (icon, label) = if props.playing { (Icon::ArrowDownToLine, "lyric_edit.tap") } else { (Icon::Play, "lyric_edit.tap_play") };
    let ready = !props.away && (props.selected.is_some() || !props.playing);
    let tap = ui.add_enabled_ui(ready, |ui| button_sized(ui, ButtonKind::Primary, Some(icon), tr.t(label), 210.0)).inner;
    tap.widget_info(|| WidgetInfo::labeled(WidgetType::Button, ready, tr.t(label)));
    // It counts when the mouse button goes down, like the key: the release comes about 0.1 s
    // later. A click without the mouse (Enter, screen reader) has no release.
    let (pressed, released) = ui.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_released()));
    let down = pressed && tap.is_pointer_button_down_on();
    let click = tap.clicked() && (pressed || !released);
    if down || click {
        out.push(LyricEditorAction::Tap);
    }
    tap.on_hover_text(tr.t("lyric_edit.tap_hint"));
}

fn tap_status(ui: &mut Ui, props: &LyricEditorProps<'_>) {
    let (tr, pal) = (props.tr, theme::palette(ui));
    ui.spacing_mut().item_spacing.x = 10.0;
    let position = if props.away { "--:--.--".to_owned() } else { format_lyric_time(props.position_ms / 10 * 10) };
    ui.label(egui::RichText::new(position).monospace().size(15.0).color(pal.text));
    let (status, color) = if props.untimed > 0 {
        (tr.f("lyric_edit.remaining", &[&format_count(props.untimed)]), pal.text_muted)
    } else if props.lines.is_empty() {
        (String::new(), pal.text_muted)
    } else {
        (tr.t("lyric_edit.all_timed").to_owned(), pal.success)
    };
    ui.label(egui::RichText::new(status).size(12.5).color(color));
}

fn line_list(ui: &mut Ui, props: &LyricEditorProps<'_>, state: &mut LyricEditorViewState, out: &mut Vec<LyricEditorAction>) {
    let pal = theme::palette(ui);
    let rect = ui.max_rect();
    ui.painter().rect(rect, radius::MD, pal.input_bg, Stroke::new(1.0, pal.border), egui::StrokeKind::Inside);
    if props.lines.is_empty() {
        let font = FontId::proportional(theme::size::BODY);
        ui.painter().text(rect.center(), Align2::CENTER_CENTER, props.tr.t("lyric_edit.empty"), font, pal.text_muted);
        state.editing = None;
        return;
    }
    let mut inner = ui.new_child(UiBuilder::new().max_rect(rect.shrink(4.0)));
    let ui = &mut inner;
    ui.spacing_mut().item_spacing.y = 0.0;
    let mut area = egui::ScrollArea::vertical().id_salt("lyric_editor_rows").auto_shrink(false);
    // Also when the window became smaller.
    let resized = state.list_h > 0.0 && (state.list_h - ui.available_height()).abs() > 1.0;
    if resized {
        state.list_h = ui.available_height();
    }
    if std::mem::take(&mut state.reveal) || resized {
        if let Some(row) = props.selected {
            // Two lines of context stay visible on either side.
            let view_h = if state.list_h > 0.0 { state.list_h } else { rect.height() };
            let top = row as f32 * ROW_HEIGHT;
            let margin = (ROW_HEIGHT * 2.0).min(view_h * 0.3);
            if top < state.offset + margin || top + ROW_HEIGHT > state.offset + view_h - margin {
                let max = (props.lines.len() as f32 * ROW_HEIGHT - view_h).max(0.0);
                area = area.vertical_scroll_offset((top - view_h * 0.4).clamp(0.0, max));
            }
        }
    }
    let mut editing_drawn = false;
    let shown = area.show_rows(ui, ROW_HEIGHT, props.lines.len(), |ui, rows| {
        for i in rows {
            editing_drawn |= line_row(ui, props, i, &mut state.editing, out);
        }
    });
    state.offset = shown.state.offset.y;
    state.list_h = shown.inner_rect.height();
    if state.editing.is_some() && !editing_drawn {
        // Scrolled away: the field lost the focus without telling.
        out.push(LyricEditorAction::EndEdit);
    }
}

/// Returns whether the row holds the text field.
fn line_row(ui: &mut Ui, props: &LyricEditorProps<'_>, i: usize, editing: &mut Option<EditingLine>, out: &mut Vec<LyricEditorAction>) -> bool {
    let (tr, pal) = (props.tr, theme::palette(ui));
    let line = &props.lines[i];
    let selected = props.selected == Some(i);
    let late = props.late.get(i).copied().unwrap_or(false);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), Sense::hover());
    let mut resp = ui.interact(rect, ui.id().with(("line", line.id())), Sense::click());
    let time = line.time_ms().map(format_lyric_time);
    resp.widget_info(|| {
        let time = time.as_deref().unwrap_or("--:--.--");
        WidgetInfo::selected(WidgetType::SelectableLabel, true, selected, format!("{} {time} {}", i + 1, line.text()))
    });

    let painter = ui.painter_at(rect);
    let body = rect.shrink2(vec2(2.0, 1.0));
    if selected {
        painter.rect(body, radius::SM, pal.selected, Stroke::new(1.0, theme::with_alpha(pal.accent, 0.6)), egui::StrokeKind::Inside);
    } else if resp.hovered() {
        painter.rect_filled(body, radius::SM, pal.hover);
    }
    let sounding = props.sounding == Some(i);
    if sounding {
        painter.rect_filled(Rect::from_min_size(body.min + vec2(3.0, 7.0), vec2(3.0, body.height() - 14.0)), 1.5, pal.accent);
    }
    let y = rect.center().y;
    let number = FontId::proportional(11.5);
    painter.text(pos2(rect.left() + NUMBER_W, y), Align2::RIGHT_CENTER, i + 1, number, if sounding { pal.accent_fg } else { pal.text_faint });
    let time_color = if late { pal.warning } else if time.is_some() { pal.text } else { pal.text_faint };
    let time_x = rect.left() + NUMBER_W + 12.0;
    painter.text(pos2(time_x, y), Align2::LEFT_CENTER, time.as_deref().unwrap_or("--:--.--"), FontId::monospace(13.0), time_color);

    let mut right = rect.right() - 12.0;
    for (icon, color) in [late.then_some((Icon::Warning, pal.warning)), line.has_word_timing().then_some((Icon::Waveform, pal.text_faint))].into_iter().flatten() {
        paint_icon(&painter, Rect::from_center_size(pos2(right - 7.0, y), Vec2::splat(14.0)), icon, color);
        right -= 20.0;
    }
    if late {
        resp = resp.on_hover_text(tr.t("lyric_edit.late_hint"));
    } else if line.has_word_timing() {
        resp = resp.on_hover_text(tr.t("lyric_edit.words_hint"));
    }

    let text_rect = Rect::from_min_max(pos2(time_x + TIME_W, rect.top()), pos2(right.max(time_x + TIME_W + 20.0), rect.bottom()));
    if let Some(edit) = editing.as_mut().filter(|e| e.id == line.id()) {
        text_field(ui, text_rect, edit, i, out);
        return true;
    }
    let blank = line.is_blank();
    let shown = line_text(line.text());
    let font = FontId::new(14.0, text::family_in_context(&shown, props.context, false));
    let mut job = LayoutJob::simple_singleline(shown, font, if blank { pal.text_faint } else { pal.text });
    job.wrap = egui::text::TextWrapping::truncate_at_width(text_rect.width());
    let galley = painter.layout_job(job);
    painter.galley(pos2(text_rect.left(), y - galley.size().y / 2.0), galley, pal.text);

    if resp.double_clicked() {
        out.extend([LyricEditorAction::Select(i), LyricEditorAction::StartEdit]);
    } else if resp.clicked() || resp.secondary_clicked() {
        out.push(LyricEditorAction::Select(i));
    }
    resp.context_menu(|ui| {
        let timed = line.time_ms().is_some();
        for (key, enabled, action) in [
            ("lyric_edit.play_line", timed && !props.away, LyricEditorAction::PlayLine),
            ("lyric_edit.edit_text", true, LyricEditorAction::StartEdit),
            ("lyric_edit.clear_time", timed, LyricEditorAction::ClearTime),
            ("lyric_edit.insert_above", true, LyricEditorAction::InsertAbove),
            ("lyric_edit.insert_below", true, LyricEditorAction::InsertBelow),
            ("lyric_edit.delete_line", true, LyricEditorAction::DeleteLine),
        ] {
            if ui.add_enabled(enabled, egui::Button::new(tr.t(key))).clicked() {
                out.extend([LyricEditorAction::Select(i), action]);
                ui.close();
            }
        }
    });
    false
}

fn text_field(ui: &mut Ui, rect: Rect, edit: &mut EditingLine, index: usize, out: &mut Vec<LyricEditorAction>) {
    let pal = theme::palette(ui);
    let id = egui::Id::new(("lyric_editor_text", edit.id));
    let field = Rect::from_min_max(pos2(rect.left() - 8.0, rect.top() + 3.0), pos2(rect.right(), rect.bottom() - 3.0));
    let mut child = ui.new_child(UiBuilder::new().max_rect(field));
    let font = text::font_id(&edit.text, 14.0, false);
    let resp = child.add(
        egui::TextEdit::singleline(&mut edit.text)
            .id(id)
            .font(font)
            .desired_width(f32::INFINITY)
            .min_size(vec2(0.0, field.height()))
            .vertical_align(Align::Center)
            .margin(egui::Margin::symmetric(8, 2)),
    );
    if resp.changed() {
        out.push(LyricEditorAction::SetText { index, text: edit.text.clone() });
    }
    if !std::mem::replace(&mut edit.opened, true) {
        resp.request_focus();
        let mut state = egui::TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
        state.cursor.set_char_range(Some(CCursorRange::one(CCursor::new(edit.text.chars().count()))));
        state.store(ui.ctx(), id);
    } else if !resp.has_focus() {
        out.push(LyricEditorAction::EndEdit);
    }
    if resp.has_focus() {
        ui.painter().rect_stroke(resp.rect, radius::MD, Stroke::new(1.5, pal.accent), egui::StrokeKind::Inside);
    }
}

/// Tools for the selected line; icons only where the labels do not fit in one row.
fn tools(ui: &mut Ui, props: &LyricEditorProps<'_>, out: &mut Vec<LyricEditorAction>) {
    let tr = props.tr;
    let line = props.selected.and_then(|i| props.lines.get(i));
    let timed = line.is_some_and(|l| l.time_ms().is_some());
    let items = [
        (Icon::Play, "lyric_edit.play_line", timed && !props.away, LyricEditorAction::PlayLine),
        (Icon::Previous, "lyric_edit.redo_previous", !props.lines.is_empty() && props.selected != Some(0), LyricEditorAction::RedoPrevious),
        (Icon::Close, "lyric_edit.clear_time", timed, LyricEditorAction::ClearTime),
        (Icon::Edit, "lyric_edit.edit_text", line.is_some(), LyricEditorAction::StartEdit),
        (Icon::Plus, "lyric_edit.insert_below", true, LyricEditorAction::InsertBelow),
        (Icon::Trash, "lyric_edit.delete_line", line.is_some(), LyricEditorAction::DeleteLine),
    ];
    let font = FontId::proportional(theme::size::BODY);
    let label_w = |t: &str| ui.painter().layout_no_wrap(t.to_owned(), font.clone(), Color32::PLACEHOLDER).size().x + 28.0 + 4.0;
    let labels = items.iter().map(|i| label_w(tr.t(i.1))).sum::<f32>() + 4.0 * 66.0 + 16.0 <= ui.available_width();
    ui.horizontal_wrapped(|ui| {
        for (label, ms) in [("−100", -100), ("−10", -10), ("+10", 10), ("+100", 100)] {
            let b = ui.add_enabled_ui(timed, |ui| button(ui, ButtonKind::Secondary, None, label)).inner;
            if b.on_hover_text(tr.t("lyric_edit.nudge_hint")).clicked() {
                out.push(LyricEditorAction::Nudge(ms));
            }
        }
        ui.add_space(4.0);
        for (icon, key, enabled, action) in items {
            let clicked = if labels {
                ui.add_enabled_ui(enabled, |ui| button(ui, ButtonKind::Ghost, None, tr.t(key))).inner.clicked()
            } else {
                icon_button_ex(ui, icon, 15.0, IconButtonStyle { enabled, ..Default::default() }, tr.t(key)).clicked()
            };
            if clicked {
                out.push(action);
            }
        }
    });
}

fn key_list(ui: &mut Ui, tr: Tr) {
    let pal = theme::palette(ui);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(14.0, 2.0);
        for (keys, desc) in LYRIC_EDITOR_SHORTCUTS {
            let mut job = LayoutJob::default();
            text::append(&mut job, &platform_keys(keys), theme::size::CAPTION, false, pal.text);
            text::append(&mut job, "  ", theme::size::CAPTION, false, pal.text);
            text::append(&mut job, tr.t(desc), theme::size::CAPTION, false, pal.text_muted);
            ui.add(egui::Label::new(job).extend());
        }
    });
}
