//! Keys, mouse buttons and window sizes in the real app: what reaches the global shortcuts,
//! and how the window is divided.

use eframe::egui::{self, Event, Key, Modifiers, PointerButton};
use lrc_player_application::dto::StateDto;

use super::super::{AppOptions, GuiApp};
use crate::presentation::ui::{Page, RightPanel, UiAction};

struct T {
    _dir: tempfile::TempDir,
    ctx: egui::Context,
    app: GuiApp,
    size: egui::Vec2,
}

impl T {
    fn new() -> Self {
        Self::with_state(StateDto::default())
    }

    fn with_state(state: StateDto) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let app = GuiApp::with_options(
            &ctx,
            AppOptions { persist: false, engine: false, meta_path: Some(dir.path().join("meta_cache.db")), state: Some(state), load_fonts: false, media_controls: false, ..Default::default() },
        );
        Self { _dir: dir, ctx, app, size: egui::vec2(1280.0, 800.0) }
    }

    /// One frame with these events.
    fn frame(&mut self, events: Vec<Event>) {
        let screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size));
        let mut frame = eframe::Frame::_new_kittest();
        let app = &mut self.app;
        let _ = self.ctx.run_ui(egui::RawInput { screen_rect, events, ..Default::default() }, |ui| {
            eframe::App::logic(app, ui.ctx(), &mut frame);
            eframe::App::ui(app, ui, &mut frame);
        });
    }

    fn key(&mut self, key: Key, modifiers: Modifiers) {
        self.frame([true, false].map(|pressed| Event::Key { key, physical_key: None, pressed, repeat: false, modifiers }).to_vec());
    }

    fn mouse(&mut self, pos: egui::Pos2, button: PointerButton) {
        let press = |pressed| Event::PointerButton { pos, button, pressed, modifiers: Modifiers::NONE };
        self.frame(vec![Event::PointerMoved(pos)]);
        self.frame(vec![press(true)]);
        self.frame(vec![press(false)]);
    }
}

const CMD_SHIFT: Modifiers = Modifiers { shift: true, ..Modifiers::COMMAND };
const CMD_ALT: Modifiers = Modifiers { alt: true, ..Modifiers::COMMAND };

/// Clicking a row gives the list the focus: the shortcuts work from there, and Space and the
/// arrows keep doing what they do in a list.
#[test]
fn shortcuts_work_after_a_click_on_a_row() {
    let mut t = T::new();
    let tracks: Vec<std::path::PathBuf> = ["a", "b", "c"].map(|n| t._dir.path().join(format!("{n}.flac"))).to_vec();
    t.app.dispatch(&t.ctx, UiAction::PlayTracks { paths: tracks.clone(), start: 1 });
    let id = t.app.create_playlist("List", tracks.iter().map(|p| p.to_string_lossy().into_owned()).collect()).unwrap();
    // The list keeps the focus while its row is there; every step starts from it.
    let open = |t: &mut T| {
        t.app.navigate(Page::Albums);
        t.app.open_playlist(id.clone());
        t.frame(vec![]);
        t.frame(vec![]);
        for y in (150..500).step_by(20) {
            t.mouse(egui::pos2(500.0, y as f32), PointerButton::Primary);
            if !t.app.ui.detail_table.selected.is_empty() {
                break;
            }
        }
        assert!(t.ctx.memory(|m| m.focused().is_some()) && !t.ctx.text_edit_focused(), "the list has the focus");
    };

    open(&mut t);
    t.key(Key::M, Modifiers::NONE);
    assert!(t.app.muted);
    t.key(Key::ArrowRight, Modifiers::SHIFT);
    assert_eq!(t.app.current_queue_index, Some(2));
    t.key(Key::ArrowLeft, Modifiers::SHIFT);
    assert_eq!(t.app.current_queue_index, Some(1));
    t.key(Key::L, Modifiers::COMMAND);
    assert_eq!(t.app.ui.right_panel, Some(RightPanel::Lyrics));
    t.key(Key::L, CMD_SHIFT);
    assert!(t.app.config.desktop_lyrics.enabled);
    assert_eq!(t.app.ui.right_panel, Some(RightPanel::Lyrics), "not Ctrl+L as well");
    t.key(Key::L, CMD_ALT);
    assert!(t.app.config.desktop_lyrics.locked);
    let volume = t.app.volume;
    t.key(Key::ArrowDown, Modifiers::NONE);
    assert_eq!(t.app.volume, volume, "the arrows belong to the list");

    t.key(Key::ArrowLeft, Modifiers::ALT);
    assert_eq!(t.app.ui.page, Page::Albums);
    for (key, page) in [(Key::U, Page::Queue), (Key::Comma, Page::Settings), (Key::F, Page::Library)] {
        open(&mut t);
        t.key(key, Modifiers::COMMAND);
        assert_eq!(t.app.ui.page, page);
    }
    open(&mut t);
    t.mouse(egui::pos2(640.0, 60.0), PointerButton::Extra1);
    assert_eq!(t.app.ui.page, Page::Albums);
}

/// While a text field has the focus only the mouse's back button is taken.
#[test]
fn typing_in_the_search_field_triggers_no_shortcut() {
    let mut t = T::new();
    t.app.navigate(Page::Albums);
    t.key(Key::F, Modifiers::COMMAND);
    t.frame(vec![]);
    assert!(t.app.ui.page == Page::Library && t.ctx.text_edit_focused());
    t.frame(vec![Event::Text("m".into()), Event::Key { key: Key::M, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }]);
    assert_eq!((t.app.muted, t.app.ui.library_query.as_str()), (false, "m"));
    for key in [Key::Comma, Key::U, Key::L] {
        t.key(key, Modifiers::COMMAND);
    }
    t.key(Key::L, CMD_SHIFT);
    t.key(Key::ArrowLeft, Modifiers::ALT);
    assert_eq!((t.app.ui.page, t.app.ui.right_panel, t.app.config.desktop_lyrics.enabled), (Page::Library, None, false));
    assert!(t.ctx.text_edit_focused());
    t.mouse(egui::pos2(640.0, 60.0), PointerButton::Extra1);
    assert_eq!(t.app.ui.page, Page::Albums);
}

/// Wheel and arrow keys start from the stored volume, muted or not: up unmutes, down stays
/// muted. The new value is shown for a moment.
#[test]
fn volume_steps_keep_the_volume_from_before_mute() {
    let mut t = T::new();
    t.frame(vec![]);
    let over_slider = egui::pos2(t.size.x - 60.0, t.size.y - 38.0);
    let wheel = |t: &mut T, notches: f32| {
        t.frame(vec![Event::PointerMoved(over_slider)]);
        t.frame(vec![Event::MouseWheel { unit: egui::MouseWheelUnit::Line, delta: egui::vec2(0.0, notches), phase: egui::TouchPhase::Move, modifiers: Modifiers::NONE }]);
    };
    let step = |t: &mut T, by_wheel: bool, up: bool| match (by_wheel, up) {
        (true, _) => wheel(t, if up { 1.0 } else { -1.0 }),
        (false, true) => t.key(Key::ArrowUp, Modifiers::NONE),
        (false, false) => t.key(Key::ArrowDown, Modifiers::NONE),
    };
    let near = |t: &T, volume: f32| assert!((t.app.volume - volume).abs() < 1e-4, "{} != {volume}", t.app.volume);
    for by_wheel in [true, false] {
        t.app.set_volume(0.6);
        t.app.set_muted(true);
        step(&mut t, by_wheel, false);
        near(&t, 0.55);
        assert!(t.app.muted, "quieter: stays muted");
        step(&mut t, by_wheel, true);
        near(&t, 0.6);
        assert!(!t.app.muted, "louder: unmuted");
        step(&mut t, by_wheel, true);
        near(&t, 0.65);
        step(&mut t, by_wheel, false);
        near(&t, 0.6);
        assert!(!t.app.muted);
        assert!(t.app.ui.show_volume_until.is_some_and(|t| t > std::time::Instant::now()));
        t.app.ui.show_volume_until = None;
    }
}
