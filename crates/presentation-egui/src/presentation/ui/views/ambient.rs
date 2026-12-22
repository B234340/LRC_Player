//! Always-on display: a full-screen picture for a screen that stays on, in the look of the Now
//! Playing page (cover, title and progress on the left, the lyrics beside it, the blurred cover
//! behind) with a clock. Drawn by the app itself (`app/ambient.rs`) and by the screen saver.
//!
//! Against burn-in the text is a warm, softened white, everything is dimmed (`brightness`) and drifts slowly
//! ([`burn_in_shift`]), cover and lyrics change sides with every track, and the background can
//! be black. The pointer and the controls show only for
//! a moment after the mouse moved.
//!
//! The view is pure: it fills `ui.max_rect()` and returns [`AmbientAction`]s.

use eframe::egui::{self, pos2, vec2, Align, Align2, Color32, CursorIcon, FontId, Rect, Sense, Ui, UiBuilder, Vec2};

use crate::presentation::local_time::LocalTime;
use crate::presentation::ui::{
    format::format_duration_opt,
    i18n::{Lang, Tr},
    icons::{icon_button_ex, Icon, IconButtonStyle},
    text, theme,
    views::{
        desktop_lyrics::layout,
        lyrics_view::{lyrics_view, LyricLine, LyricPosition, LyricsProps, LyricsViewState},
        now_playing::paint_backdrop,
    },
    widgets::{artwork::paint_shadow, paint_artwork, Tex},
};

pub struct AmbientProps<'a> {
    /// The clock (`None`: not shown).
    pub clock: Option<LocalTime>,
    /// Time in minutes from any start (moves the picture).
    pub minutes: f64,
    pub has_track: bool,
    /// Goes up with every track: cover and lyrics change sides.
    pub track_no: u64,
    pub title: &'a str,
    pub artist: &'a str,
    pub album: &'a str,
    pub artwork: Option<Tex>,
    /// Blurred cover (`make_backdrop`) behind everything.
    pub backdrop: Option<Tex>,
    /// Black instead of the blurred cover.
    pub black: bool,
    /// Placeholder artwork seed (album name).
    pub seed: &'a str,
    /// `None`: there are none to show.
    pub lyrics: Option<AmbientLyrics<'a>>,
    pub playing: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    /// `0..=1`, how bright everything is drawn.
    pub brightness: f32,
    /// Buttons after a mouse move (off in the screen saver, which ends then).
    pub interactive: bool,
    /// Short notice in the corner (the volume after a key press).
    pub notice: Option<&'a str>,
    pub tr: Tr,
}

#[derive(Clone, Copy)]
pub struct AmbientLyrics<'a> {
    pub lines: &'a [LyricLine<'a>],
    /// Changes with the lyrics.
    pub revision: u64,
    pub position: Option<LyricPosition>,
    /// 1 = size made for the screen.
    pub scale: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmbientAction {
    Exit,
    Previous,
    PlayPause,
    Next,
}

#[derive(Debug, Default)]
pub struct AmbientViewState {
    pointer: Option<egui::Pos2>,
    /// The controls stay until then (egui time).
    controls_until: Option<f64>,
    lyrics: LyricsViewState,
    /// The track on screen, and since when (egui time).
    track: Option<(u64, f64)>,
    /// Side of the cover in the last frame (physical pixels).
    pub wanted_art_px: f32,
}

impl AmbientViewState {
    /// Keeps the controls up (screenshots).
    #[cfg(test)]
    pub(crate) fn hold_controls(&mut self) {
        self.controls_until = Some(f64::MAX / 4.0);
    }
}

/// Fade-in of the next track on the other side.
const TRACK_FADE_S: f64 = 0.8;
/// How long the controls stay after the pointer moved.
const CONTROLS_S: f64 = 3.0;
/// Farthest the picture moves from its place, in units of the layout.
const SHIFT_MAX: Vec2 = Vec2::new(26.0, 18.0);

const TEXT: Color32 = theme::WARM_WHITE;
// (translucent: they sit on the blurred cover)
const MUTED: Color32 = Color32::from_rgba_premultiplied(153, 143, 127, 170);
const FAINT: Color32 = Color32::from_rgba_premultiplied(45, 42, 37, 50);

/// Offset of the whole picture at a time, each axis within `-1..=1`. It drifts too slowly to be
/// noticed (at most 0.61 per minute). The two periods have no common multiple, so the picture
/// does not keep returning to the same places.
pub fn burn_in_shift(minutes: f64) -> Vec2 {
    let m = minutes.rem_euclid(1_000_000.0);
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

/// Margins (more than [`SHIFT_MAX`]), in units of the layout like everything here.
const MARGIN: Vec2 = Vec2::new(64.0, 40.0);
const COL_GAP: f32 = 56.0;
/// Widest lyrics column; beyond it the columns are centered as a group.
const COLUMN_MAX: f32 = 760.0;
/// Title, artist, album and progress under the cover, and the space above them.
const INFO_H: f32 = 142.0;
const INFO_GAP: f32 = 20.0;
/// Clock with the date above the lyrics.
const CLOCK_H: f32 = 144.0;
/// The same in the upright layout, date below.
const CLOCK_STACK_H: f32 = 206.0;
/// Left padding of the lines in the lyrics view, so the clock starts where they do.
const LYRICS_PAD: f32 = 20.0;

/// Where the parts go.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Places {
    art: Rect,
    info: Rect,
    clock: Option<Rect>,
    lyrics: Option<Rect>,
    /// Cover and lyrics side by side.
    wide: bool,
}

impl Places {
    /// Left and right exchanged.
    fn mirrored(self, width: f32) -> Self {
        let m = |r: Rect| Rect::from_min_max(pos2(width - r.right(), r.top()), pos2(width - r.left(), r.bottom()));
        Self { art: m(self.art), info: m(self.info), clock: self.clock.map(m), lyrics: self.lyrics.map(m), wide: self.wide }
    }
}

fn places(size: Vec2, clock: bool, lyrics: bool) -> Places {
    let inner = Rect::from_min_size(egui::Pos2::ZERO, size).shrink2(MARGIN);
    let block = |top: f32, center: f32, art: f32| {
        let art = Rect::from_min_size(pos2(center - art / 2.0, top), Vec2::splat(art));
        let w = art.width().max(320.0).min(inner.width());
        (art, Rect::from_min_size(pos2(center - w / 2.0, art.bottom() + INFO_GAP), vec2(w, INFO_H)))
    };
    let below = INFO_GAP + INFO_H;
    if size.x >= size.y && (clock || lyrics) {
        let art = (inner.height() - below).min(inner.width() * 0.47).max(80.0);
        let column = (inner.width() - art - COL_GAP).min(COLUMN_MAX);
        let left = inner.center().x - (art + COL_GAP + column) / 2.0;
        let (art, info) = block(inner.center().y - (art + below) / 2.0, left + art / 2.0, art);
        let column = Rect::from_min_max(pos2(art.right() + COL_GAP, inner.top()), pos2(art.right() + COL_GAP + column, inner.bottom()));
        let split = if clock && lyrics { column.top() + CLOCK_H } else { column.top() };
        return Places {
            art,
            info,
            clock: clock.then(|| if lyrics { Rect::from_min_max(column.min, pos2(column.right(), split)) } else { column }),
            lyrics: lyrics.then(|| Rect::from_min_max(pos2(column.left(), split), column.max)),
            wide: true,
        };
    }
    let top = inner.top() + if clock { CLOCK_STACK_H } else { 0.0 };
    let room = inner.bottom() - top;
    let art = if lyrics { (room * 0.36).min(inner.width() * 0.6) } else { (room - below).min(inner.width() * 0.8) }.max(80.0);
    let start = if lyrics { top } else { top + ((room - art - below) / 2.0).max(0.0) };
    let (art, info) = block(start, inner.center().x, art);
    Places {
        art,
        info,
        clock: clock.then(|| Rect::from_min_max(inner.min, pos2(inner.right(), top))),
        lyrics: lyrics.then(|| Rect::from_min_max(pos2(inner.left(), info.bottom() + INFO_GAP), inner.max)),
        wide: false,
    }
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
    // In whole pixels: everything moves together, and text stays sharp.
    let ppp = ui.ctx().pixels_per_point();
    let shift = (burn_in_shift(props.minutes) * SHIFT_MAX * u * ppp).round() / ppp;
    let area = full.translate(shift);
    let mut content = ui.new_child(UiBuilder::new().max_rect(area));
    content.set_clip_rect(full);
    content.set_opacity(if props.brightness.is_finite() { props.brightness.clamp(0.1, 1.0) } else { 1.0 });

    let place = |r: Rect| Rect::from_min_max(area.min + r.min.to_vec2() * u, area.min + r.max.to_vec2() * u);
    if props.has_track {
        if !props.black {
            // (not moved: it has no edges that could burn in)
            let mut behind = ui.new_child(UiBuilder::new().max_rect(full));
            behind.set_opacity(content.opacity());
            paint_backdrop(&behind, full, props.backdrop, props.seed, 0);
        }
        let lyrics = props.lyrics.filter(|l| !l.lines.is_empty());
        let mut p = places(full.size() / u, props.clock.is_some(), lyrics.is_some());
        if props.track_no % 2 == 1 {
            p = p.mirrored(full.width() / u);
        }
        let since = match state.track {
            Some((no, since)) if no == props.track_no => since,
            Some(_) => now,
            // (no fade when it opens)
            None => now - TRACK_FADE_S,
        };
        state.track = Some((props.track_no, since));
        let fade = ((now - since) / TRACK_FADE_S).clamp(0.0, 1.0) as f32;
        if fade < 1.0 {
            content.multiply_opacity(fade);
            ui.ctx().request_repaint();
        }
        let art = place(p.art);
        state.wanted_art_px = art.width() * ui.ctx().pixels_per_point();
        paint_shadow(content.painter(), art, (14.0 * u) as u8, (36.0 * u).min(120.0) as u8, 140);
        paint_artwork(&content, art, props.artwork, (14.0 * u) as u8, props.seed);
        track_info(&content, props, place(p.info), u);
        if let Some((t, r)) = props.clock.zip(p.clock) {
            clock(&content, t, props.tr.lang, place(r), u, p.wide, lyrics.is_some());
        }
        if let Some((l, r)) = lyrics.zip(p.lyrics) {
            let mut column = content.new_child(UiBuilder::new().max_rect(place(r)));
            let align = if p.wide { Align::Min } else { Align::Center };
            lyrics_view(&mut column, &LyricsProps::display_only(l.lines, l.revision, l.position, 34.0 * u * l.scale, align, props.tr), &mut state.lyrics);
        }
    } else if let Some(t) = props.clock {
        big_clock(&content, t, props.tr.lang, area.center(), 170.0 * u);
    }

    if let Some(notice) = props.notice {
        let font = text::font_id(notice, 18.0 * u.max(0.7), true);
        content.painter().text(area.right_top() + vec2(-48.0, 40.0) * u, Align2::RIGHT_TOP, notice, font, TEXT);
    }

    // ---- controls (not dimmed: they are there for a moment) ----
    let t = ui.ctx().animate_bool_with_time(ui.id().with("ambient_controls"), show_controls, 0.2);
    if t > 0.0 {
        controls(ui, props, full, t, &mut actions);
    }
    actions
}

fn time_text(t: LocalTime) -> String {
    format!("{}:{:02}", t.hour, t.minute)
}

/// Time with the date below, around `center`.
fn big_clock(ui: &Ui, t: LocalTime, lang: Lang, center: egui::Pos2, size: f32) {
    let r = ui.painter().text(center - vec2(0.0, size * 0.14), Align2::CENTER_CENTER, time_text(t), FontId::proportional(size), TEXT);
    let date = date_text(t, lang);
    let font = text::font_id(&date, size * 0.24, false);
    ui.painter().text(pos2(center.x, r.bottom()), Align2::CENTER_TOP, date, font, MUTED);
}

fn clock(ui: &Ui, t: LocalTime, lang: Lang, rect: Rect, u: f32, wide: bool, lyrics: bool) {
    if !wide {
        big_clock(ui, t, lang, rect.center() - vec2(0.0, 22.0 * u), 124.0 * u);
    } else if !lyrics {
        big_clock(ui, t, lang, rect.center(), 170.0 * u);
    } else {
        // Starts where the lines start.
        let left = pos2(rect.left() + LYRICS_PAD, rect.top() + 54.0 * u);
        let r = ui.painter().text(left, Align2::LEFT_CENTER, time_text(t), FontId::proportional(108.0 * u), TEXT);
        let date = date_text(t, lang);
        // Beside the time; a long one (English) gets smaller to fit.
        let (x, size) = (r.right() + 24.0 * u, 34.0 * u);
        let natural = text::galley(ui, date.clone(), size, false, MUTED, f32::INFINITY).size().x;
        let size = size * ((rect.right() - x) / natural.max(1.0)).clamp(0.5, 1.0);
        ui.painter().text(pos2(x, r.bottom() - 25.0 * u), Align2::LEFT_BOTTOM, &date, text::font_id(&date, size, false), MUTED);
    }
}

/// Title, artist, album and progress, centered under the cover.
fn track_info(ui: &Ui, props: &AmbientProps<'_>, rect: Rect, u: f32) {
    let mut y = rect.top();
    for (s, size, bold, color) in [(props.title, 25.0, true, TEXT), (props.artist, 17.0, false, TEXT), (props.album, 14.0, false, MUTED)] {
        if s.is_empty() {
            continue;
        }
        let galley = layout(ui, s, text::font_id(s, size * u, bold), rect.width(), 1);
        let h = galley.size().y;
        ui.painter().galley(pos2(rect.center().x, y), galley, color);
        y += h + 3.0 * u;
    }
    if props.duration_ms == 0 {
        return;
    }
    let share = (props.position_ms as f32 / props.duration_ms as f32).clamp(0.0, 1.0);
    let bar = Rect::from_min_size(pos2(rect.left(), rect.bottom() - 28.0 * u), vec2(rect.width(), 4.0 * u));
    ui.painter().rect_filled(bar, bar.height() / 2.0, FAINT);
    let done = Rect::from_min_size(bar.min, vec2(bar.width() * share, bar.height()));
    ui.painter().rect_filled(done, bar.height() / 2.0, if props.playing { TEXT } else { MUTED });
    let font = FontId::proportional(12.5 * u);
    let y = bar.bottom() + 7.0 * u;
    ui.painter().text(pos2(bar.left(), y), Align2::LEFT_TOP, format_duration_opt(Some(props.position_ms)), font.clone(), MUTED);
    ui.painter().text(pos2(bar.right(), y), Align2::RIGHT_TOP, format_duration_opt(Some(props.duration_ms)), font, MUTED);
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
        for m in 0..5_000 {
            let m = f64::from(m);
            let a = burn_in_shift(m);
            assert!(a.x.abs() <= 1.0 && a.y.abs() <= 1.0);
            let moved = (1..=3).map(|n| (burn_in_shift(m + f64::from(n)) - a).length()).fold(0.0, f32::max);
            assert!(moved > 0.3, "from minute {m} it stays in place");
            // A second later it is less than a pixel on, on a 4K screen too (unit 2.7).
            let step = (burn_in_shift(m + 1.0 / 60.0) - a) * SHIFT_MAX * 2.7;
            assert!(step.x.abs() < 1.0 && step.y.abs() < 1.0, "a jump at minute {m}");
        }
        // Over an evening every quarter of the range is used.
        for quarter in 0..4 {
            let (lo, hi) = (-1.0 + quarter as f32 * 0.5, -0.5 + quarter as f32 * 0.5);
            let at = |m: i32| burn_in_shift(f64::from(m));
            assert!((0..240).any(|m| (lo..=hi).contains(&at(m).x)) && (0..240).any(|m| (lo..=hi).contains(&at(m).y)));
        }
    }

    #[test]
    fn the_parts_fit_every_screen() {
        for size in [[1280.0, 800.0], [1920.0, 1080.0], [3440.0, 1440.0], [1024.0, 768.0], [800.0, 1280.0], [1080.0, 1920.0], [640.0, 480.0]] {
            let full = Rect::from_min_size(egui::Pos2::ZERO, size.into());
            let size = full.size() / unit(full);
            let screen = Rect::from_min_size(egui::Pos2::ZERO, size).shrink2(SHIFT_MAX);
            for (clock, lyrics) in [(true, true), (true, false), (false, true), (false, false)] {
                for p in [places(size, clock, lyrics), places(size, clock, lyrics).mirrored(size.x)] {
                    assert_eq!((p.clock.is_some(), p.lyrics.is_some()), (clock, lyrics));
                    let parts: Vec<Rect> = [Some(p.art), Some(p.info), p.clock, p.lyrics].into_iter().flatten().collect();
                    for (i, a) in parts.iter().enumerate() {
                        assert!(a.is_positive() && screen.expand(0.5).contains_rect(*a), "{size:?} {p:?}");
                        assert!(parts[i + 1..].iter().all(|b| !a.shrink(0.5).intersects(*b)), "{size:?} {p:?}");
                    }
                    assert!(p.lyrics.is_none_or(|l| l.height() > 220.0 && l.width() > 380.0), "{size:?} {p:?}");
                }
            }
        }
    }

    #[test]
    fn mirrored_parts_change_sides() {
        let size = vec2(1280.0, 800.0);
        let p = places(size, true, true);
        let m = p.mirrored(size.x);
        assert!(p.art.right() < p.lyrics.unwrap().left() && m.art.left() > m.lyrics.unwrap().right());
        assert!((m.art.size() - p.art.size()).length() < 0.01 && m.art.top() == p.art.top());
        let (a, b) = (m.mirrored(size.x).art, p.art);
        assert!((a.min - b.min).length() < 0.01);
    }

    #[test]
    fn dates_in_both_languages() {
        let t = LocalTime { year: 2026, month: 12, day: 23, weekday: 3, hour: 9, minute: 5, second: 0 };
        assert_eq!(date_text(t, Lang::Ja), "12月23日（水）");
        assert_eq!(date_text(t, Lang::En), "Wednesday, December 23");
    }
}
