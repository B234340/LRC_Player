//! Choosing between the lyrics of a track, assigning files, and what happens to the offset.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui;
use lrc_player_application::infrastructure::lyrics::Lyrics;

use super::super::lyric_fetch::{save_lrc, FetchOutcome};
use super::super::tests::{test_app, write_wav};
use super::super::{AppOptions, GuiApp};
use crate::presentation::ui::views::lyric_editor::LyricEditorAction;
use crate::presentation::ui::views::lyric_files::LyricFileKind as Kind;
use crate::presentation::ui::UiAction;

struct T {
    dir: tempfile::TempDir,
    ctx: egui::Context,
    app: GuiApp,
}

impl T {
    /// `song.wav` plays with `song.lrc`, `folder/other.lrc` and lyrics in its tags.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        std::fs::create_dir_all(dir.path().join("folder")).unwrap();
        write_wav(&dir.path().join("song.wav"), 0.1);
        for (file, line) in [("song.lrc", "beside"), ("folder/other.lrc", "other"), ("dropped.lrc", "dropped")] {
            std::fs::write(dir.path().join(file), format!("[00:01.00]{line}\n[00:02.00]two\n[00:03.00]three\n")).unwrap();
        }
        let mut app = test_app(&ctx, dir.path(), false);
        app.on_track_changed(None, dir.path().join("song.wav").to_string_lossy().into_owned());
        let mut t = Self { dir, ctx, app };
        t.found();
        t
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// What the worker reports, also after a rescan.
    fn found(&mut self) {
        let mut found = Lyrics::rank_candidates([self.path("song.lrc"), self.path("folder/other.lrc")].into_iter().filter(|p| p.is_file()));
        found.extend(Lyrics::embedded_candidate(&self.path("song.wav"), "[00:01.00]tags\n[00:02.00]two\n"));
        self.app.lyrics_discovered_for = self.app.play_path.clone();
        self.app.set_lyrics_candidates(found);
    }

    fn choose(&mut self, name: &str) {
        let action = UiAction::ChooseLyrics { track: self.app.play_path.clone(), path: self.path(name) };
        self.app.dispatch(&self.ctx, action);
    }

    fn unassign(&mut self, name: &str) {
        let action = UiAction::UnassignLyrics(self.path(name));
        self.app.dispatch(&self.ctx, action);
    }

    fn undo_offer(&mut self) -> Option<UiAction> {
        self.app.withdraw_undo();
        (1..100).rev().map(UiAction::Undo).find(|a| self.app.ui.toasts.offers(a))
    }

    fn undo(&mut self) {
        let action = self.undo_offer().expect("an undo is offered");
        self.app.dispatch(&self.ctx, action);
    }

    /// First line shown.
    fn shown(&self) -> String {
        self.app.loaded_timeline.as_ref().map(|t| t.lines()[0].text.clone()).unwrap_or_default()
    }

    fn adjust(&mut self) {
        self.app.set_lyrics_offset(300);
        self.app.set_lyrics_shift(1, 0);
    }

    fn adjustment(&self) -> (i64, i32) {
        let saved = self.app.build_state_dto();
        let track = &self.app.play_path;
        let live = (self.app.lyrics_offset_ms, self.app.lyrics_shift.lines);
        let stored = (saved.lyrics_offsets.get(track).copied().unwrap_or(0), saved.lyrics_shifts.get(track).map_or(0, |s| s.lines));
        assert_eq!(live, stored);
        assert_eq!(self.app.loaded_timeline.as_ref().map_or(0, |t| t.user_offset_ms()), live.0);
        live
    }

    fn list(&mut self) -> Vec<(String, Kind, bool)> {
        self.app.refresh_lyric_file_list();
        let files = self.app.lyric_files.props("", false).files;
        files.iter().map(|f| (f.name.clone(), f.kind, f.in_use)).collect()
    }

    /// The app after a restart, once the worker has answered.
    fn restarted(&self) -> GuiApp {
        let json = serde_json::to_string(&self.app.build_state_dto()).unwrap();
        let state = Some(serde_json::from_str(&json).unwrap());
        let meta_path = Some(self.path("meta_cache.db"));
        let mut app = GuiApp::with_options(
            &self.ctx,
            AppOptions { persist: false, engine: false, meta_path, state, load_fonts: false, media_controls: false, ..Default::default() },
        );
        let start = Instant::now();
        while app.lyrics_discovered_for != app.play_path {
            assert!(start.elapsed() < Duration::from_secs(20), "no answer from the worker");
            std::thread::sleep(Duration::from_millis(5));
            app.poll_track_info();
        }
        app
    }
}

#[test]
fn the_choice_is_listed_and_remembered() {
    let mut t = T::new();
    let list = |used: usize| {
        let all = [("other.lrc", Kind::Found), ("song.lrc", Kind::Found), ("song.wav", Kind::Tags)];
        all.iter().enumerate().map(|(i, (n, k))| (n.to_string(), *k, i == used)).collect::<Vec<_>>()
    };
    assert_eq!(t.list(), list(0));
    for (name, line, at) in [("song.lrc", "beside", 1), ("song.wav", "tags", 2)] {
        t.choose(name);
        assert_eq!((t.shown(), t.list()), (line.to_owned(), list(at)));
        t.found();
        assert_eq!((t.shown(), t.list()), (line.to_owned(), list(at)), "a rescan keeps the choice");
    }
    // Another track in between.
    let track = t.app.play_path.clone();
    t.app.on_track_changed(None, "elsewhere.flac".into());
    t.app.on_track_changed(None, track);
    t.found();
    assert_eq!(t.shown(), "tags");
    // After a restart the worker finds only the file beside the track (and no tags).
    t.choose("song.lrc");
    // (the same file: the temporary folder of macOS is behind a link, which the worker resolves)
    let used = t.restarted().lyrics_path_in_use().expect("lyrics in use");
    assert_eq!(std::fs::canonicalize(used).unwrap(), std::fs::canonicalize(t.path("song.lrc")).unwrap());
}

#[test]
fn other_lyrics_reset_the_adjustments_and_undo_brings_both_back() {
    let mut t = T::new();
    t.choose("song.lrc");
    t.adjust();
    let drop = |t: &mut T| {
        let paths = vec![t.path("dropped.lrc")];
        t.app.dispatch(&t.ctx, UiAction::DropFiles(paths));
    };
    type Switch<'a> = &'a dyn Fn(&mut T);
    let switches: [(Switch<'_>, &str); 3] = [(&|t| t.choose("folder/other.lrc"), "other"), (&|t| t.choose("song.wav"), "tags"), (&drop, "dropped")];
    for (switch, line) in switches {
        let files = t.list();
        switch(&mut t);
        assert_eq!((t.shown(), t.adjustment()), (line.to_owned(), (0, 0)));
        t.undo();
        assert_eq!((t.adjustment(), t.list()), ((300, 1), files), "{line}");
        assert_eq!(t.app.lyrics_path_in_use(), Some(t.path("song.lrc").to_string_lossy().into_owned()));
        assert_eq!(t.undo_offer(), None);
    }
    // The dropped file is no longer assigned after a restart either.
    assert!(t.restarted().lyrics_candidates.iter().all(|c| c.path != t.path("dropped.lrc")));
}

#[test]
fn choosing_what_is_in_use_changes_nothing() {
    let mut t = T::new();
    t.adjust();
    t.app.ui.toasts = Default::default();
    t.choose("folder/other.lrc");
    assert_eq!((t.shown(), t.adjustment()), (String::new(), (300, 1)), "(shifted by a line)");
    assert!(t.app.ui.toasts.is_empty() && t.app.lyrics_overrides.is_empty());

    // Dropped again: read again, the adjustments stay.
    t.app.attach_lrc(&t.path("dropped.lrc"));
    t.adjust();
    std::fs::write(t.path("dropped.lrc"), "[00:01.00]new\n[00:02.00]two\n").unwrap();
    t.app.attach_lrc(&t.path("dropped.lrc"));
    assert_eq!(t.adjustment(), (300, 1));
    assert!(t.app.loaded_timeline.as_ref().unwrap().lines()[1].text.starts_with("new"));
    assert_eq!(t.app.lyrics_attached[&t.app.play_path].len(), 1);
}

#[test]
fn an_undo_is_withdrawn_when_it_would_cost_later_work() {
    let mut t = T::new();
    t.choose("song.lrc");
    assert!(t.undo_offer().is_some());
    t.app.set_lyrics_offset(100);
    assert_eq!(t.undo_offer(), None, "adjusted since");

    t.choose("folder/other.lrc");
    t.app.dispatch(&t.ctx, UiAction::LyricEditor(LyricEditorAction::Open));
    assert_eq!(t.undo_offer(), None, "the timing editor works on these lyrics");

    // Undone while another track plays: that one keeps its lyrics.
    let mut t = T::new();
    t.adjust();
    let track = t.app.play_path.clone();
    t.choose("song.lrc");
    t.app.on_track_changed(None, "elsewhere.flac".into());
    t.app.set_lyrics_offset(700);
    t.undo();
    assert_eq!(t.app.lyrics_offset_ms, 700);
    assert_eq!(t.app.lyrics_offsets[&track], 300);
    assert!(!t.app.lyrics_overrides.contains_key(&track));
}

#[test]
fn an_assignment_survives_other_choices_until_it_is_removed() {
    let mut t = T::new();
    t.app.attach_lrc(&t.path("dropped.lrc"));
    t.choose("song.lrc");
    t.found();
    let entry = ("dropped.lrc".to_owned(), Kind::Assigned, false);
    assert!(t.list().contains(&entry), "{:?}", t.list());
    assert_eq!(t.shown(), "beside");
    let app = t.restarted();
    assert!(app.lyrics_candidates.iter().any(|c| c.path == t.path("dropped.lrc")));

    // Not in use: nothing else changes.
    t.app.set_lyrics_offset(300);
    t.unassign("dropped.lrc");
    assert!(!t.list().contains(&entry));
    assert_eq!((t.shown(), t.adjustment()), ("beside".to_owned(), (300, 0)));
    t.undo();
    assert!(t.list().contains(&entry));

    // In use: the best of the others follows, without its adjustments.
    t.choose("dropped.lrc");
    t.app.set_lyrics_offset(500);
    t.unassign("dropped.lrc");
    assert_eq!((t.shown(), t.adjustment()), ("other".to_owned(), (0, 0)));
    assert!(t.path("dropped.lrc").is_file());
    t.found();
    assert_eq!(t.shown(), "other");
    t.undo();
    assert_eq!((t.shown(), t.adjustment()), ("dropped".to_owned(), (500, 0)));

    // A file that is also found by itself stays on the list.
    t.app.attach_lrc(&t.path("song.lrc"));
    assert!(t.list().contains(&("song.lrc".to_owned(), Kind::Assigned, true)));
    t.unassign("song.lrc");
    assert!(t.list().contains(&("song.lrc".to_owned(), Kind::Found, false)));
}

#[test]
fn a_remembered_file_that_is_gone_is_passed_over_and_used_again_when_it_is_back() {
    let mut t = T::new();
    t.app.attach_lrc(&t.path("dropped.lrc"));
    t.app.ui.toasts = Default::default();
    let text = std::fs::read(t.path("dropped.lrc")).unwrap();
    std::fs::remove_file(t.path("dropped.lrc")).unwrap();
    t.found();
    assert_eq!((t.shown(), t.list().len()), ("other".to_owned(), 3));
    assert!(t.app.ui.toasts.is_empty(), "quietly");
    std::fs::write(t.path("dropped.lrc"), text).unwrap();
    t.found();
    assert_eq!(t.shown(), "dropped");
}

#[test]
fn a_file_without_times_cannot_be_chosen_and_does_not_hide_the_others() {
    let mut t = T::new();
    std::fs::write(t.path("folder/other.lrc"), "no times\n").unwrap();
    t.found();
    assert_ne!(t.shown(), "", "the menu must stay in reach");
    let in_use = t.app.lyrics_path_in_use();
    t.choose("folder/other.lrc");
    assert_eq!(t.app.lyrics_path_in_use(), in_use);
    assert!(t.app.lyrics_overrides.is_empty());
}

#[test]
fn searching_again_adds_a_choice_without_overwriting_or_switching() {
    let mut t = T::new();
    t.choose("song.wav");
    t.app.set_lyrics_offset(200);
    let track = t.app.play_path.clone();
    let before = std::fs::read(t.path("song.lrc")).unwrap();
    // Word timing: ranks above everything else.
    let lrc = "[00:01.00]<00:01.00>on<00:01.50>line<00:02.00>\n";
    let (path, attached) = save_lrc(&t.path("song.wav"), lrc, Some(&t.path("data"))).unwrap();
    let in_use = t.app.lyrics_path_in_use().unwrap();
    t.app.offer_fetched_lyrics(&track, &path, attached, in_use);
    assert_eq!(std::fs::read(t.path("song.lrc")).unwrap(), before);
    for _ in 0..2 {
        assert_eq!((t.shown(), t.adjustment()), ("tags".to_owned(), (200, 0)));
        assert_eq!(t.list().len(), 4);
        t.found();
    }
    // The toast's button uses it.
    let action = UiAction::ChooseLyrics { track: track.clone(), path: path.clone() };
    assert!(t.app.ui.toasts.offers(&action));
    t.app.dispatch(&t.ctx, action);
    assert_eq!((t.shown(), t.adjustment()), ("online".to_owned(), (0, 0)));
    assert_eq!(t.restarted().lyrics_path_in_use(), Some(path.to_string_lossy().into_owned()));

    // Chosen for a track that does not play any more.
    let mut t = T::new();
    t.app.on_track_changed(None, "elsewhere.flac".into());
    t.app.dispatch(&t.ctx, UiAction::ChooseLyrics { track: track.clone(), path: path.clone() });
    assert_eq!(t.app.lyrics_overrides[&track], path.to_string_lossy());
    assert!(t.app.loaded_timeline.is_none());
}

#[test]
fn lyrics_found_while_there_were_none_are_used_at_once() {
    let mut t = T::new();
    t.app.set_lyrics_candidates(Vec::new());
    assert!(t.app.lyrics_missing());
    let track = t.app.play_path.clone();
    let path = t.path("folder/other.lrc");
    t.app.apply_lyrics_fetch(&track, true, Ok(FetchOutcome::Saved { path, word_sync: false, attached: true }));
    assert_eq!(t.shown(), "other");
    assert!(!t.app.lyrics_missing());
}

#[test]
fn choices_wait_for_the_timing_editor() {
    let mut t = T::new();
    t.app.attach_lrc(&t.path("dropped.lrc"));
    t.app.dispatch(&t.ctx, UiAction::LyricEditor(LyricEditorAction::Open));
    assert!(t.app.ui.lyric_editor.is_some());
    let before = (t.app.lyrics_overrides.clone(), t.app.lyrics_attached.clone());
    t.choose("song.lrc");
    t.unassign("dropped.lrc");
    assert_eq!(t.shown(), "dropped");
    // Neither from a toast once another track plays.
    let track = t.app.play_path.clone();
    let path = t.path("song.lrc");
    t.app.on_track_changed(None, "elsewhere.flac".into());
    t.app.dispatch(&t.ctx, UiAction::ChooseLyrics { track, path });
    assert_eq!((t.app.lyrics_overrides.clone(), t.app.lyrics_attached.clone()), before);
    assert!(t.app.ui.lyric_editor.is_some());
}

/// Lyrics from the tags that were chosen by hand: the file written from them is used next.
#[test]
fn a_file_written_from_the_chosen_tags_takes_their_place() {
    let mut t = T::new();
    std::fs::remove_file(t.path("song.lrc")).unwrap();
    t.found();
    t.choose("song.wav");
    t.app.set_lyrics_offset(500);
    t.app.save_lyrics_offset_to_selected_file();
    let lrc = Some(t.path("song.lrc").to_string_lossy().into_owned());
    assert_eq!(t.app.lyrics_path_in_use(), lrc);
    t.found();
    assert_eq!(t.app.lyrics_path_in_use(), lrc);
    assert_eq!(t.list().len(), 3, "the others are still on offer");
}

fn word_timed(t: &T, name: &str) -> PathBuf {
    let path = t.path(name);
    std::fs::write(&path, "[00:01.00]<00:01.00>on<00:01.50>line<00:02.00>\n").unwrap();
    path
}

/// An online search that has just ended with `path` (`attached`: outside the music folder).
fn search_ends(t: &mut T, search: crossbeam_channel::Sender<Result<FetchOutcome, String>>, path: PathBuf) {
    search.send(Ok(FetchOutcome::Saved { path, word_sync: true, attached: true })).unwrap();
    t.app.poll_lyrics_fetch(&t.ctx);
    assert!(t.app.ui.fetch_job.is_none());
}

#[test]
fn lyrics_removed_during_a_search_do_not_come_back_with_its_result() {
    // Others are left: they stay in use.
    let mut t = T::new();
    t.app.attach_lrc(&t.path("dropped.lrc"));
    let search = t.app.fake_lyrics_fetch(true);
    t.app.poll_lyrics_fetch(&t.ctx);
    t.unassign("dropped.lrc");
    let online = word_timed(&t, "online.lrc");
    search_ends(&mut t, search, online);
    assert_eq!(t.shown(), "other");
    assert!(t.list().iter().all(|f| f.0 != "dropped.lrc"), "{:?}", t.list());

    // The same when another track plays by then.
    let mut t = T::new();
    let track = t.app.play_path.clone();
    t.app.attach_lrc(&t.path("dropped.lrc"));
    let search = t.app.fake_lyrics_fetch(true);
    t.unassign("dropped.lrc");
    t.app.poll_lyrics_fetch(&t.ctx);
    t.app.on_track_changed(None, "elsewhere.flac".into());
    let online = word_timed(&t, "online.lrc");
    search_ends(&mut t, search, online);
    assert_eq!(t.app.lyrics_overrides.get(&track).map(PathBuf::from), Some(t.path("folder/other.lrc")));

    // None are left: the found ones are used.
    let mut t = T::new();
    t.app.set_lyrics_candidates(Vec::new());
    t.app.attach_lrc(&t.path("dropped.lrc"));
    let search = t.app.fake_lyrics_fetch(true);
    t.unassign("dropped.lrc");
    let online = word_timed(&t, "online.lrc");
    search_ends(&mut t, search, online);
    assert_eq!((t.shown(), t.list().len()), ("online".to_owned(), 1));
}

#[test]
fn a_search_keeps_the_lyrics_that_replaced_a_vanished_choice() {
    let mut t = T::new();
    t.app.attach_lrc(&t.path("dropped.lrc"));
    std::fs::remove_file(t.path("dropped.lrc")).unwrap();
    t.found();
    t.app.set_lyrics_offset(800);
    let search = t.app.fake_lyrics_fetch(true);
    let online = word_timed(&t, "online.lrc");
    search_ends(&mut t, search, online.clone());
    assert_eq!((t.shown(), t.adjustment()), ("other".to_owned(), (800, 0)));
    let track = t.app.play_path.clone();
    t.app.dispatch(&t.ctx, UiAction::ChooseLyrics { track, path: online });
    assert_eq!((t.shown(), t.adjustment()), ("online".to_owned(), (0, 0)));
}

#[test]
fn any_file_that_is_left_counts_as_lyrics_for_the_bulk_download() {
    use super::super::lyric_batch::has_local_lyrics;
    let mut t = T::new();
    let track = t.app.play_path.clone();
    t.app.attach_lrc(&t.path("dropped.lrc"));
    t.choose("song.lrc");
    std::fs::remove_file(t.path("song.lrc")).unwrap();
    assert!(has_local_lyrics(&track, &t.app.tracks_with_lyrics_files(), &[]));
    std::fs::remove_file(t.path("dropped.lrc")).unwrap();
    assert!(!has_local_lyrics(&track, &t.app.tracks_with_lyrics_files(), &[]));
}

#[test]
fn a_removed_assignment_is_not_answered_by_the_automatic_download() {
    let mut t = T::new();
    std::fs::remove_file(t.path("song.lrc")).unwrap();
    t.app.set_lyrics_candidates(Vec::new());
    t.app.attach_lrc(&t.path("dropped.lrc"));
    t.unassign("dropped.lrc");
    assert!(t.app.lyrics_missing());
    let track = t.app.play_path.clone();
    let app = t.restarted();
    assert!(app.lyrics_missing());
    assert!(!app.lyrics_wanted_online(), "also after a restart");
    // Undone, or lyrics from elsewhere: as before.
    t.undo();
    assert!(!t.app.lyrics_declined.contains(&track));
    t.unassign("dropped.lrc");
    assert!(t.app.lyrics_declined.contains(&track));
    let online = word_timed(&t, "online.lrc");
    t.app.apply_lyrics_fetch(&track, true, Ok(FetchOutcome::Saved { path: online, word_sync: true, attached: true }));
    assert!(!t.app.lyrics_declined.contains(&track));
}

/// The bulk download runs for a long time; what is assigned meanwhile stays in use.
#[test]
fn a_bulk_result_does_not_replace_lyrics_assigned_meanwhile() {
    let mut t = T::new();
    let track = t.app.play_path.clone();
    t.app.attach_lrc(&t.path("dropped.lrc"));
    let online = word_timed(&t, "online.lrc");
    t.app.install_batch_lyrics(&track, &online, true);
    assert_eq!(t.shown(), "dropped");
    t.app.on_track_changed(None, "elsewhere.flac".into());
    t.app.install_batch_lyrics(&track, &online, true);
    assert_eq!(t.app.lyrics_overrides.get(&track).map(PathBuf::from), Some(t.path("dropped.lrc")));
}
