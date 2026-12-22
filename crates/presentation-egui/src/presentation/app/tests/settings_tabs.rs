//! The tabs of the Settings page (`app/pages/settings_tabs.rs`).

use eframe::egui::{accesskit::Role, pos2, vec2, Event, Modifiers, MouseWheelUnit, TouchPhase, Vec2};
use egui_kittest::{kittest::Queryable, Harness};

use super::super::{pages::SettingsSection, GuiApp};
use super::test_app;
use crate::presentation::ui::{shell::MIN_WINDOW_SIZE, Page, Tr};

type H<'a> = Harness<'a, Option<GuiApp>>;

fn settings<'a>(dir: &std::path::Path, size: Vec2) -> H<'a> {
    let mut h = Harness::builder().with_size(size).build_ui_state(
        |ui, app: &mut Option<GuiApp>| {
            let Some(app) = app.as_mut() else { return };
            let mut frame = eframe::Frame::_new_kittest();
            eframe::App::logic(app, &ui.ctx().clone(), &mut frame);
            eframe::App::ui(app, ui, &mut frame);
        },
        None,
    );
    let mut app = test_app(&h.ctx.clone(), dir, false);
    app.navigate(Page::Settings);
    *h.state_mut() = Some(app);
    h.run_steps(5);
    h
}

fn current(h: &H<'_>) -> SettingsSection {
    h.state().as_ref().unwrap().ui.settings_tabs.current()
}

fn wheel(h: &mut H<'_>, y: f32) {
    h.hover_at(pos2(500.0, 400.0));
    h.event(Event::MouseWheel { unit: MouseWheelUnit::Point, delta: vec2(0.0, y), phase: TouchPhase::Move, modifiers: Modifiers::NONE });
    h.run_steps(30);
}

/// Every tab stays on screen, goes to its section and is marked, at the smallest window too.
#[test]
fn tabs_go_to_their_sections() {
    let dir = tempfile::tempdir().unwrap();
    let tr = Tr::JA;
    for size in [vec2(1280.0, 800.0), MIN_WINDOW_SIZE.into()] {
        let mut h = settings(dir.path(), size);
        assert_eq!(current(&h), SettingsSection::Appearance);
        let row = h.get_by_role_and_label(Role::Button, tr.t(SettingsSection::Appearance.tab_key())).rect();
        for s in SettingsSection::ALL.into_iter().rev().chain([SettingsSection::Sound]) {
            h.get_by_role_and_label(Role::Button, tr.t(s.tab_key())).click();
            h.run_steps(8);
            assert_eq!(current(&h), s, "{size:?}");
            let tab = h.get_by_role_and_label(Role::Button, tr.t(s.tab_key())).rect();
            assert!(tab.right() <= size.x - 16.0 && tab.top() >= row.top() && tab.bottom() < 200.0, "{s:?} {tab:?}");
        }
        // The sound section starts right under the tabs.
        let title = h.get_all_by_label(tr.t("settings.sound")).map(|n| n.rect().top()).fold(0.0, f32::max);
        assert!((row.bottom()..row.bottom() + 30.0).contains(&title), "{title} {row:?}");
    }
}

#[test]
fn scrolling_marks_the_section_on_screen() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = settings(dir.path(), vec2(1000.0, 700.0));
    wheel(&mut h, -100_000.0);
    assert_eq!(current(&h), SettingsSection::About);
    wheel(&mut h, 100_000.0);
    assert_eq!(current(&h), SettingsSection::Appearance);
    wheel(&mut h, -1_000.0);
    assert!(![SettingsSection::Appearance, SettingsSection::About].contains(&current(&h)), "{:?}", current(&h));
}

/// Asked for from another page (as the signal path popover does), before Settings is shown.
#[test]
fn a_section_can_be_opened_from_another_page() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = settings(dir.path(), vec2(1000.0, 700.0));
    let app = h.state_mut().as_mut().unwrap();
    app.navigate(Page::Library);
    app.ui.settings_tabs.go_to(SettingsSection::Sound);
    h.run_steps(2);
    h.state_mut().as_mut().unwrap().navigate(Page::Settings);
    h.run_steps(8);
    assert_eq!(current(&h), SettingsSection::Sound);
    let title = h.get_all_by_label(Tr::JA.t("settings.sound")).map(|n| n.rect().top()).fold(0.0, f32::max);
    assert!((100.0..180.0).contains(&title), "{title}");
}
