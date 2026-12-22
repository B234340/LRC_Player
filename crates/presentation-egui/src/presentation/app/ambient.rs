//! The always-on display (`ui/views/ambient.rs`): the main window goes full screen and shows
//! clock, lyrics and track instead of the shell, and the display is kept on.
//!
//! It is not a lock: anyone at the computer can leave it. While the session is locked, the
//! window is minimized or on another virtual desktop the display may turn off as usual, and
//! after the sleep timer has paused the music too (until the next key, click or mouse move).

use std::time::{Duration, Instant};

use eframe::egui::{self, Event, Key, ViewportCommand};
use lrc_player_application::infrastructure::lyrics::LyricsTimeline;
use lrc_player_domain::model::PlaybackState;

use super::{desktop_lyrics, keep_awake::KeepAwake, lyrics::lyric_lines, GuiApp};
use crate::presentation::local_time::LocalTime;
use crate::presentation::ui::{
    shortcuts,
    text::TextLang,
    views::ambient::{ambient_view, set_smooth_drift, AmbientAction, AmbientLyrics, AmbientProps, AmbientViewState, DRIFT_FRAME},
    UiAction,
};

/// The progress bar moves at least this often, also after the sleep timer (no smooth drift then).
const PROGRESS_TICK: Duration = Duration::from_secs(1);
/// The window size is not saved for this long after leaving: it may still be the full screen's.
const RESTORE_TIME: Duration = Duration::from_secs(1);

pub(crate) struct Ambient {
    active: bool,
    pub(crate) view: AmbientViewState,
    /// The window was full screen before (macOS), so leaving keeps it.
    keep_fullscreen: bool,
    /// The window has become full screen since (then leaving that by other means ends the mode).
    reached_fullscreen: bool,
    left_at: Option<Instant>,
    /// The sleep timer has paused the music: the display may turn off.
    asleep: bool,
    pub(crate) awake: KeepAwake,
    /// Track last seen, and how many there have been.
    track: (String, u64),
    /// "Instrumental" of the lyrics with this revision.
    instrumental: Option<(u64, bool)>,
}

impl Ambient {
    pub(crate) fn new(system: bool) -> Self {
        Self {
            active: false,
            view: AmbientViewState::default(),
            keep_fullscreen: false,
            reached_fullscreen: false,
            left_at: None,
            asleep: false,
            awake: KeepAwake::new(system),
            track: Default::default(),
            instrumental: None,
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active
    }

    /// The window has (or may still have) the size of the full screen.
    pub(crate) fn owns_window_size(&self) -> bool {
        self.active || self.left_at.is_some_and(|t| t.elapsed() < RESTORE_TIME)
    }

    #[cfg(test)]
    pub(crate) fn set_track_no(&mut self, no: u64) {
        self.track.1 = no;
    }

    /// The sleep timer paused the music.
    pub(crate) fn fall_asleep(&mut self) {
        self.asleep = true;
    }
}

/// What the keys may do while nothing else is on screen.
fn allowed(action: &UiAction) -> bool {
    matches!(
        action,
        UiAction::PlayPause | UiAction::Previous | UiAction::Next | UiAction::SeekRelative(_) | UiAction::StepVolume(_) | UiAction::ToggleMute | UiAction::ToggleAmbient
    )
}

impl GuiApp {
    pub(crate) fn toggle_ambient(&mut self, ctx: &egui::Context) {
        if self.ui.ambient.active {
            self.leave_ambient(ctx);
        } else {
            self.enter_ambient(ctx);
        }
    }

    fn enter_ambient(&mut self, ctx: &egui::Context) {
        // The keys work without a click first, and no menu is left open for later.
        egui::Popup::close_all(ctx);
        ctx.memory_mut(|m| {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        });
        let fullscreen = ctx.input(|i| i.viewport().fullscreen).unwrap_or(false);
        let a = &mut self.ui.ambient;
        a.active = true;
        set_smooth_drift(ctx, true);
        a.asleep = false;
        a.view = AmbientViewState::default();
        a.keep_fullscreen = fullscreen;
        a.reached_fullscreen = false;
        if !fullscreen {
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(true));
        }
        ctx.request_repaint();
    }

    fn leave_ambient(&mut self, ctx: &egui::Context) {
        let a = &mut self.ui.ambient;
        a.active = false;
        set_smooth_drift(ctx, false);
        // (frees the covers it keeps)
        a.view = AmbientViewState::default();
        a.left_at = Some(Instant::now());
        if !a.keep_fullscreen {
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
        }
        ctx.request_repaint();
    }

    /// How many tracks have played (also while the mode is off, for the screen saver).
    pub(crate) fn track_no(&mut self) -> u64 {
        let (path, count) = &mut self.ui.ambient.track;
        if !self.play_path.is_empty() && *path != self.play_path {
            // (the first one keeps the usual sides)
            *count += u64::from(!path.is_empty());
            path.clone_from(&self.play_path);
        }
        *count
    }

    /// Takes the place of the shell while the mode is on.
    pub(crate) fn ambient_ui(&mut self, ui: &mut egui::Ui) {
        super::window_scale::fit_fullscreen();
        let ctx = ui.ctx().clone();
        let tr = self.tr();
        let mut actions: Vec<UiAction> = shortcuts::global_shortcuts(&ctx).into_iter().filter(allowed).collect();
        let (esc, fullscreen, input) = ctx.input(|i| {
            let input = i.events.iter().any(|e| matches!(e, Event::PointerMoved(_) | Event::PointerButton { .. } | Event::Key { .. }));
            (i.key_pressed(Key::Escape), i.viewport().fullscreen, input)
        });
        self.ui.ambient.asleep &= !input;

        // Left by the window manager (e.g. the green button on macOS).
        self.ui.ambient.reached_fullscreen |= fullscreen == Some(true);
        let left = self.ui.ambient.reached_fullscreen && fullscreen == Some(false);

        self.refresh_ambient_lyrics();
        let track_no = self.track_no();
        let settings = self.config.ambient.sanitized();
        let has_track = !self.play_path.is_empty();
        let (title, artist) = (self.current_title(), self.play_artist.clone().unwrap_or_default());
        let album = self.play_album.clone().unwrap_or_default();
        let seed = if album.is_empty() { title.clone() } else { album.clone() };
        let notice = self.ui.show_volume_until.is_some_and(|t| Instant::now() < t).then(|| {
            if self.muted { tr.t("ambient.muted").to_owned() } else { tr.f("ambient.volume", &[&(self.volume * 100.0).round()]) }
        });
        if let Some(until) = self.ui.show_volume_until {
            ctx.request_repaint_after(until.saturating_duration_since(Instant::now()));
        }
        let instrumental = self.ui.ambient.instrumental.is_some_and(|(_, i)| i);
        // Sharper cover on a large screen (size of the last frame), as on the Now Playing page.
        let hires = match &self.play_artwork_handle {
            Some(_) if has_track => self.artwork.play_artwork_hires(&self.play_path, self.ui.ambient.view.wanted_art_px),
            _ => None,
        };
        let mut view = std::mem::take(&mut self.ui.ambient.view);
        let timeline = self.ambient_timeline().filter(|_| settings.show_lyrics && !instrumental);
        let lines = timeline.map(|t| lyric_lines(t, self.config.karaoke));
        let position = timeline.and_then(|t| t.position_at(self.play_position_ms));
        let props = AmbientProps {
            clock: settings.show_clock.then(LocalTime::now).flatten(),
            minutes: minutes(),
            has_track,
            track_no,
            title: &title,
            artist: &artist,
            album: &album,
            artwork: hires.as_ref().or(self.play_artwork_handle.as_ref()),
            backdrop: self.play_backdrop_handle.as_ref(),
            black: !settings.show_backdrop,
            seed: &seed,
            lyrics: lines.as_ref().map(|lines| AmbientLyrics { lines, revision: self.lyrics_revision, position, scale: settings.lyrics_scale }),
            playing: self.is_playing(),
            position_ms: self.play_position_ms,
            duration_ms: self.play_duration_ms.unwrap_or(0),
            brightness: settings.brightness,
            interactive: true,
            notice: notice.as_deref(),
            tr,
        };
        let clicked = ambient_view(ui, &props, &mut view);
        self.ui.ambient.view = view;
        let mut leave = esc || left;
        for action in clicked {
            match action {
                AmbientAction::Exit => leave = true,
                AmbientAction::Previous => actions.push(UiAction::Previous),
                AmbientAction::PlayPause => actions.push(UiAction::PlayPause),
                AmbientAction::Next => actions.push(UiAction::Next),
            }
        }
        self.dispatch_all(&ctx, actions);
        if leave && self.ui.ambient.active {
            self.leave_ambient(&ctx);
        }
    }

    fn ambient_timeline(&self) -> Option<&LyricsTimeline> {
        self.loaded_timeline.as_ref().filter(|t| !t.is_empty())
    }

    fn refresh_ambient_lyrics(&mut self) {
        let revision = self.lyrics_revision;
        if self.ui.ambient.instrumental.is_none_or(|(r, _)| r != revision) {
            self.ui.ambient.instrumental = Some((revision, self.ambient_timeline().is_some_and(desktop_lyrics::is_instrumental)));
        }
    }

    /// Keeps the display on while the mode can be seen.
    pub(crate) fn sync_keep_awake(&mut self, ctx: &egui::Context) {
        let a = &self.ui.ambient;
        let on = a.active && !a.asleep && self.config.ambient.keep_display_on && !Self::window_hidden(ctx);
        self.ui.ambient.awake.set(on);
    }

    /// When the mode needs its next frame: `None` = at the karaoke frame rate.
    pub(crate) fn ambient_tick(&self) -> Option<Duration> {
        let minute = LocalTime::now().map_or(Duration::from_secs(60), LocalTime::to_next_minute);
        let tick = minute.min(if self.ui.ambient.asleep { PROGRESS_TICK } else { DRIFT_FRAME });
        if self.playback_state != PlaybackState::Playing {
            return Some(tick);
        }
        let Some(t) = self.ambient_timeline().filter(|_| self.config.ambient.show_lyrics) else { return Some(tick) };
        let now = desktop_lyrics::lyrics_at(Some(t), true, false, self.config.karaoke, TextLang::Latin, 0, self.play_position_ms);
        if now.filling {
            return None;
        }
        Some(now.to_next_line.map_or(tick, |ms| tick.min(Duration::from_millis(ms + 5))))
    }
}

/// Minutes since 1970, with the fraction.
pub(crate) fn minutes() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64() / 60.0)
}
