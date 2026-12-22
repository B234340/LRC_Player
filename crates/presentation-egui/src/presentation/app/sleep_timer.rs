//! Sleep timer: pause after N minutes (fading out over the last seconds) or stop when the
//! playing track ends.
//!
//! "End of track" keeps the engine from queueing a gapless successor
//! ([`GuiApp::update_gapless_next`]), so the track plays out and the engine reports
//! `TrackFinished`; the queue then moves to the next item without playing it.

use std::time::{Duration, Instant};

use lrc_player_domain::model::PlaybackState;

use lrc_player_application::dto::volume_to_linear;

use super::GuiApp;
use crate::presentation::ui::{SleepTimerChoice, SleepTimerStatus};

/// The volume fades out over this long before the timer pauses playback.
pub(crate) const SLEEP_FADE: Duration = Duration::from_secs(10);
/// Wake-up interval while fading (smooth enough; the engine smooths the steps too).
const FADE_TICK: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SleepTimer {
    /// Pause at this instant.
    At(Instant),
    EndOfTrack,
}

/// Fade-out gain `0..=1` with `left` time remaining (1 outside the fade window).
pub(crate) fn fade_gain(left: Duration) -> f32 {
    if left >= SLEEP_FADE {
        1.0
    } else {
        // Squared: a perceptually even fade (gain is linear amplitude).
        let t = left.as_secs_f32() / SLEEP_FADE.as_secs_f32();
        t * t
    }
}

impl GuiApp {
    /// Status for the transport bar.
    pub(crate) fn sleep_status(&self) -> Option<SleepTimerStatus> {
        match self.sleep_timer? {
            SleepTimer::At(t) => {
                let left = t.saturating_duration_since(Instant::now());
                Some(SleepTimerStatus::Remaining(left.as_millis().div_ceil(1000) as u64))
            }
            SleepTimer::EndOfTrack => Some(SleepTimerStatus::EndOfTrack),
        }
    }

    pub(crate) fn set_sleep_timer(&mut self, choice: SleepTimerChoice) {
        let tr = self.tr();
        let was_end_of_track = self.sleep_timer == Some(SleepTimer::EndOfTrack);
        self.restore_sleep_fade();
        match choice {
            SleepTimerChoice::Off => {
                if self.sleep_timer.take().is_some() {
                    self.toast_info(tr.t("toast.sleep_off").to_owned());
                }
            }
            SleepTimerChoice::Minutes(m) => {
                self.sleep_timer = Some(SleepTimer::At(Instant::now() + Duration::from_secs(u64::from(m) * 60)));
                self.toast_info(tr.f("toast.sleep_set", &[&m]));
            }
            SleepTimerChoice::EndOfTrack => {
                self.sleep_timer = Some(SleepTimer::EndOfTrack);
                self.toast_info(tr.t("toast.sleep_end_of_track").to_owned());
            }
        }
        if was_end_of_track != (self.sleep_timer == Some(SleepTimer::EndOfTrack)) {
            // Drop / re-queue the gapless successor.
            self.update_gapless_next();
        }
    }

    /// The timer stops at the end of the playing track (no gapless successor).
    pub(crate) fn sleep_at_end_of_track(&self) -> bool {
        self.sleep_timer == Some(SleepTimer::EndOfTrack)
    }

    /// Called when the engine finished the track with nothing queued after it while the
    /// "end of track" timer was set: moves to the next queue item without playing it.
    pub(crate) fn finish_sleep_at_end_of_track(&mut self, next: Option<usize>) {
        self.sleep_timer = None;
        self.playback_state = PlaybackState::Stopped;
        self.play_position_ms = 0;
        if let Some(index) = next {
            self.start_queue_index(index, false);
        }
        self.ui.ambient.fall_asleep();
        self.save_state();
        let tr = self.tr();
        self.toast_info(tr.t("toast.sleep_paused").to_owned());
    }

    /// Per-frame: fades out and pauses when the timer is due. Returns a wake-up interval
    /// while fading.
    pub(crate) fn poll_sleep_timer(&mut self) -> Option<Duration> {
        let Some(SleepTimer::At(at)) = self.sleep_timer else {
            return None;
        };
        let left = at.saturating_duration_since(Instant::now());
        let playing = matches!(self.playback_state, PlaybackState::Playing | PlaybackState::Buffering | PlaybackState::Seeking);
        if left.is_zero() {
            self.sleep_timer = None;
            if playing {
                self.pause();
                self.ui.ambient.fall_asleep();
                let tr = self.tr();
                self.toast_info(tr.t("toast.sleep_paused").to_owned());
            }
            // The engine's own pause fade runs at the faded gain; full volume comes back on
            // the next play.
            return None;
        }
        if !playing {
            self.restore_sleep_fade();
            return None;
        }
        let gain = fade_gain(left);
        if gain < 1.0 {
            if let Some(engine) = &self.engine {
                engine.set_volume(volume_to_linear(self.volume) * gain);
            }
            self.sleep_fade_active = true;
            return Some(FADE_TICK.min(left));
        }
        self.restore_sleep_fade();
        // Wake up for the start of the fade.
        Some(left - SLEEP_FADE)
    }

    /// Puts the user's volume back after a sleep fade (cancelled timer / resumed playback).
    pub(crate) fn restore_sleep_fade(&mut self) {
        if !self.sleep_fade_active {
            return;
        }
        self.sleep_fade_active = false;
        if let Some(engine) = &self.engine {
            engine.set_volume(volume_to_linear(self.volume));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fade_runs_only_in_the_last_seconds() {
        assert_eq!(fade_gain(Duration::from_secs(60)), 1.0);
        assert_eq!(fade_gain(SLEEP_FADE), 1.0);
        let mid = fade_gain(SLEEP_FADE / 2);
        assert!((mid - 0.25).abs() < 1e-6);
        assert_eq!(fade_gain(Duration::ZERO), 0.0);
    }
}
