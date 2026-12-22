//! The Library page without tracks (`app/pages/library_empty.rs`).

use std::time::{Duration, Instant};

use eframe::egui::{pos2, vec2, Event, PointerButton};
use egui_kittest::{kittest::Queryable, Harness};

use super::super::GuiApp;
use super::test_app;
use crate::presentation::ui::{Page, Tr};

fn library<'a>(dir: &std::path::Path) -> Harness<'a, Option<GuiApp>> {
    let mut h = Harness::builder().with_size(vec2(900.0, 700.0)).build_ui_state(
        |ui, app: &mut Option<GuiApp>| {
            let Some(app) = app.as_mut() else { return };
            let mut frame = eframe::Frame::_new_kittest();
            eframe::App::logic(app, &ui.ctx().clone(), &mut frame);
            eframe::App::ui(app, ui, &mut frame);
        },
        None,
    );
    let mut app = test_app(&h.ctx.clone(), dir, false);
    app.navigate(Page::Library);
    *h.state_mut() = Some(app);
    let start = Instant::now();
    while !h.state().as_ref().unwrap().library.loaded {
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(5));
        h.run_steps(1);
    }
    h
}

fn set(h: &mut Harness<'_, Option<GuiApp>>, f: impl FnOnce(&mut GuiApp)) {
    f(h.state_mut().as_mut().unwrap());
    h.run_steps(3);
}

/// Clicks the `n`th button below the text `above` (the buttons have no name in the tree).
fn click_below(h: &mut Harness<'_, Option<GuiApp>>, above: &str, n: usize) {
    let text = h.get_by_label(above).rect();
    let pos = pos2(text.center().x, text.bottom() + 30.0 + 38.0 * n as f32);
    h.hover_at(pos);
    h.run_steps(1);
    for pressed in [true, false] {
        h.event(Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Default::default() });
        h.run_steps(1);
    }
    h.run_steps(2);
}

#[test]
fn an_empty_library_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let tr = Tr::JA;
    let mut h = library(dir.path());
    h.run_steps(2);
    assert!(h.query_by_label(tr.t("library.empty")).is_some());

    // The first scan: found files are counted, the numbers of an earlier scan are not shown.
    set(&mut h, |a| {
        a.scan_targets = vec!["/music".into()];
        a.scanning = true;
        a.scan_counts = (Some(77), Some(77), Some(77));
        a.last_scan_status = Some("Requested scan".into());
    });
    assert!(h.query_by_label(tr.t("library.scanning")).is_some());
    assert!(h.query_by_label(tr.t("library.scanning_folders")).is_some());
    assert!(h.query_by_label_contains("77").is_none());
    set(&mut h, |a| {
        a.scan_counts = (Some(5_678), Some(1_234), Some(1_200));
        a.last_scan_status = Some("Scan progress: scanned=5678 parsed=1234 registered=1200".into());
    });
    assert!(h.query_by_label("1,234 / 5,678 件").is_some());
    click_below(&mut h, tr.t("library.scanning_hint"), 0);
    assert!(h.query_by_label(tr.t("library.scan_cancelling")).is_some());

    // Read again, or nothing found.
    set(&mut h, |a| {
        a.scanning = false;
        a.library.loading = true;
    });
    assert!(h.query_by_label(tr.t("library.loading")).is_some());
    set(&mut h, |a| a.library.loading = false);
    assert!(h.query_by_label(tr.t("library.no_tracks")).is_some());

    // An automatic scan does not flash its progress.
    set(&mut h, |a| {
        a.scanning = true;
        a.scan_quiet = true;
        a.scan_started_at = Some(Instant::now());
    });
    assert!(h.query_by_label(tr.t("library.scanning")).is_none());
    set(&mut h, |a| a.scan_started_at = Instant::now().checked_sub(Duration::from_secs(2)));
    assert!(h.query_by_label(tr.t("library.scanning")).is_some());

    set(&mut h, |a| {
        a.scanning = false;
        a.scan_started_at = None;
    });
    click_below(&mut h, tr.t("library.no_tracks_hint"), 0);
    assert!(h.state().as_ref().unwrap().scan_started_at.is_some(), "a scan is requested");
    click_below(&mut h, tr.t("library.no_tracks_hint"), 1);
    assert_eq!(h.state().as_ref().unwrap().ui.page, Page::Folders);
}
