//! The engine/control thread: command handling, decoding into the ring, gapless splicing,
//! state/event bookkeeping and device management. Never runs on the realtime thread.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::StreamTrait;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError};

use super::channel_tools::{ChannelCoeffs, ChannelTools};
use super::convert::{Converter, SourceFormat};
use super::crossfade::{hold_samples, Hold, MixIn};
use super::crossfeed::CrossfeedCoeffs;
use super::device_watch::{DeviceWatch, PresentPolicy};
use super::dither::{DitherControl, DitherMode};
use super::dsp::{auto_headroom_db_from, db_to_linear, EqCoeffs, EqSettings};
use super::low_volume::LowVolumeCompensation;
use super::normalization::{resolve_gain, GainSource, TrackGain};
use super::output;
#[cfg(target_os = "macos")]
use super::output_coreaudio;
use super::output_coreaudio::DeviceRestore;
use super::output_wasapi::{self, ExclusivePolicy, Plan, SourceHint};
use super::peq::PeqCoeffs;
use super::priority;
use super::renderer::{new_pair, Feeder, Marker, RenderConfig, Renderer, RtCommand, RtShared};
use super::signal;
use super::source::{TrackMeta, TrackSource};
use super::{Crossfeed, LoudnessHint, Normalization, ParametricEq};
use super::{DeviceInfo, EngineConfig, EngineEvent, EngineState, EventSink, OutputMode};

pub(crate) enum Command {
    Load {
        path: PathBuf,
        start_ms: u64,
        autoplay: bool,
    },
    SetNext(Option<PathBuf>),
    /// `SetNext(None)`, also for a successor that is already in the ring.
    TakeBackNext,
    Play,
    Pause,
    Stop,
    Seek(u64),
    SetEq(EqSettings),
    SetNormalization(Normalization),
    SetLoudnessHint(PathBuf, Option<LoudnessHint>),
    SetParametricEq(ParametricEq),
    /// Both EQs and the trim (dB) in one step.
    SetEqChain {
        eq: EqSettings,
        peq: ParametricEq,
        trim_db: f32,
        /// `None` keeps the setting.
        auto_headroom: Option<bool>,
    },
    SetCrossfeed(Crossfeed),
    SetChannelTools(ChannelTools),
    SetLowVolume(LowVolumeCompensation),
    SetAutoHeadroom(bool),
    SetDevice(Option<String>),
    SetExclusive(bool),
    SetMatchDeviceRate(bool),
    SetRaiseDeviceBitDepth(bool),
    SetBypassSystemEffects(bool),
    SetDither(DitherMode),
    /// Crossfade length (ms) into the queued successor; 0 = gapless.
    SetCrossfade(u32),
    /// Playback speed (clamped by `AudioEngine::set_speed`).
    SetSpeed(f32),
    Shutdown,
    /// Test hook: answered once every earlier command was handled and published.
    #[cfg(test)]
    Sync(Sender<()>),
}

impl Command {
    /// Whether it moves the playback position (see `AudioEngine::jump_pending`).
    pub(crate) fn is_jump(&self) -> bool {
        matches!(self, Self::Load { .. } | Self::Seek(_))
    }
}

/// Snapshot data published for [`super::AudioEngine::snapshot`].
#[derive(Clone, Debug, Default)]
pub(crate) struct SharedInfo {
    pub(crate) state: EngineState,
    pub(crate) entries: Vec<EntryInfo>,
    pub(crate) last: Option<EntryInfo>,
    pub(crate) device: Option<DeviceInfo>,
    pub(crate) dsp: DspInfo,
}

/// DSP state published for the snapshot's [`super::SignalPath`].
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DspInfo {
    pub(crate) eq: bool,
    pub(crate) peq: bool,
    pub(crate) crossfeed: Option<super::CrossfeedLevel>,
    pub(crate) channel_tools: Option<ChannelTools>,
    /// The settings: the boost depends on the volume.
    pub(crate) low_volume: LowVolumeCompensation,
    pub(crate) headroom_db: f32,
    pub(crate) resampler: super::ResamplerKind,
}

#[derive(Clone, Debug)]
pub(crate) struct EntryInfo {
    pub(crate) seq: u64,
    pub(crate) gen: u64,
    pub(crate) path: PathBuf,
    pub(crate) duration_ms: Option<u64>,
    pub(crate) base_ms: u64,
    pub(crate) meta: TrackMeta,
    pub(crate) gain: TrackGain,
    /// Playback speed of the segment (see [`Entry::speed`]).
    pub(crate) speed: f32,
}

/// A track that has been (or is being) written into the ring, in ring order.
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub(crate) seq: u64,
    /// Generation of the segment this entry was started in.
    pub(crate) gen: u64,
    pub(crate) path: PathBuf,
    pub(crate) duration_ms: Option<u64>,
    /// Track position where the current segment starts (load/seek target).
    pub(crate) base_ms: u64,
    pub(crate) meta: TrackMeta,
    /// Normalization gain (attached to the entry so it switches at its gapless boundary).
    pub(crate) gain: TrackGain,
    /// Playback speed of the segment: track time advances `speed` × the rendered time from
    /// `base_ms` (see [`media_ms`]).
    pub(crate) speed: f32,
}

/// Track position (ms) of a segment that started at `base_ms` and has rendered up to
/// `clock_ms` on the output clock (which counts output frames from `base_ms`).
pub(crate) fn media_ms(base_ms: u64, clock_ms: u64, speed: f32) -> u64 {
    if speed == 1.0 {
        return clock_ms;
    }
    base_ms + (clock_ms.saturating_sub(base_ms) as f64 * f64::from(speed)).round() as u64
}

/// The source format as the converter sees it at `speed` (played faster = a higher rate
/// resampled down to the device rate; pitch follows the speed).
fn at_speed(fmt: SourceFormat, speed: f32) -> SourceFormat {
    if speed == 1.0 {
        return fmt;
    }
    SourceFormat { rate: (f64::from(fmt.rate) * f64::from(speed)).round().max(1.0) as u32, ..fmt }
}

/// The gapless successor being opened on an `lrc-open` thread (a slow disk/NAS/cloud file
/// must not stall the engine thread while the ring drains).
struct PendingOpen {
    path: PathBuf,
    rx: Receiver<anyhow::Result<TrackSource>>,
}

struct Decoding {
    src: TrackSource,
    conv: Option<Converter>,
    seq: u64,
    /// Ring sample index where `conv`'s first output sample landed.
    origin: u64,
    /// Output held back for a crossfade into the successor (see `crossfade`).
    hold: Hold,
    /// The previous track's tail, being mixed into this track's start.
    mix_in: Option<MixIn>,
}

enum Backend {
    Cpal(cpal::Stream),
    /// WASAPI exclusive stream (see `output_wasapi`).
    #[cfg(windows)]
    Wasapi(output_wasapi::ExclusiveStream),
    /// WASAPI shared stream of category Media with the Raw option (see
    /// `EngineConfig::bypass_system_effects`). Runs at the mix format like cpal: never part
    /// of the exclusive rate/format reopen logic.
    #[cfg(windows)]
    WasapiShared(#[allow(dead_code)] output_wasapi::SharedStream), // held for its Drop
    Manual,
}

struct Output {
    feeder: Feeder,
    info: DeviceInfo,
    backend: Backend,
    /// Rates the device's nominal rate can be switched to (macOS cpal output; else empty).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    rate_caps: Vec<u32>,
    /// CoreAudio device id (macOS cpal output; else `None`).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    device_id: Option<u32>,
    /// macOS: a nominal-rate switch the HAL accepted but had not completed at open (the
    /// device reaching it later is our own switch finishing, not a user change).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pending_rate: Option<u32>,
    /// cpal float stream: the physical depth it pre-dithers for (0 = none), see
    /// `output::CpalOutput::phys_bits`.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    phys_live: Option<Arc<AtomicU32>>,
}

pub(crate) struct EngineThread {
    cfg: EngineConfig,
    cmd_rx: Receiver<Command>,
    events: EventSink,
    rt: Arc<RtShared>,
    info: Arc<Mutex<SharedInfo>>,
    manual_slot: Arc<Mutex<Option<Renderer>>>,
    err_tx: Sender<String>,
    err_rx: Receiver<String>,

    output: Option<Output>,
    device_pref: Option<String>,
    device_error_reported: bool,
    eq: EqSettings,
    norm: Normalization,
    /// Sequence number of the last entry known to have been rendered to the device (0 = none).
    /// A loudness hint that arrives after its track started does not change that track's gain
    /// (no audible jump mid-track); it applies from the next time the track starts.
    heard_seq: u64,
    /// Loudness hints from the application (bounded, see `MAX_HINTS`).
    hints: HashMap<PathBuf, LoudnessHint>,
    peq: ParametricEq,
    xfeed: Crossfeed,
    channel_tools: ChannelTools,
    low_volume: LowVolumeCompensation,
    auto_headroom: bool,
    /// Trim of `AudioEngine::set_eq_chain` (dB, <= 0; 0 = none).
    trim_db: f32,
    /// Auto headroom plus trim currently applied (dB, <= 0).
    headroom_db: f32,
    /// DSP state for the snapshot, refreshed whenever DSP commands are built.
    dsp_info: DspInfo,
    state: EngineState,
    paused: bool,
    gen: u64,
    seq: u64,
    entries: VecDeque<Entry>,
    dec: Option<Decoding>,
    next_path: Option<PathBuf>,
    /// Crossfade length into the queued successor (0 = gapless).
    crossfade_ms: u32,
    /// Playback speed (1 = normal).
    speed: f32,
    next_src: Option<TrackSource>,
    /// The caller asked for something else than the spliced successor after it was spliced
    /// (see `drop_spliced`).
    splice_revoked: bool,
    /// `next_path` being opened in the background (its result goes to `next_src`).
    opening: Option<PendingOpen>,
    /// Ring index of the `End` marker of the last track (no next queued).
    end_index: Option<u64>,
    last: Option<Entry>,
    scratch: Vec<f32>,
    /// Schedule of device probes (retry backoff while no device, periodic checks).
    watch: DeviceWatch,
    last_callbacks: (u64, Instant),
    /// A segment was started and Loading -> Playing/Paused waits for the renderer to prime it.
    awaiting_prime: bool,
    /// A renderer queue overflowed (callbacks stalled while commands kept coming): the
    /// renderer has lost a command/marker and must be rebuilt to resynchronise.
    needs_rebuild: bool,
    /// Dither mode switch shared with the output streams.
    dither: DitherControl,
    /// Exclusive-mode fallback bookkeeping.
    excl: ExclusivePolicy,
    /// Source rate of the audible track: the rate an exclusive output is opened at.
    rate_hint: Option<u32>,
    /// Source channel count of the audible track (exclusive: see
    /// `output_wasapi::target_channels`).
    channels_hint: Option<u16>,
    /// Integer bit depth of the audible track and whether it decodes to floats (exclusive:
    /// the encoding order, see `output_wasapi::encoding_preference`).
    bits_hint: Option<u32>,
    float_hint: bool,
    /// The last reason the Raw shared stream could not be opened (logged once per reason).
    raw_failed: Option<String>,
    /// When the running Raw shared stream was opened, and until when the Raw shared stream
    /// is skipped after one failed right away (a flaky device must not cause a reopen loop).
    #[cfg_attr(not(windows), allow(dead_code))]
    raw_opened_at: Option<Instant>,
    raw_suppressed_until: Option<Instant>,
    /// Exclusive output (or macOS device rate matching): the gapless successor runs at
    /// another rate, so instead of being spliced it starts after the current track ended and
    /// the output was reopened at its rate.
    rate_switch_next: Option<TrackSource>,
    /// macOS: what this process changed on each device (nominal rate, physical format),
    /// kept across reopens and put back on shutdown or when the option is switched off.
    mac_restore: Vec<DeviceRestore>,
    /// Restore (rate, physical format) of every device in `mac_restore` before the next
    /// open (an option was switched off; the old stream is gone by then).
    pending_restore: (bool, bool),
    /// The device rate was changed outside the app during this track: do not match it back
    /// until the next track (the user's Audio MIDI Setup choice wins).
    user_rate_override: bool,
    /// Since when the transport has been idle (paused or stopped); `None` while it plays.
    idle_since: Option<Instant>,
    /// The output stream is paused because the transport was idle (cpal; see `idle_action`).
    suspended: bool,
    /// The output was closed because the transport was idle (WASAPI exclusive, or not opened
    /// yet at launch in exclusive mode); reopened by play/load/seek.
    closed_idle: bool,
    /// The device last used, still reported while the output is closed for idleness.
    closed_info: Option<DeviceInfo>,
    #[cfg(test)]
    sync_waiters: Vec<Sender<()>>,
}

const STALL_TIMEOUT: Duration = Duration::from_secs(3);
/// Upper bound for positions coming from the API (~2 years). Keeps every ms <-> frame <->
/// container-timestamp conversion far from u64 overflow (a debug-build panic would kill the
/// engine thread; a release build would wrap to garbage). Larger values simply mean "past
/// the end".
const MAX_POSITION_MS: u64 = 1 << 36;
const MAX_PUMP_SLICE: Duration = Duration::from_millis(20);
/// Loop cadence while a background open is pending, and the shortest idle-pause wait.
const OPEN_POLL: Duration = Duration::from_millis(20);
/// Longest loop wait while paused with a full ring (commands still wake the loop at once).
const IDLE_PAUSE_WAIT: Duration = Duration::from_millis(500);
/// Longest wait in `take_next_source` for a successor still being opened.
const OPEN_WAIT_MAX: Duration = Duration::from_millis(500);
/// Headroom for the inter-sample overs a band-limited resampler reconstructs (-1 dB), applied
/// to resampled tracks that have no normalization gain.
pub(crate) const RESAMPLE_HEADROOM: f32 = 0.891_250_9; // 10^(-1/20)
/// Idle output policy (see `idle_action`).
const IDLE_SUSPEND_PAUSED: Duration = Duration::from_secs(10);
const IDLE_SUSPEND_STOPPED: Duration = Duration::from_secs(1);
const IDLE_CLOSE_PAUSED: Duration = Duration::from_secs(60);
/// "Immediately" once stopped, but after the stop's fade-out and the last track's tail have
/// left the device buffer (dropping a stream discards what is still buffered).
const IDLE_CLOSE_STOPPED: Duration = Duration::from_millis(500);
/// Most of the output's presentation latency a user-driven drain (stop, seek, new track,
/// device change, quit) sleeps for: a long one (AirPlay ~2 s) would stall the engine.
const DRAIN_LATENCY_CAP: Duration = Duration::from_millis(500);
/// Upper bound of the presentation latency waited for where the tail must be heard (the end
/// of a track before a rate-switch reopen, the idle suspend after a stop).
const TAIL_LATENCY_MAX: Duration = Duration::from_secs(5);
/// Margin on top of the drained tail before an idle stopped stream is paused/closed.
const IDLE_TAIL_MARGIN: Duration = Duration::from_millis(200);
/// Loudness hints kept (an arbitrary one is forgotten beyond this).
const MAX_HINTS: usize = 4096;

/// Which DSP settings changed (selects the renderer commands to send).
#[derive(Clone, Copy, PartialEq, Eq)]
enum DspPart {
    All,
    /// The EQs, auto headroom or trim: always sent together.
    Eqs,
    Crossfeed,
    ChannelTools,
    LowVolume,
}

impl EngineThread {
    pub(crate) fn new(
        cfg: EngineConfig,
        cmd_rx: Receiver<Command>,
        events: EventSink,
        rt: Arc<RtShared>,
        info: Arc<Mutex<SharedInfo>>,
        manual_slot: Arc<Mutex<Option<Renderer>>>,
    ) -> Self {
        let (err_tx, err_rx) = crossbeam_channel::bounded(16);
        let device_pref = cfg.device.clone();
        let watch = DeviceWatch::new(cfg.device_poll_ms);
        let dither = DitherControl::new(rt.clone(), DitherMode::Auto);
        Self {
            cfg,
            cmd_rx,
            events,
            rt,
            info,
            manual_slot,
            err_tx,
            err_rx,
            output: None,
            device_pref,
            device_error_reported: false,
            eq: EqSettings::default(),
            norm: Normalization::default(),
            heard_seq: 0,
            hints: HashMap::new(),
            peq: ParametricEq::default(),
            xfeed: Crossfeed::default(),
            channel_tools: ChannelTools::default(),
            low_volume: LowVolumeCompensation::default(),
            auto_headroom: true,
            trim_db: 0.0,
            headroom_db: 0.0,
            dsp_info: DspInfo::default(),
            state: EngineState::Stopped,
            paused: false,
            gen: 0,
            seq: 0,
            entries: VecDeque::new(),
            dec: None,
            next_path: None,
            crossfade_ms: 0,
            speed: 1.0,
            next_src: None,
            splice_revoked: false,
            opening: None,
            end_index: None,
            last: None,
            scratch: Vec::with_capacity(32 * 1024),
            watch,
            last_callbacks: (0, Instant::now()),
            awaiting_prime: false,
            needs_rebuild: false,
            dither,
            excl: ExclusivePolicy::default(),
            rate_hint: None,
            channels_hint: None,
            bits_hint: None,
            float_hint: false,
            raw_failed: None,
            raw_opened_at: None,
            raw_suppressed_until: None,
            rate_switch_next: None,
            mac_restore: Vec::new(),
            pending_restore: (false, false),
            user_rate_override: false,
            idle_since: None,
            suspended: false,
            closed_idle: false,
            closed_info: None,
            #[cfg(test)]
            sync_waiters: Vec::new(),
        }
    }

    pub(crate) fn run(mut self) {
        priority::promote_decoder_thread();
        if self.cfg.exclusive && output_wasapi::SUPPORTED && self.cfg.output == OutputMode::Cpal {
            // Exclusive mode holds the DAC (and silences other apps): open it on the first
            // load instead of at launch.
            self.closed_idle = true;
        } else {
            self.open_output();
        }
        self.publish();
        let mut batch: Vec<Command> = Vec::with_capacity(16);
        'outer: loop {
            #[cfg(test)]
            test_hooks::with_engine(&self.rt, |h| h.loop_iters += 1);
            let timeout = self.wait_timeout();
            let first = if timeout.is_zero() {
                self.cmd_rx.try_recv().ok()
            } else {
                match self.cmd_rx.recv_timeout(timeout) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break 'outer,
                }
            };
            batch.clear();
            batch.extend(first);
            while let Ok(c) = self.cmd_rx.try_recv() {
                batch.push(c);
            }
            let jumps = batch.iter().filter(|c| c.is_jump()).count() as u64;
            let mut i = 0;
            while i < batch.len() {
                // Coalesce runs of seeks: only the last one matters.
                if matches!(batch[i], Command::Seek(_))
                    && matches!(batch.get(i + 1), Some(Command::Seek(_)))
                {
                    i += 1;
                    continue;
                }
                // DSP setting updates (e.g. a dragged slider) commute with everything else:
                // one that a later one in the batch overwrites is not applied.
                if batch[i + 1..].iter().any(|c| supersedes(c, &batch[i])) {
                    i += 1;
                    continue;
                }
                let cmd = std::mem::replace(&mut batch[i], Command::Play);
                if !self.handle(cmd) {
                    break 'outer;
                }
                i += 1;
            }
            self.housekeeping();
            self.publish();
            self.rt.jumps_done.fetch_add(jumps, Ordering::Release);
            #[cfg(test)]
            for tx in self.sync_waiters.drain(..) {
                let _ = tx.send(());
            }
            self.pump();
            self.publish();
        }
        self.shutdown();
    }

    fn wait_timeout(&self) -> Duration {
        let t = self.wait_timeout_inner();
        if self.state == EngineState::Loading && self.awaiting_prime && self.output.is_some() {
            // Report Loading -> Playing/Paused promptly.
            t.min(Duration::from_millis(5))
        } else {
            t
        }
    }

    fn wait_timeout_inner(&self) -> Duration {
        let t = self.wait_timeout_base();
        if self.opening.is_some() {
            // Poll the background open often enough to splice its result in time.
            return t.min(OPEN_POLL);
        }
        let idle_paused = self.paused
            && self.state == EngineState::Paused
            && !self.awaiting_prime
            // Zero: the ring still has room to fill; keep the normal cadence until it is full.
            && !t.is_zero()
            && self.output.as_ref().is_some_and(|o| !o.feeder.has_pending());
        if idle_paused {
            // Nothing to do until a command arrives (cmd_rx wakes the loop at once); device
            // probes keep their schedule, and errors/late events are handled within the cap.
            return self
                .watch
                .until_due(Instant::now())
                .unwrap_or(IDLE_PAUSE_WAIT)
                .clamp(OPEN_POLL, IDLE_PAUSE_WAIT);
        }
        t
    }

    fn wait_timeout_base(&self) -> Duration {
        if self.closed_idle && self.output.is_none() {
            // Closed on purpose: no device probes until play/load/seek reopens it.
            return IDLE_PAUSE_WAIT;
        }
        let Some(out) = self.output.as_ref() else {
            // Nothing to pump: sleep until the next device probe (or a command), but wake at
            // least once a second.
            return self
                .watch
                .until_due(Instant::now())
                .unwrap_or(Duration::from_secs(1))
                .clamp(Duration::from_millis(1), Duration::from_secs(1));
        };
        let rate = out.feeder.rate().max(1) as u64;
        let ch = out.feeder.channels().max(1) as u64;
        if self.dec.is_some() {
            let refill_at = out.feeder.capacity() / 8;
            let free = out.feeder.free();
            if !out.feeder.has_pending() && free >= refill_at {
                return Duration::ZERO;
            }
            let missing = (refill_at.saturating_sub(free)) as u64 / ch;
            let ms = missing * 1000 / rate;
            return Duration::from_millis(ms.clamp(2, 50));
        }
        if !self.entries.is_empty() {
            return Duration::from_millis(20);
        }
        Duration::from_millis(250)
    }

    fn emit(&self, ev: EngineEvent) {
        self.events.send(ev);
    }

    fn set_state(&mut self, s: EngineState) {
        if self.state != s {
            self.state = s;
            self.emit(EngineEvent::StateChanged { state: s });
        }
    }

    fn rt_cmd(&mut self, c: RtCommand) {
        // A stream paused by the idle policy does not drain its command queue: a burst of
        // commands (e.g. a dragged EQ slider while paused) would overflow it and force a
        // needless output rebuild. Run it again; the idle timer pauses it again later.
        // (Never reopened inline: callers such as `splice` are mid-update.)
        if self.suspended && !self.restart_suspended_stream() {
            self.needs_rebuild = true;
        }
        if let Some(out) = self.output.as_mut() {
            if !out.feeder.command(c) {
                tracing::warn!("renderer command queue full; rebuilding output");
                self.needs_rebuild = true;
            }
        }
    }

    /// Pushes a marker; an overflow (renderer not running) schedules a rebuild.
    fn rt_marker(&mut self, m: Marker) {
        if let Some(out) = self.output.as_mut() {
            if !out.feeder.marker(m) {
                tracing::warn!("renderer marker queue full; rebuilding output");
                self.needs_rebuild = true;
            }
        }
    }

    fn handle(&mut self, cmd: Command) -> bool {
        match cmd {
            Command::Load {
                path,
                start_ms,
                autoplay,
            } => {
                self.expedite_device_retry();
                self.load(path, start_ms.min(MAX_POSITION_MS), autoplay)
            }
            Command::SetNext(p) => {
                self.set_next(p);
                self.release_hold_if_unused();
            }
            Command::TakeBackNext => {
                self.take_back_next();
                self.release_hold_if_unused();
            }
            Command::Play => {
                self.expedite_device_retry();
                self.play()
            }
            Command::Pause => self.pause(),
            Command::Stop => self.stop(),
            Command::Seek(ms) => self.seek(ms.min(MAX_POSITION_MS)),
            Command::SetEq(eq) => {
                self.eq = eq;
                self.send_dsp(DspPart::Eqs);
            }
            Command::SetNormalization(n) => self.set_normalization(n),
            Command::SetLoudnessHint(path, hint) => self.set_loudness_hint(path, hint),
            Command::SetParametricEq(eq) => {
                self.peq = eq;
                self.send_dsp(DspPart::Eqs);
            }
            Command::SetEqChain {
                eq,
                peq,
                trim_db,
                auto_headroom,
            } => {
                self.eq = eq;
                self.peq = peq;
                self.trim_db = trim_db;
                self.auto_headroom = auto_headroom.unwrap_or(self.auto_headroom);
                self.send_dsp(DspPart::Eqs);
            }
            Command::SetCrossfeed(c) => {
                self.xfeed = c;
                self.send_dsp(DspPart::Crossfeed);
            }
            Command::SetChannelTools(t) => {
                self.channel_tools = t.sanitized();
                self.send_dsp(DspPart::ChannelTools);
            }
            Command::SetLowVolume(c) => {
                self.low_volume = c;
                self.send_dsp(DspPart::LowVolume);
            }
            Command::SetAutoHeadroom(on) => {
                self.auto_headroom = on;
                self.send_dsp(DspPart::Eqs);
            }
            Command::SetDevice(name) => {
                self.device_pref = name;
                // An explicit user choice: try right away and restart the retry backoff.
                self.watch.expedite(Instant::now());
                self.reopen_output(true);
            }
            Command::SetExclusive(on) => self.set_exclusive(on),
            Command::SetMatchDeviceRate(on) => self.set_match_device_rate(on),
            Command::SetRaiseDeviceBitDepth(on) => self.set_raise_device_bit_depth(on),
            Command::SetBypassSystemEffects(on) => self.set_bypass_system_effects(on),
            Command::SetDither(mode) => {
                self.dither.set_mode(mode);
                if let Some(out) = self.output.as_mut() {
                    out.info.dither = self.dither.armed(output::dither_bits(&out.info));
                }
            }
            Command::SetSpeed(speed) => self.set_speed(speed),
            Command::SetCrossfade(ms) => {
                self.crossfade_ms = ms;
                self.release_hold_if_unused();
            }
            Command::Shutdown => return false,
            #[cfg(test)]
            Command::Sync(tx) => self.sync_waiters.push(tx),
        }
        true
    }

    // ----- transport -------------------------------------------------------------------

    fn load(&mut self, path: PathBuf, start_ms: u64, autoplay: bool) {
        self.resume_suspended_stream();
        let src = match open_track(&path) {
            Ok(s) => s,
            Err(e) => {
                self.emit(EngineEvent::Error {
                    path: Some(path.clone()),
                    message: format!("{e:#}"),
                });
                self.stop();
                self.last = Some(Entry {
                    seq: 0,
                    gen: 0,
                    path,
                    duration_ms: None,
                    base_ms: 0,
                    meta: TrackMeta::default(),
                    gain: TrackGain::UNITY,
                    speed: 1.0,
                });
                return;
            }
        };
        self.seq += 1;
        let meta = *src.meta();
        let entry = Entry {
            seq: self.seq,
            gen: self.gen,
            gain: self.track_gain(&path, &meta),
            path: path.clone(),
            duration_ms: src.info().duration_ms,
            base_ms: start_ms,
            meta,
            speed: self.speed,
        };
        self.entries.clear();
        self.entries.push_back(entry.clone());
        self.last = Some(entry.clone());
        self.next_path = None;
        self.next_src = None;
        self.opening = None;
        self.dec = None;
        self.end_index = None;
        self.rate_switch_next = None;
        self.paused = !autoplay;
        self.emit(EngineEvent::TrackStarted {
            path,
            duration_ms: entry.duration_ms,
        });
        self.set_state(EngineState::Loading);
        // A new track: match the device rate again even if it was changed by hand.
        self.user_rate_override = false;
        self.note_source_depth(src.meta());
        self.prepare_output_for(src.info().sample_rate, src.info().channels);
        if self.closed_idle {
            // Closed while idle: open now, at this track's rate (`rate_hint`).
            self.open_output();
        }
        self.restart_front(Some(src));
    }

    /// (Re)starts the front entry at its `base_ms`: flush, seek, new segment marker.
    fn restart_front(&mut self, src: Option<TrackSource>) {
        // The front track restarts: a successor waiting for a rate switch goes back to being
        // the queued next track (its splice/switch is decided again at the next EOF).
        if let Some(next) = self.rate_switch_next.take() {
            if self.next_path.is_none() && self.next_src.is_none() {
                self.next_path = Some(next.path().to_path_buf());
                self.next_src = Some(next);
            }
        }
        if self.output.is_none() {
            // Resumed when a device becomes available.
            return;
        }
        let Some(mut front) = self.entries.front().cloned() else {
            return;
        };
        // A new segment primes from here: the idle timer starts over once it is idle again.
        self.idle_since = None;
        // A reused source (seek within the playing track) sits wherever decoding got to, so it
        // must be repositioned even for 0. Restarting from the beginning uses a source that was
        // just opened and never decoded (load), or reopens the file: exactly the state of a
        // first play (including encoder-delay trimming).
        let mut src = match src {
            Some(s) if front.base_ms > 0 || s.is_pristine() => s,
            _ => match open_track(&front.path) {
                Ok(s) => s,
                Err(e) => {
                    self.emit(EngineEvent::Error {
                        path: Some(front.path.clone()),
                        message: format!("{e:#}"),
                    });
                    self.stop();
                    return;
                }
            },
        };
        if front.base_ms > 0 {
            if let Err(e) = src.seek_ms(front.base_ms) {
                // The source position is now undefined (and the file could not be reopened):
                // playing on would put audio and position out of sync.
                self.emit(EngineEvent::Error {
                    path: Some(front.path.clone()),
                    message: format!("seek failed: {e:#}"),
                });
                self.stop();
                return;
            }
        }
        self.gen += 1;
        let gen = self.gen;
        let paused = self.paused;
        let out = self.output.as_mut().expect("output");
        let params = track_params(&front, &out.info);
        let ok = out.feeder.flush(gen)
            && out.feeder.command(RtCommand::SetPaused(paused))
            && out.feeder.command(params);
        let at = out.feeder.logical_written();
        let rate = out.feeder.rate() as u64;
        // Round up so that the reported position (frames -> ms, rounded down) never shows
        // less than the requested target.
        let base_frames = (front.base_ms * rate).div_ceil(1000);
        let ok = ok
            && out.feeder.marker(Marker::TrackStart {
                gen,
                at,
                seq: front.seq,
                base_frames,
            });
        if !ok {
            tracing::warn!("renderer queues full while restarting; rebuilding output");
            self.needs_rebuild = true;
        }
        front.gen = gen;
        self.awaiting_prime = true;
        self.entries.clear();
        self.entries.push_back(front.clone());
        self.dec = Some(Decoding {
            src,
            conv: None,
            seq: front.seq,
            origin: at,
            hold: Hold::default(),
            mix_in: None,
        });
        self.end_index = None;
    }

    fn set_next(&mut self, path: Option<PathBuf>) {
        if let Some(pending) = self.rate_switch_next.as_ref() {
            // Already committed to start after the current track (exclusive rate switch).
            if path.as_deref() == Some(pending.path()) {
                return;
            }
            self.rate_switch_next = None;
        }
        if path.is_some()
            && path == self.next_path
            && (self.next_src.is_some()
                || self
                    .opening
                    .as_ref()
                    .is_some_and(|o| Some(&o.path) == path.as_ref()))
        {
            return;
        }
        // The successor was already spliced into the ring (the current track hit EOF) but is
        // not reported as current yet: queueing it again would play it twice.
        if path.is_some()
            && self.entries.len() > 1
            && self.entries.back().map(|e| &e.path) == path.as_ref()
        {
            self.next_src = None;
            self.next_path = None;
            self.opening = None;
            self.splice_revoked = false;
            return;
        }
        self.splice_revoked = self.entries.len() > 1;
        self.next_src = None;
        self.opening = None;
        self.next_path = path;
        let Some(path) = self.next_path.clone() else {
            return;
        };
        // Preopen (in the background) to surface errors early and make the splice instant.
        self.start_open(path);
    }

    /// Clears the successor even if it is already in the ring: the audible track then starts
    /// again at its position, without it.
    fn take_back_next(&mut self) {
        // The boundary may have been crossed a moment ago.
        self.track_progress();
        self.set_next(None);
        if self.entries.len() > 1 {
            if let Some(ms) = self.front_position_ms() {
                let end = self.entries[0].duration_ms.unwrap_or(u64::MAX);
                self.seek(ms.min(end));
            }
        }
    }

    /// The front track starts again: takes everything spliced behind it off the queue. The
    /// successor is queued again, unless the caller has asked for another one (or none) since.
    fn drop_spliced(&mut self) {
        if self.entries.len() > 1 && !self.splice_revoked {
            self.requeue_next(self.entries[1].path.clone());
        }
        self.splice_revoked = false;
        self.entries.truncate(1);
    }

    /// Opens `path` (the queued successor) on a detached `lrc-open` thread; the result is
    /// picked up by `poll_open` (housekeeping) or waited for in `take_next_source`. The thread
    /// is never joined: a hung network open must not block anything (dropping `opening`
    /// cancels it; its late result is discarded).
    fn start_open(&mut self, path: PathBuf) {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let p = path.clone();
        let spawned = std::thread::Builder::new()
            .name("lrc-open".into())
            .spawn(move || {
                let _ = tx.send(open_track(&p));
            });
        match spawned {
            Ok(_) => self.opening = Some(PendingOpen { path, rx }),
            Err(e) => {
                // `next_path` stays queued: `take_next_source` opens it synchronously at EOF.
                tracing::warn!("cannot spawn the track opener ({e}); opening at EOF");
                self.opening = None;
            }
        }
    }

    /// Queues `path` again as the successor (its spliced decode was discarded) and starts
    /// opening it.
    fn requeue_next(&mut self, path: PathBuf) {
        self.next_src = None;
        self.opening = None;
        self.next_path = Some(path.clone());
        self.start_open(path);
    }

    /// Housekeeping: takes a finished background open.
    fn poll_open(&mut self) {
        let Some(o) = self.opening.as_ref() else {
            return;
        };
        match o.rx.try_recv() {
            Ok(res) => {
                let o = self.opening.take().expect("opening");
                self.on_next_opened(o.path, res);
            }
            // (`open_track` is panic-guarded; should the thread die anyway, the successor is
            // opened synchronously at EOF.)
            Err(TryRecvError::Disconnected) => self.opening = None,
            Err(TryRecvError::Empty) => {}
        }
    }

    /// The background open of the successor `path` finished.
    fn on_next_opened(&mut self, path: PathBuf, res: anyhow::Result<TrackSource>) {
        if self.next_path.as_ref() != Some(&path) || self.next_src.is_some() {
            // Superseded (set_next/load/stop/seek changed the queue meanwhile).
            return;
        }
        match res {
            Ok(src) => self.next_src = Some(src),
            Err(e) => {
                self.emit(EngineEvent::Error {
                    path: Some(path),
                    message: format!("{e:#}"),
                });
                self.next_path = None;
                return;
            }
        }
        // The current track already hit EOF (End marker queued) but is still playing: splice
        // the next track right at the End index.
        if self.dec.is_none() && self.state != EngineState::Stopped && !self.entries.is_empty() {
            if let (Some(at), Some(_)) = (self.end_index, self.output.as_ref()) {
                let src = self.next_src.take().expect("next src");
                self.next_path = None;
                if self.needs_rate_switch(&src) {
                    self.rate_switch_next = Some(src);
                } else {
                    self.splice(src, at, None, at);
                    self.end_index = None;
                }
            }
        }
    }

    /// How long `take_next_source` may wait for a successor still being opened: what the ring
    /// holds beyond the prebuffer, less a 100 ms margin, at most `OPEN_WAIT_MAX`.
    #[cfg_attr(test, allow(dead_code))]
    fn open_wait_budget(&self) -> Duration {
        let Some(out) = self.output.as_ref() else {
            return Duration::ZERO;
        };
        let ch = out.feeder.channels().max(1) as u64;
        let rate = out.feeder.rate().max(1) as u64;
        let queued = out.feeder.capacity().saturating_sub(out.feeder.free()) as u64;
        let fill_ms = queued / ch * 1000 / rate;
        open_wait_budget(fill_ms, self.cfg.prebuffer_ms as u64)
    }

    fn take_next_source(&mut self) -> Option<TrackSource> {
        if let Some(src) = self.next_src.take() {
            self.next_path = None;
            self.opening = None;
            return Some(src);
        }
        if let Some(o) = self.opening.as_ref() {
            // Tests wait for the opener (deterministic splices); a real output waits only as
            // long as the ring can cover, then the successor is spliced late at the End index
            // (`on_next_opened`) when the open completes.
            #[cfg(test)]
            let got = o.rx.recv().map_err(|_| RecvTimeoutError::Disconnected);
            #[cfg(not(test))]
            let got = o.rx.recv_timeout(self.open_wait_budget());
            match got {
                Ok(res) => {
                    self.opening = None;
                    let path = self.next_path.take()?;
                    return match res {
                        Ok(src) => Some(src),
                        Err(e) => {
                            self.emit(EngineEvent::Error {
                                path: Some(path),
                                message: format!("{e:#}"),
                            });
                            None
                        }
                    };
                }
                Err(RecvTimeoutError::Timeout) => {
                    tracing::debug!("next track still opening at EOF; splicing it late");
                    return None;
                }
                Err(RecvTimeoutError::Disconnected) => self.opening = None,
            }
        }
        let path = self.next_path.take()?;
        match open_track(&path) {
            Ok(s) => Some(s),
            Err(e) => {
                self.emit(EngineEvent::Error {
                    path: Some(path),
                    message: format!("{e:#}"),
                });
                None
            }
        }
    }

    /// Appends `src` as a new entry starting at ring index `at`.
    fn splice(&mut self, src: TrackSource, at: u64, conv: Option<Converter>, origin: u64) {
        self.seq += 1;
        let seq = self.seq;
        let gen = self.gen;
        let meta = *src.meta();
        let entry = Entry {
            seq,
            gen,
            path: src.path().to_path_buf(),
            duration_ms: src.info().duration_ms,
            base_ms: 0,
            gain: self.track_gain(src.path(), &meta),
            meta,
            speed: self.speed,
        };
        // The gain must reach the renderer before the marker that starts the track.
        if let Some(params) = self.output.as_ref().map(|o| track_params(&entry, &o.info)) {
            self.rt_cmd(params);
        }
        self.rt_marker(Marker::TrackStart {
            gen,
            at,
            seq,
            base_frames: 0,
        });
        self.splice_revoked = false;
        self.entries.push_back(entry);
        self.dec = Some(Decoding {
            src,
            conv,
            seq,
            origin,
            hold: Hold::default(),
            mix_in: None,
        });
    }

    fn play(&mut self) {
        match self.state {
            EngineState::Paused => {
                self.wake_output();
                self.paused = false;
                self.rt_cmd(RtCommand::SetPaused(false));
                self.set_state(EngineState::Playing);
            }
            EngineState::Loading => {
                self.wake_output();
                self.paused = false;
                self.rt_cmd(RtCommand::SetPaused(false));
            }
            EngineState::Stopped => {
                if let Some(last) = self.last.clone() {
                    self.load(last.path, 0, true);
                }
            }
            EngineState::Playing => {}
        }
    }

    fn pause(&mut self) {
        match self.state {
            EngineState::Playing => {
                self.paused = true;
                self.rt_cmd(RtCommand::SetPaused(true));
                self.set_state(EngineState::Paused);
            }
            EngineState::Loading => {
                self.paused = true;
                self.rt_cmd(RtCommand::SetPaused(true));
            }
            _ => {}
        }
    }

    fn stop(&mut self) {
        self.gen += 1;
        let gen = self.gen;
        if let Some(out) = self.output.as_mut() {
            if !out.feeder.flush(gen) {
                self.needs_rebuild = true;
            }
        }
        if let Some(front) = self.entries.front() {
            let mut e = front.clone();
            e.base_ms = 0;
            self.last = Some(e);
        }
        self.entries.clear();
        self.dec = None;
        self.next_path = None;
        self.next_src = None;
        self.opening = None;
        self.end_index = None;
        self.rate_switch_next = None;
        self.set_state(EngineState::Stopped);
    }

    fn seek(&mut self, ms: u64) {
        if self.entries.is_empty() {
            if let Some(last) = self.last.clone() {
                self.load(last.path, ms, false);
            }
            return;
        }
        self.wake_output();
        let front_seq = self.entries[0].seq;
        let src = match self.dec.take() {
            Some(d) if d.seq == front_seq => Some(d.src),
            _ => None,
        };
        // (We may already have been decoding the gapless successor.)
        self.drop_spliced();
        self.entries[0].base_ms = ms;
        self.entries[0].speed = self.speed;
        self.restart_front(src);
    }

    /// Track position of the audible front entry right now (its segment start when it is
    /// not audible yet).
    fn front_position_ms(&self) -> Option<u64> {
        let front = self.entries.front()?;
        let clock = self.rt.clock.read();
        Some(if self.output.is_some() && clock.track_seq == front.seq && clock.gen >= front.gen {
            media_ms(front.base_ms, clock.audible_ms(self.rt.now_ns()), front.speed)
        } else {
            front.base_ms
        })
    }

    /// New playback speed: the playing track continues from where it is (a new segment, like
    /// a seek); a queued successor follows at the new speed.
    fn set_speed(&mut self, speed: f32) {
        if speed == self.speed || !speed.is_finite() {
            return;
        }
        self.speed = speed;
        if self.state == EngineState::Stopped {
            if let Some(last) = self.last.as_mut() {
                last.speed = speed;
            }
            return;
        }
        if let Some(ms) = self.front_position_ms() {
            let ms = self.entries.front().and_then(|e| e.duration_ms).map_or(ms, |d| ms.min(d));
            self.seek(ms);
        }
    }

    // ----- decoding ----------------------------------------------------------------------

    fn pump(&mut self) {
        let deadline = Instant::now() + MAX_PUMP_SLICE;
        let mut steps = 0u32;
        loop {
            let Some(out) = self.output.as_mut() else {
                return;
            };
            if !out.feeder.drain_pending() || self.dec.is_none() {
                return;
            }
            if out.feeder.free() < out.feeder.capacity() / 16 {
                return;
            }
            // Always make some progress, even when commands keep arriving (e.g. a dragged EQ
            // slider): otherwise a steady command stream could starve the ring.
            if steps > 0 && (!self.cmd_rx.is_empty() || Instant::now() > deadline) {
                return;
            }
            steps += 1;
            self.decode_step();
        }
    }

    fn decode_step(&mut self) {
        let (Some(dec), Some(out)) = (self.dec.as_mut(), self.output.as_mut()) else {
            return;
        };
        let result = dec.src.decode_next();
        let fmt = match result {
            Ok(Some(fmt)) => at_speed(fmt, self.speed),
            Ok(None) => {
                self.on_eof();
                return;
            }
            Err(e) => {
                let path = dec.src.path().to_path_buf();
                self.emit(EngineEvent::Error {
                    path: Some(path),
                    message: format!("{e:#}"),
                });
                self.on_eof();
                return;
            }
        };
        let keep = if self.crossfade_ms > 0 && (self.next_path.is_some() || self.next_src.is_some()) {
            hold_samples(self.crossfade_ms, out.feeder.rate(), out.feeder.channels())
        } else {
            0
        };
        self.scratch.clear();
        if !dec.conv.as_ref().is_some_and(|c| c.accepts(&fmt)) {
            if let Some(c) = dec.conv.as_mut() {
                let _ = c.flush(&mut self.scratch);
                feed(dec, &mut out.feeder, &mut self.scratch, keep);
                self.scratch.clear();
            }
            match Converter::new(
                fmt,
                out.feeder.rate(),
                out.feeder.channels(),
                self.cfg.resampler,
            ) {
                Ok(c) => {
                    dec.conv = Some(c);
                    dec.origin = out.feeder.logical_written();
                }
                Err(e) => {
                    let path = dec.src.path().to_path_buf();
                    self.emit(EngineEvent::Error {
                        path: Some(path),
                        message: format!("{e:#}"),
                    });
                    self.on_eof();
                    return;
                }
            }
        }
        let conv = dec.conv.as_mut().expect("converter");
        if let Err(e) = conv.process(dec.src.block(), &mut self.scratch) {
            tracing::warn!("conversion failed: {e:#}");
        }
        feed(dec, &mut out.feeder, &mut self.scratch, keep);
    }

    /// Writes held-back output to the ring once no crossfade will use it (successor cleared,
    /// crossfade turned off).
    fn release_hold_if_unused(&mut self) {
        let queued = self.next_path.is_some() || self.next_src.is_some();
        if self.crossfade_ms > 0 && queued {
            return;
        }
        if let (Some(dec), Some(out)) = (self.dec.as_mut(), self.output.as_mut()) {
            dec.hold.release(&mut out.feeder, 0);
        }
    }

    fn on_eof(&mut self) {
        let Some(mut dec) = self.dec.take() else {
            return;
        };
        let Some(out) = self.output.as_mut() else {
            return;
        };
        // This track ended inside its own fade-in: the previous tail plays out over silence.
        if let Some(mut m) = dec.mix_in.take() {
            let mut rest = m.finish();
            dec.hold.feed(&mut out.feeder, &rest, usize::MAX);
            rest.clear();
        }
        let next = match self.take_next_source() {
            // Exclusive output at another rate: end this track; the switch happens once it
            // has played out (see `track_progress`).
            Some(src) if self.needs_rate_switch(&src) => {
                self.rate_switch_next = Some(src);
                None
            }
            other => other,
        };
        self.scratch.clear();
        let out = self.output.as_mut().expect("output");
        let next = match next {
            Some(src) if self.crossfade_ms > 0 && !dec.hold.is_empty() => {
                // Crossfade: the held tail (plus the converter's last output) fades out under
                // the successor's start, which is spliced where the ring stops.
                if let Some(c) = dec.conv.as_mut() {
                    let _ = c.flush(&mut self.scratch);
                    dec.hold.feed(&mut out.feeder, &self.scratch, usize::MAX);
                    self.scratch.clear();
                }
                let keep = hold_samples(self.crossfade_ms, out.feeder.rate(), out.feeder.channels());
                dec.hold.release(&mut out.feeder, keep);
                let channels = out.feeder.channels();
                let tail = dec.hold.take();
                let at = out.feeder.logical_written();
                let gain_out = self.entries.back().map_or(1.0, |e| e.gain.linear);
                self.splice(src, at, None, at);
                let gain_in = self.entries.back().map_or(1.0, |e| e.gain.linear);
                if let Some(d) = self.dec.as_mut() {
                    d.mix_in = MixIn::new(tail, channels, gain_out / gain_in);
                }
                return;
            }
            other => {
                dec.hold.release(&mut out.feeder, 0);
                other
            }
        };
        match next {
            Some(src) => {
                let compatible = dec.conv.as_ref().is_some_and(|c| {
                    let f = c.source_format();
                    let i = src.info();
                    i.sample_rate.map(|r| at_speed(SourceFormat { rate: r, ..f }, self.speed).rate) == Some(f.rate)
                        && i.channels.map(|n| n as usize) == Some(f.channels)
                });
                let out = self.output.as_mut().expect("output");
                if compatible {
                    // Keep the converter running: seamless join even through the resampler.
                    let c = dec.conv.take().expect("converter");
                    let ch = out.feeder.channels() as u64;
                    let at = dec.origin + c.out_frames_for(c.total_in()) * ch;
                    let origin = dec.origin;
                    self.splice(src, at, Some(c), origin);
                } else {
                    if let Some(c) = dec.conv.as_mut() {
                        let _ = c.flush(&mut self.scratch);
                        out.feeder.push(&self.scratch);
                    }
                    let at = out.feeder.logical_written();
                    self.splice(src, at, None, at);
                }
            }
            None => {
                let out = self.output.as_mut().expect("output");
                if let Some(c) = dec.conv.as_mut() {
                    let _ = c.flush(&mut self.scratch);
                    out.feeder.push(&self.scratch);
                }
                let at = out.feeder.logical_written();
                let gen = self.gen;
                self.rt_marker(Marker::End { gen, at });
                self.end_index = Some(at);
            }
        }
    }

    // ----- housekeeping --------------------------------------------------------------------

    fn housekeeping(&mut self) {
        if std::mem::take(&mut self.needs_rebuild) && self.output.is_some() {
            self.reopen_output(false);
        }
        self.poll_open();
        let mut err = None;
        while let Ok(e) = self.err_rx.try_recv() {
            err = Some(e);
        }
        if self.closed_idle && self.output.is_none() {
            // A late error of the stream closed for idleness: nothing to reopen until
            // play/load/seek wants the device again.
            err = None;
        }
        if let Some(e) = err {
            self.emit(EngineEvent::Error {
                path: None,
                message: format!("audio device error: {e}"),
            });
            self.note_stream_failure(&e);
            self.reopen_output(false);
        }

        let now = Instant::now();
        // Stall watchdog: a stream that stopped calling back while it should be playing.
        if !matches!(
            self.output.as_ref().map(|o| &o.backend),
            None | Some(Backend::Manual)
        ) && !self.paused
            && matches!(self.state, EngineState::Playing | EngineState::Loading)
        {
            let cb = self.rt.callbacks.load(Ordering::Relaxed);
            if cb != self.last_callbacks.0 {
                self.last_callbacks = (cb, now);
            } else if now.duration_since(self.last_callbacks.1) > STALL_TIMEOUT {
                self.emit(EngineEvent::Error {
                    path: None,
                    message: "audio device stopped responding; reopening".into(),
                });
                self.note_stream_failure("the device stopped responding");
                self.reopen_output(false);
                self.last_callbacks = (self.rt.callbacks.load(Ordering::Relaxed), Instant::now());
            }
        } else {
            self.last_callbacks = (self.rt.callbacks.load(Ordering::Relaxed), now);
        }

        if self.cfg.output == OutputMode::Cpal && !self.closed_idle && self.watch.is_due(now) {
            match self.output.as_ref() {
                None => {
                    // Backed-off retry; open_output() reschedules the next one on failure.
                    if self.open_output() && !self.entries.is_empty() {
                        self.restart_front(None);
                    }
                }
                Some(out) => {
                    let name = out.info.name.clone();
                    let policy = self.present_policy(&out.info);
                    // Reopening below reschedules again through open_output().
                    self.watch.rearm(now, policy);
                    // Fell back to the default because the preferred device was missing:
                    // switch back once it reappears.
                    let pref_back = policy.preferred_missing
                        && self
                            .device_pref
                            .as_deref()
                            .is_some_and(output::output_device_exists);
                    let default_changed =
                        if !pref_back && policy.follow_default && policy.cheap_probes {
                            output::default_output_device_name().filter(|c| *c != name)
                        } else {
                            None
                        };
                    if pref_back {
                        tracing::info!("preferred output device {:?} is back", self.device_pref);
                        self.reopen_output(true);
                    } else if let Some(current) = default_changed {
                        tracing::info!("default output device changed to {current:?}");
                        self.reopen_output(true);
                    } else {
                        #[cfg(target_os = "macos")]
                        self.check_external_rate_change();
                    }
                }
            }
        }

        self.track_progress();
        self.apply_idle_policy(now);
    }

    /// The transport is idle (paused or stopped): after a while the output stream is paused
    /// (cpal: no more IO callbacks, the system may sleep) or closed (WASAPI exclusive: the DAC
    /// is released for other apps). `wake_output` undoes it on play/load/seek.
    fn apply_idle_policy(&mut self, now: Instant) {
        let idle = match self.state {
            EngineState::Stopped => Some(EngineState::Stopped),
            EngineState::Paused if self.entries.is_empty() => Some(EngineState::Stopped),
            EngineState::Paused => Some(EngineState::Paused),
            EngineState::Playing | EngineState::Loading => None,
        };
        let Some(idle_state) = idle else {
            self.idle_since = None;
            return;
        };
        let since = *self.idle_since.get_or_insert(now);
        // A fresh segment must reach the renderer first (priming needs IO callbacks).
        if self.suspended
            || self.closed_idle
            || (self.awaiting_prime && idle_state == EngineState::Paused)
        {
            return;
        }
        let Some(kind) = self.backend_kind() else {
            return;
        };
        #[allow(unused_mut)]
        let mut idle_for = now.saturating_duration_since(since);
        #[cfg(test)]
        {
            let scale = test_hooks::with_engine(&self.rt, |h| h.idle_time_scale).max(1);
            idle_for *= scale;
        }
        // A stopped output still plays out its tail (the last track's end or the stop's
        // fade-out) through the presentation latency (AirPlay ~2 s): not before that.
        let stopped_tail = self.drain_wait_tail().unwrap_or_default() + IDLE_TAIL_MARGIN;
        match idle_action(idle_state, kind, idle_for, stopped_tail) {
            IdleAction::None => {}
            IdleAction::PauseStream => {
                let paused = match self.output.as_ref().map(|o| &o.backend) {
                    Some(Backend::Cpal(stream)) => stream.pause().map_err(|e| e.to_string()),
                    _ => Ok(()),
                };
                match paused {
                    Ok(()) => {
                        tracing::debug!("output idle for {idle_for:?}: stream paused");
                        self.suspended = true;
                    }
                    Err(e) => {
                        // Some backends (ALSA plugs) cannot pause: keep the stream running and
                        // try again after another idle period.
                        tracing::debug!("pausing the idle output failed: {e}");
                        self.idle_since = Some(now);
                    }
                }
            }
            IdleAction::CloseOutput => self.close_output_idle(),
        }
    }

    /// What `idle_action` is decided for (the current output's backend).
    fn backend_kind(&self) -> Option<BackendKind> {
        let kind = match &self.output.as_ref()?.backend {
            Backend::Cpal(_) => BackendKind::Cpal,
            #[cfg(windows)]
            Backend::Wasapi(_) => BackendKind::Wasapi,
            #[cfg(windows)]
            Backend::WasapiShared(_) => BackendKind::WasapiShared,
            Backend::Manual => BackendKind::Manual,
        };
        #[cfg(test)]
        if let Some(k) = test_hooks::with_engine(&self.rt, |h| h.idle_backend) {
            return Some(k);
        }
        Some(kind)
    }

    /// Closes the output of an idle transport (see `apply_idle_policy`); the audible track
    /// stays queued at its audible position and resumes from there on wake.
    fn close_output_idle(&mut self) {
        tracing::info!("output idle: closing the device until playback resumes");
        let info = self.output.as_ref().map(|o| o.info.clone());
        let src = self.release_output();
        // Keep the front track's decoder: the reopen seeks it instead of reopening the file.
        if let (Some(src), Some(front)) = (src, self.entries.front()) {
            self.dec = Some(Decoding {
                src,
                conv: None,
                seq: front.seq,
                origin: 0,
                hold: Hold::default(),
                mix_in: None,
            });
        }
        self.closed_idle = true;
        self.closed_info = info;
    }

    /// Undoes an idle suspend/close before the transport plays or moves again.
    fn wake_output(&mut self) {
        self.idle_since = None;
        self.resume_suspended_stream();
        if self.closed_idle {
            // Reopens and restarts the front track at the position it was closed at.
            self.reopen_output(false);
            self.last_callbacks = (self.rt.callbacks.load(Ordering::Relaxed), Instant::now());
        }
    }

    /// Restarts a stream paused by the idle policy (reopens the output if that fails).
    fn resume_suspended_stream(&mut self) {
        if !self.restart_suspended_stream() {
            self.reopen_output(false);
        }
    }

    /// `resume_suspended_stream` without the reopen: `false` when the stream would not run
    /// again (the caller reopens the output, now or through `needs_rebuild`).
    fn restart_suspended_stream(&mut self) -> bool {
        self.idle_since = None;
        if !std::mem::take(&mut self.suspended) {
            return true;
        }
        let resumed = match self.output.as_ref().map(|o| &o.backend) {
            Some(Backend::Cpal(stream)) => stream.play().map_err(|e| e.to_string()),
            _ => Ok(()),
        };
        // The stall watchdog must not count the suspended time as a stall.
        self.last_callbacks = (self.rt.callbacks.load(Ordering::Relaxed), Instant::now());
        match resumed {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("resuming the idle output failed ({e}); reopening it");
                false
            }
        }
    }

    fn track_progress(&mut self) {
        self.front_was_heard();
        let clock = self.rt.clock.read();
        if clock.gen == self.gen && self.entries.iter().any(|e| e.seq == clock.track_seq) {
            while self.entries.len() > 1 && self.entries[0].seq != clock.track_seq {
                self.entries.pop_front();
                let e = &self.entries[0];
                let ev = EngineEvent::AdvancedToNext {
                    path: e.path.clone(),
                    duration_ms: e.duration_ms,
                };
                self.last = Some(e.clone());
                self.emit(ev);
            }
        }
        if self.awaiting_prime && self.rt.primed_gen.load(Ordering::Acquire) == self.gen {
            self.awaiting_prime = false;
        }
        if self.state == EngineState::Loading
            && !self.awaiting_prime
            && self.output.is_some()
            && !self.entries.is_empty()
        {
            let s = if self.paused {
                EngineState::Paused
            } else {
                EngineState::Playing
            };
            self.set_state(s);
        }
        if let Some(end) = self.end_index {
            let at = self.rt.ended_at.load(Ordering::Acquire);
            let gen = self.rt.ended_gen.load(Ordering::Relaxed);
            if at == end + 1 && gen == self.gen {
                self.end_index = None;
                if let Some(src) = self.rate_switch_next.take() {
                    self.advance_with_reopen(src);
                    return;
                }
                if let Some(e) = self.entries.back().cloned() {
                    let mut last = e.clone();
                    last.base_ms = 0;
                    self.last = Some(last);
                    self.emit(EngineEvent::TrackFinished { path: e.path });
                }
                self.entries.clear();
                self.dec = None;
                self.set_state(EngineState::Stopped);
            }
        }
    }

    // ----- output management -------------------------------------------------------------

    /// What an open cpal output must be checked for periodically (see `device_watch`).
    fn present_policy(&self, info: &DeviceInfo) -> PresentPolicy {
        PresentPolicy {
            follow_default: info.follows_default,
            preferred_missing: self.device_pref.as_ref().is_some_and(|p| *p != info.name),
            cheap_probes: !output::ALSA_HOST,
            // CoreAudio: an external change of the device's nominal rate (Audio MIDI Setup)
            // makes AUHAL resample silently; it is noticed by this periodic check.
            watch_rate: cfg!(target_os = "macos"),
        }
    }

    /// The user wants audio while no device is open: retry soon instead of waiting out the
    /// backoff.
    fn expedite_device_retry(&mut self) {
        if self.output.is_none() && self.cfg.output == OutputMode::Cpal {
            self.watch.expedite(Instant::now());
        }
    }

    fn render_config(&self, rate: u32, channels: u16) -> RenderConfig {
        let r = rate as usize;
        RenderConfig {
            rate,
            channels: channels as usize,
            ring_frames: (r * self.cfg.ring_ms.max(100) as usize / 1000).max(1024),
            prebuffer_frames: r * self.cfg.prebuffer_ms as usize / 1000,
            fade_frames: (r * self.cfg.fade_ms as usize / 1000).max(1),
        }
    }

    fn open_output(&mut self) -> bool {
        // Any open means a device is wanted now: a failure falls back to the device retry.
        self.suspended = false;
        self.closed_idle = false;
        self.closed_info = None;
        let opened = match self.cfg.output.clone() {
            OutputMode::Manual {
                sample_rate,
                channels,
            } => {
                let (feeder, mut renderer) =
                    new_pair(self.render_config(sample_rate, channels), self.rt.clone());
                // Manual rendering is not paced by a device clock: count frames as played
                // the moment they are rendered.
                renderer.set_realtime_clock(false);
                if let Ok(mut slot) = self.manual_slot.lock() {
                    *slot = Some(renderer);
                }
                #[allow(unused_mut)]
                let mut info = DeviceInfo {
                    name: "manual".into(),
                    sample_rate,
                    channels,
                    sample_format: "F32".into(),
                    buffer_frames: None,
                    follows_default: false,
                    exclusive: false,
                    dither: false,
                    ..Default::default()
                };
                #[cfg(test)]
                if let Some((fmt, phys)) =
                    test_hooks::with_engine(&self.rt, |h| h.manual_format.clone())
                {
                    info.sample_format = fmt;
                    info.physical_bits = phys;
                }
                Some(Output {
                    feeder,
                    info,
                    backend: Backend::Manual,
                    rate_caps: Vec::new(),
                    device_id: None,
                    pending_rate: None,
                    phys_live: None,
                })
            }
            OutputMode::Cpal => {
                let mut feeder_slot: Option<Feeder> = None;
                let rt = self.rt.clone();
                let cfgs = (self.cfg.ring_ms, self.cfg.prebuffer_ms, self.cfg.fade_ms);
                let mut make = |rate: u32, ch: u16| {
                    let r = rate as usize;
                    let rc = RenderConfig {
                        rate,
                        channels: ch as usize,
                        ring_frames: (r * cfgs.0.max(100) as usize / 1000).max(1024),
                        prebuffer_frames: r * cfgs.1 as usize / 1000,
                        fade_frames: (r * cfgs.2 as usize / 1000).max(1),
                    };
                    let (f, renderer) = new_pair(rc, rt.clone());
                    feeder_slot = Some(f);
                    renderer
                };
                // An option was switched off: put the devices back before opening again (the
                // old stream is already gone).
                self.run_pending_restore();
                // Exclusive first when wanted; any failure falls back to the shared output.
                #[cfg_attr(not(windows), allow(unused_mut))]
                let mut exclusive: Option<(Backend, DeviceInfo)> = None;
                let now = Instant::now();
                match self
                    .excl
                    .plan(self.cfg.exclusive, output_wasapi::SUPPORTED, now)
                {
                    Plan::Shared(reason) => {
                        if let Some(reason) = reason {
                            self.report_exclusive_unavailable(reason);
                        }
                    }
                    Plan::Exclusive => {
                        #[cfg(windows)]
                        match output_wasapi::open_exclusive(
                            self.device_pref.as_deref(),
                            self.cfg.buffer_ms,
                            self.source_hint(),
                            &mut make,
                            self.err_tx.clone(),
                            &self.dither,
                        ) {
                            Ok((stream, info)) => {
                                self.excl.opened(now);
                                exclusive = Some((Backend::Wasapi(stream), info));
                            }
                            Err(reason) => {
                                tracing::warn!(
                                    "exclusive output failed, falling back to shared: {reason}"
                                );
                                if let Some(r) = self.excl.open_failed(&reason, now) {
                                    self.report_exclusive_unavailable(r);
                                }
                            }
                        }
                    }
                }
                // Not exclusive: the Raw shared stream when asked for (cpal if it fails).
                #[cfg(windows)]
                if exclusive.is_none() && self.raw_shared_wanted(now) {
                    match output_wasapi::open_shared_raw(
                        self.device_pref.as_deref(),
                        self.cfg.buffer_ms,
                        &mut make,
                        self.err_tx.clone(),
                    ) {
                        Ok((stream, info)) => {
                            self.raw_failed = None;
                            self.raw_opened_at = Some(now);
                            exclusive = Some((Backend::WasapiShared(stream), info));
                        }
                        Err(reason) => {
                            if self.raw_failed.as_deref() != Some(reason.as_str()) {
                                tracing::warn!(
                                    "WASAPI Raw shared output failed, using the cpal output: \
                                     {reason}"
                                );
                            } else {
                                tracing::debug!("WASAPI Raw shared output failed: {reason}");
                            }
                            self.raw_failed = Some(reason);
                        }
                    }
                }
                let mac = output::MacOpenOpts {
                    target_rate: self.rate_hint,
                    match_rate: self.cfg.match_device_rate && !self.user_rate_override,
                    raise_depth: self.cfg.raise_device_bit_depth,
                };
                let result = match exclusive {
                    Some((backend, info)) => Ok((backend, info, Vec::new(), None, None, None)),
                    None => output::open_cpal(
                        self.device_pref.as_deref(),
                        self.cfg.buffer_ms,
                        &mut make,
                        self.err_tx.clone(),
                        &self.dither,
                        mac,
                    )
                    .map(|o| {
                        if let Some(r) = o.restore {
                            self.note_device_changes(r);
                        }
                        (
                            Backend::Cpal(o.stream),
                            o.info,
                            o.rate_caps,
                            o.device_id,
                            o.pending_rate,
                            Some(o.phys_bits),
                        )
                    }),
                };
                match result {
                    Ok((backend, info, rate_caps, device_id, pending_rate, phys_live)) => {
                        let policy = self.present_policy(&info);
                        self.watch.opened(Instant::now(), policy);
                        // The device in use changed (SetDevice, default device, fallback):
                        // put back what we changed on the devices no longer used.
                        #[cfg(target_os = "macos")]
                        if let Some(new_id) = device_id {
                            self.restore_other_devices(
                                new_id,
                                output_coreaudio::device_uid(new_id).as_deref(),
                            );
                        }
                        Some(Output {
                            feeder: feeder_slot.expect("feeder"),
                            info,
                            backend,
                            rate_caps,
                            device_id,
                            pending_rate,
                            phys_live,
                        })
                    }
                    Err(e) => {
                        self.watch.open_failed(Instant::now());
                        tracing::debug!(
                            "opening audio output failed ({} in a row); next attempt in {:?}",
                            self.watch.failures(),
                            self.watch.until_due(Instant::now()).unwrap_or_default()
                        );
                        if !self.device_error_reported {
                            self.device_error_reported = true;
                            self.emit(EngineEvent::Error {
                                path: None,
                                message: format!("cannot open audio output: {e:#}"),
                            });
                            self.emit(EngineEvent::DeviceChanged { device: None });
                        }
                        None
                    }
                }
            }
        };
        let Some(mut out) = opened else {
            return false;
        };
        self.device_error_reported = false;
        while self.err_rx.try_recv().is_ok() {}
        for c in self.dsp_commands(DspPart::All, out.feeder.rate(), out.feeder.channels()) {
            out.feeder.command(c);
        }
        out.feeder.command(RtCommand::SetPaused(self.paused));
        let info = out.info.clone();
        self.output = Some(out);
        self.emit(EngineEvent::DeviceChanged { device: Some(info) });
        true
    }

    /// Rebuilds the output (device change/error) and resumes the audible track where it was.
    /// `graceful`: the old device still works, so fade out before tearing it down.
    /// Time for a fade-out sent now to have left the device (fade + device buffer + margin +
    /// at most `DRAIN_LATENCY_CAP` of the presentation latency); `None` when there is no
    /// cpal stream to wait for.
    fn drain_wait(&self) -> Option<Duration> {
        self.drain_wait_with(DRAIN_LATENCY_CAP)
    }

    /// Like `drain_wait`, but until the last rendered sample has reached the speaker (the
    /// whole presentation latency, at most `TAIL_LATENCY_MAX`): for a track's natural end.
    fn drain_wait_tail(&self) -> Option<Duration> {
        self.drain_wait_with(TAIL_LATENCY_MAX)
    }

    fn drain_wait_with(&self, latency_cap: Duration) -> Option<Duration> {
        match self.output.as_ref() {
            Some(Output { backend, info, .. }) if !matches!(backend, Backend::Manual) => {
                let rate = info.sample_rate.max(1) as u64;
                // Unknown (default) buffer: assume a generous 50 ms.
                let buffer_ms = info
                    .buffer_frames
                    .map(|f| f as u64 * 1000 / rate)
                    .unwrap_or(50);
                let latency_ms = info
                    .presentation_latency_frames
                    .map_or(0, |f| f as u64 * 1000 / rate)
                    .min(latency_cap.as_millis() as u64);
                Some(drain_wait_for(
                    info.exclusive,
                    buffer_ms,
                    self.cfg.fade_ms,
                    latency_ms,
                ))
            }
            _ => None,
        }
    }

    fn reopen_output(&mut self, graceful: bool) {
        // Make `entries` reflect what is audible right now (a gapless advance may not have
        // been processed yet), so the resume position refers to the right track.
        self.track_progress();
        let audible = self.state == EngineState::Playing && !self.paused;
        if graceful && audible {
            if let Some(wait) = self.drain_wait() {
                self.rt_cmd(RtCommand::SetPaused(true));
                std::thread::sleep(wait);
            }
        }
        let src = self.release_output();
        if self.cfg.exclusive || self.cfg.match_device_rate {
            // An exclusive (or rate-matched) output reopens at the audible track's rate.
            let probed = self
                .entries
                .front()
                // Only when the decoder cannot tell (as before: no extra file read otherwise).
                .filter(|_| src.as_ref().and_then(|s| s.info().sample_rate).is_none())
                .and_then(|front| super::source::probe_track(&front.path).ok());
            self.rate_hint = src
                .as_ref()
                .and_then(|s| s.info().sample_rate)
                .or_else(|| probed.as_ref()?.sample_rate)
                .or(self.rate_hint);
            self.channels_hint = src
                .as_ref()
                .and_then(|s| s.info().channels)
                .or_else(|| probed.as_ref()?.channels)
                .or(self.channels_hint);
            // The probe reads no bit depth: keep the hint of the load in that case.
            if let Some(s) = src.as_ref() {
                self.note_source_depth(s.meta());
            }
        }
        if self.open_output() && !self.entries.is_empty() {
            self.restart_front(src);
            if self.state == EngineState::Playing {
                // Brief re-prime; report Loading until audio flows again.
                self.set_state(EngineState::Loading);
            }
        }
        // On failure open_output() already reported Error + DeviceChanged{None}; the device
        // poll retries and resumes the front entry when an output becomes available.
    }

    /// Drops the output and rewinds the queue to the audible track at its audible position
    /// (a spliced successor is queued again). Returns the front track's decoder, if any.
    fn release_output(&mut self) -> Option<TrackSource> {
        let resume_ms = self.front_position_ms();
        // Drop the stream first (joins/stops the callback thread), then the manual renderer.
        self.output = None;
        if let Ok(mut slot) = self.manual_slot.lock() {
            slot.take();
        }
        let front_seq = self.entries.front().map(|e| e.seq);
        let src = match self.dec.take() {
            Some(d) if Some(d.seq) == front_seq => Some(d.src),
            _ => None,
        };
        self.drop_spliced();
        let speed = self.speed;
        if let (Some(front), Some(ms)) = (self.entries.front_mut(), resume_ms) {
            front.base_ms = ms;
            front.speed = speed;
        }
        self.end_index = None;
        src
    }

    // ----- DSP / normalization ------------------------------------------------------------

    fn track_gain(&self, path: &std::path::Path, meta: &TrackMeta) -> TrackGain {
        let mut hint = self.hints.get(path).copied();
        let dev_ch = self.output.as_ref().map_or(2, |o| o.feeder.channels());
        if let Some(h) = hint.as_mut().filter(|_| meta.channels == 1 && dev_ch >= 2) {
            // A mono file is measured with one channel's weight, but plays on (at least) two
            // speakers: as loud as a stereo file with L = R, i.e. +3.01 dB. Lowering the gain
            // is always peak-safe. It is lowered before the peak cap, so a quiet mono track
            // whose gain is capped by its peak ends up exactly where the stereo file would.
            // (Tag gains are left alone, scanners differ on this: `resolve_gain` prefers tags
            // over the hint.)
            h.track_gain_db -= MONO_ON_STEREO_DB;
            if let Some(a) = h.album_gain_db.as_mut() {
                *a -= MONO_ON_STEREO_DB;
            }
        }
        resolve_gain(&self.norm, &meta.replay_gain, hint.as_ref())
    }

    /// Recomputes every queued entry's gain and sends the changed ones (the renderer ramps the
    /// audible track's gain; queued tracks switch at their boundary).
    ///
    /// `only` is set for a loudness hint (a measurement that finished): it never changes the
    /// track already being heard, which would be an audible volume jump shortly after the start.
    /// Settings changes (`only == None`) apply to it with a ramp.
    fn refresh_gains(&mut self, only: Option<&std::path::Path>) {
        let dev = self.output.as_ref().map(|o| o.info.clone());
        let keep_front = only.is_some() && self.front_was_heard();
        let mut cmds: Vec<RtCommand> = Vec::new();
        for i in 0..self.entries.len() {
            let e = &self.entries[i];
            if only.is_some_and(|p| p != e.path) || (i == 0 && keep_front) {
                continue;
            }
            let g = self.track_gain(&e.path, &e.meta);
            if g != e.gain {
                self.entries[i].gain = g;
                if let Some(dev) = dev.as_ref() {
                    cmds.push(track_params(&self.entries[i], dev));
                }
            }
        }
        if let Some(last) = self.last.as_ref() {
            if only.is_none_or(|p| p == last.path) {
                let g = self.track_gain(&last.path, &last.meta);
                if let Some(l) = self.last.as_mut() {
                    l.gain = g;
                }
            }
        }
        for c in cmds {
            self.rt_cmd(c);
        }
    }

    /// Whether the front entry has been rendered to the device (sticky per entry, so a seek
    /// that resets the clock's segment does not make it "unheard").
    fn front_was_heard(&mut self) -> bool {
        let Some(front) = self.entries.front() else {
            return false;
        };
        if self.heard_seq == front.seq {
            return true;
        }
        let clock = self.rt.clock.read();
        let heard = clock.gen == self.gen && clock.track_seq == front.seq && clock.pos_end > clock.base;
        if heard {
            self.heard_seq = front.seq;
        }
        heard
    }

    fn set_normalization(&mut self, n: Normalization) {
        self.norm = n;
        self.refresh_gains(None);
    }

    fn set_loudness_hint(&mut self, path: PathBuf, hint: Option<LoudnessHint>) {
        match hint {
            Some(h) => {
                if self.hints.len() >= MAX_HINTS && !self.hints.contains_key(&path) {
                    if let Some(k) = self.hints.keys().next().cloned() {
                        self.hints.remove(&k);
                    }
                }
                self.hints.insert(path.clone(), h);
            }
            None => {
                self.hints.remove(&path);
            }
        }
        self.refresh_gains(Some(&path));
    }

    /// Renderer commands carrying the DSP settings for an output of `rate`/`channels`.
    fn dsp_commands(&mut self, part: DspPart, rate: u32, channels: usize) -> Vec<RtCommand> {
        // Each design once: the commands, the headroom and the info all share them.
        let eqc = EqCoeffs::from_settings(&self.eq, rate);
        let peqc = PeqCoeffs::from_settings(&self.peq, rate);
        let xfc = CrossfeedCoeffs::new(&self.xfeed, rate, channels);
        let chc = ChannelCoeffs::new(&self.channel_tools, channels);
        let mut v = Vec::with_capacity(4);
        if matches!(part, DspPart::All | DspPart::Crossfeed) {
            v.push(RtCommand::SetCrossfeed(xfc));
        }
        if matches!(part, DspPart::All | DspPart::ChannelTools) {
            v.push(RtCommand::SetChannelTools(chc));
        }
        if matches!(part, DspPart::All | DspPart::LowVolume) {
            v.push(RtCommand::SetLowVolume(self.low_volume));
        }
        if matches!(part, DspPart::All | DspPart::Eqs) {
            let auto = if self.auto_headroom {
                auto_headroom_db_from(&eqc, &peqc, &self.peq, rate)
            } else {
                0.0
            };
            self.headroom_db = auto + self.trim_db;
            let gain = if self.headroom_db == 0.0 {
                1.0
            } else {
                db_to_linear(self.headroom_db)
            };
            v.push(RtCommand::SetEqs { eq: eqc, peq: peqc, gain });
        }
        self.dsp_info = DspInfo {
            eq: eqc.active,
            peq: peqc.active,
            crossfeed: xfc.active.then_some(self.xfeed.level),
            channel_tools: chc.active.then_some(self.channel_tools),
            low_volume: self.low_volume,
            headroom_db: self.headroom_db,
            resampler: self.cfg.resampler,
        };
        v
    }

    /// Sends changed DSP settings to the renderer.
    fn send_dsp(&mut self, part: DspPart) {
        let Some((rate, ch)) = self
            .output
            .as_ref()
            .map(|o| (o.feeder.rate(), o.feeder.channels()))
        else {
            return;
        };
        for c in self.dsp_commands(part, rate, ch) {
            self.rt_cmd(c);
        }
    }

    fn dsp_info(&self) -> DspInfo {
        if self.output.is_some() {
            self.dsp_info
        } else {
            DspInfo {
                resampler: self.cfg.resampler,
                ..Default::default()
            }
        }
    }

    // ----- exclusive output ------------------------------------------------------------

    fn report_exclusive_unavailable(&self, reason: String) {
        tracing::warn!("exclusive output unavailable, using the shared output: {reason}");
        self.emit(EngineEvent::ExclusiveUnavailable { reason });
    }

    fn set_exclusive(&mut self, on: bool) {
        let changed = self.cfg.exclusive != on;
        self.cfg.exclusive = on;
        // An explicit user choice: report the outcome again even if it is the same as before.
        self.excl.reset();
        if on && !output_wasapi::SUPPORTED {
            if let Plan::Shared(Some(r)) = self.excl.plan(true, false, Instant::now()) {
                self.report_exclusive_unavailable(r);
            }
            return;
        }
        if self.cfg.output != OutputMode::Cpal {
            if on {
                self.report_exclusive_unavailable(
                    "exclusive mode is not available for manual output".into(),
                );
            }
            return;
        }
        let is_exclusive = self.output.as_ref().is_some_and(|o| o.info.exclusive);
        if changed || on != is_exclusive {
            self.watch.expedite(Instant::now());
            self.reopen_output(true);
        }
    }

    /// The source format of the audible track, as known to the exclusive negotiation.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn source_hint(&self) -> SourceHint {
        SourceHint {
            rate: self.rate_hint,
            channels: self.channels_hint,
            bits: self.bits_hint,
            is_float: self.float_hint,
        }
    }

    /// Records the bit depth / float-ness of the track an exclusive output opens for.
    fn note_source_depth(&mut self, meta: &TrackMeta) {
        self.float_hint = output_wasapi::source_is_float(meta.codec);
        self.bits_hint = if self.float_hint { None } else { meta.bits };
    }

    // ----- WASAPI Raw shared output -----------------------------------------------------

    /// Whether the next shared open should try the WASAPI Raw shared stream.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn raw_shared_wanted(&mut self, now: Instant) -> bool {
        if !self.cfg.bypass_system_effects || !output_wasapi::SUPPORTED {
            return false;
        }
        match self.raw_suppressed_until {
            Some(until) if now < until => false,
            _ => {
                self.raw_suppressed_until = None;
                true
            }
        }
    }

    fn set_bypass_system_effects(&mut self, on: bool) {
        if self.cfg.bypass_system_effects == on {
            return;
        }
        self.cfg.bypass_system_effects = on;
        // An explicit user choice: try (and report) again.
        self.raw_failed = None;
        self.raw_suppressed_until = None;
        if !output_wasapi::SUPPORTED || self.cfg.output != OutputMode::Cpal {
            return;
        }
        // Only a shared output changes; an exclusive one (or none yet) picks it up when it
        // is next opened as shared.
        let shared = match self.output.as_ref().map(|o| &o.backend) {
            Some(Backend::Cpal(_)) => true,
            #[cfg(windows)]
            Some(Backend::WasapiShared(_)) => true,
            _ => false,
        };
        if shared {
            self.reopen_output(true);
        }
    }

    // ----- macOS device options ---------------------------------------------------------

    fn set_match_device_rate(&mut self, on: bool) {
        // An explicit user choice: match from now on, whatever happened before.
        self.user_rate_override = false;
        if self.cfg.match_device_rate == on {
            return;
        }
        self.cfg.match_device_rate = on;
        if !cfg!(target_os = "macos") || self.cfg.output != OutputMode::Cpal {
            return;
        }
        if on {
            // Stopped/paused: switch now (to the front track's rate). While playing, the
            // next track (load or gapless boundary) switches.
            let playing =
                !self.paused && matches!(self.state, EngineState::Playing | EngineState::Loading);
            if !playing && !self.entries.is_empty() {
                self.reopen_output(true);
            }
        } else {
            self.pending_restore.0 = true;
            self.reopen_output(true);
        }
    }

    fn set_raise_device_bit_depth(&mut self, on: bool) {
        if self.cfg.raise_device_bit_depth == on {
            return;
        }
        self.cfg.raise_device_bit_depth = on;
        if !cfg!(target_os = "macos") || self.cfg.output != OutputMode::Cpal {
            return;
        }
        if !on {
            self.pending_restore.1 = true;
        }
        self.reopen_output(true);
    }

    /// Records what an open changed on a device (merged per device, so the original state
    /// is the one from before the first change).
    fn note_device_changes(&mut self, r: DeviceRestore) {
        match self
            .mac_restore
            .iter_mut()
            .find(|x| x.is_device(r.id, r.uid.as_deref()))
        {
            Some(x) => x.merge(r),
            None => self.mac_restore.push(r),
        }
    }

    /// An output was opened on the device `id` (UID `uid`): puts back what this process
    /// changed on every other device (the previous one after a device switch). A device
    /// that is not present keeps its record (restored when it is used again, or on quit).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn restore_other_devices(&mut self, id: u32, uid: Option<&str>) {
        self.mac_restore
            .retain_mut(|r| r.is_device(id, uid) || !r.restore());
    }

    /// Runs the restores requested by switching an option off (see `pending_restore`).
    fn run_pending_restore(&mut self) {
        let (rate, phys) = std::mem::take(&mut self.pending_restore);
        if !rate && !phys {
            return;
        }
        for r in &mut self.mac_restore {
            if rate {
                r.restore_rate();
            }
            if phys {
                r.restore_physical();
            }
        }
        self.mac_restore.retain(|r| !r.is_empty());
    }

    /// macOS: the device's nominal rate was changed outside the app (Audio MIDI Setup,
    /// another app): AUHAL now resamples behind our back and `DeviceInfo` is stale. Reopen
    /// at the new rate; with rate matching on, keep it for the rest of this track.
    #[cfg(target_os = "macos")]
    fn check_external_rate_change(&mut self) {
        let Some(Output {
            backend: Backend::Cpal(_),
            info,
            device_id: Some(id),
            ..
        }) = self.output.as_ref()
        else {
            return;
        };
        let nominal = output_coreaudio::nominal_rate(*id);
        if !output_coreaudio::rate_changed(info.sample_rate, nominal) {
            self.check_physical_format_change();
            return;
        }
        if nominal.is_some() && nominal == self.output.as_ref().and_then(|o| o.pending_rate) {
            // Our own switch (accepted, but slower than `set_nominal_rate` waited) completed:
            // reopen at it, matching stays on.
            tracing::info!(
                "{}: device finished switching to {:?} Hz; reopening",
                info.name,
                nominal
            );
            self.reopen_output(true);
            return;
        }
        tracing::info!(
            "{}: device rate changed outside the app ({} -> {:?} Hz); reopening",
            info.name,
            info.sample_rate,
            nominal
        );
        if self.cfg.match_device_rate {
            self.user_rate_override = true;
        }
        self.reopen_output(true);
    }

    /// macOS: the device's physical format changed after the open (Audio MIDI Setup, or a
    /// raise that settled late): follow it without a reopen (the stream's pre-dither depth,
    /// `DeviceInfo`, and the requantization flag of the queued tracks).
    #[cfg(target_os = "macos")]
    fn check_physical_format_change(&mut self) {
        let Some(out) = self.output.as_mut() else {
            return;
        };
        let (Backend::Cpal(_), Some(id)) = (&out.backend, out.device_id) else {
            return;
        };
        let phys = output_coreaudio::physical_bits(id);
        let raisable = output_coreaudio::physical_raisable(id);
        if phys == out.info.physical_bits && raisable == out.info.physical_raisable {
            return;
        }
        tracing::info!(
            "{}: physical format changed ({:?} -> {:?} bit)",
            out.info.name,
            out.info.physical_bits,
            phys
        );
        out.info.physical_bits = phys;
        out.info.physical_raisable = raisable;
        if let Some(live) = out.phys_live.as_ref() {
            if out.info.sample_format == "F32" {
                live.store(phys.unwrap_or(0), Ordering::Relaxed);
            }
        }
        out.info.dither = self.dither.armed(output::dither_bits(&out.info));
        // The snapshot (`publish`) carries the new `DeviceInfo` to the signal-path view.
        let info = out.info.clone();
        let cmds: Vec<RtCommand> = self
            .entries
            .iter()
            .map(|e| track_params(e, &info))
            .collect();
        for c in cmds {
            self.rt_cmd(c);
        }
    }

    /// The running stream failed (error/stall); feeds the exclusive fallback policy.
    fn note_stream_failure(&mut self, reason: &str) {
        #[cfg(windows)]
        if matches!(
            self.output.as_ref().map(|o| &o.backend),
            Some(Backend::Wasapi(_))
        ) {
            self.excl.stream_failed(reason, Instant::now());
        }
        #[cfg(windows)]
        if matches!(
            self.output.as_ref().map(|o| &o.backend),
            Some(Backend::WasapiShared(_))
        ) {
            let now = Instant::now();
            if self
                .raw_opened_at
                .take()
                .is_some_and(|t| now.saturating_duration_since(t) < output_wasapi::QUICK_FAILURE)
            {
                tracing::warn!(
                    "the WASAPI Raw shared stream failed right after starting ({reason}); using \
                     the cpal output for {:?}",
                    output_wasapi::SUPPRESS_FOR
                );
                self.raw_suppressed_until = Some(now + output_wasapi::SUPPRESS_FOR);
            }
        }
        #[cfg(not(windows))]
        let _ = reason;
    }

    /// Whether `src` (the gapless successor) cannot be spliced because the exclusive output
    /// has to be reopened at its sample rate or channel count (or, on macOS with
    /// `match_device_rate`, the device at its sample rate).
    fn needs_rate_switch(&self, src: &TrackSource) -> bool {
        #[cfg(windows)]
        if let Some(Output {
            backend: Backend::Wasapi(stream),
            info,
            ..
        }) = self.output.as_ref()
        {
            return self.cfg.exclusive
                && output_wasapi::needs_format_reopen(
                    info.sample_rate,
                    info.channels,
                    src.info().sample_rate,
                    output_wasapi::target_channels(src.info().channels, stream.mix_channels),
                    &stream.supported,
                );
        }
        // macOS: the device's nominal rate follows the track (rates the device takes only).
        #[cfg(target_os = "macos")]
        if let Some(Output {
            backend: Backend::Cpal(_),
            info,
            rate_caps,
            ..
        }) = self.output.as_ref()
        {
            return self.cfg.match_device_rate
                && output_wasapi::needs_rate_reopen(
                    info.sample_rate,
                    src.info().sample_rate,
                    rate_caps,
                );
        }
        let _ = src;
        false
    }

    /// Before a track at `rate` Hz with `channels` channels starts (load): reopens an
    /// exclusive output at that format, or retries exclusive mode after an earlier fallback
    /// (at most every `RETRY_AFTER`). On macOS with `match_device_rate`, reopens the shared
    /// output so that the device switches to that rate.
    fn prepare_output_for(&mut self, rate: Option<u32>, channels: Option<u16>) {
        if rate.is_some() {
            self.rate_hint = rate;
        }
        // A new track: its own channel count (unknown means stereo, not the previous one's).
        self.channels_hint = channels;
        #[cfg(target_os = "macos")]
        if self.cfg.output == OutputMode::Cpal && self.cfg.match_device_rate {
            let reopen = match self.output.as_ref() {
                Some(Output {
                    backend: Backend::Cpal(_),
                    info,
                    rate_caps,
                    ..
                }) => output_wasapi::needs_rate_reopen(info.sample_rate, rate, rate_caps),
                _ => false,
            };
            if reopen {
                tracing::info!(
                    "reopening the output for a {rate:?} Hz track (device rate matching)"
                );
                if let Some(wait) = self.drain_wait() {
                    self.rt_cmd(RtCommand::SetPaused(true));
                    std::thread::sleep(wait);
                }
                // The old stream goes before the device changes its rate.
                self.output = None;
                self.open_output();
            }
            return;
        }
        if self.cfg.output != OutputMode::Cpal || !self.cfg.exclusive || !output_wasapi::SUPPORTED {
            return;
        }
        #[cfg(windows)]
        let now = Instant::now();
        let reopen = match self.output.as_ref().map(|o| (&o.backend, &o.info)) {
            #[cfg(windows)]
            Some((Backend::Wasapi(stream), info)) => output_wasapi::needs_format_reopen(
                info.sample_rate,
                info.channels,
                rate,
                output_wasapi::target_channels(channels, stream.mix_channels),
                &stream.supported,
            ),
            #[cfg(windows)]
            Some((Backend::Cpal(_) | Backend::WasapiShared(_), _)) => self.excl.retry_due(now),
            _ => false,
        };
        if !reopen {
            return;
        }
        tracing::info!(
            "reopening the output for a {rate:?} Hz {channels:?} ch track (exclusive mode)"
        );
        if let Some(wait) = self.drain_wait() {
            self.rt_cmd(RtCommand::SetPaused(true));
            std::thread::sleep(wait);
        }
        self.output = None;
        self.open_output();
    }

    /// Exclusive rate switch at a track boundary: the current track has played out (its End
    /// marker was rendered); drain the device, reopen at the successor's rate and start it.
    /// Reported like a gapless advance, but with a short silence in between.
    fn advance_with_reopen(&mut self, src: TrackSource) {
        // The outgoing track's end must be heard: wait out the whole presentation latency.
        if let Some(wait) = self.drain_wait_tail() {
            std::thread::sleep(wait);
        }
        self.seq += 1;
        let meta = *src.meta();
        let entry = Entry {
            seq: self.seq,
            gen: self.gen,
            path: src.path().to_path_buf(),
            duration_ms: src.info().duration_ms,
            base_ms: 0,
            gain: self.track_gain(src.path(), &meta),
            meta,
            speed: self.speed,
        };
        let reason = if self.output.as_ref().is_some_and(|o| o.info.exclusive) {
            "exclusive mode"
        } else {
            "device rate matching"
        };
        tracing::info!(
            "{reason}: {:?} needs {:?} Hz {:?} ch; reopening the output between tracks",
            entry.path,
            src.info().sample_rate,
            src.info().channels
        );
        self.entries.clear();
        self.entries.push_back(entry.clone());
        self.last = Some(entry.clone());
        self.dec = None;
        self.emit(EngineEvent::AdvancedToNext {
            path: entry.path,
            duration_ms: entry.duration_ms,
        });
        self.rate_hint = src.info().sample_rate;
        self.channels_hint = src.info().channels;
        self.note_source_depth(src.meta());
        // A new track: an external rate change of the previous one no longer holds it back.
        self.user_rate_override = false;
        self.output = None;
        if self.open_output() {
            self.restart_front(Some(src));
            if self.state == EngineState::Playing {
                self.set_state(EngineState::Loading);
            }
        }
        // On failure the device retry resumes the new front entry (see housekeeping).
    }

    fn publish(&self) {
        let mut info = match self.info.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        info.state = self.state;
        info.entries.clear();
        info.entries
            .extend(self.entries.iter().map(EntryInfo::from));
        info.last = self.last.as_ref().map(EntryInfo::from);
        info.device = self
            .output
            .as_ref()
            .map(|o| o.info.clone())
            .or_else(|| self.closed_info.clone());
        info.dsp = self.dsp_info();
    }

    fn shutdown(&mut self) {
        if self.state == EngineState::Playing && self.output.is_some() {
            self.rt_cmd(RtCommand::SetPaused(true));
            // Let the fade-out reach the speaker (not just the device buffer) before the
            // stream is torn down; stopping a stream discards what is still buffered.
            if let Some(wait) = self.drain_wait() {
                std::thread::sleep(wait);
            }
        }
        self.dec = None;
        self.next_src = None;
        self.opening = None;
        self.output = None;
        if let Ok(mut slot) = self.manual_slot.lock() {
            slot.take();
        }
        // The stream is gone: put the devices back the way the user had them.
        for mut r in self.mac_restore.drain(..) {
            r.restore();
        }
        #[cfg(test)]
        test_hooks::forget_engine(&self.rt);
    }
}

impl Drop for EngineThread {
    /// A panic unwinding out of `run` skips `shutdown`: still put the devices back (the
    /// stream first, as in `shutdown`), or the device would keep the app's rate/format
    /// system-wide. A no-op after `shutdown`.
    fn drop(&mut self) {
        if self.mac_restore.is_empty() {
            return;
        }
        self.dec = None;
        self.next_src = None;
        self.opening = None;
        self.output = None;
        for mut r in self.mac_restore.drain(..) {
            r.restore();
        }
    }
}

/// Writes converted output to the ring: mixes in a previous track's tail (crossfade) and
/// keeps the newest `keep` samples back for the next one.
fn feed(dec: &mut Decoding, feeder: &mut Feeder, data: &mut [f32], keep: usize) {
    if let Some(m) = dec.mix_in.as_mut() {
        m.mix(data);
        if m.done() {
            dec.mix_in = None;
        }
    }
    dec.hold.feed(feeder, data, keep);
}

/// Whether the DSP setting command `later` overwrites everything `earlier` sets.
fn supersedes(later: &Command, earlier: &Command) -> bool {
    use Command::*;
    // A chain command that keeps the headroom setting must not swallow one that sets it.
    if let SetEqChain {
        auto_headroom: Some(_),
        ..
    } = earlier
    {
        return matches!(
            later,
            SetEqChain {
                auto_headroom: Some(_),
                ..
            }
        );
    }
    matches!(
        (later, earlier),
        (SetEq(_), SetEq(_))
            | (SetParametricEq(_), SetParametricEq(_))
            | (
                SetEqChain { .. },
                SetEq(_) | SetParametricEq(_) | SetEqChain { .. }
            )
            | (
                SetEqChain {
                    auto_headroom: Some(_),
                    ..
                },
                SetAutoHeadroom(_)
            )
            | (SetCrossfeed(_), SetCrossfeed(_))
            | (SetChannelTools(_), SetChannelTools(_))
            | (SetLowVolume(_), SetLowVolume(_))
            | (SetAutoHeadroom(_), SetAutoHeadroom(_))
            | (SetNormalization(_), SetNormalization(_))
    )
}

/// Gain correction of a mono track on a multichannel output (see `track_gain`).
const MONO_ON_STEREO_DB: f32 = 3.0103;

/// The renderer's per-track parameters for `e` on the output `out`.
///
/// `resampled` tells the renderer the track is *altered*: resampled, or requantized because
/// the device cannot hold its samples (`signal::source_fits_device`). It keeps
/// `processing_active` set, which arms the output stage's dither for it; it switches
/// sample-exactly at the track's gapless boundary (keyed by `seq`).
fn track_params(e: &Entry, out: &DeviceInfo) -> RtCommand {
    let resampled = e.meta.sample_rate != 0 && e.meta.sample_rate != out.sample_rate;
    let requant = !signal::source_fits_device(
        e.meta.codec,
        e.meta.bits,
        &out.sample_format,
        out.physical_bits,
    );
    // With normalization the gain is already peak-capped (and usually far below 0 dB).
    let gain = if resampled && e.gain.source == GainSource::None {
        e.gain.linear * RESAMPLE_HEADROOM
    } else {
        e.gain.linear
    };
    RtCommand::SetTrackParams {
        seq: e.seq,
        gain,
        resampled: resampled || requant,
    }
}

/// Opens a track (counted per path in tests).
fn open_track(path: &std::path::Path) -> anyhow::Result<TrackSource> {
    #[cfg(test)]
    test_hooks::before_open(path);
    TrackSource::open(path)
}

/// `take_next_source`'s wait for a successor still opening: the ring's fill beyond the
/// prebuffer, less a 100 ms margin, at most `OPEN_WAIT_MAX` (zero: do not wait).
pub(crate) fn open_wait_budget(ring_fill_ms: u64, prebuffer_ms: u64) -> Duration {
    Duration::from_millis(ring_fill_ms.saturating_sub(prebuffer_ms + 100)).min(OPEN_WAIT_MAX)
}

/// Time for a fade-out sent now to have left the device: the fade, what the device buffers
/// (`buffer_ms`) and a 20 ms margin. An exclusive stream is double-buffered (two periods of
/// `buffer_ms` each are queued) plus a little device latency.
/// `latency_ms`: the device's presentation latency after its buffer (macOS: device latency
/// + safety offset + stream latency; AirPlay ~2 s), still to play out.
pub(crate) fn drain_wait_for(
    exclusive: bool,
    buffer_ms: u64,
    fade_ms: u32,
    latency_ms: u64,
) -> Duration {
    let queued_ms = if exclusive {
        2 * buffer_ms + 10
    } else {
        buffer_ms
    };
    Duration::from_millis(queued_ms + latency_ms + fade_ms as u64 + 20)
}

/// Output backend, as far as the idle policy is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackendKind {
    Cpal,
    /// WASAPI exclusive.
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    Wasapi,
    /// WASAPI Raw shared stream (no pause API: closed instead, on the cpal schedule).
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    WasapiShared,
    Manual,
}

/// What to do with the output stream of an idle transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IdleAction {
    None,
    /// Stop the IO callbacks (cpal `Stream::pause`: AudioOutputUnitStop / IAudioClient::Stop),
    /// so the system can idle and sleep. The ring and renderer state survive.
    PauseStream,
    /// Drop the output (WASAPI exclusive: releases the DAC for other apps).
    CloseOutput,
}

/// The idle policy: `state` is `Paused` or `Stopped` (no queued track counts as stopped) and
/// has been for `idle_for`.
/// - cpal: pause the stream after 10 s paused or 1 s stopped;
/// - WASAPI exclusive: close it after 60 s paused, or once stopped (after a short grace for
///   the buffered tail);
/// - WASAPI Raw shared stream: close it on the cpal schedule (it has no pause);
/// - manual output: never.
///
/// `stopped_tail`: the time a stopped output still needs to play out what it holds (buffer,
/// fade, presentation latency); a stopped stream is never paused/closed before it.
pub(crate) fn idle_action(
    state: EngineState,
    backend: BackendKind,
    idle_for: Duration,
    stopped_tail: Duration,
) -> IdleAction {
    let (after, action) = match (backend, state) {
        (BackendKind::Cpal, EngineState::Paused) => (IDLE_SUSPEND_PAUSED, IdleAction::PauseStream),
        (BackendKind::Cpal, EngineState::Stopped) => {
            (IDLE_SUSPEND_STOPPED, IdleAction::PauseStream)
        }
        (BackendKind::Wasapi, EngineState::Paused) => (IDLE_CLOSE_PAUSED, IdleAction::CloseOutput),
        (BackendKind::Wasapi, EngineState::Stopped) => {
            (IDLE_CLOSE_STOPPED, IdleAction::CloseOutput)
        }
        (BackendKind::WasapiShared, EngineState::Paused) => {
            (IDLE_SUSPEND_PAUSED, IdleAction::CloseOutput)
        }
        (BackendKind::WasapiShared, EngineState::Stopped) => {
            (IDLE_SUSPEND_STOPPED, IdleAction::CloseOutput)
        }
        _ => return IdleAction::None,
    };
    let after = if state == EngineState::Stopped {
        after.max(stopped_tail)
    } else {
        after
    };
    if idle_for >= after {
        action
    } else {
        IdleAction::None
    }
}

/// Test-only hooks: per-path open counts and delays, and per-engine (keyed by the address of
/// its `RtShared`) loop counters and output overrides. Keyed so parallel tests never see each
/// other's settings.
#[cfg(test)]
pub(crate) mod test_hooks {
    use super::{BackendKind, RtShared};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[derive(Clone, Debug, Default)]
    pub(crate) struct EngineHooks {
        /// Engine loop iterations so far.
        pub(crate) loop_iters: u64,
        /// Manual output: report this sample format and physical depth.
        pub(crate) manual_format: Option<(String, Option<u32>)>,
        /// Apply the idle policy of this backend (a manual output emulates it).
        pub(crate) idle_backend: Option<BackendKind>,
        /// Idle time runs this many times faster (0/1: real time).
        pub(crate) idle_time_scale: u32,
    }

    static ENGINES: Mutex<Option<HashMap<usize, EngineHooks>>> = Mutex::new(None);
    static OPENS: Mutex<Option<HashMap<PathBuf, usize>>> = Mutex::new(None);
    static OPEN_DELAYS: Mutex<Option<HashMap<PathBuf, u64>>> = Mutex::new(None);

    fn key(rt: &Arc<RtShared>) -> usize {
        Arc::as_ptr(rt) as usize
    }

    pub(crate) fn with_engine<R>(rt: &Arc<RtShared>, f: impl FnOnce(&mut EngineHooks) -> R) -> R {
        let mut g = ENGINES.lock().unwrap_or_else(|p| p.into_inner());
        f(g.get_or_insert_with(HashMap::new)
            .entry(key(rt))
            .or_default())
    }

    /// Called at engine shutdown (a later engine may reuse the address).
    pub(crate) fn forget_engine(rt: &Arc<RtShared>) {
        let mut g = ENGINES.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(m) = g.as_mut() {
            m.remove(&key(rt));
        }
    }

    pub(crate) fn before_open(path: &Path) {
        {
            let mut g = OPENS.lock().unwrap_or_else(|p| p.into_inner());
            *g.get_or_insert_with(HashMap::new)
                .entry(path.to_path_buf())
                .or_default() += 1;
        }
        let delay = OPEN_DELAYS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|m| m.get(path).copied());
        if let Some(ms) = delay {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }

    /// How often the engine opened `path` (`TrackSource::open`).
    pub(crate) fn open_count(path: &Path) -> usize {
        OPENS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|m| m.get(path).copied())
            .unwrap_or(0)
    }

    /// Every open of `path` takes `ms` longer (a slow disk / network share).
    pub(crate) fn set_open_delay(path: &Path, ms: u64) {
        let mut g = OPEN_DELAYS.lock().unwrap_or_else(|p| p.into_inner());
        g.get_or_insert_with(HashMap::new)
            .insert(path.to_path_buf(), ms);
    }
}

#[cfg(test)]
mod wasapi_policy_tests {
    use super::*;

    #[test]
    fn raw_shared_stream_closes_on_the_cpal_idle_schedule() {
        let k = BackendKind::WasapiShared;
        let s = Duration::from_secs;
        assert_eq!(idle_action(EngineState::Paused, k, s(9), Duration::ZERO), IdleAction::None);
        assert_eq!(
            idle_action(EngineState::Paused, k, s(10), Duration::ZERO),
            IdleAction::CloseOutput
        );
        assert_eq!(
            idle_action(EngineState::Stopped, k, Duration::from_millis(900), Duration::ZERO),
            IdleAction::None
        );
        assert_eq!(
            idle_action(EngineState::Stopped, k, s(1), Duration::ZERO),
            IdleAction::CloseOutput
        );
        for st in [EngineState::Playing, EngineState::Loading] {
            assert_eq!(idle_action(st, k, s(3600), Duration::ZERO), IdleAction::None);
        }
    }

    #[test]
    fn exclusive_drain_waits_for_two_periods() {
        // Shared: fade + buffer + margin (unchanged).
        assert_eq!(drain_wait_for(false, 50, 10, 0), Duration::from_millis(80));
        // Exclusive, 25 ms period: both queued periods + 10 ms, fade, margin.
        assert_eq!(drain_wait_for(true, 25, 10, 0), Duration::from_millis(90));
        // Exclusive, 10 ms period (old default): still longer than before (40 ms).
        assert_eq!(drain_wait_for(true, 10, 10, 0), Duration::from_millis(60));
        // A presentation latency (AirPlay ~2 s) still has to play out.
        assert_eq!(
            drain_wait_for(false, 50, 10, 2000),
            Duration::from_millis(2080)
        );
    }

    /// A stopped stream is not paused/closed while its tail (the last track's end or the
    /// stop's fade-out) is still in a long output latency.
    #[test]
    fn idle_stop_waits_for_the_audible_tail() {
        let s = Duration::from_millis;
        // Wired output: the usual 1 s (cpal) / 500 ms (exclusive).
        let tail = s(300);
        assert_eq!(
            idle_action(EngineState::Stopped, BackendKind::Cpal, s(999), tail),
            IdleAction::None
        );
        assert_eq!(
            idle_action(EngineState::Stopped, BackendKind::Cpal, s(1000), tail),
            IdleAction::PauseStream
        );
        assert_eq!(
            idle_action(EngineState::Stopped, BackendKind::Wasapi, s(500), tail),
            IdleAction::CloseOutput
        );
        // AirPlay: ~2 s latency + buffer + fade + margin.
        let tail = drain_wait_for(false, 50, 10, 2000) + IDLE_TAIL_MARGIN;
        for k in [BackendKind::Cpal, BackendKind::WasapiShared] {
            assert_eq!(idle_action(EngineState::Stopped, k, s(1500), tail), IdleAction::None);
            assert_ne!(idle_action(EngineState::Stopped, k, tail, tail), IdleAction::None);
        }
        // Paused keeps its own (longer) schedule.
        assert_eq!(
            idle_action(EngineState::Paused, BackendKind::Cpal, s(10_000), tail),
            IdleAction::PauseStream
        );
    }
}
