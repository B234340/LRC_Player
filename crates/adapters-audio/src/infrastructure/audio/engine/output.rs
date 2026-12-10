//! cpal output: device selection, stream configuration (fixed ~50 ms buffer), sample-format
//! conversion without allocation, callback-thread priority promotion.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_channel::Sender;

use super::dither::{format_ditherable, quantize, DitherControl, Tpdf};
#[cfg(target_os = "macos")]
use super::output_coreaudio;
use super::output_coreaudio::DeviceRestore;
use super::priority;
use super::renderer::Renderer;
use super::DeviceInfo;

/// cpal's default host is ALSA on these targets. ALSA's "default device" is the constant
/// `default` PCM (the sound server, if any, follows the system default by itself), so polling
/// it for changes is pointless, and probing devices means opening PCMs, which is expensive
/// (config re-evaluation, sound-server connections, stderr noise on failure).
pub(crate) const ALSA_HOST: bool = cfg!(any(
    target_os = "linux",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "netbsd"
));

/// Names of all output devices of the default host.
///
/// On ALSA the names come from the ALSA name hints (playback-capable PCMs), which needs no
/// PCM to be opened; cpal's enumeration would open every PCM of the system, twice.
pub(crate) fn output_device_names() -> Vec<String> {
    #[cfg(any(
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd"
    ))]
    {
        alsa_hint_names()
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd"
    )))]
    {
        let host = cpal::default_host();
        match host.output_devices() {
            Ok(devs) => devs.filter_map(|d| d.name().ok()).collect(),
            Err(_) => Vec::new(),
        }
    }
}

/// Playback-capable PCM names from the ALSA configuration/card hints (the same names cpal
/// reports, minus `null`), without opening any PCM.
#[cfg(any(
    target_os = "linux",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "netbsd"
))]
fn alsa_hint_names() -> Vec<String> {
    let Ok(hints) = alsa::device_name::HintIter::new_str(None, "pcm") else {
        return Vec::new();
    };
    let mut names: Vec<String> = Vec::new();
    for hint in hints {
        let Some(name) = hint.name else { continue };
        if name == "null" || hint.direction == Some(alsa::Direction::Capture) {
            continue;
        }
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// Whether `name` is currently a known output device (cheap on every host: on ALSA it reads
/// name hints only).
pub(crate) fn output_device_exists(name: &str) -> bool {
    output_device_names().iter().any(|n| n == name)
}

/// Name of the current system default output device.
pub(crate) fn default_output_device_name() -> Option<String> {
    cpal::default_host()
        .default_output_device()
        .and_then(|d| d.name().ok())
}

/// Conversion from the renderer's f32 to a device sample type (rounded, clamped, optionally
/// dithered). Integer scales are 2^(bits-1), the inverse of symphonia's int -> f32 conversion,
/// so undithered integer sources round-trip bit-exactly.
trait OutSample: cpal::SizedSample + Send + 'static {
    /// Integer resolution (`None` for float formats).
    const BITS: Option<u32>;
    /// `noise_lsb` is TPDF dither in LSB units (0.0 when not dithering).
    fn from_f32(v: f32, noise_lsb: f64) -> Self;
}

impl OutSample for f32 {
    const BITS: Option<u32> = None;
    #[inline]
    fn from_f32(v: f32, _: f64) -> Self {
        v
    }
}
impl OutSample for f64 {
    const BITS: Option<u32> = None;
    #[inline]
    fn from_f32(v: f32, _: f64) -> Self {
        v as f64
    }
}
impl OutSample for i16 {
    const BITS: Option<u32> = Some(16);
    #[inline]
    fn from_f32(v: f32, noise_lsb: f64) -> Self {
        quantize(v, 16, noise_lsb) as i16
    }
}
impl OutSample for i32 {
    const BITS: Option<u32> = Some(32);
    #[inline]
    fn from_f32(v: f32, noise_lsb: f64) -> Self {
        quantize(v, 32, noise_lsb)
    }
}
impl OutSample for u16 {
    const BITS: Option<u32> = Some(16);
    #[inline]
    fn from_f32(v: f32, noise_lsb: f64) -> Self {
        (quantize(v, 16, noise_lsb) + 32768) as u16
    }
}
impl OutSample for i8 {
    const BITS: Option<u32> = Some(8);
    #[inline]
    fn from_f32(v: f32, noise_lsb: f64) -> Self {
        quantize(v, 8, noise_lsb) as i8
    }
}
impl OutSample for u8 {
    const BITS: Option<u32> = Some(8);
    #[inline]
    fn from_f32(v: f32, noise_lsb: f64) -> Self {
        (quantize(v, 8, noise_lsb) + 128) as u8
    }
}

/// Integer resolution of a `DeviceInfo::sample_format` name (cpal's `SampleFormat` debug
/// names and the exclusive output's names); `None` for float or unknown formats.
pub(crate) fn format_effective_bits(name: &str) -> Option<u32> {
    match name {
        "I8" | "U8" => Some(8),
        "I16" | "U16" => Some(16),
        "I24" | "I24in32" => Some(24),
        "I32" | "U32" => Some(32),
        _ => None,
    }
}

/// Integer resolution the output stage dithers for: the format itself, or for a float
/// stream, the device's physical integer depth when it is 16 bit or less (macOS, see
/// [`DeviceInfo::physical_bits`]; the system then truncates our floats to that depth).
pub(crate) fn dither_bits(info: &DeviceInfo) -> Option<u32> {
    format_effective_bits(&info.sample_format).or_else(|| {
        (info.sample_format == "F32")
            .then_some(info.physical_bits)
            .flatten()
            .filter(|b| (2..=16).contains(b))
    })
}

/// Pre-dithers float samples for a device that converts them to `bits`-bit integers
/// itself: each sample becomes an exact multiple of 2^-(bits-1) (TPDF dither added before
/// rounding), so the system's own float -> integer conversion is lossless. Allocation-free.
#[inline]
fn pre_dither(out: &mut [f32], bits: u32, tpdf: &mut Tpdf) {
    let inv = 1.0 / (1u64 << (bits - 1)) as f64;
    for s in out.iter_mut() {
        *s = (quantize(*s, bits, tpdf.next()) as f64 * inv) as f32;
    }
}

/// The float-stream step after rendering: pre-dither for a shallow physical format
/// (`phys_bits`) while the signal is processed, else leave the block untouched.
#[inline]
fn pre_dither_if_active(
    out: &mut [f32],
    phys_bits: Option<u32>,
    dither: &DitherControl,
    tpdf: &mut Tpdf,
) {
    if let Some(b) = phys_bits {
        if dither.active(Some(b)) {
            pre_dither(out, b, tpdf);
        }
    }
}

/// Converts one block of renderer output to device samples, dithering when `dither` is set
/// (and the format is an integer format of at most 24 bits).
fn convert_block<T: OutSample>(src: &[f32], dst: &mut [T], tpdf: &mut Tpdf, dither: bool) {
    if dither && format_ditherable(T::BITS) {
        for (d, s) in dst.iter_mut().zip(src) {
            *d = T::from_f32(*s, tpdf.next());
        }
    } else {
        for (d, s) in dst.iter_mut().zip(src) {
            *d = T::from_f32(*s, 0.0);
        }
    }
}

/// Scratch size (frames) for non-f32 device formats; allocated once, outside the callback.
const SCRATCH_FRAMES: usize = 2048;

/// Shared-mode engine latency assumed on top of the queued frames on the cpal WASAPI path
/// (one 10 ms engine period; cpal does not expose `IAudioClient::GetStreamLatency`).
#[cfg_attr(not(windows), allow(dead_code))]
const SHARED_ENGINE_LATENCY_NS: u64 = 10_000_000;

/// Audible-time offset (ns) of the first frame of a `frames`-long cpal WASAPI (shared)
/// callback block. cpal 0.15 asks for exactly the free space (`buffer - padding`) and its
/// first callback after `Start` sees an empty buffer, so the largest block seen so far
/// (`max_block`) is the buffer size and `max_block - frames` the padding queued ahead of this
/// block; the shared engine adds [`SHARED_ENGINE_LATENCY_NS`]. An underrun (a full-size block)
/// correctly yields no padding: the buffer really was empty.
#[cfg_attr(not(windows), allow(dead_code))]
fn wasapi_shared_latency_ns(max_block: u64, frames: u64, rate: u64) -> u64 {
    max_block.saturating_sub(frames) * 1_000_000_000 / rate.max(1) + SHARED_ENGINE_LATENCY_NS
}

/// What the output stage adds on top of the plain stream.
#[derive(Clone, Debug, Default)]
struct StreamExtras {
    /// Float streams only: the device's physical integer depth (0 = none or float), read on
    /// every callback (the engine's device poll updates it when the format changes); the
    /// stream pre-dithers for it when it is 16 bit or less (see [`pre_dither`]).
    phys_bits: Arc<AtomicU32>,
    /// Device/stream latency not included in cpal's playback timestamp (ns).
    extra_latency_ns: u64,
}

fn build_typed<T: OutSample>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mut renderer: Renderer,
    err_tx: Sender<String>,
    dither: DitherControl,
    extras: StreamExtras,
) -> std::result::Result<cpal::Stream, cpal::BuildStreamError> {
    let ch = renderer.channels();
    let rate = config.sample_rate.0.max(1) as u64;
    let is_f32 = std::any::TypeId::of::<T>() == std::any::TypeId::of::<f32>();
    let mut scratch: Vec<f32> = if is_f32 {
        Vec::new()
    } else {
        vec![0.0; SCRATCH_FRAMES * ch]
    };
    let mut prio: Option<priority::AudioThreadGuard> = None;
    let mut tpdf = Tpdf::seeded_from_clock();
    let phys_bits = extras.phys_bits.clone();
    let extra_ns = extras.extra_latency_ns;
    // Largest callback block seen so far (WASAPI shared: the device buffer, see
    // `wasapi_shared_latency_ns`). A new closure per stream: it starts over on every rebuild.
    #[cfg(windows)]
    let mut max_block: u64 = 0;
    let data_cb = move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
        if prio.is_none() {
            prio = Some(priority::promote_audio_thread());
        }
        // cpal 0.15's WASAPI playback timestamp is the callback time plus the length of the
        // block being written (its free space), not the frames still queued ahead of it:
        // derive the queue from the block size instead (see `wasapi_shared_latency_ns`).
        #[cfg(windows)]
        let latency_ns = {
            let _ = info;
            let frames = (data.len() / ch.max(1)) as u64;
            max_block = max_block.max(frames);
            wasapi_shared_latency_ns(max_block, frames, rate) + extra_ns
        };
        // cpal 0.15's CoreAudio playback timestamp is the callback time plus one buffer; the
        // device/stream latency and safety offset (`extra_ns`, macOS) come on top. Recheck
        // on a cpal upgrade: if cpal starts including them, this would count them twice.
        #[cfg(not(windows))]
        let latency_ns = {
            let ts = info.timestamp();
            ts.playback
                .duration_since(&ts.callback)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0)
                + extra_ns
        };
        if is_f32 {
            // SAFETY: T is f32 (checked via TypeId above), so the slice can be reinterpreted.
            let out = unsafe {
                std::slice::from_raw_parts_mut(data.as_mut_ptr() as *mut f32, data.len())
            };
            renderer.render(out, latency_ns);
            // The device converts our floats to a shallow integer format itself (without
            // dither): put processed audio on that grid with TPDF first. Untouched audio
            // (`processing_active` false) passes unchanged, so it stays bit-perfect.
            let b = phys_bits.load(Ordering::Relaxed);
            let pre_dither_bits = (2..=16).contains(&b).then_some(b);
            pre_dither_if_active(out, pre_dither_bits, &dither, &mut tpdf);
            return;
        }
        let mut offset = 0usize;
        while offset < data.len() {
            let n = (data.len() - offset).min(scratch.len());
            let lat = latency_ns + (offset / ch) as u64 * 1_000_000_000 / rate;
            renderer.render(&mut scratch[..n], lat);
            // Decided after rendering: the renderer publishes whether it changed any sample
            // of *this* block (`processing_active`). Reading it before rendering used the
            // previous block's value, so the first block of a fade-in was quantised without
            // dither and the first untouched block after it got noise.
            let dither_on = dither.active(T::BITS);
            convert_block(
                &scratch[..n],
                &mut data[offset..offset + n],
                &mut tpdf,
                dither_on,
            );
            offset += n;
        }
    };
    let err_cb = move |e: cpal::StreamError| {
        let _ = err_tx.try_send(e.to_string());
    };
    device.build_output_stream(config, data_cb, err_cb, None)
}

fn build_stream(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    format: cpal::SampleFormat,
    renderer: Renderer,
    err_tx: Sender<String>,
    dither: DitherControl,
    extras: StreamExtras,
) -> Result<cpal::Stream> {
    use cpal::SampleFormat as F;
    let (d, c, r, e, t, x) = (device, config, renderer, err_tx, dither, extras);
    let r = match format {
        F::F32 => build_typed::<f32>(d, c, r, e, t, x),
        F::F64 => build_typed::<f64>(d, c, r, e, t, x),
        F::I16 => build_typed::<i16>(d, c, r, e, t, x),
        F::I32 => build_typed::<i32>(d, c, r, e, t, x),
        F::U16 => build_typed::<u16>(d, c, r, e, t, x),
        F::I8 => build_typed::<i8>(d, c, r, e, t, x),
        F::U8 => build_typed::<u8>(d, c, r, e, t, x),
        other => return Err(anyhow!("unsupported device sample format {other:?}")),
    };
    r.map_err(|e| anyhow!("{e}"))
}

/// macOS options of [`open_cpal`] (ignored on other OSes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MacOpenOpts {
    /// Rate of the track about to play (the rate to match).
    pub target_rate: Option<u32>,
    /// Switch the device's nominal rate to `target_rate` when it supports it.
    pub match_rate: bool,
    /// Raise the device's physical format to its deepest mixable format.
    pub raise_depth: bool,
}

/// An opened cpal output.
pub(crate) struct CpalOutput {
    pub stream: cpal::Stream,
    pub info: DeviceInfo,
    /// Common rates the device's nominal rate can be switched to (macOS; empty elsewhere).
    pub rate_caps: Vec<u32>,
    /// HAL id of the device (macOS; `None` elsewhere or when it could not be resolved).
    pub device_id: Option<u32>,
    /// What this open changed on the device (rate, physical format), to restore later.
    pub restore: Option<DeviceRestore>,
    /// macOS: a nominal-rate switch the HAL accepted but had not completed in time; the
    /// device reaching it later is our own switch, not a user change.
    pub pending_rate: Option<u32>,
    /// The physical depth the stream pre-dithers for (float streams only; 0 = none),
    /// updated live by the engine's device poll.
    pub phys_bits: Arc<AtomicU32>,
}

/// What the macOS HAL says about (and what we changed on) the device cpal opens.
#[derive(Default)]
struct MacDevice {
    id: Option<u32>,
    rate_caps: Vec<u32>,
    nominal_rate: Option<u32>,
    physical_bits: Option<u32>,
    physical_raisable: bool,
    latency_frames: Option<u32>,
    restore: Option<DeviceRestore>,
    /// The rate switch was accepted but had not completed when the stream was built.
    pending_rate: Option<u32>,
}

/// Looks the cpal device up in the HAL and applies the macOS options before the stream is
/// built. Every failure is logged and leaves the device as it was.
#[cfg(target_os = "macos")]
fn prepare_mac_device(lookup: Option<&str>, cpal_name: &str, mac: MacOpenOpts) -> MacDevice {
    use output_coreaudio as ca;
    let Some(id) = ca::device_id(lookup) else {
        tracing::debug!("{cpal_name}: no unique CoreAudio device found");
        return MacDevice::default();
    };
    // Never touch a device that is not the one cpal opened (e.g. the default changed in
    // between).
    if ca::device_name(id).as_deref() != Some(cpal_name) {
        tracing::debug!("{cpal_name}: CoreAudio device {id} has another name; not using it");
        return MacDevice::default();
    }
    let ranges = ca::rate_ranges(id);
    let mut rate_caps = ca::supported_rates(&ranges);
    let mut restore = DeviceRestore::new(id, ca::device_uid(id));
    let mut pending_rate = None;
    if mac.match_rate {
        let current = ca::nominal_rate_f64(id);
        // Same rule as the engine's reopen decisions (`rate_caps`): see `mac_switch_target`.
        let want = ca::mac_switch_target(mac.target_rate, &ranges);
        if let (Some(cur), Some(want)) = (current, want) {
            if (cur - want as f64).abs() >= 0.5 {
                match ca::set_nominal_rate(id, want) {
                    Ok(()) => {
                        tracing::info!("{cpal_name}: device rate switched {cur} -> {want} Hz");
                        restore.note_rate(cur, want as f64);
                    }
                    Err(e) => {
                        tracing::warn!("{cpal_name}: {e}; staying at {cur} Hz");
                        if e.written {
                            // The HAL took the request but was slow: the device may still
                            // switch later, so restore it like a completed switch (restoring
                            // only happens while the rate is still the one we asked for).
                            restore.note_rate(cur, want as f64);
                            pending_rate = Some(want);
                        }
                        // Do not reopen for this rate again while this output lives (e.g.
                        // another app holds the device in hog mode): every track would get
                        // a gap for nothing.
                        rate_caps.retain(|r| *r != want);
                    }
                }
            }
        } else if mac.target_rate.is_some() {
            tracing::debug!(
                "{cpal_name}: no rate match for {:?} Hz (device ranges {ranges:?})",
                mac.target_rate
            );
        }
    }
    if mac.raise_depth {
        for change in ca::raise_physical_depth(id) {
            restore.note_phys(change);
        }
    }
    let nominal_rate = ca::nominal_rate(id);
    let latency_frames = ca::presentation_latency_frames(id);
    let physical_bits = ca::physical_bits(id);
    let physical_raisable = ca::physical_raisable(id);
    tracing::info!(
        "{cpal_name}: CoreAudio device {id}, transport {}, nominal {nominal_rate:?} Hz, physical {}, presentation latency {latency_frames} frames",
        ca::transport_type(id).map_or_else(|| "?".into(), ca::fourcc_text),
        physical_bits.map_or_else(|| "float".to_string(), |b| format!("{b}-bit integer"))
    );
    MacDevice {
        id: Some(id),
        rate_caps,
        nominal_rate,
        physical_bits,
        physical_raisable,
        latency_frames: Some(latency_frames),
        restore: (!restore.is_empty()).then_some(restore),
        pending_rate,
    }
}

/// Opens the preferred device (or the default when `preferred` is None / not found) and
/// starts a stream driven by a renderer obtained from `make_renderer(rate, channels)`.
/// `make_renderer` may be called more than once (fixed-buffer attempt, then fallback).
///
/// macOS: `mac` may switch the device's nominal rate / raise its physical format first (see
/// [`MacOpenOpts`]); the stream then always runs at the device's nominal rate as read back
/// from the HAL, never at another rate (AUHAL would resample silently).
pub(crate) fn open_cpal(
    preferred: Option<&str>,
    buffer_ms: u32,
    make_renderer: &mut dyn FnMut(u32, u16) -> Renderer,
    err_tx: Sender<String>,
    dither: &DitherControl,
    mac: MacOpenOpts,
) -> Result<CpalOutput> {
    let host = cpal::default_host();
    let mut fell_back = false;
    let device = match preferred {
        Some(name) => {
            // cpal's ALSA enumeration opens PCMs one by one until the name matches: skip it
            // when the name hints already say the device is not there.
            let found = if ALSA_HOST && !output_device_exists(name) {
                None
            } else {
                host.output_devices().ok().and_then(|mut devs| {
                    devs.find(|d| d.name().map(|n| n == name).unwrap_or(false))
                })
            };
            match found {
                Some(d) => Some(d),
                None => {
                    fell_back = true;
                    host.default_output_device()
                }
            }
        }
        None => host.default_output_device(),
    }
    .ok_or_else(|| anyhow!("no audio output device available"))?;
    let name = device
        .name()
        .unwrap_or_else(|_| "<unknown device>".to_string());
    if fell_back {
        tracing::warn!(
            "preferred output device {:?} not found; using default {name:?}",
            preferred
        );
    }
    let follows_default = preferred.is_none() || fell_back;
    #[cfg(target_os = "macos")]
    let mac_dev = prepare_mac_device(if follows_default { None } else { preferred }, &name, mac);
    #[cfg(not(target_os = "macos"))]
    let mac_dev = {
        let _ = mac;
        MacDevice::default()
    };
    let supported = match device.default_output_config() {
        Ok(s) => s,
        Err(e) => {
            // The device was changed for nothing: put it back.
            if let Some(mut r) = mac_dev.restore {
                r.restore();
            }
            return Err(anyhow!("{name}: {e}"));
        }
    };
    let format = supported.sample_format();
    let base: cpal::StreamConfig = supported.config();
    // The stream must run at the device's nominal rate (read back after any switch).
    let rate = match mac_dev.nominal_rate {
        Some(n) if n != base.sample_rate.0 => {
            tracing::warn!(
                "{name}: stream format reads {} Hz, nominal rate {n} Hz; using the nominal rate",
                base.sample_rate.0
            );
            n
        }
        _ => base.sample_rate.0,
    };
    let channels = base.channels;
    let wanted = (rate as u64 * buffer_ms.max(5) as u64 / 1000) as u32;
    let fixed = match supported.buffer_size() {
        cpal::SupportedBufferSize::Range { min, max } => wanted.clamp(*min, (*max).max(*min)),
        cpal::SupportedBufferSize::Unknown => wanted,
    };
    let sample_format = format!("{format:?}");
    let physical_bits = mac_dev.physical_bits;
    let phys_live = Arc::new(AtomicU32::new(if format == cpal::SampleFormat::F32 {
        physical_bits.unwrap_or(0)
    } else {
        0
    }));
    let extras = StreamExtras {
        phys_bits: phys_live.clone(),
        extra_latency_ns: mac_dev
            .latency_frames
            .map_or(0, |f| f as u64 * 1_000_000_000 / rate.max(1) as u64),
    };

    let mut attempts: Vec<cpal::BufferSize> = Vec::with_capacity(2);
    if buffer_ms > 0 {
        attempts.push(cpal::BufferSize::Fixed(fixed));
    }
    attempts.push(cpal::BufferSize::Default);
    let mut last_err = None;
    for buffer_size in attempts {
        let config = cpal::StreamConfig {
            channels,
            sample_rate: cpal::SampleRate(rate),
            buffer_size,
        };
        let renderer = make_renderer(rate, channels);
        let built = build_stream(
            &device,
            &config,
            format,
            renderer,
            err_tx.clone(),
            dither.clone(),
            extras.clone(),
        );
        match built {
            Ok(stream) => {
                if let Err(e) = stream.play() {
                    last_err = Some(anyhow!("{name}: {e}"));
                    continue;
                }
                let buffer_frames = match buffer_size {
                    cpal::BufferSize::Fixed(n) => Some(n),
                    cpal::BufferSize::Default => None,
                };
                tracing::info!(
                    "audio output: {name} {rate} Hz {channels} ch {format:?}, buffer {:?}, physical bits {physical_bits:?}, presentation latency {:?} frames",
                    buffer_frames,
                    mac_dev.latency_frames
                );
                let mut info = DeviceInfo {
                    name,
                    sample_rate: rate,
                    channels,
                    sample_format,
                    buffer_frames,
                    follows_default,
                    exclusive: false,
                    dither: false,
                    physical_bits,
                    physical_raisable: mac_dev.physical_raisable,
                    presentation_latency_frames: mac_dev.latency_frames,
                    system_effects_bypassed: false,
                };
                info.dither = dither.armed(dither_bits(&info));
                return Ok(CpalOutput {
                    stream,
                    info,
                    rate_caps: mac_dev.rate_caps,
                    device_id: mac_dev.id,
                    restore: mac_dev.restore,
                    pending_rate: mac_dev.pending_rate,
                    phys_bits: phys_live,
                });
            }
            Err(e) => {
                tracing::warn!("building output stream ({buffer_size:?}) failed: {e}");
                last_err = Some(e);
            }
        }
    }
    // The device was changed for nothing: put it back.
    if let Some(mut r) = mac_dev.restore {
        r.restore();
    }
    Err(last_err.unwrap_or_else(|| anyhow!("could not open {name}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasapi_shared_latency_counts_the_queued_frames_not_the_block() {
        // 48 kHz, 100 ms buffer (4800 frames): the first block fills the empty buffer.
        assert_eq!(wasapi_shared_latency_ns(4800, 4800, 48_000), 10_000_000);
        // Steady state: 480 frames free, 4320 queued (90 ms) ahead of this block.
        assert_eq!(wasapi_shared_latency_ns(4800, 480, 48_000), 100_000_000);
        // An underrun (full-size block again): nothing was queued.
        assert_eq!(
            wasapi_shared_latency_ns(4800, 4800, 48_000),
            SHARED_ENGINE_LATENCY_NS
        );
        // Never negative, never a division by zero.
        assert_eq!(wasapi_shared_latency_ns(0, 10, 0), SHARED_ENGINE_LATENCY_NS);
    }

    #[test]
    fn integer_sources_round_trip_bit_exactly_without_dither() {
        let mut t = Tpdf::new(5);
        let src: Vec<f32> = (i16::MIN..=i16::MAX).map(|s| s as f32 / 32768.0).collect();
        let mut out = vec![0i16; src.len()];
        convert_block(&src, &mut out, &mut t, false);
        assert!(out.iter().zip(i16::MIN..=i16::MAX).all(|(o, s)| *o == s));
        let mut u = vec![0u16; src.len()];
        convert_block(&src, &mut u, &mut t, false);
        assert!(u
            .iter()
            .zip(i16::MIN..=i16::MAX)
            .all(|(o, s)| *o as i32 == s as i32 + 32768));
        // 32-bit integer output is never dithered and holds every f32 sample exactly.
        let mut w = vec![0i32; src.len()];
        convert_block(&src, &mut w, &mut t, true);
        assert!(w
            .iter()
            .zip(i16::MIN..=i16::MAX)
            .all(|(o, s)| *o == (s as i32) << 16));
        let src8: Vec<f32> = (i8::MIN..=i8::MAX).map(|s| s as f32 / 128.0).collect();
        let mut b = vec![0u8; src8.len()];
        convert_block(&src8, &mut b, &mut t, false);
        assert!(b.iter().zip(0u8..=255).all(|(o, s)| *o == s));
        // Full scale clamps instead of wrapping.
        let mut c = [0i16; 3];
        convert_block(&[1.5, -1.5, 1.0], &mut c, &mut t, false);
        assert_eq!(c, [i16::MAX, i16::MIN, i16::MAX]);
    }

    #[test]
    fn cpal_integer_formats_dither_only_when_asked() {
        let mut t = Tpdf::new(5);
        // 0.3 LSB at 16 bit: silent without dither, audible (on average 0.3) with it.
        let src = vec![0.3f32 / 32768.0; 50_000];
        let mut out = vec![0i16; src.len()];
        convert_block(&src, &mut out, &mut t, false);
        assert!(out.iter().all(|s| *s == 0));
        convert_block(&src, &mut out, &mut t, true);
        let mean = out.iter().map(|s| *s as f64).sum::<f64>() / out.len() as f64;
        assert!((mean - 0.3).abs() < 0.02, "mean {mean}");
        assert!(out.iter().all(|s| s.abs() <= 2));
        // Float output is untouched even when dither is requested.
        let mut f = vec![0f32; src.len()];
        convert_block(&src, &mut f, &mut t, true);
        assert_eq!(f, src);
    }

    fn dither_control(processing: bool, mode: super::super::DitherMode) -> DitherControl {
        let rt = std::sync::Arc::new(super::super::renderer::RtShared::new(1.0));
        rt.processing_active
            .store(processing, std::sync::atomic::Ordering::Relaxed);
        DitherControl::new(rt, mode)
    }

    /// The pre-dither grid is exactly what the system's float -> 16-bit conversion maps
    /// back without loss: every i16 value k survives k/32768 -> f32 -> *32768 -> round, and
    /// pre-dithered samples are exact multiples of 2^-15.
    #[test]
    fn pre_dither_lands_on_the_16_bit_grid() {
        for k in i16::MIN..=i16::MAX {
            let f = k as f32 / 32768.0;
            assert_eq!((f * 32768.0).round() as i32, k as i32);
            assert_eq!(f * 32768.0, k as f32, "exact, not just rounding back");
        }
        let mut t = Tpdf::new(11);
        let n = 48_000;
        let mut buf: Vec<f32> = (0..n)
            .map(|i| 0.7 * (i as f32 * 0.0173).sin() + 1e-6 * (i % 7) as f32)
            .collect();
        let src = buf.clone();
        buf.extend_from_slice(&[1.5, -1.5, f32::NAN, 0.0]);
        pre_dither(&mut buf, 16, &mut t);
        for v in &buf {
            let x = *v as f64 * 32768.0;
            assert_eq!(x.fract(), 0.0, "{v}");
            assert!((-32768.0..=32767.0).contains(&x), "{v}");
        }
        assert_eq!(buf[n], 32767.0 / 32768.0, "clamped, not wrapped");
        assert_eq!(buf[n + 1], -1.0);
        assert_eq!(buf[n + 2], 0.0, "NaN maps to silence");
        // TPDF: within one LSB of the input, error mean ~0.
        let err: Vec<f64> = buf[..n]
            .iter()
            .zip(&src)
            .map(|(o, i)| (*o as f64 - *i as f64) * 32768.0)
            .collect();
        assert!(err.iter().all(|e| e.abs() <= 1.5), "max error over 1.5 LSB");
        let mean = err.iter().sum::<f64>() / n as f64;
        assert!(mean.abs() < 0.02, "mean {mean}");
        // 8-bit grid too.
        let mut b8 = vec![0.3f32, -0.77];
        pre_dither(&mut b8, 8, &mut t);
        assert!(b8.iter().all(|v| (*v as f64 * 128.0).fract() == 0.0));
    }

    /// Untouched audio passes bit-exactly even on a 16-bit physical device; processed audio
    /// is pre-dithered only in Auto mode.
    #[test]
    fn pre_dither_only_while_processing() {
        use super::super::DitherMode;
        let mut t = Tpdf::new(3);
        let src: Vec<f32> = (0..4096)
            .map(|i| ((i * 37 % 1000) as f32 - 500.0) * 1e-4 + 1.3e-7)
            .collect();
        let off_grid = |b: &[f32]| b.iter().any(|v| (*v as f64 * 32768.0).fract() != 0.0);
        assert!(off_grid(&src));

        let mut out = src.clone();
        pre_dither_if_active(
            &mut out,
            Some(16),
            &dither_control(false, DitherMode::Auto),
            &mut t,
        );
        assert_eq!(out, src, "processing inactive: unchanged");

        let mut out = src.clone();
        pre_dither_if_active(
            &mut out,
            Some(16),
            &dither_control(true, DitherMode::Off),
            &mut t,
        );
        assert_eq!(out, src, "dither off: unchanged");

        let mut out = src.clone();
        pre_dither_if_active(
            &mut out,
            None,
            &dither_control(true, DitherMode::Auto),
            &mut t,
        );
        assert_eq!(out, src, "float/unknown physical format: unchanged");

        let mut out = src.clone();
        pre_dither_if_active(
            &mut out,
            Some(16),
            &dither_control(true, DitherMode::Auto),
            &mut t,
        );
        assert!(!off_grid(&out), "processed: on the 16-bit grid");
    }

    #[test]
    fn dither_bits_follow_the_physical_format_of_float_streams() {
        let info = |fmt: &str, phys: Option<u32>| DeviceInfo {
            sample_format: fmt.into(),
            physical_bits: phys,
            ..Default::default()
        };
        assert_eq!(dither_bits(&info("F32", Some(16))), Some(16));
        assert_eq!(
            dither_bits(&info("F32", Some(24))),
            None,
            "f32 already exact at 24 bit"
        );
        assert_eq!(dither_bits(&info("F32", Some(32))), None);
        assert_eq!(dither_bits(&info("F32", None)), None);
        assert_eq!(dither_bits(&info("I16", None)), Some(16));
        assert_eq!(
            dither_bits(&info("I16", Some(24))),
            Some(16),
            "the stream format wins"
        );
    }

    #[test]
    fn effective_bits_of_format_names() {
        assert_eq!(format_effective_bits("I16"), Some(16));
        assert_eq!(format_effective_bits("U8"), Some(8));
        assert_eq!(format_effective_bits("I24in32"), Some(24));
        assert_eq!(format_effective_bits("I32"), Some(32));
        assert_eq!(format_effective_bits("F32"), None);
    }
}
