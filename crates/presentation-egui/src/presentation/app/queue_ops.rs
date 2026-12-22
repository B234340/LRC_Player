//! Queue editing used by the queue panel, track context menus and drag & drop.
//!
//! While shuffling, the views show the shuffled play order, and what is done to a row there
//! (move, insert) happens in that order.
//!
//! Every edit keeps `current_queue_index` pointing at the playing entry and tells the
//! engine the (possibly changed) gapless successor. Those that lose something offer to undo it
//! (`app/undo.rs`).

use lrc_player_domain::model::PlaybackState;

use crate::presentation::app::{undo::QueueEdit, GuiApp};
use crate::presentation::ui::{widgets::ToastKind, Page, UiAction};

/// Index of `current` after moving `from` to insertion index `to` (`apply_reorder` semantics).
pub(crate) fn remap_after_move(current: usize, from: usize, to: usize) -> usize {
    let insert_at = if to > from { to - 1 } else { to };
    if current == from {
        insert_at
    } else if from < current && current <= insert_at {
        current - 1
    } else if insert_at <= current && current < from {
        current + 1
    } else {
        current
    }
}

impl GuiApp {
    /// Call after any queue edit. The shuffle order was already adjusted by the edit itself
    /// (`navigator.inserted` / `removed` / `remap`): rebuilding it here would reshuffle the
    /// whole cycle and replay what was already heard.
    pub(crate) fn on_queue_changed(&mut self) {
        self.queue_changed();
        self.update_gapless_next();
        self.save_state();
    }

    /// Replaces the queue with `paths` and plays `start`. Says so and offers to undo it when
    /// another queue is lost (returns whether it did).
    pub(crate) fn play_tracks(&mut self, paths: Vec<String>, start: usize) -> bool {
        let paths: Vec<String> = paths.into_iter().filter(|p| !p.trim().is_empty()).collect();
        if paths.is_empty() {
            return false;
        }
        let start = start.min(paths.len() - 1);
        let before = (!self.queue.is_empty() && self.queue != paths).then(|| self.queue_snapshot());
        self.queue = paths;
        self.queue_changed();
        self.current_queue_index = None;
        self.navigator.invalidate();
        if self.navigator.shuffle() {
            let len = self.queue.len();
            self.navigator.set_shuffle(true, Some(start), len);
        }
        self.start_queue_index(start, true);
        self.update_gapless_next();
        let Some(before) = before else { return false };
        let text = self.tr().f("toast.queue_replaced", &[&self.queue.len()]);
        self.offer_queue_undo(text, QueueEdit::Replaced, before);
        true
    }

    /// Inserts `paths` right after the current track (or at the front when idle).
    pub(crate) fn play_next_tracks(&mut self, paths: Vec<String>) {
        let paths: Vec<String> = paths.into_iter().filter(|p| !p.trim().is_empty()).collect();
        if paths.is_empty() {
            return;
        }
        let count = paths.len();
        self.build_play_order();
        let at = self.current_queue_index.map(|i| i + 1).unwrap_or(0).min(self.queue.len());
        self.queue.splice(at..at, paths);
        if let Some(cur) = self.current_queue_index {
            if cur >= at {
                self.current_queue_index = Some(cur + count);
            }
        }
        self.navigator.inserted(at, count, self.current_queue_index, true);
        self.on_queue_changed();
        let tr = self.tr();
        self.toast_with_action(ToastKind::Success, tr.f("toast.play_next", &[&count]), tr.t("toast.show_queue"), UiAction::Navigate(Page::Queue));
    }

    /// Appends to the queue with a toast.
    pub(crate) fn enqueue_with_toast(&mut self, paths: Vec<String>) {
        let count = paths.len();
        if count == 0 {
            return;
        }
        let single = (count == 1).then(|| self.library.display_row(&paths[0]).title);
        self.enqueue(paths);
        let tr = self.tr();
        let msg = match single {
            Some(title) if self.shuffle() => tr.f("toast.enqueued_shuffled_one", &[&title]),
            Some(title) => tr.f("toast.enqueued_one", &[&title]),
            // (they come at a random point)
            None if self.shuffle() => tr.f("toast.enqueued_shuffled", &[&count]),
            None => tr.f("toast.enqueued_many", &[&count]),
        };
        self.toast_with_action(ToastKind::Success, msg, tr.t("toast.show_queue"), UiAction::Navigate(Page::Queue));
    }

    /// The shuffled order must exist before an edit can keep it.
    pub(crate) fn build_play_order(&mut self) {
        self.navigator.build_order(self.current_queue_index, self.queue.len());
    }

    /// Inserts `paths` before position `at` of the shown order (drag & drop onto the queue).
    pub(crate) fn queue_insert(&mut self, paths: Vec<String>, at: usize) {
        let paths: Vec<String> = paths.into_iter().filter(|p| !p.trim().is_empty()).collect();
        if paths.is_empty() {
            return;
        }
        let count = paths.len();
        self.build_play_order();
        let row = at.min(self.queue.len());
        // While shuffling: in the queue behind the same track as in the shown order.
        let at = match self.navigator.order() {
            order if row < order.len() => row.checked_sub(1).map_or(0, |before| order[before] + 1),
            _ => row,
        };
        self.queue.splice(at..at, paths);
        if let Some(cur) = self.current_queue_index {
            if cur >= at {
                self.current_queue_index = Some(cur + count);
            }
        }
        self.navigator.inserted_in_order(at, count, row);
        self.on_queue_changed();
    }

    /// Moves a row of the shown order. While shuffling only the play order changes: the queue
    /// keeps its own for when shuffle is switched off.
    pub(crate) fn queue_reorder(&mut self, from: usize, to: usize) {
        if from >= self.queue.len() {
            return;
        }
        if self.shuffle() {
            self.build_play_order();
            self.navigator.move_in_order(from, to);
            self.on_queue_changed();
            return;
        }
        crate::presentation::ui::views::apply_reorder(&mut self.queue, from, to);
        self.current_queue_index = self.current_queue_index.map(|c| remap_after_move(c, from, to));
        self.navigator.remap(|i| remap_after_move(i, from, to));
        self.on_queue_changed();
    }

    pub(crate) fn queue_remove(&mut self, index: usize) {
        if index >= self.queue.len() {
            return;
        }
        let was_current = self.current_queue_index == Some(index);
        let before = self.queue_snapshot();
        let title = self.library.display_row(&self.queue[index]).title;
        // The row that moves up; at the end the one before.
        let order = self.navigator.order();
        let row = order.iter().position(|&i| i == index);
        let shuffled_next = row.and_then(|row| order.get(row + 1).or_else(|| order.get(row.checked_sub(1)?)).copied());
        self.queue.remove(index);
        self.navigator.removed(index);
        if was_current {
            if self.queue.is_empty() {
                self.current_queue_index = None;
                self.clear_current_track();
            } else {
                let next = match shuffled_next {
                    Some(next) => next - usize::from(next > index),
                    None => index.min(self.queue.len() - 1),
                };
                match self.playback_state {
                    PlaybackState::Playing | PlaybackState::Buffering | PlaybackState::Seeking => {
                        self.start_queue_index(next, true)
                    }
                    PlaybackState::Paused => self.start_queue_index(next, false),
                    PlaybackState::Stopped => {
                        if let Some(path) = self.queue.get(next).cloned() {
                            self.stop();
                            self.on_track_changed(Some(next), path);
                            self.play_position_ms = 0;
                        }
                    }
                }
            }
        } else if let Some(cur) = self.current_queue_index {
            if cur > index {
                self.current_queue_index = Some(cur - 1);
            }
        }
        self.on_queue_changed();
        let text = self.tr().f("toast.queue_removed", &[&title]);
        self.offer_queue_undo(text, QueueEdit::Removed { index }, before);
    }

    /// Empties the queue; the current track keeps playing (it is just no longer queued).
    pub(crate) fn queue_clear(&mut self) {
        if self.queue.is_empty() {
            return;
        }
        let before = self.queue_snapshot();
        let text = self.tr().f("toast.queue_cleared", &[&self.queue.len()]);
        self.queue.clear();
        self.current_queue_index = None;
        self.navigator.invalidate();
        self.on_queue_changed();
        self.offer_queue_undo(text, QueueEdit::Cleared, before);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::ui::views::apply_reorder;

    #[test]
    fn queue_edits_do_not_reshuffle_a_shuffled_queue() {
        use crate::presentation::app::tests::test_app;
        let dir = tempfile::tempdir().unwrap();
        let ctx = eframe::egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        app.queue = (0..8).map(|i| format!("t{i}.flac")).collect();
        app.current_queue_index = Some(0);
        app.navigator.set_shuffle(true, Some(0), 8);
        let before = app.navigator.order().to_vec();
        assert_eq!(before[0], 0);

        app.enqueue(vec!["new.flac".into()]);
        let after = app.navigator.order().to_vec();
        assert_eq!(after.len(), 9);
        assert_eq!(after[0], 0, "the playing track is still first");
        let rest: Vec<usize> = after.iter().copied().filter(|&i| i != 8).collect();
        assert_eq!(rest, before, "the existing tracks keep their shuffled order");

        // Removing a queued (not playing) track keeps the rest in order too.
        app.queue_remove(5);
        let order = app.navigator.order().to_vec();
        assert_eq!(order.len(), 8);
        assert_eq!(app.current_queue_index, Some(0));
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..8).collect::<Vec<_>>());
    }

    #[test]
    fn current_index_follows_reorder() {
        for len in 1..6usize {
            for from in 0..len {
                for to in 0..=len {
                    for cur in 0..len {
                        let mut v: Vec<usize> = (0..len).collect();
                        apply_reorder(&mut v, from, to);
                        let new = remap_after_move(cur, from, to);
                        assert_eq!(v[new], cur, "len={len} from={from} to={to} cur={cur}");
                    }
                }
            }
        }
    }
}
