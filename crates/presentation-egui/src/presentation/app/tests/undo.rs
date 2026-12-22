//! Undoing edits from their toast (`app/undo.rs`).

use std::time::{Duration, Instant};

use eframe::egui;
use lrc_player_application::infrastructure::lyrics::LyricDocument;
use lrc_player_domain::model::PlaybackState;

use super::shell_input::T;
use super::{run_frame, test_app, write_wav};
use crate::presentation::app::{GuiApp, RepeatMode};
use crate::presentation::ui::actions::EqCompareSource;
use crate::presentation::ui::views::lyric_editor::LyricEditorAction;
use crate::presentation::ui::{Page, UiAction};

fn names(n: std::ops::Range<usize>) -> Vec<String> {
    n.map(|i| format!("{i}.flac")).collect()
}

/// The "Undo" that is on offer now, as the next frame would leave it.
fn offer(app: &mut GuiApp) -> Option<UiAction> {
    app.withdraw_undo();
    (1..100).rev().map(UiAction::Undo).find(|a| app.ui.toasts.offers(a))
}

fn undo(t: &mut T) {
    let action = offer(&mut t.app).expect("an undo is offered");
    t.app.dispatch(&t.ctx, action);
}

fn play(t: &mut T, paths: Vec<String>, start: usize) {
    t.app.dispatch(&t.ctx, UiAction::PlayTracks { paths: paths.into_iter().map(Into::into).collect(), start });
}

/// What the queue looks like and what is current.
fn queue_state(app: &GuiApp) -> (Vec<String>, Vec<usize>, Option<usize>, String, u64) {
    (app.queue.clone(), app.navigator.order().to_vec(), app.current_queue_index, app.play_path.clone(), app.play_position_ms)
}

/// Eight tracks in the queue, the fourth playing at one minute.
fn playing(shuffle: bool) -> T {
    let mut t = T::new();
    t.app.set_shuffle(shuffle);
    play(&mut t, names(0..8), 3);
    t.app.next();
    t.app.play_position_ms = 60_000;
    t.app.playback_state = PlaybackState::Playing;
    assert_eq!(offer(&mut t.app), None, "nothing was replaced");
    t
}

#[test]
fn a_replaced_queue_comes_back_with_its_track_position_and_order() {
    for shuffle in [false, true] {
        let mut t = playing(shuffle);
        let before = queue_state(&t.app);
        play(&mut t, names(20..23), 1);
        assert_eq!(t.app.play_path, "21.flac");
        t.app.next();
        t.app.navigate(Page::Settings);
        undo(&mut t);
        assert_eq!(queue_state(&t.app), before, "shuffle={shuffle}");
        assert!(t.app.state_dirty, "saved like any edit");
        assert_eq!(offer(&mut t.app), None, "only once");
    }
}

#[test]
fn a_replaced_queue_comes_back_stopped_when_it_was() {
    let mut t = playing(false);
    t.app.playback_state = PlaybackState::Stopped;
    let before = queue_state(&t.app);
    play(&mut t, names(20..23), 0);
    t.app.playback_state = PlaybackState::Playing;
    undo(&mut t);
    assert_eq!(queue_state(&t.app), before);
    assert_eq!(t.app.playback_state, PlaybackState::Stopped);
}

#[test]
fn clearing_and_removing_are_undone_without_touching_playback() {
    for shuffle in [false, true] {
        let mut t = playing(shuffle);
        let before = queue_state(&t.app);
        t.app.dispatch(&t.ctx, UiAction::QueueClear);
        assert!(t.app.queue.is_empty());
        t.app.play_position_ms = 61_000;
        undo(&mut t);
        assert_eq!((t.app.play_position_ms, t.app.playback_state), (61_000, PlaybackState::Playing));
        t.app.play_position_ms = 60_000;
        assert_eq!(queue_state(&t.app), before, "clear, shuffle={shuffle}");

        for index in (0..8).filter(|&i| Some(i) != before.2) {
            t.app.dispatch(&t.ctx, UiAction::QueueRemove(index));
            assert_eq!(t.app.queue.len(), 7);
            undo(&mut t);
            assert_eq!(queue_state(&t.app), before, "remove {index}, shuffle={shuffle}");
        }
    }
}

#[test]
fn undo_after_the_next_track_started_keeps_that_track() {
    for shuffle in [false, true] {
        let mut t = playing(shuffle);
        let (queue, order, current, ..) = queue_state(&t.app);
        let row = t.app.current_queue_row().unwrap();
        // The playing track is removed, and playback moves on from the one that took its place.
        t.app.dispatch(&t.ctx, UiAction::QueueRemove(current.unwrap()));
        t.app.next();
        let path = t.app.play_path.clone();
        t.app.play_position_ms = 5_000;
        undo(&mut t);
        assert_eq!((t.app.play_path.as_str(), t.app.play_position_ms), (path.as_str(), 5_000), "shuffle={shuffle}");
        assert_eq!((&t.app.queue, t.app.navigator.order()), (&queue, order.as_slice()));
        assert_eq!(t.app.queue[t.app.current_queue_index.unwrap()], path);
        assert_eq!(t.app.current_queue_row(), Some(row + 2));
    }
}

#[test]
fn removing_the_playing_track_is_undone_back_to_it() {
    let mut t = playing(true);
    t.app.play_counted = true;
    let before = queue_state(&t.app);
    t.app.dispatch(&t.ctx, UiAction::QueueRemove(before.2.unwrap()));
    assert_ne!(t.app.play_path, before.3);
    undo(&mut t);
    assert_eq!(queue_state(&t.app), before);
    assert!(t.app.play_counted, "going back is not another play");

    // Also when it was the only one.
    play(&mut t, names(0..1), 0);
    let before = queue_state(&t.app);
    t.app.dispatch(&t.ctx, UiAction::QueueRemove(0));
    assert!(t.app.play_path.is_empty());
    undo(&mut t);
    assert_eq!(queue_state(&t.app), before);
}

#[test]
fn a_later_queue_edit_withdraws_the_undo() {
    let edits: [fn(&mut T); 4] = [
        |t| t.app.dispatch(&t.ctx, UiAction::Enqueue(vec!["new.flac".into()])),
        |t| t.app.dispatch(&t.ctx, UiAction::PlayNext(vec!["new.flac".into()])),
        |t| t.app.dispatch(&t.ctx, UiAction::QueueInsert { paths: vec!["new.flac".into()], at: 1 }),
        |t| t.app.dispatch(&t.ctx, UiAction::QueueReorder { from: 0, to: 3 }),
    ];
    for shuffle in [false, true] {
        for (n, edit) in edits.iter().enumerate() {
            let mut t = playing(shuffle);
            t.app.dispatch(&t.ctx, UiAction::QueueRemove(0));
            let stale = offer(&mut t.app).unwrap();
            edit(&mut t);
            let after = queue_state(&t.app);
            // A click in the same frame, and later.
            t.app.dispatch(&t.ctx, stale);
            assert_eq!(queue_state(&t.app), after, "edit {n}");
            assert_eq!(offer(&mut t.app), None);
        }
    }
    // A second removal: only that one can be undone.
    let mut t = playing(false);
    t.app.dispatch(&t.ctx, UiAction::QueueRemove(0));
    t.app.dispatch(&t.ctx, UiAction::QueueRemove(0));
    undo(&mut t);
    assert_eq!(t.app.queue, names(1..8));
    assert_eq!(offer(&mut t.app), None);
}

#[test]
fn shuffle_switched_after_a_removal_does_not_get_in_the_way() {
    for start in [false, true] {
        let mut t = playing(start);
        // (not the playing one)
        let index = usize::from(t.app.current_queue_index == Some(0));
        t.app.dispatch(&t.ctx, UiAction::QueueRemove(index));
        t.app.set_shuffle(!start);
        if start {
            t.app.set_shuffle(true);
        }
        let path = t.app.play_path.clone();
        undo(&mut t);
        assert_eq!(t.app.queue, names(0..8));
        assert_eq!(t.app.queue[t.app.current_queue_index.unwrap()], path);
        let mut order = t.app.navigator.order().to_vec();
        order.sort_unstable();
        assert_eq!(order, (0..8).collect::<Vec<_>>());
    }
}

#[test]
fn album_playback_offers_the_undo_too() {
    let mut t = playing(false);
    t.app.play_now(names(30..32));
    undo(&mut t);
    assert_eq!(t.app.queue, names(0..8));
    // The same list again replaces nothing.
    play(&mut t, names(0..8), 5);
    assert_eq!(offer(&mut t.app), None);
}

/// By mouse, on another page than the edit.
#[test]
fn the_button_is_in_the_toast() {
    let mut t = playing(false);
    t.app.navigate(Page::Queue);
    t.app.dispatch(&t.ctx, UiAction::QueueClear);
    t.app.navigate(Page::Albums);
    (0..20).for_each(|_| t.frame(vec![]));
    // The toast sits in the bottom right corner above the transport bar.
    'search: for y in (600..720).step_by(8) {
        for x in (1100..1240).step_by(12) {
            if !t.app.queue.is_empty() || t.app.ui.toasts.is_empty() {
                break 'search;
            }
            t.mouse(egui::pos2(x as f32, y as f32), egui::PointerButton::Primary);
        }
    }
    assert_eq!(t.app.queue, names(0..8));
}

/// With the real engine: what it plays, whether it is paused, and the gapless successor.
#[test]
fn the_engine_follows_an_undone_queue_edit() {
    let dir = tempfile::tempdir().unwrap();
    let wav = |name: &str| {
        let path = dir.path().join(name);
        write_wav(&path, 20.0);
        path.to_string_lossy().into_owned()
    };
    let (a, b, c, x) = (wav("a.wav"), wav("b.wav"), wav("c.wav"), wav("x.wav"));
    let ctx = egui::Context::default();
    let mut app = test_app(&ctx, dir.path(), true);
    let mut frame = eframe::Frame::_new_kittest();
    let mut until = |app: &mut GuiApp, what: &str, done: &dyn Fn(&GuiApp) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !done(app) {
            assert!(Instant::now() < deadline, "{what}: {:?} {:?}", app.playback_state, app.pending_next);
            run_frame(&ctx, app, &mut frame);
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let engine_path = |app: &GuiApp| app.engine_snapshot.as_ref().and_then(|s| s.path.clone()).map(|p| p.to_string_lossy().into_owned());
    app.set_repeat(RepeatMode::Off);
    app.play_now(vec![a.clone(), b.clone(), c.clone()]);
    let successor = Some((1, b.clone()));
    until(&mut app, "start", &|app| app.pending_next == successor && engine_path(app).as_ref() == Some(&a));

    // Clear: the successor goes and comes back, the track is not loaded again.
    let id = |app: &mut GuiApp| offer(app).unwrap();
    app.queue_clear();
    assert_eq!(app.pending_next, None);
    let action = id(&mut app);
    app.dispatch(&ctx, action);
    assert_eq!(app.pending_next, successor);
    assert_ne!(app.playback_state, PlaybackState::Paused);

    // The successor itself.
    app.queue_remove(1);
    assert_eq!(app.pending_next, Some((1, c.clone())));
    let action = id(&mut app);
    app.dispatch(&ctx, action);
    assert_eq!(app.pending_next, successor);

    // An open timing editor keeps the queue from moving on, and an EQ comparison goes on.
    let (track, doc) = (a.clone(), LyricDocument::parse("[00:01.00]one\n", 0));
    app.start_lyric_editor(track, "a".into(), doc);
    let mut eq = app.eq();
    (eq.enabled, eq.bands_db[8]) = (true, 2.0);
    app.set_eq(eq);
    app.start_eq_compare(EqCompareSource::Current, EqCompareSource::Off, false);
    assert!(app.pending_next.is_none() && app.eq_compare.is_some());
    app.queue_clear();
    let action = id(&mut app);
    app.dispatch(&ctx, action);
    assert_eq!((app.queue.len(), app.play_path.as_str()), (3, a.as_str()));
    assert!(app.pending_next.is_none() && app.eq_compare.is_some() && app.ui.lyric_editor.is_some());
    app.end_eq_compare();
    app.dispatch(&ctx, UiAction::LyricEditor(LyricEditorAction::Close));
    assert_eq!(app.pending_next, successor);

    // Replaced while paused at 7 s: paused at 7 s again.
    app.pause();
    app.play_position_ms = 7_000;
    app.play_tracks(vec![x.clone()], 0);
    until(&mut app, "replacement", &|app| engine_path(app).as_ref() == Some(&x) && app.is_playing());
    let action = id(&mut app);
    app.dispatch(&ctx, action);
    assert_eq!(app.playback_state, PlaybackState::Paused);
    // (without an output device the engine stays at "loading")
    until(&mut app, "back", &|app| engine_path(app).as_ref() == Some(&a) && app.playback_state != PlaybackState::Playing && app.pending_next == successor);
    assert_eq!(app.play_position_ms / 100, 70);

    // Played before, but paused since: no sound out of nowhere.
    app.playback_state = PlaybackState::Playing;
    app.play_tracks(vec![x.clone()], 0);
    app.pause();
    let action = id(&mut app);
    app.dispatch(&ctx, action);
    assert_eq!((app.playback_state, app.play_path.as_str()), (PlaybackState::Paused, a.as_str()));

    // Played before and plays now: goes on.
    app.playback_state = PlaybackState::Playing;
    app.play_tracks(vec![x], 0);
    let action = id(&mut app);
    app.dispatch(&ctx, action);
    assert!(app.is_playing());
    app.shutdown();
}

// ---- playlists ----

/// A playlist and the favorites with five tracks each, both with an undo-free start.
fn with_lists() -> (T, String, String) {
    let mut t = T::new();
    let id = t.app.create_playlist("List", names(0..5)).unwrap();
    t.app.set_favorite(names(0..5), true);
    let favorites = t.app.playlists[0].id.clone();
    (t, id, favorites)
}

fn tracks(app: &GuiApp, id: &str) -> Vec<String> {
    app.playlists[app.playlist_index(id).unwrap()].tracks.clone()
}

#[test]
fn removed_and_moved_playlist_tracks_come_back() {
    let (mut t, id, _) = with_lists();
    for rows in [vec![1, 3], vec![4], (0..5).collect()] {
        t.app.remove_from_playlist(&id, rows.clone());
        assert_eq!(tracks(&t.app, &id).len(), 5 - rows.len());
        // Another page, another name, another playlist.
        t.app.navigate(Page::Settings);
        t.app.rename_playlist(&id, &format!("Night {}", rows.len())).unwrap();
        t.app.set_favorite(vec!["2.flac".into()], false);
        undo(&mut t);
        assert_eq!(tracks(&t.app, &id), names(0..5));
        assert_eq!(offer(&mut t.app), None);
    }
    t.app.reorder_playlist(&id, &[3, 4], 0);
    assert_eq!(tracks(&t.app, &id)[0], "3.flac");
    undo(&mut t);
    assert_eq!(tracks(&t.app, &id), names(0..5));
    // Dropped where they were, or rows that are not there: nothing happened.
    t.app.reorder_playlist(&id, &[3, 4], 3);
    t.app.remove_from_playlist(&id, vec![9]);
    assert_eq!(offer(&mut t.app), None);
}

#[test]
fn undo_does_not_bring_back_a_playlist_or_lose_later_edits() {
    let (mut t, id, _) = with_lists();
    t.app.remove_from_playlist(&id, vec![0]);
    let stale = offer(&mut t.app).unwrap();
    t.app.add_to_playlist(&id, vec!["new.flac".into()]);
    t.app.dispatch(&t.ctx, stale);
    assert_eq!(tracks(&t.app, &id).last().unwrap(), "new.flac");
    assert_eq!(offer(&mut t.app), None);

    t.app.remove_from_playlist(&id, vec![0]);
    let stale = offer(&mut t.app).unwrap();
    t.app.delete_playlist(&id);
    let count = t.app.playlists.len();
    t.app.dispatch(&t.ctx, stale);
    assert!(t.app.playlists.len() == count && t.app.playlist_index(&id).is_none());
    assert_eq!(offer(&mut t.app), None);
}

#[test]
fn a_heart_on_the_favorites_page_can_be_undone() {
    let (mut t, _, favorites) = with_lists();
    // Elsewhere the heart itself is enough.
    t.app.set_favorite(vec!["2.flac".into()], false);
    assert_eq!(offer(&mut t.app), None);
    t.app.set_favorite(vec!["2.flac".into()], true);
    let before = tracks(&t.app, &favorites);

    t.app.open_playlist(favorites.clone());
    t.app.dispatch(&t.ctx, UiAction::SetFavorite { paths: vec!["1.flac".into()], favorite: false });
    assert!(!t.app.is_favorite_path("1.flac"));
    undo(&mut t);
    assert_eq!(tracks(&t.app, &favorites), before);
    assert!(t.app.is_favorite_path("1.flac"));

    // Several at once, from any page.
    t.app.navigate(Page::Library);
    t.app.set_favorite(names(0..3), false);
    undo(&mut t);
    assert_eq!(tracks(&t.app, &favorites), before);
}

#[test]
fn each_kind_of_edit_keeps_its_own_undo() {
    let (mut t, id, _) = with_lists();
    play(&mut t, names(0..4), 0);
    t.app.remove_from_playlist(&id, vec![0]);
    let playlist = offer(&mut t.app).unwrap();
    t.app.dispatch(&t.ctx, UiAction::QueueClear);
    t.app.withdraw_undo();
    t.app.dispatch(&t.ctx, playlist);
    assert_eq!(tracks(&t.app, &id), names(0..5));
    undo(&mut t);
    assert_eq!(t.app.queue, names(0..4));
}

// ---- folders ----

#[test]
fn a_removed_folder_comes_back_at_its_place() {
    let list = |names: &[&str]| names.iter().map(|n| format!("/m/{n}")).collect::<Vec<_>>();
    for lyrics in [false, true] {
        let mut t = T::new();
        t.app.scan_targets = list(&["a", "b", "c", "d"]);
        t.app.scan_lrc_targets = list(&["a", "b", "c", "d"]);
        let folders = move |app: &GuiApp| if lyrics { app.scan_lrc_targets.clone() } else { app.scan_targets.clone() };
        for name in ["a", "c", "d"] {
            t.app.dispatch(&t.ctx, UiAction::RemoveFolder { path: format!("/m/{name}").into(), lyrics });
            assert_eq!(folders(&t.app).len(), 3);
            t.app.navigate(Page::Settings);
            undo(&mut t);
            assert_eq!(folders(&t.app), list(&["a", "b", "c", "d"]));
        }
        assert_eq!((t.app.scan_targets.len(), t.app.scan_lrc_targets.len()), (4, 4));

        // Other folders came and went.
        t.app.remove_folder("/m/c", lyrics);
        let action = offer(&mut t.app).unwrap();
        if lyrics { &mut t.app.scan_lrc_targets } else { &mut t.app.scan_targets }.retain(|p| p != "/m/b");
        t.app.add_folder("/m/new".into(), lyrics);
        t.app.dispatch(&t.ctx, action);
        assert_eq!(folders(&t.app), list(&["a", "c", "d", "new"]));

        // Added again by hand: nothing left to undo.
        t.app.remove_folder("/m/c", lyrics);
        let stale = offer(&mut t.app).unwrap();
        t.app.add_folder("/m/c".into(), lyrics);
        t.app.dispatch(&t.ctx, stale);
        assert_eq!(folders(&t.app), list(&["a", "d", "new", "c"]));
    }
}
