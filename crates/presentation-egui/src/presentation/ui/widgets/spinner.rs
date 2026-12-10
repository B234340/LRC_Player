//! Stepped busy indicators.
//!
//! `egui::Spinner` animates continuously and calls `request_repaint()` every frame, which keeps
//! the whole window redrawing at the display rate (60–120 Hz) for as long as it is on screen — for
//! example for the length of every library scan. The spinner here moves in [`STEPS_PER_SEC`]
//! discrete steps and asks for a repaint exactly at the next step boundary, so a visible spinner
//! costs about ten passes per second. [`stepped_time`] gives other indeterminate animations (the
//! Folders page progress bar) the same pacing.

use std::time::Duration;

use eframe::egui::{self, Color32, Response, Sense, Stroke, Ui, WidgetInfo, WidgetType};

/// Animation steps per second, and the number of spokes of [`stepped_spinner`].
pub const STEPS_PER_SEC: u32 = 10;

/// Shortest wake-up delay: a frame that lands a hair before a step boundary (floating point, or
/// another wake-up just before it) must not schedule a near-zero repaint loop.
const MIN_WAKE: f64 = 0.005;

/// The animation step containing time `t` (seconds), and the delay from `t` to the start of the
/// next step. Scheduling to the boundary rather than a fixed `1 / STEPS_PER_SEC` keeps the steps
/// even when other wake-ups (input, engine events, the scan status coalescing) draw frames in
/// between.
pub fn step_at(t: f64) -> (u64, Duration) {
    let steps = f64::from(STEPS_PER_SEC);
    let phase = (t.max(0.0) * steps).floor();
    let next = (phase + 1.0) / steps - t;
    (phase as u64, Duration::from_secs_f64(next.max(MIN_WAKE)))
}

/// `ui.input().time` quantized down to the current animation step, for indeterminate animations
/// that should move at [`STEPS_PER_SEC`]. When `visible`, a repaint is requested at the next step
/// boundary; hidden animations schedule nothing.
pub fn stepped_time(ui: &Ui, visible: bool) -> f64 {
    let t = ui.input(|i| i.time);
    let (phase, next) = step_at(t);
    if visible {
        ui.ctx().request_repaint_after(next);
    }
    phase as f64 / f64::from(STEPS_PER_SEC)
}

/// A `size`×`size` busy spinner: [`STEPS_PER_SEC`] spokes whose brightness rotates one spoke per
/// step. Replaces `egui::Spinner` wherever a spinner can stay on screen for long.
pub fn stepped_spinner(ui: &mut Ui, size: f32, color: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(size, size), Sense::hover());
    resp.widget_info(|| WidgetInfo::new(WidgetType::ProgressIndicator));
    if ui.is_rect_visible(rect) {
        let (phase, next) = step_at(ui.input(|i| i.time));
        let head = (phase % u64::from(STEPS_PER_SEC)) as u32;
        let (c, r_out) = (rect.center(), size * 0.5 - 1.0);
        let r_in = r_out * 0.45;
        let width = (size * 0.12).max(1.5);
        for k in 0..STEPS_PER_SEC {
            let age = (head + STEPS_PER_SEC - k) % STEPS_PER_SEC; // 0 = newest
            let a = 1.0 - age as f32 / STEPS_PER_SEC as f32 * 0.85;
            let ang = k as f32 / STEPS_PER_SEC as f32 * std::f32::consts::TAU
                - std::f32::consts::FRAC_PI_2;
            let d = egui::vec2(ang.cos(), ang.sin());
            ui.painter().line_segment(
                [c + d * r_in, c + d * r_out],
                Stroke::new(width, color.gamma_multiply(a)),
            );
        }
        // Wake exactly at the next step boundary, not 1/STEPS after this frame.
        ui.ctx().request_repaint_after(next);
    }
    resp
}

/// [`stepped_spinner`] in the colour `egui::Spinner` uses by default.
pub fn stepped_spinner_default(ui: &mut Ui, size: f32) -> Response {
    let color = ui.visuals().strong_text_color();
    stepped_spinner(ui, size, color)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(d: Duration) -> f64 {
        d.as_secs_f64() * 1000.0
    }

    #[test]
    fn wakes_at_the_next_step_boundary() {
        let (p, d) = step_at(0.0);
        assert_eq!(p, 0);
        assert!((ms(d) - 100.0).abs() < 1e-6, "{d:?}");

        let (p, d) = step_at(1.234);
        assert_eq!(p, 12);
        assert!((ms(d) - 66.0).abs() < 1e-6, "{d:?}");

        let (p, d) = step_at(7.29);
        assert_eq!(p, 72);
        assert!((ms(d) - 10.0).abs() < 1e-6, "{d:?}");
    }

    #[test]
    fn frames_between_boundaries_keep_the_same_target() {
        // Extra wake-ups inside one step must all aim at the same boundary (even steps).
        for t in [2.30, 2.31, 2.35, 2.39] {
            let (p, d) = step_at(t);
            assert_eq!(p, 23, "t = {t}");
            assert!((t + d.as_secs_f64() - 2.4).abs() < 1e-9, "t = {t}: {d:?}");
        }
    }

    #[test]
    fn never_schedules_a_near_zero_loop() {
        // Just before a boundary the delay is clamped; the clamped wake lands in the next step.
        let t = 0.4 - 1e-9;
        let (p, d) = step_at(t);
        assert_eq!(p, 3);
        assert_eq!(d, Duration::from_secs_f64(MIN_WAKE));
        assert_eq!(step_at(t + d.as_secs_f64()).0, 4);
        // Every delay is within (MIN_WAKE, 1 / STEPS_PER_SEC].
        for i in 0..10_000 {
            let (_, d) = step_at(i as f64 * 0.000_73);
            assert!(
                d.as_secs_f64() >= MIN_WAKE && d.as_secs_f64() <= 0.1 + 1e-9,
                "{d:?}"
            );
        }
    }

    #[test]
    fn at_most_ten_steps_per_second() {
        // Follow the scheduled wake-ups only (each landing a hair late, as timers do): ten steps
        // in one second, each a new phase.
        let mut t = 0.0;
        let mut frames = 0;
        let mut last = None;
        while t < 1.0 {
            let (p, d) = step_at(t);
            assert_ne!(Some(p), last);
            last = Some(p);
            frames += 1;
            t += d.as_secs_f64() + 1e-6;
        }
        assert_eq!(frames, STEPS_PER_SEC);
    }
}
