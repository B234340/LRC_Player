//! One frame clock for both windows when vsync is off (Windows).
//!
//! eframe draws every window on one thread. With vsync each window's buffer swap waits for a
//! display refresh, so the main window and the animating desktop-lyrics window took turns on
//! the refresh (each got half the frames, and input stalled in `SwapBuffers`). On Windows the
//! binary therefore turns vsync off (the DWM compositor never shows torn frames of a windowed
//! app), and the frames are paced here instead.
//!
//! Before, each window ran its own ~30 fps timer: the two timers drifted against each other
//! and against the display refresh, so frames reached the screen after 1, 2 or 3 refreshes
//! (uneven motion), and the overlay mistook the main window's frames for load and slowed to
//! 15 fps. Now both windows share **cycles aligned to the display refresh**:
//!
//! - every pass starts with [`begin`]. A window that has not drawn in the current cycle joins
//!   it at once. A pass that comes just before the next cycle's slot (within [`LEAD`]) waits
//!   for it with `DwmFlush`, which returns right at the composition, so each cycle starts on a
//!   refresh. Earlier passes (input, repaints egui asks for) draw at once: the UI thread is
//!   never put to sleep for long, so input stays responsive;
//! - while a window animates (the karaoke fill, the Now Playing lyrics) it asks for its next
//!   pass [`LEAD`] before the next slot ([`animation_delay`]), so both windows draw back to back
//!   right after the same refresh and are composed together on the next one, frame after frame;
//! - a cycle is a whole number of refreshes close to [`TARGET_FPS`] (30 fps, as before). When
//!   cycles keep overrunning their slot (the two windows together take longer than a frame),
//!   every cycle becomes one refresh longer (20, then 15 fps at 60 Hz) — still an even
//!   cadence — and gets shorter again once the thread keeps up for a while;
//! - when nothing animates, only the main window is capped, at [`FRAME`] (as before).
//!
//! Everything runs on the UI thread (thread-local state). The decisions live in [`Clock`],
//! which the tests drive with a fake display.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

/// Minimum time between two main-window passes while nothing animates (~60 fps).
pub(crate) const FRAME: Duration = Duration::from_micros(16_667);
/// Highest animation frame rate (cycles are a whole number of refreshes, about this long).
/// 30 fps, as before the clock: on some Windows systems presenting the transparent overlay
/// waits for the compositor, so 60 fps of both windows can take the whole UI thread.
pub(crate) const TARGET_FPS: f64 = 30.0;
/// Animating windows ask for their pass this long before the slot (timer slack; `DwmFlush`
/// then waits for the refresh itself).
pub(crate) const LEAD: Duration = Duration::from_millis(3);
/// Lateness of a cycle start that is still timer jitter, not an overrun.
const SLOT_TOLERANCE: Duration = Duration::from_millis(1);
/// Refresh interval assumed when the compositor does not tell.
const DEFAULT_PERIOD: Duration = Duration::from_micros(16_667);
/// Extra refreshes per cycle under load, at most (60 Hz: down to 15 fps).
const MAX_EXTRA: u32 = 2;
/// Share of overrun cycles (EMA) that makes cycles longer.
const OVERRUN_SLOW_DOWN: f32 = 0.25;
/// How long cycles must keep their slot before they get shorter again.
const CALM_SPEED_UP: Duration = Duration::from_secs(5);
/// How often the refresh interval is read again (the window may move to another monitor).
const PERIOD_REFRESH: Duration = Duration::from_secs(2);

/// Which window a pass draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Window {
    Main,
    Overlay,
}

impl Window {
    fn index(self) -> usize {
        self as usize
    }
}

/// What the clock needs from the platform.
pub(crate) trait Display {
    fn now(&self) -> Instant;
    fn sleep(&mut self, d: Duration);
    /// Blocks until the compositor's next refresh; `false` when it cannot (no composition).
    fn wait_refresh(&mut self) -> bool;
    /// The display refresh interval, when known.
    fn refresh_period(&mut self) -> Option<Duration>;
}

/// Frame-clock state (see the module docs).
#[derive(Debug)]
pub(crate) struct Clock {
    period: Duration,
    period_read: Option<Instant>,
    extra: u32,
    /// Start of the current cycle (a refresh) while animating.
    cycle_start: Option<Instant>,
    drawn: [bool; 2],
    animating_until: [Option<Instant>; 2],
    overrun_ema: f32,
    calm_since: Option<Instant>,
    last_main: Option<Instant>,
    /// Time spent waiting in [`Clock::begin`] (sleeps and refresh waits).
    waited: Duration,
    stats: Stats,
}

#[derive(Debug, Default)]
struct Stats {
    since: Option<Instant>,
    cycles: u32,
    overruns: u32,
}

impl Default for Clock {
    fn default() -> Self {
        Self {
            period: DEFAULT_PERIOD,
            period_read: None,
            extra: 0,
            cycle_start: None,
            drawn: [false; 2],
            animating_until: [None; 2],
            overrun_ema: 0.0,
            calm_since: None,
            last_main: None,
            waited: Duration::ZERO,
            stats: Stats::default(),
        }
    }
}

impl Clock {
    /// Refreshes per cycle at the target rate (60 Hz: 1, 144 Hz: 2).
    fn base_div(&self) -> u32 {
        let hz = 1.0 / self.period.as_secs_f64().max(1e-4);
        ((hz / TARGET_FPS).round() as u32).max(1)
    }

    /// Length of a cycle.
    pub(crate) fn frame(&self) -> Duration {
        self.period * (self.base_div() + self.extra)
    }

    fn animating(&self, now: Instant) -> bool {
        self.animating_until.iter().flatten().any(|&until| now < until)
    }

    fn read_period(&mut self, display: &mut dyn Display, now: Instant) {
        if self.period_read.is_some_and(|at| now.saturating_duration_since(at) < PERIOD_REFRESH) {
            return;
        }
        self.period_read = Some(now);
        if let Some(p) = display.refresh_period().filter(|p| (Duration::from_millis(2)..=Duration::from_millis(100)).contains(p)) {
            self.period = p;
        }
    }

    /// Call at the start of every pass of `window`. Waits only briefly: for the refresh when the
    /// pass comes just before its slot, or (no animation) for the main window's frame cap.
    pub(crate) fn begin(&mut self, window: Window, display: &mut dyn Display) {
        let now = display.now();
        self.read_period(display, now);
        if !self.animating(now) {
            self.cycle_start = None;
            self.drawn = [false; 2];
            if window == Window::Main {
                if let Some(last) = self.last_main {
                    let wait = FRAME.saturating_sub(now.saturating_duration_since(last));
                    if !wait.is_zero() {
                        display.sleep(wait);
                        self.waited += wait;
                    }
                }
                self.last_main = Some(display.now());
            }
            return;
        }
        let frame = self.frame();
        let i = window.index();
        if let Some(start) = self.cycle_start {
            // Join the current cycle (if it is not nearly over).
            if !self.drawn[i] && now < start + frame * 3 / 4 {
                self.drawn[i] = true;
                return;
            }
            let slot = start + frame;
            if now + LEAD + SLOT_TOLERANCE < slot {
                // Early (input, or a repaint egui asked for): draw now instead of blocking the
                // UI thread until the slot; the cycle is not changed.
                return;
            }
            let start = if now >= slot + self.period / 2 {
                // Overran into a later refresh: start on the next one.
                self.overran(true, now);
                self.wait_refresh(display)
            } else if now >= slot {
                // Slightly late: keep the phase. Past timer jitter, the previous cycle's frames
                // ran into this slot.
                self.overran(now > slot + SLOT_TOLERANCE, now);
                slot
            } else {
                // At most `LEAD` (+ tolerance) before the slot: wait for the refresh.
                self.overran(false, now);
                if display.wait_refresh() {
                    display.now()
                } else {
                    let now = display.now();
                    if now < slot {
                        self.sleep(display, slot - now);
                    }
                    slot
                }
            };
            self.start_cycle(start, window);
        } else {
            let start = self.wait_refresh(display);
            self.start_cycle(start, window);
        }
    }

    fn sleep(&mut self, display: &mut dyn Display, d: Duration) {
        display.sleep(d);
        self.waited += d;
    }

    /// Waits for the next refresh; returns when the cycle starts.
    fn wait_refresh(&mut self, display: &mut dyn Display) -> Instant {
        let before = display.now();
        display.wait_refresh();
        let after = display.now();
        self.waited += after.saturating_duration_since(before);
        after
    }

    fn start_cycle(&mut self, start: Instant, window: Window) {
        self.cycle_start = Some(start);
        self.drawn = [false; 2];
        self.drawn[window.index()] = true;
        if window == Window::Main {
            self.last_main = Some(start);
        }
    }

    /// Records whether the cycle that just ended overran its slot; adapts the cycle length.
    fn overran(&mut self, overran: bool, now: Instant) {
        self.overrun_ema = self.overrun_ema * 0.9 + if overran { 0.1 } else { 0.0 };
        self.stats.cycles += 1;
        self.stats.overruns += u32::from(overran);
        let since = *self.stats.since.get_or_insert(now);
        let elapsed = now.saturating_duration_since(since);
        if elapsed >= Duration::from_secs(30) {
            tracing::debug!(
                "frame clock: {:.1} cycles/s, {} overrun, {:.1} ms per cycle ({} refreshes)",
                self.stats.cycles as f64 / elapsed.as_secs_f64(),
                self.stats.overruns,
                self.frame().as_secs_f64() * 1000.0,
                self.base_div() + self.extra
            );
            self.stats = Stats { since: Some(now), ..Stats::default() };
        }
        if overran {
            self.calm_since = None;
            if self.overrun_ema > OVERRUN_SLOW_DOWN && self.extra < MAX_EXTRA {
                self.extra += 1;
                self.overrun_ema = 0.0;
                tracing::debug!("frame clock: overrunning; {:.1} ms per frame", self.frame().as_secs_f64() * 1000.0);
            }
        } else {
            let calm = *self.calm_since.get_or_insert(now);
            if self.extra > 0 && self.overrun_ema < 0.02 && now.saturating_duration_since(calm) >= CALM_SPEED_UP {
                self.extra -= 1;
                self.calm_since = Some(now);
            }
        }
    }

    /// `window` animates: how long until it should ask for its next pass.
    pub(crate) fn animation_delay(&mut self, window: Window, now: Instant) -> Duration {
        let frame = self.frame();
        self.animating_until[window.index()] = Some(now + (frame * 2).max(Duration::from_millis(100)));
        match self.cycle_start {
            Some(start) => (start + frame).saturating_duration_since(now + LEAD),
            None => Duration::ZERO,
        }
    }

    /// `window` stopped animating (paused, hidden).
    pub(crate) fn still(&mut self, window: Window) {
        self.animating_until[window.index()] = None;
    }
}

// ---------------------------------------------------------------------------------------------
// The UI thread's clock
// ---------------------------------------------------------------------------------------------

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    static CLOCK: RefCell<Clock> = RefCell::new(Clock::default());
}

struct Native;

impl Display for Native {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }

    #[cfg(windows)]
    fn wait_refresh(&mut self) -> bool {
        // SAFETY: no arguments; blocks until the next DWM composition (fails without it).
        unsafe { winapi::um::dwmapi::DwmFlush() >= 0 }
    }

    #[cfg(not(windows))]
    fn wait_refresh(&mut self) -> bool {
        false
    }

    #[cfg(windows)]
    fn refresh_period(&mut self) -> Option<Duration> {
        use winapi::um::dwmapi::{DwmGetCompositionTimingInfo, DWM_TIMING_INFO};
        // SAFETY: plain struct filled by the call; `cbSize` set as required; NULL hwnd = the
        // compositor's own timing (required since Windows 8.1).
        unsafe {
            let mut info: DWM_TIMING_INFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<DWM_TIMING_INFO>() as u32;
            if DwmGetCompositionTimingInfo(std::ptr::null_mut(), &mut info) < 0 {
                return None;
            }
            let rate = info.rateRefresh;
            (rate.uiNumerator > 0 && rate.uiDenominator > 0).then(|| Duration::from_secs_f64(f64::from(rate.uiDenominator) / f64::from(rate.uiNumerator)))
        }
    }

    #[cfg(not(windows))]
    fn refresh_period(&mut self) -> Option<Duration> {
        None
    }
}

/// Turns the clock on (the real app on Windows; tests never wait).
pub(crate) fn enable() {
    ENABLED.set(true);
}

/// Call at the start of every pass of `window`.
pub(crate) fn begin(window: Window) {
    if ENABLED.get() {
        CLOCK.with_borrow_mut(|c| c.begin(window, &mut Native));
    }
}

/// `window` animates: the delay to pass to `request_repaint_after` for its next pass
/// (`fallback` when the clock is off). `predicted_dt` is the viewport's `InputState::predicted_dt`:
/// egui subtracts it from every requested delay, and the clock's delays are shorter than a frame,
/// so without adding it back every request would become "repaint now" (egui then even paints
/// twice) and the passes would arrive long before their slot.
pub(crate) fn animation_delay(window: Window, fallback: Duration, predicted_dt: f32) -> Duration {
    if ENABLED.get() {
        let dt = Duration::try_from_secs_f32(predicted_dt).unwrap_or_default();
        CLOCK.with_borrow_mut(|c| c.animation_delay(window, Instant::now())) + dt
    } else {
        fallback
    }
}

/// `window` stopped animating.
pub(crate) fn still(window: Window) {
    if ENABLED.get() {
        CLOCK.with_borrow_mut(|c| c.still(window));
    }
}

/// Total time the clock has waited so far (other windows' frames waited that long too).
pub(crate) fn slept_total() -> Duration {
    CLOCK.with_borrow(|c| c.waited)
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: Duration = Duration::from_micros(16_667);

    /// Refreshes every `P` from `t0`; `wait_refresh` jumps to the next one.
    struct Fake {
        t0: Instant,
        now: Instant,
        refresh_waits: u32,
        slept: Duration,
        composition: bool,
    }

    impl Fake {
        fn new() -> Self {
            let t0 = Instant::now();
            Self { t0, now: t0, refresh_waits: 0, slept: Duration::ZERO, composition: true }
        }
        fn advance(&mut self, d: Duration) {
            self.now += d;
        }
        /// Time since the last refresh.
        fn phase(&self) -> Duration {
            let ns = self.now.duration_since(self.t0).as_nanos() % P.as_nanos();
            Duration::from_nanos(ns as u64)
        }
    }

    impl Display for Fake {
        fn now(&self) -> Instant {
            self.now
        }
        fn sleep(&mut self, d: Duration) {
            self.now += d;
            self.slept += d;
        }
        fn wait_refresh(&mut self) -> bool {
            if !self.composition {
                return false;
            }
            self.refresh_waits += 1;
            let phase = self.phase();
            self.now += P - phase;
            true
        }
        fn refresh_period(&mut self) -> Option<Duration> {
            Some(P)
        }
    }

    /// One animation frame of both windows: the overlay's timer fires, then the main window's.
    fn both_frames(c: &mut Clock, d: &mut Fake, work: Duration) -> Instant {
        c.begin(Window::Overlay, d);
        let start = d.now;
        d.advance(work);
        let next = c.animation_delay(Window::Overlay, d.now);
        c.begin(Window::Main, d);
        d.advance(work);
        let next_main = c.animation_delay(Window::Main, d.now);
        // Both timers fire at about the same time; the earlier one wins.
        d.advance(next.min(next_main));
        start
    }

    #[test]
    fn both_windows_share_refresh_aligned_cycles() {
        let (mut c, mut d) = (Clock::default(), Fake::new());
        d.advance(Duration::from_millis(5));
        c.animation_delay(Window::Overlay, d.now);
        let mut starts = Vec::new();
        for _ in 0..30 {
            starts.push(both_frames(&mut c, &mut d, Duration::from_millis(3)));
        }
        for pair in starts.windows(2) {
            assert_eq!(pair[1] - pair[0], c.frame(), "one frame per cycle, evenly");
        }
        assert_eq!(c.frame(), P * 2, "30 fps at 60 Hz");
        assert!(starts.iter().skip(1).all(|s| { d.now = *s; d.phase() == Duration::ZERO }), "cycles start on a refresh");
        assert_eq!(c.extra, 0);
    }

    #[test]
    fn a_window_that_already_drew_waits_for_the_next_slot() {
        let (mut c, mut d) = (Clock::default(), Fake::new());
        c.animation_delay(Window::Overlay, d.now);
        c.begin(Window::Overlay, &mut d);
        let start = d.now;
        // An input event makes the main window draw: it joins the cycle without waiting.
        d.advance(Duration::from_millis(2));
        c.begin(Window::Main, &mut d);
        assert_eq!(d.now, start + Duration::from_millis(2));
        // Another main pass early in the same cycle draws at once: the UI thread never blocks
        // for long (input stays responsive).
        c.begin(Window::Main, &mut d);
        assert_eq!(d.now, start + Duration::from_millis(2));
        // Just before the slot it waits for the refresh.
        d.advance(c.frame() - Duration::from_millis(6));
        c.begin(Window::Main, &mut d);
        assert_eq!(d.now, start + c.frame());
    }

    #[test]
    fn overloaded_cycles_get_longer_and_recover() {
        let (mut c, mut d) = (Clock::default(), Fake::new());
        c.animation_delay(Window::Overlay, d.now);
        for _ in 0..40 {
            both_frames(&mut c, &mut d, Duration::from_millis(20));
        }
        assert!(c.extra >= 1, "40 ms of work per cycle cannot keep 30 fps");
        assert_eq!(c.frame(), P * (2 + c.extra));
        let mut starts = Vec::new();
        for _ in 0..10 {
            starts.push(both_frames(&mut c, &mut d, Duration::from_millis(20)));
        }
        let gaps: Vec<_> = starts.windows(2).map(|p| p[1] - p[0]).collect();
        assert!(gaps.iter().all(|g| *g == gaps[0]), "an even cadence: {gaps:?}");
        // Light work again: back to 30 fps after a calm spell.
        for _ in 0..1000 {
            both_frames(&mut c, &mut d, Duration::from_millis(2));
        }
        assert_eq!(c.extra, 0);
    }

    #[test]
    fn high_refresh_displays_animate_at_the_target_rate() {
        let mut c = Clock { period: Duration::from_micros(6_944), ..Clock::default() };
        assert_eq!(c.base_div(), 5, "144 Hz: every fifth refresh (28.8 fps)");
        c.period = Duration::from_micros(8_333);
        assert_eq!(c.frame(), Duration::from_micros(33_332), "120 Hz: 30 fps");
    }

    #[test]
    fn without_animation_only_the_main_window_is_capped() {
        let (mut c, mut d) = (Clock::default(), Fake::new());
        c.begin(Window::Main, &mut d);
        d.advance(Duration::from_millis(4));
        c.begin(Window::Main, &mut d);
        assert_eq!(d.slept, FRAME - Duration::from_millis(4));
        c.begin(Window::Overlay, &mut d);
        assert_eq!(d.refresh_waits, 0);
        // An animation that ended long ago does not count.
        c.animation_delay(Window::Overlay, d.now);
        c.still(Window::Overlay);
        let before = d.slept;
        c.begin(Window::Overlay, &mut d);
        assert_eq!((d.slept, d.refresh_waits), (before, 0));
    }

    #[test]
    fn without_composition_cycles_are_timed_by_sleeping() {
        let (mut c, mut d) = (Clock::default(), Fake::new());
        d.composition = false;
        c.animation_delay(Window::Overlay, d.now);
        let mut starts = Vec::new();
        for _ in 0..5 {
            starts.push(both_frames(&mut c, &mut d, Duration::from_millis(3)));
        }
        for pair in starts.windows(2).skip(1) {
            assert_eq!(pair[1] - pair[0], c.frame());
        }
    }
}
