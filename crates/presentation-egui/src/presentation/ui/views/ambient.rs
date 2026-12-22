//! Always-on display: a full-screen picture for a screen that stays on, in the look of the Now
//! Playing page (cover, title and progress on the left, the lyrics beside it, the blurred cover
//! behind) with a clock. Drawn by the app itself (`app/ambient.rs`) and by the screen saver.
//!
//! Against burn-in the text is a warm, softened white, everything is dimmed (`brightness`) and
//! moves all the time ([`drift`]), the parts change sides with every track, and the
//! background can be black. The pointer and the controls show only for a moment after the mouse
//! moved.
//!
//! The view is pure: it fills `ui.max_rect()` and returns [`AmbientAction`]s.

use eframe::egui::{self, pos2, vec2, Align, Align2, Color32, CursorIcon, FontId, Rect, Sense, TextureHandle, Ui, UiBuilder, Vec2};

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
    /// Goes up with every track: the parts change sides.
    pub track_no: u64,
    pub title: &'a str,
    pub artist: &'a str,
    pub album: &'a str,
    pub artwork: Option<&'a TextureHandle>,
    /// Blurred cover (`make_backdrop`) behind everything.
    pub backdrop: Option<&'a TextureHandle>,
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

#[derive(Default)]
pub struct AmbientViewState {
    pointer: Option<egui::Pos2>,
    /// The controls stay until then (egui time).
    controls_until: Option<f64>,
    lyrics: LyricsViewState,
    change: Change,
    backdrops: Vec<Backdrop>,
    /// Side of the cover in the last frame (physical pixels).
    pub wanted_art_px: f32,
}

/// The change from one track to the next: the old picture fades out, then the new one in. By
/// then its cover and lyrics are usually loaded.
#[derive(Default)]
struct Change {
    /// Track and "has lyrics" (which moves the parts too) of the new picture.
    key: Option<(u64, bool)>,
    /// egui time.
    since: f64,
    /// The picture that fades out.
    old: Option<Kept>,
    /// The picture of the last frame.
    last: Option<Kept>,
}

/// A picture with everything it needs, for when its track is gone.
#[derive(Default)]
struct Kept {
    track_no: u64,
    title: String,
    artist: String,
    album: String,
    seed: String,
    artwork: Option<TextureHandle>,
    position_ms: u64,
    duration_ms: u64,
    playing: bool,
    has_lyrics: bool,
    revision: u64,
    /// Text, start and karaoke of the lines.
    lines: Vec<(String, u64, bool)>,
    position: Option<LyricPosition>,
    scale: f32,
    view: LyricsViewState,
}

impl Kept {
    fn update(&mut self, s: &Scene<'_>) {
        for (kept, new) in [(&mut self.title, s.title), (&mut self.artist, s.artist), (&mut self.album, s.album), (&mut self.seed, s.seed)] {
            if kept != new {
                new.clone_into(kept);
            }
        }
        self.artwork = s.artwork.cloned();
        (self.track_no, self.position_ms, self.duration_ms, self.playing) = (s.track_no, s.position_ms, s.duration_ms, s.playing);
        self.has_lyrics = s.lyrics.is_some();
        let Some(l) = s.lyrics else { return };
        if self.revision != l.revision || self.lines.len() != l.lines.len() {
            self.revision = l.revision;
            self.lines = l.lines.iter().map(|l| (l.text.to_owned(), l.start_ms, l.karaoke)).collect();
        }
        (self.position, self.scale) = (l.position, l.scale);
    }
}

/// What is drawn of a track.
#[derive(Clone, Copy)]
struct Scene<'a> {
    track_no: u64,
    title: &'a str,
    artist: &'a str,
    album: &'a str,
    seed: &'a str,
    artwork: Option<&'a TextureHandle>,
    lyrics: Option<AmbientLyrics<'a>>,
    position_ms: u64,
    duration_ms: u64,
    playing: bool,
}

/// One of the blurred covers on top of each other; the last one fades in.
struct Backdrop {
    texture: Option<TextureHandle>,
    seed: String,
    since: f64,
}

impl AmbientViewState {
    /// Keeps the controls up (screenshots).
    #[cfg(test)]
    pub(crate) fn hold_controls(&mut self) {
        self.controls_until = Some(f64::MAX / 4.0);
    }
}

/// Fade-out of the old track, and fade-in of the next one on the other side after it.
const FADE_OUT_S: f64 = 0.5;
const FADE_IN_S: f64 = 1.0;
/// How long the controls stay after the pointer moved.
const CONTROLS_S: f64 = 3.0;
/// The sizes below that are given in pixels are those on a Full HD screen (1920×1080, upright
/// 1080×1920); on others they scale with the layout.
const DRIFT_PX_PER_S: f32 = 10.0;
/// Direction of the drift: a little flatter than the diagonal, a unit vector.
const DRIFT_DIRECTION: (f64, f64) = (0.8335, 0.5525);
/// Nearest the picture comes to the edges of the screen, in those pixels.
const EDGE_PX: f32 = 10.0;

/// One Full HD pixel in units of a layout of this size (see [`unit`]).
fn fhd_pixel(size: Vec2) -> f32 {
    if size.x < size.y { 860.0 / 1080.0 } else { 800.0 / 1080.0 }
}
/// Time between two frames of the drift: each is a fraction of a pixel on, so no step is seen.
pub const DRIFT_FRAME: std::time::Duration = std::time::Duration::from_millis(33);

const TEXT: Color32 = theme::WARM_WHITE;
// (translucent: they sit on the blurred cover)
const MUTED: Color32 = Color32::from_rgba_premultiplied(153, 143, 127, 170);
const FAINT: Color32 = Color32::from_rgba_premultiplied(45, 42, 37, 50);

/// Where the picture is within the `free` space of the screen (`0..=free` on each axis): it goes
/// at a constant `speed` (units per minute) and turns back at the edges.
fn drift(minutes: f64, free: Vec2, speed: f32) -> Vec2 {
    let axis = |speed: f64, free: f32| {
        let free = f64::from(free);
        if free < 1.0 {
            return free.max(0.0) as f32 / 2.0;
        }
        let way = (minutes * speed).rem_euclid(free * 2.0);
        way.min(free * 2.0 - way) as f32
    };
    let speed = f64::from(speed);
    vec2(axis(DRIFT_DIRECTION.0 * speed, free.x), axis(DRIFT_DIRECTION.1 * speed, free.y))
}

/// Moves a picture with these bounds from its place in the layout to where it is now.
fn drift_from(bounds: Rect, size: Vec2, minutes: f64) -> Vec2 {
    let px = fhd_pixel(size);
    let edge = Vec2::splat(EDGE_PX * px);
    edge + drift(minutes, size - edge * 2.0 - bounds.size(), DRIFT_PX_PER_S * 60.0 * px) - bounds.min.to_vec2()
}

/// While the display is shown nothing is rounded to whole pixels, or the drift would go in
/// steps. Everywhere else text and edges stay on the pixels, which is sharper.
pub fn set_smooth_drift(ctx: &egui::Context, on: bool) {
    ctx.tessellation_options_mut(|o| {
        o.round_text_to_pixels = !on;
        o.round_rects_to_pixels = !on;
        o.round_line_segments_to_pixels = !on;
    });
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

/// Whether the old picture is still shown, and how much of the picture shown (`0..=1`).
fn fade(elapsed: f64) -> (bool, f64) {
    if elapsed < FADE_OUT_S {
        (true, (1.0 - elapsed / FADE_OUT_S).clamp(0.0, 1.0))
    } else {
        (false, ((elapsed - FADE_OUT_S) / FADE_IN_S).clamp(0.0, 1.0))
    }
}

/// Eases both ends of a fade.
fn smooth(t: f64) -> f32 {
    (t * t * (3.0 - 2.0 * t)) as f32
}

/// Size unit for a screen: 1 at 1280×800 (upright: 860 wide), so a large screen gets large text.
fn unit(full: Rect) -> f32 {
    let width = if full.width() < full.height() { 860.0 } else { 1280.0 };
    (full.width() / width).min(full.height() / 800.0).clamp(0.4, 4.0)
}

/// Margins that give the parts their size: to the sides and above and below, in Full HD pixels.
/// The picture as a whole moves through them, up to [`EDGE_PX`].
const MARGIN_WIDE_PX: Vec2 = Vec2::new(160.0, 80.0);
const MARGIN_UPRIGHT_PX: Vec2 = Vec2::new(80.0, 160.0);
/// Largest share of the height of an upright screen for the margin above and below: one that is
/// hardly upright (less than about 3:2) has little room for cover and lyrics below each other.
const MARGIN_SHARE: f32 = 0.1;
const COL_GAP: f32 = 56.0;
/// Widest lyrics column beside the cover: the rest of a very wide screen is room to move.
const COLUMN_MAX: f32 = 610.0;
/// Title, artist, album and progress under the cover, and the space above them.
const INFO_H: f32 = 142.0;
const INFO_GAP: f32 = 20.0;
/// Clock with the date above the lyrics.
const CLOCK_H: f32 = 144.0;
/// The same in the upright layout, date below.
const CLOCK_STACK_H: f32 = 206.0;
/// Room for the clock with nothing else on the screen.
const CLOCK_ALONE: Vec2 = Vec2::new(520.0, 300.0);
/// Height the lyrics keep below the cover on screens that are hardly upright.
const LYRICS_MIN: f32 = 180.0;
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
    /// Everything that is drawn.
    fn bounds(&self) -> Rect {
        [self.clock, self.lyrics].into_iter().flatten().fold(self.art.union(self.info), Rect::union)
    }

    fn translate(self, by: Vec2) -> Self {
        let m = |r: Rect| r.translate(by);
        Self { art: m(self.art), info: m(self.info), clock: self.clock.map(m), lyrics: self.lyrics.map(m), wide: self.wide }
    }

    /// The other arrangement: left and right exchanged; on an upright screen cover and lyrics
    /// below the clock, which stays at the top.
    fn exchanged(self, size: Vec2) -> Self {
        if self.wide {
            let m = |r: Rect| Rect::from_min_max(pos2(size.x - r.right(), r.top()), pos2(size.x - r.left(), r.bottom()));
            return Self { art: m(self.art), info: m(self.info), clock: self.clock.map(m), lyrics: self.lyrics.map(m), wide: true };
        }
        let (top, bottom) = (self.clock.map_or(self.bounds().top(), |c| c.bottom()), self.bounds().bottom());
        let m = |r: Rect| r.translate(vec2(0.0, top + bottom - r.bottom() - r.top()));
        // (title and progress stay below the cover)
        let block = self.art.union(self.info);
        let by = m(block).min - block.min;
        Self { art: self.art.translate(by), info: self.info.translate(by), clock: self.clock, lyrics: self.lyrics.map(m), wide: false }
    }
}

fn places(size: Vec2, clock: bool, lyrics: bool) -> Places {
    let px = fhd_pixel(size);
    let margin = if size.x < size.y {
        vec2(MARGIN_UPRIGHT_PX.x * px, (MARGIN_UPRIGHT_PX.y * px).min(size.y * MARGIN_SHARE))
    } else {
        MARGIN_WIDE_PX * px
    };
    let inner = Rect::from_min_size(egui::Pos2::ZERO, size).shrink2(margin);
    let block = |top: f32, center: f32, art: f32| {
        let art = Rect::from_min_size(pos2(center - art / 2.0, top), Vec2::splat(art));
        let w = art.width().max(320.0).min(inner.width());
        (art, Rect::from_min_size(pos2(center - w / 2.0, art.bottom() + INFO_GAP), vec2(w, INFO_H)))
    };
    let below = INFO_GAP + INFO_H;
    if size.x >= size.y && (clock || lyrics) {
        let art = (inner.height() - below).min(inner.width() * 0.5).max(80.0);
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
    // The cover with its title takes a little less than half of the screen (cover 400 at 800×1280).
    let art = if lyrics { (size.y * 0.43 - below).min(room - below - INFO_GAP - LYRICS_MIN) } else { room - below };
    let art = art.min(inner.width() * 0.98).max(80.0);
    let start = if lyrics { top } else { top + ((room - art - below) / 2.0).max(0.0) };
    let (art, info) = block(start, inner.center().x, art);
    let lyrics_top = info.bottom() + INFO_GAP;
    Places {
        art,
        info,
        clock: clock.then(|| Rect::from_min_max(inner.min, pos2(inner.right(), top))),
        lyrics: lyrics.then(|| Rect::from_min_max(pos2(inner.left(), lyrics_top), inner.max)),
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
    let mut content = ui.new_child(UiBuilder::new().max_rect(full));
    content.set_clip_rect(full);
    content.set_opacity(if props.brightness.is_finite() { props.brightness.clamp(0.1, 1.0) } else { 1.0 });

    if props.has_track {
        let scene_now = Scene {
            track_no: props.track_no,
            title: props.title,
            artist: props.artist,
            album: props.album,
            seed: props.seed,
            artwork: props.artwork,
            lyrics: props.lyrics.filter(|l| !l.lines.is_empty()),
            position_ms: props.position_ms,
            duration_ms: props.duration_ms,
            playing: props.playing,
        };
        // ---- change of the track ----
        let c = &mut state.change;
        let key = (scene_now.track_no, scene_now.lyrics.is_some());
        if c.key != Some(key) {
            let (out, shown) = fade(now - c.since);
            if c.key.is_none() {
                // (no fade when it opens)
                c.since = now - FADE_OUT_S - FADE_IN_S;
            } else if !out {
                // Goes on from what is visible now. While fading out only the next one changes.
                c.old = c.last.take().map(|old| Kept { view: std::mem::take(&mut state.lyrics), ..old });
                c.since = now - FADE_OUT_S * (1.0 - shown);
            }
            c.key = Some(key);
        }
        c.last.get_or_insert_default().update(&scene_now);
        let (out, shown) = fade(now - c.since);
        if !out {
            c.old = None;
        }
        if out || shown < 1.0 {
            ui.ctx().request_repaint();
        }

        // ---- background (not moved: it has no edges that could burn in) ----
        if props.black {
            state.backdrops.clear();
        } else {
            backdrop(ui, props, &mut state.backdrops, full, content.opacity(), now, out);
        }

        content.multiply_opacity(smooth(shown));
        let mut draw = |s: &Scene<'_>, view: &mut LyricsViewState| scene(&mut content, s, props, view, full, u);
        let art = match &mut c.old {
            Some(old) => {
                let mut view = std::mem::take(&mut old.view);
                let lines: Vec<LyricLine<'_>> = old.lines.iter().map(|(text, start_ms, karaoke)| LyricLine { text, start_ms: *start_ms, karaoke: *karaoke }).collect();
                let lyrics = AmbientLyrics { lines: &lines, revision: old.revision, position: old.position, scale: old.scale };
                let s = Scene {
                    track_no: old.track_no,
                    title: &old.title,
                    artist: &old.artist,
                    album: &old.album,
                    seed: &old.seed,
                    artwork: old.artwork.as_ref(),
                    lyrics: old.has_lyrics.then_some(lyrics),
                    position_ms: old.position_ms,
                    duration_ms: old.duration_ms,
                    playing: old.playing,
                };
                let art = draw(&s, &mut view);
                old.view = view;
                art
            }
            None => draw(&scene_now, &mut state.lyrics),
        };
        state.wanted_art_px = art * ui.ctx().pixels_per_point();
    } else {
        state.change = Change::default();
        state.backdrops.clear();
        if let Some(t) = props.clock {
            let size = full.size() / u;
            let bounds = Rect::from_center_size((size / 2.0).to_pos2(), CLOCK_ALONE);
            big_clock(&content, t, props.tr.lang, full.center() + drift_from(bounds, size, props.minutes) * u, 170.0 * u);
        }
    }

    if let Some(notice) = props.notice {
        let font = text::font_id(notice, 18.0 * u.max(0.7), true);
        // (on its own ground: the picture may be below it)
        let galley = layout(&content, notice, font, full.width() * 0.5, 1);
        let r = Align2::RIGHT_TOP.anchor_size(full.right_top() + vec2(-40.0, 32.0) * u, galley.size() + vec2(32.0, 16.0) * u);
        content.painter().rect_filled(r, r.height() / 2.0, Color32::from_gray(28));
        content.painter().galley(pos2(r.center().x, r.center().y - galley.size().y / 2.0), galley, TEXT);
    }

    // ---- controls (not dimmed: they are there for a moment) ----
    let t = ui.ctx().animate_bool_with_time(ui.id().with("ambient_controls"), show_controls, 0.2);
    if t > 0.0 {
        controls(ui, props, full, t, &mut actions);
    }
    actions
}

/// The blurred cover; a new one fades in over the old one once the old picture is gone (`out`).
fn backdrop(ui: &mut Ui, props: &AmbientProps<'_>, layers: &mut Vec<Backdrop>, full: Rect, opacity: f32, now: f64, out: bool) {
    let same = |b: &Backdrop| b.texture.as_ref().map(TextureHandle::id) == props.backdrop.map(TextureHandle::id) && (b.texture.is_some() || b.seed == props.seed);
    if layers.is_empty() || (!out && !layers.last().is_some_and(same)) {
        let since = if layers.is_empty() { now - FADE_IN_S } else { now };
        layers.push(Backdrop { texture: props.backdrop.cloned(), seed: props.seed.to_owned(), since });
    }
    let shown = |b: &Backdrop| ((now - b.since) / FADE_IN_S).clamp(0.0, 1.0);
    // Nothing is seen of what is below a complete one.
    if let Some(i) = layers.iter().rposition(|b| shown(b) >= 1.0) {
        layers.drain(..i);
    }
    for (i, b) in layers.iter().enumerate() {
        let mut behind = ui.new_child(UiBuilder::new().max_rect(full));
        if i == 0 {
            behind.set_opacity(opacity);
            paint_backdrop(&behind, full, b.texture.as_ref().map(Tex::from), &b.seed, 0);
        } else {
            // Black first, dimmed by the same share: with it the brightness goes straight over.
            let t = smooth(shown(b));
            behind.painter().rect_filled(full, 0.0, theme::with_alpha(Color32::BLACK, t * (1.0 - opacity)));
            behind.set_opacity(opacity * t);
            paint_backdrop(&behind, full, b.texture.as_ref().map(Tex::from), &b.seed, 0);
        }
    }
    if layers.len() > 1 {
        ui.ctx().request_repaint();
    }
}

/// Draws a track with the clock; returns the side of the cover.
fn scene(ui: &mut Ui, s: &Scene<'_>, props: &AmbientProps<'_>, view: &mut LyricsViewState, full: Rect, u: f32) -> f32 {
    let size = full.size() / u;
    let place = |r: Rect| Rect::from_min_max(full.min + r.min.to_vec2() * u, full.min + r.max.to_vec2() * u);
    let mut p = places(size, props.clock.is_some(), s.lyrics.is_some());
    if s.track_no % 2 == 1 {
        p = p.exchanged(size);
    }
    // (all parts together)
    p = p.translate(drift_from(p.bounds(), size, props.minutes));
    let art = place(p.art);
    paint_shadow(ui.painter(), art, (14.0 * u) as u8, (36.0 * u).min(120.0) as u8, 140);
    paint_artwork(ui, art, s.artwork.map(Tex::from), (14.0 * u) as u8, s.seed);
    track_info(ui, s, place(p.info), u);
    if let Some((t, r)) = props.clock.zip(p.clock) {
        clock(ui, t, props.tr.lang, place(r), u, p.wide, s.lyrics.is_some());
    }
    if let Some((l, r)) = s.lyrics.zip(p.lyrics) {
        let mut column = ui.new_child(UiBuilder::new().max_rect(place(r)));
        let align = if p.wide { Align::Min } else { Align::Center };
        lyrics_view(&mut column, &LyricsProps::display_only(l.lines, l.revision, l.position, 34.0 * u * l.scale, align, props.tr), view);
    }
    art.width()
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
        let size = size * ((rect.right() - x) / natural.max(1.0)).clamp(0.3, 1.0);
        ui.painter().text(pos2(x, r.bottom() - 25.0 * u), Align2::LEFT_BOTTOM, &date, text::font_id(&date, size, false), MUTED);
    }
}

/// Title, artist, album and progress, centered under the cover.
fn track_info(ui: &Ui, props: &Scene<'_>, rect: Rect, u: f32) {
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
    fn the_picture_moves_at_one_speed_through_all_of_its_room() {
        let free = vec2(344.0, 116.0);
        let start = 29_000_000.0;
        let mut seen = Rect::NOTHING;
        let frame = DRIFT_FRAME.as_secs_f64() / 60.0;
        let speed = DRIFT_PX_PER_S * 60.0 * fhd_pixel(vec2(1280.0, 800.0));
        for n in 0..2_400 {
            let m = start + f64::from(n) * 0.05;
            let a = drift(m, free, speed);
            seen.extend_with(a.to_pos2());
            // From frame to frame it is a fraction of a pixel, on a 4K screen too (unit 2.7).
            let step = (drift(m + frame, free, speed) - a) * 2.7;
            assert!(step.x.abs() < 0.6 && step.y.abs() < 0.6, "a jump at minute {m}");
        }
        assert!(Rect::from_min_size(egui::Pos2::ZERO, free).expand(0.01).contains_rect(seen));
        assert!(seen.width() > free.x - 6.0 && seen.height() > free.y - 6.0, "{seen:?}");
        // Between two turns: 10 pixels in a second at 1920×1080.
        let at = |n: i32| drift(start + f64::from(n) * 0.05, Vec2::splat(1e6), speed);
        let way = (0..20).map(|n| (at(n + 1) - at(n)).length()).sum::<f32>();
        assert!((way * 1.35 / 60.0 - 10.0).abs() < 0.03, "{way}");
        // No room: it stays in the middle.
        assert_eq!(drift(start, vec2(-10.0, 0.0), speed), Vec2::ZERO);
    }

    #[test]
    fn the_parts_fit_every_screen() {
        for size in [[1280.0, 800.0], [1920.0, 1080.0], [3440.0, 1440.0], [1024.0, 768.0], [800.0, 1280.0], [1080.0, 1920.0], [1000.0, 1010.0], [640.0, 480.0]] {
            let full = Rect::from_min_size(egui::Pos2::ZERO, size.into());
            let size = full.size() / unit(full);
            let screen = Rect::from_min_size(egui::Pos2::ZERO, size);
            for (clock, lyrics) in [(true, true), (true, false), (false, true), (false, false)] {
                for p in [places(size, clock, lyrics), places(size, clock, lyrics).exchanged(size)] {
                    assert_eq!((p.clock.is_some(), p.lyrics.is_some()), (clock, lyrics));
                    let parts: Vec<Rect> = [Some(p.art), Some(p.info), p.clock, p.lyrics].into_iter().flatten().collect();
                    for (i, a) in parts.iter().enumerate() {
                        assert!(a.is_positive() && screen.expand(0.5).contains_rect(*a), "{size:?} {p:?}");
                        assert!(parts[i + 1..].iter().all(|b| !a.shrink(0.5).intersects(*b)), "{size:?} {p:?}");
                    }
                    // Wherever it drifts, all of it stays on the screen.
                    for m in 0..200 {
                        let b = p.bounds();
                        let b = b.translate(drift_from(b, size, f64::from(m) * 0.37));
                        assert!(screen.shrink(EDGE_PX * fhd_pixel(size) - 0.1).contains_rect(b), "{size:?} {b:?}");
                    }
                    assert!(p.lyrics.is_none_or(|l| l.height() > 170.0 && l.width() > 380.0), "{size:?} {p:?}");
                }
            }
        }
    }

    #[test]
    fn margins_in_full_hd_pixels() {
        let full_hd = [([1920.0, 1080.0], MARGIN_WIDE_PX), ([1080.0, 1920.0], MARGIN_UPRIGHT_PX)];
        // (and in proportion on other upright screens)
        let upright = [800.0, 1200.0].map(|w: f32| ([w, w * 1.6], MARGIN_UPRIGHT_PX * w / 1080.0));
        for (screen, margin) in full_hd.into_iter().chain(upright) {
            let full = Rect::from_min_size(egui::Pos2::ZERO, screen.into());
            let u = unit(full);
            assert!(screen[0] != 1080.0 && screen[0] != 1920.0 || (fhd_pixel(full.size() / u) * u - 1.0).abs() < 1e-4, "{screen:?}");
            let p = places(full.size() / u, true, true);
            for b in [p.bounds(), p.exchanged(full.size() / u).bounds()] {
                let b = Rect::from_min_max((b.min.to_vec2() * u).to_pos2(), (b.max.to_vec2() * u).to_pos2());
                let want = full.shrink2(margin);
                assert!((b.min - want.min).length() < 0.5 && (b.max - want.max).length() < 0.5, "{screen:?} {b:?}");
            }
        }
    }

    #[test]
    fn parts_change_sides() {
        let size = vec2(1280.0, 800.0);
        let p = places(size, true, true);
        assert!((p.art.width() - 519.5).abs() < 0.1, "{p:?}");
        // The margins in pixels at 1920×1080.
        let b = places(vec2(1920.0, 1080.0) / 1.35, true, true).bounds();
        assert!((b.min.to_vec2() * 1.35 - vec2(160.0, 80.0)).length() < 0.5 && (b.max.to_vec2() * 1.35 - vec2(1760.0, 1000.0)).length() < 0.5, "{b:?}");
        let m = p.exchanged(size);
        assert!(p.art.right() < p.lyrics.unwrap().left() && m.art.left() > m.lyrics.unwrap().right());
        assert!((m.art.size() - p.art.size()).length() < 0.01 && m.art.top() == p.art.top());
        // Upright: the clock stays at the top, then the lyrics, the title still under the cover.
        let size = vec2(860.0, 1376.0);
        let (p, m) = (places(size, true, true), places(size, true, true).exchanged(size));
        assert!(((p.info.bottom() - p.art.top()) / size.y - 0.43).abs() < 0.01, "a little less than half");
        assert!(p.clock.unwrap().bottom() <= p.art.top() && p.info.bottom() < p.lyrics.unwrap().top());
        assert!(m.clock == p.clock && m.clock.unwrap().bottom() <= m.lyrics.unwrap().top() + 0.5);
        assert!(m.lyrics.unwrap().bottom() < m.art.top() && m.art.bottom() < m.info.top());
    }

    /// The old track fades out completely before the next one appears, without a jump, also
    /// when tracks are skipped quickly.
    #[test]
    fn tracks_fade_out_and_in() {
        let ctx = egui::Context::default();
        let mut state = AmbientViewState::default();
        let mut frame = |time: f64, track_no: u64, title: &str| {
            let raw = egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 800.0))), time: Some(time), ..Default::default() };
            let props = AmbientProps {
                clock: None,
                minutes: 0.0,
                has_track: true,
                track_no,
                title,
                artist: "",
                album: "",
                artwork: None,
                backdrop: None,
                black: false,
                seed: title,
                lyrics: None,
                playing: true,
                position_ms: 0,
                duration_ms: 0,
                brightness: 1.0,
                interactive: false,
                notice: None,
                tr: Tr::EN,
            };
            let out = ctx.run_ui(raw, |ui| {
                ambient_view(ui, &props, &mut state);
            });
            // The one title drawn, and how opaque.
            let titles: Vec<(String, f32)> = out
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Text(t) => Some((t.galley.text().to_owned(), f32::from(t.fallback_color.a()) / 255.0)),
                    _ => None,
                })
                .collect();
            assert!(titles.len() <= 1, "{titles:?}");
            (titles.first().cloned().unwrap_or_default(), state.backdrops.len())
        };
        let near = |a: f32, b: f32| (a - b).abs() < 0.02;
        assert_eq!(frame(10.0, 0, "a").0, ("a".into(), 1.0), "no fade when it opens");
        let ((title, v), layers) = frame(20.0, 1, "b");
        assert!(title == "a" && near(v, 1.0) && layers == 1, "{title} {v}");
        let (title, v) = frame(20.0 + FADE_OUT_S / 2.0, 1, "b").0;
        assert!(title == "a" && near(v, 0.5), "{title} {v}");
        // Skipped on while the old one goes.
        let t = 20.0 + FADE_OUT_S;
        assert_eq!(frame(t - 0.01, 2, "c").0 .0, "a");
        let ((title, v), layers) = frame(t + FADE_IN_S / 2.0, 2, "c");
        assert!(title == "c" && near(v, 0.5) && layers == 2, "{title} {v} {layers}");
        // And in the middle of the fade-in: from there back out.
        let t = t + FADE_IN_S / 2.0;
        let (title, v) = frame(t, 3, "d").0;
        assert!(title == "c" && near(v, 0.5), "{title} {v}");
        assert_eq!(frame(t + FADE_OUT_S / 2.0 + 0.01, 3, "d").0 .0, "d");
        frame(t + 20.0, 3, "d");
        assert_eq!(frame(t + 40.0, 3, "d"), (("d".into(), 1.0), 1));
    }

    #[test]
    fn dates_in_both_languages() {
        let t = LocalTime { year: 2026, month: 12, day: 23, weekday: 3, hour: 9, minute: 5, second: 0 };
        assert_eq!(date_text(t, Lang::Ja), "12月23日（水）");
        assert_eq!(date_text(t, Lang::En), "Wednesday, December 23");
    }
}
