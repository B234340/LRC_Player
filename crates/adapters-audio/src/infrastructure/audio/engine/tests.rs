//! Engine-level tests. They run without an audio device: the engine uses
//! `OutputMode::Manual` and the test thread drives the renderer.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::source::TrackSource;
use super::*;

// ---------- helpers ------------------------------------------------------------------------

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let p =
            std::env::temp_dir().join(format!("lrc_engine_test_{}_{}", std::process::id(), name));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Writes a 16-bit PCM WAV.
fn write_wav(path: &Path, rate: u32, channels: u16, samples: &[i16]) {
    let data_len = (samples.len() * 2) as u32;
    let mut b = Vec::with_capacity(44 + data_len as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data_len).to_le_bytes());
    b.extend_from_slice(b"WAVE");
    b.extend_from_slice(b"fmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&channels.to_le_bytes());
    b.extend_from_slice(&rate.to_le_bytes());
    b.extend_from_slice(&(rate * channels as u32 * 2).to_le_bytes());
    b.extend_from_slice(&(channels * 2).to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        b.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(path, b).unwrap();
}

fn q(v: f64) -> i16 {
    (v.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

/// Stereo signal that never crosses zero at the start (so the first audible frame is
/// detectable): L = 0.25 + 0.2 sin, R = -0.25 + 0.2 cos.
fn offset_sine(rate: u32, freq: f64, start_frame: usize, frames: usize) -> Vec<i16> {
    let mut v = Vec::with_capacity(frames * 2);
    for n in start_frame..start_frame + frames {
        let ph = 2.0 * std::f64::consts::PI * freq * n as f64 / rate as f64;
        v.push(q(0.25 + 0.2 * ph.sin()));
        v.push(q(-0.25 + 0.2 * ph.cos()));
    }
    v
}

/// Decodes a whole file with the engine's own source (reference samples).
fn decode_all(path: &Path) -> Vec<f32> {
    let mut src = TrackSource::open(path).unwrap();
    let mut out = Vec::new();
    while src.decode_next().unwrap().is_some() {
        out.extend_from_slice(src.block());
    }
    out
}

fn manual_engine(rate: u32, channels: u16) -> AudioEngine {
    AudioEngine::new(EngineConfig {
        output: OutputMode::Manual {
            sample_rate: rate,
            channels,
        },
        ring_ms: 500,
        prebuffer_ms: 100,
        fade_ms: 5,
        ..Default::default()
    })
    .unwrap()
}

/// Waits until the manual ring holds `samples` samples (or no progress for a while, i.e. the
/// decoder reached the end), so the test never renders faster than the decoder can fill.
fn wait_available(engine: &AudioEngine, samples: usize) {
    let start = Instant::now();
    let mut last = (usize::MAX, Instant::now());
    loop {
        let a = engine.manual_available().unwrap_or(0);
        if a >= samples || start.elapsed() > Duration::from_secs(20) {
            return;
        }
        if a != last.0 {
            last = (a, Instant::now());
        } else if last.1.elapsed() > Duration::from_millis(150) {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn render(engine: &AudioEngine, channels: usize, frames: usize) -> Vec<f32> {
    let mut buf = vec![0.0f32; frames * channels];
    // Never render faster than the decoder: keep a prebuffer's worth (100 ms) plus this chunk
    // in the ring, so a slow debug-build decoder cannot cause underruns or long priming.
    let rate = engine
        .snapshot()
        .device
        .map(|d| d.sample_rate as usize)
        .unwrap_or(48_000);
    wait_available(engine, buf.len() + rate / 10 * channels);
    assert!(engine.render_manual(&mut buf));
    buf
}

fn wait_state(engine: &AudioEngine, state: EngineState) {
    let start = Instant::now();
    while engine.snapshot().state != state {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "timeout waiting for {state:?}"
        );
        // Keep the renderer moving so priming can complete.
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Renders in `chunk`-frame blocks until `TrackFinished`, returning output and events.
fn render_until_finished(
    engine: &AudioEngine,
    channels: usize,
    chunk: usize,
    max_frames: usize,
) -> (Vec<f32>, Vec<EngineEvent>) {
    let mut out = Vec::new();
    let mut events = Vec::new();
    let mut finished_at = None;
    while out.len() < max_frames * channels {
        out.extend(render(engine, channels, chunk));
        while let Some(ev) = engine.try_recv_event() {
            if matches!(ev, EngineEvent::TrackFinished { .. }) && finished_at.is_none() {
                finished_at = Some(out.len());
            }
            events.push(ev);
        }
        if let Some(at) = finished_at {
            if out.len() > at + 4 * chunk * channels {
                break;
            }
        }
        if finished_at.is_none() && engine.rt.ended_at.load(Ordering::Acquire) != 0 {
            // Give the engine thread a moment to turn the end into an event.
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    (out, events)
}

fn first_nonzero_frame(out: &[f32], ch: usize) -> usize {
    out.chunks(ch)
        .position(|f| f.iter().any(|&s| s != 0.0))
        .expect("no audio rendered")
}

fn last_nonzero_frame(out: &[f32], ch: usize) -> usize {
    out.chunks(ch)
        .rposition(|f| f.iter().any(|&s| s != 0.0))
        .expect("no audio rendered")
}

/// Last frame of actual track audio: the last non-zero frame, minus the declick ramp
/// (`fade` frames repeating the last value and decaying linearly to 0) the renderer appends
/// when a track ends on a non-zero sample. Also checks the ramp's shape.
fn audio_end_frame(out: &[f32], ch: usize, fade: usize) -> usize {
    let last = last_nonzero_frame(out, ch);
    if last < fade {
        return last;
    }
    let end = last - fade;
    let is_ramp = (0..ch).all(|c| {
        let v = out[end * ch + c];
        let first = out[(end + 1) * ch + c];
        let tail_last = out[last * ch + c];
        v != 0.0 && first == v && (tail_last - v / fade as f32).abs() < 1e-4
    });
    if is_ramp {
        for j in 1..fade {
            for c in 0..ch {
                let (a, b) = (out[(end + j) * ch + c], out[(end + j + 1) * ch + c]);
                assert!(b.abs() <= a.abs() + 1e-7, "declick tail is not decaying");
            }
        }
        end
    } else {
        last
    }
}

fn max_step(out: &[f32], ch: usize, range: std::ops::Range<usize>) -> f32 {
    let mut m = 0.0f32;
    for n in range.start.max(1)..range.end {
        for c in 0..ch {
            m = m.max((out[n * ch + c] - out[(n - 1) * ch + c]).abs());
        }
    }
    m
}

// ---------- tests ----------------------------------------------------------------------------

#[test]
fn equal_rate_playback_is_bit_exact_with_eq_at_0db_and_reports_finish() {
    let dir = TempDir::new("bitexact");
    let path = dir.file("a.wav");
    let frames = 48_000 * 2 + 123;
    write_wav(&path, 48_000, 2, &offset_sine(48_000, 440.0, 0, frames));
    let reference = decode_all(&path);
    assert_eq!(reference.len(), frames * 2);

    let engine = manual_engine(48_000, 2);
    // EQ enabled with all bands at 0 dB must be an exact bypass.
    engine.set_eq(EqSettings {
        enabled: true,
        ..Default::default()
    });
    engine.load(path.clone(), 0, true);
    let (out, events) = render_until_finished(&engine, 2, 441, frames * 3);

    let first = first_nonzero_frame(&out, 2);
    let fade = 48_000 * 5 / 1000;
    let played = &out[first * 2..(first + frames) * 2];
    assert!(
        played[fade * 2..]
            .iter()
            .zip(&reference[fade * 2..])
            .all(|(a, b)| a.to_bits() == b.to_bits()),
        "pass-through is not bit-exact"
    );
    // Nothing duplicated or dropped: audio ends exactly after `frames` frames.
    assert_eq!(audio_end_frame(&out, 2, fade), first + frames - 1);
    assert_eq!(engine.snapshot().underruns, 0);
    assert!(events.iter().any(|e| matches!(
        e,
        EngineEvent::TrackStarted { path: p, duration_ms: Some(d) } if *p == path && d.abs_diff(frames as u64 * 1000 / 48_000) <= 1
    )));
    assert!(events.contains(&EngineEvent::TrackFinished { path: path.clone() }));
    assert!(events.contains(&EngineEvent::StateChanged {
        state: EngineState::Stopped
    }));
    // Position counter == frames rendered for the track.
    assert_eq!(engine.rt.clock.read().pos_end, frames as u64);
}

#[test]
fn resampled_44k1_to_48k_playback_is_continuous_with_correct_length() {
    let dir = TempDir::new("resample");
    let path = dir.file("a.wav");
    let frames = 44_100 * 2;
    // Full-scale-ish 1 kHz cosine (starts non-zero), amplitude 0.5.
    let mut s = Vec::with_capacity(frames * 2);
    for n in 0..frames {
        let v = q(0.5 * (2.0 * std::f64::consts::PI * 1000.0 * n as f64 / 44_100.0).cos());
        s.push(v);
        s.push(v);
    }
    write_wav(&path, 44_100, 2, &s);
    let engine = manual_engine(48_000, 2);
    engine.load(path, 0, true);
    let (out, _events) = render_until_finished(&engine, 2, 512, 48_000 * 4);
    let first = first_nonzero_frame(&out, 2);
    let last = audio_end_frame(&out, 2, 48_000 * 5 / 1000);
    let len = last + 1 - first;
    let expected = frames * 48_000 / 44_100;
    assert!(
        (len as i64 - expected as i64).abs() <= 2,
        "length {len} vs {expected}"
    );
    // No discontinuities: sample-to-sample delta bounded by the sine's max slope (+ quantisation).
    let bound = 0.5 * 2.0 * std::f32::consts::PI * 1000.0 / 48_000.0;
    let fade = 48_000 * 5 / 1000;
    let m = max_step(&out, 2, first + fade + 64..last - 64);
    assert!(m <= bound * 1.03, "max step {m} > {bound}");
    assert_eq!(engine.snapshot().underruns, 0);
    let pos = engine.rt.clock.read().pos_end as i64;
    assert!(
        (pos - expected as i64).abs() <= 2,
        "position {pos} vs {expected}"
    );
}

/// Ramp that encodes the frame index: value(n) = ((n % 32000) - 16000) / 32767.
fn index_ramp_value(n: usize) -> i16 {
    ((n % 32_000) as i32 - 16_000) as i16
}

#[test]
fn seek_far_into_long_file_is_fast_and_sample_accurate() {
    let dir = TempDir::new("seek");
    let path = dir.file("long.wav");
    let rate = 8_000u32;
    let frames = rate as usize * 210; // 3.5 minutes, mono
    let s: Vec<i16> = (0..frames).map(index_ramp_value).collect();
    write_wav(&path, rate, 1, &s);

    // Direct source check: seek lands on the exact frame.
    let mut src = TrackSource::open(&path).unwrap();
    let t = Instant::now();
    src.seek_ms(180_000).unwrap();
    src.decode_next().unwrap().unwrap();
    let seek_time = t.elapsed();
    let target = 180 * rate as usize;
    let expected0 = index_ramp_value(target) as f32 / 32768.0;
    assert!(
        (src.block()[0] - expected0).abs() < 1.0 / 32768.0 + 1e-7,
        "{} vs {expected0}",
        src.block()[0]
    );
    assert!(
        seek_time < Duration::from_millis(100),
        "seek took {seek_time:?}"
    );

    let engine = manual_engine(rate, 1);
    engine.load(path.clone(), 0, true);
    let mut before = Vec::new();
    for _ in 0..10 {
        before.extend(render(&engine, 1, 400));
    }
    assert!(before.iter().any(|&s| s != 0.0));
    let t = Instant::now();
    engine.seek(180_000);
    // The snapshot reflects the target immediately (before audio resumes).
    let deadline = Instant::now() + Duration::from_secs(2);
    while engine.snapshot().position_ms != 180_000 {
        assert!(
            Instant::now() < deadline,
            "snapshot never showed the seek target"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let mut out = Vec::new();
    for _ in 0..8 {
        out.extend(render(&engine, 1, 400));
    }
    let resumed = t.elapsed();
    assert!(
        resumed < Duration::from_millis(1500),
        "seek+prebuffer took {resumed:?}"
    );
    // Find where the new segment starts: after the fade-out (zeros), the first non-zero
    // sample belongs to the target. Compare the post-fade-in part exactly.
    let fade = rate as usize * 5 / 1000;
    // The old segment fades out to exactly 0.0, then the new one fades in.
    let mut padded = vec![0.0f32];
    padded.extend_from_slice(&out);
    let zero_run_end = padded
        .windows(2)
        .rposition(|w| w[0] == 0.0 && w[1] != 0.0)
        .expect("no restart after seek");
    assert!(
        max_step(&out, 1, 1..out.len()) <= 0.5 / fade as f32 + 1e-3,
        "seek click"
    );
    for k in fade..fade + 1000 {
        let expected = index_ramp_value(target + k) as f32 / 32768.0;
        let got = out[zero_run_end + k];
        assert!(
            (got - expected).abs() < 1e-6,
            "frame {k}: {got} vs {expected}"
        );
    }
    let snap = engine.snapshot();
    let pos = snap.position_ms;
    assert!(
        (180_000..180_500).contains(&pos),
        "position after seek {pos}"
    );
    assert_eq!(snap.underruns, 0);
}

/// Regression: seeking back to 0 while playing (seek bar to the start, "previous" within the
/// first seconds) must restart the audio, not just the reported position.
#[test]
fn seek_to_start_while_playing_restarts_the_audio() {
    let dir = TempDir::new("seek0");
    let path = dir.file("ramp.wav");
    let rate = 8_000u32;
    let frames = rate as usize * 10;
    let s: Vec<i16> = (0..frames).map(index_ramp_value).collect();
    write_wav(&path, rate, 1, &s);

    let engine = manual_engine(rate, 1);
    engine.load(path.clone(), 0, true);
    // Play ~2 s so the decoder is well past the start.
    let mut played = Vec::new();
    for _ in 0..40 {
        played.extend(render(&engine, 1, 400));
    }
    assert!(engine.snapshot().position_ms >= 1_500);

    engine.seek(0);
    let deadline = Instant::now() + Duration::from_secs(2);
    while engine.snapshot().position_ms > 100 {
        assert!(Instant::now() < deadline, "snapshot never showed position 0");
        std::thread::sleep(Duration::from_millis(1));
    }
    let mut out = Vec::new();
    for _ in 0..8 {
        out.extend(render(&engine, 1, 400));
    }
    // After the fade-out (exact zeros) the restarted audio must be frame 0, 1, 2, ...
    let fade = rate as usize * 5 / 1000;
    let mut padded = vec![0.0f32];
    padded.extend_from_slice(&out);
    let restart = padded
        .windows(2)
        .rposition(|w| w[0] == 0.0 && w[1] != 0.0)
        .expect("no restart after seek(0)");
    for k in fade..fade + 1000 {
        let expected = index_ramp_value(k) as f32 / 32768.0;
        let got = out[restart + k];
        assert!(
            (got - expected).abs() < 1e-6,
            "frame {k}: {got} vs {expected} (audio did not restart from the beginning)"
        );
    }
    let pos = engine.snapshot().position_ms;
    assert!(pos < 1_000, "position after seek(0): {pos}");
}

#[test]
fn pause_resume_seek_and_volume_changes_are_ramped() {
    let dir = TempDir::new("ramps");
    let path = dir.file("dc.wav");
    let rate = 48_000u32;
    let frames = rate as usize * 6;
    // Near-DC signal at 0.5 makes any hard cut show up as a 0.5 step.
    let s: Vec<i16> = (0..frames * 2).map(|_| q(0.5)).collect();
    write_wav(&path, rate, 2, &s);

    let engine = manual_engine(rate, 2);
    engine.load(path, 0, true);
    let mut out = Vec::new();
    for _ in 0..20 {
        out.extend(render(&engine, 2, 480));
    }
    let wait_cmd = || std::thread::sleep(Duration::from_millis(30));
    engine.pause();
    wait_cmd();
    for _ in 0..10 {
        out.extend(render(&engine, 2, 480));
    }
    assert_eq!(*out.last().unwrap(), 0.0, "pause must reach silence");
    assert_eq!(engine.snapshot().state, EngineState::Paused);
    engine.play();
    wait_cmd();
    for _ in 0..10 {
        out.extend(render(&engine, 2, 480));
    }
    engine.seek(2_000);
    wait_cmd();
    for _ in 0..20 {
        out.extend(render(&engine, 2, 480));
    }
    engine.set_volume(0.1);
    for _ in 0..10 {
        out.extend(render(&engine, 2, 480));
    }
    engine.set_muted(true);
    for _ in 0..10 {
        out.extend(render(&engine, 2, 480));
    }
    let n = out.len() / 2;
    let fade = rate as f32 * 5.0 / 1000.0;
    let m = max_step(&out, 2, 0..n);
    assert!(
        m <= 0.5 / fade * 1.05 + 1e-4,
        "step {m} (bound {})",
        0.5 / fade
    );
    assert!(out[(n - 1) * 2].abs() < 1e-3, "mute must reach silence");
    assert_eq!(engine.snapshot().underruns, 0);
}

#[test]
fn gapless_equal_rate_join_is_seamless() {
    let dir = TempDir::new("gapless");
    let a = dir.file("a.wav");
    let b = dir.file("b.wav");
    let rate = 48_000;
    let (na, nb) = (rate as usize + 777, rate as usize);
    write_wav(&a, rate, 2, &offset_sine(rate, 997.0, 0, na));
    write_wav(&b, rate, 2, &offset_sine(rate, 997.0, na, nb));
    let mut reference = decode_all(&a);
    reference.extend(decode_all(&b));

    let engine = manual_engine(rate, 2);
    engine.load(a.clone(), 0, true);
    engine.set_next(Some(b.clone()));
    let (out, events) = render_until_finished(&engine, 2, 333, (na + nb) * 3);
    let first = first_nonzero_frame(&out, 2);
    let fade = rate as usize * 5 / 1000;
    let played = &out[first * 2..(first + na + nb) * 2];
    assert!(
        played[fade * 2..]
            .iter()
            .zip(&reference[fade * 2..])
            .all(|(x, y)| x.to_bits() == y.to_bits()),
        "gapless join is not an exact concatenation"
    );
    assert_eq!(audio_end_frame(&out, 2, fade), first + na + nb - 1);
    let adv = events
        .iter()
        .position(|e| matches!(e, EngineEvent::AdvancedToNext { path, .. } if *path == b));
    let fin = events
        .iter()
        .position(|e| matches!(e, EngineEvent::TrackFinished { path } if *path == b));
    assert!(
        adv.is_some() && fin.is_some() && adv < fin,
        "events: {events:?}"
    );
    assert!(!events
        .iter()
        .any(|e| matches!(e, EngineEvent::TrackFinished { path } if *path == a)));
    assert_eq!(engine.snapshot().underruns, 0);
}

#[test]
fn gapless_join_through_resampler_has_no_discontinuity() {
    let dir = TempDir::new("gapless_rs");
    let a = dir.file("a.wav");
    let b = dir.file("b.wav");
    let rate = 44_100;
    let (na, nb) = (rate as usize + 1234, rate as usize);
    let tone = |start: usize, n: usize| -> Vec<i16> {
        (start..start + n)
            .flat_map(|i| {
                let v =
                    q(0.5 * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / rate as f64).cos());
                [v, v]
            })
            .collect()
    };
    write_wav(&a, rate, 2, &tone(0, na));
    write_wav(&b, rate, 2, &tone(na, nb));
    let engine = manual_engine(48_000, 2);
    engine.load(a, 0, true);
    engine.set_next(Some(b));
    let (out, _events) = render_until_finished(&engine, 2, 500, (na + nb) * 3);
    let first = first_nonzero_frame(&out, 2);
    let last = audio_end_frame(&out, 2, 48_000 * 5 / 1000);
    let expected = (na + nb) * 48_000 / 44_100;
    assert!(((last + 1 - first) as i64 - expected as i64).abs() <= 2);
    let bound = 0.5 * 2.0 * std::f32::consts::PI * 1000.0 / 48_000.0;
    let m = max_step(&out, 2, first + 300..last - 64);
    assert!(m <= bound * 1.03, "max step across join {m} > {bound}");
}

#[test]
fn position_tracks_rendered_frames() {
    let dir = TempDir::new("position");
    let path = dir.file("a.wav");
    let rate = 48_000;
    write_wav(
        &path,
        rate,
        2,
        &offset_sine(rate, 300.0, 0, rate as usize * 3),
    );
    let engine = manual_engine(rate, 2);
    engine.load(path.clone(), 0, true);
    let mut audio_frames = 0usize;
    for _ in 0..25 {
        let out = render(&engine, 2, 960);
        audio_frames += out.chunks(2).filter(|f| f[0] != 0.0).count();
    }
    wait_state(&engine, EngineState::Playing);
    for _ in 0..25 {
        let out = render(&engine, 2, 960);
        audio_frames += out.chunks(2).filter(|f| f[0] != 0.0).count();
    }
    let snap = engine.snapshot();
    assert_eq!(snap.state, EngineState::Playing);
    assert_eq!(snap.path.as_deref(), Some(path.as_path()));
    assert_eq!(engine.rt.clock.read().pos_end, audio_frames as u64);
    assert_eq!(snap.position_ms, audio_frames as u64 * 1000 / rate as u64);
    assert_eq!(snap.duration_ms, Some(3000));
}

#[test]
fn load_with_autoplay_false_primes_then_pauses_at_start_position() {
    let dir = TempDir::new("paused_load");
    let path = dir.file("a.wav");
    write_wav(&path, 48_000, 2, &offset_sine(48_000, 300.0, 0, 48_000 * 3));
    let engine = manual_engine(48_000, 2);
    engine.load(path, 1_500, false);
    for _ in 0..10 {
        let out = render(&engine, 2, 480);
        assert!(out.iter().all(|&s| s == 0.0));
    }
    wait_state(&engine, EngineState::Paused);
    assert_eq!(engine.snapshot().position_ms, 1_500);
    engine.play();
    std::thread::sleep(Duration::from_millis(30));
    let out = render(&engine, 2, 4800);
    assert!(out.iter().any(|&s| s != 0.0));
}

#[test]
fn load_error_emits_error_and_stops() {
    let engine = manual_engine(48_000, 2);
    let bogus = PathBuf::from("/definitely/not/here.flac");
    engine.load(bogus.clone(), 0, true);
    let ev = loop {
        match engine.recv_event_timeout(Duration::from_secs(5)) {
            Some(EngineEvent::Error { path, .. }) => break path,
            Some(_) => continue,
            None => panic!("no error event"),
        }
    };
    assert_eq!(ev, Some(bogus));
    assert_eq!(engine.snapshot().state, EngineState::Stopped);
}

#[test]
fn waker_is_called_for_events() {
    let engine = manual_engine(48_000, 2);
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let h = hits.clone();
    engine.set_waker(std::sync::Arc::new(move || {
        h.fetch_add(1, Ordering::Relaxed);
    }));
    engine.load(PathBuf::from("/nope.wav"), 0, true);
    let deadline = Instant::now() + Duration::from_secs(5);
    while hits.load(Ordering::Relaxed) == 0 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn drop_joins_engine_thread_and_releases_everything() {
    let dir = TempDir::new("drop");
    let path = dir.file("a.wav");
    write_wav(&path, 48_000, 2, &offset_sine(48_000, 300.0, 0, 48_000));
    let engine = manual_engine(48_000, 2);
    engine.load(path, 0, true);
    let _ = render(&engine, 2, 1000);
    let weak = engine.rt_weak();
    let t = Instant::now();
    drop(engine);
    assert!(t.elapsed() < Duration::from_secs(2));
    // The engine thread, renderer and feeder all held the shared state: if any thread or
    // closure leaked, this would still be alive.
    assert!(weak.upgrade().is_none(), "engine state leaked after drop");
}

#[test]
fn probe_track_is_fast_and_reads_duration() {
    let dir = TempDir::new("probe");
    let path = dir.file("long.wav");
    let rate = 8_000u32;
    write_wav(&path, rate, 1, &vec![0i16; rate as usize * 200]);
    let t = Instant::now();
    let info = probe_track(&path).unwrap();
    assert!(t.elapsed() < Duration::from_millis(100));
    assert_eq!(info.duration_ms, Some(200_000));
    assert_eq!(info.sample_rate, Some(rate));
    assert_eq!(info.channels, Some(1));
}

#[test]
fn eq_near_zero_gain_is_near_identity_and_boost_is_limited() {
    use super::dsp::{EqCoeffs, EqState};
    let mut settings = EqSettings {
        enabled: true,
        ..Default::default()
    };
    settings.bands_db = [0.01; EQ_BANDS];
    let mut st = EqState::new();
    st.set(EqCoeffs::from_settings(&settings, 48_000));
    assert!(st.active());
    let mut max_err = 0.0f32;
    for n in 0..48_000 {
        let x = 0.5 * (2.0 * std::f32::consts::PI * 440.0 * n as f32 / 48_000.0).sin();
        let y = st.process(0, x as f64) as f32;
        if n > 4800 {
            max_err = max_err.max((y - x).abs());
        }
    }
    assert!(max_err < 0.01, "near-0 dB EQ deviates by {max_err}");
}

// ---------- randomized stress -------------------------------------------------------------

/// Tiny deterministic PRNG (xorshift64*), so failures are reproducible from the seed.
struct XorShift(u64);

impl XorShift {
    fn new(seed: u64) -> Self {
        XorShift(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// Uniform in `lo..hi`.
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo).max(1)
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.range(0, 100) < percent
    }
    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }
}

/// 100 Hz sine, amplitude 0.5, an integer number of cycles: every file starts and ends at a
/// zero crossing, so any join (gapless, track change) is continuous in the signal itself and
/// any step larger than the signal's own slope is an engine artefact.
fn cycles_sine(rate: u32, channels: u16, cycles: usize) -> Vec<i16> {
    let period = rate as usize / 100;
    let frames = period * cycles;
    let mut v = Vec::with_capacity(frames * channels as usize);
    for n in 0..frames {
        let x = q(0.5 * (2.0 * std::f64::consts::PI * n as f64 / period as f64).sin());
        for _ in 0..channels {
            v.push(x);
        }
    }
    v
}

struct StressFiles {
    _dir: TempDir,
    good: Vec<PathBuf>,
    bad: Vec<PathBuf>,
}

fn stress_files(tag: &str) -> StressFiles {
    let dir = TempDir::new(tag);
    let a = dir.file("a48.wav");
    write_wav(&a, 48_000, 2, &cycles_sine(48_000, 2, 120));
    let b = dir.file("b44.wav");
    write_wav(&b, 44_100, 2, &cycles_sine(44_100, 2, 100));
    let c = dir.file("c48_mono.wav");
    write_wav(&c, 48_000, 1, &cycles_sine(48_000, 1, 30));
    let d = dir.file("d44_short.wav");
    write_wav(&d, 44_100, 2, &cycles_sine(44_100, 2, 5));
    let e = dir.file("e96.wav");
    write_wav(&e, 96_000, 2, &cycles_sine(96_000, 2, 50));
    // Header claims twice the data that is present (truncated download).
    let t = dir.file("truncated.wav");
    write_wav(&t, 48_000, 2, &cycles_sine(48_000, 2, 100));
    let mut bytes = std::fs::read(&t).unwrap();
    let keep = 44 + 480 * 2 * 2 * 50;
    bytes.truncate(keep);
    std::fs::write(&t, bytes).unwrap();
    let corrupt = dir.file("corrupt.flac");
    let mut rng = XorShift::new(99);
    let junk: Vec<u8> = (0..20_000).map(|_| rng.next() as u8).collect();
    std::fs::write(&corrupt, junk).unwrap();
    let missing = dir.file("missing.mp3");
    StressFiles {
        good: vec![a, b, c, d, e, t],
        bad: vec![corrupt, missing],
        _dir: dir,
    }
}

/// Largest legitimate sample-to-sample change: the signal's own slope at the highest possible
/// gain (100 Hz at amplitude 0.5 x volume 2 x EQ <= +6 dB: ~0.026 before the soft limiter),
/// plus the fade slope (1/240) and the volume smoother's per-sample move. Engine artefacts
/// (hard cuts, gain switches) are an order of magnitude larger.
const STRESS_STEP_BOUND: f32 = 0.035;

#[derive(Default)]
struct StressCheck {
    prev: Option<[f32; 2]>,
    worst_step: f32,
    samples: u64,
}

impl StressCheck {
    fn check(&mut self, out: &[f32], ctx: &str) {
        for f in out.chunks_exact(2) {
            for c in 0..2 {
                let v = f[c];
                assert!(v.is_finite(), "non-finite sample {v} ({ctx})");
                assert!(v.abs() <= 1.0, "sample out of range {v} ({ctx})");
                if let Some(p) = self.prev {
                    let d = (v - p[c]).abs();
                    self.worst_step = self.worst_step.max(d);
                    assert!(
                        d <= STRESS_STEP_BOUND,
                        "discontinuity {d} ({} -> {v}) after {} samples ({ctx})",
                        p[c],
                        self.samples
                    );
                }
            }
            self.prev = Some([f[0], f[1]]);
            self.samples += 1;
        }
    }
}

fn random_eq(rng: &mut XorShift) -> EqSettings {
    let mut eq = EqSettings {
        enabled: rng.chance(70),
        preamp_db: -6.0 * rng.unit(),
        ..Default::default()
    };
    for b in eq.bands_db.iter_mut() {
        *b = if rng.chance(40) {
            12.0 * rng.unit() - 6.0
        } else {
            0.0
        };
    }
    eq
}

fn run_stress(seed: u64, ops: usize) {
    let files = stress_files(&format!("stress{seed}"));
    let engine = AudioEngine::new(EngineConfig {
        output: OutputMode::Manual {
            sample_rate: 48_000,
            channels: 2,
        },
        ring_ms: 300,
        prebuffer_ms: 50,
        fade_ms: 5,
        ..Default::default()
    })
    .unwrap();
    engine.sync();
    let mut rng = XorShift::new(seed);
    let mut check = StressCheck::default();
    let mut buf = vec![0.0f32; 4096 * 2];
    // (path, position) of the last snapshot taken since the last position-resetting command.
    let mut last_pos: Option<(Option<PathBuf>, u64)> = None;
    let mut log: Vec<String> = Vec::new();

    for step in 0..ops {
        let pick =
            |rng: &mut XorShift, v: &Vec<PathBuf>| v[rng.range(0, v.len() as u64) as usize].clone();
        let r = rng.range(0, 100);
        let mut resets_position = false;
        let op = match r {
            0..=9 => {
                let p = if rng.chance(90) {
                    pick(&mut rng, &files.good)
                } else {
                    pick(&mut rng, &files.bad)
                };
                let start = if rng.chance(50) {
                    0
                } else {
                    rng.range(0, 1600)
                };
                let auto = rng.chance(80);
                engine.load(p.clone(), start, auto);
                resets_position = true;
                format!("load {:?} {start} {auto}", p.file_name().unwrap())
            }
            10..=17 => {
                let ms = if rng.chance(3) {
                    u64::MAX
                } else {
                    rng.range(0, 1500)
                };
                engine.seek(ms);
                resets_position = true;
                format!("seek {ms}")
            }
            18..=25 => {
                engine.pause();
                "pause".into()
            }
            26..=35 => {
                engine.play();
                // play() from Stopped reloads from 0.
                resets_position = true;
                "play".into()
            }
            36..=39 => {
                engine.stop();
                resets_position = true;
                "stop".into()
            }
            40..=49 => {
                let p = match rng.range(0, 10) {
                    0 => None,
                    1 => Some(pick(&mut rng, &files.bad)),
                    _ => Some(pick(&mut rng, &files.good)),
                };
                engine.set_next(p.clone());
                format!("set_next {:?}", p.as_ref().and_then(|p| p.file_name()))
            }
            50..=56 => {
                let v = 2.0 * rng.unit();
                engine.set_volume(v);
                format!("volume {v}")
            }
            57..=59 => {
                let m = rng.chance(50);
                engine.set_muted(m);
                format!("muted {m}")
            }
            60..=66 => {
                // A burst of EQ updates, like a dragged slider.
                for _ in 0..rng.range(1, 6) {
                    engine.set_eq(random_eq(&mut rng));
                }
                "eq".into()
            }
            67..=70 => {
                // Callback starvation: the device stops pulling for a while.
                let ms = rng.range(1, 120);
                std::thread::sleep(Duration::from_millis(ms));
                format!("no render {ms} ms")
            }
            71..=74 => {
                // Engine-thread starvation: block it (it publishes into `info`) while the
                // "device" keeps pulling audio, until the ring runs dry.
                let frames = rng.range(1_000, 30_000) as usize;
                let guard = engine.info.lock().unwrap();
                let mut done = 0;
                while done < frames {
                    let n = (rng.range(1, 4097) as usize).min(frames - done);
                    assert!(engine.render_manual(&mut buf[..n * 2]));
                    check.check(&buf[..n * 2], "engine starved");
                    done += n;
                }
                drop(guard);
                format!("engine starved for {frames} frames")
            }
            _ => "render".into(),
        };
        log.push(op);
        if log.len() > 12 {
            log.remove(0);
        }
        let ctx = || format!("seed {seed} step {step}: {:?}", log);

        // Render a burst of irregular blocks, sometimes faster than the decoder can keep up.
        let blocks = rng.range(1, 6);
        for _ in 0..blocks {
            let n = match rng.range(0, 10) {
                0 => 1,
                1 => rng.range(1, 16) as usize,
                _ => rng.range(1, 4097) as usize,
            };
            assert!(engine.render_manual(&mut buf[..n * 2]));
            check.check(&buf[..n * 2], &ctx());
            if rng.chance(30) {
                std::thread::sleep(Duration::from_micros(rng.range(0, 3000)));
            }
        }

        // Position must not go backwards unless a command moved it or the track changed.
        // After sync() every track change the renderer made so far has been turned into an
        // event (the engine's housekeeping runs before it answers).
        engine.sync();
        while let Some(ev) = engine.try_recv_event() {
            if matches!(
                ev,
                EngineEvent::AdvancedToNext { .. }
                    | EngineEvent::TrackStarted { .. }
                    | EngineEvent::TrackFinished { .. }
            ) {
                resets_position = true;
            }
        }
        let snap = engine.snapshot();
        if resets_position || snap.state == EngineState::Stopped {
            last_pos = None;
        }
        if let Some(d) = snap.duration_ms {
            assert!(
                snap.position_ms <= d,
                "position beyond duration ({})",
                ctx()
            );
        }
        if snap.state != EngineState::Stopped {
            if let Some((p, pos)) = &last_pos {
                if *p == snap.path {
                    assert!(
                        snap.position_ms >= *pos,
                        "position went back {pos} -> {} ({})",
                        snap.position_ms,
                        ctx()
                    );
                }
            }
            last_pos = Some((snap.path.clone(), snap.position_ms));
        }
    }

    // Still functional: a fresh load plays audio.
    engine.set_volume(1.0);
    engine.set_muted(false);
    engine.load(files.good[0].clone(), 0, true);
    let mut heard = false;
    for _ in 0..200 {
        let out = render(&engine, 2, 480);
        check.check(&out, "final");
        if out.iter().any(|&s| s.abs() > 0.1) {
            heard = true;
            break;
        }
    }
    assert!(heard, "engine stopped producing audio after the stress run");

    let weak = engine.rt_weak();
    let t = Instant::now();
    drop(engine);
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "drop took {:?}",
        t.elapsed()
    );
    assert!(weak.upgrade().is_none(), "threads/state leaked after drop");
    eprintln!(
        "stress seed {seed}: {} frames checked, worst step {:.4}",
        check.samples, check.worst_step
    );
}

#[test]
fn stress_random_transport_seed_1() {
    run_stress(1, 400);
}

#[test]
fn stress_random_transport_seed_2() {
    run_stress(0xC0FFEE, 400);
}

#[test]
fn stress_random_transport_seed_3() {
    run_stress(31337, 400);
}

/// The engine thread may be blocked in `render` waits; dropping with a full ring and nobody
/// rendering must still join promptly.
#[test]
fn drop_with_full_ring_and_no_rendering_is_prompt() {
    let files = stress_files("drop_full");
    let engine = manual_engine(48_000, 2);
    engine.load(files.good[0].clone(), 0, true);
    engine.set_next(Some(files.good[1].clone()));
    std::thread::sleep(Duration::from_millis(200));
    let weak = engine.rt_weak();
    let t = Instant::now();
    drop(engine);
    assert!(t.elapsed() < Duration::from_secs(1));
    assert!(weak.upgrade().is_none());
}

/// Longer randomized run: `LRC_STRESS_SEEDS=200 cargo test -p lrc_player_adapters_audio
/// --release stress_many_seeds -- --ignored --nocapture`.
#[test]
#[ignore]
fn stress_many_seeds() {
    let n: u64 = std::env::var("LRC_STRESS_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    for seed in 100..100 + n {
        run_stress(seed, 300);
    }
}

/// The GUI re-sends `set_next(B)` while A is still audible but B was already spliced in
/// (A's decoding finished): B must still play only once.
#[test]
fn repeated_set_next_after_splice_does_not_play_next_twice() {
    let dir = TempDir::new("next_dup");
    let a = dir.file("a.wav");
    let b = dir.file("b.wav");
    write_wav(&a, 48_000, 2, &cycles_sine(48_000, 2, 20)); // 0.2 s: fully decoded at once
    write_wav(&b, 48_000, 2, &cycles_sine(48_000, 2, 30)); // 0.3 s
    let engine = manual_engine(48_000, 2);
    engine.load(a.clone(), 0, true);
    engine.set_next(Some(b.clone()));
    engine.sync();
    // Let the engine decode A to EOF and splice B.
    std::thread::sleep(Duration::from_millis(100));
    engine.sync();
    engine.set_next(Some(b.clone()));
    engine.sync();
    let (out, events) = render_until_finished(&engine, 2, 480, 48_000 * 3);
    let advanced = events
        .iter()
        .filter(|e| matches!(e, EngineEvent::AdvancedToNext { .. }))
        .count();
    assert_eq!(advanced, 1, "events: {events:?}");
    let first = first_nonzero_frame(&out, 2);
    let last = last_nonzero_frame(&out, 2);
    let len = last + 1 - first;
    assert!(
        len < 48_000 * 6 / 10,
        "played {len} frames: B was played twice"
    );
}

/// 0.5 s of A with B already spliced in behind it (A's decoding finished), 0.1 s played.
fn with_spliced_successor(name: &str) -> (TempDir, AudioEngine, std::path::PathBuf) {
    let dir = TempDir::new(name);
    let (a, b) = (dir.file("a.wav"), dir.file("b.wav"));
    write_wav(&a, 48_000, 2, &cycles_sine(48_000, 2, 50));
    write_wav(&b, 48_000, 2, &cycles_sine(48_000, 2, 30));
    let engine = manual_engine(48_000, 2);
    engine.load(a.clone(), 0, true);
    engine.set_next(Some(b));
    engine.sync();
    std::thread::sleep(Duration::from_millis(100));
    for _ in 0..10 {
        render(&engine, 2, 480);
    }
    engine.sync();
    (dir, engine, a)
}

fn advances(events: &[EngineEvent]) -> usize {
    events.iter().filter(|e| matches!(e, EngineEvent::AdvancedToNext { .. })).count()
}

#[test]
fn a_spliced_successor_can_be_taken_back() {
    let (_dir, engine, a) = with_spliced_successor("take_back");
    let before = engine.snapshot().position_ms;
    engine.take_back_next();
    engine.sync();
    let after = engine.snapshot().position_ms;
    assert!(after.abs_diff(before) < 60, "goes on where it was: {before} -> {after}");
    let (_, events) = render_until_finished(&engine, 2, 480, 48_000 * 3);
    assert_eq!(advances(&events), 0, "{events:?}");
    assert!(events.iter().any(|e| matches!(e, EngineEvent::TrackFinished { path } if *path == a)));
}

#[test]
fn a_seek_queues_the_spliced_successor_again_only_if_it_is_still_wanted() {
    for (cleared, expected) in [(false, 1), (true, 0)] {
        let (_dir, engine, _) = with_spliced_successor(if cleared { "seek_cleared" } else { "seek_kept" });
        if cleared {
            engine.set_next(None);
        }
        engine.seek(50);
        let (_, events) = render_until_finished(&engine, 2, 480, 48_000 * 3);
        assert_eq!(advances(&events), expected, "cleared: {cleared}, {events:?}");
    }
}

/// Until a slow seek is done the snapshot has the old position, and says so.
#[test]
fn a_seek_on_its_way_is_reported() {
    let dir = TempDir::new("jump_pending");
    let a = dir.file("a.wav");
    write_wav(&a, 48_000, 2, &cycles_sine(48_000, 2, 300));
    let engine = manual_engine(48_000, 2);
    engine.load(a.clone(), 1_000, true);
    engine.sync();
    render(&engine, 2, 480);
    // (a seek to the start opens the file again)
    test_hooks::set_open_delay(&a, 400);
    engine.seek(20);
    engine.seek(0);
    assert!(engine.jump_pending());
    assert!(engine.snapshot().position_ms >= 1_000);
    engine.set_crossfade(0);
    assert!(engine.jump_pending());
    engine.sync();
    let deadline = Instant::now() + Duration::from_secs(5);
    while engine.jump_pending() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(engine.snapshot().position_ms < 1_000);
}

/// The renderer's command queue overflows while the output does not pull (stalled device /
/// nobody rendering) and commands keep coming. The lost flush used to desynchronise the
/// renderer for good (seek target never reached, position frozen).
#[test]
fn renderer_queue_overflow_recovers() {
    let dir = TempDir::new("overflow");
    let path = dir.file("a.wav");
    write_wav(&path, 48_000, 2, &cycles_sine(48_000, 2, 300)); // 3 s
    let engine = manual_engine(48_000, 2);
    engine.load(path, 0, true);
    for _ in 0..10 {
        render(&engine, 2, 480);
    }
    wait_state(&engine, EngineState::Playing);
    // No rendering from here on: 400 pause/play pairs overflow the 256-entry queue.
    for _ in 0..400 {
        engine.pause();
        engine.play();
    }
    engine.seek(1_000);
    engine.sync();
    engine.sync();
    let mut last = 0;
    for _ in 0..60 {
        render(&engine, 2, 480);
        last = engine.snapshot().position_ms;
    }
    // (Loading -> Playing is reported by the engine thread shortly after priming.)
    wait_state(&engine, EngineState::Playing);
    assert!(
        (1_100..1_700).contains(&last),
        "position {last}: renderer did not resynchronise after the overflow"
    );
}

/// The last owner of the engine may be released inside the waker (which runs on the engine
/// thread). Drop must not try to join the thread it is running on.
#[test]
fn dropping_engine_from_its_own_waker_is_safe() {
    let slot: std::sync::Arc<std::sync::Mutex<Option<AudioEngine>>> = Default::default();
    let engine = manual_engine(48_000, 2);
    let weak = engine.rt_weak();
    let s2 = slot.clone();
    engine.set_waker(std::sync::Arc::new(move || {
        let taken = s2.lock().unwrap().take();
        drop(taken);
    }));
    *slot.lock().unwrap() = Some(engine);
    // Any event (here: a load error) invokes the waker on the engine thread.
    slot.lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .load(PathBuf::from("/nope/x.wav"), 0, true);
    let t = Instant::now();
    while weak.upgrade().is_some() {
        assert!(
            t.elapsed() < Duration::from_secs(3),
            "engine thread did not exit after being dropped from its waker"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Absurd positions from the UI (e.g. a garbage duration) must not overflow the frame/time
/// arithmetic and kill the engine thread (debug builds panic on overflow).
#[test]
fn huge_seek_and_load_offsets_do_not_kill_the_engine() {
    let files = stress_files("huge_seek");
    let engine = manual_engine(48_000, 2);
    engine.load(files.good[0].clone(), u64::MAX, true);
    engine.sync();
    engine.load(files.good[1].clone(), 0, true);
    for _ in 0..5 {
        render(&engine, 2, 480);
    }
    engine.seek(u64::MAX);
    engine.sync();
    engine.seek(u64::MAX / 3);
    engine.sync();
    for _ in 0..5 {
        render(&engine, 2, 480);
    }
    let _ = engine.snapshot();
    // Still alive and functional.
    engine.load(files.good[0].clone(), 0, true);
    engine.sync();
    let mut heard = false;
    for _ in 0..100 {
        if render(&engine, 2, 480).iter().any(|s| s.abs() > 0.1) {
            heard = true;
            break;
        }
    }
    assert!(heard);
}

// ---------- requantization, headroom, normalization, open/idle behaviour ------------------

use super::engine_thread::{idle_action, test_hooks, BackendKind, IdleAction};

/// Writes a 24-bit PCM WAV.
fn write_wav24(path: &Path, rate: u32, channels: u16, samples: &[i32]) {
    let data_len = (samples.len() * 3) as u32;
    let mut b = Vec::with_capacity(44 + data_len as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data_len).to_le_bytes());
    b.extend_from_slice(b"WAVE");
    b.extend_from_slice(b"fmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&channels.to_le_bytes());
    b.extend_from_slice(&rate.to_le_bytes());
    b.extend_from_slice(&(rate * channels as u32 * 3).to_le_bytes());
    b.extend_from_slice(&(channels * 3).to_le_bytes());
    b.extend_from_slice(&24u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        b.extend_from_slice(&s.to_le_bytes()[..3]);
    }
    std::fs::write(path, b).unwrap();
}

fn rms(x: impl Iterator<Item = f32>) -> f64 {
    let (mut sum, mut n) = (0.0f64, 0usize);
    for v in x {
        sum += v as f64 * v as f64;
        n += 1;
    }
    (sum / n.max(1) as f64).sqrt()
}

fn db(ratio: f64) -> f64 {
    20.0 * ratio.log10()
}

/// Renders `frames` frames in blocks (paced by the decoder, see `render`).
fn render_frames(engine: &AudioEngine, channels: usize, frames: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(frames * channels);
    while out.len() < frames * channels {
        out.extend(render(engine, channels, 960));
    }
    out
}

/// A manual engine whose output reports `format` (and a macOS physical depth).
fn manual_engine_with_format(
    rate: u32,
    channels: u16,
    format: &str,
    phys: Option<u32>,
) -> AudioEngine {
    let engine = manual_engine(rate, channels);
    test_hooks::with_engine(&engine.rt, |h| {
        h.manual_format = Some((format.into(), phys))
    });
    // Reopen the (manual) output so that it picks the format up.
    engine.set_output_device(None);
    engine.sync();
    assert_eq!(
        engine.snapshot().device.map(|d| d.sample_format),
        Some(format.to_string())
    );
    engine
}

#[test]
fn requantized_sources_keep_processing_active_on_a_16_bit_device() {
    let dir = TempDir::new("requant");
    let p24 = dir.file("a24.wav");
    let p16 = dir.file("a16.wav");
    let frames = 48_000 * 2;
    let s24: Vec<i32> = (0..frames)
        .flat_map(|n| {
            let v = (0.3
                * (2.0 * std::f64::consts::PI * 440.0 * n as f64 / 48_000.0).sin()
                * 8_388_607.0)
                .round() as i32
                | 1; // odd values: never representable in 16 bits
            [v, -v]
        })
        .collect();
    write_wav24(&p24, 48_000, 2, &s24);
    write_wav(&p16, 48_000, 2, &offset_sine(48_000, 440.0, 0, frames));
    let engine = manual_engine_with_format(48_000, 2, "I16", None);

    let check = |path: &PathBuf, expect_altered: bool| {
        engine.load(path.clone(), 0, true);
        render_frames(&engine, 2, 48_000 / 2);
        wait_state(&engine, EngineState::Playing);
        render_frames(&engine, 2, 4_800);
        let s = engine.snapshot().signal.expect("signal path");
        assert_eq!(
            engine.rt.processing_active.load(Ordering::Relaxed),
            expect_altered,
            "processing_active for {}: {s:?}",
            s.codec
        );
        assert_eq!(s.bit_perfect, !expect_altered, "{s:?}");
        s
    };
    let s = check(&p24, true);
    assert_eq!((s.codec.as_str(), s.source_bits), ("pcm_s24le", Some(24)));
    let s = check(&p16, false);
    assert_eq!((s.codec.as_str(), s.source_bits), ("pcm_s16le", Some(16)));
    // And back: the flag follows the track.
    check(&p24, true);
}

/// fs/4 sine at 44.1 kHz with a sample peak of 1.0 and a true peak `1 / max(|sin φ|, |cos φ|)`.
fn quarter_rate_sine(frames: usize, phase_deg: f64) -> (Vec<i16>, f64) {
    let ph = phase_deg.to_radians();
    let amp = 1.0 / ph.sin().abs().max(ph.cos().abs());
    let s = (0..frames)
        .flat_map(|n| {
            let v = q(amp * (std::f64::consts::FRAC_PI_2 * n as f64 + ph).sin());
            [v, v]
        })
        .collect();
    (s, amp)
}

#[test]
fn resample_headroom_absorbs_inter_sample_overs_and_native_rate_stays_exact() {
    let dir = TempDir::new("rs_headroom");
    let frames = 44_100 * 2;
    // +0.8 dBTP (phase 24°): the -1 dB headroom keeps the resampled peaks below full scale, so
    // the limiter never has to act.
    let p = dir.file("tp08.wav");
    let (s, amp) = quarter_rate_sine(frames, 24.0);
    write_wav(&p, 44_100, 2, &s);
    let engine = manual_engine(48_000, 2);
    engine.set_normalization(Normalization::default());
    engine.load(p.clone(), 0, true);
    let (out, _) = render_until_finished(&engine, 2, 960, 48_000 * 4);
    let peak = out.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    assert!(peak < 1.0, "peak {peak}");
    // Steady state (away from the abrupt start/end, where the band-limited reconstruction
    // rings a little higher): the true peak lowered by 1 dB.
    let first = first_nonzero_frame(&out, 2);
    let mid = &out[(first + 4_800) * 2..(first + 72_000) * 2];
    let steady = mid.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    let expected = amp * 0.891_250_9 * 32_767.0 / 32_768.0;
    assert!(
        (steady as f64 / expected - 1.0).abs() < 0.005,
        "steady peak {steady} vs {expected}: the headroom is -1 dB"
    );
    assert_eq!(
        engine.rt.limiter_ns.load(Ordering::Relaxed),
        0,
        "limiter engaged"
    );
    assert_eq!(engine.snapshot().underruns, 0);

    // +3 dBTP (phase 45°, every sample at ±1.0): -1 dB cannot absorb it; the limiter does
    // the rest and nothing exceeds full scale.
    let p = dir.file("tp3.wav");
    let (s, _) = quarter_rate_sine(frames, 45.0);
    write_wav(&p, 44_100, 2, &s);
    engine.load(p, 0, true);
    let (out, _) = render_until_finished(&engine, 2, 960, 48_000 * 4);
    let peak = out.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    assert!(peak <= 1.0 && peak > 0.9, "peak {peak}");

    // The same signal at the device rate is untouched: bit-exact, unity gain.
    let p48 = dir.file("tp3_48.wav");
    let (s, _) = quarter_rate_sine(48_000 * 2, 45.0);
    write_wav(&p48, 48_000, 2, &s);
    let reference = decode_all(&p48);
    engine.load(p48, 0, true);
    let (out, _) = render_until_finished(&engine, 2, 960, 48_000 * 4);
    let first = first_nonzero_frame(&out, 2);
    let played = &out[first * 2..first * 2 + reference.len()];
    assert!(
        played
            .iter()
            .zip(&reference)
            .all(|(a, b)| a.to_bits() == b.to_bits()),
        "native-rate playback is not bit-exact"
    );
}

#[test]
fn resampled_track_with_a_tag_gain_plays_at_the_tag_gain() {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sine_2s.mp3");
    let dir = TempDir::new("rs_tag_gain");
    let plain = dir.file("plain.mp3");
    let tagged = dir.file("tagged.mp3");
    std::fs::copy(&fixture, &plain).unwrap();
    let mut bytes = std::fs::read(&fixture).unwrap();
    bytes.extend(ape_tag(&[("REPLAYGAIN_TRACK_GAIN", "+4.00 dB")]));
    std::fs::write(&tagged, bytes).unwrap();
    let reference = decode_all(&plain);
    // Source RMS over 0.3..1.5 s (44.1 kHz stereo; a stationary two-tone signal).
    let src_rms = rms(reference[44_100 * 3 / 10 * 2..44_100 * 3 / 2 * 2]
        .iter()
        .copied());

    let engine = manual_engine(48_000, 2);
    engine.set_normalization(Normalization {
        mode: NormalizationMode::Track,
        ..Default::default()
    });
    let level = |path: &PathBuf| {
        engine.load(path.clone(), 0, true);
        let (out, _) = render_until_finished(&engine, 2, 960, 48_000 * 4);
        let first = first_nonzero_frame(&out, 2);
        let a = (first + 48_000 * 3 / 10) * 2;
        let b = (first + 48_000 * 3 / 2) * 2;
        db(rms(out[a..b].iter().copied()) / src_rms)
    };
    let g = level(&tagged);
    assert!((g - 4.0).abs() < 0.1, "tag gain rendered at {g:.2} dB");
    let s = engine.snapshot().signal;
    assert!(
        s.is_none_or(|s| s.headroom_db == 0.0),
        "no resample headroom on a tag gain"
    );
    assert_eq!(engine.rt.limiter_ns.load(Ordering::Relaxed), 0);
    // Without loudness data: the resample headroom (-1 dB), shown in the signal path.
    engine.load(plain.clone(), 0, true);
    render_frames(&engine, 2, 48_000 / 2);
    let s = engine.snapshot().signal.expect("signal path");
    assert!(s.resampled && s.normalization_source == GainSource::None);
    assert_eq!(s.headroom_db, -1.0);
    let g = level(&plain);
    assert!(
        (g + 1.0).abs() < 0.1,
        "untagged resampled track at {g:.2} dB"
    );
}

/// APEv2 tag (footer only) with text items.
fn ape_tag(items: &[(&str, &str)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (key, value) in items {
        body.extend_from_slice(&(value.len() as u32).to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(key.as_bytes());
        body.push(0);
        body.extend_from_slice(value.as_bytes());
    }
    let size = (body.len() + 32) as u32;
    let mut out = body;
    out.extend_from_slice(b"APETAGEX");
    out.extend_from_slice(&2000u32.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&(items.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&[0u8; 8]);
    out
}

#[test]
fn mono_and_stereo_at_the_same_level_normalize_to_the_same_loudness() {
    let dir = TempDir::new("mono_norm");
    let mono = dir.file("mono.wav");
    let stereo = dir.file("stereo.wav");
    let frames = 48_000 * 3;
    let tone: Vec<i16> = (0..frames)
        .map(|n| q(0.1 * (2.0 * std::f64::consts::PI * 1000.0 * n as f64 / 48_000.0).sin()))
        .collect();
    write_wav(&mono, 48_000, 1, &tone);
    let lr: Vec<i16> = tone.iter().flat_map(|&v| [v, v]).collect();
    write_wav(&stereo, 48_000, 2, &lr);

    let engine = manual_engine(48_000, 2);
    let cancel = std::sync::atomic::AtomicBool::new(false);
    for p in [&mono, &stereo] {
        let l = loudness::measure_loudness(p, &cancel).unwrap();
        engine.set_loudness_hint(
            p.clone(),
            Some(LoudnessHint {
                track_gain_db: l.gain_db(),
                track_peak: l.true_peak,
                album_gain_db: None,
                album_peak: None,
            }),
        );
    }
    engine.set_normalization(Normalization {
        mode: NormalizationMode::Track,
        ..Default::default()
    });
    engine.sync();
    let level = |p: &PathBuf| {
        engine.load(p.clone(), 0, true);
        let out = render_frames(&engine, 2, 48_000 * 2);
        let s = engine.snapshot().signal.expect("signal path");
        assert_eq!(s.normalization_source, GainSource::Hint);
        let first = first_nonzero_frame(&out, 2);
        let (a, b) = ((first + 24_000) * 2, (first + 72_000) * 2);
        let l = rms(out[a..b].iter().step_by(2).copied());
        let r = rms(out[a + 1..b].iter().step_by(2).copied());
        assert!((db(l / r)).abs() < 0.01);
        (db(l), s.normalization_db)
    };
    let (m, m_gain) = level(&mono);
    let (s, s_gain) = level(&stereo);
    assert!(
        (m - s).abs() < 0.1,
        "mono {m:.2} dB vs stereo {s:.2} dB (gains {m_gain:.2} / {s_gain:.2})"
    );
}

/// The mono correction comes before the peak cap: a quiet mono track whose gain is capped by
/// its peak gets the same (capped) gain as the equivalent stereo file, not 3 dB less.
#[test]
fn mono_correction_is_applied_before_the_peak_cap() {
    let dir = TempDir::new("mono_cap");
    let mono = dir.file("mono.wav");
    let tone: Vec<i16> = (0..48_000).map(|n| q(0.1 * (n as f64 * 0.13).sin())).collect();
    write_wav(&mono, 48_000, 1, &tone);
    let engine = manual_engine(48_000, 2);
    engine.set_normalization(Normalization {
        mode: NormalizationMode::Track,
        ..Default::default()
    });
    let gain_for = |track_gain_db: f32, track_peak: f32| {
        engine.set_loudness_hint(
            mono.clone(),
            Some(LoudnessHint {
                track_gain_db,
                track_peak,
                album_gain_db: None,
                album_peak: None,
            }),
        );
        engine.load(mono.clone(), 0, false);
        engine.sync();
        render_frames(&engine, 2, 4_800);
        let s = engine.snapshot().signal.expect("signal path");
        assert_eq!(s.normalization_source, GainSource::Hint);
        s.normalization_db
    };
    // Uncapped: the measured gain less 3.01 dB.
    let g = gain_for(8.0, 0.1);
    assert!((g - (8.0 - 3.0103)).abs() < 1e-3, "{g}");
    // Capped by a -3 dBFS peak (+3 dB at most): the stereo file (+4.99 dB) is capped to
    // +3 dB as well.
    let g = gain_for(8.0, 0.707_946);
    assert!((g - 3.0).abs() < 1e-3, "capped mono gain {g}");
}

#[test]
fn load_opens_the_file_once() {
    let dir = TempDir::new("open_once");
    let a = dir.file("a.wav");
    let b = dir.file("b.wav");
    write_wav(&a, 48_000, 2, &offset_sine(48_000, 300.0, 0, 48_000));
    write_wav(&b, 48_000, 2, &offset_sine(48_000, 300.0, 0, 48_000));
    let engine = manual_engine(48_000, 2);
    engine.load(a.clone(), 0, true);
    engine.sync();
    render_frames(&engine, 2, 4_800);
    assert_eq!(
        test_hooks::open_count(&a),
        1,
        "load(path, 0) probes the file twice"
    );
    // A start position seeks the source that was opened, too.
    engine.load(b.clone(), 500, true);
    engine.sync();
    render_frames(&engine, 2, 4_800);
    assert_eq!(test_hooks::open_count(&b), 1);
}

#[test]
fn idle_action_truth_table() {
    use EngineState::*;
    let s = Duration::from_secs;
    let ms = Duration::from_millis;
    let cases = [
        (Paused, BackendKind::Cpal, s(9), IdleAction::None),
        (Paused, BackendKind::Cpal, s(10), IdleAction::PauseStream),
        (Stopped, BackendKind::Cpal, ms(900), IdleAction::None),
        (Stopped, BackendKind::Cpal, s(1), IdleAction::PauseStream),
        (Paused, BackendKind::Wasapi, s(59), IdleAction::None),
        (Paused, BackendKind::Wasapi, s(60), IdleAction::CloseOutput),
        (Stopped, BackendKind::Wasapi, ms(100), IdleAction::None),
        (
            Stopped,
            BackendKind::Wasapi,
            ms(500),
            IdleAction::CloseOutput,
        ),
        (Paused, BackendKind::Manual, s(3600), IdleAction::None),
        (Stopped, BackendKind::Manual, s(3600), IdleAction::None),
    ];
    for (state, backend, idle_for, expected) in cases {
        assert_eq!(
            idle_action(state, backend, idle_for, Duration::ZERO),
            expected,
            "{state:?} {backend:?} {idle_for:?}"
        );
    }
    for backend in [BackendKind::Cpal, BackendKind::Wasapi, BackendKind::Manual] {
        for state in [Playing, Loading] {
            assert_eq!(idle_action(state, backend, s(3600), Duration::ZERO), IdleAction::None);
        }
    }
}

#[test]
fn idle_pause_with_a_full_ring_barely_wakes_the_engine() {
    let dir = TempDir::new("idle_pause");
    let path = dir.file("a.wav");
    write_wav(&path, 48_000, 2, &offset_sine(48_000, 300.0, 0, 48_000 * 6));
    let engine = manual_engine(48_000, 2);
    engine.load(path, 0, true);
    render_frames(&engine, 2, 4_800);
    wait_state(&engine, EngineState::Playing);
    render_frames(&engine, 2, 9_600);
    engine.pause();
    engine.sync();
    render_frames(&engine, 2, 960);
    // Let the engine top the ring up (it keeps decoding while paused).
    std::thread::sleep(Duration::from_millis(300));
    engine.sync();
    let iters = || test_hooks::with_engine(&engine.rt, |h| h.loop_iters);
    let before = iters();
    std::thread::sleep(Duration::from_secs(1));
    let n = iters() - before;
    assert!(n < 5, "{n} engine loop iterations in 1 s of idle pause");
    // Still responsive: play resumes at once.
    engine.play();
    engine.sync();
    assert_eq!(engine.snapshot().state, EngineState::Playing);
    let out = render_frames(&engine, 2, 4_800);
    assert!(out.iter().any(|&v| v != 0.0));
    assert_eq!(engine.snapshot().underruns, 0);
}

/// Frame index encoded by `index_ramp_value` (frames < 32000).
fn ramp_index(v: f32) -> i64 {
    (v as f64 * 32_768.0).round() as i64 + 16_000
}

#[test]
fn idle_close_while_paused_then_play_resumes_at_the_same_position() {
    let dir = TempDir::new("idle_close");
    let path = dir.file("ramp.wav");
    let rate = 8_000u32;
    let s: Vec<i16> = (0..rate as usize * 3).map(index_ramp_value).collect();
    write_wav(&path, rate, 1, &s);
    let engine = manual_engine(rate, 1);
    engine.load(path.clone(), 0, true);
    let mut out = Vec::new();
    for _ in 0..10 {
        out.extend(render(&engine, 1, 400));
    }
    wait_state(&engine, EngineState::Playing);
    for _ in 0..10 {
        out.extend(render(&engine, 1, 400));
    }
    engine.pause();
    engine.sync();
    for _ in 0..4 {
        out.extend(render(&engine, 1, 400));
    }
    assert_eq!(*out.last().unwrap(), 0.0);
    let paused_frames = engine.rt.clock.read().pos_end;
    let paused_ms = engine.snapshot().position_ms;
    // Emulate WASAPI exclusive with idle time running 1000x faster: closes after 60 ms.
    test_hooks::with_engine(&engine.rt, |h| {
        h.idle_backend = Some(BackendKind::Wasapi);
        h.idle_time_scale = 1000;
    });
    let t = Instant::now();
    while engine.manual_available().is_some() {
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "the idle output was never closed"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let snap = engine.snapshot();
    assert_eq!(snap.state, EngineState::Paused);
    assert_eq!(snap.position_ms, paused_ms);
    assert!(snap.device.is_some(), "the closed device is still reported");

    engine.play();
    engine.sync();
    assert!(
        engine.manual_available().is_some(),
        "play did not reopen the output"
    );
    let mut resumed = Vec::new();
    for _ in 0..10 {
        resumed.extend(render(&engine, 1, 400));
    }
    // After the fade-in, the audio continues where it was paused (to the millisecond the
    // position is kept at: 8 frames at 8 kHz).
    let fade = rate as usize * 5 / 1000;
    let start = first_nonzero_frame(&resumed, 1);
    let at = ramp_index(resumed[start + fade]) - fade as i64;
    assert!(
        (at - paused_frames as i64).abs() <= 8,
        "resumed at frame {at}, paused at {paused_frames}"
    );
    for k in fade..fade + 1000 {
        assert_eq!(ramp_index(resumed[start + k]), at + k as i64, "frame {k}");
    }
    assert_eq!(engine.snapshot().underruns, 0);
    assert_eq!(engine.snapshot().state, EngineState::Playing);
}

#[test]
fn slow_next_track_open_neither_blocks_nor_breaks_gapless() {
    let dir = TempDir::new("slow_open");
    let a = dir.file("a.wav");
    let b = dir.file("b.wav");
    let rate = 48_000u32;
    let (na, nb) = (rate as usize * 5, rate as usize);
    write_wav(&a, rate, 2, &offset_sine(rate, 997.0, 0, na));
    write_wav(&b, rate, 2, &offset_sine(rate, 997.0, na, nb));
    let mut reference = decode_all(&a);
    reference.extend(decode_all(&b));
    test_hooks::set_open_delay(&b, 3_000);

    let engine = manual_engine(rate, 2);
    engine.load(a.clone(), 0, true);
    // Realtime-paced rendering (10 ms blocks), as a device would pull.
    let mut out: Vec<f32> = Vec::new();
    let mut events = Vec::new();
    let t0 = Instant::now();
    let mut blocks = 0u32;
    let mut step = |engine: &AudioEngine, out: &mut Vec<f32>, events: &mut Vec<EngineEvent>| {
        let mut buf = vec![0.0f32; 480 * 2];
        assert!(engine.render_manual(&mut buf));
        out.extend_from_slice(&buf);
        while let Some(ev) = engine.try_recv_event() {
            events.push(ev);
        }
        blocks += 1;
        let due = t0 + Duration::from_millis(10) * blocks;
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    };
    wait_available(&engine, 48_000 / 5 * 2);
    for _ in 0..20 {
        step(&engine, &mut out, &mut events);
    }
    engine.set_next(Some(b.clone()));
    // Repeated set_next while the open is pending: no second open.
    engine.set_next(Some(b.clone()));
    let t = Instant::now();
    engine.sync();
    assert!(
        t.elapsed() < Duration::from_millis(500),
        "set_next blocked the engine"
    );
    for _ in 0..20 {
        step(&engine, &mut out, &mut events);
    }
    // A pause during the slow open is handled at once.
    engine.pause();
    let t = Instant::now();
    engine.sync();
    assert!(
        t.elapsed() < Duration::from_millis(500),
        "pause waited for the open"
    );
    assert_eq!(engine.snapshot().state, EngineState::Paused);
    for _ in 0..20 {
        step(&engine, &mut out, &mut events);
    }
    engine.play();
    let limit = (na + nb) * 2 + 48_000 * 2 * 3;
    while out.len() < limit
        && !events
            .iter()
            .any(|e| matches!(e, EngineEvent::TrackFinished { .. }))
    {
        step(&engine, &mut out, &mut events);
    }
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EngineEvent::TrackFinished { path } if *path == b)),
        "B never finished: {events:?}"
    );
    let advanced: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, EngineEvent::AdvancedToNext { .. }))
        .collect();
    assert_eq!(advanced.len(), 1, "{events:?}");
    assert_eq!(engine.snapshot().underruns, 0);
    assert_eq!(test_hooks::open_count(&b), 1);
    // The A -> B boundary is an exact concatenation (200 frames each side).
    let join = &reference[(na - 200) * 2..(na + 200) * 2];
    let found = out
        .windows(join.len())
        .step_by(2)
        .any(|w| w.iter().zip(join).all(|(x, y)| x.to_bits() == y.to_bits()));
    assert!(found, "the A -> B join is not gapless");
}

#[test]
fn open_wait_budget_keeps_the_prebuffer() {
    use super::engine_thread::open_wait_budget;
    assert_eq!(open_wait_budget(1_000, 100), Duration::from_millis(500));
    assert_eq!(open_wait_budget(500, 100), Duration::from_millis(300));
    assert_eq!(open_wait_budget(150, 100), Duration::ZERO);
    assert_eq!(open_wait_budget(0, 100), Duration::ZERO);
}

#[test]
fn crossfade_overlaps_the_tracks_with_equal_power_curves() {
    let dir = TempDir::new("crossfade");
    let a = dir.file("a.wav");
    let b = dir.file("b.wav");
    let rate = 48_000u32;
    let (na, nb) = (rate as usize, rate as usize);
    write_wav(&a, rate, 2, &vec![8192i16; na * 2]);
    write_wav(&b, rate, 2, &vec![4096i16; nb * 2]);
    let (va, vb) = (8192.0f32 / 32768.0, 4096.0f32 / 32768.0);

    let engine = manual_engine(rate, 2);
    let xf_ms = 200u32;
    let xf = (rate * xf_ms / 1000) as usize;
    engine.set_crossfade(xf_ms);
    engine.load(a.clone(), 0, true);
    engine.set_next(Some(b.clone()));
    let (out, events) = render_until_finished(&engine, 2, 333, (na + nb) * 3);
    let first = first_nonzero_frame(&out, 2);
    let fade = rate as usize * 5 / 1000;
    let end = audio_end_frame(&out, 2, fade);
    assert_eq!(end, first + na + nb - xf - 1, "the overlap shortens the total by the crossfade");
    let at = |f: usize| out[(first + f) * 2];
    assert!((at(na / 2) - va).abs() < 1e-4, "A before the overlap");
    let mid = na - xf / 2;
    let expect = (va + vb) * std::f32::consts::FRAC_1_SQRT_2;
    assert!((at(mid) - expect).abs() < 1e-3, "equal-power middle: {} vs {expect}", at(mid));
    assert!((at(na - xf + 1) - va).abs() < 2e-3, "the overlap starts at A's level");
    assert!((at(na + 100) - vb).abs() < 1e-4, "B after the overlap");
    assert!(max_step(&out, 2, first + fade..end - fade) < 2e-3, "no click at the boundaries");
    assert!(events.iter().any(|e| matches!(e, EngineEvent::AdvancedToNext { path, .. } if *path == b)));
    assert!(events.iter().any(|e| matches!(e, EngineEvent::TrackFinished { path } if *path == b)));
    assert_eq!(engine.snapshot().underruns, 0);
}

#[test]
fn crossfade_is_dropped_when_the_successor_is_cleared() {
    let dir = TempDir::new("crossfade_clear");
    let a = dir.file("a.wav");
    let b = dir.file("b.wav");
    let rate = 48_000u32;
    let n = rate as usize / 2;
    write_wav(&a, rate, 2, &vec![8192i16; n * 2]);
    write_wav(&b, rate, 2, &vec![4096i16; n * 2]);
    let engine = manual_engine(rate, 2);
    engine.set_crossfade(200);
    engine.load(a.clone(), 0, true);
    engine.set_next(Some(b.clone()));
    engine.set_next(None);
    let (out, events) = render_until_finished(&engine, 2, 333, n * 4);
    let first = first_nonzero_frame(&out, 2);
    let fade = rate as usize * 5 / 1000;
    assert_eq!(audio_end_frame(&out, 2, fade), first + n - 1, "A plays in full");
    assert!(events.iter().any(|e| matches!(e, EngineEvent::TrackFinished { path } if *path == a)));
}

#[test]
fn speed_shortens_the_output_and_reports_track_time() {
    let dir = TempDir::new("speed");
    let a = dir.file("a.wav");
    let rate = 48_000u32;
    let na = rate as usize * 2;
    write_wav(&a, rate, 2, &offset_sine(rate, 440.0, 0, na));

    let engine = manual_engine(rate, 2);
    engine.set_speed(2.0);
    engine.load(a.clone(), 0, true);
    // Half a second of output is a second of the track.
    let mut out = render(&engine, 2, rate as usize / 4);
    out.extend(render(&engine, 2, rate as usize / 4));
    let first = first_nonzero_frame(&out, 2);
    let rendered_ms = ((out.len() / 2 - first) * 1000 / rate as usize) as u64;
    let pos = engine.snapshot().position_ms;
    assert!(pos.abs_diff(rendered_ms * 2) <= 30, "position {pos} ms after {rendered_ms} ms at 2x");

    // Back to normal speed: the track continues from where it was.
    engine.set_speed(1.0);
    let before = engine.snapshot().position_ms;
    let _ = render(&engine, 2, rate as usize / 10);
    let after = engine.snapshot().position_ms;
    assert!(after >= before.saturating_sub(30) && after <= before + 200, "{before} -> {after}");

    let (rest, events) = render_until_finished(&engine, 2, 333, na * 3);
    out.extend(rest);
    assert!(events.iter().any(|e| matches!(e, EngineEvent::TrackFinished { path } if *path == a)));
    let snap = engine.snapshot();
    let path = snap.signal.as_ref().map(|s| s.resampled);
    assert_ne!(path, Some(true), "back at 1x the path is not resampled: {path:?}");
}

#[test]
fn speed_is_clamped_and_whole_track_length_scales() {
    let dir = TempDir::new("speed_len");
    let a = dir.file("a.wav");
    let rate = 48_000u32;
    let na = rate as usize;
    write_wav(&a, rate, 2, &vec![8192i16; na * 2]);
    let engine = manual_engine(rate, 2);
    engine.set_speed(8.0); // clamped to 2x
    engine.load(a.clone(), 0, true);
    let (out, events) = render_until_finished(&engine, 2, 333, na * 3);
    assert!(events.iter().any(|e| matches!(e, EngineEvent::TrackFinished { .. })));
    let first = first_nonzero_frame(&out, 2);
    let last = last_nonzero_frame(&out, 2);
    let len = last - first + 1;
    assert!(len.abs_diff(na / 2) < rate as usize / 50, "{len} frames at 2x (expected ~{})", na / 2);
}
