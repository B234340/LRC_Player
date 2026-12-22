//! Keys, mouse buttons and window sizes in the real app: what reaches the global shortcuts,
//! and how the window is divided.

use eframe::egui::{self, Event, Key, Modifiers, PointerButton};
use lrc_player_application::dto::StateDto;

use super::super::{AppOptions, GuiApp};
use crate::presentation::ui::shell::{PanelPlace, MIN_WINDOW_SIZE};
use crate::presentation::ui::views::lyric_editor::LyricEditorAction;
use crate::presentation::ui::{Page, RightPanel, UiAction};

pub(super) struct T {
    pub(super) _dir: tempfile::TempDir,
    pub(super) ctx: egui::Context,
    pub(super) app: GuiApp,
    size: egui::Vec2,
}

impl T {
    pub(super) fn new() -> Self {
        Self::with_state(StateDto::default())
    }

    pub(super) fn with_state(state: StateDto) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let app = GuiApp::with_options(
            &ctx,
            AppOptions { persist: false, engine: false, meta_path: Some(dir.path().join("meta_cache.db")), state: Some(state), load_fonts: false, media_controls: false, ..Default::default() },
        );
        Self { _dir: dir, ctx, app, size: egui::vec2(1280.0, 800.0) }
    }

    /// One frame with these events.
    pub(super) fn frame(&mut self, events: Vec<Event>) {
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

    pub(super) fn mouse(&mut self, pos: egui::Pos2, button: PointerButton) {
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
    t.app.navigate(Page::Folders); // (a page without a search field)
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
    assert_eq!(t.app.ui.page, Page::Folders);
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

impl T {
    /// (sidebar folded, panel over the page) as drawn at this window width.
    fn layout_at(&mut self, width: f32) -> (bool, bool) {
        self.size = egui::vec2(width, 700.0);
        self.frame(vec![]);
        self.frame(vec![]);
        let a = self.app.ui.arrangement;
        (a.sidebar_collapsed, a.panel == PanelPlace::Over)
    }

    fn act(&mut self, action: UiAction) {
        self.app.dispatch(&self.ctx, action);
    }
}

/// Small window with the right panel open: the sidebar folds, then the panel lies over the
/// page. The saved settings stay, and closing the panel or a larger window brings all back.
#[test]
fn a_small_window_folds_the_sidebar_and_lays_the_panel_over_the_page() {
    let min_w = MIN_WINDOW_SIZE[0];
    for collapsed in [false, true] {
        let mut t = T::with_state(StateDto { sidebar_collapsed: collapsed, ..Default::default() });
        assert_eq!(t.layout_at(min_w), (collapsed, false), "no panel");
        for panel in [RightPanel::Queue, RightPanel::Lyrics] {
            t.act(UiAction::ToggleRightPanel(panel));
            assert_eq!(t.layout_at(min_w), (true, true));
            assert_eq!(t.layout_at(900.0), (true, false));
            assert_eq!(t.layout_at(1280.0), (collapsed, false));
            t.layout_at(min_w);
            let state = t.app.build_state_dto();
            assert_eq!((state.sidebar_collapsed, state.side_panel_expanded), (collapsed, !collapsed));
            assert!(state.right_panel.is_some());
        }
        t.act(UiAction::ToggleRightPanel(RightPanel::Lyrics));
        assert_eq!(t.layout_at(min_w), (collapsed, false), "closed: as before");
    }
}

/// The sidebar's own button works where it was folded for lack of room, and only it changes
/// the setting.
#[test]
fn the_sidebar_can_be_unfolded_in_a_small_window() {
    let mut t = T::new();
    t.act(UiAction::ToggleRightPanel(RightPanel::Queue));
    assert_eq!(t.layout_at(900.0), (true, false));
    // (the button is at the bottom of the sidebar, above the transport bar)
    let toggle = egui::pos2(36.0, 700.0 - 76.0 - 27.0);
    t.mouse(toggle, PointerButton::Primary);
    assert_eq!(t.layout_at(900.0), (false, true), "unfolded: the panel makes way");
    assert!(!t.app.ui.sidebar.collapsed);
    t.mouse(toggle, PointerButton::Primary);
    assert_eq!(t.layout_at(900.0), (true, false));
    assert!(t.app.ui.sidebar.collapsed, "folded by hand: the setting");
    assert_eq!(t.layout_at(1280.0), (true, false));
}

/// Clicks on the panel over the page do not reach the page.
#[test]
fn the_page_under_the_panel_gets_no_clicks() {
    let mut t = T::new();
    let tracks: Vec<String> = (0..30).map(|i| t._dir.path().join(format!("{i}.flac")).to_string_lossy().into_owned()).collect();
    let id = t.app.create_playlist("List", tracks).unwrap();
    t.act(UiAction::OpenPlaylist(id));
    t.layout_at(MIN_WINDOW_SIZE[0]);
    let pos = egui::pos2(560.0, 420.0);
    t.act(UiAction::ToggleRightPanel(RightPanel::Lyrics));
    t.layout_at(MIN_WINDOW_SIZE[0]);
    t.mouse(pos, PointerButton::Primary);
    assert!(t.app.ui.detail_table.selected.is_empty());
    // Ctrl+F: the field it goes to would be covered.
    let page = t.app.ui.playlist_detail.clone().unwrap();
    t.key(Key::F, Modifiers::COMMAND);
    t.layout_at(MIN_WINDOW_SIZE[0]);
    assert_eq!((t.app.ui.page, t.app.ui.right_panel), (Page::Library, None));
    t.act(UiAction::OpenPlaylist(page));
    t.layout_at(MIN_WINDOW_SIZE[0]);
    t.mouse(pos, PointerButton::Primary);
    assert_eq!(t.app.ui.detail_table.selected.len(), 1, "the row is there");
}

/// The lyric timing editor is a page too; a panel that was open does not cover it unasked.
#[test]
fn the_timing_editor_gets_its_room() {
    let mut t = T::new();
    let min_w = MIN_WINDOW_SIZE[0];
    let track = t._dir.path().join("song.flac");
    std::fs::write(track.with_extension("lrc"), "[00:01.00]one\n").unwrap();
    t.act(UiAction::PlayTracks { paths: vec![track.clone()], start: 0 });
    t.app.lyrics_discovered_for = t.app.play_path.clone();
    t.app.set_lyrics_candidates(lrc_player_application::infrastructure::lyrics::Lyrics::rank_candidates([track.with_extension("lrc")]));
    t.act(UiAction::ToggleRightPanel(RightPanel::Lyrics));
    assert_eq!(t.layout_at(min_w), (true, true));

    t.act(UiAction::LyricEditor(LyricEditorAction::Open));
    assert!(t.app.ui.lyric_editor.is_some());
    assert!(!t.layout_at(min_w).0, "the waiting panel takes no room");
    assert_eq!(t.app.shown_right_panel(), None);
    assert_eq!(t.layout_at(1000.0), (true, false));
    assert_eq!(t.app.shown_right_panel(), Some(RightPanel::Lyrics), "room beside the editor");
    t.layout_at(min_w);
    t.act(UiAction::ToggleRightPanel(RightPanel::Lyrics));
    assert_eq!(t.layout_at(min_w), (true, true));
    assert_eq!(t.app.shown_right_panel(), Some(RightPanel::Lyrics), "asked for: one press shows it");
    t.act(UiAction::ToggleRightPanel(RightPanel::Lyrics));
    assert_eq!((t.layout_at(min_w), t.app.ui.right_panel), ((false, false), None));

    // Leaving: the panel is back as it was.
    t.act(UiAction::LyricEditor(LyricEditorAction::Close));
    t.act(UiAction::ToggleRightPanel(RightPanel::Queue));
    t.act(UiAction::LyricEditor(LyricEditorAction::Open));
    assert_eq!((t.layout_at(min_w).0, t.app.shown_right_panel()), (false, None));
    t.act(UiAction::LyricEditor(LyricEditorAction::Close));
    assert_eq!((t.layout_at(min_w), t.app.shown_right_panel()), ((true, true), Some(RightPanel::Queue)));
}

/// Ctrl+F in the timing editor leads to a page that needs less room: the panel stays where it
/// fits beside that page.
#[test]
fn search_from_the_timing_editor_keeps_a_panel_that_fits() {
    let mut t = T::new();
    let track = t._dir.path().join("song.flac");
    std::fs::write(track.with_extension("lrc"), "[00:01.00]one\n").unwrap();
    t.act(UiAction::PlayTracks { paths: vec![track.clone()], start: 0 });
    t.app.lyrics_discovered_for = t.app.play_path.clone();
    t.app.set_lyrics_candidates(lrc_player_application::infrastructure::lyrics::Lyrics::rank_candidates([track.with_extension("lrc")]));
    t.act(UiAction::ToggleRightPanel(RightPanel::Queue));
    for (width, kept) in [(860.0, Some(RightPanel::Queue)), (MIN_WINDOW_SIZE[0], None)] {
        t.act(UiAction::LyricEditor(LyricEditorAction::Open));
        t.layout_at(width);
        assert_eq!(t.app.shown_right_panel(), None, "it waits");
        t.act(UiAction::FocusSearch);
        t.layout_at(width);
        assert_eq!((t.app.ui.page, t.app.ui.lyric_editor.is_none()), (Page::Library, true));
        assert_eq!((t.app.shown_right_panel(), t.app.build_state_dto().right_panel.is_some()), (kept, kept.is_some()), "{width}");
    }
}

/// The toast of a switch leaves the controls free that are needed next.
#[test]
fn a_toast_does_not_cover_the_lyrics_controls() {
    let mut t = T::new();
    let track = t._dir.path().join("song.flac");
    std::fs::write(track.with_extension("lrc"), "[00:01.00]one\n").unwrap();
    t.act(UiAction::PlayTracks { paths: vec![track.clone()], start: 0 });
    t.app.lyrics_discovered_for = t.app.play_path.clone();
    t.app.set_lyrics_candidates(lrc_player_application::infrastructure::lyrics::Lyrics::rank_candidates([track.with_extension("lrc")]));
    t.app.ui.toasts = Default::default();
    t.app.toast_info("x".into());
    // Bottom of the toast, from the bottom of the window.
    let below = |t: &mut T, width: f32| {
        t.layout_at(width);
        t.layout_at(width);
        700.0 - t.ctx.memory(|m| m.area_rect(egui::Id::new("lrc_ui_toasts"))).unwrap().bottom()
    };
    let plain = below(&mut t, 1280.0);
    t.act(UiAction::ToggleRightPanel(RightPanel::Lyrics));
    for width in [1280.0, MIN_WINDOW_SIZE[0]] {
        assert!(below(&mut t, width) > plain + 25.0, "above the bar");
    }
    t.act(UiAction::ToggleRightPanel(RightPanel::Lyrics));
    assert_eq!(below(&mut t, 1280.0), plain);
}
