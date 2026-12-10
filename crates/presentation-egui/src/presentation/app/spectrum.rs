//! Live spectrum (slim strip on the Now Playing page).
//!
//! Fed by the engine's lock-free spectrum tap (post-gain mono samples that were actually
//! played), read up to the sample being heard now (output latency compensated), so it is in
//! sync with what is heard and needs no file decoding. One FFT per repaint at most (4096
//! points at 44.1/48 kHz, scaled with the rate to keep a ~85-93 ms window, up to 16384 at
//! 176.4 kHz and above), with a planner, window and buffers reused across frames; nothing is
//! computed when no new audio became audible (paused) or when the strip is hidden (the caller
//! only calls [`FftAnalyzer::update`] while it is drawn).

use std::f32::consts::PI;
use std::sync::Arc;
use std::time::Instant;

use eframe::egui;
use lrc_player_application::infrastructure::audio::engine::SpectrumTap;
use rustfft::num_complex::Complex32;
use rustfft::{Fft, FftPlanner};

const FFT_MIN_FREQ_HZ: f32 = 50.0;
const FFT_MAX_FREQ_HZ: f32 = 20_000.0;
const FFT_REFERENCE_FREQ_HZ: f32 = 1_000.0;
const FFT_LOG_BAND_COUNT: usize = 40;
/// FFT length at 44.1/48 kHz (and the default before any audio).
const FFT_BASE_SIZE: usize = 4096;
const FFT_MAX_SIZE: usize = 16384;
const MIN_DB: f32 = -60.0;
const MAX_DB: f32 = 0.0;
const PEAK_HOLD_SECS: f32 = 0.2;
const PEAK_FALL_DB_PER_SEC: f32 = 45.0;
/// Bars fall at most this fast (dB/s) so the display does not flicker at 30 fps.
const BAR_RELEASE_DB_PER_SEC: f32 = 90.0;

/// Reusable FFT state + latest band levels.
pub struct FftAnalyzer {
    planner: FftPlanner<f32>,
    fft: Option<Arc<dyn Fft<f32>>>,
    /// FFT length (= `window`, `samples` and `buffer` lengths).
    n: usize,
    window: Vec<f32>,
    samples: Vec<f32>,
    buffer: Vec<Complex32>,
    scratch: Vec<Complex32>,
    sample_rate: u32,
    max_freq_hz: f32,
    band_ranges: Vec<(usize, usize)>,
    band_edges_hz: Vec<(f32, f32)>,
    bands_db: Vec<f32>,
    peaks_db: Vec<f32>,
    peak_hold_left: Vec<f32>,
    last_written: u64,
    last_update: Option<Instant>,
    has_data: bool,
}

impl Default for FftAnalyzer {
    fn default() -> Self {
        let n = FFT_BASE_SIZE;
        Self {
            planner: FftPlanner::new(),
            fft: None,
            n,
            window: hann(n),
            samples: vec![0.0; n],
            buffer: vec![Complex32::new(0.0, 0.0); n],
            scratch: Vec::new(),
            sample_rate: 0,
            max_freq_hz: FFT_MAX_FREQ_HZ,
            band_ranges: Vec::new(),
            band_edges_hz: Vec::new(),
            bands_db: vec![MIN_DB; FFT_LOG_BAND_COUNT],
            peaks_db: vec![MIN_DB; FFT_LOG_BAND_COUNT],
            peak_hold_left: vec![0.0; FFT_LOG_BAND_COUNT],
            last_written: 0,
            last_update: None,
            has_data: false,
        }
    }
}

fn hann(n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / (n - 1) as f32).cos())
        .collect()
}

/// FFT length for `rate`: 4096 at 44.1/48 kHz, 8192 at 88.2/96 kHz, 16384 at 176.4 kHz and up,
/// so the window (~85-93 ms) and the bin spacing of the low bands stay about the same.
fn fft_len(rate: u32) -> usize {
    ((FFT_BASE_SIZE as u64 * rate as u64).div_ceil(48_000) as usize)
        .next_power_of_two()
        .clamp(FFT_BASE_SIZE, FFT_MAX_SIZE)
}

pub(crate) fn log_spaced_frequencies(min_hz: f32, max_hz: f32, count: usize, reference_hz: f32) -> Vec<f32> {
    if count == 0 || min_hz <= 0.0 || max_hz <= min_hz || reference_hz <= 0.0 {
        return Vec::new();
    }
    if count == 1 {
        return vec![min_hz];
    }
    let log_min = (min_hz / reference_hz).log2();
    let log_max = (max_hz / reference_hz).log2();
    (0..count)
        .map(|i| {
            let t = i as f32 / (count - 1) as f32;
            reference_hz * 2.0_f32.powf(log_min + (log_max - log_min) * t)
        })
        .collect()
}

impl FftAnalyzer {
    fn configure(&mut self, sample_rate: u32) {
        self.sample_rate = sample_rate;
        let n = fft_len(sample_rate);
        // Re-plan whenever the length changes: the buffers must match the plan's length
        // (rustfft panics otherwise). The planner caches plans, so switching back is cheap.
        if n != self.n || self.fft.is_none() {
            let fft = self.planner.plan_fft_forward(n);
            self.scratch = vec![Complex32::new(0.0, 0.0); fft.get_inplace_scratch_len()];
            self.fft = Some(fft);
            self.n = n;
            self.window = hann(n);
            self.samples = vec![0.0; n];
            self.buffer = vec![Complex32::new(0.0, 0.0); n];
        }
        let nyquist = sample_rate as f32 * 0.5;
        self.max_freq_hz = FFT_MAX_FREQ_HZ.min(nyquist);
        let centers = log_spaced_frequencies(
            FFT_MIN_FREQ_HZ,
            self.max_freq_hz,
            FFT_LOG_BAND_COUNT,
            FFT_REFERENCE_FREQ_HZ,
        );
        let resolution = sample_rate as f32 / n as f32;
        let max_idx = n / 2;
        self.band_ranges.clear();
        self.band_edges_hz.clear();
        for i in 0..centers.len() {
            let center = centers[i];
            let left = if i == 0 {
                FFT_MIN_FREQ_HZ
            } else {
                (centers[i - 1] * center).sqrt()
            };
            let right = if i + 1 < centers.len() {
                (center * centers[i + 1]).sqrt()
            } else {
                self.max_freq_hz
            };
            let start = ((left / resolution).floor() as usize).clamp(1, max_idx);
            let mut end = ((right / resolution).ceil() as usize).clamp(1, max_idx + 1);
            if end <= start {
                end = (start + 1).min(max_idx + 1);
            }
            self.band_ranges.push((start, end));
            self.band_edges_hz.push((left, right));
        }
        self.bands_db = vec![MIN_DB; self.band_ranges.len()];
        self.peaks_db = vec![MIN_DB; self.band_ranges.len()];
        self.peak_hold_left = vec![0.0; self.band_ranges.len()];
    }

    /// Analyzes the audio of `tap` that is being heard now. Does nothing (and returns false)
    /// when no new samples became audible since the last call, e.g. while paused (once the
    /// output latency has played out, so the bars keep moving until the sound stops).
    pub fn update(&mut self, tap: &SpectrumTap) -> bool {
        let written = tap.audible_written(self.n);
        if written == self.last_written {
            return false;
        }
        self.last_written = written;
        let rate = tap.sample_rate();
        if rate == 0 {
            return false;
        }
        if rate != self.sample_rate || self.fft.is_none() {
            self.configure(rate);
        }
        let Some(fft) = self.fft.clone() else {
            return false;
        };

        tap.read_audible(&mut self.samples);
        for ((dst, s), w) in self.buffer.iter_mut().zip(&self.samples).zip(&self.window) {
            *dst = Complex32::new(s * w, 0.0);
        }
        fft.process_with_scratch(&mut self.buffer, &mut self.scratch);

        let now = Instant::now();
        let dt = self
            .last_update
            .map(|t| now.duration_since(t).as_secs_f32())
            .unwrap_or(0.0)
            .min(0.5);
        self.last_update = Some(now);

        // A full-scale sine through a Hann window peaks at N/4.
        let reference = self.n as f32 / 4.0;
        for (i, &(start, end)) in self.band_ranges.iter().enumerate() {
            let bins = &self.buffer[start..end.min(self.buffer.len())];
            let mag = if bins.is_empty() {
                0.0
            } else {
                bins.iter().map(|c| c.norm()).fold(0.0_f32, f32::max)
            };
            let db = (20.0 * (mag / reference).max(1e-6).log10()).clamp(MIN_DB, MAX_DB);
            let shown = &mut self.bands_db[i];
            *shown = if db >= *shown {
                db
            } else {
                (*shown - BAR_RELEASE_DB_PER_SEC * dt).max(db)
            };

            let peak = &mut self.peaks_db[i];
            let hold = &mut self.peak_hold_left[i];
            if *shown >= *peak {
                *peak = *shown;
                *hold = PEAK_HOLD_SECS;
            } else if *hold > 0.0 {
                *hold -= dt;
            } else {
                *peak = (*peak - PEAK_FALL_DB_PER_SEC * dt).max(*shown);
            }
        }
        self.has_data = true;
        true
    }

    pub fn has_data(&self) -> bool {
        self.has_data
    }

    /// Forget levels (e.g. on track change while stopped).
    pub fn reset(&mut self) {
        self.bands_db.iter_mut().for_each(|v| *v = MIN_DB);
        self.peaks_db.iter_mut().for_each(|v| *v = MIN_DB);
        self.has_data = false;
    }
}

/// Draws the latest spectrum of `analyzer` as a slim bar strip over `rect` (no analysis
/// happens here). Bars use `color`; nothing is drawn before the first analysis.
pub fn paint_spectrum_strip(painter: &egui::Painter, rect: egui::Rect, analyzer: &FftAnalyzer, color: egui::Color32) {
    if !analyzer.has_data() || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let n = analyzer.bands_db.len().max(1);
    let gap = 2.0;
    let bar_w = ((rect.width() - gap * (n as f32 - 1.0)) / n as f32).max(1.0);
    for (i, db) in analyzer.bands_db.iter().enumerate() {
        let t = ((db - MIN_DB) / (MAX_DB - MIN_DB)).clamp(0.0, 1.0);
        let h = (rect.height() * t).max(2.0);
        let x = rect.left() + i as f32 * (bar_w + gap);
        let bar = egui::Rect::from_min_max(egui::pos2(x, rect.bottom() - h), egui::pos2(x + bar_w, rect.bottom()));
        painter.rect_filled(bar, 1.5, color.gamma_multiply(0.45 + 0.55 * t));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_bands_cover_range() {
        let f = log_spaced_frequencies(50.0, 20_000.0, 40, 1_000.0);
        assert_eq!(f.len(), 40);
        assert!((f[0] - 50.0).abs() < 1e-3);
        assert!((f[39] - 20_000.0).abs() < 1.0);
        assert!(f.windows(2).all(|w| w[1] > w[0]));
    }

    #[test]
    fn configure_builds_monotonic_bands() {
        let mut a = FftAnalyzer::default();
        a.configure(48_000);
        assert_eq!(a.band_ranges.len(), FFT_LOG_BAND_COUNT);
        assert!(a.band_ranges.iter().all(|(s, e)| e > s));
        assert!(a.fft.is_some());
    }

    #[test]
    fn fft_length_follows_the_rate() {
        assert_eq!(fft_len(44_100), 4096);
        assert_eq!(fft_len(48_000), 4096);
        assert_eq!(fft_len(88_200), 8192);
        assert_eq!(fft_len(96_000), 8192);
        assert_eq!(fft_len(176_400), 16384);
        assert_eq!(fft_len(192_000), 16384);
        assert_eq!(fft_len(384_000), 16384);
        assert_eq!(fft_len(8_000), 4096);
    }

    #[test]
    fn configure_resizes_for_the_rate_and_back() {
        let mut a = FftAnalyzer::default();
        a.configure(48_000);
        assert_eq!((a.n, a.buffer.len(), a.window.len(), a.samples.len()), (4096, 4096, 4096, 4096));
        a.configure(192_000);
        assert_eq!(a.n, 16384);
        assert_eq!(a.buffer.len(), 16384);
        assert_eq!(a.window.len(), 16384);
        assert_eq!(a.samples.len(), 16384);
        assert_eq!(a.fft.as_ref().unwrap().len(), 16384);
        // The plan matches the buffers: this would panic with a stale 4096-point plan.
        let fft = a.fft.clone().unwrap();
        fft.process_with_scratch(&mut a.buffer, &mut a.scratch);
        a.configure(44_100);
        assert_eq!((a.n, a.buffer.len(), a.window.len()), (4096, 4096, 4096));
        assert_eq!(a.fft.as_ref().unwrap().len(), 4096);
    }

    #[test]
    fn no_adjacent_duplicate_bands_at_common_rates() {
        for rate in [44_100, 48_000, 96_000, 192_000] {
            let mut a = FftAnalyzer::default();
            a.configure(rate);
            assert_eq!(a.band_ranges.len(), FFT_LOG_BAND_COUNT);
            for w in a.band_ranges.windows(2) {
                assert_ne!(w[0], w[1], "{rate} Hz: duplicate band {:?}", w[0]);
            }
        }
    }
}
