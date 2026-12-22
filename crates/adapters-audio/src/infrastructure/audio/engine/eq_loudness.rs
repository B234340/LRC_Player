//! Loudness of EQ settings, to compare two of them at the same level (an EQ that is merely
//! louder tends to be preferred).
//!
//! The estimate needs no audio: it is the K-weighted (ITU-R BS.1770) level change the EQ stage
//! causes on pink noise, whose spectrum is close to the long-term average of music. Computed
//! from the coefficients the renderer runs with; crossfeed, normalization and volume are the
//! same for both candidates and left out. So is the low-volume compensation, but it changes how
//! much the bass and treble an EQ alters count: [`eq_loudness_at_volume`] takes that into
//! account.

use super::dsp::{auto_headroom_from_peak_db, combined_response_db, peak_response_db, EqSettings};
use super::low_volume::{low_volume_response_db, LowVolumeCompensation};
use super::peq::{ParametricEq, PeqSide};

/// What the EQ stage (both EQs, their preamps and auto headroom) does to the level.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EqLoudness {
    /// Loudness change on pink noise (dB, K-weighted, energy average of L and R).
    pub gain_db: f32,
    /// Largest gain at any frequency on either side (dB).
    pub peak_db: f32,
}

/// Band and resolution of the average. 400 points per octave resolve the narrowest filter (a
/// +30 dB peak with Q 40 has poles about 1/150 octave wide).
const LOW_HZ: f32 = 20.0;
const HIGH_HZ: f32 = 20_000.0;
const POINTS: usize = 4000;

/// Estimates [`EqLoudness`] for an output at `sample_rate`. `auto_headroom` is the setting of
/// [`super::AudioEngine::set_auto_headroom`]. Takes about a millisecond (not for the audio
/// callback).
pub fn eq_loudness(
    eq: &EqSettings,
    peq: &ParametricEq,
    auto_headroom: bool,
    sample_rate: u32,
) -> EqLoudness {
    eq_loudness_at_volume(eq, peq, auto_headroom, sample_rate, &LowVolumeCompensation::default(), 1.0)
}

/// [`eq_loudness`] of music that the low-volume compensation boosts as it does at `volume`
/// (linear, not 0 when muted). For a comparison use the same settings and volume for both
/// sides; without it they can end up about 1 dB apart at low volume. `peak_db` is that of the
/// EQ stage alone, as the compensation never raises the output above full scale.
pub fn eq_loudness_at_volume(
    eq: &EqSettings,
    peq: &ParametricEq,
    auto_headroom: bool,
    sample_rate: u32,
    low_volume: &LowVolumeCompensation,
    volume: f32,
) -> EqLoudness {
    let sample_rate = sample_rate.max(1);
    let hi = HIGH_HZ.min(sample_rate as f32 * 0.49);
    let lo = LOW_HZ.min(hi);
    // Pink noise has equal energy per octave: every point of a log-spaced grid counts the same.
    let freqs: Vec<f32> = (0..POINTS)
        .map(|i| lo * (hi / lo).powf(i as f32 / (POINTS - 1) as f32))
        .collect();
    let weights: Vec<f64> = freqs
        .iter()
        .zip(low_volume_response_db(low_volume, volume, sample_rate, &freqs))
        .map(|(&f, boost)| k_weight(f as f64) * 10f64.powf(boost as f64 / 10.0))
        .collect();
    let total: f64 = weights.iter().sum();
    let mut ratios = 0.0;
    let peak = peak_response_db(eq, peq, sample_rate);
    let mut grid_peak = f32::MIN;
    for side in [PeqSide::Left, PeqSide::Right] {
        let response = combined_response_db(eq, peq, side, sample_rate, &freqs);
        let mut energy = 0.0;
        for (db, w) in response.iter().zip(&weights) {
            energy += w * 10f64.powf(*db as f64 / 10.0);
            grid_peak = grid_peak.max(*db);
        }
        ratios += energy / total;
    }
    let headroom = if auto_headroom { auto_headroom_from_peak_db(peak) } else { 0.0 };
    EqLoudness {
        // (floor: a chain that lets nothing through still gives a finite number)
        gain_db: (10.0 * (ratios / 2.0).max(1.0e-30).log10()) as f32 + headroom,
        // This grid is finer than the one of the headroom, but does not reach as far.
        peak_db: peak.max(grid_peak) + headroom,
    }
}

/// Trims (dB, <= 0) for [`super::AudioEngine::set_eq_chain`] that make `a` and `b` equally
/// loud. The louder one is lowered; then both are lowered by the same amount if either would
/// still boost some frequency above 0 dB, because the limiter would change only that one.
pub fn match_eq_loudness(a: EqLoudness, b: EqLoudness) -> (f32, f32) {
    let quieter = a.gain_db.min(b.gain_db);
    let (ta, tb) = (quieter - a.gain_db, quieter - b.gain_db);
    let over = (a.peak_db + ta).max(b.peak_db + tb).max(0.0);
    (ta - over, tb - over)
}

/// Power response of the K-weighting at `f` Hz, from the filter coefficients BS.1770 gives for
/// 48 kHz (a property of the measurement, so independent of the output's rate).
fn k_weight(f: f64) -> f64 {
    const HEAD: [[f64; 3]; 2] = [
        [1.53512485958697, -2.69169618940638, 1.19839281085285],
        [1.0, -1.69065929318241, 0.73248077421585],
    ];
    const RLB: [[f64; 3]; 2] = [[1.0, -2.0, 1.0], [1.0, -1.99004745483398, 0.99007225036621]];
    let w = 2.0 * std::f64::consts::PI * f / 48_000.0;
    let power = |c: [f64; 3]| {
        let re = c[0] + c[1] * w.cos() + c[2] * (2.0 * w).cos();
        let im = c[1] * w.sin() + c[2] * (2.0 * w).sin();
        re * re + im * im
    };
    [HEAD, RLB].iter().map(|[b, a]| power(*b) / power(*a)).product()
}

#[cfg(test)]
mod tests {
    use super::super::peq::{FilterKind, PeqChannel, PeqChannelMode, PeqFilter};
    use super::*;

    fn peq(preamp_db: f32, filters: &[(FilterKind, f32, f32, f32)]) -> ParametricEq {
        ParametricEq {
            enabled: true,
            preamp_db,
            filters: filters
                .iter()
                .map(|&(kind, freq_hz, gain_db, q)| PeqFilter { kind, freq_hz, gain_db, q })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn k_weighting_matches_the_standard() {
        let db = |f| 10.0 * k_weight(f).log10();
        // BS.1770: a 997 Hz tone at 0 dBFS reads -3.01 LKFS, with -0.691 in the formula.
        assert!((db(997.0) - 0.691).abs() < 0.01, "{}", db(997.0));
        assert!((db(10_000.0) - 4.0).abs() < 0.1, "{}", db(10_000.0));
        assert!((db(38.0) + 6.0).abs() < 0.3, "{}", db(38.0));
    }

    #[test]
    fn plain_gains_and_auto_headroom() {
        let off = EqSettings::default();
        let flat = eq_loudness(&off, &ParametricEq::default(), true, 48_000);
        assert_eq!(flat, EqLoudness::default());
        for rate in [8_000, 44_100, 192_000] {
            let l = eq_loudness(&off, &peq(-7.0, &[]), true, rate);
            assert!((l.gain_db + 7.0).abs() < 1e-3 && (l.peak_db + 7.0).abs() < 1e-3, "{l:?}");
        }
        // One side at -inf-ish, the other at 0 dB: half the energy.
        let mut one_side = peq(0.0, &[]);
        one_side.channel_mode = PeqChannelMode::Separate;
        one_side.right = PeqChannel {
            preamp_db: -30.0,
            filters: peq(0.0, &[(FilterKind::Peak, 1000.0, -30.0, 0.025)]).filters,
        };
        let l = eq_loudness(&off, &one_side, true, 48_000);
        assert!((l.gain_db + 3.0).abs() < 0.02 && l.peak_db.abs() < 1e-3, "{l:?}");
        // A boost: louder by less than its peak; auto headroom takes the peak off both.
        let boost = peq(0.0, &[(FilterKind::Peak, 1000.0, 9.0, 1.0)]);
        let raw = eq_loudness(&off, &boost, false, 48_000);
        assert!((raw.peak_db - 9.0).abs() < 0.01 && raw.gain_db > 0.5 && raw.gain_db < 5.0, "{raw:?}");
        let auto = eq_loudness(&off, &boost, true, 48_000);
        assert!(auto.peak_db.abs() < 0.01 && (raw.gain_db - auto.gain_db - 9.0).abs() < 0.01);
        // Both EQs add up; a disabled one does not count.
        let graphic = EqSettings { enabled: true, preamp_db: -5.0, ..Default::default() };
        let both = eq_loudness(&graphic, &boost, false, 48_000);
        assert!((both.gain_db - raw.gain_db + 5.0).abs() < 1e-3);
        let disabled = ParametricEq { enabled: false, ..boost };
        assert_eq!(eq_loudness(&off, &disabled, true, 48_000), flat);
    }

    #[test]
    fn matching_only_attenuates_and_keeps_peaks_below_full_scale() {
        let l = |gain_db, peak_db| EqLoudness { gain_db, peak_db };
        assert_eq!(match_eq_loudness(l(0.0, 0.0), l(0.0, 0.0)), (0.0, 0.0));
        assert_eq!(match_eq_loudness(l(-6.0, 0.0), l(0.0, 0.0)), (0.0, -6.0));
        assert_eq!(match_eq_loudness(l(-6.0, -4.0), l(-9.0, -1.0)), (-3.0, 0.0));
        // The quieter one boosts to +5 dB: both go down by 5 dB more.
        assert_eq!(match_eq_loudness(l(2.0, 3.0), l(1.0, 5.0)), (-6.0, -5.0));
        let cases = [l(2.0, 12.0), l(-3.0, 0.0), l(-20.0, 1.0), l(0.0, 0.0), l(7.5, 7.5)];
        for a in cases {
            for b in cases {
                let (ta, tb) = match_eq_loudness(a, b);
                assert!(ta <= 0.0 && tb <= 0.0);
                assert!((a.gain_db + ta - b.gain_db - tb).abs() < 1e-4);
                assert!(a.peak_db + ta <= 1e-4 && b.peak_db + tb <= 1e-4);
                assert_eq!(match_eq_loudness(b, a), (tb, ta));
            }
        }
    }
}
