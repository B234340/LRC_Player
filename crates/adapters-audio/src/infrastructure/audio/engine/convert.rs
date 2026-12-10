//! Source-format -> device-format conversion: channel mapping plus band-limited resampling
//! (rubato). The converter is stateful and is fed arbitrary-sized blocks; there are no
//! chunk-boundary artefacts, and the resampler's startup delay is trimmed so output frame `k`
//! corresponds exactly to source time `k / dst_rate`.

use anyhow::{anyhow, Result};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{
    Async, Fft, FixedAsync, FixedSync, Indexing, Resampler, SincInterpolationParameters,
    SincInterpolationType, WindowFunction,
};

use super::channel_map::ChannelMatrix;

/// Which resampler to use when the source rate differs from the device rate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResamplerKind {
    /// Synchronous FFT resampler (rubato `Fft`): best quality/CPU for fixed integer rate pairs.
    /// The FFT block is sized from the rate pair (see `FFT_MIN_BLOCK`); very awkward pairs
    /// fall back to windowed sinc at the default length (`Sinc { sinc_len: 256 }`).
    #[default]
    Fft,
    /// Windowed-sinc resampler (rubato `Async::new_sinc`). Maps the "resampler taps" setting.
    /// `sinc_len` counts input samples; it is raised to at least `SINC_MIN` (shorter filters
    /// audibly roll off the treble), doubled when downsampling by 4x or more, capped at
    /// `SINC_MAX` and rounded up to a multiple of 8.
    Sinc { sinc_len: usize },
}

/// Input chunk size handed to the sinc resampler (frames). The FFT resampler uses its own
/// block size instead.
const RESAMPLER_CHUNK: usize = 1024;

/// Minimum FFT block, in frames, on the smaller side of the rate pair. rubato derives the
/// anti-alias cutoff from that side; 2048 keeps the passband flat (within 0.01 dB) to 20 kHz
/// for every common pair, including integer-ratio downsampling from hi-res sources.
const FFT_MIN_BLOCK: usize = 2048;
/// When either side of the minimal rate-pair block (`rate / gcd`) exceeds this many frames
/// (exotic or coprime pairs), the FFT blocks would get huge; use windowed sinc instead.
const FFT_MAX_MIN_BLOCK: usize = 16_384;
/// Requested sinc length when the FFT resampler falls back to sinc (subject to
/// `effective_sinc_len`, so it is doubled for 4x downsampling).
const FFT_FALLBACK_SINC_LEN: usize = 256;

/// Shortest sinc filter (input samples) the converter will use, whatever the setting says.
const SINC_MIN: usize = 256;
/// Longest sinc filter (input samples).
const SINC_MAX: usize = 1024;

fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// Effective sinc filter length for a requested length and rate pair.
fn effective_sinc_len(sinc_len: usize, src_rate: u32, dst_rate: u32) -> usize {
    // 192k -> 48k gives 4: the narrower relative passband needs a longer filter to stay flat
    // to 20 kHz (256 leaves about -0.07 dB there, 512 is flat).
    let ratio_down = (src_rate as usize)
        .div_ceil((dst_rate as usize).max(1))
        .max(1);
    let mult = if ratio_down >= 4 { 2 } else { 1 };
    (sinc_len.max(SINC_MIN) * mult)
        .min(SINC_MAX)
        .next_multiple_of(8)
}

fn new_sinc_resampler(
    src_rate: u32,
    dst_rate: u32,
    channels: usize,
    sinc_len: usize,
) -> Result<Box<dyn Resampler<f64>>> {
    let len = effective_sinc_len(sinc_len, src_rate, dst_rate);
    let params = SincInterpolationParameters::new(len, WindowFunction::BlackmanHarris2)
        .oversampling_factor(256)
        .interpolation(SincInterpolationType::Cubic);
    Ok(Box::new(
        Async::<f64>::new_sinc(
            dst_rate as f64 / src_rate as f64,
            1.0,
            &params,
            RESAMPLER_CHUNK,
            channels,
            FixedAsync::Input,
        )
        .map_err(|e| anyhow!("resampler init failed: {e}"))?,
    ))
}

fn new_fft_resampler(
    src_rate: u32,
    dst_rate: u32,
    channels: usize,
) -> Result<Box<dyn Resampler<f64>>> {
    let (s, d) = (src_rate as usize, dst_rate as usize);
    if s == 0 || d == 0 {
        return Err(anyhow!(
            "resampler init failed: invalid rates {src_rate}->{dst_rate}"
        ));
    }
    let g = gcd(s, d);
    let (bi, bo) = (s / g, d / g);
    if bi.max(bo) > FFT_MAX_MIN_BLOCK {
        tracing::debug!(
            "FFT resampler block for {src_rate}->{dst_rate} would be too large; using sinc"
        );
        return new_sinc_resampler(src_rate, dst_rate, channels, FFT_FALLBACK_SINC_LEN);
    }
    let mut blocks = FFT_MIN_BLOCK.div_ceil(bi.min(bo));
    // Even block count -> even fft_size_out, so output_delay() = fft_size_out / 2 is exact.
    blocks += blocks % 2;
    Ok(Box::new(
        Fft::<f64>::new_custom(
            s,
            d,
            blocks * bi,
            1,
            channels,
            WindowFunction::BlackmanHarris2,
            FixedSync::Input,
        )
        .map_err(|e| anyhow!("resampler init failed: {e}"))?,
    ))
}

/// Format of decoded source audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SourceFormat {
    pub(crate) rate: u32,
    pub(crate) channels: usize,
    /// symphonia `Channels` bits, when known.
    pub(crate) layout: Option<u32>,
}

/// Stateful band-limited resampler working on interleaved f32.
///
/// The resampler core runs in f64 (samples are widened on the way in and narrowed on the way
/// out). That keeps the resampler's own error at about -160 dBFS RMS (1 kHz at -6 dBFS,
/// 44.1k -> 48k), i.e. at the f32 I/O quantisation floor. An f32 core measured about
/// -139 dBFS with 1024-frame FFT blocks and about -121 dBFS with the larger blocks used now.
/// Measurable, but not audible either way.
pub(crate) struct StreamResampler {
    inner: Box<dyn Resampler<f64>>,
    channels: usize,
    src_rate: u64,
    dst_rate: u64,
    /// Interleaved input accumulator (exactly one rubato chunk when full).
    in_buf: Vec<f64>,
    in_frames: usize,
    out_buf: Vec<f64>,
    delay_left: usize,
    total_in: u64,
    total_out: u64,
}

impl StreamResampler {
    pub(crate) fn new(
        src_rate: u32,
        dst_rate: u32,
        channels: usize,
        kind: ResamplerKind,
    ) -> Result<Self> {
        let channels = channels.max(1);
        let inner = match kind {
            ResamplerKind::Fft => new_fft_resampler(src_rate, dst_rate, channels)?,
            ResamplerKind::Sinc { sinc_len } => {
                new_sinc_resampler(src_rate, dst_rate, channels, sinc_len)?
            }
        };
        let in_cap = inner.input_frames_max() * channels;
        let out_cap = inner.output_frames_max() * channels;
        let delay = inner.output_delay();
        Ok(Self {
            inner,
            channels,
            src_rate: src_rate as u64,
            dst_rate: dst_rate as u64,
            in_buf: vec![0.0; in_cap],
            in_frames: 0,
            out_buf: vec![0.0; out_cap],
            delay_left: delay,
            total_in: 0,
            total_out: 0,
        })
    }

    /// Output frames that correspond to `in_frames` input frames.
    fn expected_out(&self, in_frames: u64) -> u64 {
        (in_frames * self.dst_rate + self.src_rate / 2) / self.src_rate
    }

    fn run_chunk(
        &mut self,
        partial: Option<usize>,
        out: &mut Vec<f32>,
        limit: Option<u64>,
    ) -> Result<()> {
        let ch = self.channels;
        let in_frames_cap = self.in_buf.len() / ch;
        let out_frames_cap = self.out_buf.len() / ch;
        let input = InterleavedSlice::new(&self.in_buf[..], ch, in_frames_cap)
            .map_err(|e| anyhow!("resampler input: {e:?}"))?;
        let mut output = InterleavedSlice::new_mut(&mut self.out_buf[..], ch, out_frames_cap)
            .map_err(|e| anyhow!("resampler output: {e:?}"))?;
        let indexing = partial.map(|p| Indexing::new().partial_len(p));
        let (_nin, nout) = self
            .inner
            .process_into_buffer(&input, &mut output, indexing.as_ref())
            .map_err(|e| anyhow!("resampler: {e}"))?;
        let skip = self.delay_left.min(nout);
        self.delay_left -= skip;
        let mut emit = nout - skip;
        if let Some(limit) = limit {
            emit = emit.min(limit.saturating_sub(self.total_out) as usize);
        }
        out.extend(
            self.out_buf[skip * ch..(skip + emit) * ch]
                .iter()
                .map(|&v| v as f32),
        );
        self.total_out += emit as u64;
        Ok(())
    }

    /// Feeds interleaved frames; appends whatever output is ready.
    pub(crate) fn process(&mut self, mut input: &[f32], out: &mut Vec<f32>) -> Result<()> {
        let ch = self.channels;
        while !input.is_empty() {
            let need = self.inner.input_frames_next();
            let take = (need - self.in_frames).min(input.len() / ch);
            if take == 0 {
                break;
            }
            let start = self.in_frames * ch;
            for (d, s) in self.in_buf[start..start + take * ch]
                .iter_mut()
                .zip(&input[..take * ch])
            {
                *d = *s as f64;
            }
            self.in_frames += take;
            self.total_in += take as u64;
            input = &input[take * ch..];
            if self.in_frames == need {
                self.run_chunk(None, out, None)?;
                self.in_frames = 0;
            }
        }
        Ok(())
    }

    /// Drains the remaining delay so that the total output equals `round(total_in * ratio)`,
    /// then resets for reuse.
    pub(crate) fn flush(&mut self, out: &mut Vec<f32>) -> Result<()> {
        let target = self.expected_out(self.total_in);
        if self.in_frames > 0 {
            // Zero the tail of the chunk (the resampler reads the full buffer).
            let start = self.in_frames * self.channels;
            self.in_buf[start..].iter_mut().for_each(|s| *s = 0.0);
            let p = self.in_frames;
            self.run_chunk(Some(p), out, Some(target))?;
            self.in_frames = 0;
        }
        self.in_buf.iter_mut().for_each(|s| *s = 0.0);
        let mut guard = 0;
        while self.total_out < target && guard < 64 {
            self.run_chunk(Some(0), out, Some(target))?;
            guard += 1;
        }
        self.reset();
        Ok(())
    }

    pub(crate) fn reset(&mut self) {
        self.inner.reset();
        self.in_frames = 0;
        self.delay_left = self.inner.output_delay();
        self.total_in = 0;
        self.total_out = 0;
    }
}

/// Channel mapping + optional resampling from one source format to the device format.
pub(crate) struct Converter {
    src: SourceFormat,
    dst_rate: u32,
    dst_channels: usize,
    /// Mapping applied before resampling (when it reduces the channel count) or after.
    matrix: ChannelMatrix,
    map_first: bool,
    resampler: Option<StreamResampler>,
    scratch: Vec<f32>,
    total_in: u64,
}

impl Converter {
    pub(crate) fn new(
        src: SourceFormat,
        dst_rate: u32,
        dst_channels: usize,
        kind: ResamplerKind,
    ) -> Result<Self> {
        let matrix = ChannelMatrix::new(src.channels, src.layout, dst_channels);
        let map_first = dst_channels <= src.channels;
        let resampler = if src.rate != dst_rate {
            let ch = if map_first {
                dst_channels
            } else {
                src.channels
            };
            Some(StreamResampler::new(src.rate, dst_rate, ch, kind)?)
        } else {
            None
        };
        Ok(Self {
            src,
            dst_rate,
            dst_channels,
            matrix,
            map_first,
            resampler,
            scratch: Vec::new(),
            total_in: 0,
        })
    }

    pub(crate) fn source_format(&self) -> SourceFormat {
        self.src
    }

    /// Whether audio of `fmt` can continue through this converter without a reset
    /// (enables seamless gapless joins through a running resampler).
    pub(crate) fn accepts(&self, fmt: &SourceFormat) -> bool {
        self.src.rate == fmt.rate
            && self.src.channels == fmt.channels
            && self.src.layout == fmt.layout
    }

    /// Source frames fed since creation/reset.
    pub(crate) fn total_in(&self) -> u64 {
        self.total_in
    }

    /// Output frames corresponding to `in_frames` source frames.
    pub(crate) fn out_frames_for(&self, in_frames: u64) -> u64 {
        if self.src.rate == self.dst_rate {
            in_frames
        } else {
            (in_frames * self.dst_rate as u64 + self.src.rate as u64 / 2) / self.src.rate as u64
        }
    }

    /// Converts interleaved source samples, appending device-format samples to `out`.
    pub(crate) fn process(&mut self, input: &[f32], out: &mut Vec<f32>) -> Result<()> {
        let frames = input.len() / self.src.channels;
        let input = &input[..frames * self.src.channels];
        self.total_in += frames as u64;
        match self.resampler.as_mut() {
            None => {
                self.matrix.apply(input, out);
                Ok(())
            }
            Some(rs) => {
                if self.map_first {
                    if self.matrix.is_identity() {
                        rs.process(input, out)
                    } else {
                        self.scratch.clear();
                        self.matrix.apply(input, &mut self.scratch);
                        rs.process(&self.scratch, out)
                    }
                } else {
                    self.scratch.clear();
                    rs.process(input, &mut self.scratch)?;
                    self.matrix.apply(&self.scratch, out);
                    Ok(())
                }
            }
        }
    }

    /// Emits the resampler tail (end of stream / before switching format). Resets state.
    pub(crate) fn flush(&mut self, out: &mut Vec<f32>) -> Result<()> {
        self.total_in = 0;
        if let Some(rs) = self.resampler.as_mut() {
            if self.map_first {
                rs.flush(out)?;
            } else {
                self.scratch.clear();
                rs.flush(&mut self.scratch)?;
                self.matrix.apply(&self.scratch, out);
            }
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn dst_channels(&self) -> usize {
        debug_assert_eq!(self.dst_channels, self.matrix.dst_channels());
        self.dst_channels
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, freq: f32, frames: usize, ch: usize, amp: f32) -> Vec<f32> {
        let mut v = Vec::with_capacity(frames * ch);
        for n in 0..frames {
            let x = amp
                * (2.0 * std::f64::consts::PI * freq as f64 * n as f64 / rate as f64).sin() as f32;
            for _ in 0..ch {
                v.push(x);
            }
        }
        v
    }

    fn run_chunked(
        conv: &mut Converter,
        input: &[f32],
        ch: usize,
        chunk_frames: &[usize],
    ) -> Vec<f32> {
        let mut out = Vec::new();
        let mut pos = 0;
        let mut i = 0;
        while pos < input.len() {
            let n = (chunk_frames[i % chunk_frames.len()] * ch).min(input.len() - pos);
            conv.process(&input[pos..pos + n], &mut out).unwrap();
            pos += n;
            i += 1;
        }
        conv.flush(&mut out).unwrap();
        out
    }

    #[test]
    fn equal_rate_is_bit_exact_across_many_chunks() {
        let src = SourceFormat {
            rate: 44_100,
            channels: 2,
            layout: None,
        };
        let mut conv = Converter::new(src, 44_100, 2, ResamplerKind::Fft).unwrap();
        let input: Vec<f32> = (0..200_000)
            .map(|i| ((i as f32) * 0.000_01).sin())
            .collect();
        let out = run_chunked(&mut conv, &input, 2, &[2048, 1, 333, 4096, 7]);
        assert_eq!(out.len(), input.len());
        assert!(out
            .iter()
            .zip(&input)
            .all(|(a, b)| a.to_bits() == b.to_bits()));
    }

    fn check_upsample(kind: ResamplerKind) {
        let frames = 44_100 * 2;
        let src = SourceFormat {
            rate: 44_100,
            channels: 2,
            layout: None,
        };
        let input = sine(44_100, 1000.0, frames, 2, 0.5);
        let mut conv = Converter::new(src, 48_000, 2, kind).unwrap();
        let out = run_chunked(&mut conv, &input, 2, &[1152, 4096, 17, 2048]);
        let out_frames = out.len() / 2;
        let expected = (frames as u64 * 48_000 + 22_050) / 44_100;
        assert!(
            (out_frames as i64 - expected as i64).abs() <= 1,
            "{out_frames} vs {expected}"
        );
        // Compare against the analytic 1 kHz sine at 48 kHz (skip the edges where the
        // band-limited filter sees the implicit zeros before/after the clip). The sinc
        // resampler reports an integer delay, so allow a sub-sample alignment there.
        let shifts: Vec<f64> = match kind {
            ResamplerKind::Fft => vec![0.0],
            ResamplerKind::Sinc { .. } => (-100..=100).map(|i| i as f64 / 100.0).collect(),
        };
        let mut max_err = f32::MAX;
        for shift in shifts {
            let mut e = 0.0f32;
            for n in 2000..out_frames - 2000 {
                let t = (n as f64 + shift) / 48_000.0;
                let ideal = 0.5 * (2.0 * std::f64::consts::PI * 1000.0 * t).sin() as f32;
                e = e.max((out[n * 2] - ideal).abs());
            }
            max_err = max_err.min(e);
        }
        let mut max_delta = 0.0f32;
        for n in 2000..out_frames - 2000 {
            max_delta = max_delta.max((out[n * 2] - out[(n - 1) * 2]).abs());
            assert_eq!(out[n * 2], out[n * 2 + 1]);
        }
        let bound = 0.5 * 2.0 * std::f32::consts::PI * 1000.0 / 48_000.0;
        assert!(max_delta <= bound * 1.02, "max delta {max_delta} > {bound}");
        assert!(max_err < 2e-3, "max error vs ideal {max_err}");
    }

    #[test]
    fn upsample_44k1_to_48k_fft_is_continuous_and_correct_length() {
        check_upsample(ResamplerKind::Fft);
    }

    #[test]
    fn upsample_44k1_to_48k_sinc_is_continuous_and_correct_length() {
        check_upsample(ResamplerKind::Sinc { sinc_len: 128 });
    }

    #[test]
    fn chunking_does_not_change_resampled_output() {
        let src = SourceFormat {
            rate: 48_000,
            channels: 1,
            layout: None,
        };
        let input = sine(48_000, 440.0, 30_000, 1, 0.3);
        let mut a = Converter::new(src, 44_100, 2, ResamplerKind::Fft).unwrap();
        let mut b = Converter::new(src, 44_100, 2, ResamplerKind::Fft).unwrap();
        let oa = run_chunked(&mut a, &input, 1, &[30_000]);
        let ob = run_chunked(&mut b, &input, 1, &[1, 2, 3, 511, 1024, 7]);
        assert_eq!(oa.len(), ob.len());
        let max = oa
            .iter()
            .zip(&ob)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0, f32::max);
        assert!(max < 1e-6, "chunked differs by {max}");
    }

    /// Final packets shorter than the resampler's chunk (and whole tracks shorter than its
    /// delay) must still come out with the right length.
    #[test]
    fn tiny_inputs_resample_to_the_right_length() {
        for kind in [ResamplerKind::Fft, ResamplerKind::Sinc { sinc_len: 64 }] {
            for (src_rate, dst_rate) in [(44_100, 48_000), (192_000, 48_000), (8_000, 48_000)] {
                for frames in [1usize, 7, 50, 1023, 1025] {
                    let src = SourceFormat {
                        rate: src_rate,
                        channels: 2,
                        layout: None,
                    };
                    let mut conv = Converter::new(src, dst_rate, 2, kind).unwrap();
                    let input = sine(src_rate, 100.0, frames, 2, 0.5);
                    let out = run_chunked(&mut conv, &input, 2, &[3]);
                    let expected =
                        (frames as u64 * dst_rate as u64 + src_rate as u64 / 2) / src_rate as u64;
                    assert_eq!(
                        (out.len() / 2) as u64,
                        expected,
                        "{kind:?} {src_rate}->{dst_rate} {frames} frames"
                    );
                    assert!(out.iter().all(|v| v.is_finite() && v.abs() < 1.0));
                }
            }
        }
    }

    const HALF_SCALE_RMS_DB: f64 = -9.030_899_869_919_435; // 20*log10(0.5/sqrt(2))

    /// Resamples one second (plus a little) of a 0.5-amplitude stereo sine and returns the
    /// RMS level, in dBFS, of channel 0 with `skip` frames ignored at each edge.
    fn tone_level_db(
        src_rate: u32,
        dst_rate: u32,
        freq: f32,
        kind: ResamplerKind,
        skip: impl Fn(usize) -> usize,
    ) -> f64 {
        let frames = src_rate as usize + src_rate as usize / 4;
        let src = SourceFormat {
            rate: src_rate,
            channels: 2,
            layout: None,
        };
        let input = sine(src_rate, freq, frames, 2, 0.5);
        let mut conv = Converter::new(src, dst_rate, 2, kind).unwrap();
        let out = run_chunked(&mut conv, &input, 2, &[1152, 4096, 17, 2048]);
        let n = out.len() / 2;
        let skip = skip(n);
        let range = skip..n - skip;
        let len = range.len() as f64;
        let ms = range.map(|i| (out[i * 2] as f64).powi(2)).sum::<f64>() / len;
        10.0 * ms.log10()
    }

    fn assert_flat(src_rate: u32, dst_rate: u32, freq: f32, kind: ResamplerKind, skip_edges: bool) {
        let db = if skip_edges {
            tone_level_db(src_rate, dst_rate, freq, kind, |_| 4000)
        } else {
            tone_level_db(src_rate, dst_rate, freq, kind, |n| n / 4)
        };
        let dev = db - HALF_SCALE_RMS_DB;
        assert!(
            dev.abs() < 0.1,
            "{kind:?} {src_rate}->{dst_rate} {freq} Hz: {dev:+.3} dB"
        );
    }

    /// The FFT block must be large enough on the small side of the rate pair that rubato's
    /// anti-alias cutoff stays above 20 kHz. With the old fixed 1024-frame chunk these were
    /// -10.9, -14.9 and -10.3 dB.
    #[test]
    fn fft_passband_flat_hi_res_downsampling() {
        assert_flat(176_400, 44_100, 18_000.0, ResamplerKind::Fft, false);
        assert_flat(192_000, 48_000, 20_000.0, ResamplerKind::Fft, false);
        assert_flat(88_200, 44_100, 20_000.0, ResamplerKind::Fft, false);
        // Common pairs stay flat too.
        assert_flat(44_100, 48_000, 20_000.0, ResamplerKind::Fft, false);
        assert_flat(48_000, 44_100, 20_000.0, ResamplerKind::Fft, false);
        assert_flat(192_000, 44_100, 20_000.0, ResamplerKind::Fft, false);
    }

    /// A stored "taps" value of 32 must not roll off the treble: the converter raises it to
    /// the sinc floor (and doubles it for 4x downsampling).
    #[test]
    fn sinc_default_len_is_flat_to_20k() {
        let kind = ResamplerKind::Sinc { sinc_len: 32 };
        assert_flat(44_100, 48_000, 20_000.0, kind, true);
        assert_flat(192_000, 48_000, 20_000.0, kind, true);
    }

    #[test]
    fn sinc_len_floor_and_cap() {
        assert_eq!(effective_sinc_len(16, 44_100, 48_000), 256);
        assert_eq!(effective_sinc_len(32, 48_000, 44_100), 256);
        assert_eq!(effective_sinc_len(300, 44_100, 48_000), 304);
        assert_eq!(effective_sinc_len(512, 44_100, 48_000), 512);
        assert_eq!(effective_sinc_len(4096, 44_100, 48_000), 1024);
        // 192k -> 48k (and 176.4k -> 44.1k, 192k -> 44.1k) downsample by 4x or more.
        assert_eq!(effective_sinc_len(32, 192_000, 48_000), 512);
        assert_eq!(effective_sinc_len(32, 176_400, 44_100), 512);
        assert_eq!(effective_sinc_len(32, 192_000, 44_100), 512);
        assert_eq!(effective_sinc_len(768, 192_000, 48_000), 1024);
        // 96k -> 48k is only 2x.
        assert_eq!(effective_sinc_len(32, 96_000, 48_000), 256);
    }

    #[test]
    fn fft_blocks_are_sized_from_the_rate_pair() {
        for (src_rate, dst_rate, fft_in, fft_out) in [
            (44_100, 48_000, 2058, 2240),
            (48_000, 44_100, 2240, 2058),
            (192_000, 48_000, 8192, 2048),
            (176_400, 44_100, 8192, 2048),
            (192_000, 44_100, 8960, 2058),
            (88_200, 44_100, 4096, 2048),
            (8_000, 48_000, 2048, 12_288),
        ] {
            let rs = StreamResampler::new(src_rate, dst_rate, 2, ResamplerKind::Fft).unwrap();
            assert_eq!(
                (rs.inner.input_frames_next(), rs.inner.output_frames_max()),
                (fft_in, fft_out),
                "{src_rate}->{dst_rate}"
            );
            assert_eq!(rs.inner.output_delay(), fft_out / 2);
        }
    }

    /// Coprime-ish pairs whose minimal block exceeds the cap fall back to sinc and still
    /// produce the exact output length.
    #[test]
    fn fft_falls_back_to_sinc_for_awkward_pairs() {
        let (src_rate, dst_rate) = (44_100, 48_001); // gcd 1
        let rs = StreamResampler::new(src_rate, dst_rate, 2, ResamplerKind::Fft).unwrap();
        assert_eq!(rs.inner.input_frames_next(), RESAMPLER_CHUNK);
        let src = SourceFormat {
            rate: src_rate,
            channels: 2,
            layout: None,
        };
        let frames = 10_000;
        let mut conv = Converter::new(src, dst_rate, 2, ResamplerKind::Fft).unwrap();
        let out = run_chunked(
            &mut conv,
            &sine(src_rate, 1000.0, frames, 2, 0.5),
            2,
            &[333],
        );
        let expected = (frames as u64 * dst_rate as u64 + src_rate as u64 / 2) / src_rate as u64;
        assert_eq!((out.len() / 2) as u64, expected);
        // A zero rate is an error, not a panic.
        assert!(StreamResampler::new(0, 48_000, 2, ResamplerKind::Fft).is_err());
        assert!(StreamResampler::new(48_000, 0, 2, ResamplerKind::Fft).is_err());
    }

    /// RMS (dBFS) of channel 0 minus a 0.5-amplitude 1 kHz sine at 48 kHz delayed by `shift`
    /// output frames, over frames 2000..len-2000.
    fn residual_dbfs(out: &[f32], shift: f64) -> f64 {
        let n = out.len() / 2;
        let range = 2000..n - 2000;
        let len = range.len() as f64;
        let ms = range
            .map(|i| {
                let t = (i as f64 + shift) / 48_000.0;
                let ideal = 0.5 * (2.0 * std::f64::consts::PI * 1000.0 * t).sin();
                (out[i * 2] as f64 - ideal).powi(2)
            })
            .sum::<f64>()
            / len;
        10.0 * ms.log10()
    }

    fn upsample_1k(kind: ResamplerKind) -> Vec<f32> {
        let frames = 44_100 * 3;
        let src = SourceFormat {
            rate: 44_100,
            channels: 2,
            layout: None,
        };
        let input = sine(44_100, 1000.0, frames, 2, 0.5);
        let mut conv = Converter::new(src, 48_000, 2, kind).unwrap();
        run_chunked(&mut conv, &input, 2, &[1152, 4096, 17, 2048])
    }

    /// The f64 resampler core keeps the resampler's own error near the f32 I/O quantisation
    /// floor (about -160 dBFS RMS). An f32 core measured about -121 dBFS with the current
    /// FFT block sizes (-139 dBFS with the old 1024-frame blocks).
    #[test]
    fn fft_resampler_noise_floor_below_f32_core() {
        let out = upsample_1k(ResamplerKind::Fft);
        // The FFT resampler's delay is exact: no alignment search.
        let db = residual_dbfs(&out, 0.0);
        assert!(db < -152.0, "FFT residual {db:.1} dBFS");
    }

    #[test]
    fn sinc_resampler_noise_floor_below_f32_core() {
        let out = upsample_1k(ResamplerKind::Sinc { sinc_len: 128 });
        // The sinc resampler reports an integer delay: find the sub-sample alignment, first
        // on a coarse grid (as in check_upsample), then by golden-section refinement.
        let mut best = (-100..=100)
            .map(|i| i as f64 / 100.0)
            .min_by(|a, b| residual_dbfs(&out, *a).total_cmp(&residual_dbfs(&out, *b)))
            .unwrap();
        let (mut lo, mut hi) = (best - 0.01, best + 0.01);
        let phi = (5f64.sqrt() - 1.0) / 2.0;
        for _ in 0..60 {
            let a = hi - phi * (hi - lo);
            let b = lo + phi * (hi - lo);
            if residual_dbfs(&out, a) < residual_dbfs(&out, b) {
                hi = b;
            } else {
                lo = a;
            }
            best = (lo + hi) / 2.0;
        }
        // f64 core: about -160 dBFS; an f32 core measured about -111 dBFS.
        let db = residual_dbfs(&out, best);
        assert!(db < -150.0, "Sinc residual {db:.1} dBFS (shift {best})");
    }
}
