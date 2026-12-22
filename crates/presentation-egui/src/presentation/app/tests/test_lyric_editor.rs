//! The timing editor in the real app: opening, tapping, keys, playback, leaving and saving.

use std::path::PathBuf;

use eframe::egui::{self, Event, Key, Modifiers};
use lrc_player_application::dto::LyricsShiftDto;
use lrc_player_application::infrastructure::audio::engine::{EngineEvent, EngineSnapshot, EngineState};
use lrc_player_application::infrastructure::lyrics::{lrc_backup_path, Lyrics, LyricDocument};
use lrc_player_domain::model::PlaybackState;

use super::super::lyric_editor_dialogs::{save_notes, Leave, LyricEditorModal};
use super::super::tests::test_app;
use super::super::{GuiApp, Modal, RepeatMode};
use super::{tap_position, LyricEditor};
use crate::presentation::ui::{views::lyric_editor::LyricEditorAction as A, Page, Tr, UiAction};

struct T {
    dir: tempfile::TempDir,
    ctx: egui::Context,
    app: GuiApp,
}

impl T {
    /// Two queued tracks; the first one plays, with `lrc` beside it.
    fn new(lrc: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        app.queue = ["song.flac", "other.flac"].map(|n| dir.path().join(n).to_string_lossy().into_owned()).to_vec();
        app.on_track_changed(Some(0), app.queue[0].clone());
        app.playback_state = PlaybackState::Playing;
        let mut t = Self { dir, ctx, app };
        t.app.lyrics_discovered_for = t.app.play_path.clone();
        if let Some(lrc) = lrc {
            std::fs::write(t.lrc(), lrc).unwrap();
            t.app.set_lyrics_candidates(Lyrics::rank_candidates([t.lrc()]));
        }
        t
    }

    fn opened(lrc: &str) -> Self {
        let mut t = Self::new(Some(lrc));
        t.act(A::Open);
        assert!(t.app.ui.lyric_editor.is_some());
        t
    }

    fn lrc(&self) -> PathBuf {
        self.dir.path().join("song.lrc")
    }

    fn file(&self) -> String {
        std::fs::read_to_string(self.lrc()).unwrap()
    }

    fn act(&mut self, action: A) {
        self.app.dispatch(&self.ctx, UiAction::LyricEditor(action));
    }

    fn tap_at(&mut self, ms: u64) {
        self.app.play_position_ms = ms;
        self.act(A::Tap);
    }

    fn editor(&self) -> &LyricEditor {
        self.app.ui.lyric_editor.as_ref().expect("editor open")
    }

    fn times(&self) -> Vec<Option<u64>> {
        self.editor().doc.lines().iter().map(|l| l.time_ms()).collect()
    }

    fn texts(&self) -> Vec<String> {
        self.editor().doc.lines().iter().map(|l| l.text().to_owned()).collect()
    }

    fn modal(&self) -> Option<&LyricEditorModal> {
        match &self.app.ui.modal {
            Some(Modal::LyricEditor(m)) => Some(m),
            None => None,
            other => panic!("{other:?}"),
        }
    }

    /// One frame with these events; returns the commands sent to the window.
    fn frame(&mut self, events: Vec<Event>) -> Vec<egui::ViewportCommand> {
        self.frame_with(egui::RawInput { events, ..Default::default() })
    }

    fn frame_with(&mut self, mut input: egui::RawInput) -> Vec<egui::ViewportCommand> {
        input.screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 700.0)));
        let mut frame = eframe::Frame::_new_kittest();
        let app = &mut self.app;
        let out = self.ctx.run_ui(input, |ui| {
            eframe::App::logic(app, ui.ctx(), &mut frame);
            eframe::App::ui(app, ui, &mut frame);
        });
        out.viewport_output.get(&egui::ViewportId::ROOT).map(|v| v.commands.clone()).unwrap_or_default()
    }

    /// Where the widget with this label is.
    fn center_of(&mut self, label: &str) -> egui::Pos2 {
        self.ctx.enable_accesskit();
        let screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 700.0)));
        let input = egui::RawInput { screen_rect, ..Default::default() };
        let mut frame = eframe::Frame::_new_kittest();
        let app = &mut self.app;
        let out = self.ctx.run_ui(input, |ui| {
            eframe::App::logic(app, ui.ctx(), &mut frame);
            eframe::App::ui(app, ui, &mut frame);
        });
        let update = out.platform_output.accesskit_update.expect("accessibility tree");
        let node = update.nodes.iter().find(|(_, n)| n.label() == Some(label)).unwrap_or_else(|| panic!("no {label}"));
        let b = node.1.bounds().expect("bounds");
        egui::pos2(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32)
    }

    fn close_window(&mut self) -> Vec<egui::ViewportCommand> {
        let mut input = egui::RawInput::default();
        input.viewports.entry(egui::ViewportId::ROOT).or_default().events.push(egui::ViewportEvent::Close);
        self.frame_with(input)
    }

    fn key(&mut self, key: Key, modifiers: Modifiers) {
        self.frame(vec![press(key, modifiers, true), press(key, modifiers, false)]);
    }
}

fn press(key: Key, modifiers: Modifiers, pressed: bool) -> Event {
    Event::Key { key, physical_key: None, pressed, repeat: false, modifiers }
}

const TWO: &str = "[ti:x]\n[00:01.00]one\n[00:05.00]two\n";

#[test]
fn pasted_text_is_tapped_saved_and_shown() {
    let mut t = T::new(None);
    assert_eq!(t.app.lyric_edit_offer(), Some(false));
    t.act(A::Open);
    let Some(LyricEditorModal::Paste { track, title, .. }) = t.modal().cloned() else { panic!() };
    assert!(t.app.ui.lyric_editor.is_none());
    t.app.ui.modal = None;
    t.app.start_lyric_editor(track, title, LyricDocument::from_pasted_text("one\n\ntwo\r\nthree\n"));
    assert_eq!(t.texts(), ["one", "two", "three"]);

    t.tap_at(1_234);
    t.tap_at(4_000);
    t.tap_at(6_500);
    assert_eq!(t.times(), [Some(1_230), Some(4_000), Some(6_500)]);
    assert_eq!(t.editor().selected, None, "past the last line");
    t.tap_at(9_000);
    assert_eq!(t.times()[2], Some(6_500), "a tap too many changes nothing");

    t.act(A::Save);
    assert_eq!(t.modal(), None);
    assert_eq!(t.file(), "[00:01.23]one\n\n[00:04.00]two\n[00:06.50]three\n");
    let shown = t.app.loaded_timeline.as_ref().unwrap();
    assert_eq!(shown.lines().iter().map(|l| l.start_ms).collect::<Vec<_>>(), [1_230, 4_000, 6_500], "shown at once");
    assert!(!t.editor().doc.is_dirty());

    // From now on it is an ordinary file: saved in place, with a backup.
    t.act(A::Select(0));
    t.act(A::Nudge(100));
    t.act(A::Save);
    assert!(t.file().starts_with("[00:01.33]one"));
    assert!(lrc_backup_path(&t.lrc()).is_file());
}

#[test]
fn offsets_are_contained_once_and_reset_by_saving() {
    let mut t = T::new(Some("[offset:200]\n[00:10.00]<00:10.00>one <00:11.00>two\n[00:20.00]three\n"));
    t.app.set_lyrics_offset(300); // both: lyrics earlier
    t.app.lyrics_shifts.insert(t.app.play_path.clone(), LyricsShiftDto { lines: 1, chars: 0 });
    t.app.lyrics_shift = LyricsShiftDto { lines: 1, chars: 0 };
    t.app.load_lyrics_file(0);
    t.act(A::Open);
    assert_eq!(t.texts(), ["one two", "three"], "no text shift");
    assert_eq!(t.times(), [Some(9_500), Some(19_500)], "as heard");
    t.act(A::Select(1));
    t.tap_at(21_000);
    t.act(A::Save);
    assert!(matches!(t.modal(), Some(LyricEditorModal::Check { leave: None })), "the offset tag goes away: said before");
    t.app.ui.modal = None;
    let ctx = t.ctx.clone();
    t.app.write_lyric_edits(&ctx, false, None);
    assert_eq!(t.file(), "[00:09.50]<00:09.50>one <00:10.50>two\n[00:21.00]three\n");
    assert_eq!((t.app.lyrics_offset_ms, t.app.lyrics_shift.lines), (0, 0));
    assert!(t.app.lyrics_offsets.is_empty() && t.app.lyrics_shifts.is_empty());
    let shown = t.app.loaded_timeline.as_ref().unwrap();
    assert_eq!(shown.position_at(21_000).unwrap().line_index, 1);
    assert_eq!(shown.position_at(20_990).unwrap().line_index, 0);
}

#[test]
fn lyrics_in_the_tags_become_a_new_file() {
    // Timed ones are a candidate, untimed ones are only known to the editor.
    let mut t = T::new(None);
    let track = PathBuf::from(&t.app.play_path);
    std::fs::write(&track, b"audio").unwrap();
    t.app.set_lyrics_candidates(vec![Lyrics::embedded_candidate(&track, "[re:tool]\n[00:01.00]one\n").unwrap()]);
    t.act(A::Open);
    assert!(!t.editor().doc.is_dirty());
    t.act(A::Nudge(10));
    t.act(A::Save);
    assert_eq!(t.file(), "[re:tool]\n[00:01.01]one\n");
    assert_eq!(std::fs::read(&track).unwrap(), b"audio");
    assert!(!t.app.selected_lyrics_embedded());

    let mut t = T::new(None);
    t.app.ui.tag_lyrics = Some((t.app.play_path.clone(), "one\ntwo".into()));
    assert_eq!(t.app.lyric_edit_offer(), Some(true));
    t.act(A::Open);
    assert_eq!(t.texts(), ["one", "two"]);

    // An existing file is not replaced, and a save that fails keeps the edits.
    std::fs::write(t.lrc(), "mine").unwrap();
    t.tap_at(1_000);
    t.tap_at(2_000);
    t.act(A::Save);
    assert_eq!(t.file(), "mine");
    assert_eq!(t.times(), [Some(1_000), Some(2_000)]);
    assert!(t.editor().doc.is_dirty());
}

#[test]
fn an_untimed_file_is_edited_in_place_and_untimed_lines_are_the_users_choice() {
    let mut t = T::new(Some("one\ntwo\nthree\n"));
    assert_eq!(t.app.lyric_edit_offer(), Some(true));
    t.act(A::Open);
    t.tap_at(1_000);
    t.act(A::Save);
    let Some(LyricEditorModal::Check { .. }) = t.modal() else { panic!() };
    assert!(save_notes(&t.editor().doc, Tr::JA)[0].contains("2 行"));
    assert_eq!(t.file(), "one\ntwo\nthree\n", "nothing written yet");
    let ctx = t.ctx.clone();
    t.app.ui.modal = None;
    t.app.write_lyric_edits(&ctx, false, None);
    assert_eq!(t.file(), "[00:01.00]one\ntwo\nthree\n");
    assert_eq!(t.app.loaded_timeline.as_ref().unwrap().len(), 1);

    t.act(A::Nudge(10)); // (an untimed line: nothing to move)
    assert!(!t.editor().doc.is_dirty());
    t.act(A::Select(0));
    t.act(A::Nudge(-10));
    t.app.estimate_and_save_lyric_edits(&ctx, None);
    assert!(t.times().iter().all(Option::is_some));
    assert_eq!(t.app.loaded_timeline.as_ref().unwrap().len(), 3);
}

#[test]
fn a_file_changed_meanwhile_is_only_overwritten_on_request() {
    let mut t = T::opened(TWO);
    t.act(A::Nudge(100));
    std::fs::write(t.lrc(), "[00:09.00]theirs\n").unwrap();
    t.act(A::Save);
    assert_eq!(t.modal(), Some(&LyricEditorModal::Overwrite { missing: false, leave: None }));
    assert_eq!(t.file(), "[00:09.00]theirs\n");
    let ctx = t.ctx.clone();
    t.app.write_lyric_edits(&ctx, true, Some(Leave::Close));
    assert!(t.file().contains("[00:01.10]one"));
    assert!(t.app.ui.lyric_editor.is_none(), "goes on to what was asked for before");
}

#[test]
fn only_what_is_heard_of_the_edited_track_is_recorded() {
    let snap = |path: &str, state| EngineSnapshot {
        state,
        path: Some(path.into()),
        position_ms: 4_321,
        duration_ms: None,
        device: None,
        underruns: 0,
        volume: 1.0,
        muted: false,
        signal: None,
    };
    assert_eq!(tap_position(&snap("/a", EngineState::Playing), "/a"), Some(4_321));
    assert_eq!(tap_position(&snap("/b", EngineState::Playing), "/a"), None, "the next track has begun");
    assert_eq!(tap_position(&snap("/a", EngineState::Loading), "/a"), None);
    assert_eq!(tap_position(&snap("/a", EngineState::Paused), "/a"), None);

    let mut t = T::opened("one\ntwo\n");
    t.app.play_position_ms = 2_000;
    t.app.pending_seek_ms = Some(9_000);
    t.act(A::Tap);
    assert_eq!(t.times(), [None, None], "a seek is on its way");
    t.app.pending_seek_ms = None;

    // Media key "next": the editor stays, but records nothing until the user is back.
    let (first, second) = (t.app.queue[0].clone(), t.app.queue[1].clone());
    t.app.on_track_changed(Some(1), second.clone());
    t.app.playback_state = PlaybackState::Playing;
    t.tap_at(3_000);
    t.act(A::PlayLine);
    assert_eq!(t.times(), [None, None]);
    assert_eq!(t.app.play_path, second);
    t.frame(vec![]);
    t.act(A::ReturnToTrack);
    assert_eq!((t.app.play_path.as_str(), t.app.current_queue_index), (first.as_str(), Some(0)));
    t.app.playback_state = PlaybackState::Playing;
    t.tap_at(1_000);
    assert_eq!(t.times(), [Some(1_000), None]);
}

#[test]
fn saving_while_another_track_plays_does_not_touch_that_one() {
    let mut t = T::new(Some(TWO));
    t.app.set_lyrics_offset(500);
    t.act(A::Open);
    t.act(A::Nudge(10));
    t.app.on_track_changed(Some(1), t.app.queue[1].clone());
    t.app.set_lyrics_offset(700);
    t.act(A::Save);
    assert!(t.file().contains("[00:00.51]one"));
    assert_eq!(t.app.lyrics_offset_ms, 700);
    assert_eq!(t.app.lyrics_offsets.len(), 1, "only the edited track's offset is reset");
    assert!(t.app.loaded_timeline.is_none());
}

#[test]
fn playback_does_not_move_on_while_the_editor_is_open() {
    for repeat in [RepeatMode::Off, RepeatMode::All, RepeatMode::One] {
        let mut t = T::new(Some(TWO));
        t.app.set_repeat(repeat);
        t.act(A::Open);
        let track = t.app.play_path.clone();
        t.app.handle_engine_event(EngineEvent::TrackFinished { path: track.clone().into() });
        assert_eq!(t.app.play_path, track, "{repeat:?}");
        assert_eq!(t.app.playback_state, PlaybackState::Stopped);
        // Also with "stop at the end of the track", which would load the next one.
        t.app.sleep_timer = Some(super::super::sleep_timer::SleepTimer::EndOfTrack);
        t.app.handle_engine_event(EngineEvent::TrackFinished { path: track.clone().into() });
        assert_eq!(t.app.play_path, track);

        t.act(A::Close);
        assert!(t.app.ui.lyric_editor.is_none());
        t.app.set_repeat(RepeatMode::All);
        t.app.handle_engine_event(EngineEvent::TrackFinished { path: track.into() });
        assert_eq!(t.app.current_queue_index, Some(1), "as usual afterwards");
    }
}

#[test]
fn the_engine_gets_no_successor_while_the_editor_is_open() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let mut app = test_app(&ctx, dir.path(), true);
    app.config.crossfade_ms = 6_000;
    app.queue = ["a.flac", "b.flac"].map(|n| dir.path().join(n).to_string_lossy().into_owned()).to_vec();
    app.on_track_changed(Some(0), app.queue[0].clone());
    app.update_gapless_next();
    assert_eq!(app.pending_next.as_ref().map(|n| n.0), Some(1));
    assert_eq!(app.crossfade_sent, 6_000);
    app.start_lyric_editor(app.play_path.clone(), String::new(), LyricDocument::from_pasted_text("one"));
    assert_eq!((app.pending_next.clone(), app.crossfade_sent), (None, 0), "taken back");
    app.set_repeat(RepeatMode::One);
    assert_eq!(app.pending_next, None);
    app.finish_leaving_lyric_editor(&ctx, Leave::Close);
    assert!(app.pending_next.is_some());
}

#[test]
fn unsaved_changes_ask_before_leaving() {
    let mut t = T::opened(TWO);
    let page = t.app.ui.page;
    assert_ne!(page, Page::Settings);
    // Unchanged: leaves at once.
    t.app.dispatch(&t.ctx.clone(), UiAction::Navigate(Page::Settings));
    assert!(t.app.ui.lyric_editor.is_none() && t.app.ui.page == Page::Settings);

    t.act(A::Open);
    t.act(A::Nudge(10));
    let ctx = t.ctx.clone();
    for action in [UiAction::Navigate(Page::Albums), UiAction::OpenPlaylist("x".into()), UiAction::FocusSearch, UiAction::Back] {
        t.app.ui.modal = None;
        t.app.dispatch(&ctx, action.clone());
        assert!(matches!(t.modal(), Some(LyricEditorModal::Unsaved { .. })), "{action:?}");
        assert_eq!(t.app.ui.page, Page::Settings);
    }
    assert_eq!(t.modal(), Some(&LyricEditorModal::Unsaved { leave: Leave::Close }), "back closes the editor");

    // Saving first goes on to where the user wanted to go.
    t.app.save_lyric_edits(&ctx, Some(Leave::Then(Box::new(UiAction::Navigate(Page::Albums)))));
    assert!(t.app.ui.lyric_editor.is_none() && t.app.ui.page == Page::Albums);
    assert!(t.file().contains("[00:01.01]one"));
}

#[test]
fn quitting_asks_while_there_are_unsaved_changes() {
    use egui::ViewportCommand as C;
    let mut t = T::opened(TWO);
    assert!(!t.close_window().contains(&C::CancelClose), "nothing to lose");
    t.act(A::Nudge(10));
    assert!(t.close_window().contains(&C::CancelClose));
    assert_eq!(t.modal(), Some(&LyricEditorModal::Unsaved { leave: Leave::Quit }));

    // Enter is "save": the window then closes by itself.
    let commands = [t.frame(vec![press(Key::Enter, Modifiers::NONE, true)]), t.frame(vec![])].concat();
    assert!(commands.contains(&C::Close), "{commands:?}");
    assert!(!t.close_window().contains(&C::CancelClose));
    assert!(t.file().contains("[00:01.01]one"));
}

#[test]
fn keys_have_their_editor_meaning() {
    let mut t = T::opened("one\ntwo\nthree\n");
    let volume = t.app.volume;
    t.app.play_position_ms = 1_500;
    t.key(Key::Space, Modifiers::NONE);
    assert_eq!(t.times(), [Some(1_500), None, None]);
    assert!(t.app.is_playing(), "not the global play / pause");
    // The key repeat of a held Space stamps nothing.
    t.frame(vec![press(Key::Space, Modifiers::NONE, true), press(Key::Space, Modifiers::NONE, true)]);
    assert_eq!(t.times(), [Some(1_500), Some(1_500), None]);
    t.frame(vec![press(Key::Space, Modifiers::NONE, false)]);

    t.key(Key::ArrowUp, Modifiers::NONE);
    t.key(Key::ArrowRight, Modifiers::NONE);
    t.key(Key::ArrowRight, Modifiers::SHIFT);
    t.key(Key::ArrowLeft, Modifiers::NONE);
    assert_eq!(t.times()[1], Some(1_600));
    assert_eq!((t.app.volume, t.app.pending_seek_ms, t.app.current_queue_index), (volume, None, Some(0)));

    t.key(Key::Z, Modifiers::COMMAND);
    assert_eq!(t.times()[1], Some(1_610));
    t.key(Key::Y, Modifiers::COMMAND);
    assert_eq!(t.times()[1], Some(1_600));
    t.key(Key::Z, Modifiers::COMMAND);
    t.key(Key::Z, Modifiers::COMMAND | Modifiers::SHIFT);
    assert_eq!(t.times()[1], Some(1_600));
    t.key(Key::Delete, Modifiers::NONE);
    assert_eq!(t.times()[1], None);

    // Back to redo the line before, with a lead-in.
    t.app.play_position_ms = 9_000;
    t.key(Key::Backspace, Modifiers::NONE);
    assert_eq!(t.editor().selected, Some(0));
    assert_eq!(t.app.play_position_ms, 0);

    t.key(Key::P, Modifiers::NONE);
    assert!(!t.app.is_playing());
}

/// The release of the mouse button comes later than the beat.
#[test]
fn the_button_stamps_when_it_is_pressed_not_when_it_is_released() {
    let mut t = T::opened("one\ntwo\nthree\n");
    t.frame(vec![]);
    let pos = t.center_of(Tr::JA.t("lyric_edit.tap"));
    let button = |pressed| Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
    t.frame(vec![Event::PointerMoved(pos)]);
    t.app.play_position_ms = 1_000;
    t.frame(vec![button(true)]);
    assert_eq!(t.times(), [Some(1_000), None, None]);
    t.app.play_position_ms = 1_150;
    t.frame(vec![]);
    t.frame(vec![button(false)]);
    t.frame(vec![]);
    assert_eq!(t.times(), [Some(1_000), None, None], "once");
    // Both within one frame.
    t.app.play_position_ms = 2_000;
    t.frame(vec![button(true), button(false)]);
    t.frame(vec![]);
    assert_eq!(t.times(), [Some(1_000), Some(2_000), None]);
}

#[test]
fn a_text_field_gets_the_keys_while_it_has_the_focus() {
    let mut t = T::opened("[00:01.00]one <00:02.00>two\n[00:05.00]three\n");
    t.key(Key::F2, Modifiers::NONE);
    t.frame(vec![]);
    assert!(t.ctx.text_edit_focused());
    t.frame(vec![press(Key::Space, Modifiers::NONE, true), Event::Text(" ".into()), Event::Text("x".into()), press(Key::Space, Modifiers::NONE, false)]);
    t.key(Key::ArrowLeft, Modifiers::NONE);
    assert_eq!(t.texts()[0], "one two x");
    assert_eq!(t.times(), [Some(1_000), Some(5_000)]);
    assert_eq!(t.editor().doc.lines()[0].word_marks().len(), 1, "the words keep their times");
    let page = t.app.ui.page;
    for (key, modifiers) in [(Key::M, Modifiers::NONE), (Key::Comma, Modifiers::COMMAND), (Key::ArrowRight, Modifiers::SHIFT)] {
        t.key(key, modifiers);
    }
    assert_eq!((t.app.muted, t.app.current_queue_index, t.app.ui.page), (false, Some(0), page));
    assert!(t.editor().view.editing.is_some());

    // Enter ends typing; undo then takes back the text as one step.
    t.key(Key::Enter, Modifiers::NONE);
    assert!(t.editor().view.editing.is_none());
    t.frame(vec![]);
    t.key(Key::Z, Modifiers::COMMAND);
    assert_eq!(t.texts()[0], "one two");
    assert!(!t.editor().doc.is_dirty());
}

/// The mouse's back button counts while a line is typed: like everything that leaves the
/// editor it asks first, with the typed text among the changes.
#[test]
fn the_back_button_asks_while_a_line_is_typed() {
    let mut t = T::opened(TWO);
    t.key(Key::F2, Modifiers::NONE);
    t.frame(vec![]);
    t.frame(vec![Event::Text("x".into())]);
    let pos = egui::pos2(5.0, 5.0);
    let back = |pressed| Event::PointerButton { pos, button: egui::PointerButton::Extra1, pressed, modifiers: Modifiers::NONE };
    t.frame(vec![Event::PointerMoved(pos), back(true)]);
    assert!(matches!(t.modal(), Some(LyricEditorModal::Unsaved { leave: Leave::Close })), "{:?}", t.app.ui.modal);
    assert_eq!(t.texts()[0], "onex");
    t.frame(vec![back(false)]);
    assert!(t.app.ui.lyric_editor.is_some());
}

#[test]
fn lines_are_inserted_deleted_and_sorted_only_on_request() {
    let mut t = T::opened("[00:01.00]one\n[00:05.00]two\n");
    t.act(A::InsertBelow);
    let id = t.editor().doc.lines()[1].id();
    assert_eq!(t.editor().view.editing.as_ref().map(|e| e.id), Some(id), "ready for typing");
    t.act(A::SetText { index: 1, text: "between".into() });
    t.act(A::EndEdit);
    t.act(A::Tap);
    assert_eq!(t.editor().selected, Some(2));
    t.act(A::Select(1));
    t.tap_at(7_000);
    assert_eq!(t.texts(), ["one", "between", "two"], "marked, not moved");
    assert_eq!(t.editor().derived.late, [false, false, true]);
    t.act(A::SortByTime);
    assert_eq!(t.texts(), ["one", "two", "between"]);
    t.act(A::Undo);
    t.act(A::Select(1));
    t.act(A::DeleteLine);
    t.act(A::InsertAbove);
    assert_eq!(t.texts(), ["one", "", "two"]);
}

#[test]
fn other_ways_to_change_the_lyrics_wait_for_the_editor() {
    let mut t = T::opened(TWO);
    let ctx = t.ctx.clone();
    t.app.config.align_command = "true".into();
    t.app.config.fetch_lyrics_online = true;
    for action in [
        UiAction::LyricOffsetDelta(100),
        UiAction::LyricShiftLines(1),
        UiAction::SaveLyricOffset,
        UiAction::GenerateLyricTiming,
        UiAction::FetchLyricsOnline,
    ] {
        t.app.dispatch(&ctx, action);
    }
    let dropped = t.dir.path().join("dropped.lrc");
    std::fs::write(&dropped, "[00:01.00]x\n").unwrap();
    t.app.attach_lrc(&dropped);
    assert_eq!((t.app.lyrics_offset_ms, t.app.lyrics_shift.lines), (0, 0));
    assert!(t.app.ui.align_job.is_none() && t.app.ui.fetch_job.is_none() && t.app.lyrics_overrides.is_empty());
    assert_eq!(t.file(), TWO);

    // The bulk download delivers lyrics meanwhile: the editor keeps its text and its file.
    let track = t.app.play_path.clone();
    t.app.install_fetched_lyrics(&track, &dropped, true);
    t.act(A::Nudge(10));
    t.act(A::Save);
    assert_eq!(std::fs::read_to_string(&dropped).unwrap(), "[00:01.00]x\n");
    assert!(t.file().contains("[00:01.01]one"));
    assert_eq!(t.app.loaded_timeline.as_ref().unwrap().lines()[0].start_ms, 1_010, "what was edited is shown");
}

#[cfg(unix)]
#[test]
fn the_editor_does_not_open_while_timing_is_generated() {
    let mut t = T::new(Some(TWO));
    t.app.config.align_command = "sh -c 'sleep 1'".into();
    let ctx = t.ctx.clone();
    t.app.start_lyric_alignment(&ctx);
    t.act(A::Open);
    assert!(t.app.ui.lyric_editor.is_none() && t.app.ui.modal.is_none());
}

/// Only the rows in view are drawn, wherever the selection is.
#[test]
fn a_long_lyric_draws_a_screenful() {
    let text: String = (0..500).map(|i| format!("[{:02}:{:02}.00]line {i}\n", i / 60, i % 60)).collect();
    let mut t = T::opened(&text);
    for line in [0, 250, 499] {
        t.act(A::Select(line));
        t.act(A::MoveSelection(0));
        t.frame(vec![]);
        t.ctx.enable_accesskit();
        let mut input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 700.0))), ..Default::default() };
        input.time = Some(100.0 + line as f64);
        let mut frame = eframe::Frame::_new_kittest();
        let app = &mut t.app;
        let out = t.ctx.run_ui(input, |ui| {
            eframe::App::logic(app, ui.ctx(), &mut frame);
            eframe::App::ui(app, ui, &mut frame);
        });
        let update = out.platform_output.accesskit_update.expect("accessibility tree");
        let rows: Vec<String> = update.nodes.iter().filter_map(|(_, n)| n.label()).filter(|l| l.contains(" line ")).map(str::to_owned).collect();
        assert!((5..40).contains(&rows.len()), "{} rows", rows.len());
        assert!(rows.iter().any(|r| r.ends_with(&format!(" line {line}"))), "line {line} is in view: {rows:?}");
    }
}
