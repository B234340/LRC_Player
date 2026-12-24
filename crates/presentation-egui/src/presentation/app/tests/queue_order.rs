//! The queue while shuffling: page and panel show the order the tracks are played in, and what
//! is done to a row happens in that order.

use eframe::egui::{self, pos2, Event, Id, Modifiers, PointerButton, Pos2};

use super::shell_input::T;
use lrc_player_application::infrastructure::audio::engine::EngineEvent;
use crate::presentation::app::{GuiApp, RepeatMode};
use crate::presentation::ui::{Page, RightPanel, UiAction};

/// Eight tracks `0`..`7`, shuffled, `0` playing.
fn shuffled() -> T {
    let mut t = T::new();
    t.app.set_shuffle(true);
    t.app.play_tracks((0..8).map(|i| format!("{i}.flac")).collect(), 0);
    t
}

/// Queue indices from the playing track on, as shown.
fn shown(app: &GuiApp) -> Vec<usize> {
    app.navigator.order()[app.current_queue_row().unwrap()..].to_vec()
}

/// Paths from the playing track on, as played when every track ends by itself.
fn played(app: &GuiApp) -> Vec<String> {
    let (mut nav, mut current) = (app.navigator.clone(), app.current_queue_index);
    let mut out = Vec::new();
    while let Some(i) = current.filter(|_| out.len() < app.queue.len()) {
        out.push(app.queue[i].clone());
        current = nav.next_auto(Some(i), app.queue.len());
    }
    out
}

fn shown_paths(app: &GuiApp) -> Vec<String> {
    shown(app).into_iter().map(|i| app.queue[i].clone()).collect()
}

#[test]
fn edits_happen_in_the_shown_order() {
    let mut t = shuffled();
    let (ctx, app) = (t.ctx.clone(), &mut t.app);
    app.next();
    app.next();
    app.refresh_queue_rows();
    assert_eq!(app.current_queue_row(), Some(2));
    assert_eq!(shown_paths(app), played(app));

    // The last row becomes the next track; the queue keeps its own order.
    let (queue, before) = (app.queue.clone(), shown(app));
    app.dispatch(&ctx, UiAction::QueueReorder { from: 7, to: 3 });
    assert_eq!(shown(app)[..3], [before[0], before[5], before[1]]);
    assert_eq!(app.queue, queue);
    assert_eq!(shown_paths(app), played(app));

    // Dropped between the next track and the one after it, and below the list.
    app.dispatch(&ctx, UiAction::QueueInsert { paths: vec!["x.flac".into(), "y.flac".into()], at: 4 });
    app.dispatch(&ctx, UiAction::QueueInsert { paths: vec!["end.flac".into()], at: 10 });
    assert_eq!(shown_paths(app)[2..4], ["x.flac", "y.flac"]);
    assert_eq!(played(app).last().unwrap(), "end.flac");
    assert_eq!(app.queue.last().unwrap(), "end.flac");

    app.dispatch(&ctx, UiAction::PlayNext(vec!["next.flac".into()]));
    assert_eq!(played(app)[1], "next.flac");
    assert_eq!(shown_paths(app), played(app));

    // Removing the playing track goes on with the row below it.
    let expected = played(app)[1..].to_vec();
    app.dispatch(&ctx, UiAction::QueueRemove(app.current_queue_index.unwrap()));
    assert_eq!(app.play_path, expected[0]);
    assert_eq!(played(app), expected);

    // Playing a row further down skips the ones between.
    let row = app.current_queue_row().unwrap() + 3;
    app.dispatch(&ctx, UiAction::QueuePlayIndex(app.navigator.order()[row]));
    assert_eq!(app.current_queue_row(), Some(row));
    assert_eq!(played(app), expected[3..]);
}

#[test]
fn removing_the_last_shuffled_track_plays_the_one_before() {
    let mut t = shuffled();
    let order = t.app.navigator.order().to_vec();
    t.app.play_queue_index(order[7]);
    t.app.queue_remove(order[7]);
    assert_eq!(t.app.play_path, format!("{}.flac", order[6]));
}

#[test]
fn the_note_says_what_repeat_does() {
    let mut t = shuffled();
    let app = &mut t.app;
    app.next();
    app.refresh_queue_rows();
    let tr = app.tr();
    assert_eq!(app.repeat_note(&tr), None);
    app.set_repeat(RepeatMode::All);
    assert_eq!(app.repeat_note(&tr).unwrap(), tr.t("queue.repeats_shuffled"));
    app.set_shuffle(false);
    assert!(app.repeat_note(&tr).unwrap().contains(&app.queue_rows.rows[0].title));
    app.set_repeat(RepeatMode::One);
    assert_eq!(app.repeat_note(&tr).unwrap(), tr.t("queue.repeats_track"));
}

#[test]
fn a_repeating_queue_is_shuffled_again_and_previous_returns() {
    let mut t = shuffled();
    let app = &mut t.app;
    app.set_repeat(RepeatMode::All);
    let old = app.navigator.order().to_vec();
    app.play_queue_index(old[7]);
    app.next();
    let new = app.navigator.order().to_vec();
    assert_ne!(new, old);
    assert_eq!((app.current_queue_index, app.current_queue_row()), (Some(new[0]), Some(0)));
    assert_ne!(new[0], old[7]);
    assert_eq!(shown_paths(app), played(app));

    app.previous();
    assert_eq!(app.current_queue_index, Some(old[7]));
    assert_eq!(app.navigator.order(), old);

    // The engine went on by itself (gapless).
    let index = app.navigator.next_auto(Some(old[7]), 8).unwrap();
    let path = app.queue[index].clone();
    app.pending_next = Some((index, path.clone()));
    app.handle_engine_event(EngineEvent::AdvancedToNext { path: path.into(), duration_ms: None });
    assert_eq!(app.navigator.order(), new);
    assert_eq!(app.current_queue_row(), Some(0));

    // Without repeat the queue ends.
    app.set_repeat(RepeatMode::Off);
    app.play_queue_index(new[7]);
    app.next();
    assert_eq!(app.current_queue_index, Some(new[7]));
    assert_eq!(app.navigator.order(), new);
}

/// The real widgets: page and panel, by mouse.
#[test]
fn rows_act_on_the_track_they_show() {
    for page in [true, false] {
        let mut t = shuffled();
        t.app.next();
        t.app.navigate(if page { Page::Queue } else { Page::Library });
        t.app.ui.right_panel = (!page).then_some(RightPanel::Queue);
        t.frame(vec![]);
        t.frame(vec![]);
        let id = Id::new(if page { "queue_page" } else { "queue_panel" });
        let rect = |t: &T, row: usize| t.ctx.read_response(id.with(("row", row))).expect("row").rect;
        let order = t.app.navigator.order().to_vec();

        // Drag row 4 above row 2 (the next track).
        let (from, to) = (rect(&t, 4).center(), rect(&t, 2).center_top() + egui::vec2(0.0, 4.0));
        let button = |pos: Pos2, pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        t.frame(vec![Event::PointerMoved(from)]);
        t.frame(vec![button(from, true)]);
        t.frame(vec![Event::PointerMoved(from - egui::vec2(0.0, 20.0))]);
        t.frame(vec![Event::PointerMoved(to)]);
        t.frame(vec![button(to, false)]);
        t.frame(vec![Event::PointerMoved(pos2(5.0, 5.0))]);
        assert_eq!(t.app.navigator.order()[..5], [order[0], order[1], order[4], order[2], order[3]], "page={page}");

        // The × of row 3.
        let gone = t.app.queue[order[2]].clone();
        let row = rect(&t, 3);
        t.mouse(pos2(row.right() - 20.0, row.center().y), PointerButton::Primary);
        assert!(!t.app.queue.contains(&gone), "page={page}");
        assert_eq!(t.app.queue.len(), 7);

        // A double-click on row 3 (later, or it counts with the click before).
        (0..60).for_each(|_| t.frame(vec![]));
        let track = t.app.queue[t.app.navigator.order()[3]].clone();
        let pos = rect(&t, 3).left_center() + egui::vec2(100.0, 0.0);
        t.mouse(pos, PointerButton::Primary);
        t.mouse(pos, PointerButton::Primary);
        assert_eq!(t.app.play_path, track, "page={page}");
    }
}
