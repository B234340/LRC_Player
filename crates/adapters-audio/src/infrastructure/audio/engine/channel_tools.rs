//! Channel tools for the two front channels: left/right swap, polarity inversion and balance.
//!
//! They act on the *output* sides, after the EQs and crossfeed (`swap, polarity, balance`).
//! Only the swap can also be done before the EQs, which matters with separate L/R filters (see
//! [`ChannelSwap`]).

/// Where the left and right channel are exchanged. With linked EQ channels both positions
/// sound the same.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChannelSwap {
    #[default]
    Off,
    /// Exchange the finished signals: for a reversed cable or wiring, where it brings each
    /// filtered channel to the driver its filters were made for. The one to use when in doubt.
    AfterEq,
    /// Exchange the channels of the recording: for a reversed recording or way of wearing.
    /// Each output keeps its own filters and gets the other channel's music.
    BeforeEq,
}

/// User-facing channel tools. Bypassed on a mono output; on more than two channels only the
/// first two are changed.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ChannelTools {
    pub swap: ChannelSwap,
    /// -1 (left only) ..= 1 (right only), 0 = centre. Only ever attenuates the opposite side
    /// (linearly, so half-way is -6 dB); the centre is exactly unity.
    pub balance: f32,
    /// Invert the polarity of the left / right output.
    pub invert_left: bool,
    pub invert_right: bool,
}

impl ChannelTools {
    /// Nothing is changed (an exact bypass).
    pub fn is_neutral(&self) -> bool {
        self.sanitized() == Self::default()
    }

    /// The settings as applied: the balance in range, 0 when it is not a number.
    pub(crate) fn sanitized(&self) -> Self {
        let balance = if self.balance.is_finite() { self.balance.clamp(-1.0, 1.0) } else { 0.0 };
        Self { balance, ..*self }
    }
}

/// Channel tools as the renderer applies them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ChannelCoeffs {
    pub(crate) active: bool,
    pub(crate) swap: ChannelSwap,
    /// Signed gain (polarity times balance) of the left and right output.
    pub(crate) gain: [f32; 2],
}

impl ChannelCoeffs {
    pub(crate) const BYPASS: ChannelCoeffs = ChannelCoeffs {
        active: false,
        swap: ChannelSwap::Off,
        gain: [1.0; 2],
    };

    pub(crate) fn new(tools: &ChannelTools, channels: usize) -> Self {
        if channels < 2 || tools.is_neutral() {
            return Self::BYPASS;
        }
        let t = tools.sanitized();
        let sign = |inverted: bool| if inverted { -1.0 } else { 1.0 };
        Self {
            active: true,
            swap: t.swap,
            gain: [
                sign(t.invert_left) * (1.0 - t.balance.max(0.0)),
                sign(t.invert_right) * (1.0 + t.balance.min(0.0)),
            ],
        }
    }

    /// The part that belongs before the EQs.
    #[inline]
    pub(crate) fn process_input(&self, frame: &mut [f32]) {
        if self.swap == ChannelSwap::BeforeEq {
            if let [l, r, ..] = frame {
                std::mem::swap(l, r);
            }
        }
    }

    /// The part that belongs after the EQs and crossfeed.
    #[inline]
    pub(crate) fn process_output(&self, frame: &mut [f32]) {
        if !self.active {
            return;
        }
        if let [l, r, ..] = frame {
            if self.swap == ChannelSwap::AfterEq {
                std::mem::swap(l, r);
            }
            *l *= self.gain[0];
            *r *= self.gain[1];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(t: ChannelTools, frame: &[f32]) -> Vec<f32> {
        let c = ChannelCoeffs::new(&t, frame.len());
        let mut f = frame.to_vec();
        c.process_input(&mut f);
        c.process_output(&mut f);
        f
    }

    #[test]
    fn neutral_and_mono_are_bypassed() {
        let off = ChannelTools::default();
        assert!(off.is_neutral());
        assert_eq!(ChannelCoeffs::new(&off, 2), ChannelCoeffs::BYPASS);
        // Not a number: treated as centred.
        for balance in [f32::NAN, f32::INFINITY, -0.0] {
            assert!(ChannelTools { balance, ..off }.is_neutral(), "{balance}");
        }
        let all = ChannelTools {
            swap: ChannelSwap::AfterEq,
            balance: 0.5,
            invert_left: true,
            invert_right: true,
        };
        assert!(!all.is_neutral());
        assert_eq!(ChannelCoeffs::new(&all, 1), ChannelCoeffs::BYPASS);
        assert_eq!(run(all, &[0.7]), [0.7]);
    }

    #[test]
    fn each_tool_acts_on_the_output_sides() {
        let t = ChannelTools::default();
        for swap in [ChannelSwap::AfterEq, ChannelSwap::BeforeEq] {
            assert_eq!(run(ChannelTools { swap, ..t }, &[0.1, 0.2, 0.3]), [0.2, 0.1, 0.3]);
            // Polarity and balance name what comes out, not what went in.
            assert_eq!(run(ChannelTools { swap, invert_left: true, ..t }, &[0.1, 0.2]), [-0.2, 0.1]);
            assert_eq!(run(ChannelTools { swap, balance: -1.0, ..t }, &[0.1, 0.2]), [0.2, 0.0]);
        }
        assert_eq!(run(ChannelTools { invert_right: true, ..t }, &[0.1, 0.2]), [0.1, -0.2]);
    }

    #[test]
    fn balance_only_attenuates_the_opposite_side() {
        for i in -20..=20 {
            let balance = i as f32 / 10.0; // also beyond the end positions
            let g = ChannelCoeffs::new(&ChannelTools { balance, ..Default::default() }, 2).gain;
            assert!(g.iter().all(|g| (0.0..=1.0).contains(g)), "{balance}: {g:?}");
            assert_eq!(g[usize::from(balance > 0.0)], 1.0, "{balance}");
        }
        let g = |balance| ChannelCoeffs::new(&ChannelTools { balance, ..Default::default() }, 2).gain;
        assert_eq!((g(1.0), g(-1.0), g(0.5)), ([0.0, 1.0], [1.0, 0.0], [0.5, 1.0]));
    }
}
