//! Parametric EQ: user-defined RBJ-cookbook biquads (peak, shelves, low/high-pass), up to
//! [`PEQ_MAX_FILTERS`], with its own preamp; plus a parser and a writer for the Equalizer
//! APO / AutoEq `ParametricEQ.txt` format. Runs after (in series with) the 10-band graphic EQ.
//!
//! **Channels.** In [`PeqChannelMode::Linked`] (the default) one filter set and preamp apply to
//! every output channel. In [`PeqChannelMode::Separate`] the main `preamp_db`/`filters` are the
//! LEFT channel's and [`ParametricEq::right`] is the RIGHT channel's: output channel 0 = L,
//! channel 1 = R; a mono output and every channel from 2 up use the left set.

use anyhow::{anyhow, bail, Result};

use super::dsp::{db_to_linear, BiquadCoeffs, ANTI_DENORMAL, EQ_MAX_CHANNELS};

/// Maximum number of filters processed (extra filters are ignored).
pub const PEQ_MAX_FILTERS: usize = 20;

/// Gain range of a filter and of the PEQ preamp (dB).
pub const PEQ_MAX_GAIN_DB: f32 = 30.0;

/// Biquad type of a parametric-EQ filter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FilterKind {
    #[default]
    Peak,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
}

/// One parametric-EQ filter. `gain_db` is ignored by the pass filters; `q` is the RBJ Q (for
/// shelves: the shelf Q, 0.7071 = slope 1, the steepest without overshoot).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeqFilter {
    pub kind: FilterKind,
    pub freq_hz: f32,
    pub gain_db: f32,
    pub q: f32,
}

/// How the parametric EQ maps onto the output channels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PeqChannelMode {
    /// One filter set (`ParametricEq::preamp_db` / `filters`) for every channel.
    #[default]
    Linked,
    /// `preamp_db` / `filters` for the left channel (and mono / channels >= 2),
    /// `ParametricEq::right` for the right channel (output channel 1).
    Separate,
}

/// One side of a stereo pair (output channel 0 = left, 1 = right).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PeqSide {
    #[default]
    Left,
    Right,
}

/// The filter set and preamp of one channel.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PeqChannel {
    /// Preamp in dB (clamped to ±30).
    pub preamp_db: f32,
    pub filters: Vec<PeqFilter>,
}

/// User-facing parametric EQ. Only the first [`PEQ_MAX_FILTERS`] filters (per channel) are
/// used; the engine converts this into fixed-size coefficient arrays (no allocation in the
/// audio callback). See the module docs for the channel mapping.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParametricEq {
    pub enabled: bool,
    /// Preamp in dB (clamped to ±30). Left channel in [`PeqChannelMode::Separate`].
    pub preamp_db: f32,
    /// Left channel in [`PeqChannelMode::Separate`].
    pub filters: Vec<PeqFilter>,
    pub channel_mode: PeqChannelMode,
    /// Right channel (used only in [`PeqChannelMode::Separate`]).
    pub right: PeqChannel,
}

const DEFAULT_Q: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// Precomputed filter set of one channel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PeqSetCoeffs {
    /// Linear preamp gain.
    pub(crate) preamp: f32,
    /// `filters[i]` is the user's filter `i` (identity when it does nothing).
    pub(crate) filters: [BiquadCoeffs; PEQ_MAX_FILTERS],
    /// Bit i set => `filters[i]` is not identity and must be processed. Filters stay at the
    /// user's index (not packed to the front), so after an edit every filter keeps its state
    /// slot.
    pub(crate) mask: u32,
    /// Type and frequency (Hz) of `filters[i]` where the mask is set, to tell an edited filter
    /// from another one (see [`PeqState::remap`]).
    design: [(FilterKind, f32); PEQ_MAX_FILTERS],
}

/// Precomputed parametric EQ (computed off the realtime thread, sent by value).
/// `sets[0]` is the left (or linked) set, `sets[1]` the right one (a copy of `sets[0]` when
/// linked), so the renderer picks a set per channel without branching on the mode.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PeqCoeffs {
    pub(crate) active: bool,
    pub(crate) sets: [PeqSetCoeffs; 2],
}

fn sanitize(v: f32, lo: f32, hi: f32, default: f32) -> f32 {
    if v.is_finite() {
        v.clamp(lo, hi)
    } else {
        default
    }
}

impl PeqFilter {
    /// Filter with sanitized parameters (finite, in range).
    pub(crate) fn sanitized(&self) -> PeqFilter {
        PeqFilter {
            kind: self.kind,
            freq_hz: sanitize(self.freq_hz, 1.0, 100_000.0, 1000.0),
            gain_db: sanitize(self.gain_db, -PEQ_MAX_GAIN_DB, PEQ_MAX_GAIN_DB, 0.0),
            q: sanitize(self.q, 0.025, 40.0, DEFAULT_Q),
        }
    }

    pub(crate) fn coeffs(&self, sample_rate: u32) -> BiquadCoeffs {
        let f = self.sanitized();
        BiquadCoeffs::design(f.kind, sample_rate, f.freq_hz, f.gain_db, f.q)
    }
}

impl PeqSide {
    /// Output channel index of this side (0 = left, 1 = right).
    pub fn channel_index(self) -> usize {
        match self {
            PeqSide::Left => 0,
            PeqSide::Right => 1,
        }
    }

    /// The other side.
    pub fn other(self) -> PeqSide {
        match self {
            PeqSide::Left => PeqSide::Right,
            PeqSide::Right => PeqSide::Left,
        }
    }
}

impl ParametricEq {
    /// The sides whose filter sets differ: just `Left` when linked, else both.
    pub fn sides(&self) -> &'static [PeqSide] {
        match self.channel_mode {
            PeqChannelMode::Linked => &[PeqSide::Left],
            PeqChannelMode::Separate => &[PeqSide::Left, PeqSide::Right],
        }
    }

    /// Preamp (dB) and filters that apply to `side` (the main set when linked).
    pub fn channel_ref(&self, side: PeqSide) -> (f32, &[PeqFilter]) {
        if self.channel_mode == PeqChannelMode::Separate && side == PeqSide::Right {
            (self.right.preamp_db, &self.right.filters)
        } else {
            (self.preamp_db, &self.filters)
        }
    }

    /// Owned copy of [`ParametricEq::channel_ref`].
    pub fn channel(&self, side: PeqSide) -> PeqChannel {
        let (preamp_db, filters) = self.channel_ref(side);
        PeqChannel {
            preamp_db,
            filters: filters.to_vec(),
        }
    }

    /// Replaces the set that applies to `side` (the main set when linked, so in
    /// [`PeqChannelMode::Linked`] both sides edit the same set).
    pub fn set_channel(&mut self, side: PeqSide, ch: PeqChannel) {
        if self.channel_mode == PeqChannelMode::Separate && side == PeqSide::Right {
            self.right = ch;
        } else {
            self.preamp_db = ch.preamp_db;
            self.filters = ch.filters;
        }
    }

    /// Preamp in dB of `side` as applied (sanitized).
    pub(crate) fn preamp_db_sanitized(&self, side: PeqSide) -> f32 {
        sanitize(self.channel_ref(side).0, -PEQ_MAX_GAIN_DB, PEQ_MAX_GAIN_DB, 0.0)
    }

    /// The filters of `side` that are processed.
    pub(crate) fn used_filters(&self, side: PeqSide) -> &[PeqFilter] {
        let f = self.channel_ref(side).1;
        &f[..f.len().min(PEQ_MAX_FILTERS)]
    }
}

impl PeqSetCoeffs {
    pub(crate) const BYPASS: PeqSetCoeffs = PeqSetCoeffs {
        preamp: 1.0,
        filters: [BiquadCoeffs::IDENTITY; PEQ_MAX_FILTERS],
        mask: 0,
        design: [(FilterKind::Peak, 0.0); PEQ_MAX_FILTERS],
    };

    fn from_settings(eq: &ParametricEq, side: PeqSide, sample_rate: u32) -> Self {
        let mut c = Self::BYPASS;
        for (i, f) in eq.used_filters(side).iter().enumerate() {
            let b = f.coeffs(sample_rate);
            c.filters[i] = b;
            if b != BiquadCoeffs::IDENTITY {
                c.mask |= 1 << i;
                c.design[i] = (f.kind, f.sanitized().freq_hz);
            }
        }
        let pre_db = eq.preamp_db_sanitized(side);
        c.preamp = if pre_db.abs() < 1.0e-3 {
            1.0
        } else {
            db_to_linear(pre_db)
        };
        c
    }

    /// Filter `i` of `self` can go on with the memory of filter `i` of `old`: the same type at
    /// about the same frequency. Further apart, starting from silence disturbs the output less
    /// than the other filter's memory (compared numerically; it turns at a ratio of 1.5 to 2).
    fn continues(&self, old: &PeqSetCoeffs, i: usize) -> bool {
        const MAX_RATIO: f32 = 1.5;
        let ((kind, f), (old_kind, old_f)) = (self.design[i], old.design[i]);
        self.mask & old.mask & (1 << i) != 0
            && kind == old_kind
            && f.max(old_f) <= f.min(old_f) * MAX_RATIO
    }

    /// Changes the signal (filters or a preamp).
    pub(crate) fn active(&self) -> bool {
        self.mask != 0 || self.preamp != 1.0
    }

    /// The non-identity filters, in processing order.
    pub(crate) fn used(&self) -> impl Iterator<Item = &BiquadCoeffs> + '_ {
        self.filters
            .iter()
            .enumerate()
            .filter(|(i, _)| self.mask & (1 << i) != 0)
            .map(|(_, b)| b)
    }
}

impl PeqCoeffs {
    pub(crate) const BYPASS: PeqCoeffs = PeqCoeffs {
        active: false,
        sets: [PeqSetCoeffs::BYPASS; 2],
    };

    pub(crate) fn from_settings(eq: &ParametricEq, sample_rate: u32) -> Self {
        if !eq.enabled {
            return Self::BYPASS;
        }
        let left = PeqSetCoeffs::from_settings(eq, PeqSide::Left, sample_rate);
        let right = match eq.channel_mode {
            PeqChannelMode::Linked => left,
            PeqChannelMode::Separate => PeqSetCoeffs::from_settings(eq, PeqSide::Right, sample_rate),
        };
        PeqCoeffs {
            // Active if either channel changes the signal.
            active: left.active() || right.active(),
            sets: [left, right],
        }
    }

    /// The set output channel `ch` uses (1 = right, everything else left).
    #[inline]
    pub(crate) fn set_for(&self, ch: usize) -> &PeqSetCoeffs {
        &self.sets[usize::from(ch == 1)]
    }

    /// The set of `side`.
    pub(crate) fn side(&self, side: PeqSide) -> &PeqSetCoeffs {
        &self.sets[side.channel_index()]
    }

    /// Some channel has filters to run.
    #[inline]
    pub(crate) fn has_filters(&self) -> bool {
        (self.sets[0].mask | self.sets[1].mask) != 0
    }
}

/// Per-channel filter state of the parametric EQ (fixed size, `Copy`).
#[derive(Clone, Copy)]
pub(crate) struct PeqState {
    state: [[[f64; 2]; PEQ_MAX_FILTERS]; EQ_MAX_CHANNELS],
}

impl PeqState {
    pub(crate) fn new() -> Self {
        Self {
            state: [[[0.0; 2]; PEQ_MAX_FILTERS]; EQ_MAX_CHANNELS],
        }
    }

    pub(crate) fn reset(&mut self) {
        self.state = [[[0.0; 2]; PEQ_MAX_FILTERS]; EQ_MAX_CHANNELS];
    }

    /// Carries the filter memories over a switch from `old` to `new` coefficients, so neither an
    /// edit nor a switch to another preset hands a filter another filter's state (a
    /// low-frequency filter given a high-frequency filter's memory thumps for hundreds of ms).
    /// Per set, a filter of `new` keeps the state of:
    /// 1. the same slot, if the filter there is unchanged;
    /// 2. else an unclaimed slot of `old` with identical coefficients (a filter that moved,
    ///    e.g. after deleting one before it);
    /// 3. else its own slot if that held the same type at about the same frequency (the same
    ///    filter, edited: the crossfade covers it);
    /// 4. else nothing: a filter that was off, or replaces an unrelated one, starts from a
    ///    clean state.
    ///
    /// Allocation-free, at most 20x20 coefficient compares per set; called only on a chain
    /// switch.
    pub(crate) fn remap(&mut self, old: &PeqCoeffs, new: &PeqCoeffs) {
        // Source slot of every new slot, per set (NONE = zero the state).
        const NONE: u8 = u8::MAX;
        let mut maps = [[NONE; PEQ_MAX_FILTERS]; 2];
        for (set, map) in maps.iter_mut().enumerate() {
            let (o, n) = (&old.sets[set], &new.sets[set]);
            let mut claimed = 0u32;
            let mut rest = n.mask;
            let mut m = n.mask & o.mask;
            while m != 0 {
                let j = m.trailing_zeros() as usize;
                m &= m - 1;
                if o.filters[j] == n.filters[j] {
                    map[j] = j as u8;
                    claimed |= 1 << j;
                    rest &= !(1 << j);
                }
            }
            while rest != 0 {
                let j = rest.trailing_zeros() as usize;
                rest &= rest - 1;
                let mut cand = o.mask & !claimed;
                while cand != 0 {
                    let k = cand.trailing_zeros() as usize;
                    cand &= cand - 1;
                    if o.filters[k] == n.filters[j] {
                        map[j] = k as u8;
                        claimed |= 1 << k;
                        break;
                    }
                }
                if map[j] == NONE && n.continues(o, j) {
                    map[j] = j as u8;
                }
            }
        }
        for (ch, states) in self.state.iter_mut().enumerate() {
            let map = &maps[usize::from(ch == 1)];
            let prev = *states;
            for (s, &src) in states.iter_mut().zip(map.iter()) {
                *s = if src == NONE {
                    [0.0; 2]
                } else {
                    prev[src as usize]
                };
            }
        }
    }

    /// Filters one sample of channel `ch` with that channel's set (preamp NOT applied here).
    #[inline]
    pub(crate) fn process(&mut self, c: &PeqCoeffs, ch: usize, x: f64) -> f64 {
        let set = c.set_for(ch);
        if ch >= EQ_MAX_CHANNELS || set.mask == 0 {
            return x;
        }
        let mut y = x + ANTI_DENORMAL;
        let states = &mut self.state[ch];
        let mut mask = set.mask;
        while mask != 0 {
            let i = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            y = set.filters[i].tick(&mut states[i], y);
        }
        y
    }
}

// ----- AutoEq / Equalizer APO parser and writer --------------------------------------------

/// Result of [`parse_apo`].
#[derive(Clone, Debug, PartialEq)]
pub struct ApoImport {
    /// The settings that apply to the left and right channels (`enabled`).
    pub eq: ParametricEq,
    /// Lines whose content was not (or not fully) taken over: other channels, unsupported
    /// filter types and unsupported commands. `OFF` filters, comments and free text do not
    /// count.
    pub skipped: usize,
}

/// Equalizer APO commands that change the sound (or select what does) but have no counterpart
/// here. Anything else that is not recognised is free text (REW writes such header lines).
const APO_UNSUPPORTED_COMMANDS: [&str; 13] = [
    "graphiceq",
    "convolution",
    "copy",
    "include",
    "delay",
    "device",
    "stage",
    "if",
    "elseif",
    "else",
    "eval",
    "loudnesscorrection",
    "vstplugin",
];

/// Parses the Equalizer APO / AutoEq `ParametricEQ.txt` format; see [`parse_apo`], which also
/// tells how much of the text was skipped. Unlike it, this fails when there is no active
/// filter, even if there is a preamp.
pub fn parse_autoeq(text: &str) -> Result<ParametricEq> {
    let ApoImport { eq, skipped } = parse_apo(text)?;
    if eq.filters.is_empty() && eq.right.filters.is_empty() {
        return Err(no_filters_error(skipped));
    }
    Ok(eq)
}

/// Parses the Equalizer APO / AutoEq `ParametricEQ.txt` format:
///
/// ```text
/// Preamp: -6.2 dB
/// Filter 1: ON PK Fc 105 Hz Gain 4.2 dB Q 0.70
/// Filter 2: ON LSC Fc 105 Hz Gain 2.0 dB Q 0.70
/// Filter 3: OFF HSC Fc 10000 Hz Gain -3.0 dB Q 0.70
/// ```
///
/// Supported types: `PK`/`PEQ` (peak), `LSC`/`LS` and `HSC`/`HS` (shelves, with `Q x`, an
/// optional slope `LSC 6 dB ...` or the default slope 1 i.e. Q 0.7071), `LP`/`LPQ` and
/// `HP`/`HPQ` (Q optional, default 0.7071). A peak's bandwidth may be given as `BW Oct x`
/// instead of `Q`. Frequencies accept `Hz` or `kHz`. Several `Preamp:` lines add up.
///
/// `Channel:` selects the channels the following lines apply to, until the next one (initially
/// all): `L`/`1`, `R`/`2`, `all` or a list. A side gets everything that selected it, in file
/// order. The result is [`PeqChannelMode::Linked`] when both sides end up equal, else
/// [`PeqChannelMode::Separate`].
///
/// `OFF` filters, comments (`#`, `;`, `//`) and free text are ignored; other content that
/// cannot be applied is counted in [`ApoImport::skipped`]. Fails when nothing applies to L or
/// R (no active filter, and no preamp either or only next to skipped lines), on a malformed
/// active filter (with its line number), or when a side has more than [`PEQ_MAX_FILTERS`]
/// active filters.
pub fn parse_apo(text: &str) -> Result<ApoImport> {
    let mut sides = [PeqChannel::default(), PeqChannel::default()];
    let mut selected = [true; 2];
    let mut has_preamp = false;
    let mut skipped = 0;
    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw.trim().trim_start_matches('\u{feff}');
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with(';')
            || line.starts_with("//")
        {
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let reaches_us = selected != [false; 2];
        if key == "channel" {
            let all_known;
            (selected, all_known) = parse_channels(rest);
            skipped += usize::from(!all_known);
        } else if key == "preamp" {
            if !reaches_us {
                skipped += 1;
                continue;
            }
            let v = parse_db_value(rest)
                .ok_or_else(|| anyhow!("line {line_no}: invalid preamp {:?}", rest.trim()))?;
            has_preamp = true;
            for (side, _) in sides.iter_mut().zip(selected).filter(|(_, on)| *on) {
                side.preamp_db += v;
            }
        } else if key == "filter" || key.starts_with("filter ") {
            match parse_filter(rest) {
                Ok(FilterLine::Off) => {}
                Ok(FilterLine::Unsupported) => skipped += 1,
                // Another channel's filter, whether we understand it or not.
                _ if !reaches_us => skipped += 1,
                Ok(FilterLine::On(f)) => {
                    for (side, _) in sides.iter_mut().zip(selected).filter(|(_, on)| *on) {
                        side.filters.push(f);
                    }
                }
                Err(e) => bail!("line {line_no}: {e}"),
            }
        } else if APO_UNSUPPORTED_COMMANDS.contains(&key.as_str()) {
            let no_op = key == "device" && rest.trim().eq_ignore_ascii_case("all");
            skipped += usize::from(!no_op);
        }
    }
    let [left, right] = sides;
    if left.filters.is_empty() && right.filters.is_empty() && (!has_preamp || skipped > 0) {
        return Err(no_filters_error(skipped));
    }
    let linked = left.filters == right.filters && (left.preamp_db - right.preamp_db).abs() < 1.0e-4;
    for (ch, name) in [(&left, "left"), (&right, "right")] {
        if ch.filters.len() > PEQ_MAX_FILTERS {
            let side = if linked { String::new() } else { format!(" for the {name} channel") };
            bail!(
                "too many active filters{side} ({} > {PEQ_MAX_FILTERS})",
                ch.filters.len()
            );
        }
    }
    let eq = ParametricEq {
        enabled: true,
        preamp_db: left.preamp_db,
        filters: left.filters,
        channel_mode: if linked { PeqChannelMode::Linked } else { PeqChannelMode::Separate },
        right: if linked { PeqChannel::default() } else { right },
    };
    Ok(ApoImport { eq, skipped })
}

fn no_filters_error(skipped: usize) -> anyhow::Error {
    let note = match skipped {
        0 => String::new(),
        n => format!("; unsupported lines skipped: {n}"),
    };
    anyhow!(
        "no active filters found (expected lines like \
         \"Filter 1: ON PK Fc 105 Hz Gain 4.2 dB Q 0.70\"{note})"
    )
}

/// The value of a `Channel:` line: which of L/R it selects, and whether every name in it is
/// one of ours.
fn parse_channels(list: &str) -> ([bool; 2], bool) {
    let mut selected = [false; 2];
    let mut all_known = true;
    let mut names = 0;
    for name in list.split(|c: char| c.is_whitespace() || c == ',').filter(|n| !n.is_empty()) {
        names += 1;
        match name.to_ascii_lowercase().as_str() {
            "all" => selected = [true; 2],
            "l" | "1" => selected[0] = true,
            "r" | "2" => selected[1] = true,
            _ => all_known = false,
        }
    }
    (selected, all_known && names > 0)
}

/// Writes `eq` in the format [`parse_apo`] reads (and Equalizer APO applies): plain lines when
/// linked (after `Channel: all` if there is only a preamp), a `Channel: L` and a `Channel: R`
/// section when separate. Values are written in full
/// precision, as applied (clamped to the engine's ranges, at most [`PEQ_MAX_FILTERS`] filters
/// per side). The format has no counterpart for [`ParametricEq::enabled`], which is ignored,
/// nor for the (unused) gain of a pass filter.
pub fn write_apo(eq: &ParametricEq) -> String {
    let mut out = String::new();
    match eq.channel_mode {
        PeqChannelMode::Linked => {
            // Marks a preamp-only file as complete (an import may take one for a broken file).
            if eq.used_filters(PeqSide::Left).is_empty() {
                out += "Channel: all\n";
            }
            write_apo_side(&mut out, eq, PeqSide::Left)
        }
        PeqChannelMode::Separate => {
            for (side, name) in [(PeqSide::Left, "L"), (PeqSide::Right, "R")] {
                out += &format!("Channel: {name}\n");
                write_apo_side(&mut out, eq, side);
            }
            // Whatever is included after this file applies to every channel again.
            out += "Channel: all\n";
        }
    }
    out
}

fn write_apo_side(out: &mut String, eq: &ParametricEq, side: PeqSide) {
    // `Display` of f32 is the shortest text that parses back to the same value. (+ 0.0: no "-0")
    *out += &format!("Preamp: {} dB\n", eq.preamp_db_sanitized(side) + 0.0);
    for (i, f) in eq.used_filters(side).iter().enumerate() {
        let PeqFilter { kind, freq_hz, gain_db, q } = f.sanitized();
        let gain = format!(" Gain {} dB", gain_db + 0.0);
        let (ty, gain) = match kind {
            FilterKind::Peak => ("PK", gain.as_str()),
            FilterKind::LowShelf => ("LSC", gain.as_str()),
            FilterKind::HighShelf => ("HSC", gain.as_str()),
            FilterKind::LowPass => ("LPQ", ""),
            FilterKind::HighPass => ("HPQ", ""),
        };
        *out += &format!("Filter {}: ON {ty} Fc {freq_hz} Hz{gain} Q {q}\n", i + 1);
    }
}

/// "-6.2 dB" / "-6.2dB" / "-6.2".
fn parse_db_value(s: &str) -> Option<f32> {
    let t = s.trim();
    let lower = t.to_ascii_lowercase();
    let num = lower.strip_suffix("db").unwrap_or(&lower).trim();
    num.parse::<f32>().ok().filter(|v| v.is_finite())
}

fn num(tok: Option<&str>, what: &str) -> Result<f32> {
    let t = tok.ok_or_else(|| anyhow!("missing value after {what}"))?;
    let lower = t.to_ascii_lowercase();
    let t = lower
        .strip_suffix("khz")
        .map(|s| (s, 1000.0))
        .or_else(|| lower.strip_suffix("hz").map(|s| (s, 1.0)))
        .or_else(|| lower.strip_suffix("db").map(|s| (s, 1.0)))
        .unwrap_or((&lower, 1.0));
    let v =
        t.0.parse::<f32>()
            .map_err(|_| anyhow!("invalid {what} value {t:?}", t = t.0))?;
    if !v.is_finite() {
        bail!("invalid {what} value");
    }
    Ok(v * t.1)
}

/// Content of a `Filter N:` line.
enum FilterLine {
    On(PeqFilter),
    /// `OFF`, or `ON None` (how REW writes an unused slot).
    Off,
    /// A filter type we do not have.
    Unsupported,
}

/// Parses the part after "Filter N:".
fn parse_filter(rest: &str) -> Result<FilterLine> {
    let toks: Vec<&str> = rest.split_whitespace().collect();
    let mut i = 0;
    match toks.first().map(|t| t.to_ascii_uppercase()) {
        Some(t) if t == "ON" => i += 1,
        Some(t) if t == "OFF" => return Ok(FilterLine::Off),
        _ => {}
    }
    let Some(ty) = toks.get(i).map(|t| t.to_ascii_uppercase()) else {
        bail!("missing filter type");
    };
    i += 1;
    let kind = match ty.as_str() {
        "PK" | "PEQ" | "MODAL" => FilterKind::Peak,
        "LS" | "LSC" | "LSQ" => FilterKind::LowShelf,
        "HS" | "HSC" | "HSQ" => FilterKind::HighShelf,
        "LP" | "LPQ" => FilterKind::LowPass,
        "HP" | "HPQ" => FilterKind::HighPass,
        "NONE" => return Ok(FilterLine::Off),
        _ => return Ok(FilterLine::Unsupported),
    };
    // Optional shelf slope right after the type: "LSC 6 dB" / "LS 12dB".
    let mut slope_db: Option<f32> = None;
    if let Some(t) = toks.get(i) {
        let lower = t.to_ascii_lowercase();
        let n = lower.strip_suffix("db").unwrap_or(&lower);
        if let Ok(v) = n.parse::<f32>() {
            slope_db = Some(v);
            i += 1;
            if toks.get(i).is_some_and(|t| t.eq_ignore_ascii_case("db")) {
                i += 1;
            }
        }
    }
    let (mut fc, mut gain, mut q, mut bw) = (None, None, None, None);
    while i < toks.len() {
        let key = toks[i].to_ascii_lowercase();
        i += 1;
        match key.as_str() {
            "fc" => {
                let mut v = num(toks.get(i).copied(), "Fc")?;
                i += 1;
                match toks.get(i).map(|t| t.to_ascii_lowercase()) {
                    Some(u) if u == "hz" => i += 1,
                    Some(u) if u == "khz" => {
                        v *= 1000.0;
                        i += 1;
                    }
                    _ => {}
                }
                fc = Some(v);
            }
            "gain" => {
                gain = Some(num(toks.get(i).copied(), "Gain")?);
                i += 1;
                if toks.get(i).is_some_and(|t| t.eq_ignore_ascii_case("db")) {
                    i += 1;
                }
            }
            "q" => {
                q = Some(num(toks.get(i).copied(), "Q")?);
                i += 1;
            }
            "bw" => {
                // "BW Oct 1.0"
                if toks.get(i).is_some_and(|t| t.eq_ignore_ascii_case("oct")) {
                    i += 1;
                }
                bw = Some(num(toks.get(i).copied(), "BW")?);
                i += 1;
            }
            _ => {}
        }
    }
    let fc = fc.ok_or_else(|| anyhow!("{ty} filter without Fc"))?;
    if fc <= 0.0 {
        bail!("{ty} filter with non-positive Fc {fc}");
    }
    let needs_gain = matches!(
        kind,
        FilterKind::Peak | FilterKind::LowShelf | FilterKind::HighShelf
    );
    let gain = match gain {
        Some(g) => g,
        None if needs_gain => bail!("{ty} filter without Gain"),
        None => 0.0,
    };
    let q = match (q, bw, slope_db) {
        (Some(q), _, _) => q,
        (None, Some(bw), _) if bw > 0.0 => {
            let p = 2f32.powf(bw);
            p.sqrt() / (p - 1.0)
        }
        (None, _, Some(s)) if needs_gain && kind != FilterKind::Peak && s > 0.0 => {
            shelf_q_from_slope(gain, (s / 12.0).min(1.0))
        }
        _ => DEFAULT_Q,
    };
    if q <= 0.0 {
        bail!("{ty} filter with non-positive Q {q}");
    }
    Ok(FilterLine::On(PeqFilter {
        kind,
        freq_hz: fc,
        gain_db: gain,
        q,
    }))
}

/// RBJ shelf slope S (1 = steepest monotonic) -> equivalent Q.
fn shelf_q_from_slope(gain_db: f32, s: f32) -> f32 {
    let a = 10f32.powf(gain_db / 40.0);
    let inv_q2 = (a + 1.0 / a) * (1.0 / s - 1.0) + 2.0;
    if inv_q2 > 0.0 {
        1.0 / inv_q2.sqrt()
    } else {
        DEFAULT_Q
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real AutoEq result (Sennheiser HD 650, oratory1990 target), Equalizer APO format.
    const AUTOEQ_SAMPLE: &str = "\
Preamp: -6.4 dB
Filter 1: ON LSC Fc 105 Hz Gain 5.5 dB Q 0.70
Filter 2: ON PK Fc 61 Hz Gain -0.9 dB Q 0.69
Filter 3: ON PK Fc 2153 Hz Gain 3.2 dB Q 1.63
Filter 4: ON PK Fc 5523 Hz Gain -2.3 dB Q 3.85
Filter 5: ON PK Fc 3255 Hz Gain -1.7 dB Q 3.73
Filter 6: ON PK Fc 147 Hz Gain -0.7 dB Q 1.73
Filter 7: ON PK Fc 1186 Hz Gain -0.4 dB Q 2.66
Filter 8: ON PK Fc 8214 Hz Gain 1.5 dB Q 3.88
Filter 9: ON HSC Fc 10000 Hz Gain -1.4 dB Q 0.70
Filter 10: ON PK Fc 19693 Hz Gain -4.7 dB Q 0.40
";

    #[test]
    fn parses_autoeq_sample() {
        let eq = parse_autoeq(AUTOEQ_SAMPLE).unwrap();
        assert!(eq.enabled);
        assert_eq!(eq.preamp_db, -6.4);
        assert_eq!(eq.filters.len(), 10);
        assert_eq!(
            eq.filters[0],
            PeqFilter {
                kind: FilterKind::LowShelf,
                freq_hz: 105.0,
                gain_db: 5.5,
                q: 0.70
            }
        );
        assert_eq!(
            eq.filters[2],
            PeqFilter {
                kind: FilterKind::Peak,
                freq_hz: 2153.0,
                gain_db: 3.2,
                q: 1.63
            }
        );
        assert_eq!(eq.filters[8].kind, FilterKind::HighShelf);
        assert_eq!(eq.filters[9].freq_hz, 19693.0);
    }

    #[test]
    fn parser_handles_variants_comments_and_off_filters() {
        let text = "\
# headphone EQ
; another comment
Device: Speakers
Preamp: -3 dB
Preamp: -1.5dB
Filter 1: OFF PK Fc 100 Hz Gain 9 dB Q 1
Filter 2: ON PEQ Fc 1 kHz Gain -2 dB Q 2
Filter 3: ON LS Fc 80 Hz Gain 4 dB
Filter 4: ON HPQ Fc 20 Hz Q 0.5
Filter 5: ON LP Fc 18000 Hz
Filter 6: ON NO Fc 50 Hz
Filter 7: ON PK Fc 300 Hz Gain 1 dB BW Oct 1.0
Filter 8: ON HSC 6 dB Fc 8000 Hz Gain -4 dB
Filter: ON PK Fc 440 Hz Gain 1 dB Q 4
something unknown
";
        let eq = parse_autoeq(text).unwrap();
        assert_eq!(eq.preamp_db, -4.5);
        let kinds: Vec<FilterKind> = eq.filters.iter().map(|f| f.kind).collect();
        assert_eq!(
            kinds,
            vec![
                FilterKind::Peak,
                FilterKind::LowShelf,
                FilterKind::HighPass,
                FilterKind::LowPass,
                FilterKind::Peak,
                FilterKind::HighShelf,
                FilterKind::Peak,
            ]
        );
        assert_eq!(eq.filters[0].freq_hz, 1000.0);
        assert_eq!(eq.filters[1].q, DEFAULT_Q);
        assert_eq!(eq.filters[2].q, 0.5);
        assert_eq!(eq.filters[3].q, DEFAULT_Q);
        // One octave bandwidth ~ Q 1.414.
        assert!((eq.filters[4].q - 1.414).abs() < 0.01);
        // Half slope (6 dB/oct) -> shallower than Q 0.7071.
        assert!(eq.filters[5].q < 0.6);
    }

    #[test]
    fn parser_errors_are_clear() {
        let e = parse_autoeq("Preamp: -3 dB\n# nothing\n").unwrap_err();
        assert!(e.to_string().contains("no active filters"), "{e}");
        let e = parse_autoeq("Filter 1: OFF PK Fc 100 Hz Gain 1 dB Q 1\n").unwrap_err();
        assert!(e.to_string().contains("no active filters"), "{e}");
        let e = parse_autoeq("").unwrap_err();
        assert!(e.to_string().contains("no active filters"), "{e}");
        let e = parse_autoeq("Filter 1: ON PK Gain 1 dB Q 1\n").unwrap_err();
        assert!(
            e.to_string().contains("line 1") && e.to_string().contains("Fc"),
            "{e}"
        );
        let e = parse_autoeq("\nFilter 1: ON PK Fc abc Hz Gain 1 dB Q 1\n").unwrap_err();
        assert!(e.to_string().contains("line 2"), "{e}");
        let e = parse_autoeq("Filter 1: ON PK Fc 100 Hz Q 1\n").unwrap_err();
        assert!(e.to_string().contains("Gain"), "{e}");
        let many: String = (1..=21)
            .map(|i| format!("Filter {i}: ON PK Fc {} Hz Gain 1 dB Q 1\n", 100 * i))
            .collect();
        let e = parse_autoeq(&many).unwrap_err();
        assert!(e.to_string().contains("too many"), "{e}");
    }

    #[test]
    fn channel_sections_go_to_their_own_side() {
        let text = "\
Channel: L
Preamp: -3 dB
Filter 1: ON PK Fc 100 Hz Gain 3 dB Q 1
Channel: R
Preamp: -5 dB
Filter 1: ON PK Fc 200 Hz Gain -4 dB Q 2
";
        let eq = parse_autoeq(text).unwrap();
        assert_eq!(eq.channel_mode, PeqChannelMode::Separate);
        assert_eq!((eq.preamp_db, eq.right.preamp_db), (-3.0, -5.0));
        assert_eq!(eq.filters, [pk_q(100.0, 3.0, 1.0)]);
        assert_eq!(eq.right.filters, [pk_q(200.0, -4.0, 2.0)]);
    }

    #[test]
    fn channel_selection_rules() {
        let pk = |f: f32| format!("Filter: ON PK Fc {f} Hz Gain 1 dB Q 1\n");
        let freqs = |f: &[PeqFilter]| f.iter().map(|f| f.freq_hz).collect::<Vec<_>>();
        // Everything before the first Channel line is for both; a selection holds until the next
        // one; 1/2, lists and any case work; the order is the file's; preamps add up per side.
        let text = format!(
            "Preamp: -1 dB\n{}channel: r\nPreamp: -2 dB\n{}CHANNEL: 1\n{}{}Channel: l, R\n{}Channel: ALL\n{}Preamp: -4 dB\nChannel: 2\n{}",
            pk(10.0), pk(20.0), pk(30.0), pk(40.0), pk(50.0), pk(60.0), pk(70.0)
        );
        let r = parse_apo(&text).unwrap();
        assert_eq!(r.skipped, 0);
        assert_eq!(r.eq.channel_mode, PeqChannelMode::Separate);
        assert_eq!(freqs(&r.eq.filters), [10.0, 30.0, 40.0, 50.0, 60.0]);
        assert_eq!(freqs(&r.eq.right.filters), [10.0, 20.0, 50.0, 60.0, 70.0]);
        assert_eq!((r.eq.preamp_db, r.eq.right.preamp_db), (-5.0, -7.0));

        // Equal sides are linked, however they were written.
        let same = format!("Channel: L\nPreamp: -2 dB\n{0}Channel: R\nPreamp: -2 dB\n{0}", pk(10.0));
        let eq = parse_autoeq(&same).unwrap();
        assert_eq!(eq.channel_mode, PeqChannelMode::Linked);
        assert_eq!((freqs(&eq.filters), eq.preamp_db), (vec![10.0], -2.0));
        assert_eq!(eq.right, PeqChannel::default());

        // One section only: the other side stays flat.
        for (name, side) in [("L", PeqSide::Left), ("R", PeqSide::Right)] {
            let eq = parse_autoeq(&format!("Channel: {name}\nPreamp: -2 dB\n{}", pk(10.0))).unwrap();
            assert_eq!(eq.channel_mode, PeqChannelMode::Separate);
            assert_eq!(eq.channel_ref(side).1.len(), 1);
            assert_eq!(eq.channel(side.other()), PeqChannel::default());
        }
    }

    #[test]
    fn filter_limit_is_per_side() {
        let section = |ch: &str, n: usize| {
            let mut s = format!("Channel: {ch}\n");
            for i in 1..=n {
                s += &format!("Filter {i}: ON PK Fc {} Hz Gain 1 dB Q 1\n", 100 * i);
            }
            s
        };
        let eq = parse_autoeq(&(section("L", 20) + &section("R", 19))).unwrap();
        assert_eq!((eq.filters.len(), eq.right.filters.len()), (20, 19));
        let e = parse_autoeq(&(section("L", 3) + &section("R", 21))).unwrap_err().to_string();
        assert!(e.contains("too many") && e.contains("right"), "{e}");
        // Shared filters count for both sides.
        assert!(parse_autoeq(&(section("all", 15) + &section("R", 6))).is_err());
    }

    #[test]
    fn skipped_content_is_counted() {
        let ok = "Filter 1: ON PK Fc 100 Hz Gain 3 dB Q 1\n";
        let skipped = |extra: &str| parse_apo(&format!("{ok}{extra}")).unwrap().skipped;
        // Nothing lost: comments, free text, OFF filters and empty REW slots.
        assert_eq!(
            skipped("# GraphicEQ: 20 1\nNotes: x\nroom\nFilter 2: OFF NO Fc 50 Hz\nFilter 3: ON None\nDevice: all\n"),
            0
        );
        for line in [
            "Filter 2: ON NO Fc 50 Hz",
            "GraphicEQ: 20 -1; 100 2",
            "Convolution: room.wav",
            "Copy: L=R",
            "Include: other.txt",
            "Device: Speakers",
            "Channel: L R C",
        ] {
            assert_eq!(skipped(&format!("{line}\n")), 1, "{line}");
        }
        // Another channel's section: the Channel line and what it holds (understood or not,
        // but not what is off); none of it reaches L/R.
        let r = parse_apo(&format!(
            "{ok}Channel: SUB C\nPreamp: 9 dB\n{ok}Filter 2: ON PK Fc ? Hz\nFilter 3: OFF PK Fc 1 Hz\nChannel: L R\n{ok}"
        ))
        .unwrap();
        assert_eq!(r.skipped, 4);
        assert_eq!(r.eq.channel_mode, PeqChannelMode::Linked);
        assert_eq!((r.eq.filters.len(), r.eq.preamp_db), (2, 0.0));
        // Only unsupported content is an error, with or without a preamp.
        for text in ["GraphicEQ: 20 1\n", "Preamp: -3 dB\nGraphicEQ: 20 1\n", "Channel: C\nPreamp: -3 dB\n"] {
            let e = parse_apo(text).unwrap_err().to_string();
            assert!(e.contains("no active filters") && e.contains("skipped"), "{e}");
        }
    }

    #[test]
    fn written_settings_parse_back_the_same() {
        let f = |kind, freq_hz, gain_db, q| PeqFilter { kind, freq_hz, gain_db, q };
        let all_kinds = vec![
            f(FilterKind::Peak, 1234.5, -2.3, 1.41),
            f(FilterKind::LowShelf, 105.0, 5.5, DEFAULT_Q),
            f(FilterKind::HighShelf, 10_000.0, -30.0, 0.025),
            f(FilterKind::LowPass, 18_000.0, 0.0, 0.5),
            f(FilterKind::HighPass, 20.1, 0.0, 40.0),
            f(FilterKind::Peak, 61.37, 0.0, 3.0),
        ];
        let linked = ParametricEq {
            enabled: true,
            preamp_db: -6.4,
            filters: all_kinds.clone(),
            ..Default::default()
        };
        let separate = |left: PeqChannel, right: PeqChannel| ParametricEq {
            enabled: true,
            preamp_db: left.preamp_db,
            filters: left.filters,
            channel_mode: PeqChannelMode::Separate,
            right,
        };
        let full = PeqChannel { preamp_db: -6.4, filters: all_kinds };
        let one = PeqChannel { preamp_db: 0.1, filters: vec![pk_q(3000.0, 1.5, 2.0)] };
        let preamp_only = PeqChannel { preamp_db: -1.25, filters: vec![] };
        for eq in [
            linked.clone(),
            ParametricEq { filters: vec![], ..linked.clone() },
            ParametricEq { enabled: true, ..Default::default() },
            separate(full.clone(), one.clone()),
            separate(one.clone(), preamp_only.clone()),
            separate(preamp_only.clone(), full),
            separate(preamp_only.clone(), PeqChannel::default()),
        ] {
            let text = write_apo(&eq);
            let r = parse_apo(&text).unwrap();
            assert_eq!(r, ApoImport { eq, skipped: 0 }, "{text}");
        }
        assert_eq!(
            write_apo(&separate(one, preamp_only)),
            "Channel: L\nPreamp: 0.1 dB\nFilter 1: ON PK Fc 3000 Hz Gain 1.5 dB Q 2\n\
             Channel: R\nPreamp: -1.25 dB\nChannel: all\n"
        );
        // What is written is what is applied: out-of-range values and extra filters are not.
        let wild = ParametricEq {
            enabled: false,
            preamp_db: f32::NAN,
            filters: vec![pk_q(1000.0, 99.0, 0.0); PEQ_MAX_FILTERS + 3],
            ..Default::default()
        };
        let back = parse_apo(&write_apo(&wild)).unwrap().eq;
        assert_eq!((back.preamp_db, back.filters.len()), (0.0, PEQ_MAX_FILTERS));
        assert_eq!(back.filters[0], pk_q(1000.0, PEQ_MAX_GAIN_DB, 0.025));
    }

    #[test]
    fn coeffs_skip_identity_filters_and_respect_enabled() {
        let mut eq = parse_autoeq(AUTOEQ_SAMPLE).unwrap();
        let c = PeqCoeffs::from_settings(&eq, 48_000);
        assert!(c.active);
        assert_eq!(c.sets[0].mask.count_ones(), 10);
        assert_eq!(c.sets[0], c.sets[1], "linked: both channels use the same set");
        eq.filters.push(PeqFilter {
            kind: FilterKind::Peak,
            freq_hz: 1000.0,
            gain_db: 0.0,
            q: 1.0,
        });
        assert_eq!(
            PeqCoeffs::from_settings(&eq, 48_000).sets[0].mask.count_ones(),
            10
        );
        eq.enabled = false;
        assert!(!PeqCoeffs::from_settings(&eq, 48_000).active);
        let flat = ParametricEq {
            enabled: true,
            ..Default::default()
        };
        assert!(!PeqCoeffs::from_settings(&flat, 48_000).active);
    }

    /// Steady-state gain of a sine at `freq` through the cascade, in dB.
    fn measured_gain_db(c: &PeqCoeffs, fs: u32, freq: f32) -> f32 {
        let mut st = PeqState::new();
        let n = fs as usize;
        let mut peak = 0.0f32;
        for i in 0..n {
            let x = 0.1 * (2.0 * std::f64::consts::PI * freq as f64 * i as f64 / fs as f64).sin();
            let y = st.process(c, 0, x) as f32;
            if i > n / 2 {
                peak = peak.max(y.abs());
            }
        }
        20.0 * (peak / 0.1).log10()
    }

    #[test]
    fn filter_responses_match_their_parameters() {
        let fs = 48_000;
        let one = |kind, f, g, q| {
            PeqCoeffs::from_settings(
                &ParametricEq {
                    enabled: true,
                    filters: vec![PeqFilter {
                        kind,
                        freq_hz: f,
                        gain_db: g,
                        q,
                    }],
                    ..Default::default()
                },
                fs,
            )
        };
        // Peak: the gain at Fc, ~0 dB far away (analytic response and measured sine).
        let pk = one(FilterKind::Peak, 1000.0, 6.0, 1.0);
        let b = pk.sets[0].filters[0];
        assert!((b.magnitude_db(1000.0, fs) - 6.0).abs() < 0.01);
        assert!(b.magnitude_db(20.0, fs).abs() < 0.05);
        assert!((measured_gain_db(&pk, fs, 1000.0) - 6.0).abs() < 0.1);
        let cut = one(FilterKind::Peak, 3000.0, -9.0, 4.0);
        assert!((cut.sets[0].filters[0].magnitude_db(3000.0, fs) + 9.0).abs() < 0.01);
        // Shelves: full gain deep in the shelf, half the gain (in dB) at Fc, flat elsewhere.
        let ls = one(FilterKind::LowShelf, 200.0, 8.0, DEFAULT_Q).sets[0].filters[0];
        assert!((ls.magnitude_db(10.0, fs) - 8.0).abs() < 0.1);
        assert!((ls.magnitude_db(200.0, fs) - 4.0).abs() < 0.05);
        assert!(ls.magnitude_db(10_000.0, fs).abs() < 0.05);
        let hs = one(FilterKind::HighShelf, 4000.0, -6.0, DEFAULT_Q).sets[0].filters[0];
        assert!((hs.magnitude_db(20_000.0, fs) + 6.0).abs() < 0.2);
        assert!((hs.magnitude_db(4000.0, fs) + 3.0).abs() < 0.05);
        assert!(hs.magnitude_db(50.0, fs).abs() < 0.05);
        // Butterworth pass filters: -3 dB at Fc, flat in the pass band, steep stop band.
        let lp = one(FilterKind::LowPass, 2000.0, 0.0, DEFAULT_Q).sets[0].filters[0];
        assert!((lp.magnitude_db(2000.0, fs) + 3.01).abs() < 0.05);
        assert!(lp.magnitude_db(100.0, fs).abs() < 0.05);
        assert!(lp.magnitude_db(16_000.0, fs) < -30.0);
        let hp = one(FilterKind::HighPass, 100.0, 0.0, DEFAULT_Q).sets[0].filters[0];
        assert!((hp.magnitude_db(100.0, fs) + 3.01).abs() < 0.05);
        assert!(hp.magnitude_db(5000.0, fs).abs() < 0.05);
        assert!(hp.magnitude_db(25.0, fs) < -20.0);
        let lpm = one(FilterKind::LowPass, 2000.0, 0.0, DEFAULT_Q);
        assert!((measured_gain_db(&lpm, fs, 2000.0) + 3.01).abs() < 0.1);
    }

    #[test]
    fn autoeq_cascade_matches_sum_of_responses() {
        let eq = parse_autoeq(AUTOEQ_SAMPLE).unwrap();
        let c = PeqCoeffs::from_settings(&eq, 44_100);
        for f in [50.0f32, 2153.0, 8214.0] {
            let analytic: f32 = c.sets[0]
                .used()
                .map(|b| b.magnitude_db(f, 44_100))
                .sum();
            let measured = measured_gain_db(&c, 44_100, f);
            assert!(
                (analytic - measured).abs() < 0.15,
                "{f} Hz: {analytic} vs {measured}"
            );
        }
    }

    fn pk_q(freq_hz: f32, gain_db: f32, q: f32) -> PeqFilter {
        PeqFilter {
            kind: FilterKind::Peak,
            freq_hz,
            gain_db,
            q,
        }
    }

    #[test]
    fn peq_remap_rules() {
        let fs = 48_000;
        let set = |filters: Vec<PeqFilter>| {
            PeqCoeffs::from_settings(
                &ParametricEq {
                    enabled: true,
                    filters,
                    ..Default::default()
                },
                fs,
            )
        };
        let (a, b, c) = (pk_q(100.0, 3.0, 1.0), pk_q(1000.0, -3.0, 2.0), pk_q(5000.0, 2.0, 1.0));
        let mut st = PeqState::new();
        for (ch, states) in st.state.iter_mut().enumerate() {
            for (i, s) in states.iter_mut().enumerate() {
                *s = [(ch * 100 + i) as f64, -1.0];
            }
        }
        let tag = |st: &PeqState, ch: usize, i: usize| st.state[ch][i][0];
        // [a, b, c] -> [c, a, new]: c and a move with their states (old slots 2 and 0); the
        // new filter in slot 2 has nothing to do with the one that was on there: clean state.
        let old = set(vec![a, b, c]);
        let new = set(vec![c, a, pk_q(200.0, 1.0, 1.0)]);
        let mut s1 = st;
        s1.remap(&old, &new);
        for ch in 0..EQ_MAX_CHANNELS {
            let base = (ch * 100) as f64;
            assert_eq!(tag(&s1, ch, 0), base + 2.0);
            assert_eq!(tag(&s1, ch, 1), base);
            assert_eq!(s1.state[ch][2], [0.0; 2]);
            // Unused slots are cleared.
            assert_eq!(s1.state[ch][3], [0.0; 2]);
        }
        // A filter turned on in a slot that was off starts clean.
        let old = set(vec![a, pk_q(1000.0, 0.0, 2.0)]);
        let new = set(vec![a, b]);
        let mut s2 = st;
        s2.remap(&old, &new);
        for ch in 0..EQ_MAX_CHANNELS {
            assert_eq!(tag(&s2, ch, 0), (ch * 100) as f64);
            assert_eq!(s2.state[ch][1], [0.0; 2]);
        }
        // Edited in place (any value, the frequency by less than an octave): the state stays.
        // Another type or a far frequency is another filter.
        let shelf = PeqFilter { kind: FilterKind::LowShelf, ..a };
        for (edited, kept) in [
            (pk_q(100.0, -9.0, 4.0), true),
            (pk_q(140.0, 3.0, 1.0), true),
            (pk_q(70.0, 3.0, 1.0), true),
            (pk_q(200.0, 3.0, 1.0), false),
            (pk_q(50.0, 3.0, 1.0), false),
            (shelf, false),
        ] {
            let mut s = st;
            s.remap(&set(vec![a]), &set(vec![edited]));
            let want = if kept { st.state[1][0] } else { [0.0; 2] };
            assert_eq!(s.state[1][0], want, "{edited:?}");
        }
        // Unchanged coefficients: nothing moves.
        let mut s3 = st;
        s3.remap(&new, &new);
        assert_eq!(s3.state[5][1], st.state[5][1]);
    }

    fn peak(freq_hz: f32, gain_db: f32) -> PeqFilter {
        PeqFilter {
            kind: FilterKind::Peak,
            freq_hz,
            gain_db,
            q: 1.0,
        }
    }

    #[test]
    fn separate_channels_use_their_own_sets() {
        let mut eq = ParametricEq {
            enabled: true,
            preamp_db: -2.0,
            filters: vec![peak(1000.0, 6.0)],
            channel_mode: PeqChannelMode::Linked,
            right: PeqChannel {
                preamp_db: -4.0,
                filters: vec![peak(3000.0, -6.0), peak(100.0, 3.0)],
            },
        };
        // Linked: the right set is ignored, every channel uses the main set.
        let c = PeqCoeffs::from_settings(&eq, 48_000);
        assert_eq!(c.sets[0], c.sets[1]);
        assert_eq!(c.set_for(1).mask.count_ones(), 1);
        assert_eq!(eq.channel_ref(PeqSide::Right).1.len(), 1);
        // Separate: channel 1 = right, channels 0 and >= 2 = left.
        eq.channel_mode = PeqChannelMode::Separate;
        let c = PeqCoeffs::from_settings(&eq, 48_000);
        assert_eq!(c.set_for(0).mask.count_ones(), 1);
        assert_eq!(c.set_for(1).mask.count_ones(), 2);
        assert_eq!(c.set_for(2).mask.count_ones(), 1);
        assert!((c.set_for(1).preamp - db_to_linear(-4.0)).abs() < 1e-6);
        assert!((measured_gain_db(&c, 48_000, 1000.0) - 6.0).abs() < 0.1, "left: +6 dB at 1 kHz");
        let mut st = PeqState::new();
        let mut peak_r = 0.0f32;
        for i in 0..48_000 {
            let x = 0.1 * (2.0 * std::f32::consts::PI * 3000.0 * i as f32 / 48_000.0).sin();
            let y = st.process(&c, 1, x as f64) as f32;
            if i > 24_000 {
                peak_r = peak_r.max(y.abs());
            }
        }
        assert!((20.0 * (peak_r / 0.1).log10() + 6.0).abs() < 0.15, "right: -6 dB at 3 kHz");
        // Only the right channel changes the signal: still active.
        let only_r = ParametricEq {
            enabled: true,
            channel_mode: PeqChannelMode::Separate,
            right: PeqChannel {
                preamp_db: 0.0,
                filters: vec![peak(500.0, 2.0)],
            },
            ..Default::default()
        };
        let c = PeqCoeffs::from_settings(&only_r, 48_000);
        assert!(c.active && c.has_filters());
        assert_eq!(c.sets[0].mask.count_ones(), 0);
        // Channel accessors.
        let mut e = eq.clone();
        e.set_channel(
            PeqSide::Right,
            PeqChannel {
                preamp_db: 1.0,
                filters: vec![],
            },
        );
        assert_eq!(e.right.preamp_db, 1.0);
        assert_eq!(e.channel(PeqSide::Left).filters, eq.filters);
        e.channel_mode = PeqChannelMode::Linked;
        e.set_channel(PeqSide::Right, PeqChannel::default());
        assert!(e.filters.is_empty(), "linked: both sides edit the main set");
        assert_eq!(PeqSide::Left.other(), PeqSide::Right);
        assert_eq!(e.sides(), &[PeqSide::Left]);
    }
}
