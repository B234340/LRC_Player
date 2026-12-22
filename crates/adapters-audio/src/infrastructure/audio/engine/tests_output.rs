//! Rendered-audio tests of the stages between the EQs and the volume: channel tools.
//! They drive a [`Renderer`] directly, or a whole engine with `OutputMode::Manual`.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::channel_tools::ChannelCoeffs;
use super::dsp::EqCoeffs;
use super::peq::PeqCoeffs;
use super::renderer::{new_pair, Feeder, Marker, RenderConfig, Renderer, RtCommand, RtShared};
use super::tests_dsp::{cycles_sine_1k, decode_all, manual_engine, offset_sine, one_peak, render, write_wav, TempDir};
use super::*;

/// A renderer playing one endless track, fed block by block.
struct Player {
    feeder: Feeder,
    renderer: Renderer,
    shared: Arc<RtShared>,
    channels: usize,
    /// Frames fed so far.
    pos: usize,
}

const BLOCK: usize = 240;

impl Player {
    fn new(rate: u32, channels: usize, volume: f32, setup: &[RtCommand]) -> Self {
        let shared = Arc::new(RtShared::new(volume));
        let cfg = RenderConfig { rate, channels, ring_frames: 8192, prebuffer_frames: 64, fade_frames: 64 };
        let (mut feeder, mut renderer) = new_pair(cfg, shared.clone());
        renderer.set_realtime_clock(false);
        for c in setup {
            assert!(feeder.command(*c));
        }
        assert!(feeder.flush(1));
        let at = feeder.logical_written();
        assert!(feeder.marker(Marker::TrackStart { gen: 1, at, seq: 1, base_frames: 0 }));
        Self { feeder, renderer, shared, channels, pos: 0 }
    }

    fn command(&mut self, c: RtCommand) {
        assert!(self.feeder.command(c));
    }

    /// Plays `blocks` blocks of `signal(frame, channel)`; returns the interleaved output.
    fn play(&mut self, blocks: usize, signal: impl Fn(usize, usize) -> f32) -> Vec<f32> {
        let mut out = vec![0.0; blocks * BLOCK * self.channels];
        for block in out.chunks_exact_mut(BLOCK * self.channels) {
            let input: Vec<f32> = (self.pos..self.pos + BLOCK)
                .flat_map(|n| (0..self.channels).map(move |c| (n, c)))
                .map(|(n, c)| signal(n, c))
                .collect();
            self.pos += BLOCK;
            self.feeder.push(&input);
            self.renderer.render(block, 0);
        }
        out
    }
}

fn sine(freq: f64, amplitude: f64, rate: u32, n: usize) -> f32 {
    (amplitude * (std::f64::consts::TAU * freq * n as f64 / rate as f64).sin()) as f32
}

fn channel(out: &[f32], channels: usize, c: usize) -> Vec<f32> {
    out.iter().skip(c).step_by(channels).copied().collect()
}

fn peak(x: &[f32]) -> f32 {
    x.iter().fold(0.0, |m, v| m.max(v.abs()))
}

fn max_step(x: &[f32]) -> f32 {
    x.windows(2).fold(0.0, |m, w| m.max((w[1] - w[0]).abs()))
}

fn tools(t: ChannelTools, channels: usize) -> RtCommand {
    RtCommand::SetChannelTools(ChannelCoeffs::new(&t, channels))
}

fn eqs(peq: &ParametricEq, rate: u32) -> RtCommand {
    RtCommand::SetEqs { eq: EqCoeffs::BYPASS, peq: PeqCoeffs::from_settings(peq, rate), gain: 1.0 }
}

const NEUTRAL: ChannelTools =
    ChannelTools { swap: ChannelSwap::Off, balance: 0.0, invert_left: false, invert_right: false };

/// Without an EQ every tool gives exactly the expected samples; channels beyond the first two
/// and mono outputs are untouched.
#[test]
fn channel_tools_render_exact_samples() {
    let signal = |n: usize, c: usize| ((n * 7 + c * 311) % 1000) as f32 / 1000.0 - 0.45;
    let plain = |n: usize, c: usize| signal(n, c);
    type Expected<'a> = &'a dyn Fn(usize, usize) -> f32;
    let cases: [(ChannelTools, Expected); 7] = [
        (NEUTRAL, &plain),
        (ChannelTools { swap: ChannelSwap::AfterEq, ..NEUTRAL }, &|n, c| signal(n, [1, 0, 2][c])),
        (ChannelTools { swap: ChannelSwap::BeforeEq, ..NEUTRAL }, &|n, c| signal(n, [1, 0, 2][c])),
        (ChannelTools { invert_left: true, ..NEUTRAL }, &|n, c| signal(n, c) * [-1.0, 1.0, 1.0][c]),
        (ChannelTools { invert_right: true, ..NEUTRAL }, &|n, c| signal(n, c) * [1.0, -1.0, 1.0][c]),
        (ChannelTools { balance: 0.25, ..NEUTRAL }, &|n, c| signal(n, c) * [0.75, 1.0, 1.0][c]),
        (ChannelTools { balance: -1.0, ..NEUTRAL }, &|n, c| signal(n, c) * [1.0, 0.0, 1.0][c]),
    ];
    for (t, expected) in cases {
        for channels in [2, 3] {
            let mut p = Player::new(48_000, channels, 1.0, &[tools(t, channels)]);
            let out = p.play(8, signal);
            for (i, v) in out.iter().enumerate() {
                let (n, c) = (i / channels, i % channels);
                assert_eq!(*v, expected(n, c), "{t:?}, {channels} channels, frame {n} channel {c}");
            }
            assert_eq!(p.shared.processing_active.load(Ordering::Relaxed), t != NEUTRAL, "{t:?}");
        }
        let mut mono = Player::new(48_000, 1, 1.0, &[tools(t, 1)]);
        assert!(mono.play(8, signal).iter().enumerate().all(|(n, v)| *v == signal(n, 0)), "{t:?} mono");
        assert!(!mono.shared.processing_active.load(Ordering::Relaxed));
    }
}

/// With separate L/R filters the position of the swap decides which filter a recording channel
/// gets, and polarity/balance belong to the output side either way.
#[test]
fn swap_position_relative_to_separate_eq() {
    // The left filter raises 1 kHz by 6 dB, the right one lowers it by 6 dB.
    let peq = ParametricEq {
        channel_mode: PeqChannelMode::Separate,
        right: PeqChannel { preamp_db: 0.0, filters: one_peak(1000.0, -6.0, 1.0).filters },
        ..one_peak(1000.0, 6.0, 1.0)
    };
    // Only the recording's left channel has a signal.
    let signal = |n: usize, c: usize| if c == 0 { sine(1000.0, 0.2, 48_000, n) } else { 0.0 };
    let levels = |peq: &ParametricEq, t: ChannelTools| {
        let mut p = Player::new(48_000, 2, 1.0, &[eqs(peq, 48_000), tools(t, 2)]);
        let out = p.play(60, signal);
        let tail = &out[out.len() / 2..];
        [0, 1].map(|c| peak(&channel(tail, 2, c)) / 0.2)
    };
    let close = |got: [f32; 2], want: [f32; 2]| {
        assert!(got.iter().zip(want).all(|(g, w)| (g - w).abs() < 0.01), "{got:?} instead of {want:?}")
    };
    let (up, down) = (10f32.powf(0.3), 10f32.powf(-0.3));
    let after = ChannelTools { swap: ChannelSwap::AfterEq, ..NEUTRAL };
    let before = ChannelTools { swap: ChannelSwap::BeforeEq, ..NEUTRAL };
    close(levels(&peq, NEUTRAL), [up, 0.0]);
    close(levels(&peq, after), [0.0, up]);
    close(levels(&peq, before), [0.0, down]);
    close(levels(&peq, ChannelTools { balance: -0.5, ..after }), [0.0, up / 2.0]);
    close(levels(&peq, ChannelTools { balance: 1.0, ..before }), [0.0, down]);
    // Linked: no difference.
    let linked = one_peak(1000.0, 6.0, 1.0);
    close(levels(&linked, after), [0.0, up]);
    close(levels(&linked, before), [0.0, up]);
}

/// The largest sample-to-sample step stays that of the signal, whatever is switched while it
/// plays (a hard polarity flip or swap would step by up to twice the amplitude).
#[test]
fn channel_tool_changes_do_not_click() {
    let signal = |n: usize, c: usize| sine([200.0, 330.0][c], 0.5, 48_000, n);
    let settings = [
        ChannelTools { swap: ChannelSwap::AfterEq, ..NEUTRAL },
        ChannelTools { invert_left: true, ..NEUTRAL },
        ChannelTools { balance: 1.0, ..NEUTRAL },
        ChannelTools { swap: ChannelSwap::BeforeEq, balance: -1.0, invert_left: true, invert_right: true },
        NEUTRAL,
    ];
    let mut p = Player::new(48_000, 2, 1.0, &[]);
    p.play(4, signal);
    let mut out = Vec::new();
    for i in 0..40 {
        p.command(tools(settings[i % settings.len()], 2));
        // Also shorter than the 20 ms crossfade: the next change waits for its end.
        out.extend(p.play(1 + i % 7, signal));
    }
    // A dragged balance: a new value every block.
    for i in 0..=100 {
        p.command(tools(ChannelTools { balance: i as f32 / 50.0 - 1.0, ..NEUTRAL }, 2));
        out.extend(p.play(1, signal));
    }
    for c in 0..2 {
        // 330 Hz at 0.5: 0.0216 per sample; the crossfade adds at most 1 / 960 of the span.
        let step = max_step(&channel(&out, 2, c));
        assert!(step < 0.024, "channel {c}: step {step}");
    }
    // Back at neutral the samples are exact again.
    p.command(tools(NEUTRAL, 2));
    p.play(12, signal);
    let from = p.pos;
    let out = p.play(4, signal);
    assert!(out.iter().enumerate().all(|(i, v)| *v == signal(from + i / 2, i % 2)));
}

/// Through the engine: shown in the signal path while active, never bit-perfect then, kept by a
/// reopened output, a track change and an EQ comparison.
#[test]
fn channel_tools_survive_reopening_tracks_and_eq_comparison() {
    let dir = TempDir::new("channel_tools");
    let (a, b) = (dir.file("a.wav"), dir.file("b.wav"));
    write_wav(&a, 48_000, 2, &offset_sine(48_000, 440.0, 0, 48_000 * 10));
    write_wav(&b, 48_000, 2, &offset_sine(48_000, 330.0, 0, 48_000 * 10));
    let engine = manual_engine(48_000, 2);
    // The file has L > 0 and R < 0 throughout, about 0.45 and -0.45 at most.
    let check = |swapped: bool, inverted: bool, what: &str| {
        engine.sync();
        for _ in 0..20 {
            render(&engine, 2, 480);
        }
        let out = render(&engine, 2, 480);
        let l = if swapped != inverted { -1.0 } else { 1.0 };
        let r = if swapped { 1.0 } else { -1.0 };
        assert!(out.chunks_exact(2).all(|f| f[0] * l > 0.0 && f[1] * r > 0.0), "{what}");
        let s = engine.snapshot().signal.unwrap();
        assert_eq!(s.channel_tools.is_some(), swapped || inverted, "{what}");
        assert_eq!(s.bit_perfect, s.channel_tools.is_none(), "{what}");
        assert_eq!(engine.rt.processing_active.load(Ordering::Relaxed), !s.bit_perfect, "{what}");
        assert_eq!(s.headroom_db, 0.0, "{what}");
    };
    engine.load(a, 0, true);
    check(false, false, "off");
    let t = ChannelTools { swap: ChannelSwap::AfterEq, invert_left: true, ..Default::default() };
    engine.set_channel_tools(t);
    check(true, true, "on");
    assert_eq!(engine.snapshot().signal.unwrap().channel_tools, Some(t));
    engine.set_output_device(None);
    check(true, true, "reopened");
    engine.load(b, 0, true);
    check(true, true, "next track");
    engine.set_eq_chain(EqSettings::default(), one_peak(1000.0, 6.0, 1.0), -3.0);
    engine.sync();
    render(&engine, 2, 480);
    assert_eq!(engine.snapshot().signal.unwrap().channel_tools, Some(t), "during a comparison");
    engine.set_eq_chain(EqSettings::default(), ParametricEq::default(), 0.0);
    check(true, true, "after a comparison");
    // The last of several quick changes wins.
    engine.set_channel_tools(ChannelTools::default());
    engine.set_channel_tools(ChannelTools { swap: ChannelSwap::BeforeEq, ..Default::default() });
    check(true, false, "swap before the EQ");
    engine.set_channel_tools(ChannelTools { balance: f32::NAN, ..Default::default() });
    check(false, false, "off again");

    // A mono output has no sides.
    let mono = manual_engine(48_000, 1);
    mono.set_channel_tools(t);
    let path = dir.file("mono.wav");
    write_wav(&path, 48_000, 1, &cycles_sine_1k(24_000));
    mono.load(path.clone(), 0, true);
    let out = render(&mono, 1, 4800);
    assert_eq!(out[..], decode_all(&path)[..4800]);
    assert_eq!(mono.snapshot().signal.unwrap().channel_tools, None);
}
