//! WASAPI exclusive-mode output, and the opt-in Raw shared stream (Windows only; cpal does
//! the plain shared mode).
//!
//! # Design
//! - **Thread**: one dedicated thread per stream (`lrc-wasapi-exclusive`), promoted like the
//!   cpal callback thread (MMCSS "Pro Audio" + time-critical, see `priority.rs`). It owns every
//!   COM object (MTA) and runs the event-driven exclusive loop: wait for the device event, let
//!   the same [`Renderer`] the cpal callback uses fill one period of f32 frames, encode them
//!   (with TPDF dither where it applies, see `dither.rs`) into a preallocated byte buffer and
//!   hand them to the device. Position, gapless markers, fades and events therefore work
//!   exactly as on the shared path. Nothing in the loop allocates, locks or does I/O.
//! - **Format negotiation** ([`candidate_formats`]): the current track's source rate first
//!   (bit-perfect when nothing is processed), then the same-family rates below it (176.4k ->
//!   88.2k -> 44.1k; a source below 44.1k also tries the next family rate above it), then the
//!   device mix-format rate. For each rate the track's own channel count
//!   ([`target_channels`]: stereo for mono, never more than the mix format's), then the mix
//!   format's; for each of those the sample encodings of [`encoding_preference`] (integer
//!   first; F32 before I16 for sources deeper than 16 bit), each checked with
//!   `IsFormatSupported` in exclusive mode (with wasapi-rs' channel-mask/WAVEFORMATEX
//!   quirks). The period is `buffer_ms / 2` (double-buffered), not below the device default,
//!   at most 100 ms ([`choose_period_hns`]), aligned to 128 bytes (HDA); a driver refusing
//!   it gets its default period ([`period_ladder`]).
//! - **Format changes**: an exclusive stream runs at one rate and channel count. When a track
//!   needing another (rate, channels) pair that the device supports (probed once per open,
//!   [`needs_format_reopen`]) is loaded, the output is reopened at that format. Gapless
//!   playback across formats is impossible in exclusive mode: the engine lets the current
//!   track play out, drains the device, reopens and continues with the next track
//!   (`AdvancedToNext` is still reported); the only artefact is a short silence (device drain
//!   + reopen + prebuffer). Tracks of the same format stay gapless.
//! - **Raw shared stream** (`open_shared_raw`, opt-in `bypass_system_effects`): when
//!   exclusive mode is off or failed, a WASAPI shared stream of category Media with
//!   `AUDCLNT_STREAMOPTIONS_RAW` bypasses the system/OEM enhancement APOs (endpoint effects,
//!   the mixer and endpoint volume still apply: never bit-perfect). It needs a 32-bit float
//!   mix format; a device refusing Raw gets a plain Media stream, any other failure the cpal
//!   output. Its thread (`lrc-wasapi-shared`) fills the free part of the buffer on each event
//!   with undithered floats; the position latency is padding + `GetStreamLatency`.
//! - **Fallback** ([`ExclusivePolicy`]): any failure (device in use, no supported format,
//!   `AUDCLNT_E_*`, device removed, a stalled stream) closes the exclusive stream and opens
//!   the shared cpal output instead; the reason goes to `tracing::warn` and to
//!   `EngineEvent::ExclusiveUnavailable` (deduplicated). Exclusive is attempted again on the
//!   next output reopen (device change, `set_exclusive(true)`, stream error) and, after a
//!   failure to open, on a track load at most every [`RETRY_AFTER`]. A stream that dies
//!   shortly after opening suppresses exclusive mode for [`SUPPRESS_FOR`] so a flaky device
//!   cannot cause a reopen loop.
//! - **Pause**: the device stays held while paused (the renderer outputs silence). Releasing
//!   it would let another application take the device, so resuming could silently end up in
//!   shared mode, and resume would need a full reopen. Other applications cannot play sound on
//!   this device while the player holds it, paused or not; turn exclusive mode off to share.

// The negotiation/fallback helpers are plain functions so that they are tested on every OS;
// only Windows builds use them.
#![cfg_attr(not(windows), allow(dead_code))]

use std::time::{Duration, Instant};

use super::dither::SampleEncoding;

/// Whether this build can open exclusive streams.
pub(crate) const SUPPORTED: bool = cfg!(windows);

/// Reason reported when exclusive mode is requested on another OS.
pub(crate) const UNSUPPORTED_REASON: &str = "exclusive mode is not supported on this OS";

/// Rates probed at open time to decide later whether a track at another rate is worth a
/// reopen (a rate the device rejects would only reopen at the same fallback rate).
pub(crate) const COMMON_RATES: [u32; 8] = [
    44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000,
];

/// A stream failing within this time after opening counts as "fails right away".
pub(crate) const QUICK_FAILURE: Duration = Duration::from_secs(10);
/// How long exclusive mode is skipped after a stream failed right away.
pub(crate) const SUPPRESS_FOR: Duration = Duration::from_secs(60);
/// Minimum time between exclusive retries triggered by track loads after a failed open.
pub(crate) const RETRY_AFTER: Duration = Duration::from_secs(30);

/// What the engine knows about the track an exclusive stream is opened for (all optional:
/// unknown values fall back to the mix format / the conservative encoding order).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SourceHint {
    pub(crate) rate: Option<u32>,
    pub(crate) channels: Option<u16>,
    /// Integer bit depth of the source (`None` for lossy or unknown).
    pub(crate) bits: Option<u32>,
    /// The decoded samples are arbitrary floats (float PCM or a lossy codec).
    pub(crate) is_float: bool,
}

/// Whether a source decodes to arbitrary float samples (float PCM or a lossy codec;
/// symphonia short names, the same list as `signal::is_lossy`).
pub(crate) fn source_is_float(codec: &str) -> bool {
    codec.starts_with("pcm_f") || matches!(codec, "mp1" | "mp2" | "mp3" | "aac" | "vorbis" | "opus")
}

/// Channel count an exclusive stream is opened with for a source of `source` channels on an
/// endpoint whose mix format has `mix` channels: the source's own count (stereo for mono or
/// unknown sources), never more than the mix format's, so a stereo-configured endpoint is
/// never opened as multichannel and a stereo track on a 5.1 endpoint gets 2 channels.
pub(crate) fn target_channels(source: Option<u16>, mix: u16) -> u16 {
    match source {
        Some(s) if s >= 2 => s.min(mix),
        _ => 2.min(mix.max(1)),
    }
}

/// Sample encodings in negotiation order for a source of `source_bits` integer bits
/// (`source_is_float`: a float PCM source). Integer formats always come first. A source
/// deeper than 16 bit (or float) prefers F32 over I16, so the device is not handed a 16-bit
/// truncation when it also takes floats; a 16-bit or unknown-depth source keeps I16 ahead of
/// F32 (its samples land exactly on the I16 grid, and the driver's own float conversion,
/// often undithered or scaled by 32767, is avoided).
pub(crate) fn encoding_preference(
    source_bits: Option<u32>,
    source_is_float: bool,
) -> [SampleEncoding; 5] {
    use SampleEncoding as E;
    if source_is_float || source_bits.is_some_and(|b| b > 16) {
        [E::I32, E::I24In32, E::I24, E::F32, E::I16]
    } else {
        SampleEncoding::PREFERENCE
    }
}

/// Whether `a` and `b` are in the same rate family (one is a power-of-two multiple of the
/// other: 44.1k/88.2k/176.4k..., 48k/96k/192k...).
fn same_family(a: u32, b: u32) -> bool {
    let (lo, hi) = if a < b { (a, b) } else { (b, a) };
    lo > 0 && hi % lo == 0 && (hi / lo).is_power_of_two()
}

/// Rates in negotiation order: the source rate (bit-perfect when nothing is processed), then
/// the same-family rates of [`COMMON_RATES`] below it (highest first: 176.4k falls back to
/// 88.2k, an integer-ratio resample, instead of the mix rate), for sources below 44.1k the
/// smallest same-family rate above it, then the mix rate.
fn candidate_rates(source_rate: Option<u32>, mix_rate: u32) -> Vec<u32> {
    let mut rates: Vec<u32> = Vec::with_capacity(COMMON_RATES.len() + 2);
    let push = |r: u32, rates: &mut Vec<u32>| {
        if r > 0 && !rates.contains(&r) {
            rates.push(r);
        }
    };
    if let Some(src) = source_rate.filter(|r| *r > 0) {
        push(src, &mut rates);
        for r in COMMON_RATES.iter().rev() {
            if *r < src && same_family(*r, src) {
                push(*r, &mut rates);
            }
        }
        if src < 44_100 {
            if let Some(r) = COMMON_RATES
                .iter()
                .find(|r| **r > src && same_family(**r, src))
            {
                push(*r, &mut rates);
            }
        }
    }
    push(mix_rate, &mut rates);
    rates
}

/// (rate, channels, encoding) triples in negotiation order: rates as in [`candidate_rates`];
/// for each rate the channel counts `[want_ch, mix_ch]` (deduplicated); for each count the
/// encodings of [`encoding_preference`].
pub(crate) fn candidate_formats(
    source_rate: Option<u32>,
    mix_rate: u32,
    want_ch: u16,
    mix_ch: u16,
    source_bits: Option<u32>,
    source_is_float: bool,
) -> Vec<(u32, u16, SampleEncoding)> {
    let channels: &[u16] = if want_ch == mix_ch {
        &[mix_ch]
    } else {
        &[want_ch, mix_ch]
    };
    let encodings = encoding_preference(source_bits, source_is_float);
    let mut out = Vec::new();
    for r in candidate_rates(source_rate, mix_rate) {
        for &c in channels {
            for &e in &encodings {
                out.push((r, c, e));
            }
        }
    }
    out
}

/// Channel counts probed at open time (with the negotiated encoding at every
/// [`COMMON_RATES`] rate) to decide later whether a track needs a reopen: the opened count,
/// the mix format's, and stereo (`target_channels` of a stereo, mono or unknown source), so
/// that a stereo track after a multichannel one can still reopen at 2 channels.
pub(crate) fn probe_channels(want_ch: u16, mix_ch: u16) -> Vec<u16> {
    let mut v = Vec::with_capacity(3);
    for c in [want_ch, mix_ch, target_channels(None, mix_ch)] {
        if c > 0 && !v.contains(&c) {
            v.push(c);
        }
    }
    v
}

/// Upper bound of the exclusive period (100 ms; longer event-mode periods hit driver limits).
const MAX_PERIOD_HNS: i64 = 1_000_000;

/// Exclusive-mode period in 100 ns units. Exclusive event mode is double-buffered, so two
/// periods are about `buffer_ms` (as on the shared path): the period is `buffer_ms / 2`, not
/// below the device default period (`buffer_ms` never lowers the latency below what the
/// driver is tuned for), at most 100 ms, and never below the device minimum. `buffer_ms == 0`
/// uses the device default.
pub(crate) fn choose_period_hns(default_hns: i64, min_hns: i64, buffer_ms: u32) -> i64 {
    let min_hns = min_hns.max(1);
    let default_hns = if default_hns > 0 {
        default_hns
    } else {
        min_hns
    };
    let wanted = if buffer_ms > 0 {
        // `min` then `max` (not `clamp`): a driver default above the cap must not panic.
        (buffer_ms as i64 * 10_000 / 2)
            .min(MAX_PERIOD_HNS)
            .max(default_hns)
    } else {
        default_hns
    };
    wanted.max(min_hns)
}

/// Exclusive periods tried in order: the chosen one, then the device default (`fallback`)
/// when it differs (a driver that rejects a long period usually takes its own default).
pub(crate) fn period_ladder(chosen: i64, fallback: i64) -> Vec<i64> {
    let mut v = vec![chosen];
    if fallback != chosen {
        v.push(fallback);
    }
    v
}

/// Whether an exclusive `Initialize` that failed with `hresult` is worth retrying with the
/// next period of [`period_ladder`]: `AUDCLNT_E_BUFFER_SIZE_ERROR` (0x88890016),
/// `E_INVALIDARG` (0x80070057), `E_OUTOFMEMORY` (0x8007000E, some drivers' answer to an
/// exclusive event-mode buffer they cannot allocate) or `AUDCLNT_E_ENDPOINT_CREATE_FAILED`
/// (0x8889000F, USB drivers). Anything else (device in use, format...) would fail again.
pub(crate) fn retry_next_period(hresult: u32) -> bool {
    matches!(hresult, 0x8889_0016 | 0x8007_0057 | 0x8007_000E | 0x8889_000F)
}

/// Whether an exclusive output running at `cur_rate` Hz / `cur_ch` channels must be reopened
/// for a track that wants `next_rate` (unknown: the current rate) / `next_ch` (see
/// [`target_channels`]): only when that pair differs from the current one and the device
/// accepted it when it was probed (`supported`). A rate or channel count the device rejects
/// would only reopen at the same fallback format, so such a track is converted into the
/// running stream instead (gapless).
pub(crate) fn needs_format_reopen(
    cur_rate: u32,
    cur_ch: u16,
    next_rate: Option<u32>,
    next_ch: u16,
    supported: &[(u32, u16)],
) -> bool {
    let next = (next_rate.unwrap_or(cur_rate), next_ch);
    next != (cur_rate, cur_ch) && supported.contains(&next)
}

/// Largest `GetStreamLatency` value believed (1 s): a bogus driver answer must not shift the
/// position clock by minutes.
const MAX_STREAM_LATENCY_HNS: i64 = 10_000_000;

/// Audible-time offset (ns) of the first frame written now to a stream holding `padding`
/// frames at `rate` Hz, plus the stream's own latency (`IAudioClient::GetStreamLatency`, in
/// 100 ns units; negative values count as 0, at most [`MAX_STREAM_LATENCY_HNS`]).
pub(crate) fn latency_from_padding(padding: u32, rate: u32, stream_latency_hns: i64) -> u64 {
    padding as u64 * 1_000_000_000 / rate.max(1) as u64
        + stream_latency_hns.clamp(0, MAX_STREAM_LATENCY_HNS) as u64 * 100
}

/// Audible-time offset (ns) of a period written on an exclusive event: one period (the
/// buffer playing now), or `GetStreamLatency` when that is larger (on an exclusive stream it
/// already includes the period plus the driver's hardware latency, so the two are not
/// added). Negative values count as 0, at most [`MAX_STREAM_LATENCY_HNS`].
pub(crate) fn exclusive_latency_ns(buffer_frames: u32, rate: u32, stream_latency_hns: i64) -> u64 {
    let period_ns = buffer_frames as u64 * 1_000_000_000 / rate.max(1) as u64;
    period_ns.max(stream_latency_hns.clamp(0, MAX_STREAM_LATENCY_HNS) as u64 * 100)
}

/// Whether an exclusive output running at `current` Hz must be reopened for a track at `next`
/// Hz: only when the rate differs and the device accepted that rate when it was probed.
/// (macOS device rate matching; the exclusive path uses [`needs_format_reopen`].)
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn needs_rate_reopen(current: u32, next: Option<u32>, supported: &[u32]) -> bool {
    next.is_some_and(|r| r != current && supported.contains(&r))
}

/// User-presentable meaning of the WASAPI HRESULTs an exclusive stream typically fails with.
pub(crate) fn describe_hresult(code: u32) -> Option<&'static str> {
    Some(match code {
        0x8889_000A => "the device is in use by another application",
        0x8889_000E => "exclusive mode is disabled for this device (Sound settings)",
        0x8889_0008 => "the device does not support the audio format",
        0x8889_0004 => "the device was removed or disabled",
        0x8889_0026 => "the device's audio resources were invalidated",
        0x8889_000F => "the audio endpoint could not be created",
        0x8889_0010 => "the Windows audio service is not running",
        0x8889_0016 | 0x8889_0019 => "the device rejected the buffer size",
        0x8889_0017 => "the audio engine exceeded its CPU budget",
        0x8007_0005 => "access to the device was denied",
        _ => return None,
    })
}

/// How the next output open should go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    /// Try exclusive first (falling back to shared on failure).
    Exclusive,
    /// Open the shared output directly. `Some(reason)`: exclusive was wanted and this reason
    /// has not been reported yet.
    Shared(Option<String>),
}

/// Fallback bookkeeping for exclusive mode (pure state machine; the engine thread feeds it).
#[derive(Debug, Default)]
pub(crate) struct ExclusivePolicy {
    last_reported: Option<String>,
    suppressed_until: Option<Instant>,
    suppress_reason: String,
    opened_at: Option<Instant>,
    last_failed_open: Option<Instant>,
}

impl ExclusivePolicy {
    /// What to do on the next open.
    pub(crate) fn plan(&mut self, want: bool, supported: bool, now: Instant) -> Plan {
        if !want {
            return Plan::Shared(None);
        }
        if !supported {
            return Plan::Shared(self.report(UNSUPPORTED_REASON));
        }
        if let Some(until) = self.suppressed_until {
            if now < until {
                let reason = self.suppress_reason.clone();
                return Plan::Shared(self.report(&reason));
            }
            self.suppressed_until = None;
        }
        Plan::Exclusive
    }

    /// An exclusive open failed (the caller falls back to shared). Returns the reason to
    /// report, unless it was the last one reported.
    pub(crate) fn open_failed(&mut self, reason: &str, now: Instant) -> Option<String> {
        self.opened_at = None;
        self.last_failed_open = Some(now);
        self.report(reason)
    }

    /// An exclusive stream is running.
    pub(crate) fn opened(&mut self, now: Instant) {
        self.opened_at = Some(now);
        self.last_failed_open = None;
        self.last_reported = None;
    }

    /// The running exclusive stream failed (error or stall). If it had only just been opened,
    /// exclusive mode is skipped for [`SUPPRESS_FOR`].
    pub(crate) fn stream_failed(&mut self, reason: &str, now: Instant) {
        if let Some(t) = self.opened_at.take() {
            if now.saturating_duration_since(t) < QUICK_FAILURE {
                self.suppressed_until = Some(now + SUPPRESS_FOR);
                self.suppress_reason =
                    format!("the exclusive stream failed right after starting ({reason})");
            }
        }
    }

    /// After a failed open (we are on the shared fallback), whether a track load may try
    /// exclusive again.
    pub(crate) fn retry_due(&self, now: Instant) -> bool {
        let suppressed = self.suppressed_until.is_some_and(|u| now < u);
        !suppressed
            && self
                .last_failed_open
                .is_some_and(|t| now.saturating_duration_since(t) >= RETRY_AFTER)
    }

    /// The user toggled exclusive mode: forget history so that the outcome is reported again.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    fn report(&mut self, reason: &str) -> Option<String> {
        if self.last_reported.as_deref() == Some(reason) {
            return None;
        }
        self.last_reported = Some(reason.to_string());
        Some(reason.to_string())
    }
}

#[cfg(windows)]
pub(crate) use imp::{open_exclusive, open_shared_raw, ExclusiveStream, SharedStream};

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use crossbeam_channel::{bounded, Receiver, Sender};
    use wasapi::{
        calculate_period_100ns, AudioClient, AudioClientProperties, AudioRenderClient, Device,
        DeviceEnumerator, Direction, Handle, SampleType, StreamCategory, StreamMode, StreamOption,
        WasapiError, WaveFormat,
    };

    use super::super::dither::{encode, DitherControl, SampleEncoding, Tpdf};
    use super::super::priority;
    use super::super::renderer::Renderer;
    use super::super::DeviceInfo;
    use super::{
        candidate_formats, choose_period_hns, describe_hresult, exclusive_latency_ns,
        latency_from_padding, period_ladder, probe_channels, retry_next_period, target_channels, SourceHint,
        COMMON_RATES,
    };

    /// Longest wait for the stream thread to set up / start the device.
    const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
    /// Event wait slice (also bounds how long dropping the stream waits for the thread).
    const WAIT_SLICE_MS: u32 = 200;
    /// No device event for this long: the stream is considered dead.
    const STALL_MS: u32 = 2000;
    const AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED: u32 = 0x8889_0019;
    /// Shortest buffer of the Raw shared stream.
    const SHARED_MIN_BUFFER_MS: u32 = 20;

    /// The stream thread of an exclusive or shared stream. Dropping it stops the device and
    /// joins the thread.
    struct StreamThread {
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl StreamThread {
        /// Gives up on a thread stuck in a driver call: it exits on its own later.
        fn detach(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.thread.take();
        }
    }

    impl Drop for StreamThread {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    /// A running exclusive stream. Dropping it stops the device and joins the thread.
    pub(crate) struct ExclusiveStream {
        _thread: StreamThread,
        /// (rate, channels) pairs the device accepted (with the negotiated encoding) when it
        /// was opened: [`COMMON_RATES`] x [`probe_channels`].
        pub(crate) supported: Vec<(u32, u16)>,
        /// Channel count of the device's mix format (what [`target_channels`] caps at).
        pub(crate) mix_channels: u16,
    }

    /// A running WASAPI shared stream (category Media, Raw when the device accepts it).
    /// Dropping it stops the device and joins the thread.
    pub(crate) struct SharedStream {
        _thread: StreamThread,
    }

    /// What the exclusive stream thread negotiated with the device.
    struct Negotiated {
        name: String,
        follows_default: bool,
        rate: u32,
        channels: u16,
        enc: SampleEncoding,
        buffer_frames: u32,
        /// `IAudioClient::GetStreamLatency` (100 ns units).
        stream_latency_hns: i64,
        supported: Vec<(u32, u16)>,
        mix_channels: u16,
    }

    /// What the shared stream thread opened.
    struct SharedNegotiated {
        name: String,
        follows_default: bool,
        rate: u32,
        channels: u16,
        buffer_frames: u32,
        stream_latency_hns: i64,
        /// The Raw option was accepted (system effects bypassed).
        raw: bool,
    }

    struct Params {
        preferred: Option<String>,
        buffer_ms: u32,
        source: SourceHint,
    }

    fn describe(e: &WasapiError) -> String {
        if let Some(code) = hresult(e) {
            if let Some(s) = describe_hresult(code) {
                return format!("{s} (0x{code:08X})");
            }
        }
        e.to_string()
    }

    fn hresult(e: &WasapiError) -> Option<u32> {
        match e {
            WasapiError::Windows(w) => Some(w.code().0 as u32),
            _ => None,
        }
    }

    /// Channels of the stream-thread handshake (see [`spawn_stream`]).
    struct ThreadEnds<N> {
        stop: Arc<AtomicBool>,
        setup_tx: Sender<Result<N, String>>,
        renderer_rx: Receiver<Renderer>,
        started_tx: Sender<Result<(), String>>,
    }

    /// Starts the stream thread `name` running `body` (with COM initialised for it), waits for
    /// its setup, builds the renderer from `make_renderer(rate, channels)` of the result and
    /// waits for the device to start. On error the reason is returned and nothing keeps the
    /// device.
    fn spawn_stream<N: Send + 'static>(
        name: &str,
        body: impl FnOnce(ThreadEnds<N>) + Send + 'static,
        rate_channels: impl Fn(&N) -> (u32, u16),
        make_renderer: &mut dyn FnMut(u32, u16) -> Renderer,
    ) -> Result<(StreamThread, N), String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (setup_tx, setup_rx) = bounded::<Result<N, String>>(1);
        let (renderer_tx, renderer_rx) = bounded::<Renderer>(1);
        let (started_tx, started_rx) = bounded::<Result<(), String>>(1);
        let ends = ThreadEnds {
            stop: stop.clone(),
            setup_tx,
            renderer_rx,
            started_tx,
        };
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                // COM is initialised for this thread only and every COM object lives and dies
                // in `body`, before CoUninitialize.
                let com_ok = wasapi::initialize_mta().is_ok();
                body(ends);
                if com_ok {
                    wasapi::deinitialize();
                }
            })
            .map_err(|e| format!("cannot start the audio thread {name}: {e}"))?;
        let mut stream = StreamThread {
            stop,
            thread: Some(thread),
        };
        let neg = match setup_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                stream.detach();
                return Err("the device did not answer in time".into());
            }
        };
        let (rate, channels) = rate_channels(&neg);
        let renderer = make_renderer(rate, channels);
        if renderer_tx.send(renderer).is_err() {
            return Err("the audio thread exited".into());
        }
        match started_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                stream.detach();
                return Err("the device did not start in time".into());
            }
        }
        Ok((stream, neg))
    }

    /// Opens `preferred` (or the default device) in exclusive mode and starts a stream driven
    /// by a renderer from `make_renderer(rate, channels)`. `source` describes the track about
    /// to play (format negotiation, see [`candidate_formats`]). On error the reason is
    /// returned (user-presentable) and nothing keeps the device.
    pub(crate) fn open_exclusive(
        preferred: Option<&str>,
        buffer_ms: u32,
        source: SourceHint,
        make_renderer: &mut dyn FnMut(u32, u16) -> Renderer,
        err_tx: Sender<String>,
        dither: &DitherControl,
    ) -> Result<(ExclusiveStream, DeviceInfo), String> {
        let params = Params {
            preferred: preferred.map(str::to_string),
            buffer_ms,
            source,
        };
        let thread_dither = dither.clone();
        let (thread, neg) = spawn_stream(
            "lrc-wasapi-exclusive",
            move |ends| exclusive_main(params, ends, err_tx, thread_dither),
            |n: &Negotiated| (n.rate, n.channels),
            make_renderer,
        )?;
        let bits = neg.enc.effective_bits();
        tracing::info!(
            "audio output (exclusive): {} {} Hz {} ch (mix {} ch) {}, buffer {} frames, \
             stream latency {:.1} ms",
            neg.name,
            neg.rate,
            neg.channels,
            neg.mix_channels,
            neg.enc.name(),
            neg.buffer_frames,
            neg.stream_latency_hns as f64 / 10_000.0
        );
        Ok((
            ExclusiveStream {
                _thread: thread,
                supported: neg.supported,
                mix_channels: neg.mix_channels,
            },
            DeviceInfo {
                name: neg.name,
                sample_rate: neg.rate,
                channels: neg.channels,
                sample_format: neg.enc.name().into(),
                buffer_frames: Some(neg.buffer_frames),
                follows_default: neg.follows_default,
                exclusive: true,
                dither: dither.armed(bits),
                ..Default::default()
            },
        ))
    }

    /// Opens `preferred` (or the default device) as an event-driven WASAPI shared stream of
    /// category Media with the Raw option (system effects bypassed). A device that refuses
    /// Raw gets a plain Media stream (`DeviceInfo::system_effects_bypassed` false). Fails
    /// (the caller uses cpal) when the mix format is not 32-bit float or the device cannot
    /// be opened.
    pub(crate) fn open_shared_raw(
        preferred: Option<&str>,
        buffer_ms: u32,
        make_renderer: &mut dyn FnMut(u32, u16) -> Renderer,
        err_tx: Sender<String>,
    ) -> Result<(SharedStream, DeviceInfo), String> {
        let params = Params {
            preferred: preferred.map(str::to_string),
            buffer_ms,
            source: SourceHint::default(),
        };
        let (thread, neg) = spawn_stream(
            "lrc-wasapi-shared",
            move |ends| shared_main(params, ends, err_tx),
            |n: &SharedNegotiated| (n.rate, n.channels),
            make_renderer,
        )?;
        tracing::info!(
            "audio output (shared, raw={}): {} {} Hz {} ch F32, buffer {} frames, stream \
             latency {:.1} ms",
            neg.raw,
            neg.name,
            neg.rate,
            neg.channels,
            neg.buffer_frames,
            neg.stream_latency_hns as f64 / 10_000.0
        );
        Ok((
            SharedStream { _thread: thread },
            DeviceInfo {
                name: neg.name,
                sample_rate: neg.rate,
                channels: neg.channels,
                sample_format: SampleEncoding::F32.name().into(),
                buffer_frames: Some(neg.buffer_frames),
                follows_default: neg.follows_default,
                exclusive: false,
                // Float output: never dithered (the engine's float samples are passed on).
                dither: false,
                system_effects_bypassed: neg.raw,
                ..Default::default()
            },
        ))
    }

    fn wave_format(enc: SampleEncoding, rate: u32, channels: u16) -> WaveFormat {
        let sample_type = if enc.is_float() {
            SampleType::Float
        } else {
            SampleType::Int
        };
        WaveFormat::new(
            enc.container_bits() as usize,
            enc.valid_bits() as usize,
            sample_type,
            rate as usize,
            channels as usize,
            None,
        )
    }

    /// Everything the render loop needs; created and used on the stream thread only.
    struct Opened<N> {
        client: AudioClient,
        render: AudioRenderClient,
        event: Handle,
        neg: N,
    }

    /// `preferred` (or the default device when it is `None` or missing), its friendly name and
    /// whether it follows the default device.
    fn select_device(
        preferred: Option<&str>,
        what: &str,
    ) -> Result<(Device, String, bool), String> {
        let err = |e: WasapiError| describe(&e);
        let enumerator = DeviceEnumerator::new().map_err(err)?;
        let default = || enumerator.get_default_device(Direction::Render);
        let (device, follows_default) = match preferred {
            Some(name) => match enumerator
                .get_device_collection(Direction::Render)
                .and_then(|c| c.get_device_with_name(name))
            {
                Ok(d) => (d, false),
                Err(_) => {
                    tracing::warn!(
                        "preferred output device {name:?} not found; {what} uses the default \
                         device"
                    );
                    (default().map_err(err)?, true)
                }
            },
            None => (default().map_err(err)?, true),
        };
        let name = device
            .get_friendlyname()
            .unwrap_or_else(|_| "<unknown device>".to_string());
        Ok((device, name, follows_default))
    }

    /// Initialises a fresh client of `device` in exclusive event mode with a period near
    /// `period_hns` (aligned to 128 bytes, which keeps Intel HDA and most other drivers
    /// happy). A driver answering `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED` gets the documented
    /// recovery: another fresh client with the aligned period it reported.
    fn init_exclusive(
        device: &Device,
        fmt: &WaveFormat,
        rate: u32,
        period_hns: i64,
    ) -> Result<AudioClient, WasapiError> {
        let mut client = device.get_iaudioclient()?;
        let period = client.calculate_aligned_period_near(period_hns, Some(128), fmt)?;
        let mode = StreamMode::EventsExclusive { period_hns: period };
        match client.initialize_client(fmt, Direction::Render, mode, None) {
            Ok(()) => Ok(client),
            Err(e) if hresult(&e) == Some(AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED) => {
                let frames = client.get_buffer_size()?;
                let aligned = calculate_period_100ns(frames as i64, rate as i64);
                let mut client = device.get_iaudioclient()?;
                let mode = StreamMode::EventsExclusive {
                    period_hns: aligned,
                };
                client.initialize_client(fmt, Direction::Render, mode, None)?;
                Ok(client)
            }
            Err(e) => Err(e),
        }
    }

    fn setup_exclusive(p: &Params) -> Result<Opened<Negotiated>, String> {
        let (device, name, follows_default) =
            select_device(p.preferred.as_deref(), "exclusive mode")?;
        let in_device = |e: WasapiError| format!("{name}: {}", describe(&e));
        let client = device.get_iaudioclient().map_err(in_device)?;
        let mix = client.get_mixformat().map_err(in_device)?;
        let mix_rate = mix.get_samplespersec();
        let mix_ch = mix.get_nchannels();
        let want_ch = target_channels(p.source.channels, mix_ch);

        let t0 = Instant::now();
        let candidates = candidate_formats(
            p.source.rate,
            mix_rate,
            want_ch,
            mix_ch,
            p.source.bits,
            p.source.is_float,
        );
        let mut tried = 0usize;
        let mut chosen = None;
        for (rate, ch, enc) in candidates {
            tried += 1;
            if let Ok(fmt) = client.is_supported_exclusive_with_quirks(&wave_format(enc, rate, ch))
            {
                chosen = Some((rate, ch, enc, fmt));
                break;
            }
        }
        tracing::debug!(
            "{name}: exclusive format negotiation took {:?} ({tried} formats tried)",
            t0.elapsed()
        );
        let Some((rate, channels, enc, fmt)) = chosen else {
            let chs = if want_ch == mix_ch {
                format!("{mix_ch}")
            } else {
                format!("{want_ch} or {mix_ch}")
            };
            return Err(format!(
                "{name}: the device does not support {} Hz (or its rate family) / {mix_rate} Hz \
                 with {chs} channels in exclusive mode",
                p.source.rate.unwrap_or(mix_rate)
            ));
        };
        // Which (rate, channels) a later track may reopen at (see `needs_format_reopen`).
        let t1 = Instant::now();
        let mut supported = Vec::with_capacity(COMMON_RATES.len() * 3);
        for c in probe_channels(want_ch, mix_ch) {
            for r in COMMON_RATES {
                if (r, c) == (rate, channels)
                    || client
                        .is_supported_exclusive_with_quirks(&wave_format(enc, r, c))
                        .is_ok()
                {
                    supported.push((r, c));
                }
            }
        }
        if !supported.contains(&(rate, channels)) {
            supported.push((rate, channels));
        }
        tracing::debug!(
            "{name}: exclusive format probe took {:?}: {supported:?}",
            t1.elapsed()
        );

        let (default_period, min_period) = client.get_device_period().map_err(in_device)?;
        // The probing client is never initialised: every attempt below uses a fresh one (a
        // client that failed Initialize cannot be reused).
        drop(client);
        let ladder = period_ladder(
            choose_period_hns(default_period, min_period, p.buffer_ms),
            choose_period_hns(default_period, min_period, 0),
        );
        let mut client = None;
        for (i, &period) in ladder.iter().enumerate() {
            match init_exclusive(&device, &fmt, rate, period) {
                Ok(c) => {
                    client = Some(c);
                    break;
                }
                Err(e) if i + 1 < ladder.len() && hresult(&e).is_some_and(retry_next_period) => {
                    tracing::debug!(
                        "{name}: exclusive period {period} hns refused ({}); trying {} hns",
                        describe(&e),
                        ladder[i + 1]
                    );
                }
                Err(e) => return Err(in_device(e)),
            }
        }
        let Some(client) = client else {
            return Err(format!("{name}: the device rejected every buffer size"));
        };
        let event = client.set_get_eventhandle().map_err(in_device)?;
        let buffer_frames = client.get_buffer_size().map_err(in_device)?;
        let stream_latency_hns = client.get_stream_latency().unwrap_or(0);
        let render = client.get_audiorenderclient().map_err(in_device)?;
        Ok(Opened {
            client,
            render,
            event,
            neg: Negotiated {
                name,
                follows_default,
                rate,
                channels,
                enc,
                buffer_frames,
                stream_latency_hns,
                supported,
                mix_channels: mix_ch,
            },
        })
    }

    fn setup_shared_raw(p: &Params) -> Result<Opened<SharedNegotiated>, String> {
        let (device, name, follows_default) =
            select_device(p.preferred.as_deref(), "the Raw shared output")?;
        let in_device = |e: WasapiError| format!("{name}: {}", describe(&e));
        let mode = StreamMode::EventsShared {
            autoconvert: false,
            buffer_duration_hns: p.buffer_ms.max(SHARED_MIN_BUFFER_MS) as i64 * 10_000,
        };
        // One attempt on a fresh client: the stream properties go first, because the mix
        // format a shared stream must use can depend on them (the Raw processing mode may
        // run at another format than the default one).
        let attempt = |raw: bool| -> Result<(AudioClient, WaveFormat), String> {
            let mut client = device.get_iaudioclient().map_err(in_device)?;
            let props = AudioClientProperties::new().set_category(StreamCategory::Media);
            if raw {
                client
                    .set_properties(props.set_option(StreamOption::Raw))
                    .map_err(in_device)?;
            } else if let Err(e) = client.set_properties(props) {
                tracing::debug!(
                    "{name}: cannot set the Media stream category: {}",
                    describe(&e)
                );
            }
            let mix = client.get_mixformat().map_err(in_device)?;
            let is_f32 = matches!(mix.get_subformat(), Ok(SampleType::Float))
                && mix.get_bitspersample() == 32;
            if !is_f32 {
                return Err(format!(
                    "{name}: the shared mix format is not 32-bit float ({} bit)",
                    mix.get_bitspersample()
                ));
            }
            client
                .initialize_client(&mix, Direction::Render, mode, None)
                .map_err(in_device)?;
            Ok((client, mix))
        };
        // A client whose SetClientProperties or Initialize failed is not reused.
        let (client, mix, raw) = match attempt(true) {
            Ok((client, mix)) => (client, mix, true),
            Err(e) => {
                tracing::info!("the Raw stream option was refused ({e}); system effects stay on");
                let (client, mix) = attempt(false)?;
                (client, mix, false)
            }
        };
        let event = client.set_get_eventhandle().map_err(in_device)?;
        let buffer_frames = client.get_buffer_size().map_err(in_device)?;
        let stream_latency_hns = client.get_stream_latency().unwrap_or(0);
        let render = client.get_audiorenderclient().map_err(in_device)?;
        Ok(Opened {
            client,
            render,
            event,
            neg: SharedNegotiated {
                name,
                follows_default,
                rate: mix.get_samplespersec(),
                channels: mix.get_nchannels(),
                buffer_frames,
                stream_latency_hns,
                raw,
            },
        })
    }

    /// Per-stream buffers and state of the exclusive render loop (allocated before the loop
    /// starts).
    struct Loop {
        renderer: Renderer,
        dither: DitherControl,
        tpdf: Tpdf,
        enc: SampleEncoding,
        floats: Vec<f32>,
        bytes: Vec<u8>,
        latency_ns: u64,
    }

    impl Loop {
        /// Renders one device period and hands it to the device.
        fn fill(&mut self, render: &AudioRenderClient) -> Result<(), WasapiError> {
            self.renderer.render(&mut self.floats, self.latency_ns);
            let on = self.dither.active(self.enc.effective_bits());
            encode(self.enc, &self.floats, &mut self.bytes, &mut self.tpdf, on);
            render.write_to_device(&self.bytes, None)
        }
    }

    /// Waits for the next device event. `Ok(false)`: the wait slice elapsed (call again);
    /// `Err`: no event for [`STALL_MS`] (reported on `err_tx` as `what`).
    fn wait_event(
        event: &Handle,
        waited_ms: &mut u32,
        err_tx: &Sender<String>,
        what: &str,
    ) -> Result<bool, ()> {
        if event.wait_for_event(WAIT_SLICE_MS).is_err() {
            *waited_ms = waited_ms.saturating_add(WAIT_SLICE_MS);
            if *waited_ms >= STALL_MS {
                let _ = err_tx.try_send(format!("{what} stopped responding"));
                return Err(());
            }
            return Ok(false);
        }
        *waited_ms = 0;
        Ok(true)
    }

    fn exclusive_main(
        params: Params,
        ends: ThreadEnds<Negotiated>,
        err_tx: Sender<String>,
        dither: DitherControl,
    ) {
        let ThreadEnds {
            stop,
            setup_tx,
            renderer_rx,
            started_tx,
        } = ends;
        let dev = match setup_exclusive(&params) {
            Ok(d) => d,
            Err(e) => {
                let _ = setup_tx.send(Err(e));
                return;
            }
        };
        let Opened {
            client,
            render,
            event,
            neg,
        } = dev;
        let frames = neg.buffer_frames as usize;
        let ch = neg.channels as usize;
        let rate = neg.rate;
        let enc = neg.enc;
        // The period we fill is played after the one the device is playing now (the stream
        // latency, when larger, already includes that period: see `exclusive_latency_ns`).
        let latency_ns = exclusive_latency_ns(neg.buffer_frames, rate, neg.stream_latency_hns);
        let _ = setup_tx.send(Ok(neg));
        // The engine gave up (timeout) or failed to build a renderer: release the device.
        let Ok(renderer) = renderer_rx.recv() else {
            return;
        };
        let _prio = priority::promote_audio_thread();
        let mut lp = Loop {
            renderer,
            dither,
            tpdf: Tpdf::seeded_from_clock(),
            enc,
            floats: vec![0.0; frames * ch],
            bytes: vec![0; frames * ch * enc.bytes()],
            latency_ns,
        };
        // Prefill before starting, as WASAPI requires for exclusive event-driven streams.
        if let Err(e) = lp.fill(&render) {
            let _ = started_tx.send(Err(describe(&e)));
            return;
        }
        if let Err(e) = client.start_stream() {
            let _ = started_tx.send(Err(describe(&e)));
            return;
        }
        let _ = started_tx.send(Ok(()));
        let mut waited_ms = 0u32;
        while !stop.load(Ordering::Acquire) {
            match wait_event(&event, &mut waited_ms, &err_tx, "exclusive stream") {
                Ok(true) => {}
                Ok(false) => continue,
                Err(()) => break,
            }
            if stop.load(Ordering::Acquire) {
                break;
            }
            if let Err(e) = lp.fill(&render) {
                let _ = err_tx.try_send(format!("exclusive output: {}", describe(&e)));
                break;
            }
        }
        let _ = client.stop_stream();
        // `lp` (the renderer) and `_prio` drop here, on this thread.
    }

    /// Per-stream buffers and state of the shared render loop (allocated before the loop
    /// starts; each event fills only the free part of the buffer).
    struct SharedLoop {
        renderer: Renderer,
        tpdf: Tpdf,
        floats: Vec<f32>,
        bytes: Vec<u8>,
        ch: usize,
        buffer_frames: u32,
        rate: u32,
        stream_latency_hns: i64,
    }

    impl SharedLoop {
        /// Renders the free space of the device buffer (nothing when it is full) and hands it
        /// to the device. Float output, never dithered.
        fn fill(
            &mut self,
            client: &AudioClient,
            render: &AudioRenderClient,
        ) -> Result<(), WasapiError> {
            let padding = client.get_current_padding()?.min(self.buffer_frames);
            let avail = (self.buffer_frames - padding) as usize;
            if avail == 0 {
                return Ok(());
            }
            let n = avail * self.ch;
            let latency_ns = latency_from_padding(padding, self.rate, self.stream_latency_hns);
            self.renderer.render(&mut self.floats[..n], latency_ns);
            encode(
                SampleEncoding::F32,
                &self.floats[..n],
                &mut self.bytes[..n * 4],
                &mut self.tpdf,
                false,
            );
            render.write_to_device(&self.bytes[..n * 4], None)
        }
    }

    fn shared_main(params: Params, ends: ThreadEnds<SharedNegotiated>, err_tx: Sender<String>) {
        let ThreadEnds {
            stop,
            setup_tx,
            renderer_rx,
            started_tx,
        } = ends;
        let dev = match setup_shared_raw(&params) {
            Ok(d) => d,
            Err(e) => {
                let _ = setup_tx.send(Err(e));
                return;
            }
        };
        let Opened {
            client,
            render,
            event,
            neg,
        } = dev;
        let frames = neg.buffer_frames as usize;
        let ch = (neg.channels as usize).max(1);
        let (rate, buffer_frames, stream_latency_hns) =
            (neg.rate, neg.buffer_frames, neg.stream_latency_hns);
        let _ = setup_tx.send(Ok(neg));
        let Ok(renderer) = renderer_rx.recv() else {
            return;
        };
        let _prio = priority::promote_audio_thread();
        let mut lp = SharedLoop {
            renderer,
            tpdf: Tpdf::seeded_from_clock(),
            floats: vec![0.0; frames * ch],
            bytes: vec![0; frames * ch * 4],
            ch,
            buffer_frames,
            rate,
            stream_latency_hns,
        };
        // Prefill the whole (empty) buffer before starting.
        if let Err(e) = lp.fill(&client, &render) {
            let _ = started_tx.send(Err(describe(&e)));
            return;
        }
        if let Err(e) = client.start_stream() {
            let _ = started_tx.send(Err(describe(&e)));
            return;
        }
        let _ = started_tx.send(Ok(()));
        let mut waited_ms = 0u32;
        while !stop.load(Ordering::Acquire) {
            match wait_event(&event, &mut waited_ms, &err_tx, "shared output") {
                Ok(true) => {}
                Ok(false) => continue,
                Err(()) => break,
            }
            if stop.load(Ordering::Acquire) {
                break;
            }
            if let Err(e) = lp.fill(&client, &render) {
                let _ = err_tx.try_send(format!("shared output: {}", describe(&e)));
                break;
            }
        }
        let _ = client.stop_stream();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The distinct rates of `candidate_formats`, in order.
    fn rates(c: &[(u32, u16, SampleEncoding)]) -> Vec<u32> {
        let mut v: Vec<u32> = Vec::new();
        for (r, _, _) in c {
            if v.last() != Some(r) {
                assert!(!v.contains(r), "rate {r} tried twice");
                v.push(*r);
            }
        }
        v
    }

    fn pos(c: &[(u32, u16, SampleEncoding)], want: (u32, u16, SampleEncoding)) -> usize {
        c.iter().position(|x| *x == want).expect("candidate")
    }

    #[test]
    fn negotiation_prefers_source_rate_then_mix_rate_and_deep_integer_formats() {
        use SampleEncoding as E;
        // 16-bit stereo source on a stereo mix: today's order (I16 before F32).
        let c = candidate_formats(Some(44_100), 48_000, 2, 2, Some(16), false);
        let want: Vec<(u32, u16, SampleEncoding)> = [44_100, 48_000]
            .into_iter()
            .flat_map(|r| {
                [E::I32, E::I24In32, E::I24, E::I16, E::F32]
                    .into_iter()
                    .map(move |e| (r, 2, e))
            })
            .collect();
        assert_eq!(c, want);
        // Same rate twice, unknown source rate, or a zero rate: tried once.
        assert_eq!(
            candidate_formats(Some(48_000), 48_000, 2, 2, None, false).len(),
            5
        );
        assert_eq!(candidate_formats(None, 48_000, 2, 2, None, false).len(), 5);
        assert_eq!(
            candidate_formats(Some(0), 48_000, 2, 2, None, false)[0],
            (48_000, 2, E::I32)
        );
    }

    #[test]
    fn negotiation_falls_back_within_the_rate_family_before_the_mix_rate() {
        use SampleEncoding as E;
        let c = candidate_formats(Some(176_400), 48_000, 2, 2, Some(24), false);
        assert_eq!(rates(&c), [176_400, 88_200, 44_100, 48_000]);
        // 24-bit source: F32 before I16 at every rate.
        for r in [176_400, 88_200, 44_100, 48_000] {
            assert!(pos(&c, (r, 2, E::F32)) < pos(&c, (r, 2, E::I16)), "{r}");
        }
        // Below 44.1k: the smallest family rate above it, then the mix rate.
        let c = candidate_formats(Some(22_050), 48_000, 2, 2, Some(16), false);
        assert_eq!(rates(&c), [22_050, 44_100, 48_000]);
        let c = candidate_formats(Some(24_000), 44_100, 2, 2, Some(16), false);
        assert_eq!(rates(&c), [24_000, 48_000, 44_100]);
        // 16k has no power-of-two relative among the common rates (48k is 3x).
        let c = candidate_formats(Some(16_000), 44_100, 2, 2, Some(16), false);
        assert_eq!(rates(&c), [16_000, 44_100]);
        // Higher family rates are not added for 44.1k and up.
        let c = candidate_formats(Some(44_100), 48_000, 2, 2, Some(16), false);
        assert_eq!(rates(&c), [44_100, 48_000]);
        let c = candidate_formats(Some(96_000), 44_100, 2, 2, Some(24), false);
        assert_eq!(rates(&c), [96_000, 48_000, 44_100]);
        // 384k: every lower family rate, highest first; the mix rate already in the list.
        let c = candidate_formats(Some(384_000), 48_000, 2, 2, Some(24), false);
        assert_eq!(rates(&c), [384_000, 192_000, 96_000, 48_000]);
        // An odd rate has no family: source, then mix.
        let c = candidate_formats(Some(50_000), 48_000, 2, 2, Some(16), false);
        assert_eq!(rates(&c), [50_000, 48_000]);
    }

    #[test]
    fn encoding_order_depends_on_the_source_depth() {
        use SampleEncoding as E;
        let shallow = [E::I32, E::I24In32, E::I24, E::I16, E::F32];
        let deep = [E::I32, E::I24In32, E::I24, E::F32, E::I16];
        assert_eq!(encoding_preference(Some(16), false), shallow);
        assert_eq!(encoding_preference(Some(8), false), shallow);
        assert_eq!(encoding_preference(None, false), shallow);
        assert_eq!(encoding_preference(Some(24), false), deep);
        assert_eq!(encoding_preference(Some(32), false), deep);
        assert_eq!(encoding_preference(None, true), deep);
        assert_eq!(encoding_preference(Some(16), true), deep);
        // Integer formats always come first.
        for (bits, float) in [
            (Some(16), false),
            (Some(24), false),
            (None, true),
            (None, false),
        ] {
            let p = encoding_preference(bits, float);
            assert_eq!(&p[..3], &[E::I32, E::I24In32, E::I24], "{bits:?} {float}");
        }
        // Through candidate_formats.
        let c = candidate_formats(Some(44_100), 48_000, 2, 2, Some(16), false);
        assert!(pos(&c, (44_100, 2, E::I16)) < pos(&c, (44_100, 2, E::F32)));
        let c = candidate_formats(Some(44_100), 48_000, 2, 2, None, true);
        assert!(pos(&c, (44_100, 2, E::F32)) < pos(&c, (44_100, 2, E::I16)));
        assert!(source_is_float("pcm_f32le") && source_is_float("mp3") && source_is_float("opus"));
        assert!(
            !source_is_float("flac") && !source_is_float("pcm_s24le") && !source_is_float("alac")
        );
    }

    #[test]
    fn channels_follow_the_source_within_the_mix_format() {
        assert_eq!(target_channels(Some(1), 2), 2, "mono -> stereo");
        assert_eq!(target_channels(Some(1), 6), 2, "mono -> stereo on 5.1");
        assert_eq!(target_channels(None, 6), 2, "unknown -> stereo");
        assert_eq!(
            target_channels(Some(6), 2),
            2,
            "5.1 on a stereo mix stays 2"
        );
        assert_eq!(
            target_channels(Some(2), 6),
            2,
            "stereo on a 5.1 mix opens 2"
        );
        assert_eq!(target_channels(Some(6), 8), 6);
        assert_eq!(target_channels(Some(8), 6), 6);
        assert_eq!(target_channels(Some(1), 1), 1, "mono endpoint");
        assert_eq!(target_channels(None, 0), 1, "broken mix format");
        // Per rate: the wanted count, then the mix count; each with all encodings.
        let c = candidate_formats(Some(44_100), 48_000, 2, 6, Some(16), false);
        assert_eq!(c.len(), 2 * 2 * 5);
        let chans: Vec<u16> = c.iter().filter(|x| x.0 == 44_100).map(|x| x.1).collect();
        assert_eq!(chans, [2, 2, 2, 2, 2, 6, 6, 6, 6, 6]);
        assert_eq!(c[10].0, 48_000);
        // want == mix: tried once.
        assert_eq!(
            candidate_formats(Some(44_100), 48_000, 6, 6, None, false).len(),
            2 * 5
        );
        // Probed for reopen decisions: opened, mix and stereo, deduplicated.
        assert_eq!(probe_channels(2, 2), [2]);
        assert_eq!(probe_channels(2, 6), [2, 6]);
        assert_eq!(probe_channels(6, 6), [6, 2]);
        assert_eq!(probe_channels(1, 1), [1]);
    }

    #[test]
    fn format_reopen_only_for_supported_different_pairs() {
        let sup = [
            (44_100, 2),
            (48_000, 2),
            (96_000, 2),
            (44_100, 6),
            (48_000, 6),
        ];
        // Same pair (or unknown rate at the same channel count): stay.
        assert!(!needs_format_reopen(48_000, 2, Some(48_000), 2, &sup));
        assert!(!needs_format_reopen(48_000, 2, None, 2, &sup));
        // Rate change to a supported rate.
        assert!(needs_format_reopen(48_000, 2, Some(44_100), 2, &sup));
        // Rejected rate (88.2k): converted into the running stream (gapless).
        assert!(!needs_format_reopen(48_000, 2, Some(88_200), 2, &sup));
        // Channel change: stereo -> 5.1 at the same rate, and back.
        assert!(needs_format_reopen(48_000, 2, Some(48_000), 6, &sup));
        assert!(needs_format_reopen(48_000, 6, Some(48_000), 2, &sup));
        assert!(needs_format_reopen(48_000, 6, None, 2, &sup));
        // 5.1 at 96k was not accepted: no reopen.
        assert!(!needs_format_reopen(48_000, 2, Some(96_000), 6, &sup));
        // Nothing probed: never.
        assert!(!needs_format_reopen(48_000, 2, Some(44_100), 2, &[]));
    }

    #[test]
    fn period_is_half_the_buffer_between_device_default_and_cap() {
        // 10 ms default, 3 ms minimum.
        assert_eq!(choose_period_hns(100_000, 30_000, 50), 250_000);
        assert_eq!(choose_period_hns(100_000, 30_000, 5), 100_000);
        assert_eq!(choose_period_hns(100_000, 30_000, 1), 100_000);
        assert_eq!(choose_period_hns(100_000, 30_000, 0), 100_000);
        // Capped at 100 ms.
        assert_eq!(choose_period_hns(30_000, 30_000, 1000), 1_000_000);
        assert_eq!(
            choose_period_hns(100_000, 30_000, u32::MAX / 20_000),
            1_000_000
        );
        // A driver default above the cap wins (and does not panic).
        assert_eq!(choose_period_hns(2_000_000, 30_000, 50), 2_000_000);
        // Broken driver answers.
        assert_eq!(choose_period_hns(0, 30_000, 50), 250_000);
        assert_eq!(choose_period_hns(0, 0, 0), 1);
        assert_eq!(choose_period_hns(100_000, 300_000, 50), 300_000);
    }

    #[test]
    fn period_ladder_retries_the_default_on_buffer_errors() {
        assert_eq!(period_ladder(250_000, 100_000), [250_000, 100_000]);
        assert_eq!(period_ladder(100_000, 100_000), [100_000]);
        assert!(retry_next_period(0x8889_0016));
        assert!(retry_next_period(0x8007_0057));
        assert!(retry_next_period(0x8007_000E), "E_OUTOFMEMORY");
        assert!(retry_next_period(0x8889_000F), "endpoint create failed");
        assert!(!retry_next_period(0x8889_000A), "device in use");
        assert!(!retry_next_period(0x8889_0008), "format");
        assert!(
            !retry_next_period(0x8889_0019),
            "realigned inside the attempt"
        );
    }

    #[test]
    fn exclusive_latency_counts_the_period_once() {
        // No stream latency reported: the period.
        assert_eq!(exclusive_latency_ns(1200, 48_000, 0), 25_000_000);
        // Period + hardware, as reported by GetStreamLatency.
        assert_eq!(exclusive_latency_ns(1200, 48_000, 256_000), 25_600_000);
        // A smaller stream latency is ignored.
        assert_eq!(exclusive_latency_ns(480, 48_000, 30_000), 10_000_000);
        // Negative / bogus values.
        assert_eq!(exclusive_latency_ns(480, 48_000, -5), 10_000_000);
        assert_eq!(exclusive_latency_ns(480, 48_000, i64::MAX), 1_000_000_000);
    }

    #[test]
    fn latency_from_padding_adds_the_stream_latency() {
        assert_eq!(latency_from_padding(0, 48_000, 0), 0);
        assert_eq!(latency_from_padding(480, 48_000, 0), 10_000_000);
        // 441 frames at 44.1k (10 ms) + 3 ms stream latency.
        assert_eq!(latency_from_padding(441, 44_100, 30_000), 13_000_000);
        // Negative / bogus stream latency; zero rate.
        assert_eq!(latency_from_padding(480, 48_000, -5), 10_000_000);
        assert_eq!(latency_from_padding(0, 48_000, i64::MAX), 1_000_000_000);
        assert_eq!(latency_from_padding(10, 0, 0), 10_000_000_000);
    }

    #[test]
    fn rate_reopen_only_for_supported_different_rates() {
        let rates = [44_100, 48_000, 96_000];
        assert!(needs_rate_reopen(48_000, Some(44_100), &rates));
        assert!(!needs_rate_reopen(48_000, Some(48_000), &rates));
        // 88.2k was rejected by the device: reopening would land on the same rate again.
        assert!(!needs_rate_reopen(48_000, Some(88_200), &rates));
        assert!(!needs_rate_reopen(48_000, None, &rates));
    }

    #[test]
    fn hresults_are_described() {
        assert_eq!(
            describe_hresult(0x8889_000A),
            Some("the device is in use by another application")
        );
        assert!(describe_hresult(0x8889_0004).is_some());
        assert!(describe_hresult(0x8889_0008).is_some());
        assert!(describe_hresult(0x8889_000E).is_some());
        assert_eq!(describe_hresult(0x8000_4005), None);
    }

    #[test]
    fn policy_plans_shared_when_not_wanted_or_unsupported_and_reports_once() {
        let now = Instant::now();
        let mut p = ExclusivePolicy::default();
        assert_eq!(p.plan(false, true, now), Plan::Shared(None));
        assert_eq!(
            p.plan(true, false, now),
            Plan::Shared(Some(UNSUPPORTED_REASON.to_string()))
        );
        // Same reason again (e.g. the next device reopen): not reported twice.
        assert_eq!(p.plan(true, false, now), Plan::Shared(None));
        // Toggling the setting reports it again.
        p.reset();
        assert_eq!(
            p.plan(true, false, now),
            Plan::Shared(Some(UNSUPPORTED_REASON.to_string()))
        );
        assert_eq!(p.plan(true, true, now), Plan::Exclusive);
    }

    #[test]
    fn policy_falls_back_on_open_failure_and_retries_later() {
        let t0 = Instant::now();
        let mut p = ExclusivePolicy::default();
        assert_eq!(p.plan(true, true, t0), Plan::Exclusive);
        let busy = "the device is in use by another application";
        assert_eq!(p.open_failed(busy, t0), Some(busy.to_string()));
        // Still exclusive on the next reopen (cheap to try), but not reported again.
        assert_eq!(p.plan(true, true, t0), Plan::Exclusive);
        assert_eq!(p.open_failed(busy, t0), None);
        // A different reason is news.
        assert!(p.open_failed("format", t0).is_some());
        // Loads retry only after RETRY_AFTER.
        assert!(!p.retry_due(t0 + Duration::from_secs(1)));
        assert!(p.retry_due(t0 + RETRY_AFTER));
        // Success clears the failure history: a later failure is reported again.
        p.opened(t0 + RETRY_AFTER);
        assert!(!p.retry_due(t0 + RETRY_AFTER * 3));
        assert_eq!(
            p.open_failed(busy, t0 + RETRY_AFTER * 3),
            Some(busy.to_string())
        );
    }

    #[test]
    fn policy_suppresses_exclusive_after_a_stream_dies_right_away() {
        let t0 = Instant::now();
        let mut p = ExclusivePolicy::default();
        p.opened(t0);
        p.stream_failed("the device was removed", t0 + Duration::from_secs(1));
        let t1 = t0 + Duration::from_secs(2);
        match p.plan(true, true, t1) {
            Plan::Shared(Some(r)) => assert!(r.contains("the device was removed"), "{r}"),
            other => panic!("expected a reported shared fallback, got {other:?}"),
        }
        assert_eq!(p.plan(true, true, t1), Plan::Shared(None));
        assert!(!p.retry_due(t1 + RETRY_AFTER));
        // Suppression ends.
        assert_eq!(p.plan(true, true, t1 + SUPPRESS_FOR), Plan::Exclusive);

        // A stream that ran for a while and then failed (e.g. unplugged) is retried at once.
        let mut p = ExclusivePolicy::default();
        p.opened(t0);
        p.stream_failed("the device was removed", t0 + QUICK_FAILURE * 2);
        assert_eq!(p.plan(true, true, t0 + QUICK_FAILURE * 2), Plan::Exclusive);
        // A failure without a recorded open (stream already replaced) changes nothing.
        let mut p = ExclusivePolicy::default();
        p.stream_failed("x", t0);
        assert_eq!(p.plan(true, true, t0), Plan::Exclusive);
    }

    /// Engine level (no device needed): on this OS exclusive mode is reported unavailable,
    /// every time the user asks for it, and playback state is untouched.
    #[cfg(not(windows))]
    #[test]
    fn set_exclusive_reports_unsupported_os() {
        use super::super::{AudioEngine, EngineConfig, EngineEvent, OutputMode};
        let engine = AudioEngine::new(EngineConfig {
            output: OutputMode::Manual {
                sample_rate: 48_000,
                channels: 2,
            },
            ..Default::default()
        })
        .unwrap();
        let unavailable = |engine: &AudioEngine| {
            engine.sync();
            let mut reasons = Vec::new();
            while let Some(ev) = engine.try_recv_event() {
                if let EngineEvent::ExclusiveUnavailable { reason } = ev {
                    reasons.push(reason);
                }
            }
            reasons
        };
        let _ = unavailable(&engine);
        engine.set_exclusive(true);
        assert_eq!(unavailable(&engine), vec![UNSUPPORTED_REASON.to_string()]);
        engine.set_exclusive(true);
        assert_eq!(unavailable(&engine), vec![UNSUPPORTED_REASON.to_string()]);
        engine.set_exclusive(false);
        assert!(unavailable(&engine).is_empty());
        let dev = engine.snapshot().device.expect("manual output");
        assert!(!dev.exclusive && !dev.dither);
    }

    /// Engine level: the WASAPI Raw option changes nothing on this OS (no reopen, no
    /// "bypassed" claim).
    #[cfg(not(windows))]
    #[test]
    fn bypass_system_effects_is_ignored_on_this_os() {
        use super::super::{AudioEngine, EngineConfig, EngineEvent, OutputMode};
        let engine = AudioEngine::new(EngineConfig {
            output: OutputMode::Manual {
                sample_rate: 48_000,
                channels: 2,
            },
            bypass_system_effects: true,
            ..Default::default()
        })
        .unwrap();
        engine.sync();
        while engine.try_recv_event().is_some() {}
        let before = engine.snapshot().device.expect("manual output");
        assert!(!before.system_effects_bypassed);
        engine.set_bypass_system_effects(false);
        engine.set_bypass_system_effects(true);
        engine.sync();
        let mut reopened = false;
        while let Some(ev) = engine.try_recv_event() {
            reopened |= matches!(ev, EngineEvent::DeviceChanged { .. });
        }
        assert!(!reopened, "no output reopen");
        assert_eq!(engine.snapshot().device, Some(before));
    }
}
