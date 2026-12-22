//! Small realtime-safe DSP building blocks: biquads (RBJ cookbook, plus a magnitude-matched
//! peak for the graphic EQ) with f64 coefficients and state, the graphic EQ, the filter chain
//! run by the renderer (graphic EQ -> parametric EQ -> low-volume compensation -> crossfeed ->
//! channel tools), the output clamp and helpers for dB/linear conversion. Everything here is
//! `Copy`/allocation-free so it can be handed to the audio callback through a lock-free queue.

use super::channel_tools::ChannelCoeffs;
use super::crossfeed::{CrossfeedCoeffs, CrossfeedState};
use super::low_volume::{LowVolumeCoeffs, LowVolumeState};
use super::peq::{FilterKind, ParametricEq, PeqCoeffs, PeqSide, PeqState};

/// Number of graphic-EQ bands.
pub const EQ_BANDS: usize = 10;

/// Centre frequencies (Hz) of the graphic-EQ bands.
pub const EQ_FREQUENCIES_HZ: [f32; EQ_BANDS] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

/// Gain range of every band and of the preamp (dB).
pub const EQ_MAX_GAIN_DB: f32 = 12.0;

/// Q of each peaking band. ~1.41 gives one-octave bandwidth, matching octave-spaced bands.
const EQ_Q: f64 = 1.41;

/// Tiny offset added to the biquad input so filter states never decay into denormals
/// (denormal arithmetic can be 10-100x slower on x86 and cause callback overruns).
pub(crate) const ANTI_DENORMAL: f64 = 1.0e-20;

/// Maximum number of output channels the EQ processes (extra channels pass through unfiltered).
pub(crate) const EQ_MAX_CHANNELS: usize = 8;

/// User-facing equalizer settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EqSettings {
    pub enabled: bool,
    /// Preamp in dB (clamped to ±12). Use a negative preamp to leave headroom for boosts.
    pub preamp_db: f32,
    /// Gains for [`EQ_FREQUENCIES_HZ`] in dB (each clamped to ±12).
    pub bands_db: [f32; EQ_BANDS],
}

impl Default for EqSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            preamp_db: 0.0,
            bands_db: [0.0; EQ_BANDS],
        }
    }
}

pub(crate) fn db_to_linear(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Normalised biquad coefficients (a0 == 1), transposed direct form II.
///
/// Coefficients and filter state are f64: with f32, low-frequency filters at high sample rates
/// (poles very close to z = 1) are several dB off their design and the TDF2 roundoff noise
/// reaches about -50 dBFS at 192-384 kHz.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BiquadCoeffs {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

impl BiquadCoeffs {
    pub(crate) const IDENTITY: BiquadCoeffs = BiquadCoeffs {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    /// Graphic-EQ peaking band with the graphic EQ's Q, magnitude-matched to the analog
    /// prototype ([`peak_matched`]) so a band sounds the same at every sample rate (the RBJ
    /// bilinear design cramps towards Nyquist: the 16 kHz band is several dB narrower at
    /// 44.1/48 kHz than at 96 kHz+). Returns identity for 0 dB or for a centre frequency that
    /// cannot be represented at this sample rate.
    pub(crate) fn peaking(sample_rate: u32, freq_hz: f32, gain_db: f32) -> Self {
        Self::design_with(
            FilterKind::Peak,
            sample_rate,
            freq_hz,
            gain_db,
            EQ_Q as f32,
            true,
        )
    }

    /// RBJ cookbook biquad (computed in f64). Peaks and shelves at ~0 dB are identity; centre
    /// frequencies are kept below Nyquist (0.45 fs), except that a low-pass or high-shelf at or
    /// above Nyquist is identity (it would not act on any representable frequency).
    pub(crate) fn design(
        kind: FilterKind,
        sample_rate: u32,
        freq_hz: f32,
        gain_db: f32,
        q: f32,
    ) -> Self {
        Self::design_with(kind, sample_rate, freq_hz, gain_db, q, false)
    }

    /// [`BiquadCoeffs::design`]; with `matched_peak` a [`FilterKind::Peak`] uses
    /// [`peak_matched`] instead of the RBJ bilinear design (RBJ if that is not finite).
    fn design_with(
        kind: FilterKind,
        sample_rate: u32,
        freq_hz: f32,
        gain_db: f32,
        q: f32,
        matched_peak: bool,
    ) -> Self {
        if sample_rate == 0 || !freq_hz.is_finite() || !gain_db.is_finite() || !q.is_finite() {
            return Self::IDENTITY;
        }
        let has_gain = matches!(
            kind,
            FilterKind::Peak | FilterKind::LowShelf | FilterKind::HighShelf
        );
        if has_gain && gain_db.abs() < 1.0e-3 {
            return Self::IDENTITY;
        }
        let fs = sample_rate as f64;
        if matches!(kind, FilterKind::LowPass | FilterKind::HighShelf) && freq_hz as f64 >= fs * 0.5
        {
            return Self::IDENTITY;
        }
        // Keep the centre safely below Nyquist (e.g. the 16 kHz band on a 32 kHz device).
        let f0 = (freq_hz as f64).clamp(1.0, fs * 0.45);
        let q = (q as f64).max(1.0e-3);
        if matched_peak && kind == FilterKind::Peak {
            let (b0, b1, b2, a1, a2) = peak_matched(fs, f0, gain_db as f64, q);
            if [b0, b1, b2, a1, a2].iter().all(|v| v.is_finite()) {
                return Self { b0, b1, b2, a1, a2 };
            }
        }
        let a = 10f64.powf(gain_db as f64 / 40.0);
        let w0 = 2.0 * std::f64::consts::PI * f0 / fs;
        let (sin_w0, cos_w0) = w0.sin_cos();
        let alpha = sin_w0 / (2.0 * q);
        let (b0, b1, b2, a0, a1, a2) = match kind {
            FilterKind::Peak => (
                1.0 + alpha * a,
                -2.0 * cos_w0,
                1.0 - alpha * a,
                1.0 + alpha / a,
                -2.0 * cos_w0,
                1.0 - alpha / a,
            ),
            FilterKind::LowShelf => {
                let k = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) - (a - 1.0) * cos_w0 + k),
                    2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0),
                    a * ((a + 1.0) - (a - 1.0) * cos_w0 - k),
                    (a + 1.0) + (a - 1.0) * cos_w0 + k,
                    -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0),
                    (a + 1.0) + (a - 1.0) * cos_w0 - k,
                )
            }
            FilterKind::HighShelf => {
                let k = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) + (a - 1.0) * cos_w0 + k),
                    -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0),
                    a * ((a + 1.0) + (a - 1.0) * cos_w0 - k),
                    (a + 1.0) - (a - 1.0) * cos_w0 + k,
                    2.0 * ((a - 1.0) - (a + 1.0) * cos_w0),
                    (a + 1.0) - (a - 1.0) * cos_w0 - k,
                )
            }
            FilterKind::LowPass => (
                (1.0 - cos_w0) / 2.0,
                1.0 - cos_w0,
                (1.0 - cos_w0) / 2.0,
                1.0 + alpha,
                -2.0 * cos_w0,
                1.0 - alpha,
            ),
            FilterKind::HighPass => (
                (1.0 + cos_w0) / 2.0,
                -(1.0 + cos_w0),
                (1.0 + cos_w0) / 2.0,
                1.0 + alpha,
                -2.0 * cos_w0,
                1.0 - alpha,
            ),
        };
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }

    /// One transposed-direct-form-II step with state `s`.
    #[inline(always)]
    pub(crate) fn tick(&self, s: &mut [f64; 2], x: f64) -> f64 {
        let y = self.b0 * x + s[0];
        s[0] = self.b1 * x - self.a1 * y + s[1];
        s[1] = self.b2 * x - self.a2 * y;
        y
    }

    /// Magnitude response (dB) at `freq_hz`, evaluated from the coefficients the filter
    /// actually runs with.
    pub(crate) fn magnitude_db(&self, freq_hz: f32, sample_rate: u32) -> f32 {
        cascade_magnitude_db(std::slice::from_ref(self), freq_hz, sample_rate)
    }

    /// |H(e^jw)|² from `cos w`, `sin w`, `cos 2w`, `sin 2w`.
    #[inline(always)]
    fn power(&self, c1: f64, s1: f64, c2: f64, s2: f64) -> (f64, f64) {
        // H(e^jw) = (b0 + b1 e^-jw + b2 e^-2jw) / (1 + a1 e^-jw + a2 e^-2jw)
        let nr = self.b0 + self.b1 * c1 + self.b2 * c2;
        let ni = -(self.b1 * s1 + self.b2 * s2);
        let dr = 1.0 + self.a1 * c1 + self.a2 * c2;
        let di = -(self.a1 * s1 + self.a2 * s2);
        (nr * nr + ni * ni, dr * dr + di * di)
    }
}

/// Magnitude response (dB) of the cascade of `filters` at `freq_hz`: one `sin_cos` per
/// frequency and one `log10` per cascade instead of per filter. The per-filter ratio is
/// clamped like a single filter's response, so the result equals the sum of the filters'
/// own responses (in dB).
pub(crate) fn cascade_magnitude_db(filters: &[BiquadCoeffs], freq_hz: f32, sample_rate: u32) -> f32 {
    let w = 2.0 * std::f64::consts::PI * freq_hz as f64 / sample_rate.max(1) as f64;
    let (s1, c1) = w.sin_cos();
    let (c2, s2) = (2.0 * c1 * c1 - 1.0, 2.0 * s1 * c1);
    let mut db = 0.0f64;
    let mut ratio = 1.0f64;
    for b in filters {
        let (num, den) = b.power(c1, s1, c2, s2);
        ratio *= (num / den.max(1.0e-300)).max(1.0e-300);
        // Keep the product in range; flush it into the dB sum before it under/overflows.
        if !(1.0e-150..=1.0e150).contains(&ratio) {
            db += 10.0 * ratio.log10();
            ratio = 1.0;
        }
    }
    (db + 10.0 * ratio.log10()) as f32
}

/// Peaking EQ matched to the analog prototype's magnitude at DC, at `f0` and at Nyquist
/// (M. Vicanek, "Matched Second Order Digital Filters", 2016), computed in f64. Unlike the RBJ
/// bilinear design it does not cramp near Nyquist. `q_rbj` is the RBJ (cookbook) Q; it is
/// mapped to the prototype's pole Q (`q_rbj * 10^(gain/40)`), so the bandwidth equals the RBJ
/// definition. Returns `(b0, b1, b2, a1, a2)` with `a0 == 1`; the caller falls back to RBJ if
/// any of them is not finite.
fn peak_matched(fs: f64, f0: f64, gain_db: f64, q_rbj: f64) -> (f64, f64, f64, f64, f64) {
    let w0 = 2.0 * std::f64::consts::PI * f0 / fs;
    let g = 10f64.powf(gain_db / 20.0);
    // RBJ Q -> prototype Q (pole damping 1 / (2 A Q)).
    let q = q_rbj * 10f64.powf(gain_db / 40.0);
    let z = 1.0 / (2.0 * q);
    let e = (-z * w0).exp();
    let a1 = if z <= 1.0 {
        -2.0 * e * ((1.0 - z * z).sqrt() * w0).cos()
    } else {
        -2.0 * e * ((z * z - 1.0).sqrt() * w0).cosh()
    };
    let a2 = (-2.0 * z * w0).exp();
    let (aa0, aa1, aa2) = ((1.0 + a1 + a2).powi(2), (1.0 - a1 + a2).powi(2), -4.0 * a2);
    let p1 = (w0 * 0.5).sin().powi(2);
    let p0 = 1.0 - p1;
    let p2 = 4.0 * p0 * p1;
    let r1 = (aa0 * p0 + aa1 * p1 + aa2 * p2) * g * g;
    let r2 = (-aa0 + aa1 + 4.0 * (p0 - p1) * aa2) * g * g;
    let bb0 = aa0;
    let bb2 = (r1 - r2 * p1 - bb0) / (4.0 * p1 * p1);
    let bb1 = r2 + bb0 + 4.0 * (p1 - p0) * bb2;
    let w = 0.5 * (bb0.sqrt() + bb1.max(0.0).sqrt());
    let b0 = 0.5 * (w + (w * w + bb2).max(0.0).sqrt());
    let b1 = 0.5 * (bb0.sqrt() - bb1.max(0.0).sqrt());
    let b2 = -bb2 / (4.0 * b0);
    (b0, b1, b2, a1, a2)
}

/// Precomputed EQ (computed off the realtime thread, sent by value).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct EqCoeffs {
    /// False => the EQ stage is bypassed entirely (bit-exact).
    pub(crate) active: bool,
    /// Linear preamp gain.
    pub(crate) preamp: f32,
    pub(crate) bands: [BiquadCoeffs; EQ_BANDS],
    /// Bit i set => band i is non-identity and must be processed.
    pub(crate) band_mask: u16,
}

impl EqCoeffs {
    pub(crate) const BYPASS: EqCoeffs = EqCoeffs {
        active: false,
        preamp: 1.0,
        bands: [BiquadCoeffs::IDENTITY; EQ_BANDS],
        band_mask: 0,
    };

    pub(crate) fn from_settings(settings: &EqSettings, sample_rate: u32) -> Self {
        if !settings.enabled {
            return Self::BYPASS;
        }
        let mut bands = [BiquadCoeffs::IDENTITY; EQ_BANDS];
        let mut mask = 0u16;
        for (i, band) in bands.iter_mut().enumerate() {
            let g = sanitize_db(settings.bands_db[i]);
            *band = BiquadCoeffs::peaking(sample_rate, EQ_FREQUENCIES_HZ[i], g);
            if *band != BiquadCoeffs::IDENTITY {
                mask |= 1 << i;
            }
        }
        let preamp_db = sanitize_db(settings.preamp_db);
        let preamp = if preamp_db.abs() < 1.0e-3 {
            1.0
        } else {
            db_to_linear(preamp_db)
        };
        Self {
            active: mask != 0 || preamp != 1.0,
            preamp,
            bands,
            band_mask: mask,
        }
    }
}

fn sanitize_db(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-EQ_MAX_GAIN_DB, EQ_MAX_GAIN_DB)
    } else {
        0.0
    }
}

/// Per-channel filter state for the EQ cascade (fixed size, no allocation; `Copy` so the
/// renderer can snapshot it for crossfades without allocating).
#[derive(Clone, Copy)]
pub(crate) struct EqState {
    coeffs: EqCoeffs,
    /// [channel][band] = (s1, s2)
    state: [[[f64; 2]; EQ_BANDS]; EQ_MAX_CHANNELS],
}

impl EqState {
    pub(crate) fn new() -> Self {
        Self {
            coeffs: EqCoeffs::BYPASS,
            state: [[[0.0; 2]; EQ_BANDS]; EQ_MAX_CHANNELS],
        }
    }

    /// Switches coefficients. Bands keep their state across a coefficient change (the
    /// renderer crossfades it), but a band that was off starts from a clean state: its memory
    /// is from whenever it was last on, and would ring out as a low-frequency thump.
    pub(crate) fn set(&mut self, coeffs: EqCoeffs) {
        if !self.coeffs.active && coeffs.active {
            self.reset();
        }
        let on = coeffs.band_mask & !self.coeffs.band_mask;
        if on != 0 {
            for st in self.state.iter_mut() {
                let mut m = on;
                while m != 0 {
                    let i = m.trailing_zeros() as usize;
                    m &= m - 1;
                    st[i] = [0.0; 2];
                }
            }
        }
        self.coeffs = coeffs;
    }

    pub(crate) fn reset(&mut self) {
        self.state = [[[0.0; 2]; EQ_BANDS]; EQ_MAX_CHANNELS];
    }

    #[cfg(test)]
    pub(crate) fn active(&self) -> bool {
        self.coeffs.active
    }

    /// Filters one sample of channel `ch` (preamp NOT applied here).
    #[inline]
    pub(crate) fn process(&mut self, ch: usize, x: f64) -> f64 {
        if ch >= EQ_MAX_CHANNELS || self.coeffs.band_mask == 0 {
            return x;
        }
        let mut y = x + ANTI_DENORMAL;
        let states = &mut self.state[ch];
        let mut mask = self.coeffs.band_mask;
        while mask != 0 {
            let i = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            y = self.coeffs.bands[i].tick(&mut states[i], y);
        }
        y
    }
}

/// Hard clamp to the legal range (identity inside ±1, so pass-through stays bit-exact).
#[inline]
pub(crate) fn hard_limit(x: f32) -> f32 {
    x.clamp(-1.0, 1.0)
}

// ----- filter chain ---------------------------------------------------------------------------

/// Everything the renderer's filter section needs (computed off the realtime thread,
/// except the low-volume compensation, which the renderer fits to the volume):
/// graphic EQ -> parametric EQ -> low-volume compensation -> crossfeed -> channel tools, plus
/// the auto-headroom (and trim) gain.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ChainCoeffs {
    pub(crate) eq: EqCoeffs,
    pub(crate) peq: PeqCoeffs,
    pub(crate) low_volume: LowVolumeCoeffs,
    pub(crate) xfeed: CrossfeedCoeffs,
    pub(crate) channels: ChannelCoeffs,
    /// Linear auto-headroom gain times the comparison trim (<= 1; exactly 1.0 when neither
    /// is needed).
    pub(crate) headroom: f32,
}

impl ChainCoeffs {
    pub(crate) const BYPASS: ChainCoeffs = ChainCoeffs {
        eq: EqCoeffs::BYPASS,
        peq: PeqCoeffs::BYPASS,
        low_volume: LowVolumeCoeffs::BYPASS,
        xfeed: CrossfeedCoeffs::BYPASS,
        channels: ChannelCoeffs::BYPASS,
        headroom: 1.0,
    };

    /// False => the whole section is an exact bypass.
    pub(crate) fn active(&self) -> bool {
        self.eq.active
            || self.peq.active
            || self.low_volume.active
            || self.xfeed.active
            || self.channels.active
            || self.headroom != 1.0
    }
}

/// Filter-chain state: coefficients plus every filter's memory (fixed size, `Copy` so the
/// renderer can snapshot it for crossfades without allocating).
#[derive(Clone, Copy)]
pub(crate) struct ChainState {
    c: ChainCoeffs,
    active: bool,
    /// Product of both preamps and the headroom gain, for the left (index 0, also mono and
    /// channels >= 2) and the right channel (index 1); they differ only with separate PEQ
    /// channels.
    gain: [f32; 2],
    eq: EqState,
    peq: PeqState,
    low: LowVolumeState,
    xf: CrossfeedState,
}

impl ChainState {
    pub(crate) fn new() -> Self {
        Self {
            c: ChainCoeffs::BYPASS,
            active: false,
            gain: [1.0; 2],
            eq: EqState::new(),
            peq: PeqState::new(),
            low: LowVolumeState::new(),
            xf: CrossfeedState::new(),
        }
    }

    /// Switches coefficients; filters that were idle start from a clean state, and parametric
    /// filters keep the state of the filter they were before the edit (see
    /// [`PeqState::remap`]).
    pub(crate) fn set(&mut self, c: ChainCoeffs) {
        self.eq.set(c.eq);
        self.peq.remap(&self.c.peq, &c.peq);
        if !self.c.low_volume.active && c.low_volume.active {
            self.low.reset();
        }
        if !self.c.xfeed.active && c.xfeed.active {
            self.xf.reset();
        }
        self.c = c;
        self.active = c.active();
        self.gain = [0, 1].map(|i| c.eq.preamp * c.peq.sets[i].preamp * c.headroom);
    }

    /// Clears every filter memory (the input before this point counts as silence), keeping
    /// the coefficients.
    pub(crate) fn clear_state(&mut self) {
        self.eq.reset();
        self.peq.reset();
        self.low.reset();
        self.xf.reset();
    }

    #[inline]
    pub(crate) fn coeffs(&self) -> &ChainCoeffs {
        &self.c
    }

    #[inline]
    pub(crate) fn active(&self) -> bool {
        self.active
    }

    /// Processes one interleaved frame in place.
    #[inline]
    pub(crate) fn process_frame(&mut self, frame: &mut [f32]) {
        let eq_on = self.c.eq.band_mask != 0;
        let peq_on = self.c.peq.has_filters();
        let low_on = self.c.low_volume.active;
        self.c.channels.process_input(frame);
        for (ch, s) in frame.iter_mut().enumerate() {
            let g = self.gain[usize::from(ch == 1)];
            let mut y = *s as f64;
            if eq_on {
                y = self.eq.process(ch, y);
            }
            if peq_on {
                y = self.peq.process(&self.c.peq, ch, y);
            }
            if low_on {
                y = self.low.process(&self.c.low_volume, ch, y);
            }
            // One rounding to f32 at the end. Without filters `y` is the input exactly and
            // `(x * g as f64) as f32 == x * g` (the f64 product of two f32 values is exact), so a
            // gain-only chain stays bit-identical.
            *s = (y * g as f64) as f32;
        }
        if self.c.xfeed.active {
            if let [l, r] = frame {
                self.xf.process(&self.c.xfeed, l, r);
            }
        }
        self.c.channels.process_output(frame);
    }
}

// ----- auto headroom --------------------------------------------------------------------------

/// Points of the log-spaced grid the combined EQ response is evaluated on.
const HEADROOM_GRID: usize = 512;

/// Maximum of the combined magnitude response (dB) of the graphic EQ and the parametric EQ
/// of `side` (filters only, preamps excluded) between 10 Hz and 0.49 fs.
///
/// The cascade's response is the sum (in dB) of every biquad's exact response, evaluated on a
/// 512-point log grid plus every filter's own centre frequency (where peaks and shelf corners
/// sit), so narrow high-Q peaks are not missed between grid points. Interacting filters
/// (overlapping boosts, a cut inside a boost) are therefore accounted for exactly, unlike the
/// cruder "sum of all positive gains" bound which over-attenuates.
#[cfg(test)]
pub(crate) fn max_boost_db(
    eq: &EqSettings,
    peq: &ParametricEq,
    side: PeqSide,
    sample_rate: u32,
) -> f32 {
    let eqc = EqCoeffs::from_settings(eq, sample_rate);
    let peqc = PeqCoeffs::from_settings(peq, sample_rate);
    max_boost_db_from(&eqc, &peqc, peq, side, sample_rate)
}

/// [`max_boost_db`] from already designed coefficients (`peq` gives the centre frequencies).
fn max_boost_db_from(
    eqc: &EqCoeffs,
    peqc: &PeqCoeffs,
    peq: &ParametricEq,
    side: PeqSide,
    sample_rate: u32,
) -> f32 {
    let set = peqc.side(side);
    let filters: Vec<BiquadCoeffs> = eqc
        .bands
        .iter()
        .enumerate()
        .filter(|(i, _)| eqc.band_mask & (1 << i) != 0)
        .map(|(_, b)| *b)
        .chain(set.used().copied())
        .collect();
    if filters.is_empty() || sample_rate == 0 {
        return 0.0;
    }
    let hi = sample_rate as f32 * 0.49;
    let lo = 10.0f32.min(hi);
    let grid =
        (0..HEADROOM_GRID).map(|i| lo * (hi / lo).powf(i as f32 / (HEADROOM_GRID - 1) as f32));
    let centres_eq = eqc
        .active
        .then_some(EQ_FREQUENCIES_HZ.iter().copied())
        .into_iter()
        .flatten();
    let centres_peq = peqc
        .active
        .then(|| peq.used_filters(side).iter().map(|f| f.sanitized().freq_hz))
        .into_iter()
        .flatten();
    grid.chain(centres_eq)
        .chain(centres_peq)
        .filter(|f| *f > 0.0 && *f <= hi)
        .map(|f| cascade_magnitude_db(&filters, f, sample_rate))
        .fold(f32::MIN, f32::max)
}

/// Auto-headroom gain (dB, <= 0): lowers the level by the largest boost of the active EQs net
/// of their preamps (`max_boost + eq_preamp + peq_preamp`), so EQ boosts do not drive the
/// limiter. 0 when that sum is not positive (the preamps already leave enough room). With
/// separate PEQ channels this is the worst case over both channels (one gain for all).
///
/// The low-volume compensation is left out on purpose: together with the volume it follows it
/// never exceeds unity (see [`super::low_volume`]), so this headroom stays sufficient.
pub(crate) fn auto_headroom_db(eq: &EqSettings, peq: &ParametricEq, sample_rate: u32) -> f32 {
    let eqc = EqCoeffs::from_settings(eq, sample_rate);
    let peqc = PeqCoeffs::from_settings(peq, sample_rate);
    auto_headroom_db_from(&eqc, &peqc, peq, sample_rate)
}

/// [`auto_headroom_db`] from already designed coefficients (`peq` gives the PEQ's sides and
/// centre frequencies).
pub(crate) fn auto_headroom_db_from(
    eqc: &EqCoeffs,
    peqc: &PeqCoeffs,
    peq: &ParametricEq,
    sample_rate: u32,
) -> f32 {
    auto_headroom_from_peak_db(peak_response_db_from(eqc, peqc, peq, sample_rate))
}

/// The auto headroom (dB, <= 0) for EQs whose [`peak_response_db`] is `peak_db`.
pub(crate) fn auto_headroom_from_peak_db(peak_db: f32) -> f32 {
    if peak_db > 0.005 {
        -peak_db
    } else {
        0.0
    }
}

/// Largest gain (dB) of both EQs including their preamps, at any frequency on either side.
pub(crate) fn peak_response_db(eq: &EqSettings, peq: &ParametricEq, sample_rate: u32) -> f32 {
    let eqc = EqCoeffs::from_settings(eq, sample_rate);
    let peqc = PeqCoeffs::from_settings(peq, sample_rate);
    peak_response_db_from(&eqc, &peqc, peq, sample_rate)
}

fn peak_response_db_from(
    eqc: &EqCoeffs,
    peqc: &PeqCoeffs,
    peq: &ParametricEq,
    sample_rate: u32,
) -> f32 {
    if !eqc.active && !peqc.active {
        return 0.0;
    }
    let pre = |active: bool, lin: f32| if active { 20.0 * lin.log10() } else { 0.0 };
    peq.sides()
        .iter()
        .map(|&side| {
            max_boost_db_from(eqc, peqc, peq, side, sample_rate)
                + pre(eqc.active, eqc.preamp)
                + pre(peqc.active, peqc.side(side).preamp)
        })
        .fold(f32::MIN, f32::max)
}

// ----- response preview (UI) ----------------------------------------------------------------

/// Combined magnitude response (dB) of the graphic EQ and the parametric EQ of `side` at each
/// of `freqs`, including both preamps (each only when its EQ is active), evaluated from the
/// exact coefficients the renderer uses at `sample_rate`. With linked PEQ channels both sides
/// give the same result. Auto headroom is not included (see [`auto_headroom_preview_db`]). A
/// disabled/flat EQ contributes 0 dB. Frequencies at or above Nyquist are evaluated as-is (the
/// biquad response there is still defined).
pub fn combined_response_db(
    eq: &EqSettings,
    peq: &ParametricEq,
    side: PeqSide,
    sample_rate: u32,
    freqs: &[f32],
) -> Vec<f32> {
    let sample_rate = sample_rate.max(1);
    let eqc = EqCoeffs::from_settings(eq, sample_rate);
    let peqc = PeqCoeffs::from_settings(peq, sample_rate);
    let set = peqc.side(side);
    let filters: Vec<BiquadCoeffs> = eqc
        .bands
        .iter()
        .enumerate()
        .filter(|(i, _)| eqc.active && eqc.band_mask & (1 << i) != 0)
        .map(|(_, b)| *b)
        .chain(set.used().copied())
        .collect();
    let pre = |active: bool, lin: f32| if active { 20.0 * lin.log10() } else { 0.0 };
    let preamps = pre(eqc.active, eqc.preamp) + pre(peqc.active, set.preamp);
    freqs
        .iter()
        .map(|&f| preamps + cascade_magnitude_db(&filters, f, sample_rate))
        .collect()
}

/// The gain (dB, <= 0) automatic headroom would apply for these EQ settings at `sample_rate`
/// (what the engine applies when auto headroom is on).
pub fn auto_headroom_preview_db(eq: &EqSettings, peq: &ParametricEq, sample_rate: u32) -> f32 {
    auto_headroom_db(eq, peq, sample_rate.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cascade_response_is_the_sum_of_the_filters_responses() {
        let fs = 48_000;
        let mut eq = EqSettings {
            enabled: true,
            ..Default::default()
        };
        for (i, g) in eq.bands_db.iter_mut().enumerate() {
            *g = if i % 2 == 0 { 9.0 } else { -11.0 };
        }
        let c = EqCoeffs::from_settings(&eq, fs);
        let filters: Vec<BiquadCoeffs> = c.bands.to_vec();
        for f in [10.0f32, 31.0, 440.0, 1000.0, 7_777.0, 20_000.0, 23_500.0] {
            let sum: f32 = filters.iter().map(|b| b.magnitude_db(f, fs)).sum();
            let cascade = cascade_magnitude_db(&filters, f, fs);
            assert!((sum - cascade).abs() < 1e-3, "{f} Hz: {sum} vs {cascade}");
        }
        assert_eq!(cascade_magnitude_db(&[], 1000.0, fs), 0.0);
    }

    #[test]
    fn zero_gain_eq_is_bypass() {
        let s = EqSettings {
            enabled: true,
            ..Default::default()
        };
        let c = EqCoeffs::from_settings(&s, 48_000);
        assert!(!c.active);
        assert_eq!(c.band_mask, 0);
    }

    #[test]
    fn peaking_filter_has_requested_gain_at_centre() {
        // Measure the steady-state gain of a 1 kHz sine through a +6 dB band at 1 kHz.
        let fs = 48_000;
        let mut settings = EqSettings {
            enabled: true,
            ..Default::default()
        };
        settings.bands_db[5] = 6.0;
        let mut st = EqState::new();
        st.set(EqCoeffs::from_settings(&settings, fs));
        let mut peak = 0.0f32;
        for n in 0..fs as usize {
            let x = 0.25 * (2.0 * std::f32::consts::PI * 1000.0 * n as f32 / fs as f32).sin();
            let y = st.process(0, x as f64) as f32;
            if n > fs as usize / 2 {
                peak = peak.max(y.abs());
            }
        }
        let gain_db = 20.0 * (peak / 0.25).log10();
        assert!((gain_db - 6.0).abs() < 0.2, "gain {gain_db}");
    }

    #[test]
    fn combined_response_sums_eq_peq_and_preamps() {
        use super::super::peq::PeqFilter;
        let fs = 48_000;
        let freqs = [20.0, 100.0, 1000.0, 5000.0, 20_000.0];
        // Everything off: flat.
        let flat = combined_response_db(
            &EqSettings::default(),
            &ParametricEq::default(),
            PeqSide::Left,
            fs,
            &freqs,
        );
        assert_eq!(flat, vec![0.0; freqs.len()]);
        // Graphic EQ: +6 dB at 1 kHz, preamp -2 dB.
        let mut eq = EqSettings {
            enabled: true,
            preamp_db: -2.0,
            ..Default::default()
        };
        eq.bands_db[5] = 6.0;
        let r = combined_response_db(&eq, &ParametricEq::default(), PeqSide::Left, fs, &freqs);
        assert!((r[2] - 4.0).abs() < 0.1, "{r:?}");
        assert!((r[0] + 2.0).abs() < 0.1, "{r:?}");
        // Plus a PEQ peak of -4 dB at 1 kHz with a -1 dB preamp, and a 5 kHz high-pass.
        let peq = ParametricEq {
            enabled: true,
            preamp_db: -1.0,
            filters: vec![
                PeqFilter {
                    kind: FilterKind::Peak,
                    freq_hz: 1000.0,
                    gain_db: -4.0,
                    q: 1.0,
                },
                PeqFilter {
                    kind: FilterKind::HighPass,
                    freq_hz: 5000.0,
                    gain_db: 0.0,
                    q: std::f32::consts::FRAC_1_SQRT_2,
                },
            ],
            ..Default::default()
        };
        let r = combined_response_db(&eq, &peq, PeqSide::Left, fs, &freqs);
        // 1 kHz: +6 - 2 - 4 - 1 = -1 dB, minus the high-pass skirt (~-28 dB two octaves down).
        let hp_1k = r[2] - (-1.0);
        assert!(hp_1k < -20.0 && hp_1k > -35.0, "{r:?}");
        // At the cutoff a Butterworth high-pass is -3 dB.
        let hp_only = ParametricEq {
            enabled: true,
            preamp_db: -1.0,
            filters: vec![peq.filters[1]],
            ..Default::default()
        };
        let at_fc =
            combined_response_db(&EqSettings::default(), &hp_only, PeqSide::Left, fs, &[5000.0])
                [0];
        assert!((at_fc - (-1.0 - 3.01)).abs() < 0.05, "{at_fc}");
        // A disabled PEQ contributes nothing, preamp included.
        let off = ParametricEq {
            enabled: false,
            ..peq.clone()
        };
        let r2 = combined_response_db(&eq, &off, PeqSide::Left, fs, &freqs);
        assert!((r2[2] - 4.0).abs() < 0.1, "{r2:?}");
        // Matches the per-biquad sum used by auto headroom.
        let boost = max_boost_db(&eq, &ParametricEq::default(), PeqSide::Left, fs);
        assert!((boost - 6.0).abs() < 0.1);
        assert!((auto_headroom_preview_db(&eq, &ParametricEq::default(), fs) + 4.0).abs() < 0.1);
    }

    #[test]
    fn separate_peq_channels_in_response_headroom_and_chain() {
        use super::super::peq::{PeqChannel, PeqChannelMode, PeqFilter};
        let fs = 48_000;
        let pk = |freq_hz, gain_db| PeqFilter {
            kind: FilterKind::Peak,
            freq_hz,
            gain_db,
            q: 1.0,
        };
        // L: +3 dB at 1 kHz, R: +8 dB at 4 kHz with a -1 dB preamp.
        let mut peq = ParametricEq {
            enabled: true,
            filters: vec![pk(1000.0, 3.0)],
            channel_mode: PeqChannelMode::Separate,
            right: PeqChannel {
                preamp_db: -1.0,
                filters: vec![pk(4000.0, 8.0)],
            },
            ..Default::default()
        };
        let eq = EqSettings::default();
        let freqs = [1000.0, 4000.0];
        let l = combined_response_db(&eq, &peq, PeqSide::Left, fs, &freqs);
        let r = combined_response_db(&eq, &peq, PeqSide::Right, fs, &freqs);
        assert!((l[0] - 3.0).abs() < 0.05 && l[1].abs() < 1.5, "{l:?}");
        assert!((r[1] - 7.0).abs() < 0.05 && r[0] < 0.5, "{r:?}");
        // Headroom: the worse channel (R: +8 - 1 = +7 dB).
        assert!((auto_headroom_db(&eq, &peq, fs) + 7.0).abs() < 0.05);
        // Linked: only the main (L) set counts.
        peq.channel_mode = PeqChannelMode::Linked;
        assert!((auto_headroom_db(&eq, &peq, fs) + 3.0).abs() < 0.05);
        let r_linked = combined_response_db(&eq, &peq, PeqSide::Right, fs, &freqs);
        assert_eq!(r_linked, combined_response_db(&eq, &peq, PeqSide::Left, fs, &freqs));
        // The chain applies each channel's preamp to its own channel.
        peq.channel_mode = PeqChannelMode::Separate;
        peq.filters.clear();
        peq.right.filters.clear();
        peq.preamp_db = -6.0;
        let mut st = ChainState::new();
        st.set(ChainCoeffs {
            peq: PeqCoeffs::from_settings(&peq, fs),
            ..ChainCoeffs::BYPASS
        });
        assert!(st.active());
        let mut frame = [0.5f32, 0.5, 0.5];
        st.process_frame(&mut frame);
        assert!((frame[0] - 0.5 * db_to_linear(-6.0)).abs() < 1e-6);
        assert!((frame[1] - 0.5 * db_to_linear(-1.0)).abs() < 1e-6);
        assert!((frame[2] - frame[0]).abs() < 1e-9, "channel 2 uses the left set");
    }

    use super::super::peq::PeqFilter;

    /// Amplitude of the `freq` component of `y` (least-squares projection onto sin/cos; `y`
    /// should span a whole number of periods).
    fn amplitude(y: &[f64], freq: f64, fs: f64, start: usize) -> f64 {
        let (mut s, mut c) = (0.0, 0.0);
        for (i, v) in y.iter().enumerate() {
            let ph = 2.0 * std::f64::consts::PI * freq * (start + i) as f64 / fs;
            s += v * ph.sin();
            c += v * ph.cos();
        }
        2.0 * (s * s + c * c).sqrt() / y.len() as f64
    }

    fn pk(freq_hz: f32, gain_db: f32, q: f32) -> PeqFilter {
        PeqFilter {
            kind: FilterKind::Peak,
            freq_hz,
            gain_db,
            q,
        }
    }

    fn peq_of(filters: Vec<PeqFilter>) -> ParametricEq {
        ParametricEq {
            enabled: true,
            filters,
            ..Default::default()
        }
    }

    /// With f32 coefficients and state a 20 Hz Q4 peak measured +6.3 dB at 192 kHz and
    /// +11.1 dB at 384 kHz.
    #[test]
    fn low_frequency_peq_peak_is_accurate_at_high_rates() {
        for fs in [192_000u32, 384_000] {
            let c = PeqCoeffs::from_settings(&peq_of(vec![pk(20.0, 6.0, 4.0)]), fs);
            let mut st = PeqState::new();
            let total = fs as usize * 6;
            // Measure the last 4 s (80 whole periods).
            let start = total - fs as usize * 4;
            let mut y = Vec::with_capacity(total - start);
            for n in 0..total {
                let x = 0.1 * (2.0 * std::f64::consts::PI * 20.0 * n as f64 / fs as f64).sin();
                let v = st.process(&c, 0, x);
                if n >= start {
                    y.push(v);
                }
            }
            let g = 20.0 * (amplitude(&y, 20.0, fs as f64, start) / 0.1).log10();
            assert!((g - 6.0).abs() < 0.05, "{fs} Hz: {g} dB");
        }
    }

    /// The graphic EQ's 31 Hz band at 384 kHz (about 2.2 dB off with f32 coefficients).
    #[test]
    fn graphic_eq_low_band_is_accurate_at_384k() {
        let fs = 384_000u32;
        let mut eq = EqSettings {
            enabled: true,
            ..Default::default()
        };
        eq.bands_db[0] = 12.0;
        let mut st = EqState::new();
        st.set(EqCoeffs::from_settings(&eq, fs));
        let f = 31.0;
        let total = fs as usize * 4;
        // 62 whole periods of 31 Hz after 2 s of settling.
        let start = fs as usize * 2;
        let len = (62.0 * fs as f64 / f) as usize;
        let mut y = Vec::with_capacity(len);
        for n in 0..total {
            let x = 0.1 * (2.0 * std::f64::consts::PI * f * n as f64 / fs as f64).sin();
            let v = st.process(0, x);
            if n >= start && y.len() < len {
                y.push(v);
            }
        }
        let g = 20.0 * (amplitude(&y, f, fs as f64, start) / 0.1).log10();
        assert!((g - 12.0).abs() < 0.05, "{g} dB");
    }

    /// The production chain (f64 TDF2, f32 in/out) against an f64 direct-form-I reference with
    /// the same coefficients: the only error left is the final rounding to f32.
    #[test]
    fn chain_roundoff_is_below_minus_120_dbfs_at_192k() {
        let fs = 192_000u32;
        let mut eq = EqSettings {
            enabled: true,
            preamp_db: -2.0,
            ..Default::default()
        };
        eq.bands_db[0] = 6.0;
        eq.bands_db[1] = -3.0;
        eq.bands_db[5] = 2.0;
        let peq = ParametricEq {
            preamp_db: -3.0,
            ..peq_of(vec![
                pk(20.0, 6.0, 4.0),
                PeqFilter {
                    kind: FilterKind::LowShelf,
                    freq_hz: 105.0,
                    gain_db: 4.0,
                    q: 0.7,
                },
                pk(1000.0, -4.0, 2.0),
                PeqFilter {
                    kind: FilterKind::HighPass,
                    freq_hz: 15.0,
                    gain_db: 0.0,
                    q: 0.7,
                },
            ])
        };
        let c = ChainCoeffs {
            eq: EqCoeffs::from_settings(&eq, fs),
            peq: PeqCoeffs::from_settings(&peq, fs),
            ..ChainCoeffs::BYPASS
        };
        let mut st = ChainState::new();
        st.set(c);
        let filters: Vec<BiquadCoeffs> = (0..EQ_BANDS)
            .filter(|i| c.eq.band_mask & (1 << i) != 0)
            .map(|i| c.eq.bands[i])
            .chain(c.peq.sets[0].used().copied())
            .collect();
        assert_eq!(filters.len(), 7);
        let gain = c.eq.preamp as f64 * c.peq.sets[0].preamp as f64;
        // Direct form I state: (x1, x2, y1, y2) per filter.
        let mut df1 = vec![[0.0f64; 4]; filters.len()];
        let mut max_err = 0.0f64;
        for n in 0..fs as usize {
            let t = n as f64 / fs as f64;
            // -12 dBFS peak: 40 Hz + 1 kHz.
            let x = (0.125 * (2.0 * std::f64::consts::PI * 40.0 * t).sin()
                + 0.125 * (2.0 * std::f64::consts::PI * 1000.0 * t).sin())
                as f32;
            let mut frame = [x];
            st.process_frame(&mut frame);
            let mut y = x as f64;
            for (b, s) in filters.iter().zip(df1.iter_mut()) {
                let out = b.b0 * y + b.b1 * s[0] + b.b2 * s[1] - b.a1 * s[2] - b.a2 * s[3];
                *s = [y, s[0], out, s[2]];
                y = out;
            }
            max_err = max_err.max((frame[0] as f64 - y * gain).abs());
        }
        let db = 20.0 * max_err.max(1e-300).log10();
        assert!(db < -120.0, "error {db} dBFS");
    }

    /// Roots' largest magnitude of z^2 + a1 z + a2.
    fn pole_radius(a1: f64, a2: f64) -> f64 {
        let disc = a1 * a1 - 4.0 * a2;
        if disc < 0.0 {
            a2.sqrt()
        } else {
            let r = disc.sqrt();
            ((-a1 + r) * 0.5).abs().max(((-a1 - r) * 0.5).abs())
        }
    }

    #[test]
    fn matched_peak_hits_its_gain_and_is_stable() {
        let mut worst = (0.0f64, String::new());
        for fs in [44_100.0f64, 48_000.0, 96_000.0, 192_000.0, 384_000.0] {
            let mut f0 = 20.0f64;
            while f0 <= 0.45 * fs {
                for gain in [-30.0f64, -12.0, -6.0, -1.0, -0.1, 0.1, 1.0, 6.0, 12.0, 30.0] {
                    for q in [0.025f64, 0.1, 0.5, 0.7, 1.41, 4.0, 10.0, 40.0] {
                        let (b0, b1, b2, a1, a2) = peak_matched(fs, f0, gain, q);
                        let ctx = format!("fs {fs} f0 {f0:.1} gain {gain} q {q}");
                        assert!(
                            [b0, b1, b2, a1, a2].iter().all(|v| v.is_finite()),
                            "{ctx}"
                        );
                        assert!(pole_radius(a1, a2) < 1.0, "unstable: {ctx}");
                        let b = BiquadCoeffs { b0, b1, b2, a1, a2 };
                        let err = (b.magnitude_db(f0 as f32, fs as u32) as f64 - gain).abs();
                        // Unity at DC (no level shift outside the band).
                        let dc = 20.0 * ((b0 + b1 + b2) / (1.0 + a1 + a2)).abs().log10();
                        assert!(dc.abs() < 1e-6, "DC {dc} dB: {ctx}");
                        // Far below Nyquist RBJ is accurate: same bandwidth (the Q mapping).
                        if f0 * 2.0 < fs / 20.0 && q >= 0.5 {
                            let r = BiquadCoeffs::design(
                                FilterKind::Peak,
                                fs as u32,
                                f0 as f32,
                                gain as f32,
                                q as f32,
                            );
                            for f in [f0 * 0.5, f0 * 2.0] {
                                let (f, fsu) = (f as f32, fs as u32);
                                let d = b.magnitude_db(f, fsu) - r.magnitude_db(f, fsu);
                                assert!(d.abs() < 0.1, "{d} dB off RBJ at {f} Hz: {ctx}");
                            }
                        }
                        if err > worst.0 {
                            worst = (err, ctx);
                        }
                    }
                }
                f0 *= 1.5;
            }
            // And exactly at the 0.45 fs clamp.
            let (b0, b1, b2, a1, a2) = peak_matched(fs, 0.45 * fs, 6.0, 1.41);
            let b = BiquadCoeffs { b0, b1, b2, a1, a2 };
            assert!((b.magnitude_db((0.45 * fs) as f32, fs as u32) - 6.0).abs() < 0.01);
        }
        assert!(worst.0 < 0.01, "worst error {} dB at {}", worst.0, worst.1);
    }

    /// The graphic EQ's 16 kHz band has the same shape at every rate (with RBJ the 18-20 kHz
    /// response differed by ~3 dB between 44.1 and 192 kHz).
    #[test]
    fn graphic_eq_top_band_is_rate_independent() {
        let mut eq = EqSettings {
            enabled: true,
            ..Default::default()
        };
        eq.bands_db[9] = 6.0;
        for f in [12_000.0f32, 14_000.0, 16_000.0, 18_000.0, 20_000.0] {
            let r: Vec<f32> = [44_100u32, 48_000, 96_000, 192_000]
                .iter()
                .map(|&fs| EqCoeffs::from_settings(&eq, fs).bands[9].magnitude_db(f, fs))
                .collect();
            let spread = r.iter().fold(f32::MIN, |a, &b| a.max(b))
                - r.iter().fold(f32::MAX, |a, &b| a.min(b));
            assert!(spread < 0.5, "{f} Hz: {r:?}");
        }
        // Still exactly +6 dB at the centre.
        for fs in [44_100u32, 48_000, 96_000, 192_000] {
            let b = EqCoeffs::from_settings(&eq, fs).bands[9];
            assert!((b.magnitude_db(16_000.0, fs) - 6.0).abs() < 0.01, "{fs}");
        }
    }

    /// The parametric EQ keeps its RBJ design (APO/AutoEq presets are defined with it).
    #[test]
    fn parametric_peak_stays_rbj() {
        let fs = 48_000;
        let b = PeqCoeffs::from_settings(&peq_of(vec![pk(16_000.0, 6.0, 1.41)]), fs).sets[0]
            .filters[0];
        assert_eq!(
            b,
            BiquadCoeffs::design(FilterKind::Peak, fs, 16_000.0, 6.0, 1.41)
        );
        assert_ne!(b, BiquadCoeffs::peaking(fs, 16_000.0, 6.0));
    }

    #[test]
    fn flat_peq_filters_with_zero_preamp_stay_bypassed() {
        let flat = peq_of(vec![pk(100.0, 0.0, 1.0), pk(1000.0, 0.0, 4.0)]);
        let c = PeqCoeffs::from_settings(&flat, 48_000);
        assert!(!c.active);
        assert!(!c.has_filters());
        assert!(!ChainCoeffs {
            peq: c,
            ..ChainCoeffs::BYPASS
        }
        .active());
    }

    /// Plays `steps` in turn, each for `secs` (the first from t = 0), switching like the
    /// renderer does (20 ms linear crossfade between the old chain with its state and the new
    /// one), and returns the largest deviation, from `skip_ms` after the last switch on, from
    /// a chain that ran the last step from the start. Input: 0.3 sin 50 Hz + 0.2 sin 1 kHz,
    /// stereo, 48 kHz.
    fn switch_deviation(steps: &[ChainCoeffs], secs: f64, skip_ms: usize) -> f32 {
        let fs = 48_000usize;
        let input = |n: usize| {
            let t = n as f64 / fs as f64;
            (0.3 * (2.0 * std::f64::consts::PI * 50.0 * t).sin()
                + 0.2 * (2.0 * std::f64::consts::PI * 1000.0 * t).sin()) as f32
        };
        let seg = (secs * fs as f64) as usize;
        let mut st = ChainState::new();
        st.set(steps[0]);
        let mut reference = ChainState::new();
        reference.set(*steps.last().unwrap());
        let last_switch = seg * (steps.len() - 1);
        let xfade = fs / 50;
        let mut old = ChainState::new();
        let mut switch_at = 0;
        let mut max_dev = 0.0f32;
        for n in 0..seg * steps.len() {
            let x = input(n);
            let mut r = [x, x];
            reference.process_frame(&mut r);
            if n > 0 && n % seg == 0 {
                old = st;
                st.set(steps[n / seg]);
                switch_at = n;
            }
            let mut y = [x, x];
            st.process_frame(&mut y);
            let left = (switch_at + xfade).saturating_sub(n);
            if switch_at > 0 && left > 0 {
                let a = 1.0 - left as f32 / xfade as f32;
                let mut yo = [x, x];
                old.process_frame(&mut yo);
                for (s, o) in y.iter_mut().zip(yo) {
                    *s = o + (*s - o) * a;
                }
            }
            if n >= last_switch + fs * skip_ms / 1000 {
                for (s, r) in y.iter().zip(r) {
                    max_dev = max_dev.max((s - r).abs());
                }
            }
        }
        max_dev
    }

    fn peq_chain(filters: Vec<PeqFilter>) -> ChainCoeffs {
        ChainCoeffs {
            peq: PeqCoeffs::from_settings(&peq_of(filters), 48_000),
            ..ChainCoeffs::BYPASS
        }
    }

    /// Setting a filter to 0 dB used to shift the filters after it into its state slot (a
    /// 20 Hz Q4 peak inheriting a 3 kHz peak's state thumps for hundreds of ms).
    #[test]
    fn peq_edit_keeps_each_filter_state() {
        let a = pk(3000.0, 4.0, 2.0);
        let b = pk(20.0, 6.0, 4.0);
        let dev = switch_deviation(
            &[
                peq_chain(vec![a, b]),
                peq_chain(vec![pk(3000.0, 0.0, 2.0), b]),
            ],
            0.3,
            25,
        );
        assert!(dev < 1e-3, "edit: deviation {dev}");
    }

    #[test]
    fn peq_delete_moves_states_with_their_filters() {
        let a = pk(3000.0, 4.0, 2.0);
        let b = pk(20.0, 6.0, 4.0);
        let c = PeqFilter {
            kind: FilterKind::LowShelf,
            freq_hz: 80.0,
            gain_db: 3.0,
            q: 0.7,
        };
        let dev = switch_deviation(
            &[peq_chain(vec![a, b, c]), peq_chain(vec![b, c])],
            0.3,
            25,
        );
        assert!(dev < 1e-3, "delete: deviation {dev}");
    }

    /// A graphic-EQ band switched off and back on later must not resume with the memory it
    /// had when it was switched off.
    #[test]
    fn graphic_eq_band_reenabled_starts_clean() {
        let eq_chain = |db: f32| {
            let mut eq = EqSettings {
                enabled: true,
                ..Default::default()
            };
            eq.bands_db[1] = db;
            // Another band keeps the EQ active throughout (no full reset on re-enable).
            eq.bands_db[7] = -1.0;
            ChainCoeffs {
                eq: EqCoeffs::from_settings(&eq, 48_000),
                ..ChainCoeffs::BYPASS
            }
        };
        let dev = switch_deviation(&[eq_chain(6.0), eq_chain(0.0), eq_chain(0.5)], 2.0, 25);
        // ~3.6e-4 with a clean start; resuming the stale +6 dB state gives ~5e-3.
        assert!(dev < 2e-3, "deviation {dev}");
    }

    /// Throughput of the full chain (10 bands + 20 PEQ filters + crossfeed, stereo).
    /// `cargo test --release -p lrc_player_adapters_audio measure_chain_cost -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn measure_chain_cost() {
        use super::super::crossfeed::{Crossfeed, CrossfeedLevel};
        use super::super::peq::PeqFilter;
        let fs = 48_000;
        let mut eq = EqSettings {
            enabled: true,
            ..Default::default()
        };
        eq.bands_db = [3.0; EQ_BANDS];
        let peq = ParametricEq {
            enabled: true,
            preamp_db: -3.0,
            filters: (0..20)
                .map(|i| PeqFilter {
                    kind: FilterKind::Peak,
                    freq_hz: 30.0 * 1.4f32.powi(i),
                    gain_db: 2.0,
                    q: 1.0,
                })
                .collect(),
            ..Default::default()
        };
        let xf = Crossfeed {
            enabled: true,
            level: CrossfeedLevel::Medium,
        };
        let t = std::time::Instant::now();
        let hr = auto_headroom_db(&eq, &peq, fs);
        let t_headroom = t.elapsed();
        let mut st = ChainState::new();
        st.set(ChainCoeffs {
            eq: EqCoeffs::from_settings(&eq, fs),
            peq: PeqCoeffs::from_settings(&peq, fs),
            xfeed: CrossfeedCoeffs::new(&xf, fs, 2),
            headroom: db_to_linear(hr),
            ..ChainCoeffs::BYPASS
        });
        let frames = fs as usize * 10;
        let mut buf: Vec<f32> = (0..frames * 2)
            .map(|i| ((i as f32) * 0.001).sin() * 0.1)
            .collect();
        let t = std::time::Instant::now();
        for f in buf.chunks_exact_mut(2) {
            st.process_frame(f);
        }
        let el = t.elapsed();
        println!(
            "chain: {:.1} ns/frame, {:.3}% of one core for 48 kHz stereo; headroom calc {:?} ({hr:.2} dB); {}",
            el.as_nanos() as f64 / frames as f64,
            el.as_secs_f64() / 10.0 * 100.0,
            t_headroom,
            buf[123]
        );
    }
}
