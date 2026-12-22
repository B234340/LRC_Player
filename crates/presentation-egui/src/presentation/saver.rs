//! The screen saver (`apps/saver`): the picture of the always-on display (`ui/views/ambient.rs`)
//! with what the running player reports (`now_playing_file`). Without the player it is a clock.
//!
//! Whether waking it asks for the password is up to the system's screen saver settings; nothing
//! here sees or checks a password.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui::{self, Event, Rect};
use lrc_player_application::config::{Config, Language};
use lrc_player_application::infrastructure::lyrics::LyricsTimeline;

use crate::presentation::app::{ambient::minute_count, desktop_lyrics, keep_awake::KeepAwake, startup_cloak};
use crate::presentation::local_time::LocalTime;
use crate::presentation::now_playing_file::{self as file, NowPlaying};
use crate::presentation::ui::{
    fonts,
    text::{self, TextLang},
    theme,
    views::ambient::{ambient_view, AmbientProps, AmbientViewState},
    widgets::Tex,
    Accent, Lang, ThemeMode, Tr,
};

/// How the system starts a screen saver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaverMode {
    /// `/s`: run.
    Show,
    /// `/p <window>`: the small preview in the settings dialog.
    Preview,
    /// `/c[:<window>]` or nothing: "Settings…".
    Configure,
}

impl SaverMode {
    pub fn from_args(args: impl IntoIterator<Item = String>) -> Self {
        let first = args.into_iter().next().unwrap_or_default().to_ascii_lowercase();
        match first.strip_prefix(['/', '-']).and_then(|a| a.chars().next()) {
            Some('s') => Self::Show,
            Some('p') => Self::Preview,
            _ => Self::Configure,
        }
    }
}

/// How often the player's file is looked at.
const POLL: Duration = Duration::from_millis(500);
const KARAOKE_FRAME: Duration = Duration::from_millis(33);
/// Input is ignored this long after the start (the pointer may still be settling).
const GRACE: Duration = Duration::from_millis(700);
/// The pointer may move this far (points), e.g. from a bump of the desk.
const POINTER_SLACK: f32 = 10.0;
/// Longer side of the cover texture.
const COVER_PX: u32 = 640;

type Cover = Option<egui::ColorImage>;

pub struct SaverApp {
    data: PathBuf,
    config: Config,
    now: Option<NowPlaying>,
    read_at: Option<Instant>,
    lyrics: Option<(u64, Option<LyricsTimeline>, TextLang, bool)>,
    cover: Option<egui::TextureHandle>,
    cover_path: Option<PathBuf>,
    cover_rx: Option<Receiver<Cover>>,
    fonts_rx: Option<Receiver<egui::FontDefinitions>>,
    view: AmbientViewState,
    awake: KeepAwake,
    started: Instant,
    pointer: Option<egui::Pos2>,
    had_focus: bool,
    /// The part of the window to draw in (points), when it covers several displays.
    pub area: Option<Rect>,
}

impl SaverApp {
    /// `data`: the player's data folder.
    pub fn new(cc: &eframe::CreationContext<'_>, data: PathBuf) -> Self {
        startup_cloak::cloak(cc);
        let mut app = Self::with_context(&cc.egui_ctx, data);
        app.awake = KeepAwake::new(true);
        let (tx, rx) = channel();
        let ctx = cc.egui_ctx.clone();
        let _ = std::thread::Builder::new().name("font-loader".into()).spawn(move || {
            let _ = tx.send(fonts::build_for_app().0);
            ctx.request_repaint();
        });
        app.fonts_rx = Some(rx);
        app
    }

    fn with_context(ctx: &egui::Context, data: PathBuf) -> Self {
        // (read only: the player owns the file, also when it cannot be parsed)
        let config: Config = std::fs::read(data.join("config.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        theme::apply(ctx, ThemeMode::Dark, Accent::from_key(&config.accent).unwrap_or_default());
        Self {
            data,
            config,
            now: None,
            read_at: None,
            lyrics: None,
            cover: None,
            cover_path: None,
            cover_rx: None,
            fonts_rx: None,
            view: AmbientViewState::default(),
            awake: KeepAwake::new(false),
            started: Instant::now(),
            pointer: None,
            had_focus: false,
            area: None,
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        match self.fonts_rx.as_ref().map(Receiver::try_recv) {
            Some(Ok(defs)) => {
                fonts::install_definitions(ctx, defs);
                self.fonts_rx = None;
                ctx.request_repaint();
            }
            Some(Err(TryRecvError::Disconnected)) => self.fonts_rx = None,
            Some(Err(TryRecvError::Empty)) | None => {}
        }
        theme::sync(ctx, ThemeMode::Dark, Accent::from_key(&self.config.accent).unwrap_or_default());
        if self.read_at.is_none_or(|t| t.elapsed() >= POLL) {
            self.read_at = Some(Instant::now());
            self.now = file::read(&self.data).filter(|n| !n.is_stale(file::unix_ms()));
            self.follow_track(ctx);
        }
        if let Some(cover) = self.cover_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.cover = cover.map(|image| ctx.load_texture("saver_cover", image, egui::TextureOptions::LINEAR));
            self.cover_rx = None;
        }
    }

    fn follow_track(&mut self, ctx: &egui::Context) {
        let id = self.now.as_ref().and_then(|n| n.lyrics);
        if self.lyrics.as_ref().map(|l| l.0) != id {
            self.lyrics = id.map(|id| {
                let timeline = file::read_lyrics(&self.data, id);
                let (lang, instrumental) = timeline.as_ref().map_or((TextLang::Latin, false), |t| {
                    (text::dominant_lang(t.lines().iter().map(|l| l.text.as_str())), desktop_lyrics::is_instrumental(t))
                });
                (id, timeline, lang, instrumental)
            });
        }
        let cover = self.now.as_ref().and_then(|n| n.cover.clone());
        if cover != self.cover_path {
            self.cover_path.clone_from(&cover);
            self.cover = None;
            self.cover_rx = cover.map(|path| {
                let (tx, rx) = channel();
                let ctx = ctx.clone();
                let _ = std::thread::Builder::new().name("cover".into()).spawn(move || {
                    let _ = tx.send(load_cover(&path));
                    ctx.request_repaint();
                });
                rx
            });
        }
    }

    /// The user is back.
    fn woken(&mut self, ctx: &egui::Context) -> bool {
        let (input, pointer, focused) = ctx.input(|i| {
            let input = i.events.iter().any(|e| {
                matches!(e, Event::Key { pressed: true, .. } | Event::Text(_) | Event::PointerButton { pressed: true, .. } | Event::MouseWheel { .. } | Event::Touch { .. })
            });
            (input, i.pointer.latest_pos(), i.viewport().focused)
        });
        let settled = self.started.elapsed() >= GRACE;
        if !settled || self.pointer.is_none() {
            self.pointer = pointer;
        }
        let moved = matches!((self.pointer, pointer), (Some(a), Some(b)) if a.distance(b) > POINTER_SLACK);
        self.had_focus |= focused == Some(true);
        let lost_focus = self.had_focus && focused == Some(false);
        settled && (input || moved || lost_focus)
    }

    /// Draws one frame; `false` when the user is back.
    pub fn frame(&mut self, ui: &mut egui::Ui) -> bool {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        if self.woken(&ctx) {
            return false;
        }
        let settings = self.config.ambient.sanitized();
        self.awake.set(settings.saver_keeps_display_on);
        let blank = NowPlaying::default();
        let now = self.now.as_ref().unwrap_or(&blank);
        let has_track = self.now.is_some();
        let position = now.position_at(file::unix_ms());
        let (timeline, lang, instrumental) = match &self.lyrics {
            Some((_, t, lang, instrumental)) => (t.as_ref(), *lang, *instrumental),
            None => (None, TextLang::Latin, false),
        };
        let revision = now.lyrics.unwrap_or(0);
        let lyrics = desktop_lyrics::lyrics_at(timeline, has_track, instrumental, self.config.karaoke, lang, revision, position);
        let clock = LocalTime::now();
        let tr = Tr::new(if self.config.language == Language::Ja { Lang::Ja } else { Lang::En });
        let props = AmbientProps {
            clock: clock.filter(|_| settings.show_clock),
            minute: minute_count(),
            has_track,
            title: &now.title,
            artist: &now.artist,
            artwork: self.cover.as_ref().map(Tex::from),
            seed: if now.album.is_empty() { &now.title } else { &now.album },
            lyrics: settings.show_lyrics.then_some(lyrics.content),
            playing: now.playing,
            position_ms: position,
            duration_ms: now.duration_ms,
            brightness: settings.brightness,
            accent: Accent::from_key(&self.config.accent).unwrap_or_default(),
            interactive: false,
            notice: None,
            tr,
        };
        let full = ui.max_rect();
        ui.painter().rect_filled(full, 0.0, egui::Color32::BLACK);
        ctx.set_cursor_icon(egui::CursorIcon::None);
        if self.fonts_rx.is_some() {
            // Black instead of boxes for the missing characters.
            ctx.request_repaint_after(Duration::from_millis(50));
            return true;
        }
        let mut part = ui.new_child(egui::UiBuilder::new().max_rect(self.area.unwrap_or(full)));
        ambient_view(&mut part, &props, &mut self.view);

        let next = if now.playing && settings.show_lyrics && lyrics.filling {
            KARAOKE_FRAME
        } else {
            let line = lyrics.to_next_line.filter(|_| now.playing).map_or(POLL, |ms| Duration::from_millis(ms + 5));
            POLL.min(line)
        };
        ctx.request_repaint_after(next);
        true
    }
}

impl eframe::App for SaverApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if !self.frame(ui) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        startup_cloak::reveal_when_ready(&ctx);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 1.0]
    }
}

fn load_cover(path: &Path) -> Cover {
    let image = image::open(path).map_err(|err| tracing::debug!("cover {}: {err}", path.display())).ok()?;
    let image = image.thumbnail(COVER_PX, COVER_PX).to_rgba8();
    Some(egui::ColorImage::from_rgba_unmultiplied([image.width() as usize, image.height() as usize], &image))
}

#[cfg(test)]
#[path = "saver_tests.rs"]
mod tests;
