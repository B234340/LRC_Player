//! Queue navigation rules (next / previous / gapless preload) for shuffle + repeat.
//!
//! Pure logic with no I/O so the GUI's transport controls and the engine's gapless
//! `set_next` preload share exactly one rule set.
//!
//! * Shuffle uses a persistent play order (a permutation of queue indices) so "Previous"
//!   in shuffle goes back to the track actually played before, and every track plays once
//!   per cycle. The order is regenerated (current track first) when shuffle is switched on
//!   or the queue length changes; [`QueueNavigator::invalidate`] forces it. Ordinary queue
//!   edits ([`QueueNavigator::inserted`], [`inserted_in_order`](QueueNavigator::inserted_in_order),
//!   [`removed`](QueueNavigator::removed), [`remap`](QueueNavigator::remap)) adjust the order
//!   instead, so what was already played stays where it is and the rest of the cycle is not
//!   reshuffled.
//! * The queue views show this order ([`QueueNavigator::build_order`], [`QueueNavigator::order`]);
//!   dragging a row there changes only the order ([`QueueNavigator::move_in_order`]).
//! * `RepeatMode::One` only affects automatic advance (track end); Next/Previous still move
//!   (wrapping like `RepeatMode::All`).
//! * At the end of a shuffled cycle the queue is shuffled again when it repeats. The new order is
//!   drawn once, when the track after the last one is first asked for, and becomes the play
//!   order when that track starts ([`QueueNavigator::advanced`]): the gapless preload (computed
//!   before the boundary) and the real advance are identical. The cycle before is kept, so
//!   "Previous" goes back across the boundary ([`QueueNavigator::went_back`]). An edit of the
//!   queue drops both neighbours; the next cycle is then drawn anew.

use crate::dto::RepeatMode;
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::Rng;
use rand::SeedableRng;

/// Restart the current track instead of going back when Previous is pressed this far in.
pub const PREVIOUS_RESTART_THRESHOLD_MS: u64 = 3_000;

/// What the Previous button should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviousAction {
    /// Seek the current track to 0.
    RestartCurrent,
    /// Play the queue item at this index.
    PlayIndex(usize),
}

#[derive(Debug, Clone)]
pub struct QueueNavigator {
    shuffle: bool,
    repeat: RepeatMode,
    /// Shuffled play order (queue indices); empty when not shuffling.
    order: Vec<usize>,
    /// Order of the cycle after this one; empty until it is needed.
    next_order: Vec<usize>,
    /// Order of the cycle before this one; empty when there was none.
    earlier_order: Vec<usize>,
    rng: StdRng,
}

impl Default for QueueNavigator {
    fn default() -> Self {
        Self::new(false, RepeatMode::Off)
    }
}

impl QueueNavigator {
    pub fn new(shuffle: bool, repeat: RepeatMode) -> Self {
        Self {
            shuffle,
            repeat,
            order: Vec::new(),
            next_order: Vec::new(),
            earlier_order: Vec::new(),
            rng: StdRng::from_entropy(),
        }
    }

    /// Deterministic shuffle order (tests).
    pub fn with_seed(shuffle: bool, repeat: RepeatMode, seed: u64) -> Self {
        Self {
            shuffle,
            repeat,
            order: Vec::new(),
            next_order: Vec::new(),
            earlier_order: Vec::new(),
            rng: StdRng::seed_from_u64(seed),
        }
    }

    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    pub fn repeat(&self) -> RepeatMode {
        self.repeat
    }

    pub fn set_repeat(&mut self, repeat: RepeatMode) {
        self.repeat = repeat;
    }

    /// Enables/disables shuffle. Turning it on builds a new order starting at `current`.
    pub fn set_shuffle(&mut self, on: bool, current: Option<usize>, len: usize) {
        if on && (!self.shuffle || self.order.len() != len) {
            self.shuffle = true;
            self.regenerate(current, len);
        } else if !on {
            self.shuffle = false;
            self.invalidate();
        }
    }

    /// Call after the queue was edited (insert / remove / reorder / replace).
    pub fn invalidate(&mut self) {
        self.order.clear();
        self.forget_neighbours();
    }

    /// The cycles before and after this one do not fit an edited queue.
    fn forget_neighbours(&mut self) {
        self.next_order.clear();
        self.earlier_order.clear();
    }

    /// `count` entries were inserted at queue index `at` (`current` is the playing entry's index
    /// after the insertion). With `next_up` they play right after the current track, in
    /// order; otherwise each lands at a random spot in the part of the cycle still to come.
    pub fn inserted(&mut self, at: usize, count: usize, current: Option<usize>, next_up: bool) {
        if !self.make_room(at, count) {
            return;
        }
        let after = current
            .and_then(|c| self.order.iter().position(|&i| i == c))
            .map_or(0, |p| p + 1);
        for (k, new) in (at..at + count).enumerate() {
            let pos = if next_up { after + k } else { self.rng.gen_range(after..=self.order.len()) };
            self.order.insert(pos.min(self.order.len()), new);
        }
    }

    /// `count` entries were inserted at queue index `at`; they play together from position `pos`
    /// of the order on.
    pub fn inserted_in_order(&mut self, at: usize, count: usize, pos: usize) {
        if self.make_room(at, count) {
            let pos = pos.min(self.order.len());
            self.order.splice(pos..pos, at..at + count);
        }
    }

    /// Shifts the indices behind `count` new queue entries at `at`. False while the order is not
    /// built yet (it is built on demand, with the new entries).
    fn make_room(&mut self, at: usize, count: usize) -> bool {
        self.forget_neighbours();
        for i in &mut self.order {
            if *i >= at {
                *i += count;
            }
        }
        !self.order.is_empty()
    }

    /// Moves the entry at position `from` of the order to the insertion position `to` (counted
    /// before the removal). The queue itself stays as it is.
    pub fn move_in_order(&mut self, from: usize, to: usize) {
        if from < self.order.len() {
            self.forget_neighbours();
            let entry = self.order.remove(from);
            let to = if to > from { to - 1 } else { to };
            self.order.insert(to.min(self.order.len()), entry);
        }
    }

    /// The queue entry at `index` was removed.
    pub fn removed(&mut self, index: usize) {
        self.forget_neighbours();
        self.order.retain(|&i| i != index);
        for i in &mut self.order {
            if *i > index {
                *i -= 1;
            }
        }
    }

    /// Queue entries moved: every index `i` in the order becomes `map(i)`.
    pub fn remap(&mut self, map: impl Fn(usize) -> usize) {
        self.forget_neighbours();
        for i in &mut self.order {
            *i = map(*i);
        }
    }

    /// Builds the order now if shuffling needs one, so that [`Self::order`] is what will be
    /// played. Cheap when it is there.
    pub fn build_order(&mut self, current: Option<usize>, len: usize) {
        let current = current.filter(|&c| c < len);
        if self.shuffle && (self.order.len() != len || current.is_some_and(|c| !self.order.contains(&c))) {
            self.regenerate(current, len);
        }
    }

    /// Puts back an order taken from [`Self::order`] for a queue of `len` entries. One that does
    /// not belong to such a queue is dropped (a new one is built on demand), and so is any order
    /// while not shuffling.
    pub fn restore_order(&mut self, order: Vec<usize>, len: usize) {
        self.forget_neighbours();
        let mut seen = vec![false; len];
        let whole = order.len() == len && order.iter().all(|&i| i < len && !std::mem::replace(&mut seen[i], true));
        self.order = if self.shuffle && whole { order } else { Vec::new() };
    }

    /// Current shuffled play order (empty when not shuffling or not built yet).
    pub fn order(&self) -> &[usize] {
        &self.order
    }

    fn regenerate(&mut self, current: Option<usize>, len: usize) {
        self.forget_neighbours();
        let mut order: Vec<usize> = (0..len).collect();
        order.shuffle(&mut self.rng);
        if let Some(cur) = current.filter(|&c| c < len) {
            if let Some(pos) = order.iter().position(|&i| i == cur) {
                order.remove(pos);
                order.insert(0, cur);
            }
        }
        self.order = order;
    }

    /// First track of the next cycle, which is drawn now unless it was before. It does not start
    /// with `last`, the track that ends this one.
    fn first_of_next_cycle(&mut self, last: usize, len: usize) -> Option<usize> {
        if self.next_order.len() != len {
            self.next_order = (0..len).collect();
            self.next_order.shuffle(&mut self.rng);
            if len > 1 && self.next_order[0] == last {
                let other = self.rng.gen_range(1..len);
                self.next_order.swap(0, other);
            }
        }
        self.next_order.first().copied()
    }

    /// Whether going on from `from` to `to` leaves the shuffled cycle: `to` comes earlier in it.
    fn starts_next_cycle(&self, from: usize, to: usize) -> bool {
        let pos = |index| self.order.iter().position(|&i| i == index);
        matches!((pos(from), pos(to)), (Some(from), Some(to)) if to < from)
    }

    /// Playback went on from `from` to `to` ([`Self::next_auto`] or [`Self::next_manual`]). Behind
    /// the last track of a shuffled cycle this makes the next cycle the play order.
    pub fn advanced(&mut self, from: Option<usize>, to: usize) {
        let Some(from) = from.filter(|&from| self.starts_next_cycle(from, to)) else {
            return;
        };
        let _ = self.first_of_next_cycle(from, self.order.len());
        let mut order = std::mem::take(&mut self.next_order);
        // Usually it is first already; not when the first one could not be opened.
        order.retain(|&i| i != to);
        order.insert(0, to);
        self.earlier_order = std::mem::replace(&mut self.order, order);
    }

    /// Playback went back from `from` to `to` ([`Self::previous`]). Before the first track of a
    /// shuffled cycle this returns to the cycle before.
    pub fn went_back(&mut self, from: Option<usize>, to: usize) {
        if from.is_some() && self.order.first().copied() == from && self.earlier_order.last() == Some(&to) {
            let earlier = std::mem::take(&mut self.earlier_order);
            self.next_order = std::mem::replace(&mut self.order, earlier);
        }
    }

    /// Track to preload when `failed`, which was to follow `current`, cannot be opened.
    pub fn next_after_failed(&mut self, current: Option<usize>, failed: usize, len: usize) -> Option<usize> {
        if self.next_order.len() == len && current.is_some_and(|c| self.starts_next_cycle(c, failed)) {
            let pos = self.next_order.iter().position(|&i| i == failed)?;
            return self.next_order.get(pos + 1).copied();
        }
        self.next_auto(Some(failed), len)
    }

    /// Position of `current` in the shuffle order, (re)building the order when needed.
    fn shuffle_pos(&mut self, current: usize, len: usize) -> usize {
        if self.order.len() != len {
            self.regenerate(Some(current), len);
        }
        match self.order.iter().position(|&i| i == current) {
            Some(pos) => pos,
            None => {
                self.regenerate(Some(current), len);
                0
            }
        }
    }

    fn first(&mut self, len: usize) -> Option<usize> {
        if len == 0 {
            return None;
        }
        if self.shuffle {
            if self.order.len() != len {
                self.regenerate(None, len);
            }
            self.order.first().copied()
        } else {
            Some(0)
        }
    }

    /// Track to play when `current` ends on its own (also what to preload for gapless).
    pub fn next_auto(&mut self, current: Option<usize>, len: usize) -> Option<usize> {
        let Some(cur) = current.filter(|&c| c < len) else {
            return self.first(len);
        };
        if self.repeat == RepeatMode::One {
            return Some(cur);
        }
        self.step_forward(cur, len, self.repeat == RepeatMode::All)
    }

    /// Track for the Next button (repeat-one does not pin the track here).
    pub fn next_manual(&mut self, current: Option<usize>, len: usize) -> Option<usize> {
        let Some(cur) = current.filter(|&c| c < len) else {
            return self.first(len);
        };
        self.step_forward(cur, len, self.repeat != RepeatMode::Off)
    }

    /// Track for the Previous button (ignoring the restart threshold).
    pub fn previous_index(&mut self, current: Option<usize>, len: usize) -> Option<usize> {
        let Some(cur) = current.filter(|&c| c < len) else {
            return self.first(len);
        };
        let wrap = self.repeat != RepeatMode::Off;
        if self.shuffle {
            let pos = self.shuffle_pos(cur, len);
            if pos > 0 {
                Some(self.order[pos - 1])
            } else if let Some(&heard) = self.earlier_order.last() {
                Some(heard)
            } else if wrap {
                self.order.last().copied()
            } else {
                None
            }
        } else if cur > 0 {
            Some(cur - 1)
        } else if wrap {
            Some(len - 1)
        } else {
            None
        }
    }

    /// Previous button: restart the track when more than 3 s in (or when there is nothing
    /// before it), otherwise go to the previous track.
    pub fn previous(&mut self, current: Option<usize>, len: usize, position_ms: u64) -> PreviousAction {
        if position_ms > PREVIOUS_RESTART_THRESHOLD_MS {
            return PreviousAction::RestartCurrent;
        }
        match self.previous_index(current, len) {
            Some(index) if Some(index) != current => PreviousAction::PlayIndex(index),
            _ => PreviousAction::RestartCurrent,
        }
    }

    fn step_forward(&mut self, cur: usize, len: usize, wrap: bool) -> Option<usize> {
        if self.shuffle {
            let pos = self.shuffle_pos(cur, len);
            if pos + 1 < len {
                Some(self.order[pos + 1])
            } else if wrap {
                self.first_of_next_cycle(cur, len)
            } else {
                None
            }
        } else if cur + 1 < len {
            Some(cur + 1)
        } else if wrap {
            Some(0)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequential_stops_at_end() {
        let mut nav = QueueNavigator::new(false, RepeatMode::Off);
        assert_eq!(nav.next_auto(Some(0), 3), Some(1));
        assert_eq!(nav.next_auto(Some(2), 3), None);
        assert_eq!(nav.next_manual(Some(2), 3), None);
        assert_eq!(nav.next_auto(None, 3), Some(0));
        assert_eq!(nav.next_auto(None, 0), None);
    }

    #[test]
    fn repeat_all_wraps_both_ways() {
        let mut nav = QueueNavigator::new(false, RepeatMode::All);
        assert_eq!(nav.next_auto(Some(2), 3), Some(0));
        assert_eq!(nav.previous_index(Some(0), 3), Some(2));
    }

    #[test]
    fn repeat_one_pins_auto_advance_only() {
        let mut nav = QueueNavigator::new(false, RepeatMode::One);
        assert_eq!(nav.next_auto(Some(1), 3), Some(1));
        assert_eq!(nav.next_manual(Some(1), 3), Some(2));
        assert_eq!(nav.next_manual(Some(2), 3), Some(0));
    }

    #[test]
    fn previous_restarts_after_three_seconds() {
        let mut nav = QueueNavigator::new(false, RepeatMode::Off);
        assert_eq!(nav.previous(Some(2), 3, 3_001), PreviousAction::RestartCurrent);
        assert_eq!(nav.previous(Some(2), 3, 3_000), PreviousAction::PlayIndex(1));
        assert_eq!(nav.previous(Some(0), 3, 500), PreviousAction::RestartCurrent);
    }

    #[test]
    fn shuffle_visits_every_track_once_and_previous_walks_back() {
        let mut nav = QueueNavigator::with_seed(false, RepeatMode::Off, 42);
        nav.set_shuffle(true, Some(3), 8);
        assert_eq!(nav.order()[0], 3);
        let mut seen = vec![3];
        let mut cur = 3;
        while let Some(next) = nav.next_auto(Some(cur), 8) {
            seen.push(next);
            cur = next;
        }
        let mut sorted = seen.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..8).collect::<Vec<_>>());
        // Walk back through the same order.
        for expected in seen.iter().rev().skip(1) {
            let prev = nav.previous_index(Some(cur), 8).unwrap();
            assert_eq!(prev, *expected);
            cur = prev;
        }
        assert_eq!(nav.previous_index(Some(cur), 8), None);
    }

    #[test]
    fn a_repeating_queue_is_shuffled_again_after_its_last_track() {
        for seed in 0..50 {
            let mut nav = QueueNavigator::with_seed(true, RepeatMode::All, seed);
            nav.set_shuffle(true, Some(0), 8);
            let mut cur = 0;
            let mut cycles = vec![nav.order().to_vec()];
            for _ in 0..3 {
                let mut heard = vec![cur];
                for _ in 1..8 {
                    let next = nav.next_auto(Some(cur), 8).unwrap();
                    nav.advanced(Some(cur), next);
                    heard.push(next);
                    cur = next;
                }
                assert_eq!(heard, *cycles.last().unwrap(), "each track once, in the shown order");
                let preload = nav.next_auto(Some(cur), 8).unwrap();
                assert_ne!(preload, cur, "never the same track twice in a row");
                assert_eq!(nav.next_manual(Some(cur), 8), Some(preload), "asking again changes nothing");
                assert_eq!(nav.order(), heard, "the old order until the next cycle starts");
                nav.advanced(Some(cur), preload);
                assert!(is_permutation(nav.order(), 8));
                assert_eq!(nav.order()[0], preload);
                cycles.push(nav.order().to_vec());
                cur = preload;
            }
            assert!(cycles.windows(2).any(|w| w[0] != w[1]));
        }
    }

    #[test]
    fn previous_goes_back_into_the_cycle_before() {
        let mut nav = QueueNavigator::with_seed(true, RepeatMode::All, 7);
        nav.set_shuffle(true, Some(0), 5);
        let old = nav.order().to_vec();
        let first = nav.next_manual(Some(old[4]), 5).unwrap();
        nav.advanced(Some(old[4]), first);
        let new = nav.order().to_vec();

        assert_eq!(nav.previous_index(Some(first), 5), Some(old[4]));
        nav.went_back(Some(first), old[4]);
        assert_eq!(nav.order(), old);
        assert_eq!(nav.previous_index(Some(old[4]), 5), Some(old[3]));
        // And forward again as before.
        assert_eq!(nav.next_manual(Some(old[4]), 5), Some(first));
        nav.advanced(Some(old[4]), first);
        assert_eq!(nav.order(), new);
    }

    #[test]
    fn the_next_cycle_goes_on_behind_a_track_that_cannot_be_opened() {
        let mut nav = QueueNavigator::with_seed(true, RepeatMode::All, 3);
        nav.set_shuffle(true, Some(0), 5);
        let last = nav.order()[4];
        let failed = nav.next_auto(Some(last), 5).unwrap();
        let after = nav.next_after_failed(Some(last), failed, 5).unwrap();
        assert_ne!(after, failed);
        nav.advanced(Some(last), after);
        assert!(is_permutation(nav.order(), 5));
        assert_eq!(nav.order()[..2], [after, failed]);

        // Within a cycle: simply the one behind it.
        let order = nav.order().to_vec();
        assert_eq!(nav.next_after_failed(Some(order[0]), order[1], 5), Some(order[2]));
    }

    #[test]
    fn only_the_end_of_a_repeating_cycle_shuffles_again() {
        let mut nav = QueueNavigator::with_seed(true, RepeatMode::Off, 6);
        nav.set_shuffle(true, Some(0), 5);
        let order = nav.order().to_vec();
        assert_eq!(nav.next_auto(Some(order[4]), 5), None, "no repeat: the queue ends");
        nav.set_repeat(RepeatMode::One);
        assert_eq!(nav.next_auto(Some(order[4]), 5), Some(order[4]));
        nav.advanced(Some(order[4]), order[4]);
        nav.advanced(Some(order[1]), order[2]);
        assert_eq!(nav.order(), order);

        // An edit at the last track: the new entry comes first, then a cycle with all of them.
        nav.set_repeat(RepeatMode::All);
        let _ = nav.next_auto(Some(order[4]), 5);
        nav.inserted(5, 1, Some(order[4]), false);
        assert_eq!(nav.next_auto(Some(order[4]), 6), Some(5));
        let first = nav.next_auto(Some(5), 6).unwrap();
        nav.advanced(Some(5), first);
        assert!(is_permutation(nav.order(), 6));

        // A single track just repeats.
        let mut one = QueueNavigator::with_seed(true, RepeatMode::All, 6);
        assert_eq!(one.next_auto(Some(0), 1), Some(0));
        one.advanced(Some(0), 0);
        assert_eq!(one.next_auto(Some(0), 1), Some(0));
    }

    #[test]
    fn queue_length_change_rebuilds_order_with_current_first() {
        let mut nav = QueueNavigator::with_seed(true, RepeatMode::Off, 1);
        nav.set_shuffle(true, Some(1), 4);
        let _ = nav.next_auto(Some(1), 6);
        assert_eq!(nav.order().len(), 6);
        assert_eq!(nav.order()[0], 1);
    }

    fn is_permutation(order: &[usize], len: usize) -> bool {
        let mut sorted = order.to_vec();
        sorted.sort_unstable();
        sorted == (0..len).collect::<Vec<_>>()
    }

    #[test]
    fn enqueueing_keeps_what_was_played_and_the_rest_of_the_cycle() {
        let mut nav = QueueNavigator::with_seed(true, RepeatMode::Off, 11);
        nav.set_shuffle(true, Some(2), 10);
        let before = nav.order().to_vec();
        // Play the first five tracks of the cycle.
        let current = before[4];

        nav.inserted(10, 1, Some(current), false);
        let after = nav.order().to_vec();
        assert!(is_permutation(&after, 11));
        assert_eq!(after[..5], before[..5], "played tracks and the current one stay put");
        let rest: Vec<usize> = after[5..].iter().copied().filter(|&i| i != 10).collect();
        assert_eq!(rest, before[5..], "the unplayed tracks keep their relative order");
        // Previous still walks back through what was heard.
        assert_eq!(nav.previous_index(Some(current), 11), Some(before[3]));
    }

    #[test]
    fn play_next_inserts_right_after_the_current_track() {
        let mut nav = QueueNavigator::with_seed(true, RepeatMode::Off, 5);
        nav.set_shuffle(true, Some(0), 6);
        let before = nav.order().to_vec();
        let current = before[2];
        // Two tracks inserted at queue index 1 (shifting later indices up by 2).
        let new_current = if current >= 1 { current + 2 } else { current };
        nav.inserted(1, 2, Some(new_current), true);
        let order = nav.order();
        assert!(is_permutation(order, 8));
        let pos = order.iter().position(|&i| i == new_current).unwrap();
        assert_eq!(order[pos + 1..pos + 3], [1, 2]);
    }

    #[test]
    fn removing_and_moving_entries_keep_the_order_consistent() {
        let mut nav = QueueNavigator::with_seed(true, RepeatMode::Off, 9);
        nav.set_shuffle(true, Some(0), 6);
        let before = nav.order().to_vec();
        nav.removed(3);
        assert!(is_permutation(nav.order(), 5));
        let expected: Vec<usize> = before.iter().filter(|&&i| i != 3).map(|&i| if i > 3 { i - 1 } else { i }).collect();
        assert_eq!(nav.order(), expected);

        // Swap the entries at queue positions 0 and 1.
        let before = nav.order().to_vec();
        nav.remap(|i| match i { 0 => 1, 1 => 0, other => other });
        assert!(is_permutation(nav.order(), 5));
        assert_eq!(nav.order().len(), before.len());
    }

    #[test]
    fn the_order_can_be_edited_by_position() {
        let mut nav = QueueNavigator::with_seed(true, RepeatMode::Off, 4);
        nav.build_order(Some(2), 6);
        let before = nav.order().to_vec();
        nav.build_order(Some(before[3]), 6);
        assert_eq!(nav.order(), before, "a finished order is kept");

        nav.move_in_order(5, 1);
        assert_eq!(nav.order()[..3], [before[0], before[5], before[1]]);
        nav.move_in_order(1, 6);
        assert_eq!(nav.order(), before);

        // Queue entries 3 and 4 are new and play second and third.
        nav.inserted_in_order(3, 2, 1);
        assert!(is_permutation(nav.order(), 8));
        assert_eq!(nav.order()[1..3], [3, 4]);
        assert_eq!(nav.next_auto(Some(nav.order()[0]), 8), Some(3));
    }

    #[test]
    fn only_a_fitting_order_is_restored() {
        let mut nav = QueueNavigator::with_seed(true, RepeatMode::Off, 4);
        nav.restore_order(vec![2, 0, 1], 3);
        assert_eq!(nav.order(), [2, 0, 1]);
        for wrong in [vec![0, 1], vec![0, 1, 1], vec![0, 1, 3]] {
            nav.restore_order(wrong, 3);
            assert!(nav.order().is_empty());
        }
        nav.set_shuffle(false, Some(0), 3);
        nav.restore_order(vec![2, 0, 1], 3);
        assert_eq!(nav.next_auto(Some(0), 3), Some(1), "not shuffling: the queue's own order");
    }

    #[test]
    fn edits_before_the_order_is_built_do_nothing() {
        let mut nav = QueueNavigator::with_seed(true, RepeatMode::Off, 2);
        nav.inserted(0, 3, None, false);
        nav.removed(1);
        assert!(nav.order().is_empty());
    }

    #[test]
    fn disabling_shuffle_returns_to_sequential() {
        let mut nav = QueueNavigator::with_seed(true, RepeatMode::Off, 3);
        nav.set_shuffle(true, Some(0), 4);
        nav.set_shuffle(false, Some(0), 4);
        assert!(nav.order().is_empty());
        assert_eq!(nav.next_auto(Some(0), 4), Some(1));
    }
}
