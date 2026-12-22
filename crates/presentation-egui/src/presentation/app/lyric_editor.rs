//! Lyric timing editor: which lyrics are opened, how it works together with playback and with
//! the other things that change lyrics, and saving. The document is `LyricDocument`, the page
//! `ui/views/lyric_editor.rs`, the questions `app/lyric_editor_dialogs.rs`.
//!
//! While it is open it replaces the page. It belongs to one track:
//! - Playback stops at the end of a track instead of moving on ([`GuiApp::editor_holds_playback`]).
//! - If another track gets loaded anyway (media keys, queue panel), nothing can be stamped until
//!   the user returns to the edited one.
//! - The offset, the text shift, the timing command and the online lookup are refused for its
//!   lyrics ([`GuiApp::refuse_during_lyric_edit`]); it is not opened while one of them runs.
//!
//! Times are playback positions with every offset contained, so a save resets the user's offset
//! and text shift. The document is read from the file or tag, never from the displayed timeline
//! (which may hold a text shift and estimated karaoke).

use std::path::Path;
use std::sync::Arc;

use eframe::egui::{self, Ui};
use lrc_player_application::infrastructure::audio::engine::{EngineSnapshot, EngineState};
use lrc_player_application::infrastructure::lyrics::{DiskState, LyricDocument, Lyrics, SaveOutcome};
use lrc_player_domain::model::PlaybackState;

use super::lyric_editor_dialogs::{Leave, LyricEditorModal};
use super::{GuiApp, Modal};
use crate::presentation::ui::{
    i18n::Tr,
    text::{self, TextLang},
    views::lyric_editor::{lyric_editor, EditingLine, LyricEditorAction, LyricEditorProps, LyricEditorViewState},
    UiAction,
};

/// Playback starts this long before a line that is to be stamped again.
const REDO_LEAD_MS: u64 = 3_000;

pub(crate) struct LyricEditor {
    /// Path of the edited track.
    pub(crate) track: String,
    title: String,
    pub(crate) doc: LyricDocument,
    pub(crate) view: LyricEditorViewState,
    /// `None` after the last line was stamped.
    pub(crate) selected: Option<usize>,
    /// Word times lost to the text edit in progress.
    dropped_words: usize,
    derived: Derived,
}

/// What the page shows about the document, recomputed only after an edit.
#[derive(Default)]
struct Derived {
    late: Vec<bool>,
    late_count: usize,
    untimed: usize,
    context: TextLang,
    dirty: bool,
}

impl LyricEditor {
    fn new(track: String, title: String, doc: LyricDocument) -> Self {
        let first_untimed = doc.lines().iter().position(|l| l.time_ms().is_none());
        let mut editor = Self {
            track,
            title,
            selected: (!doc.lines().is_empty()).then(|| first_untimed.unwrap_or(0)),
            doc,
            view: LyricEditorViewState::new(),
            dropped_words: 0,
            derived: Derived::default(),
        };
        editor.refresh();
        editor
    }

    /// Call after every edit.
    fn refresh(&mut self) {
        let lines = self.doc.lines();
        let late = self.doc.out_of_order();
        self.derived = Derived {
            late_count: late.iter().filter(|&&l| l).count(),
            late,
            untimed: lines.iter().filter(|l| l.time_ms().is_none() && !l.is_blank()).count(),
            context: text::dominant_lang(lines.iter().map(|l| l.text())),
            dirty: self.doc.is_dirty(),
        };
        self.selected = self.selected.filter(|_| !lines.is_empty()).map(|s| s.min(lines.len() - 1));
    }

    fn select(&mut self, index: Option<usize>) {
        self.selected = index.filter(|&i| i < self.doc.lines().len());
        self.view.reveal = true;
    }

    fn start_edit(&mut self) {
        self.view.editing = self.selected.and_then(|i| self.doc.lines().get(i)).map(|l| EditingLine::new(l));
        self.view.reveal = true;
    }

    /// The latest line that has started at `position_ms`.
    fn sounding(&self, position_ms: u64) -> Option<usize> {
        let started = self.doc.lines().iter().enumerate().filter_map(|(i, l)| Some((l.time_ms().filter(|&t| t <= position_ms)?, i)));
        started.max().map(|(_, i)| i)
    }
}

/// Position to stamp: what is heard now, if that is `track` and it is playing.
fn tap_position(snap: &EngineSnapshot, track: &str) -> Option<u64> {
    let ours = snap.path.as_deref().is_some_and(|p| p == Path::new(track));
    (ours && snap.state == EngineState::Playing).then_some(snap.position_ms)
}

/// Where the lyrics to edit come from.
enum LyricSource {
    File(std::path::PathBuf),
    Tags(Arc<str>),
}

impl GuiApp {
    // ---- state others ask for ----

    /// The queue must not move on by itself.
    pub(crate) fn editor_holds_playback(&self) -> bool {
        self.ui.lyric_editor.is_some()
    }

    /// The lyrics shown now are being edited.
    pub(crate) fn lyrics_in_editor(&self) -> bool {
        self.ui.lyric_editor.as_ref().is_some_and(|e| {
            let shown = self.selected_lyrics_index.and_then(|i| self.lyrics_candidates.get(i));
            e.track == self.play_path || shown.is_some_and(|c| !c.embedded && Some(c.path.as_path()) == e.doc.path())
        })
    }

    /// Says so and returns true when the lyrics shown now cannot be changed from elsewhere.
    pub(crate) fn refuse_during_lyric_edit(&mut self) -> bool {
        let refuse = self.lyrics_in_editor();
        if refuse {
            let tr = self.tr();
            self.toast_info(tr.t("toast.lyric_edit_open").to_owned());
        }
        refuse
    }

    fn lyric_source(&self) -> Option<LyricSource> {
        let candidate = self.selected_lyrics_index.and_then(|i| self.lyrics_candidates.get(i)).or(self.lyrics_candidates.first());
        match candidate {
            Some(c) if c.embedded => c.embedded_text.clone().map(LyricSource::Tags),
            Some(c) => Some(LyricSource::File(c.path.clone())),
            None => self.ui.tag_lyrics.as_ref().filter(|(track, _)| *track == self.play_path).map(|(_, text)| LyricSource::Tags(text.clone())),
        }
    }

    /// What the editor starts with for a track whose lyrics cannot be shown: `Some(true)` = its
    /// untimed lyrics, `Some(false)` = text to paste, `None` = not known yet or no track.
    pub(crate) fn lyric_edit_offer(&self) -> Option<bool> {
        let ready = !self.play_path.is_empty() && self.lyrics_discovered_for == self.play_path;
        ready.then(|| self.lyric_source().is_some())
    }

    // ---- opening and leaving ----

    fn open_lyric_editor(&mut self) {
        let tr = self.tr();
        if self.play_path.is_empty() || self.ui.lyric_editor.is_some() {
            return;
        }
        let source = self.lyric_source();
        let file = match &source {
            Some(LyricSource::File(path)) => Some(path.as_path()),
            _ => None,
        };
        if self.ui.align_job.as_ref().is_some_and(|j| j.is_for(&self.play_path) || Some(j.lrc()) == file) {
            self.toast_info(tr.t("toast.lyric_edit_aligning").to_owned());
            return;
        }
        if self.lyrics_fetch_running() {
            self.toast_info(tr.t("toast.lyric_edit_fetching").to_owned());
            return;
        }
        let doc = match source {
            Some(LyricSource::File(path)) => match LyricDocument::open(&path, self.lyrics_offset_ms) {
                Ok(doc) => Some(doc),
                Err(err) => {
                    self.toast_error(tr.f("toast.lyrics_load_failed", &[&format!("{err:#}")]));
                    return;
                }
            },
            Some(LyricSource::Tags(text)) => Some(LyricDocument::parse(&text, self.lyrics_offset_ms)),
            None => None,
        };
        let (track, title) = (self.play_path.clone(), self.current_title());
        match doc.filter(|d| !d.lines().is_empty()) {
            Some(doc) => self.start_lyric_editor(track, title, doc),
            None => self.ui.modal = Some(Modal::LyricEditor(LyricEditorModal::Paste { track, title, text: String::new() })),
        }
    }

    pub(super) fn start_lyric_editor(&mut self, track: String, title: String, doc: LyricDocument) {
        self.ui.lyric_editor = Some(LyricEditor::new(track, title, doc));
        self.ui.panel_waits = true;
        // The engine may already have the next track, near the end even in its buffer.
        self.update_gapless_next();
        if let Some(engine) = &self.engine {
            engine.take_back_next();
        }
    }

    /// Whether `action` shows another page, which means leaving the editor.
    fn leaves_lyric_editor(action: &UiAction) -> bool {
        matches!(
            action,
            UiAction::Navigate(_)
                | UiAction::Back
                | UiAction::FocusSearch
                | UiAction::OpenPlaylist(_)
                | UiAction::OpenAlbum(_)
                | UiAction::OpenArtist(_)
                | UiAction::OpenArtistAs { .. }
                | UiAction::ShowArtist(_)
                | UiAction::ShowAlbum { .. }
                | UiAction::ShowAlbumOfTrack(_)
                | UiAction::LyricEditor(LyricEditorAction::Open)
        )
    }

    /// Takes an action that would leave the open editor: it follows once the editor is closed,
    /// after a question if there are unsaved changes. Returns whether the action was taken.
    pub(crate) fn leave_lyric_editor_for(&mut self, ctx: &egui::Context, action: &UiAction) -> bool {
        let Some(editor) = &self.ui.lyric_editor else { return false };
        if !Self::leaves_lyric_editor(action) {
            return false;
        }
        match action {
            // Back leaves the editor like a detail page.
            UiAction::Back => self.leave_lyric_editor(ctx, Leave::Close),
            UiAction::LyricEditor(LyricEditorAction::Open) if editor.track == self.play_path => {}
            _ => self.leave_lyric_editor(ctx, Leave::Then(Box::new(action.clone()))),
        }
        true
    }

    fn leave_lyric_editor(&mut self, ctx: &egui::Context, leave: Leave) {
        self.end_lyric_text_edit();
        if self.ui.lyric_editor.as_ref().is_some_and(|e| e.doc.is_dirty()) {
            self.ui.modal = Some(Modal::LyricEditor(LyricEditorModal::Unsaved { leave }));
        } else {
            self.finish_leaving_lyric_editor(ctx, leave);
        }
    }

    /// Closes the editor (unsaved changes are gone) and goes on.
    pub(super) fn finish_leaving_lyric_editor(&mut self, ctx: &egui::Context, leave: Leave) {
        self.ui.lyric_editor = None;
        self.ui.panel_waits = false;
        self.update_gapless_next();
        match leave {
            Leave::Close => {}
            Leave::Then(action) => self.dispatch(ctx, *action),
            Leave::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        }
    }

    /// Keeps the window open while there are unsaved lyrics, and asks (called every frame).
    pub(crate) fn guard_quit_during_lyric_edit(&mut self, ctx: &egui::Context) {
        if self.ui.lyric_editor.as_ref().is_some_and(|e| e.doc.is_dirty()) && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            // Closed from the taskbar or the media overlay: the question must be seen.
            if ctx.input(|i| i.viewport().minimized.unwrap_or(false)) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            self.leave_lyric_editor(ctx, Leave::Quit);
        }
    }

    // ---- editing ----

    pub(crate) fn lyric_editor_action(&mut self, ctx: &egui::Context, action: LyricEditorAction) {
        use LyricEditorAction as A;
        // An edit from elsewhere ends typing first.
        if !matches!(action, A::SetText { .. } | A::EndEdit | A::StartEdit) {
            self.end_lyric_text_edit();
        }
        match action {
            A::Open => return self.open_lyric_editor(),
            A::Close => return self.leave_lyric_editor(ctx, Leave::Close),
            A::Save => return self.save_lyric_edits(ctx, None),
            A::Tap => return self.tap_lyric_line(),
            A::PlayLine => return self.play_lyric_line(),
            A::RedoPrevious => return self.redo_previous_lyric_line(),
            A::ReturnToTrack => return self.return_to_edited_track(),
            A::EndEdit => return self.end_lyric_text_edit(),
            _ => {}
        }
        let Some(e) = &mut self.ui.lyric_editor else { return };
        let count = e.doc.lines().len();
        match action {
            A::Select(i) => {
                e.selected = (i < count).then_some(i);
                return;
            }
            A::MoveSelection(by) => {
                // From behind the last line, up is the last one.
                let from = e.selected.map_or(count as i64, |s| s as i64);
                e.select(Some((from + i64::from(by)).clamp(0, (count as i64 - 1).max(0)) as usize));
                return;
            }
            A::StartEdit => return e.start_edit(),
            A::SetText { index, text } => e.dropped_words += e.doc.set_text(index, &text),
            A::InsertAbove | A::InsertBelow => {
                let at = match (e.selected, action) {
                    (Some(s), A::InsertAbove) => s,
                    (Some(s), _) => s + 1,
                    (None, _) => count,
                };
                let at = e.doc.insert_line(at, "");
                e.select(Some(at));
                e.start_edit();
            }
            A::Undo => match e.doc.undo() {
                Some(line) => e.select(Some(line)),
                None => return,
            },
            A::Redo => match e.doc.redo() {
                Some(line) => e.select(Some(line)),
                None => return,
            },
            A::SortByTime => {
                let id = e.selected.map(|s| e.doc.lines()[s].id());
                e.doc.sort_by_time();
                e.select(e.doc.lines().iter().position(|l| Some(l.id()) == id));
            }
            A::Nudge(_) | A::ClearTime | A::DeleteLine => {
                let Some(line) = e.selected else { return };
                match action {
                    A::Nudge(ms) => e.doc.nudge(line, ms),
                    A::ClearTime => e.doc.set_time(line, None),
                    _ => e.doc.delete_line(line),
                };
                e.view.reveal = true;
            }
            _ => {}
        }
        e.refresh();
    }

    /// The text field was left: typing again is a new undo step.
    fn end_lyric_text_edit(&mut self) {
        let Some(e) = &mut self.ui.lyric_editor else { return };
        if e.view.editing.take().is_none() {
            return;
        }
        e.doc.end_typing();
        let dropped = std::mem::take(&mut e.dropped_words);
        if dropped > 0 {
            let tr = self.tr();
            self.toast_info(tr.f("toast.lyric_edit_words_dropped", &[&dropped]));
        }
    }

    // ---- playback ----

    /// The engine or the page shows another track than the edited one.
    fn lyric_editor_away(&self) -> bool {
        self.ui.lyric_editor.as_ref().is_some_and(|e| e.track != self.play_path)
    }

    /// Audible position of the edited track, asked at the moment of the tap (the frame's own
    /// snapshot is older). `None` while nothing of it is heard or a seek is on its way.
    fn lyric_tap_position(&self) -> Option<u64> {
        let e = self.ui.lyric_editor.as_ref().filter(|_| !self.lyric_editor_away() && self.pending_seek_ms.is_none())?;
        match &self.engine {
            // (sent, but the snapshot still has the old position)
            Some(engine) if engine.jump_pending() => None,
            Some(engine) => tap_position(&engine.snapshot(), &e.track),
            None => (self.playback_state == PlaybackState::Playing).then_some(self.play_position_ms),
        }
    }

    fn tap_lyric_line(&mut self) {
        if self.lyric_editor_away() {
            return;
        }
        if !self.is_playing() {
            return self.play();
        }
        let Some(position) = self.lyric_tap_position() else { return };
        let Some(e) = &mut self.ui.lyric_editor else { return };
        let Some(line) = e.selected else { return };
        let next = e.doc.stamp(line, position);
        e.select(next);
        e.refresh();
    }

    fn play_lyric_line(&mut self) {
        if self.lyric_editor_away() {
            return;
        }
        let Some(start) = self.ui.lyric_editor.as_ref().and_then(|e| e.doc.lines().get(e.selected?)?.time_ms()) else { return };
        self.seek_to(start);
        if !self.is_playing() {
            self.play();
        }
    }

    fn redo_previous_lyric_line(&mut self) {
        let away = self.lyric_editor_away();
        let Some(e) = &mut self.ui.lyric_editor else { return };
        let Some(line) = e.selected.unwrap_or(e.doc.lines().len()).checked_sub(1) else { return };
        e.select(Some(line));
        let start = Self::lead_in(e, line);
        if let Some(start) = start.filter(|_| !away) {
            self.seek_to(start);
        }
    }

    /// A little before `line`, or before the last timed line above it.
    fn lead_in(e: &LyricEditor, line: usize) -> Option<u64> {
        let time = e.doc.lines()[..=line].iter().rev().find_map(|l| l.time_ms())?;
        Some(time.saturating_sub(REDO_LEAD_MS))
    }

    /// Loads the edited track again, paused shortly before the selected line.
    fn return_to_edited_track(&mut self) {
        let Some(e) = self.ui.lyric_editor.as_ref().filter(|_| self.lyric_editor_away()) else { return };
        let start = e.selected.and_then(|line| Self::lead_in(e, line)).unwrap_or(0);
        let track = e.track.clone();
        let index = self.queue.iter().position(|t| *t == track);
        self.start_track(index, track, start, false);
    }

    // ---- saving ----

    /// Saves, after telling what the file will not keep as it is; then leaves, if asked to.
    pub(super) fn save_lyric_edits(&mut self, ctx: &egui::Context, leave: Option<Leave>) {
        self.end_lyric_text_edit();
        let Some(e) = &self.ui.lyric_editor else { return };
        if !e.doc.is_dirty() {
            if let Some(leave) = leave {
                self.finish_leaving_lyric_editor(ctx, leave);
            }
            return;
        }
        if *e.doc.open_report() == Default::default() && e.doc.save_report() == Default::default() {
            self.write_lyric_edits(ctx, false, leave);
        } else {
            self.ui.modal = Some(Modal::LyricEditor(LyricEditorModal::Check { leave }));
        }
    }

    /// Gives the untimed lines estimated times (one undo step), then saves.
    pub(super) fn estimate_and_save_lyric_edits(&mut self, ctx: &egui::Context, leave: Option<Leave>) {
        if let Some(e) = &mut self.ui.lyric_editor {
            e.doc.estimate_untimed();
            e.refresh();
        }
        self.write_lyric_edits(ctx, false, leave);
    }

    pub(super) fn write_lyric_edits(&mut self, ctx: &egui::Context, overwrite: bool, leave: Option<Leave>) {
        let tr = self.tr();
        let fallback = self.lyrics_fallback_dir();
        let Some(e) = &mut self.ui.lyric_editor else { return };
        let file_name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let track = e.track.clone();
        let message = if let Some(path) = e.doc.path().map(Path::to_path_buf) {
            match e.doc.save(overwrite) {
                Ok(SaveOutcome::Saved { backup }) => {
                    self.lyric_edits_saved(&track, &path, None);
                    let key = if backup.is_some() { "toast.lyrics_saved" } else { "toast.lyric_edit_saved_new" };
                    tr.f(key, &[&file_name(&path)])
                }
                Ok(SaveOutcome::NotWritten(state)) => {
                    let missing = state == DiskState::Missing;
                    self.ui.modal = Some(Modal::LyricEditor(LyricEditorModal::Overwrite { missing, leave }));
                    return;
                }
                Err(err) => {
                    self.toast_error(tr.f("toast.lyric_edit_save_failed", &[&format!("{err:#}")]));
                    return;
                }
            }
        } else {
            match super::lyric_fetch::save_lrc(Path::new(&track), &e.doc.to_lrc_string(), fallback.as_deref()) {
                Ok((path, attached)) => {
                    e.doc.mark_saved_as(&path);
                    self.lyric_edits_saved(&track, &path, Some(attached));
                    let key = if attached { "toast.lyric_edit_saved_data" } else { "toast.lyric_edit_saved_new" };
                    tr.f(key, &[&file_name(&path)])
                }
                Err(err) => {
                    self.toast_error(tr.f("toast.lyric_edit_save_failed", &[&err]));
                    return;
                }
            }
        };
        self.toast_success(message);
        if let Some(leave) = leave {
            self.finish_leaving_lyric_editor(ctx, leave);
        }
    }

    /// `path` now holds the edited lyrics of `track`, with offset and text shift contained or
    /// left out: resets both and shows the new lyrics. `new_file`: whether it must be attached.
    fn lyric_edits_saved(&mut self, track: &str, path: &Path, new_file: Option<bool>) {
        self.lyrics_offsets.remove(track);
        self.lyrics_shifts.remove(track);
        if track == self.play_path {
            self.lyrics_shift = Default::default();
            self.set_lyrics_offset(0);
        }
        if let Some(attached) = new_file {
            self.install_fetched_lyrics(track, path, attached);
        } else if track == self.play_path {
            if let Some(saved) = Lyrics::rank_candidates([path.to_path_buf()]).pop() {
                let index = match self.lyrics_candidates.iter().position(|c| c.path == path && !c.embedded) {
                    Some(i) => {
                        self.lyrics_candidates[i] = saved;
                        i
                    }
                    None => {
                        self.lyrics_candidates.insert(0, saved);
                        0
                    }
                };
                self.load_lyrics_file(index);
            }
        }
        if let Some(e) = &mut self.ui.lyric_editor {
            e.refresh();
        }
        self.save_state();
    }

    // ---- page ----

    pub(crate) fn lyric_editor_ui(&mut self, ui: &mut Ui, tr: Tr) -> Vec<UiAction> {
        let away = self.lyric_editor_away();
        let playing = self.is_playing();
        let Some(e) = &mut self.ui.lyric_editor else { return Vec::new() };
        let props = LyricEditorProps {
            title: &e.title,
            lines: e.doc.lines(),
            late: &e.derived.late,
            late_count: e.derived.late_count,
            untimed: e.derived.untimed,
            context: e.derived.context,
            selected: e.selected,
            sounding: if away { None } else { e.sounding(self.play_position_ms) },
            playing: playing && !away,
            position_ms: self.play_position_ms,
            away,
            dirty: e.derived.dirty,
            can_undo: e.doc.can_undo(),
            can_redo: e.doc.can_redo(),
            shifted: self.lyrics_shifts.get(&e.track).is_some_and(|s| !s.is_zero()),
            tr,
        };
        lyric_editor(ui, &props, &mut e.view)
    }
}

#[cfg(test)]
#[path = "tests/test_lyric_editor.rs"]
mod tests;
