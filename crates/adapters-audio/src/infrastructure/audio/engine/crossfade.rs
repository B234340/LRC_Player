//! Crossfade between consecutive tracks, done on the engine thread (never on the realtime
//! callback).
//!
//! While a successor is queued and a crossfade length is set, the decoder holds back the
//! last `length` of converted output ([`Hold`]) instead of writing it to the ring. At the end
//! of the track the held tail becomes a [`MixIn`]: the successor is spliced right where the
//! ring stops and its first frames are mixed with the tail (equal-power curves). The
//! successor's track marker therefore starts at the beginning of the overlap: the outgoing
//! track ends `length` early on the position clock.
//!
//! Seek, load and output reopen discard the decoder (and with it what is held) and re-seek,
//! so nothing held is ever lost from the position the clock reports.

use std::collections::VecDeque;
use std::f32::consts::FRAC_PI_2;

use super::renderer::Feeder;

/// Upper bound of the crossfade length.
pub const MAX_CROSSFADE_MS: u32 = 12_000;

/// Samples (interleaved) of `ms` at `rate` / `channels`.
pub(crate) fn hold_samples(ms: u32, rate: u32, channels: usize) -> usize {
    (u64::from(ms.min(MAX_CROSSFADE_MS)) * u64::from(rate) / 1000) as usize * channels
}

/// Delay line in front of the ring: keeps the most recent output back.
#[derive(Debug, Default)]
pub(crate) struct Hold {
    buf: VecDeque<f32>,
}

impl Hold {
    pub(crate) fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Appends `data` and writes everything beyond the newest `keep` samples to the ring.
    pub(crate) fn feed(&mut self, feeder: &mut Feeder, data: &[f32], keep: usize) {
        if keep == 0 && self.buf.is_empty() {
            feeder.push(data);
            return;
        }
        self.buf.extend(data.iter().copied());
        self.release(feeder, keep);
    }

    /// Writes everything beyond the newest `keep` samples to the ring.
    pub(crate) fn release(&mut self, feeder: &mut Feeder, keep: usize) {
        let ch = feeder.channels().max(1);
        let excess = self.buf.len().saturating_sub(keep) / ch * ch;
        let excess = if keep == 0 { self.buf.len() } else { excess };
        if excess == 0 {
            return;
        }
        let (a, b) = self.buf.as_slices();
        let na = a.len().min(excess);
        feeder.push(&a[..na]);
        if excess > na {
            feeder.push(&b[..excess - na]);
        }
        self.buf.drain(..excess);
    }

    /// Takes what is held (the tail to fade out).
    pub(crate) fn take(&mut self) -> Vec<f32> {
        std::mem::take(&mut self.buf).into()
    }
}

/// The outgoing track's tail, mixed into the start of the incoming one.
#[derive(Debug)]
pub(crate) struct MixIn {
    tail: Vec<f32>,
    pos: usize,
    channels: usize,
    /// Outgoing / incoming normalization gain: the renderer applies the incoming track's
    /// gain to the mix, so the tail keeps its own loudness.
    ratio: f32,
}

impl MixIn {
    pub(crate) fn new(tail: Vec<f32>, channels: usize, ratio: f32) -> Option<MixIn> {
        let channels = channels.max(1);
        let tail_len = tail.len() / channels * channels;
        if tail_len == 0 {
            return None;
        }
        let mut tail = tail;
        tail.truncate(tail_len);
        let ratio = if ratio.is_finite() && ratio > 0.0 { ratio } else { 1.0 };
        Some(MixIn { tail, pos: 0, channels, ratio })
    }

    pub(crate) fn done(&self) -> bool {
        self.pos >= self.tail.len()
    }

    /// Samples of the tail not mixed yet.
    pub(crate) fn remaining(&self) -> usize {
        self.tail.len() - self.pos
    }

    /// Mixes the next part of the tail into `data` (the incoming track's output, in place).
    pub(crate) fn mix(&mut self, data: &mut [f32]) {
        let frames = (self.tail.len() / self.channels) as f32;
        let n = data.len().min(self.remaining()) / self.channels * self.channels;
        for (k, s) in data[..n].iter_mut().enumerate() {
            let i = self.pos + k;
            let t = ((i / self.channels) as f32 + 0.5) / frames;
            let (fade_out, fade_in) = ((t * FRAC_PI_2).cos(), (t * FRAC_PI_2).sin());
            *s = *s * fade_in + self.tail[i] * self.ratio * fade_out;
        }
        self.pos += n;
    }

    /// The rest of the tail faded out over silence (the incoming track ended first).
    pub(crate) fn finish(&mut self) -> Vec<f32> {
        let mut rest = vec![0.0; self.remaining()];
        self.mix(&mut rest);
        rest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_sizes() {
        assert_eq!(hold_samples(1000, 48_000, 2), 96_000);
        assert_eq!(hold_samples(60_000, 1000, 1), 12_000, "clamped to the maximum");
        assert_eq!(hold_samples(0, 48_000, 2), 0);
    }

    #[test]
    fn equal_power_mix_fades_out_and_in() {
        let tail = vec![1.0f32; 8]; // 4 stereo frames
        let mut m = MixIn::new(tail, 2, 1.0).unwrap();
        let mut incoming = vec![0.0f32; 4];
        m.mix(&mut incoming);
        assert!(incoming[0] > 0.9 && incoming[0] == incoming[1], "starts at the outgoing level");
        assert!(!m.done());
        let mut rest = vec![1.0f32; 10];
        m.mix(&mut rest);
        assert!(m.done());
        // Power stays ~constant for equal, uncorrelated-power inputs: sin² + cos² = 1.
        let (o, i) = ((0.875f32 * FRAC_PI_2).cos(), (0.875f32 * FRAC_PI_2).sin());
        assert!((rest[2] - (o + i)).abs() < 1e-6);
        assert_eq!(rest[4], 1.0, "after the overlap the incoming track is untouched");
    }

    #[test]
    fn finishing_fades_the_tail_over_silence() {
        let mut m = MixIn::new(vec![1.0; 4], 1, 0.5).unwrap();
        let mut first = vec![0.0f32; 1];
        m.mix(&mut first);
        let rest = m.finish();
        assert_eq!(rest.len(), 3);
        assert!(rest.windows(2).all(|w| w[0] >= w[1]), "monotonic fade-out");
        assert!(rest[0] <= 0.5);
        assert!(m.done());
    }
}
