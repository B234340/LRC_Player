//! Rendered-audio tests of the stages between the EQs and the volume: channel tools and the
//! low-volume compensation.
//! They drive a [`Renderer`] directly, or a whole engine with `OutputMode::Manual`.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::channel_tools::ChannelCoeffs;
use super::dsp::{auto_headroom_db, db_to_linear, EqCoeffs};
use super::peq::PeqCoeffs;
use super::renderer::{new_pair, Feeder, Marker, RenderConfig, Renderer, RtCommand, RtShared};
use super::tests_dsp::{
    cycles_sine_1k, decode_all, manual_engine, offset_sine, one_peak, pink_noise, render, write_wav, TempDir,
};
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

// ----- low-volume compensation ----------------------------------------------------------------

const FULL: LowVolumeCompensation = LowVolumeCompensation { enabled: true, reference: 1.0, strength: 1.0 };

fn db(x: f32) -> f32 {
    20.0 * x.log10()
}

fn vol(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Rendered level (dB) of a steady tone relative to its input, per channel.
fn tone_gain_db(rate: u32, channels: usize, volume: f32, setup: &[RtCommand], freq: f64) -> Vec<f32> {
    let mut p = Player::new(rate, channels, volume, setup);
    p.play(rate as usize / 4 / BLOCK, |n, _| sine(freq, 0.2, rate, n));
    let out = p.play(rate as usize / 8 / BLOCK, |n, _| sine(freq, 0.2, rate, n));
    (0..channels).map(|c| db(peak(&channel(&out, channels, c)) / 0.2)).collect()
}

/// The rendered boost is the previewed one, from the first volume on, at every rate and on
/// every channel.
#[test]
fn low_volume_boost_renders_as_previewed() {
    for (rate, channels) in [(44_100, 2), (48_000, 1), (48_000, 6), (96_000, 2), (192_000, 2)] {
        for (settings, volume_db) in [
            (FULL, -10.2),
            (FULL, -45.0),
            (LowVolumeCompensation { strength: 0.5, ..FULL }, -20.5),
            (LowVolumeCompensation { reference: vol(-12.0), ..FULL }, -22.5),
        ] {
            for freq in [40.0, 1000.0, 11_000.0] {
                let volume = vol(volume_db);
                let want = volume_db + low_volume_response_db(&settings, volume, rate, &[freq])[0];
                for got in tone_gain_db(rate, channels, volume, &[RtCommand::SetLowVolume(settings)], freq as f64) {
                    let what = format!("{settings:?} at {volume_db} dB, {freq} Hz, {rate} Hz x {channels}");
                    assert!((got - want).abs() < 0.1, "{what}: {got} instead of {want}");
                }
            }
        }
    }
    let r = low_volume_response_db(&FULL, vol(-30.0), 48_000, &[10.0, 1000.0, 20_000.0]);
    assert!(r[0] > 11.0 && r[1] < 1.0 && r[2] > 5.0, "{r:?}");
}

/// At or above the reference, or switched off, the samples are exactly those without it.
#[test]
fn low_volume_compensation_is_an_exact_bypass_when_neutral() {
    let signal = |n: usize, c: usize| ((n * 7 + c * 311) % 1000) as f32 / 1000.0 - 0.45;
    let off = LowVolumeCompensation { enabled: false, ..FULL };
    let half = LowVolumeCompensation { reference: 0.5, ..FULL };
    let none = LowVolumeCompensation { strength: 0.0, ..FULL };
    for (settings, volume) in [(FULL, 1.0), (FULL, 1.5), (half, 0.5), (half, 0.7), (off, 0.1), (none, 0.1)] {
        let mut p = Player::new(48_000, 2, volume, &[RtCommand::SetLowVolume(settings)]);
        for (i, v) in p.play(8, signal).iter().enumerate() {
            assert_eq!(*v, signal(i / 2, i % 2) * volume, "{settings:?} at {volume}, sample {i}");
        }
        let changed = p.shared.processing_active.load(Ordering::Relaxed);
        assert_eq!(changed, volume != 1.0, "{settings:?} at {volume}");
    }
}

/// Full-scale bass and treble while the volume jumps about: the limiter never acts and the
/// sound is never louder than the same volume moves reach at their loudest. A boosting EQ with
/// its automatic headroom changes nothing about that.
#[test]
fn volume_jumps_never_reach_the_limiter() {
    let peq = ParametricEq {
        filters: vec![PeqFilter { kind: FilterKind::LowShelf, freq_hz: 90.0, gain_db: 10.0, q: 0.7 }],
        ..one_peak(1000.0, 0.0, 1.0)
    };
    let with_headroom = RtCommand::SetEqs {
        eq: EqCoeffs::BYPASS,
        peq: PeqCoeffs::from_settings(&peq, 48_000),
        gain: db_to_linear(auto_headroom_db(&EqSettings::default(), &peq, 48_000)),
    };
    for setup in [&[][..], &[with_headroom][..]] {
        for freq in [30.0, 45.0, 12_000.0] {
            let signal = |n: usize, _: usize| sine(freq, 0.999, 48_000, n);
            let mut p = Player::new(48_000, 2, 0.01, setup);
            p.command(RtCommand::SetLowVolume(FULL));
            p.play(60, signal);
            for i in 0..120 {
                // Up, down, and (every third) again before the crossfade is over.
                let volume = [1.0, 0.01, 0.3, 1.0, 0.0, 0.9, 0.05][i % 7];
                p.shared.set_volume(volume);
                let out = p.play([20, 7, 2][i % 3], signal);
                assert!(peak(&out) <= 1.0);
                let limited = p.shared.limiter_ns.load(Ordering::Relaxed) != 0;
                assert!(!limited, "{freq} Hz: limiter after change {i} to {volume}");
            }
        }
    }
}

/// A jump up rises steadily to the new level: no bass overshoot from the old boost, no wait
/// that could be noticed, and exact samples at the end. A jump down does not swell either.
#[test]
fn volume_jumps_rise_and_fall_without_overshoot() {
    let signal = |n: usize, _: usize| sine(50.0, 0.8, 48_000, n);
    for (from, to) in [(0.01, 1.0), (0.03, 0.3), (1.0, 0.01), (0.3, 0.03)] {
        let mut p = Player::new(48_000, 2, from, &[RtCommand::SetLowVolume(FULL)]);
        p.play(80, signal);
        let before = peak(&channel(&p.play(8, signal), 2, 0));
        p.shared.set_volume(to);
        let out = channel(&p.play(40, signal), 2, 0);
        let after = peak(&channel(&p.play(8, signal), 2, 0));
        let top = before.max(after);
        assert!(peak(&out) <= top * 1.02, "{from} -> {to}: {} above {top}", peak(&out));
        // Settled within 100 ms (one 20 ms period of the tone from there on).
        let settled = peak(&out[4800..5760]);
        assert!((db(settled) - db(after)).abs() < 0.3, "{from} -> {to}: {settled}, then {after}");
    }
    let mut p = Player::new(48_000, 2, 0.01, &[RtCommand::SetLowVolume(FULL)]);
    p.play(40, signal);
    p.shared.set_volume(1.0);
    p.play(60, signal);
    let from = p.pos;
    let out = p.play(4, signal);
    assert!(out.iter().enumerate().all(|(i, v)| *v == signal(from + i / 2, 0)));

    // Falling from full volume or a slightly boosted one, at every phase of the tone: the volume
    // is down before the boost is up.
    for (volume, freq) in [(1.0, 50.0), (0.88, 50.0), (1.0, 100.0), (0.88, 100.0), (1.0, 11_000.0)] {
        for phase in 0..24 {
            let signal = |n: usize, _: usize| sine(freq, 0.999, 48_000, n + phase * 40);
            let mut p = Player::new(48_000, 2, volume, &[RtCommand::SetLowVolume(FULL)]);
            p.play(80, signal);
            let before = peak(&p.play(8, signal));
            p.shared.set_volume(0.01);
            let out = peak(&p.play(40, signal));
            assert!(out <= before * 1.001, "{freq} Hz from {volume}, phase {phase}: {out} above {before}");
            assert_eq!(p.shared.limiter_ns.load(Ordering::Relaxed), 0);
        }
    }
}

/// Dragging the volume and the settings: no step beyond the signal's own slope and that of the
/// volume smoothing, which the same moves without compensation have as well.
#[test]
fn low_volume_changes_do_not_click() {
    let signal = |n: usize, _: usize| sine(60.0, 0.9, 48_000, n);
    let run = |on: bool| {
        let mut p = Player::new(48_000, 2, 1.0, &[]);
        p.play(8, signal);
        let mut out = Vec::new();
        for i in 0..600 {
            // Two slow drags over the whole range, the settings changing on the way.
            let drag = (i as f32 / 150.0 - 1.0).rem_euclid(2.0) - 1.0;
            p.shared.set_volume(drag.abs().powi(3));
            if i % 90 == 0 {
                let strength = [1.0, 0.3, 0.7][i / 90 % 3];
                let enabled = on && i % 270 != 180;
                p.command(RtCommand::SetLowVolume(LowVolumeCompensation { enabled, strength, ..FULL }));
            }
            out.extend(p.play(1, signal));
        }
        max_step(&channel(&out, 2, 0))
    };
    let (with, without) = (run(true), run(false));
    // 60 Hz at 0.9: 0.0071 per sample.
    assert!(without < 0.0085 && with < 0.0085, "{with}, without compensation {without}");
}

/// Through the engine: works from the initial volume, follows every volume change but not
/// mute, survives a reopened output, a track at another rate, and an EQ comparison.
#[test]
fn low_volume_compensation_follows_the_engine_volume() {
    let dir = TempDir::new("low_volume");
    let tone = |rate: u32| -> Vec<i16> {
        (0..rate as usize * 20)
            .flat_map(|n| [(sine(50.0, 0.5, rate, n) * 32767.0) as i16; 2])
            .collect()
    };
    let (a, b) = (dir.file("a.wav"), dir.file("b.wav"));
    write_wav(&a, 48_000, 2, &tone(48_000));
    write_wav(&b, 44_100, 2, &tone(44_100));
    let start = |volume: f32, rate: u32| {
        AudioEngine::new(EngineConfig {
            output: OutputMode::Manual { sample_rate: rate, channels: 2 },
            ring_ms: 500,
            prebuffer_ms: 100,
            volume,
            ..Default::default()
        })
        .unwrap()
    };
    // `extra_db`: gains besides the volume and the compensation.
    let check = |engine: &AudioEngine, volume_db: f32, on: bool, extra_db: f32, what: &str| {
        engine.sync();
        for _ in 0..30 {
            render(engine, 2, 480);
        }
        let s = engine.snapshot().signal.unwrap();
        let rate = s.output.sample_rate;
        let settings = LowVolumeCompensation { enabled: on, ..FULL };
        let boost = low_volume_response_db(&settings, vol(volume_db), rate, &[50.0])[0];
        assert_eq!(boost > 0.0, s.low_volume.is_some(), "{what}");
        assert_eq!(s.low_volume, settings.boost(vol(volume_db)), "{what}");
        assert!(s.low_volume.is_none() || !s.bit_perfect, "{what}");
        let level = db(peak(&channel(&render(engine, 2, 4800), 2, 0)) / 0.5);
        let want = volume_db + boost + extra_db;
        assert!((level - want).abs() < 0.1, "{what}: {level} instead of {want}");
    };
    let engine = start(vol(-20.5), 48_000);
    engine.set_low_volume_compensation(FULL);
    engine.load(a.clone(), 0, true);
    check(&engine, -20.5, true, 0.0, "initial volume");
    engine.set_volume(vol(-10.5));
    check(&engine, -10.5, true, 0.0, "louder");
    engine.set_volume(vol(-40.0));
    check(&engine, -40.0, true, 0.0, "very quiet");
    engine.set_output_device(None);
    check(&engine, -40.0, true, 0.0, "reopened");
    engine.set_volume(1.0);
    check(&engine, 0.0, true, 0.0, "full volume");
    assert!(engine.snapshot().signal.unwrap().bit_perfect);
    engine.set_volume(vol(-15.5));
    check(&engine, -15.5, true, 0.0, "quiet again");

    engine.set_muted(true);
    engine.sync();
    for _ in 0..30 {
        render(&engine, 2, 480);
    }
    let s = engine.snapshot().signal.unwrap();
    assert_eq!((s.volume, s.low_volume), (0.0, FULL.boost(vol(-15.5))), "mute");
    assert_eq!(peak(&render(&engine, 2, 480)), 0.0);
    engine.set_muted(false);
    check(&engine, -15.5, true, 0.0, "unmuted");

    // A comparison changes neither the setting nor the boost.
    engine.set_eq_chain(EqSettings::default(), ParametricEq::default(), -3.0);
    check(&engine, -15.5, true, -3.0, "comparison trim");
    engine.set_eq_chain(EqSettings::default(), ParametricEq::default(), 0.0);
    // Another source rate (resampled: the engine's 1 dB of headroom).
    engine.load(b.clone(), 0, true);
    check(&engine, -15.5, true, -1.0, "44.1 kHz track");
    engine.set_low_volume_compensation(LowVolumeCompensation { enabled: false, ..FULL });
    check(&engine, -15.5, false, -1.0, "off");

    // The same at another device rate.
    let engine = start(vol(-20.5), 44_100);
    engine.set_low_volume_compensation(FULL);
    engine.load(b, 0, true);
    check(&engine, -20.5, true, 0.0, "44.1 kHz output");
}

/// EQs matched for the volume stay matched with the compensation on, which applies equally to
/// both sides of a comparison (without [`eq_loudness_at_volume`] only roughly). Measured on pink
/// noise with the `ebur128` crate.
#[test]
fn eq_comparison_stays_matched_with_low_volume_compensation() {
    const RATE: u32 = 48_000;
    let off = EqSettings::default();
    let mut smile = EqSettings { enabled: true, ..off };
    smile.bands_db = [6.0, 5.0, 3.0, 0.0, -2.0, -3.0, -1.0, 2.0, 4.0, 6.0];
    let none = ParametricEq::default();
    let noise = pink_noise(RATE, RATE as usize * 6);
    let settings = LowVolumeCompensation { enabled: true, ..Default::default() };
    let measure = |eq: &EqSettings, peq: &ParametricEq, trim: f32, settings: LowVolumeCompensation| {
        let gain = db_to_linear(auto_headroom_db(eq, peq, RATE) + trim);
        let eqs = RtCommand::SetEqs {
            eq: EqCoeffs::from_settings(eq, RATE),
            peq: PeqCoeffs::from_settings(peq, RATE),
            gain,
        };
        let mut p = Player::new(RATE, 2, vol(-25.0), &[eqs, RtCommand::SetLowVolume(settings)]);
        let out = p.play(noise.len() / 2 / BLOCK, |n, c| noise[n * 2 + c]);
        let mut meter = ebur128::EbuR128::new(2, RATE, ebur128::Mode::I).unwrap();
        meter.add_frames_f32(&out).unwrap();
        assert_eq!(p.shared.limiter_ns.load(Ordering::Relaxed), 0);
        meter.loudness_global().unwrap() as f32
    };
    for (name, eq, peq) in [
        ("smile", smile, none.clone()),
        ("presence", off, one_peak(3000.0, 8.0, 1.0)),
        ("less bass", off, ParametricEq { preamp_db: -4.0, ..one_peak(80.0, -8.0, 0.7) }),
    ] {
        for settings in [settings, LowVolumeCompensation { strength: 1.0, ..settings }] {
            let compare = |a: EqLoudness, b: EqLoudness| {
                let (ta, tb) = match_eq_loudness(a, b);
                let (a, b) = (measure(&off, &none, ta, settings), measure(&eq, &peq, tb, settings));
                (a - b).abs()
            };
            let at = |eq, peq| eq_loudness_at_volume(eq, peq, true, RATE, &settings, vol(-25.0));
            let plain = |eq, peq| eq_loudness(eq, peq, true, RATE);
            let matched = compare(at(&off, &none), at(&eq, &peq));
            let roughly = compare(plain(&off, &none), plain(&eq, &peq));
            println!("{name}, strength {}: {matched:.2} dB apart, {roughly:.2} without", settings.strength);
            assert!(matched < 0.3 && roughly < 1.5, "{name}, {settings:?}: {matched} and {roughly} dB");
        }
    }
}
