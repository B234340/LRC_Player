//! Persistent playback engine.
//!
//! One long-lived engine thread owns the decoder (symphonia), the converter (channel mapping +
//! rubato resampling) and the producer side of a lock-free SPSC ring; the audio callback owns a
//! [`renderer::Renderer`] that pops from the ring and applies fades, volume, EQ and limiting.
//! The output stream stays open across tracks, pauses and seeks; it is only rebuilt on device
//! changes/errors (the current track resumes at the audible position).
//!
//! ```no_run
//! use lrc_player_adapters_audio::audio::engine::{AudioEngine, EngineConfig, EngineEvent};
//! let engine = AudioEngine::new(EngineConfig::default()).unwrap();
//! engine.load("song.flac".into(), 0, true);
//! loop {
//!     while let Some(ev) = engine.try_recv_event() {
//!         if let EngineEvent::TrackFinished { .. } = ev { return; }
//!     }
//!     let snap = engine.snapshot();
//!     println!("{:?} {} ms", snap.state, snap.position_ms);
//!     std::thread::sleep(std::time::Duration::from_millis(100));
//! }
//! ```

mod autoeq_fit;
#[cfg(feature = "bench-internals")]
#[doc(hidden)]
pub mod bench_support;
pub(crate) mod channel_map;
mod channel_tools;
mod convert;
mod crossfade;
mod crossfeed;
mod device_watch;
mod dither;
mod dsp;
mod engine_thread;
mod eq_loudness;
pub mod loudness;
mod low_volume;
mod normalization;
mod output;
mod output_coreaudio;
mod output_wasapi;
mod peq;
pub(crate) mod priority;
mod renderer;
mod signal;
pub(crate) mod source;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_dsp;
#[cfg(test)]
mod tests_output;

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::Result;
use crossbeam_channel::{Receiver, Sender};

pub use autoeq_fit::{
    auto_eq, filters_response_db, fit_grid, parse_frequency_response,
    parse_frequency_response_str, prepare_curves, AutoEqOptions, AutoEqResult, CurveParseError,
    FrequencyResponse, PreparedCurves, CURVE_MAX_BYTES, FIT_MAX_HZ, FIT_MIN_HZ, TREBLE_WEIGHT,
};
pub use channel_tools::{ChannelSwap, ChannelTools};
pub use convert::ResamplerKind;
pub use crossfade::MAX_CROSSFADE_MS;

/// Playback speed range of [`AudioEngine::set_speed`].
pub const MIN_SPEED: f32 = 0.5;
pub const MAX_SPEED: f32 = 2.0;
pub use crossfeed::{Crossfeed, CrossfeedLevel};
pub use dither::DitherMode;
pub use dsp::{
    auto_headroom_preview_db, combined_response_db, EqSettings, EQ_BANDS, EQ_FREQUENCIES_HZ,
    EQ_MAX_GAIN_DB,
};
pub use eq_loudness::{eq_loudness, eq_loudness_at_volume, match_eq_loudness, EqLoudness};
pub use low_volume::{low_volume_response_db, LowVolumeBoost, LowVolumeCompensation};
pub use normalization::{GainSource, LoudnessHint, Normalization, NormalizationMode};
pub use peq::{
    parse_apo, parse_autoeq, write_apo, ApoImport, FilterKind, ParametricEq, PeqChannel,
    PeqChannelMode, PeqFilter, PeqSide, PEQ_MAX_FILTERS, PEQ_MAX_GAIN_DB,
};
pub use renderer::SpectrumTap;
pub use signal::SignalPath;
pub use source::{probe_track, TrackInfo};

use engine_thread::{Command, EngineThread, EntryInfo, SharedInfo};
use renderer::{PositionGuard, Renderer, RtShared};

/// Where the engine sends audio.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputMode {
    /// A cpal output stream (WASAPI / CoreAudio / ALSA-Pulse).
    Cpal,
    /// No device: the caller drives rendering via [`AudioEngine::render_manual`]
    /// (tests, offline rendering, headless use).
    Manual { sample_rate: u32, channels: u16 },
}

/// Engine configuration. `Default` is tuned for robustness under CPU load.
#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub output: OutputMode,
    /// Initial output device by name; `None` follows the system default device.
    pub device: Option<String>,
    /// Requested device buffer (cpal `BufferSize::Fixed`), clamped to the device range.
    /// WASAPI exclusive: the stream is double-buffered, so the period is `buffer_ms / 2`
    /// (at most 100 ms), but never below the device's default period: `buffer_ms` does not
    /// lower the exclusive latency below what the driver is tuned for. WASAPI Raw shared
    /// stream ([`EngineConfig::bypass_system_effects`]): at least 20 ms.
    pub buffer_ms: u32,
    /// Size of the decoder -> callback ring.
    pub ring_ms: u32,
    /// Audio that must be buffered before (re)starting output after load/seek/underrun.
    pub prebuffer_ms: u32,
    /// Fade length for pause/resume/seek/stop/track switch/underrun.
    pub fade_ms: u32,
    pub resampler: ResamplerKind,
    /// Initial linear volume (0..=2; >1 is gain with soft limiting).
    pub volume: f32,
    /// Base interval of the engine thread's device probes:
    /// - no device open: retries back off from this interval, doubling up to 30 s
    ///   (load/play restart the backoff);
    /// - WASAPI/CoreAudio: default-device changes (when following the default) and the
    ///   return of a missing preferred device are checked at this interval;
    /// - ALSA (Linux/BSD): the default device is never polled (it is the constant `default`
    ///   PCM, which the sound server reroutes itself); a missing preferred device is looked
    ///   for every `max(device_poll_ms, 10 s)` using name hints only.
    ///
    /// Stream errors and stalls trigger reopening regardless of this interval.
    pub device_poll_ms: u32,
    /// Windows: open the device in WASAPI exclusive mode (bit-perfect, other apps are muted
    /// while we hold it). Falls back to the shared cpal output automatically, reporting
    /// [`EngineEvent::ExclusiveUnavailable`]. Ignored (with that event) on other OSes; macOS
    /// has no exclusive mode here, but gets the same rate matching from
    /// [`EngineConfig::match_device_rate`] (and the physical depth from
    /// [`EngineConfig::raise_device_bit_depth`]).
    pub exclusive: bool,
    /// macOS: switch the output device's nominal sample rate (Audio MIDI Setup) to the rate
    /// of the track being played when the device supports it, so nothing is resampled. The
    /// change affects every app on the device; a track at another rate than the current one
    /// starts after a short gap (the output is reopened), same-rate tracks stay gapless. The
    /// original rate is restored on shutdown (unless it was changed by hand meanwhile).
    /// Ignored on other OSes.
    pub match_device_rate: bool,
    /// macOS: raise the device's physical format (Audio MIDI Setup "Format") to its deepest
    /// mixable integer/float format at the current rate when it is shallower (e.g. a DAC left
    /// at 16 bit), so the system does not truncate our float stream. Restored on shutdown.
    /// Ignored on other OSes.
    pub raise_device_bit_depth: bool,
    /// Windows, shared mode: open the output as a WASAPI shared stream of category Media
    /// with `AUDCLNT_STREAMOPTIONS_RAW`, so the system/OEM enhancement effects (Equalizer
    /// APO, Dolby, Nahimic, Loudness Equalization...) are bypassed for this player. Endpoint
    /// (always-on) processing, the system mixer and endpoint volume still apply, so this is
    /// not bit-perfect. Falls back to the plain cpal output when the device refuses it (or
    /// the mix format is not 32-bit float). Exclusive mode, when it opens, takes precedence.
    /// Ignored on other OSes.
    pub bypass_system_effects: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            output: OutputMode::Cpal,
            device: None,
            buffer_ms: 50,
            ring_ms: 1000,
            prebuffer_ms: 200,
            fade_ms: 10,
            resampler: ResamplerKind::Fft,
            volume: 1.0,
            device_poll_ms: 1000,
            exclusive: false,
            match_device_rate: false,
            raise_device_bit_depth: false,
            bypass_system_effects: false,
        }
    }
}

/// Transport state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EngineState {
    #[default]
    Stopped,
    /// A track was loaded/seeked-from-stop and audio is being prebuffered.
    Loading,
    Playing,
    Paused,
}

/// The output device currently in use.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    pub name: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_format: String,
    /// Fixed buffer size requested from the device (None = device default).
    pub buffer_frames: Option<u32>,
    /// True when the engine follows the system default device.
    pub follows_default: bool,
    /// The device is held in exclusive mode (WASAPI exclusive; no system mixer in the path).
    pub exclusive: bool,
    /// TPDF dither is armed: integer format of <= 24 bits (or, on macOS, a float stream to a
    /// device whose physical format is 16 bit or less) and [`DitherMode::Auto`]. It is
    /// applied only while the signal is processed (gain, EQ, resampling...), so untouched
    /// audio stays bit-perfect.
    pub dither: bool,
    /// macOS: integer depth of the device's physical format (Audio MIDI Setup "Format"), the
    /// format the system converts our stream to. `None` for float physical formats, when it
    /// cannot be read, and on other OSes.
    pub physical_bits: Option<u32>,
    /// macOS: the device offers a deeper mixable physical format at this rate than the one
    /// in use (Settings' "raise the device bit depth" would switch to it). `false` elsewhere.
    pub physical_raisable: bool,
    /// macOS: device latency + safety offset + stream latency (frames at `sample_rate`),
    /// included in the audible position. `None` on other OSes.
    pub presentation_latency_frames: Option<u32>,
    /// Windows shared mode: the stream was opened with `AUDCLNT_STREAMOPTIONS_RAW` and the
    /// device accepted it (system enhancement effects bypassed; see
    /// [`EngineConfig::bypass_system_effects`]). Endpoint effects may still apply.
    pub system_effects_bypassed: bool,
}

/// Cheap, consistent view of the engine for per-frame UI use.
#[derive(Clone, Debug, PartialEq)]
pub struct EngineSnapshot {
    pub state: EngineState,
    /// Track that is audible now (switches exactly at gapless boundaries).
    pub path: Option<PathBuf>,
    /// Audible position (latency compensated, interpolated between callbacks).
    pub position_ms: u64,
    pub duration_ms: Option<u64>,
    pub device: Option<DeviceInfo>,
    pub underruns: u64,
    pub volume: f32,
    pub muted: bool,
    /// Signal chain of the audible track (`None` when stopped or without a device).
    pub signal: Option<SignalPath>,
}

/// Notifications from the engine.
#[derive(Clone, Debug, PartialEq)]
pub enum EngineEvent {
    /// `load()` accepted the file (duration from the container, no decode).
    TrackStarted {
        path: PathBuf,
        duration_ms: Option<u64>,
    },
    /// Playback crossed a gapless boundary into the track given by `set_next()`.
    AdvancedToNext {
        path: PathBuf,
        duration_ms: Option<u64>,
    },
    /// The last sample of the track was played and no next track was queued.
    /// (Not sent for gapless advances.)
    TrackFinished {
        path: PathBuf,
    },
    Error {
        path: Option<PathBuf>,
        message: String,
    },
    /// The output device was (re)opened, or lost (`None`).
    DeviceChanged {
        device: Option<DeviceInfo>,
    },
    StateChanged {
        state: EngineState,
    },
    /// Exclusive mode was requested but could not be used; playback continues on the shared
    /// output. `reason` is user-presentable (device in use, format unsupported, unsupported
    /// OS...). Repeated identical reasons are reported once.
    ExclusiveUnavailable {
        reason: String,
    },
}

/// Callback invoked (on the engine thread) whenever an event is queued.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

pub(crate) struct EventSink {
    tx: Sender<EngineEvent>,
    waker: Arc<Mutex<Option<Waker>>>,
}

impl EventSink {
    pub(crate) fn send(&self, ev: EngineEvent) {
        let _ = self.tx.send(ev);
        let waker = self.waker.lock().ok().and_then(|w| w.clone());
        if let Some(w) = waker {
            w();
        }
    }
}

/// Handle to the playback engine. `Send + Sync`; dropping it stops audio (with a short fade)
/// and joins the engine thread.
pub struct AudioEngine {
    cmd_tx: Sender<Command>,
    events_rx: Receiver<EngineEvent>,
    rt: Arc<RtShared>,
    info: Arc<Mutex<SharedInfo>>,
    waker: Arc<Mutex<Option<Waker>>>,
    manual: Arc<Mutex<Option<Renderer>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// Keeps `snapshot().position_ms` monotonic within a segment.
    pos_guard: Mutex<PositionGuard>,
}

impl AudioEngine {
    /// Spawns the engine thread and opens the output. A missing device is not an error: an
    /// `Error`/`DeviceChanged{None}` event is emitted and the engine retries with backoff
    /// (see [`EngineConfig::device_poll_ms`]).
    pub fn new(cfg: EngineConfig) -> Result<Self> {
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let (ev_tx, events_rx) = crossbeam_channel::unbounded();
        let rt = Arc::new(RtShared::new(cfg.volume));
        rt.set_volume(cfg.volume);
        let info = Arc::new(Mutex::new(SharedInfo::default()));
        let waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
        let manual = Arc::new(Mutex::new(None));
        let sink = EventSink {
            tx: ev_tx,
            waker: waker.clone(),
        };
        let (rt2, info2, manual2) = (rt.clone(), info.clone(), manual.clone());
        // The engine thread owns the (!Send) cpal stream, so it is constructed on that thread.
        let handle = std::thread::Builder::new()
            .name("lrc-audio-engine".into())
            .spawn(move || EngineThread::new(cfg, cmd_rx, sink, rt2, info2, manual2).run())?;
        Ok(Self {
            cmd_tx,
            events_rx,
            rt,
            info,
            waker,
            manual,
            thread: Mutex::new(Some(handle)),
            pos_guard: Mutex::new(PositionGuard::default()),
        })
    }

    fn send(&self, cmd: Command) {
        if cmd.is_jump() {
            self.rt.jumps_sent.fetch_add(1, Ordering::Relaxed);
        }
        let _ = self.cmd_tx.send(cmd);
    }

    /// Loads `path` and starts at `start_ms` (playing if `autoplay`, else paused once
    /// prebuffered). Clears any queued next track.
    pub fn load(&self, path: PathBuf, start_ms: u64, autoplay: bool) {
        self.send(Command::Load {
            path,
            start_ms,
            autoplay,
        });
    }

    /// Queues the track to splice in gaplessly when the current one ends (`None` clears).
    /// Call again after every `AdvancedToNext`/`TrackStarted` with the following track.
    ///
    /// The successor is spliced into the ring when the current track finishes *decoding*,
    /// up to `ring_ms` before it finishes playing. From then on it is committed: calling
    /// `set_next` again with the same path is a no-op (it will not play twice), and a
    /// different path (or `None`) only affects what follows the spliced track, unless a seek
    /// discards the splice: then the latest call counts. A `set_next`
    /// arriving after the current track has already finished playing starts the next track
    /// after a short prebuffer instead of gaplessly.
    pub fn set_next(&self, path: Option<PathBuf>) {
        self.send(Command::SetNext(path));
    }

    /// Like `set_next(None)`, but also takes back a successor that is already spliced in, so
    /// that the audible track is certainly the last one. Only in that case playback is
    /// interrupted for a moment (as by a seek to the current position).
    pub fn take_back_next(&self) {
        self.send(Command::TakeBackNext);
    }

    pub fn play(&self) {
        self.send(Command::Play);
    }

    pub fn pause(&self) {
        self.send(Command::Pause);
    }

    pub fn stop(&self) {
        self.send(Command::Stop);
    }

    /// Sample-accurate seek within the audible track (container seek index, no decode from
    /// the start). Rapid successive seeks are coalesced. Seeking past the end finishes the
    /// track (`TrackFinished`). If the file cannot be repositioned at all (e.g. it vanished),
    /// an `Error` is emitted and the engine stops. From `Stopped`, loads the last track
    /// paused at `ms`.
    pub fn seek(&self, ms: u64) {
        self.send(Command::Seek(ms));
    }

    /// Whether a load or seek was sent that [`AudioEngine::snapshot`] does not show yet, so that
    /// its position is still the one before the jump. (Repositioning can take a while on a slow
    /// drive.)
    pub fn jump_pending(&self) -> bool {
        self.rt.jumps_done.load(Ordering::Acquire) < self.rt.jumps_sent.load(Ordering::Relaxed)
    }

    /// Linear volume 0..=2 (smoothed in the callback, applied immediately).
    pub fn set_volume(&self, linear: f32) {
        self.rt.set_volume(linear);
    }

    pub fn set_muted(&self, muted: bool) {
        self.rt.muted.store(muted, Ordering::Relaxed);
    }

    pub fn set_eq(&self, eq: EqSettings) {
        self.send(Command::SetEq(eq));
    }

    /// Loudness normalization (ReplayGain tags, else hints from [`Self::set_loudness_hint`]).
    /// A change ramps the audible track's gain smoothly.
    pub fn set_normalization(&self, n: Normalization) {
        self.send(Command::SetNormalization(n));
    }

    /// Loudness data for a file without ReplayGain tags (e.g. an EBU R128 scan); `None`
    /// forgets it. Tags in the file always win. If `path` is playing, its gain ramps to the
    /// new value over ~300 ms; queued tracks pick it up at their gapless boundary. The engine
    /// keeps a bounded map of the most recent hints.
    pub fn set_loudness_hint(&self, path: PathBuf, hint: Option<LoudnessHint>) {
        self.send(Command::SetLoudnessHint(path, hint));
    }

    /// Parametric EQ (in series after the 10-band EQ; both may be active). Changes are
    /// crossfaded. Only the first [`PEQ_MAX_FILTERS`] filters (per channel) are used. With
    /// [`PeqChannelMode::Separate`] output channel 1 gets `right`, every other channel the
    /// main set (see [`ParametricEq`]).
    pub fn set_parametric_eq(&self, eq: ParametricEq) {
        self.send(Command::SetParametricEq(eq));
    }

    /// Sets the graphic EQ, the parametric EQ and a trim in one step: the output goes from the
    /// old chain to the new one in a single ~20 ms crossfade, with the matching auto headroom
    /// and never through a mix of the two settings.
    ///
    /// `trim_db` (<= 0, anything else counts as 0) is a plain extra gain for loudness-matched
    /// comparisons (see [`match_eq_loudness`]); it is part of [`SignalPath::headroom_db`]. It
    /// stays until the next call ([`Self::set_eq`] and [`Self::set_parametric_eq`] do not
    /// change it), so end a comparison with a trim of 0.
    pub fn set_eq_chain(&self, eq: EqSettings, peq: ParametricEq, trim_db: f32) {
        self.send_eq_chain(eq, peq, trim_db, None);
    }

    /// [`Self::set_eq_chain`] together with [`Self::set_auto_headroom`]: for a change of the
    /// headroom setting that also changes the trim.
    pub fn set_eq_chain_and_headroom(&self, eq: EqSettings, peq: ParametricEq, trim_db: f32, auto_headroom: bool) {
        self.send_eq_chain(eq, peq, trim_db, Some(auto_headroom));
    }

    fn send_eq_chain(&self, eq: EqSettings, peq: ParametricEq, trim_db: f32, auto_headroom: Option<bool>) {
        // A trim too small to change the gain is none (like the preamps).
        let trim_db = if trim_db < -1.0e-3 && trim_db.is_finite() { trim_db } else { 0.0 };
        self.send(Command::SetEqChain { eq, peq, trim_db, auto_headroom });
    }

    /// Headphone crossfeed (stereo output only; bypassed otherwise).
    pub fn set_crossfeed(&self, c: Crossfeed) {
        self.send(Command::SetCrossfeed(c));
    }

    /// Left/right swap, polarity and balance (see [`ChannelTools`]). Changes are crossfaded.
    pub fn set_channel_tools(&self, t: ChannelTools) {
        self.send(Command::SetChannelTools(t));
    }

    /// Boosts low and high frequencies at low volume (off by default; see
    /// [`LowVolumeCompensation`]). Follows every volume change by itself (not mute), from the
    /// first sample on; changes are crossfaded.
    pub fn set_low_volume_compensation(&self, c: LowVolumeCompensation) {
        self.send(Command::SetLowVolume(c));
    }

    /// Automatic headroom (default on): lowers the level by the active EQs' largest boost net
    /// of their preamps, so boosts do not drive the limiter. The low-volume compensation needs
    /// none: its boost is always smaller than the volume drop it follows.
    pub fn set_auto_headroom(&self, on: bool) {
        self.send(Command::SetAutoHeadroom(on));
    }

    /// `None` follows the system default device (changes are picked up automatically).
    pub fn set_output_device(&self, name: Option<String>) {
        self.send(Command::SetDevice(name));
    }

    /// Windows: switch WASAPI exclusive mode on/off (reopens the output; the audible track
    /// resumes where it was). Failures fall back to the shared output and are reported with
    /// [`EngineEvent::ExclusiveUnavailable`]. Other OSes: a no-op that reports
    /// `ExclusiveUnavailable` when turning it on.
    pub fn set_exclusive(&self, on: bool) {
        self.send(Command::SetExclusive(on));
    }

    /// macOS: see [`EngineConfig::match_device_rate`]. Turning it on while stopped or paused
    /// reopens the output now; while playing it applies from the next track. Turning it off
    /// restores the device's original rate and reopens the output (a short fade). A no-op on
    /// other OSes.
    pub fn set_match_device_rate(&self, on: bool) {
        self.send(Command::SetMatchDeviceRate(on));
    }

    /// macOS: see [`EngineConfig::raise_device_bit_depth`]. Applies right away (the output is
    /// reopened with a short fade); turning it off restores the original physical format. A
    /// no-op on other OSes.
    pub fn set_raise_device_bit_depth(&self, on: bool) {
        self.send(Command::SetRaiseDeviceBitDepth(on));
    }

    /// Windows: see [`EngineConfig::bypass_system_effects`]. Reopens the output (a short
    /// fade) only when it is a shared one (Raw or cpal); an exclusive output is unaffected.
    /// A no-op on other OSes.
    pub fn set_bypass_system_effects(&self, on: bool) {
        self.send(Command::SetBypassSystemEffects(on));
    }

    /// Dither policy for integer output formats (see [`DitherMode`]); applies immediately.
    pub fn set_dither(&self, mode: DitherMode) {
        self.send(Command::SetDither(mode));
    }

    /// Playback speed, clamped to [`MIN_SPEED`]..=[`MAX_SPEED`] (1 = normal). Done by
    /// resampling, so the pitch follows the speed (like a turntable). The playing track
    /// continues from its position; the output is not bit-perfect while it is not 1.
    pub fn set_speed(&self, speed: f32) {
        let speed = if speed.is_finite() { speed.clamp(MIN_SPEED, MAX_SPEED) } else { 1.0 };
        self.send(Command::SetSpeed(speed));
    }

    /// Crossfade length into the queued successor (0 = gapless, the default). Takes effect
    /// for the next track boundary; set it before [`AudioEngine::set_next`] to decide per
    /// transition (e.g. no crossfade within an album).
    pub fn set_crossfade(&self, ms: u32) {
        self.send(Command::SetCrossfade(ms.min(MAX_CROSSFADE_MS)));
    }

    /// `position_ms` never decreases while the same track segment plays (it may hold still for
    /// the output latency right after a resume); it changes discontinuously only on
    /// load/seek/stop/track change.
    pub fn snapshot(&self) -> EngineSnapshot {
        let clock = self.rt.clock.read();
        let now = self.rt.now_ns();
        let underruns = self.rt.underruns.load(Ordering::Relaxed);
        let volume = self.rt.volume();
        let muted = self.rt.muted.load(Ordering::Relaxed);
        let info = match self.info.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let mut segment = None;
        let mut audible: Option<&EntryInfo> = None;
        let (path, position_ms, duration_ms) = if info.state == EngineState::Stopped {
            match &info.last {
                Some(e) => (Some(e.path.clone()), 0, e.duration_ms),
                None => (None, 0, None),
            }
        } else {
            let live = info
                .entries
                .iter()
                .find(|e| e.seq == clock.track_seq && clock.gen >= e.gen);
            audible = live.or(info.entries.first());
            match (live, info.entries.first()) {
                (Some(e), _) => {
                    segment = Some((clock.gen, clock.track_seq));
                    let ms = engine_thread::media_ms(e.base_ms, clock.audible_ms(now), e.speed);
                    (Some(e.path.clone()), ms, e.duration_ms)
                }
                (None, Some(e)) => (Some(e.path.clone()), e.base_ms, e.duration_ms),
                (None, None) => (None, 0, None),
            }
        };
        // Lock order: info -> pos_guard (pos_guard is only ever locked here).
        let position_ms = match self.pos_guard.lock() {
            Ok(mut g) => g.apply(segment, position_ms),
            Err(p) => p.into_inner().apply(segment, position_ms),
        };
        let position_ms = match duration_ms {
            Some(d) => position_ms.min(d),
            None => position_ms,
        };
        EngineSnapshot {
            state: info.state,
            path,
            position_ms,
            duration_ms,
            device: info.device.clone(),
            underruns,
            volume,
            muted,
            signal: audible.and_then(|e| {
                signal_path(
                    e,
                    &info,
                    volume,
                    muted,
                    self.rt.limiter_ns.load(Ordering::Relaxed),
                    now,
                )
            }),
        }
    }

    pub fn try_recv_event(&self) -> Option<EngineEvent> {
        self.events_rx.try_recv().ok()
    }

    /// Blocks up to `timeout` for the next event.
    pub fn recv_event_timeout(&self, timeout: Duration) -> Option<EngineEvent> {
        self.events_rx.recv_timeout(timeout).ok()
    }

    /// Called (from the engine thread) after each queued event, e.g. `ctx.request_repaint()`.
    pub fn set_waker(&self, f: Waker) {
        if let Ok(mut w) = self.waker.lock() {
            *w = Some(f);
        }
    }

    /// Lock-free tap of the most recent post-gain mono output samples.
    pub fn spectrum_tap(&self) -> SpectrumTap {
        self.rt.tap.clone()
    }

    pub fn output_device_names() -> Vec<String> {
        output::output_device_names()
    }

    pub fn default_output_device_name() -> Option<String> {
        output::default_output_device_name()
    }

    /// For [`OutputMode::Manual`]: renders the next `out.len()` interleaved samples.
    /// Returns false if no manual output is active.
    pub fn render_manual(&self, out: &mut [f32]) -> bool {
        let mut slot = match self.manual.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        match slot.as_mut() {
            Some(r) => {
                r.render(out, 0);
                true
            }
            None => false,
        }
    }

    /// Samples currently buffered for the manual renderer (tests use it to pace rendering).
    #[cfg(test)]
    pub(crate) fn manual_available(&self) -> Option<usize> {
        self.manual.lock().ok()?.as_ref().map(|r| r.available())
    }

    /// Waits until the engine thread handled (and published) every command sent so far.
    #[cfg(test)]
    pub(crate) fn sync(&self) {
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.send(Command::Sync(tx));
        rx.recv_timeout(Duration::from_secs(10))
            .expect("engine thread did not answer");
    }

    #[cfg(test)]
    pub(crate) fn rt_weak(&self) -> std::sync::Weak<RtShared> {
        Arc::downgrade(&self.rt)
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(Command::Shutdown);
        let handle = match self.thread.lock() {
            Ok(mut g) => g.take(),
            Err(p) => p.into_inner().take(),
        };
        if let Some(h) = handle {
            // Dropped from the engine thread itself (e.g. the last owner released inside the
            // waker callback): joining would deadlock/panic. The thread exits on its own
            // after processing the Shutdown command.
            if h.thread().id() != std::thread::current().id() {
                let _ = h.join();
            }
        }
        if let Ok(mut m) = self.manual.lock() {
            m.take();
        }
    }
}

/// Builds the audible track's [`SignalPath`] (`None` without a device).
fn signal_path(
    e: &EntryInfo,
    info: &SharedInfo,
    volume: f32,
    muted: bool,
    limiter_ns: u64,
    now_ns: u64,
) -> Option<SignalPath> {
    let device = info.device.as_ref()?;
    let dsp = &info.dsp;
    let resampled = (e.meta.sample_rate != 0 && e.meta.sample_rate != device.sample_rate) || e.speed != 1.0;
    // (mute leaves the compensation as it is)
    let low_volume = dsp.low_volume.boost(volume);
    let volume = if muted { 0.0 } else { volume };
    let mut s = SignalPath {
        codec: e.meta.codec.to_string(),
        source_rate: e.meta.sample_rate,
        source_bits: e.meta.bits,
        source_channels: e.meta.channels,
        resampled,
        resampler: resampled.then_some(dsp.resampler),
        channels_mapped: e.meta.channels != 0 && e.meta.channels != device.channels,
        output: device.clone(),
        eq: dsp.eq,
        parametric_eq: dsp.peq,
        crossfeed: dsp.crossfeed,
        low_volume,
        channel_tools: dsp.channel_tools,
        normalization_db: e.gain.db,
        normalization_source: e.gain.source,
        // A resampled track without a normalization gain also gets the engine's fixed
        // resample headroom (-1 dB, see `engine_thread::RESAMPLE_HEADROOM`).
        headroom_db: dsp.headroom_db
            + if resampled && e.gain.source == GainSource::None {
                -1.0
            } else {
                0.0
            },
        volume,
        volume_active: volume != 1.0,
        limiter_engaged: limiter_ns != 0 && now_ns.saturating_sub(limiter_ns) < 1_000_000_000,
        bit_perfect: false,
    };
    s.bit_perfect = s.compute_bit_perfect();
    Some(s)
}

impl From<&engine_thread::Entry> for EntryInfo {
    fn from(e: &engine_thread::Entry) -> Self {
        EntryInfo {
            seq: e.seq,
            gen: e.gen,
            path: e.path.clone(),
            duration_ms: e.duration_ms,
            base_ms: e.base_ms,
            meta: e.meta,
            gain: e.gain,
            speed: e.speed,
        }
    }
}
