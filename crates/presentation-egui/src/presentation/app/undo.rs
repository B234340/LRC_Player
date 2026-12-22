//! "Undo" in the toast of an edit: replacing, clearing and removing from the queue, removing and
//! reordering tracks of a playlist, taking a folder out of the library, using other lyrics
//! (`app/lyric_choice.rs`).
//!
//! One edit of each kind is remembered, for as long as its toast is shown. Undoing must not cost
//! later work, so the button goes away ([`GuiApp::withdraw_undo`]) as soon as the same list was
//! edited again: any later queue edit, a change of that playlist's tracks (not its name or other
//! playlists), its deletion, any change to what is remembered about that track's lyrics (or the
//! timing editor opening on them), or the folder being added again by hand. Other folders may come and
//! go: only the removed one is put back, behind the ones it followed.
//!
//! What undoing a queue edit does to playback:
//! - An edit that left the playing track alone is undone without touching playback, also when
//!   the next track has started since.
//! - Replacing the queue started another track, so undoing it returns to the earlier track and
//!   position, with the earlier shuffled order. It plays only if it played before and something
//!   is playing now: a pause is kept, and so is a stop.
//! - Removing the playing track is undone in the same way while the track that took its place is
//!   still the current one. If playback has moved on, only the entry comes back.
//!
//! Shuffle and repeat stay as they are set now.

use lrc_player_domain::model::PlaybackState;

use super::GuiApp;
use crate::presentation::ui::{widgets::ToastKind, UiAction};

/// Longer than other toasts: the edit may take a moment to notice.
pub(super) const UNDO_SECS: f32 = 8.0;

#[derive(Default)]
pub(crate) struct UndoState {
    last_id: u64,
    /// At most one of each kind.
    steps: Vec<(u64, UndoStep)>,
}

pub(crate) enum UndoStep {
    Queue(QueueUndo),
    Playlist(PlaylistUndo),
    Folder(FolderUndo),
    Lyrics(super::lyric_choice::LyricsUndo),
}

/// The queue and what was playing, before an edit.
pub(crate) struct QueueSnapshot {
    queue: Vec<String>,
    /// Shuffled order (empty when not shuffling).
    order: Vec<usize>,
    current: Option<usize>,
    path: String,
    position_ms: u64,
    state: PlaybackState,
    /// This play is already in the play history.
    counted: bool,
}

pub(crate) enum QueueEdit {
    Replaced,
    Cleared,
    Removed { index: usize },
}

pub(crate) struct QueueUndo {
    edit: QueueEdit,
    before: QueueSnapshot,
    /// `GuiApp::queue_revision` after the edit.
    revision: u64,
    order_after: Vec<usize>,
    /// Current entry and track after the edit.
    current_after: (Option<usize>, String),
}

pub(crate) struct PlaylistUndo {
    id: String,
    before: Vec<String>,
    after: Vec<String>,
    /// `GuiApp::playlists_revision` at which the tracks were last found to be `after`.
    checked: u64,
}

pub(crate) struct FolderUndo {
    path: String,
    lyrics: bool,
    /// The whole list before.
    before: Vec<String>,
}

impl PlaylistUndo {
    pub(crate) fn new(id: String, before: Vec<String>, after: Vec<String>) -> Self {
        Self { id, before, after, checked: 0 }
    }
}

impl FolderUndo {
    pub(crate) fn new(path: String, lyrics: bool, before: Vec<String>) -> Self {
        Self { path, lyrics, before }
    }

    /// Where the folder goes in `list`: behind the nearest one it followed.
    fn position(&self, list: &[String]) -> usize {
        let above = self.before.iter().take_while(|p| **p != self.path);
        above.filter_map(|p| list.iter().position(|q| q == p)).last().map_or(0, |i| i + 1)
    }
}

impl GuiApp {
    /// Shows a toast with an "Undo" button for the edit just made.
    pub(crate) fn offer_undo(&mut self, text: String, step: UndoStep) {
        let kind = std::mem::discriminant(&step);
        // The earlier edit of this kind can no longer be undone, so its toast goes.
        let toasts = &mut self.ui.toasts;
        self.undo.steps.retain(|(id, old)| {
            let other = std::mem::discriminant(old) != kind;
            if !other {
                toasts.dismiss_action(&UiAction::Undo(*id));
            }
            other
        });
        self.undo.last_id += 1;
        let id = self.undo.last_id;
        self.undo.steps.push((id, step));
        let tr = self.tr();
        self.ui.toasts.push_with_action(ToastKind::Info, text, UNDO_SECS, tr.t("toast.undo"), UiAction::Undo(id));
    }

    /// Takes back the offers that no longer hold, and forgets those whose toast is gone (called
    /// every frame before the toasts are drawn).
    pub(crate) fn withdraw_undo(&mut self) {
        if self.undo.steps.is_empty() {
            return;
        }
        let mut steps = std::mem::take(&mut self.undo.steps);
        steps.retain_mut(|(id, step)| {
            let action = UiAction::Undo(*id);
            let holds = self.undo_holds(step);
            if !holds {
                self.ui.toasts.withdraw_action(&action);
            }
            holds && self.ui.toasts.offers(&action)
        });
        self.undo.steps = steps;
    }

    fn undo_holds(&self, step: &mut UndoStep) -> bool {
        match step {
            UndoStep::Queue(undo) => undo.revision == self.queue_revision,
            UndoStep::Playlist(undo) => {
                // (every edit of any playlist bumps the revision)
                if undo.checked != self.playlists_revision {
                    let same = self.playlist_index(&undo.id).is_some_and(|i| self.playlists[i].tracks == undo.after);
                    if !same {
                        return false;
                    }
                    undo.checked = self.playlists_revision;
                }
                true
            }
            UndoStep::Folder(undo) => {
                let list = if undo.lyrics { &self.scan_lrc_targets } else { &self.scan_targets };
                !list.contains(&undo.path)
            }
            UndoStep::Lyrics(undo) => self.lyrics_undo_holds(undo),
        }
    }

    pub(crate) fn undo(&mut self, id: u64) {
        self.ui.toasts.dismiss_action(&UiAction::Undo(id));
        let Some(at) = self.undo.steps.iter().position(|(i, _)| *i == id) else { return };
        let (_, mut step) = self.undo.steps.remove(at);
        if !self.undo_holds(&mut step) {
            return;
        }
        match step {
            UndoStep::Queue(undo) => self.undo_queue_edit(undo),
            UndoStep::Playlist(undo) => {
                let Some(i) = self.playlist_index(&undo.id) else { return };
                self.playlists[i].tracks = undo.before;
                self.save_playlists();
            }
            UndoStep::Folder(undo) => {
                let list = if undo.lyrics { &mut self.scan_lrc_targets } else { &mut self.scan_targets };
                let at = undo.position(list);
                list.insert(at, undo.path);
                self.save_state();
                // Replaces the scan that removes the tracks, or reads them again.
                self.sync_library();
            }
            UndoStep::Lyrics(undo) => self.undo_lyrics_choice(undo),
        }
        let tr = self.tr();
        self.toast_info(tr.t("toast.undone").to_owned());
    }

    // ---- queue ----

    pub(crate) fn queue_snapshot(&mut self) -> QueueSnapshot {
        self.build_play_order();
        QueueSnapshot {
            queue: self.queue.clone(),
            order: self.navigator.order().to_vec(),
            current: self.current_queue_index,
            path: self.play_path.clone(),
            position_ms: self.pending_seek_ms.unwrap_or(self.play_position_ms),
            state: self.playback_state,
            counted: self.play_counted,
        }
    }

    /// Call after the edit is complete.
    pub(crate) fn offer_queue_undo(&mut self, text: String, edit: QueueEdit, before: QueueSnapshot) {
        let undo = QueueUndo {
            edit,
            before,
            revision: self.queue_revision,
            order_after: self.navigator.order().to_vec(),
            current_after: (self.current_queue_index, self.play_path.clone()),
        };
        self.offer_undo(text, UndoStep::Queue(undo));
    }

    fn undo_queue_edit(&mut self, undo: QueueUndo) {
        let QueueUndo { edit, before, order_after, current_after, .. } = undo;
        let track_changed = match edit {
            QueueEdit::Replaced => true,
            QueueEdit::Cleared => false,
            QueueEdit::Removed { index } => {
                before.current == Some(index) && self.current_queue_index == current_after.0 && self.play_path == current_after.1
            }
        };
        let len = before.queue.len();
        self.queue = before.queue;
        self.current_queue_index = match edit {
            _ if track_changed => before.current,
            QueueEdit::Removed { index } => self.current_queue_index.map(|c| c + usize::from(c >= index)),
            _ if self.play_path == before.path => before.current,
            _ => self.queue.iter().position(|p| *p == self.play_path),
        };
        match edit {
            // Shuffle was switched off and on since: the entry joins the tracks still to come.
            QueueEdit::Removed { index } if self.navigator.order() != order_after => {
                self.navigator.inserted(index, 1, self.current_queue_index, false);
            }
            _ => self.navigator.restore_order(before.order, len),
        }
        if track_changed {
            self.return_to_track(before.current, before.path, before.position_ms, before.state);
            self.play_counted = before.counted;
        }
        self.on_queue_changed();
    }

    /// Goes back to a track as it was; it plays only if it did then and playback is on now.
    fn return_to_track(&mut self, index: Option<usize>, path: String, position_ms: u64, state: PlaybackState) {
        let play = self.is_playing();
        // (an error of the track that is left must not skip this one)
        self.pending_error_skip = false;
        self.consecutive_errors = 0;
        if path.is_empty() {
            self.clear_current_track();
            self.current_queue_index = index;
        } else if state == PlaybackState::Stopped {
            self.stop();
            self.on_track_changed(index, path);
            self.play_position_ms = position_ms;
        } else {
            self.start_track(index, path, position_ms, play && state != PlaybackState::Paused);
        }
    }
}
