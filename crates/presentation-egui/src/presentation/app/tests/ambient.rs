//! The always-on display in the real app: entering and leaving, keys, window size, display.

use eframe::egui::{self, Event, Key, Modifiers, PointerButton, ViewportCommand, ViewportId};
use lrc_player_application::infrastructure::lyrics::LyricsTimeline;
use lrc_player_domain::model::PlaybackState;
use std::time::Duration;

use super::super::Modal;
use super::shell_input::T;
use crate::presentation::ui::{views::ambient::DRIFT_FRAME, Page, SleepTimerChoice};

/// One frame at a window size; returns the commands sent to the window.
fn frame(t: &mut T, size: [f32; 2], fullscreen: bool, events: Vec<Event>) -> Vec<ViewportCommand> {
    let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, size.into());
    let mut raw = egui::RawInput { screen_rect: Some(rect), events, ..Default::default() };
    let vp = raw.viewports.entry(ViewportId::ROOT).or_default();
    (vp.fullscreen, vp.inner_rect, vp.outer_rect) = (Some(fullscreen), Some(rect), Some(rect));
    let mut fr = eframe::Frame::_new_kittest();
    let app = &mut t.app;
    let out = t.ctx.run_ui(raw, |ui| {
        eframe::App::logic(app, ui.ctx(), &mut fr);
        eframe::App::ui(app, ui, &mut fr);
    });
    out.viewport_output.into_iter().filter(|(id, _)| *id == ViewportId::ROOT).flat_map(|(_, o)| o.commands).collect()
}

fn key(key: Key, modifiers: Modifiers) -> Vec<Event> {
    [true, false].map(|pressed| Event::Key { key, physical_key: None, pressed, repeat: false, modifiers }).to_vec()
}

const WINDOW: [f32; 2] = [1000.0, 700.0];
const SCREEN: [f32; 2] = [1920.0, 1080.0];

/// In the mode, with the window full screen.
fn shown() -> T {
    let mut t = T::new();
    frame(&mut t, WINDOW, false, vec![]);
    let sent = frame(&mut t, WINDOW, false, key(Key::F11, Modifiers::NONE));
    assert!(sent.contains(&ViewportCommand::Fullscreen(true)), "{sent:?}");
    frame(&mut t, SCREEN, true, vec![]);
    assert!(t.app.ui.ambient.is_active() && t.app.ui.ambient.awake.is_on());
    t
}

#[test]
fn f11_and_esc_enter_and_leave() {
    for leave in [Key::F11, Key::Escape] {
        let mut t = shown();
        let sent = frame(&mut t, SCREEN, true, key(leave, Modifiers::NONE));
        assert!(sent.contains(&ViewportCommand::Fullscreen(false)), "{leave:?}: {sent:?}");
        assert!(!t.app.ui.ambient.is_active());
        frame(&mut t, WINDOW, false, vec![]);
        assert!(!t.app.ui.ambient.awake.is_on(), "the display may turn off again");
    }
}

#[test]
fn a_double_click_and_the_window_manager_leave_too() {
    let mut t = shown();
    let pos = egui::pos2(300.0, 300.0);
    let press = |pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
    frame(&mut t, SCREEN, true, vec![Event::PointerMoved(pos)]);
    frame(&mut t, SCREEN, true, vec![press(true), press(false)]);
    assert!(t.app.ui.ambient.is_active(), "one click only shows the controls");
    frame(&mut t, SCREEN, true, vec![press(true), press(false)]);
    assert!(!t.app.ui.ambient.is_active());

    let mut t = shown();
    frame(&mut t, WINDOW, false, vec![]);
    assert!(!t.app.ui.ambient.is_active());
}

#[test]
fn a_window_that_was_full_screen_stays_so() {
    let mut t = T::new();
    frame(&mut t, SCREEN, true, vec![]);
    let sent = frame(&mut t, SCREEN, true, key(Key::F11, Modifiers::NONE));
    assert!(t.app.ui.ambient.is_active() && !sent.iter().any(|c| matches!(c, ViewportCommand::Fullscreen(_))));
    let sent = frame(&mut t, SCREEN, true, key(Key::Escape, Modifiers::NONE));
    assert!(!t.app.ui.ambient.is_active() && !sent.iter().any(|c| matches!(c, ViewportCommand::Fullscreen(_))));
}

/// The size of the screen is not taken for the size of the window at the next start.
#[test]
fn the_window_size_is_kept() {
    let mut t = shown();
    let saved = t.app.ui.window.unwrap();
    assert_eq!([saved.width, saved.height], WINDOW);
    frame(&mut t, SCREEN, true, key(Key::Escape, Modifiers::NONE));
    // The window is still large for a moment.
    frame(&mut t, SCREEN, false, vec![]);
    let saved = t.app.ui.window.unwrap();
    assert_eq!([saved.width, saved.height], WINDOW);
}

/// Playback keys work, keys of the hidden shell do not.
#[test]
fn only_playback_keys_work() {
    let mut t = shown();
    let (page, volume) = (t.app.ui.page, t.app.volume);
    frame(&mut t, SCREEN, true, key(Key::ArrowDown, Modifiers::NONE));
    assert!(t.app.volume < volume);
    for (k, m) in [(Key::F, Modifiers::COMMAND), (Key::Comma, Modifiers::COMMAND), (Key::L, Modifiers::COMMAND), (Key::U, Modifiers::COMMAND)] {
        frame(&mut t, SCREEN, true, key(k, m));
    }
    assert!(t.app.ui.ambient.is_active());
    assert_eq!((t.app.ui.page, t.app.ui.right_panel), (page, None));
}

/// F11 waits while a dialog asks something.
#[test]
fn not_over_a_dialog() {
    let mut t = T::new();
    t.app.navigate(Page::Library);
    t.app.ui.modal = Some(Modal::ClearLibrary);
    frame(&mut t, WINDOW, false, vec![]);
    frame(&mut t, WINDOW, false, key(Key::F11, Modifiers::NONE));
    assert!(!t.app.ui.ambient.is_active());
}

#[test]
fn the_display_may_turn_off_after_the_sleep_timer_or_when_set_so() {
    let mut t = shown();
    t.app.playback_state = PlaybackState::Playing;
    t.app.play_path = "a.mp3".into();
    t.app.set_sleep_timer(SleepTimerChoice::Minutes(0));
    frame(&mut t, SCREEN, true, vec![]);
    assert!(t.app.ui.ambient.is_active() && !t.app.ui.ambient.awake.is_on());
    frame(&mut t, SCREEN, true, vec![Event::PointerMoved(egui::pos2(5.0, 5.0))]);
    assert!(t.app.ui.ambient.awake.is_on(), "someone is there again");
    t.app.config.ambient.keep_display_on = false;
    frame(&mut t, SCREEN, true, vec![]);
    assert!(!t.app.ui.ambient.awake.is_on());
}

/// Frames only as often as something moves.
#[test]
fn frame_rate() {
    let mut t = shown();
    t.app.playback_state = PlaybackState::Paused;
    assert!(t.app.ambient_tick().is_some_and(|d| d > Duration::ZERO && d <= DRIFT_FRAME), "the drift goes on");
    t.app.ui.ambient.fall_asleep();
    assert!(t.app.ambient_tick().is_some_and(|d| d <= Duration::from_secs(1)));
    // Off the pixel grid only while it is shown.
    let rounded = |t: &T| t.ctx.tessellation_options(|o| o.round_text_to_pixels && o.round_rects_to_pixels);
    assert!(!rounded(&t));
    t.app.playback_state = PlaybackState::Playing;
    assert!(t.app.ambient_tick().is_some_and(|d| d <= Duration::from_secs(1)));
    t.app.loaded_timeline = Some(LyricsTimeline::parse("[00:01.00]<00:01.00>one <00:03.00>two\n[00:05.00]plain\n[00:05.40]next\n"));
    t.app.play_position_ms = 2_000;
    assert_eq!(t.app.ambient_tick(), None, "a line is filling");
    t.app.play_position_ms = 5_100;
    assert!(t.app.ambient_tick().is_some_and(|d| d <= Duration::from_millis(305)), "in time for the next line");
    t.app.play_position_ms = 2_000;
    t.app.config.ambient.show_lyrics = false;
    assert!(t.app.ambient_tick().is_some(), "no line on screen");
    frame(&mut t, SCREEN, true, key(Key::F11, Modifiers::NONE));
    assert!(!t.app.ui.ambient.is_active() && rounded(&t));
}

/// Every new track changes the sides, a pause or the same track again does not.
#[test]
fn tracks_are_counted_for_the_sides() {
    let mut t = T::new();
    let mut play = |path: &str| {
        t.app.play_path = path.into();
        t.app.track_no()
    };
    assert_eq!([play(""), play("a"), play("a"), play("b"), play(""), play("b"), play("a")], [0, 0, 0, 1, 1, 1, 2]);
}
