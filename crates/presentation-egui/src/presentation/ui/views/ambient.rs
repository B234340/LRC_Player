//! Always-on display: a black full-screen page with a large clock, the current lyric line and
//! the playing track, for a screen that stays on. Drawn by the app itself (`app/ambient.rs`)
//! and by the screen saver.
//!
//! Against burn-in everything is dimmed (`brightness`) and moves a little every minute
//! ([`burn_in_shift`]). The pointer and the controls show only for a moment after the mouse
//! moved.
//!
//! The view is pure: it fills `ui.max_rect()` and returns [`AmbientAction`]s.

use eframe::egui::{self, pos2, vec2, Align2, Color32, CursorIcon, FontId, Rect, Sense, Ui, UiBuilder, Vec2};

use crate::presentation::local_time::LocalTime;
use crate::presentation::ui::{
    format::format_duration_opt,
    i18n::{Lang, Tr},
    icons::{icon_button_ex, Icon, IconButtonStyle},
    text,
    theme::{self, Accent},
    views::{
        desktop_lyrics::{layout, layout_current, DesktopLyricsContent},
        lyrics_view::{line_text, paint_karaoke},
    },
    widgets::{paint_artwork, Tex},
};

pub struct AmbientProps<'a> {
    /// The clock (`None`: not shown).
    pub clock: Option<LocalTime>,
    /// Any count that goes up every minute (moves the picture).
    pub minute: u64,
    pub has_track: bool,
    pub title: &'a str,
    pub artist: &'a str,
    pub artwork: Option<Tex>,
    /// Placeholder artwork seed (album name).
    pub seed: &'a str,
    /// `None`: the lyrics are switched off.
    pub lyrics: Option<DesktopLyricsContent<'a>>,
    pub playing: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    /// `0..=1`, how bright everything is drawn.
    pub brightness: f32,
    pub accent: Accent,
    /// Buttons after a mouse move (off in the screen saver, which ends then).
    pub interactive: bool,
    /// Short notice in the corner (the volume after a key press).
    pub notice: Option<&'a str>,
    pub tr: Tr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmbientAction {
    Exit,
    Previous,
    PlayPause,
    Next,
}

#[derive(Debug, Default, Clone)]
pub struct AmbientViewState {
    pointer: Option<egui::Pos2>,
    /// The controls stay until then (egui time).
    controls_until: Option<f64>,
    line_key: Option<u64>,
    line_since: f64,
}

impl AmbientViewState {
    /// Keeps the controls up (screenshots).
    #[cfg(test)]
    pub(crate) fn hold_controls(&mut self) {
        self.controls_until = Some(f64::MAX / 4.0);
    }
}

/// How long the controls stay after the pointer moved.
const CONTROLS_S: f64 = 3.0;
/// Fade-in time of a new line.
const LINE_FADE_S: f64 = 0.25;
/// Farthest the picture moves from its place, in units of the layout.
const SHIFT_MAX: Vec2 = Vec2::new(26.0, 18.0);

const TEXT: Color32 = Color32::from_gray(235);
const MUTED: Color32 = Color32::from_gray(150);
const FAINT: Color32 = Color32::from_gray(60);

/// Offset of the whole picture at a minute, each axis within `-1..=1`. The two periods have no
/// common multiple, so the picture does not keep returning to the same places.
pub fn burn_in_shift(minute: u64) -> Vec2 {
    let m = (minute % 1_000_000) as f64;
    vec2((m * 0.61).sin() as f32, (m * 0.47 + 1.0).sin() as f32)
}

/// "12月23日（水）" / "Wednesday, December 23".
pub fn date_text(t: LocalTime, lang: Lang) -> String {
    const JA: [&str; 7] = ["日", "月", "火", "水", "木", "金", "土"];
    const EN: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    const MONTHS: [&str; 12] =
        ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    let weekday = t.weekday as usize % 7;
    match lang {
        Lang::Ja => format!("{}月{}日（{}）", t.month, t.day, JA[weekday]),
        Lang::En => format!("{}, {} {}", EN[weekday], MONTHS[(t.month.max(1) as usize - 1) % 12], t.day),
    }
}

/// Size unit for a screen: 1 at 1280×800 (upright: 860 wide), so a large screen gets large text.
fn unit(full: Rect) -> f32 {
    let width = if full.width() < full.height() { 860.0 } else { 1280.0 };
    (full.width() / width).min(full.height() / 800.0).clamp(0.4, 4.0)
}

/// Draw the always-on display into `ui.max_rect()`.
pub fn ambient_view(ui: &mut Ui, props: &AmbientProps<'_>, state: &mut AmbientViewState) -> Vec<AmbientAction> {
    let mut actions = Vec::new();
    let full = ui.max_rect();
    let now = ui.input(|i| i.time);
    ui.painter().rect_filled(full, 0.0, Color32::BLACK);

    // ---- pointer ----
    let pointer = ui.input(|i| i.pointer.latest_pos());
    if state.controls_until.is_none() || pointer != state.pointer || ui.input(|i| i.pointer.any_down()) {
        // (also when it opens: they say how to leave)
        state.controls_until = Some(now + CONTROLS_S);
        state.pointer = pointer;
    }
    let left = state.controls_until.unwrap_or(now) - now;
    let show_controls = props.interactive && left > 0.0;
    if show_controls {
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(left.min(CONTROLS_S) + 0.01));
    } else {
        ui.ctx().set_cursor_icon(CursorIcon::None);
    }
    if props.interactive && ui.interact(full, ui.id().with("ambient_bg"), Sense::click()).double_clicked() {
        actions.push(AmbientAction::Exit);
    }

    let u = unit(full);
    let shift = burn_in_shift(props.minute) * SHIFT_MAX * u;
    let area = full.translate(shift);
    let mut content = ui.new_child(UiBuilder::new().max_rect(area));
    content.set_clip_rect(full);
    content.set_opacity(if props.brightness.is_finite() { props.brightness.clamp(0.1, 1.0) } else { 1.0 });
    let ui_c = &content;

    // ---- clock ----
    let y = |share: f32| area.top() + area.height() * share;
    let lyrics = props.lyrics.filter(|_| props.has_track);
    let has_lines = matches!(lyrics, Some(DesktopLyricsContent::Lyrics { .. }));
    if let Some(t) = props.clock {
        let time = format!("{}:{:02}", t.hour, t.minute);
        let center = if props.has_track { 0.21 } else { 0.44 };
        let r = ui_c.painter().text(pos2(area.center().x, y(center)), Align2::CENTER_CENTER, time, FontId::proportional(136.0 * u), TEXT);
        let date = date_text(t, props.tr.lang);
        let font = text::font_id(&date, 22.0 * u, false);
        ui_c.painter().text(pos2(area.center().x, r.bottom() + 2.0 * u), Align2::CENTER_TOP, date, font, MUTED);
    }

    // ---- lyrics ----
    if let Some(DesktopLyricsContent::Lyrics { current, next, line_key, lang, .. }) = lyrics {
        if state.line_key != Some(line_key) {
            state.line_since = if state.line_key.is_some() { now } else { now - LINE_FADE_S };
            state.line_key = Some(line_key);
        }
        let fade = (((now - state.line_since) / LINE_FADE_S) as f32).clamp(0.0, 1.0);
        if fade < 1.0 {
            ui.ctx().request_repaint();
        }
        let wrap = area.width() - 120.0 * u;
        let line = current.map_or_else(|| "♪".to_owned(), |l| line_text(l.text));
        let galley = layout_current(ui_c, &line, lang, 46.0 * u, wrap);
        // The block hangs from its first line, so a wrapped line does not push it up.
        let top = pos2(area.center().x, y(0.50));
        let next_top = top.y + galley.size().y + 14.0 * u;
        match current {
            Some(l) if l.karaoke => paint_karaoke(ui_c.painter(), top, &galley, l.highlighted_chars, MUTED, props.accent.color(true), fade),
            Some(_) => {
                ui_c.painter().galley(top, galley, theme::with_alpha(TEXT, fade));
            }
            None => {
                ui_c.painter().galley(top, galley, theme::with_alpha(MUTED, fade));
            }
        }
        if let Some(next) = next.filter(|n| !n.trim().is_empty()) {
            let family = text::family_in_context(next, lang, false);
            let galley = layout(ui_c, next, FontId::new(26.0 * u, family), wrap, 1);
            ui_c.painter().galley(pos2(area.center().x, next_top), galley, theme::with_alpha(MUTED, 0.75));
        }
    }

    // ---- track ----
    if props.has_track {
        if has_lines {
            track_row(ui_c, props, area, u);
        } else {
            track_large(ui_c, props, area, u);
        }
    }

    if let Some(notice) = props.notice {
        let font = text::font_id(notice, 18.0 * u.max(0.7), true);
        ui_c.painter().text(area.right_top() + vec2(-48.0, 40.0) * u, Align2::RIGHT_TOP, notice, font, TEXT);
    }

    // ---- controls (not dimmed: they are there for a moment) ----
    let t = ui.ctx().animate_bool_with_time(ui.id().with("ambient_controls"), show_controls, 0.2);
    if t > 0.0 {
        controls(ui, props, full, t, &mut actions);
    }
    actions
}

/// Small cover with title, artist and progress at the bottom, below the lyrics.
fn track_row(ui: &Ui, props: &AmbientProps<'_>, area: Rect, u: f32) {
    let (side, gap, text_w) = (84.0 * u, 20.0 * u, (380.0 * u).min(area.width() * 0.6));
    let left = area.center().x - (side + gap + text_w) / 2.0;
    let art = Rect::from_min_size(pos2(left, area.bottom() - 172.0 * u), Vec2::splat(side));
    paint_artwork(ui, art, props.artwork, (8.0 * u) as u8, props.seed);
    let x = art.right() + gap;
    let galley = text::galley(ui, one_line(props.title), 20.0 * u, true, TEXT, f32::INFINITY);
    let clip = Rect::from_min_size(pos2(x, art.top()), vec2(text_w, side)).intersect(ui.clip_rect());
    let painter = ui.painter().with_clip_rect(clip);
    painter.galley(pos2(x, art.top() + 4.0 * u), galley, TEXT);
    let galley = text::galley(ui, one_line(props.artist), 15.0 * u, false, MUTED, f32::INFINITY);
    painter.galley(pos2(x, art.top() + 33.0 * u), galley, MUTED);
    progress(ui, props, Rect::from_min_size(pos2(x, art.bottom() - 10.0 * u), vec2(text_w, 3.0 * u)));
}

/// Without lyrics the cover takes their place.
fn track_large(ui: &Ui, props: &AmbientProps<'_>, area: Rect, u: f32) {
    let side = 220.0 * u;
    let center = area.center().x;
    let art = Rect::from_min_size(pos2(center - side / 2.0, area.top() + area.height() * 0.43), Vec2::splat(side));
    paint_artwork(ui, art, props.artwork, (12.0 * u) as u8, props.seed);
    let wrap = area.width() - 120.0 * u;
    let title = layout(ui, props.title, text::font_id(props.title, 28.0 * u, true), wrap, 1);
    let artist_y = art.bottom() + 24.0 * u + title.size().y;
    ui.painter().galley(pos2(center, art.bottom() + 18.0 * u), title, TEXT);
    let artist = layout(ui, props.artist, text::font_id(props.artist, 18.0 * u, false), wrap, 1);
    ui.painter().galley(pos2(center, artist_y), artist, MUTED);
    let w = (380.0 * u).min(area.width() * 0.6);
    progress(ui, props, Rect::from_min_size(pos2(center - w / 2.0, artist_y + 38.0 * u), vec2(w, 3.0 * u)));
}

fn one_line(s: &str) -> String {
    s.split(['\r', '\n']).next().unwrap_or_default().to_owned()
}

fn progress(ui: &Ui, props: &AmbientProps<'_>, bar: Rect) {
    if props.duration_ms == 0 {
        return;
    }
    let share = (props.position_ms as f32 / props.duration_ms as f32).clamp(0.0, 1.0);
    ui.painter().rect_filled(bar, bar.height() / 2.0, FAINT);
    let done = Rect::from_min_size(bar.min, vec2(bar.width() * share, bar.height()));
    ui.painter().rect_filled(done, bar.height() / 2.0, if props.playing { TEXT } else { MUTED });
}

fn controls(ui: &mut Ui, props: &AmbientProps<'_>, full: Rect, t: f32, actions: &mut Vec<AmbientAction>) {
    let tr = props.tr;
    let size = vec2(if props.has_track { 420.0 } else { 220.0 }, 48.0).min(full.size());
    let pill = Rect::from_center_size(pos2(full.center().x, full.bottom() - 40.0), size);
    let mut bar = ui.new_child(UiBuilder::new().max_rect(pill.shrink2(vec2(14.0, 6.0))).layout(egui::Layout::left_to_right(egui::Align::Center)));
    bar.set_opacity(t);
    bar.painter().rect_filled(pill, 24.0, Color32::from_gray(28));
    bar.spacing_mut().item_spacing.x = 4.0;
    let style = IconButtonStyle { color: Some(TEXT), hover_fill: Some(Color32::from_white_alpha(28)), ..Default::default() };
    if props.has_track {
        let play = if props.playing { (Icon::Pause, tr.t("transport.pause")) } else { (Icon::Play, tr.t("transport.play")) };
        for (icon, tip, action) in [
            (Icon::Previous, tr.t("transport.previous"), AmbientAction::Previous),
            (play.0, play.1, AmbientAction::PlayPause),
            (Icon::Next, tr.t("transport.next"), AmbientAction::Next),
        ] {
            if icon_button_ex(&mut bar, icon, 16.0, style, tip).clicked() {
                actions.push(action);
            }
        }
        bar.add_space(8.0);
        let time = format!("{} / {}", format_duration_opt(Some(props.position_ms)), format_duration_opt((props.duration_ms > 0).then_some(props.duration_ms)));
        bar.label(egui::RichText::new(time).size(12.5).color(MUTED));
    }
    bar.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        if icon_button_ex(ui, Icon::Close, 15.0, style, tr.t("ambient.exit")).clicked() {
            actions.push(AmbientAction::Exit);
        }
        ui.label(text::rich(tr.t("ambient.exit_hint"), 12.5, false).color(MUTED));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_picture_keeps_moving_and_stays_near_its_place() {
        for m in 0..5_000u64 {
            let a = burn_in_shift(m);
            assert!(a.x.abs() <= 1.0 && a.y.abs() <= 1.0);
            let moved = (1..=3).map(|n| (burn_in_shift(m + n) - a).length()).fold(0.0, f32::max);
            assert!(moved > 0.3, "from minute {m} it stays in place");
        }
        // Over an evening every quarter of the range is used.
        for quarter in 0..4 {
            let (lo, hi) = (-1.0 + quarter as f32 * 0.5, -0.5 + quarter as f32 * 0.5);
            assert!((0..240).any(|m| (lo..=hi).contains(&burn_in_shift(m).x)) && (0..240).any(|m| (lo..=hi).contains(&burn_in_shift(m).y)));
        }
    }

    #[test]
    fn dates_in_both_languages() {
        let t = LocalTime { year: 2026, month: 12, day: 23, weekday: 3, hour: 9, minute: 5, second: 0 };
        assert_eq!(date_text(t, Lang::Ja), "12月23日（水）");
        assert_eq!(date_text(t, Lang::En), "Wednesday, December 23");
    }
}
