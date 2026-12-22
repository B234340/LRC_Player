//! Low-volume compensation: a low and a high shelf whose boost grows with how far the volume is
//! below a reference, because quiet music seems to lose bass and (less so) treble.
//!
//! A simple approximation of that effect, not an implementation of an equal-loudness standard;
//! it only knows the engine's own volume, not that of the system or the amplifier.
//!
//! Two rules keep it from ever needing headroom. The two boosts together are smaller than the
//! volume drop they belong to ([`LOW_SLOPE`] + [`HIGH_SLOPE`] < 1), so together with the volume
//! no frequency gets louder than at the reference, which is at most unity. And each boost comes
//! with the largest volume it is meant for ([`LowVolumeCoeffs::max_volume`]): when the volume
//! jumps up, the renderer holds it there until the boost has been taken back.
//!
//! The boost follows the volume in steps of 1 dB. [`LowVolumeCompensation::step`] and
//! [`LowVolumeCoeffs::new`] are plain arithmetic, so the audio callback runs them itself and
//! every way of changing the volume is covered.

use super::dsp::{cascade_magnitude_db, BiquadCoeffs, ANTI_DENORMAL, EQ_MAX_CHANNELS};
use super::peq::FilterKind;

/// Boost per dB of volume drop at full strength.
const LOW_SLOPE: f32 = 0.4;
const HIGH_SLOPE: f32 = 0.2;
/// The boost stops growing at this volume drop (dB): at most +12 dB low and +6 dB high.
const MAX_DROP_DB: f32 = 30.0;
/// A step up (less volume drop -> more) needs this much more than the step (dB), so a volume
/// that wavers around a step does not switch filters.
const HYSTERESIS_DB: f32 = 0.25;
/// Shelf midpoints (Hz). Q 0.5: gentle slopes without overshoot.
const LOW_HZ: f32 = 100.0;
const HIGH_HZ: f32 = 8000.0;
const SHELF_Q: f32 = 0.5;

/// User-facing settings of the low-volume compensation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LowVolumeCompensation {
    pub enabled: bool,
    /// Linear volume (as in [`super::AudioEngine::set_volume`]) from which on nothing is
    /// boosted, 0..=1.
    pub reference: f32,
    /// 0 (none) ..= 1 (full: per dB of volume drop 0.4 dB at low and 0.2 dB at high
    /// frequencies, up to a drop of 30 dB).
    pub strength: f32,
}

impl Default for LowVolumeCompensation {
    fn default() -> Self {
        Self { enabled: false, reference: 1.0, strength: 0.5 }
    }
}

/// Boost of the low-volume compensation at a given volume (dB; far below 100 Hz and far above
/// 8 kHz).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LowVolumeBoost {
    pub low_db: f32,
    pub high_db: f32,
}

impl LowVolumeCompensation {
    /// The boost at `volume` (linear); `None` when nothing is boosted: switched off, no
    /// strength, or a volume at (within 1 dB of) or above the reference. Mute is not a volume:
    /// pass the volume that unmuting returns to.
    ///
    /// Right after a small volume change the engine may still use the neighbouring 1 dB step.
    pub fn boost(&self, volume: f32) -> Option<LowVolumeBoost> {
        let s = self.sanitized();
        s.step_boost(s.step(volume, None))
    }

    pub(crate) fn sanitized(&self) -> Self {
        let unit = |v: f32, default: f32| if v.is_finite() { v.clamp(0.0, 1.0) } else { default };
        let default = Self::default();
        Self {
            enabled: self.enabled,
            reference: unit(self.reference, default.reference),
            strength: unit(self.strength, default.strength),
        }
    }

    /// The volume drop below the reference in whole dB, rounded down (0 = no boost), given the
    /// step in use (`None`: none yet).
    pub(crate) fn step(&self, volume: f32, current: Option<u8>) -> u8 {
        if !self.enabled || volume >= self.reference {
            return 0;
        }
        // (volume 0: an infinite drop)
        let drop = (20.0 * (self.reference / volume.max(0.0)).log10()).min(MAX_DROP_DB + 1.0);
        match current {
            Some(c) if drop >= c as f32 && drop < c as f32 + 1.0 + HYSTERESIS_DB => c,
            _ => drop.min(MAX_DROP_DB) as u8,
        }
    }

    fn step_boost(&self, step: u8) -> Option<LowVolumeBoost> {
        let drop = step as f32 * self.strength;
        // (a boost the filter design treats as 0 dB is none)
        (drop * LOW_SLOPE >= 1.0e-3)
            .then_some(LowVolumeBoost { low_db: drop * LOW_SLOPE, high_db: drop * HIGH_SLOPE })
    }
}

/// The two shelves for one step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LowVolumeCoeffs {
    pub(crate) active: bool,
    shelves: [BiquadCoeffs; 2],
    /// Largest volume this boost may be heard at (infinite without a boost).
    pub(crate) max_volume: f32,
}

impl LowVolumeCoeffs {
    pub(crate) const BYPASS: LowVolumeCoeffs = LowVolumeCoeffs {
        active: false,
        shelves: [BiquadCoeffs::IDENTITY; 2],
        max_volume: f32::INFINITY,
    };

    /// `settings` must be [`LowVolumeCompensation::sanitized`]. Realtime-safe.
    pub(crate) fn new(settings: &LowVolumeCompensation, step: u8, sample_rate: u32) -> Self {
        let Some(b) = settings.step_boost(step) else {
            return Self::BYPASS;
        };
        Self {
            active: true,
            shelves: [
                BiquadCoeffs::design(FilterKind::LowShelf, sample_rate, LOW_HZ, b.low_db, SHELF_Q),
                BiquadCoeffs::design(FilterKind::HighShelf, sample_rate, HIGH_HZ, b.high_db, SHELF_Q),
            ],
            // A hair more, so that rounding never holds back the volume the step was made for.
            max_volume: settings.reference * 10f32.powf(step as f32 / -20.0) * 1.001,
        }
    }
}

/// Filter memory of the two shelves.
#[derive(Clone, Copy)]
pub(crate) struct LowVolumeState {
    state: [[[f64; 2]; 2]; EQ_MAX_CHANNELS],
}

impl LowVolumeState {
    pub(crate) fn new() -> Self {
        Self { state: [[[0.0; 2]; 2]; EQ_MAX_CHANNELS] }
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::new();
    }

    /// Filters one sample of channel `ch` (like the EQs, only the first
    /// [`EQ_MAX_CHANNELS`]).
    #[inline]
    pub(crate) fn process(&mut self, c: &LowVolumeCoeffs, ch: usize, x: f64) -> f64 {
        let Some(states) = self.state.get_mut(ch) else {
            return x;
        };
        let [low, high] = states;
        c.shelves[1].tick(high, c.shelves[0].tick(low, x + ANTI_DENORMAL))
    }
}

/// Magnitude response (dB) of the low-volume compensation at each of `freqs` for `volume`
/// (linear), from the coefficients the renderer uses at `sample_rate`; all 0 while nothing is
/// boosted. The volume itself is not included.
pub fn low_volume_response_db(
    settings: &LowVolumeCompensation,
    volume: f32,
    sample_rate: u32,
    freqs: &[f32],
) -> Vec<f32> {
    let sample_rate = sample_rate.max(1);
    let s = settings.sanitized();
    let c = LowVolumeCoeffs::new(&s, s.step(volume, None), sample_rate);
    freqs.iter().map(|&f| cascade_magnitude_db(&c.shelves, f, sample_rate)).collect()
}

#[cfg(test)]
mod tests {
    use super::super::dsp::{auto_headroom_preview_db, combined_response_db, EqSettings, EQ_BANDS};
    use super::super::peq::{ParametricEq, PeqFilter, PeqSide};
    use super::*;

    const RATES: [u32; 5] = [8_000, 44_100, 48_000, 96_000, 192_000];

    fn full(reference: f32) -> LowVolumeCompensation {
        LowVolumeCompensation { enabled: true, reference, strength: 1.0 }
    }

    fn vol(db: f32) -> f32 {
        10f32.powf(db / 20.0)
    }

    fn log_grid(rate: u32) -> Vec<f32> {
        let hi = rate as f32 * 0.499;
        (0..400).map(|i| 2.0 * (hi / 2.0).powf(i as f32 / 399.0)).collect()
    }

    #[test]
    fn boost_grows_with_the_volume_drop_and_is_bounded() {
        assert_eq!(LowVolumeCompensation::default().boost(0.01), None, "off by default");
        let s = full(1.0);
        for v in [1.0, 1.5, 2.0, vol(-0.9)] {
            assert_eq!(s.boost(v), None, "{v}");
        }
        let b = s.boost(vol(-10.1)).unwrap();
        assert!((b.low_db - 4.0).abs() < 1e-5 && (b.high_db - 2.0).abs() < 1e-5, "{b:?}");
        let half = LowVolumeCompensation { strength: 0.5, ..s }.boost(vol(-10.1)).unwrap();
        assert!((half.low_db - 2.0).abs() < 1e-5 && (half.high_db - 1.0).abs() < 1e-5, "{half:?}");
        for v in [vol(-30.5), vol(-60.0), 0.0] {
            let b = s.boost(v).unwrap();
            assert!((b.low_db - 12.0).abs() < 1e-5 && (b.high_db - 6.0).abs() < 1e-5, "{v}: {b:?}");
        }
        // A lower reference: silent about everything above it.
        assert_eq!(full(vol(-20.0)).boost(vol(-19.0)), None);
        assert!((full(vol(-20.0)).boost(vol(-25.1)).unwrap().low_db - 2.0).abs() < 1e-5);
        assert_eq!(LowVolumeCompensation { strength: 0.0, ..s }.boost(0.0), None);
        assert_eq!(full(0.0).boost(0.0), None);
        // Nonsense settings: the defaults.
        let odd = LowVolumeCompensation { enabled: true, reference: f32::NAN, strength: f32::INFINITY };
        assert_eq!(odd.boost(0.1), LowVolumeCompensation { enabled: true, ..Default::default() }.boost(0.1));
    }

    #[test]
    fn steps_have_hysteresis() {
        let s = full(1.0);
        assert_eq!(s.step(vol(-5.5), None), 5);
        assert_eq!(s.step(vol(-6.1), Some(5)), 5, "just past the step");
        assert_eq!(s.step(vol(-6.3), Some(5)), 6);
        assert_eq!(s.step(vol(-5.99), Some(6)), 5, "never more than the drop");
        assert_eq!(s.step(vol(-29.9), Some(3)), 29, "a jump goes all the way");
        assert_eq!(s.step(0.0, Some(30)), 30);
        assert_eq!(s.step(1.0, Some(30)), 0);
        // Wavering around a step does not switch; a full drag switches once per dB.
        let changes = |volumes: &mut dyn Iterator<Item = f32>| {
            let mut step = None;
            volumes.filter(|v| step != Some(s.step(*v, step)) && { step = Some(s.step(*v, step)); true }).count()
        };
        assert!(changes(&mut (0..1000).map(|i| vol(-6.05 + 0.1 * (i as f32 * 0.7).sin()))) <= 2);
        assert_eq!(changes(&mut (0..5000).map(|i| vol(i as f32 * -0.01))), 31);
    }

    /// Why no extra headroom is needed: at every volume and frequency, compensation and volume
    /// together stay at or below the reference (<= 1), so whatever the EQs and their automatic
    /// headroom leave below 0 dB stays there.
    #[test]
    fn eq_compensation_and_volume_never_exceed_eq_and_headroom() {
        let mut graphic = EqSettings { enabled: true, preamp_db: 0.0, bands_db: [0.0; EQ_BANDS] };
        graphic.bands_db = [12.0, 9.0, 4.0, 0.0, -4.0, -5.0, -2.0, 3.0, 7.0, 12.0];
        let f = |kind, freq_hz, gain_db, q| PeqFilter { kind, freq_hz, gain_db, q };
        let peq = ParametricEq {
            enabled: true,
            preamp_db: -2.0,
            filters: vec![
                f(FilterKind::LowShelf, 80.0, 12.0, 0.7),
                f(FilterKind::Peak, 3000.0, 6.0, 4.0),
                f(FilterKind::HighShelf, 9000.0, 10.0, 0.7),
            ],
            ..Default::default()
        };
        let none = (EqSettings::default(), ParametricEq::default());
        for rate in RATES {
            let freqs = log_grid(rate);
            for (eq, peq) in [&none, &(graphic, ParametricEq::default()), &(graphic, peq.clone())] {
                let headroom = auto_headroom_preview_db(eq, peq, rate);
                let eq_db = combined_response_db(eq, peq, PeqSide::Left, rate, &freqs);
                for reference_db in [0.0, -12.0] {
                    let s = full(vol(reference_db));
                    for tenth_db in 0..450 {
                        let volume_db = tenth_db as f32 * -0.1;
                        let boost = low_volume_response_db(&s, vol(volume_db), rate, &freqs);
                        for ((eq_db, boost), f) in eq_db.iter().zip(&boost).zip(&freqs) {
                            assert!(*boost > -1e-3, "a shelf dips: {boost} dB at {f} Hz");
                            let alone = eq_db + headroom;
                            let all = alone + boost + volume_db;
                            assert!(all <= alone + 1e-3 && all < 0.05, "{f} Hz, {volume_db} dB: {all}, {alone}");
                        }
                    }
                }
            }
        }
    }

    /// The same for sample peaks, whatever the signal: the absolute sum of the impulse response
    /// (the largest possible peak gain) times the largest volume of the step is at most 1.
    #[test]
    fn no_signal_can_peak_above_the_reference() {
        for rate in RATES {
            for step in 1..=MAX_DROP_DB as u8 {
                let c = LowVolumeCoeffs::new(&full(1.0), step, rate);
                let mut st = LowVolumeState::new();
                let sum: f64 = (0..rate as usize / 4)
                    .map(|n| st.process(&c, 0, if n == 0 { 1.0 } else { 0.0 }).abs())
                    .sum();
                assert!(sum * c.max_volume as f64 <= 1.0, "{rate} Hz, step {step}: {sum}");
            }
        }
    }
}
