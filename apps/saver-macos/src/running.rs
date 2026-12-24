//! Whether the screen saver is really at work. While System Settings is open the system runs it
//! too, in a view of the size of the display that says it is no preview. If that one kept the
//! display on, macOS would never start the real one ("PMNoDisplaySleepEnabled so do not launch
//! screen saver").

use std::time::{Duration, Instant};

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventSourceSecondsSinceLastEventType(state: i32, event: u32) -> f64;
}

/// The screen saver starts by itself after a minute without input at the earliest.
const IDLE: Duration = Duration::from_secs(55);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Running {
    #[default]
    No,
    /// The system said so (`com.apple.screensaver.didstart`).
    Told,
    /// Started at this time after a while without input. The system makes the process only after
    /// the notification, so usually nobody was there to hear it.
    Idle(Instant),
}

impl Running {
    /// When the system starts a view.
    pub fn at_start() -> Self {
        Self::started_after(since_input())
    }

    fn started_after(idle: Duration) -> Self {
        if idle >= IDLE { Self::Idle(Instant::now()) } else { Self::No }
    }

    /// Input ends the screen saver; if this goes on nevertheless, it was none.
    pub fn now(self) -> Self {
        self.with_idle(since_input())
    }

    fn with_idle(self, idle: Duration) -> Self {
        match self {
            Self::Idle(since) if idle < since.elapsed() => Self::No,
            other => other,
        }
    }
}

/// Time since the last key, click or mouse move.
fn since_input() -> Duration {
    // SAFETY: a plain query: `kCGEventSourceStateHIDSystemState`, `kCGAnyInputEventType`.
    let seconds = unsafe { CGEventSourceSecondsSinceLastEventType(1, u32::MAX) };
    Duration::try_from_secs_f64(seconds).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_view_made_while_somebody_works_is_no_screen_saver() {
        let secs = Duration::from_secs;
        assert_eq!(Running::started_after(secs(2)), Running::No, "System Settings was just opened");
        assert_eq!(Running::No.with_idle(secs(600)), Running::No, "and is left open");
        assert!(matches!(Running::started_after(secs(60)), Running::Idle(_)));
        let started = Running::Idle(Instant::now().checked_sub(secs(10)).unwrap());
        assert_eq!(started.with_idle(secs(70)), started, "nobody there since");
        assert_eq!(started.with_idle(secs(3)), Running::No, "input after the start");
        assert_eq!(Running::Told.with_idle(secs(0)), Running::Told, "the system says when it ends");
    }
}
