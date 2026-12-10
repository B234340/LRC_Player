//! macOS CoreAudio HAL helpers for the shared (cpal) output: device lookup, nominal sample
//! rate matching, the physical (hardware) stream format and the presentation latency.
//!
//! cpal 0.15 opens the device through an AUHAL unit and never changes the device's nominal
//! rate for output streams; AUHAL silently converts whatever client format it is given to the
//! device's current format. These helpers let the engine
//! - switch the device's nominal rate to the track's rate (opt-in, `match_device_rate`), so
//!   no sample-rate conversion happens anywhere;
//! - read the physical stream format (a DAC left at 16 bit in Audio MIDI Setup quantizes our
//!   f32 stream without dither) and optionally raise it (opt-in, `raise_device_bit_depth`);
//! - add the device/stream latency and safety offset to the audible-position latency.
//!
//! Both device changes are system wide (every app on the device is affected) and persist in
//! Audio MIDI Setup, so they are recorded in a [`DeviceRestore`] the first time this process
//! makes them (keyed by the device UID, which survives a replug) and put back on shutdown,
//! when the option is switched off or when the app moves to another device, unless the user
//! changed the device again in the meantime.
//!
//! The FFI is declared by hand (no extra crate). Every call checks the OSStatus and the
//! returned data size; any failure gives `None`/`Err` and the caller keeps today's behaviour.
//! The pure decision logic ([`pick_rate`], [`supported_rates`], [`rate_changed`],
//! [`best_physical_format`]) compiles on every OS so it is unit-tested everywhere.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use super::output_wasapi::COMMON_RATES;

/// `AudioObjectID` / `AudioDeviceID` / `AudioStreamID`.
pub(crate) type AudioObjectId = u32;

/// `AudioObjectPropertyAddress`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PropertyAddress {
    pub selector: u32,
    pub scope: u32,
    pub element: u32,
}

/// `AudioValueRange`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct AudioValueRange {
    pub minimum: f64,
    pub maximum: f64,
}

/// `AudioStreamBasicDescription`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Asbd {
    pub sample_rate: f64,
    pub format_id: u32,
    pub format_flags: u32,
    pub bytes_per_packet: u32,
    pub frames_per_packet: u32,
    pub bytes_per_frame: u32,
    pub channels_per_frame: u32,
    pub bits_per_channel: u32,
    pub reserved: u32,
}

/// `AudioStreamRangedDescription`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct RangedAsbd {
    pub format: Asbd,
    pub sample_rate_range: AudioValueRange,
}

// Layouts checked against the macOS SDK headers (sizeof/offsetof with clang) and
// coreaudio-sys 0.2.17.
const _: () = {
    use std::mem::{align_of, offset_of, size_of};
    assert!(size_of::<PropertyAddress>() == 12);
    assert!(size_of::<AudioValueRange>() == 16);
    assert!(size_of::<Asbd>() == 40);
    assert!(offset_of!(Asbd, format_id) == 8);
    assert!(offset_of!(Asbd, bits_per_channel) == 32);
    assert!(size_of::<RangedAsbd>() == 56);
    assert!(offset_of!(RangedAsbd, sample_rate_range) == 40);
    assert!(align_of::<Asbd>() == 8);
};

const fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

/// `kAudioObjectSystemObject`.
pub(crate) const SYSTEM_OBJECT: AudioObjectId = 1;
/// `kAudioHardwarePropertyDevices`.
pub(crate) const SEL_DEVICES: u32 = fourcc(b"dev#");
/// `kAudioHardwarePropertyDefaultOutputDevice`.
pub(crate) const SEL_DEFAULT_OUTPUT: u32 = fourcc(b"dOut");
/// `kAudioDevicePropertyDeviceNameCFString` (= `kAudioObjectPropertyName`, what cpal's
/// `Device::name` reads).
pub(crate) const SEL_NAME: u32 = fourcc(b"lnam");
/// `kAudioDevicePropertyDeviceUID`: persistent across replugs and reboots, unlike the
/// `AudioObjectID`.
pub(crate) const SEL_UID: u32 = fourcc(b"uid ");
/// `kAudioDevicePropertyStreams`.
pub(crate) const SEL_STREAMS: u32 = fourcc(b"stm#");
/// `kAudioDevicePropertyNominalSampleRate`.
pub(crate) const SEL_NOMINAL_RATE: u32 = fourcc(b"nsrt");
/// `kAudioDevicePropertyAvailableNominalSampleRates`.
pub(crate) const SEL_AVAILABLE_RATES: u32 = fourcc(b"nsr#");
/// `kAudioStreamPropertyPhysicalFormat`.
pub(crate) const SEL_PHYSICAL_FORMAT: u32 = fourcc(b"pft ");
/// `kAudioStreamPropertyAvailablePhysicalFormats` (`'pfta'`; `'pft#'` is the deprecated
/// `kAudioStreamPropertyPhysicalFormats`, a plain ASBD list without rate ranges).
pub(crate) const SEL_AVAILABLE_PHYSICAL: u32 = fourcc(b"pfta");
/// `kAudioStreamPropertyVirtualFormat` (= `kAudioDevicePropertyStreamFormat`, what cpal's
/// `default_output_config` reads).
pub(crate) const SEL_VIRTUAL_FORMAT: u32 = fourcc(b"sfmt");
/// `kAudioDevicePropertyTransportType`.
pub(crate) const SEL_TRANSPORT: u32 = fourcc(b"tran");
/// `kAudioDevicePropertyLatency` / `kAudioStreamPropertyLatency`.
pub(crate) const SEL_LATENCY: u32 = fourcc(b"ltnc");
/// `kAudioDevicePropertySafetyOffset`.
pub(crate) const SEL_SAFETY_OFFSET: u32 = fourcc(b"saft");
/// `kAudioObjectPropertyScopeGlobal`.
pub(crate) const SCOPE_GLOBAL: u32 = fourcc(b"glob");
/// `kAudioObjectPropertyScopeOutput`.
pub(crate) const SCOPE_OUTPUT: u32 = fourcc(b"outp");
/// `kAudioObjectPropertyElementMain`.
pub(crate) const ELEMENT_MAIN: u32 = 0;
/// `kAudioFormatLinearPCM`.
pub(crate) const FORMAT_LPCM: u32 = fourcc(b"lpcm");
/// `kAudioFormatFlagIsFloat`.
pub(crate) const FLAG_FLOAT: u32 = 1 << 0;
/// `kAudioFormatFlagIsSignedInteger`.
#[cfg(test)]
const FLAG_SIGNED_INTEGER: u32 = 1 << 2;
/// `kAudioFormatFlagIsPacked`.
#[cfg(test)]
const FLAG_PACKED: u32 = 1 << 3;
/// `kAudioFormatFlagIsNonMixable`.
pub(crate) const FLAG_NON_MIXABLE: u32 = 1 << 6;
/// `kCFStringEncodingUTF8`.
pub(crate) const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

// Values from the macOS SDK headers.
const _: () = {
    assert!(SEL_DEVICES == 1_684_370_979);
    assert!(SEL_DEFAULT_OUTPUT == 1_682_929_012);
    assert!(SEL_NAME == 1_819_173_229);
    assert!(SEL_STREAMS == 1_937_009_955);
    assert!(SEL_NOMINAL_RATE == 1_853_059_700);
    assert!(SEL_AVAILABLE_RATES == 1_853_059_619);
    assert!(SEL_PHYSICAL_FORMAT == 1_885_762_592);
    assert!(SEL_AVAILABLE_PHYSICAL == 1_885_762_657);
    assert!(SEL_VIRTUAL_FORMAT == 1_936_092_532);
    assert!(SEL_TRANSPORT == 1_953_653_102);
    assert!(SEL_LATENCY == 1_819_569_763);
    assert!(SEL_SAFETY_OFFSET == 1_935_763_060);
    assert!(SCOPE_GLOBAL == 1_735_159_650);
    assert!(SCOPE_OUTPUT == 1_869_968_496);
    assert!(FORMAT_LPCM == 1_819_304_813);
    assert!(FLAG_NON_MIXABLE == 64);
    assert!(CF_STRING_ENCODING_UTF8 == 134_217_984);
};

/// Tolerance when comparing f64 rates read from the HAL with integer rates.
const RATE_EPS: f64 = 0.5;

// ----- pure decision logic (every OS) ----------------------------------------------------

/// The device rate to switch to for a source at `src` Hz: `src` itself when one of the
/// device's available nominal-rate ranges contains it, else `None` (stay at the current rate
/// and let the resampler convert). There is deliberately no "integer multiple" fallback: it
/// would still resample and only relock the DAC for nothing.
pub(crate) fn pick_rate(src: u32, ranges: &[(f64, f64)]) -> Option<u32> {
    if src == 0 {
        return None;
    }
    let s = src as f64;
    ranges
        .iter()
        .any(|&(min, max)| min - RATE_EPS <= s && s <= max + RATE_EPS)
        .then_some(src)
}

/// The common rates (see [`COMMON_RATES`]) the device can be switched to.
pub(crate) fn supported_rates(ranges: &[(f64, f64)]) -> Vec<u32> {
    COMMON_RATES
        .iter()
        .copied()
        .filter(|r| pick_rate(*r, ranges).is_some())
        .collect()
}

/// The rate an open switches the device to for a track at `target` Hz: only one of the
/// [`supported_rates`] (the same rule as the engine's load/gapless reopen decision,
/// `needs_rate_reopen`), so whether the device follows a track never depends on an
/// incidental reopen. Other rates (32k, 22.05k...) stay at the current rate and are
/// resampled.
pub(crate) fn mac_switch_target(target: Option<u32>, ranges: &[(f64, f64)]) -> Option<u32> {
    target
        .filter(|t| supported_rates(ranges).contains(t))
        .and_then(|t| pick_rate(t, ranges))
}

/// Whether the device's nominal rate (`nominal`, `None` when unreadable) no longer matches the
/// rate the output was opened at (`info_rate`): someone changed it (Audio MIDI Setup, another
/// app), and AUHAL now resamples behind our back.
pub(crate) fn rate_changed(info_rate: u32, nominal: Option<u32>) -> bool {
    info_rate != 0 && nominal.is_some_and(|n| n != 0 && n != info_rate)
}

/// Significant integer bits of a linear-PCM format (`None` for float or non-PCM formats).
/// 24 bits in a 32-bit container count as 24.
pub(crate) fn integer_bits(f: &Asbd) -> Option<u32> {
    (f.format_id == FORMAT_LPCM && f.format_flags & FLAG_FLOAT == 0 && f.bits_per_channel > 0)
        .then_some(f.bits_per_channel)
}

/// Container bytes per sample (per channel) of an interleaved format.
fn container_bytes(f: &Asbd) -> u32 {
    if f.channels_per_frame == 0 {
        return 0;
    }
    f.bytes_per_frame / f.channels_per_frame
}

/// Preference of a physical format: float32 > int32 > 24-in-32 > packed 24 > 16 (deeper
/// first, then the wider container). `None` for non-PCM formats.
pub(crate) fn depth_rank(f: &Asbd) -> Option<u32> {
    if f.format_id != FORMAT_LPCM || f.bits_per_channel == 0 {
        return None;
    }
    if f.format_flags & FLAG_FLOAT != 0 {
        return Some(10_000 + f.bits_per_channel);
    }
    Some(f.bits_per_channel * 10 + container_bytes(f).min(9))
}

/// The physical format to switch a stream to so that it carries more bits: from the
/// stream's `available` formats, the best-ranked (see [`depth_rank`]) mixable linear-PCM
/// format with the current channel count whose rate range contains `nominal`, with its
/// sample rate set to `nominal` (the device rate never changes). `None` unless it is strictly
/// better than `current` (the depth is never lowered).
pub(crate) fn best_physical_format(
    current: &Asbd,
    available: &[RangedAsbd],
    nominal: f64,
) -> Option<Asbd> {
    let current_rank = depth_rank(current)?;
    let best = available
        .iter()
        .filter(|r| {
            let f = &r.format;
            f.format_id == FORMAT_LPCM
                && f.format_flags & FLAG_NON_MIXABLE == 0
                && f.channels_per_frame == current.channels_per_frame
                && r.sample_rate_range.minimum - RATE_EPS <= nominal
                && nominal <= r.sample_rate_range.maximum + RATE_EPS
        })
        .filter_map(|r| depth_rank(&r.format).map(|rank| (rank, r.format)))
        .max_by_key(|(rank, _)| *rank)?;
    if best.0 <= current_rank {
        return None;
    }
    Some(Asbd {
        sample_rate: nominal,
        ..best.1
    })
}

/// Same sample layout (rate ignored).
pub(crate) fn same_layout(a: &Asbd, b: &Asbd) -> bool {
    a.format_id == b.format_id
        && a.format_flags == b.format_flags
        && a.bytes_per_frame == b.bytes_per_frame
        && a.channels_per_frame == b.channels_per_frame
        && a.bits_per_channel == b.bits_per_channel
}

/// "F32", "I16", "I24in32"... for logs.
pub(crate) fn format_name(f: &Asbd) -> String {
    if f.format_id != FORMAT_LPCM {
        return fourcc_text(f.format_id);
    }
    if f.format_flags & FLAG_FLOAT != 0 {
        return format!("F{}", f.bits_per_channel);
    }
    let container = container_bytes(f) * 8;
    if container > f.bits_per_channel {
        format!("I{}in{container}", f.bits_per_channel)
    } else {
        format!("I{}", f.bits_per_channel)
    }
}

/// An OSStatus / selector as text: its FourCC when printable ('!hog'), else the number.
pub(crate) fn fourcc_text(code: u32) -> String {
    let b = code.to_be_bytes();
    if b.iter().all(|c| (0x20..0x7f).contains(c)) {
        format!("'{}'", String::from_utf8_lossy(&b))
    } else {
        format!("{}", code as i32)
    }
}

/// A failed nominal-rate switch.
#[derive(Debug)]
pub(crate) struct RateSetError {
    /// The HAL accepted the new rate but did not report it in time: it may still switch
    /// later, so the change is recorded for restoring like a successful one.
    pub written: bool,
    pub message: String,
}

impl std::fmt::Display for RateSetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// A physical format this process changed: `orig` before, `ours` after.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PhysChange {
    /// Position of the stream among the device's output streams (stream ids, like device
    /// ids, change when the device is replugged; the order does not).
    pub stream_index: usize,
    pub orig: Asbd,
    pub ours: Asbd,
}

/// What this process changed on one device, to put back on shutdown. Recorded the first time
/// the device is changed and kept across reopens (merged with later changes), so the original
/// state is the one from before the app touched the device.
///
/// Keyed by the device UID: the `AudioObjectID` of a USB/Thunderbolt device changes when it
/// is replugged, its rate and format (stored per UID by the system) do not.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct DeviceRestore {
    /// HAL id of the device when it was last opened (used only when `uid` is unknown).
    pub id: AudioObjectId,
    /// `kAudioDevicePropertyDeviceUID` (`None` when it could not be read).
    pub uid: Option<String>,
    /// Nominal rate before the first switch (`None`: the rate was never changed).
    pub orig_rate: Option<f64>,
    /// The last nominal rate this process set.
    pub our_rate: Option<f64>,
    pub orig_phys: Vec<PhysChange>,
}

impl DeviceRestore {
    pub(crate) fn new(id: AudioObjectId, uid: Option<String>) -> Self {
        Self {
            id,
            uid,
            ..Default::default()
        }
    }

    /// Whether this record is about the device `id` whose UID is `uid` (by UID when both
    /// are known, else by id).
    pub(crate) fn is_device(&self, id: AudioObjectId, uid: Option<&str>) -> bool {
        match (self.uid.as_deref(), uid) {
            (Some(a), Some(b)) => a == b,
            _ => self.id == id,
        }
    }

    /// The device's current HAL id: resolved from the UID (`None` when the device is not
    /// present), or the recorded id when the UID is unknown.
    fn current_id(&self) -> Option<AudioObjectId> {
        #[cfg(target_os = "macos")]
        if let Some(uid) = self.uid.as_deref() {
            return imp::device_for_uid(uid);
        }
        Some(self.id)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.our_rate.is_none() && self.orig_phys.is_empty()
    }

    /// The nominal rate was switched from `from` to `to`.
    pub(crate) fn note_rate(&mut self, from: f64, to: f64) {
        if self.orig_rate.is_none() {
            self.orig_rate = Some(from);
        }
        self.our_rate = Some(to);
    }

    /// A stream's physical format was changed.
    pub(crate) fn note_phys(&mut self, change: PhysChange) {
        match self
            .orig_phys
            .iter_mut()
            .find(|c| c.stream_index == change.stream_index)
        {
            Some(c) => c.ours = change.ours,
            None => self.orig_phys.push(change),
        }
    }

    /// Folds the changes of a later open of the same device in (the original state stays the
    /// earliest one).
    pub(crate) fn merge(&mut self, newer: DeviceRestore) {
        debug_assert!(newer.is_device(self.id, self.uid.as_deref()));
        self.id = newer.id;
        if self.uid.is_none() {
            self.uid = newer.uid.clone();
        }
        if let (Some(from), Some(to)) = (newer.orig_rate, newer.our_rate) {
            self.note_rate(from, to);
        }
        for c in newer.orig_phys {
            self.note_phys(c);
        }
    }

    /// Puts the nominal rate back, unless it was changed since by someone else (then the
    /// user's choice wins). Forgets the rate part either way, unless the device is not
    /// present (then the record is kept and `false` returned).
    pub(crate) fn restore_rate(&mut self) -> bool {
        if self.our_rate.is_none() {
            return true;
        }
        let Some(id) = self.current_id() else {
            tracing::debug!("device {:?}: not present; rate not restored", self.uid);
            return false;
        };
        let (Some(orig), Some(ours)) = (self.orig_rate.take(), self.our_rate.take()) else {
            return true;
        };
        #[cfg(target_os = "macos")]
        imp::restore_rate(id, orig, ours);
        #[cfg(not(target_os = "macos"))]
        let _ = (id, orig, ours);
        true
    }

    /// Puts the physical formats back where they still are what this process set (kept, and
    /// `false` returned, while the device is not present).
    pub(crate) fn restore_physical(&mut self) -> bool {
        if self.orig_phys.is_empty() {
            return true;
        }
        let Some(id) = self.current_id() else {
            tracing::debug!("device {:?}: not present; format not restored", self.uid);
            return false;
        };
        let changes = std::mem::take(&mut self.orig_phys);
        #[cfg(target_os = "macos")]
        imp::restore_physical(id, &changes);
        #[cfg(not(target_os = "macos"))]
        let _ = (id, changes);
        true
    }

    /// [`Self::restore_rate`] then [`Self::restore_physical`] (the rate first: a rate change
    /// can make the HAL pick another physical format by itself). `false`: the device is not
    /// present, nothing was restored and the record is kept.
    pub(crate) fn restore(&mut self) -> bool {
        let rate = self.restore_rate();
        let phys = self.restore_physical();
        rate && phys
    }
}

#[cfg(target_os = "macos")]
pub(crate) use imp::{
    device_id, device_name, device_uid, nominal_rate, nominal_rate_f64, physical_bits,
    physical_raisable, presentation_latency_frames, raise_physical_depth, rate_ranges,
    set_nominal_rate, transport_type,
};

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{c_char, c_void, CStr};
    use std::time::{Duration, Instant};

    use anyhow::{anyhow, Result};

    use super::*;

    #[link(name = "CoreAudio", kind = "framework")]
    extern "C" {
        fn AudioObjectGetPropertyDataSize(
            object: AudioObjectId,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            out_size: *mut u32,
        ) -> i32;
        fn AudioObjectGetPropertyData(
            object: AudioObjectId,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            io_size: *mut u32,
            out_data: *mut c_void,
        ) -> i32;
        fn AudioObjectSetPropertyData(
            object: AudioObjectId,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            size: u32,
            data: *const c_void,
        ) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringGetCString(
            string: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFRelease(cf: *const c_void);
    }

    /// Plain data that any bit pattern of the right size is a valid value of.
    ///
    /// # Safety
    /// Only for `#[repr(C)]` types made of integers/floats.
    unsafe trait Pod: Copy + Default {}
    unsafe impl Pod for u32 {}
    unsafe impl Pod for f64 {}
    unsafe impl Pod for AudioValueRange {}
    unsafe impl Pod for Asbd {}
    unsafe impl Pod for RangedAsbd {}

    fn addr(selector: u32, scope: u32) -> PropertyAddress {
        PropertyAddress {
            selector,
            scope,
            element: ELEMENT_MAIN,
        }
    }

    /// A fixed-size property (`None` on any error or size mismatch).
    fn get<T: Pod>(object: AudioObjectId, a: PropertyAddress) -> Option<T> {
        let mut value = T::default();
        let mut size = std::mem::size_of::<T>() as u32;
        // SAFETY: `value` is a valid, writable T of `size` bytes; T is plain data.
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                &a,
                0,
                std::ptr::null(),
                &mut size,
                &mut value as *mut T as *mut c_void,
            )
        };
        (status == 0 && size as usize == std::mem::size_of::<T>()).then_some(value)
    }

    /// An array property (`None` on any error or a size that is not a whole number of
    /// elements).
    fn get_vec<T: Pod>(object: AudioObjectId, a: PropertyAddress) -> Option<Vec<T>> {
        let elem = std::mem::size_of::<T>();
        let mut size = 0u32;
        // SAFETY: `size` is a valid out pointer.
        let status =
            unsafe { AudioObjectGetPropertyDataSize(object, &a, 0, std::ptr::null(), &mut size) };
        if status != 0 || !(size as usize).is_multiple_of(elem) {
            return None;
        }
        let mut v = vec![T::default(); size as usize / elem];
        if v.is_empty() {
            return Some(v);
        }
        let mut io = (v.len() * elem) as u32;
        // SAFETY: `v` holds `io` writable bytes of plain data.
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                &a,
                0,
                std::ptr::null(),
                &mut io,
                v.as_mut_ptr() as *mut c_void,
            )
        };
        if status != 0 || !(io as usize).is_multiple_of(elem) || io as usize > v.len() * elem {
            return None;
        }
        v.truncate(io as usize / elem);
        Some(v)
    }

    fn set<T: Pod>(object: AudioObjectId, a: PropertyAddress, value: &T) -> Result<()> {
        // SAFETY: `value` points to `size_of::<T>()` readable bytes.
        let status = unsafe {
            AudioObjectSetPropertyData(
                object,
                &a,
                0,
                std::ptr::null(),
                std::mem::size_of::<T>() as u32,
                value as *const T as *const c_void,
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(anyhow!("OSStatus {}", fourcc_text(status as u32)))
        }
    }

    /// Output-scope data size of a property (0 on error).
    fn data_size(object: AudioObjectId, a: PropertyAddress) -> u32 {
        let mut size = 0u32;
        // SAFETY: `size` is a valid out pointer.
        let status =
            unsafe { AudioObjectGetPropertyDataSize(object, &a, 0, std::ptr::null(), &mut size) };
        if status == 0 {
            size
        } else {
            0
        }
    }

    /// The device's name as cpal reports it ('lnam', output scope).
    pub(crate) fn device_name(id: AudioObjectId) -> Option<String> {
        get_string(id, addr(SEL_NAME, SCOPE_OUTPUT))
    }

    /// The device's persistent UID ('uid ').
    pub(crate) fn device_uid(id: AudioObjectId) -> Option<String> {
        get_string(id, addr(SEL_UID, SCOPE_GLOBAL))
    }

    /// The current HAL id of the device with UID `uid` (`None`: not present).
    pub(super) fn device_for_uid(uid: &str) -> Option<AudioObjectId> {
        get_vec::<u32>(SYSTEM_OBJECT, addr(SEL_DEVICES, SCOPE_GLOBAL))?
            .into_iter()
            .find(|&d| device_uid(d).as_deref() == Some(uid))
    }

    /// A CFString property, converted to UTF-8 (the reference is released).
    fn get_string(id: AudioObjectId, a: PropertyAddress) -> Option<String> {
        let mut string: *const c_void = std::ptr::null();
        let mut size = std::mem::size_of::<*const c_void>() as u32;
        // SAFETY: `string` is a writable CFStringRef slot of `size` bytes.
        let status = unsafe {
            AudioObjectGetPropertyData(
                id,
                &a,
                0,
                std::ptr::null(),
                &mut size,
                &mut string as *mut *const c_void as *mut c_void,
            )
        };
        if status != 0 || string.is_null() {
            return None;
        }
        if size as usize != std::mem::size_of::<*const c_void>() {
            // SAFETY: a non-null reference the HAL handed us (retained); released once.
            unsafe { CFRelease(string) };
            return None;
        }
        let mut buf = [0 as c_char; 1024];
        // SAFETY: `string` is a CFString we own (the HAL returns it retained); `buf` is
        // writable for its whole length. The string is released exactly once.
        let name = unsafe {
            let ok = CFStringGetCString(
                string,
                buf.as_mut_ptr(),
                buf.len() as isize,
                CF_STRING_ENCODING_UTF8,
            );
            CFRelease(string);
            if ok == 0 {
                return None;
            }
            CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
        };
        Some(name)
    }

    fn output_streams(id: AudioObjectId) -> Vec<AudioObjectId> {
        get_vec::<u32>(id, addr(SEL_STREAMS, SCOPE_OUTPUT)).unwrap_or_default()
    }

    /// The device the cpal output plays to: the system default output (`preferred == None`),
    /// else the only device with output streams named `preferred`. Two output devices with
    /// the same name are ambiguous: `None` (nothing is changed on either).
    pub(crate) fn device_id(preferred: Option<&str>) -> Option<AudioObjectId> {
        match preferred {
            None => get::<u32>(SYSTEM_OBJECT, addr(SEL_DEFAULT_OUTPUT, SCOPE_GLOBAL))
                .filter(|id| *id != 0),
            Some(name) => {
                let devices = get_vec::<u32>(SYSTEM_OBJECT, addr(SEL_DEVICES, SCOPE_GLOBAL))?;
                let mut matches = devices.into_iter().filter(|&d| {
                    data_size(d, addr(SEL_STREAMS, SCOPE_OUTPUT)) > 0
                        && device_name(d).as_deref() == Some(name)
                });
                let first = matches.next()?;
                if matches.next().is_some() {
                    tracing::debug!("several output devices are named {name:?}");
                    return None;
                }
                Some(first)
            }
        }
    }

    pub(crate) fn nominal_rate_f64(id: AudioObjectId) -> Option<f64> {
        get::<f64>(id, addr(SEL_NOMINAL_RATE, SCOPE_GLOBAL)).filter(|r| r.is_finite() && *r > 0.0)
    }

    pub(crate) fn nominal_rate(id: AudioObjectId) -> Option<u32> {
        nominal_rate_f64(id).map(|r| r.round() as u32)
    }

    pub(crate) fn rate_ranges(id: AudioObjectId) -> Vec<(f64, f64)> {
        get_vec::<AudioValueRange>(id, addr(SEL_AVAILABLE_RATES, SCOPE_GLOBAL))
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.minimum, r.maximum))
            .collect()
    }

    pub(crate) fn transport_type(id: AudioObjectId) -> Option<u32> {
        get::<u32>(id, addr(SEL_TRANSPORT, SCOPE_GLOBAL))
    }

    fn stream_format(stream: AudioObjectId, selector: u32) -> Option<Asbd> {
        get::<Asbd>(stream, addr(selector, SCOPE_GLOBAL))
    }

    /// Polls `done` every 10 ms until it holds or `timeout` passed.
    fn wait_until(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if done() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The nominal rate and every output stream's virtual format (what cpal and AUHAL see)
    /// read `rate`.
    fn rate_settled(id: AudioObjectId, rate: u32) -> bool {
        nominal_rate(id) == Some(rate)
            && output_streams(id).iter().all(|s| {
                stream_format(*s, SEL_VIRTUAL_FORMAT)
                    .is_some_and(|f| (f.sample_rate - rate as f64).abs() < RATE_EPS)
            })
    }

    /// Switches the device's nominal rate and waits (up to 1 s) until the device and its
    /// output streams report it. Fails on an OSStatus (e.g. `'!hog'` while another process
    /// holds the device) or a timeout; [`RateSetError::written`] tells the two apart (after a
    /// timeout the device may still switch later, so the change must be recorded).
    pub(crate) fn set_nominal_rate(
        id: AudioObjectId,
        rate: u32,
    ) -> std::result::Result<(), RateSetError> {
        if rate_settled(id, rate) {
            return Ok(());
        }
        set(id, addr(SEL_NOMINAL_RATE, SCOPE_GLOBAL), &(rate as f64)).map_err(|e| {
            RateSetError {
                written: false,
                message: format!("setting the device rate to {rate} Hz failed: {e}"),
            }
        })?;
        if wait_until(Duration::from_secs(1), || rate_settled(id, rate)) {
            Ok(())
        } else {
            Err(RateSetError {
                written: true,
                message: format!(
                    "the device did not switch to {rate} Hz within 1 s (now {:?})",
                    nominal_rate(id)
                ),
            })
        }
    }

    /// Integer depth of the device's physical format: the minimum over its output streams,
    /// `None` when any stream is float (or unreadable/non-PCM).
    pub(crate) fn physical_bits(id: AudioObjectId) -> Option<u32> {
        let streams = output_streams(id);
        let mut min: Option<u32> = None;
        for s in &streams {
            let bits = integer_bits(&stream_format(*s, SEL_PHYSICAL_FORMAT)?)?;
            min = Some(min.map_or(bits, |m| m.min(bits)));
        }
        min
    }

    /// Sets a stream's physical format and waits (up to 200 ms) for the read-back (a later
    /// change is picked up by the engine's device poll, see `physical_bits`).
    fn set_physical_format(stream: AudioObjectId, f: &Asbd) -> Result<()> {
        set(stream, addr(SEL_PHYSICAL_FORMAT, SCOPE_GLOBAL), f)?;
        let applied = wait_until(Duration::from_millis(200), || {
            stream_format(stream, SEL_PHYSICAL_FORMAT).is_some_and(|c| same_layout(&c, f))
        });
        if !applied {
            tracing::debug!(
                "stream {stream}: physical format not yet {} after 200 ms",
                format_name(f)
            );
        }
        Ok(())
    }

    /// Raises every output stream's physical format to the deepest mixable format available
    /// at the current nominal rate (never lowers it, never changes the rate). Returns the
    /// changes made; failures are logged and leave the stream as it was.
    pub(crate) fn raise_physical_depth(id: AudioObjectId) -> Vec<PhysChange> {
        let mut changes = Vec::new();
        let Some(nominal) = nominal_rate_f64(id) else {
            return changes;
        };
        for (stream_index, stream) in output_streams(id).into_iter().enumerate() {
            let Some(current) = stream_format(stream, SEL_PHYSICAL_FORMAT) else {
                continue;
            };
            let available =
                get_vec::<RangedAsbd>(stream, addr(SEL_AVAILABLE_PHYSICAL, SCOPE_GLOBAL))
                    .unwrap_or_default();
            let Some(best) = best_physical_format(&current, &available, nominal) else {
                continue;
            };
            match set_physical_format(stream, &best) {
                Ok(()) => {
                    tracing::info!(
                        "device {id} stream {stream}: physical format {} -> {} at {nominal} Hz",
                        format_name(&current),
                        format_name(&best)
                    );
                    changes.push(PhysChange {
                        stream_index,
                        orig: current,
                        ours: best,
                    });
                }
                Err(e) => tracing::warn!(
                    "device {id} stream {stream}: raising the physical format to {} failed: {e}",
                    format_name(&best)
                ),
            }
        }
        changes
    }

    /// Some output stream has a deeper mixable physical format at the current nominal rate
    /// than the one it runs at (what [`raise_physical_depth`] would switch to).
    pub(crate) fn physical_raisable(id: AudioObjectId) -> bool {
        let Some(nominal) = nominal_rate_f64(id) else {
            return false;
        };
        output_streams(id).into_iter().any(|stream| {
            let Some(current) = stream_format(stream, SEL_PHYSICAL_FORMAT) else {
                return false;
            };
            let available =
                get_vec::<RangedAsbd>(stream, addr(SEL_AVAILABLE_PHYSICAL, SCOPE_GLOBAL))
                    .unwrap_or_default();
            best_physical_format(&current, &available, nominal).is_some()
        })
    }

    /// Device latency + safety offset (output scope) + the first output stream's latency, in
    /// frames. Unreadable parts count as 0.
    pub(crate) fn presentation_latency_frames(id: AudioObjectId) -> u32 {
        let device = get::<u32>(id, addr(SEL_LATENCY, SCOPE_OUTPUT)).unwrap_or(0);
        let safety = get::<u32>(id, addr(SEL_SAFETY_OFFSET, SCOPE_OUTPUT)).unwrap_or(0);
        let stream = output_streams(id)
            .first()
            .and_then(|s| get::<u32>(*s, addr(SEL_LATENCY, SCOPE_GLOBAL)))
            .unwrap_or(0);
        device.saturating_add(safety).saturating_add(stream)
    }

    pub(super) fn restore_rate(id: AudioObjectId, orig: f64, ours: f64) {
        let current = nominal_rate_f64(id);
        if !current.is_some_and(|c| (c - ours).abs() < RATE_EPS) {
            tracing::info!(
                "device {id}: rate is now {current:?} Hz (not the {ours} Hz we set); not restoring {orig} Hz"
            );
            return;
        }
        if (orig - ours).abs() < RATE_EPS {
            return;
        }
        match set_nominal_rate(id, orig.round() as u32) {
            Ok(()) => tracing::info!("device {id}: rate restored to {orig} Hz"),
            Err(e) => tracing::warn!("device {id}: restoring the rate to {orig} Hz failed: {e}"),
        }
    }

    pub(super) fn restore_physical(id: AudioObjectId, changes: &[PhysChange]) {
        let streams = output_streams(id);
        for c in changes {
            let Some(&stream) = streams.get(c.stream_index) else {
                tracing::info!(
                    "device {id}: output stream {} is gone; not restoring",
                    c.stream_index
                );
                continue;
            };
            let Some(current) = stream_format(stream, SEL_PHYSICAL_FORMAT) else {
                continue;
            };
            if !same_layout(&current, &c.ours) {
                tracing::info!(
                    "device {id} stream {stream}: physical format is now {} (not ours); not restoring",
                    format_name(&current)
                );
                continue;
            }
            // Keep whatever rate the device runs at now.
            let Some(rate) = nominal_rate_f64(id) else {
                continue;
            };
            let orig = Asbd {
                sample_rate: rate,
                ..c.orig
            };
            match set_physical_format(stream, &orig) {
                Ok(()) => tracing::info!(
                    "device {id} stream {stream}: physical format restored to {}",
                    format_name(&orig)
                ),
                Err(e) => tracing::warn!(
                    "device {id} stream {stream}: restoring the physical format failed: {e}"
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TITAN_X: [(f64, f64); 5] = [
        (44_100.0, 44_100.0),
        (48_000.0, 48_000.0),
        (96_000.0, 96_000.0),
        (192_000.0, 192_000.0),
        (384_000.0, 384_000.0),
    ];

    #[test]
    fn pick_rate_exact_or_contained_only() {
        let discrete = [
            (44_100.0, 44_100.0),
            (48_000.0, 48_000.0),
            (96_000.0, 96_000.0),
        ];
        assert_eq!(pick_rate(44_100, &discrete), Some(44_100));
        assert_eq!(pick_rate(48_000, &discrete), Some(48_000));
        // No integer-multiple fallback: 88.2k on a device without 88.2k stays put.
        assert_eq!(pick_rate(88_200, &TITAN_X), None);
        assert_eq!(pick_rate(44_100, &TITAN_X), Some(44_100));
        assert_eq!(pick_rate(384_000, &TITAN_X), Some(384_000));
        // Continuous ranges.
        assert_eq!(pick_rate(44_100, &[(8_000.0, 192_000.0)]), Some(44_100));
        assert_eq!(pick_rate(22_050, &[(8_000.0, 192_000.0)]), Some(22_050));
        assert_eq!(pick_rate(384_000, &[(8_000.0, 192_000.0)]), None);
        // Unknown ranges / unknown source rate.
        assert_eq!(pick_rate(44_100, &[]), None);
        assert_eq!(pick_rate(0, &[(0.0, 192_000.0)]), None);
    }

    #[test]
    fn supported_rates_are_common_rates_the_device_takes() {
        assert_eq!(
            supported_rates(&TITAN_X),
            vec![44_100, 48_000, 96_000, 192_000, 384_000]
        );
        assert_eq!(
            supported_rates(&[(8_000.0, 192_000.0)]),
            vec![44_100, 48_000, 88_200, 96_000, 176_400, 192_000]
        );
        assert!(supported_rates(&[]).is_empty());
    }

    /// The engine's macOS gapless-successor check is `needs_rate_reopen(current, src,
    /// supported_rates(ranges))`: it can only be true for a rate `pick_rate` accepts.
    #[test]
    fn rate_switch_never_without_pick_rate() {
        use super::super::output_wasapi::needs_rate_reopen;
        let range_sets: [&[(f64, f64)]; 4] = [
            &TITAN_X,
            &[(8_000.0, 192_000.0)],
            &[(48_000.0, 48_000.0)],
            &[],
        ];
        let sources = [
            None,
            Some(0),
            Some(8_000),
            Some(22_050),
            Some(32_000),
            Some(44_100),
            Some(48_000),
            Some(88_200),
            Some(96_000),
            Some(176_400),
            Some(192_000),
            Some(352_800),
            Some(384_000),
            Some(705_600),
        ];
        for ranges in range_sets {
            let caps = supported_rates(ranges);
            for current in [44_100, 48_000, 96_000] {
                for src in sources {
                    let switch = needs_rate_reopen(current, src, &caps);
                    let picked = src.and_then(|s| pick_rate(s, ranges));
                    if switch {
                        assert_eq!(picked, src, "{ranges:?} {current} {src:?}");
                        assert_ne!(picked, Some(current));
                    }
                    if picked.is_none() {
                        assert!(!switch, "{ranges:?} {current} {src:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn rate_changed_truth_table() {
        assert!(!rate_changed(48_000, Some(48_000)));
        assert!(rate_changed(48_000, Some(44_100)));
        assert!(rate_changed(44_100, Some(96_000)));
        assert!(!rate_changed(48_000, None), "unreadable: no reopen");
        assert!(
            !rate_changed(0, Some(48_000)),
            "unknown open rate: no reopen"
        );
        assert!(!rate_changed(48_000, Some(0)));
    }

    fn int(bits: u32, container: u32, ch: u32) -> Asbd {
        Asbd {
            sample_rate: 48_000.0,
            format_id: FORMAT_LPCM,
            format_flags: FLAG_SIGNED_INTEGER
                | if bits == container * 8 {
                    FLAG_PACKED
                } else {
                    0
                },
            bytes_per_packet: container * ch,
            frames_per_packet: 1,
            bytes_per_frame: container * ch,
            channels_per_frame: ch,
            bits_per_channel: bits,
            reserved: 0,
        }
    }

    fn float32(ch: u32) -> Asbd {
        Asbd {
            format_flags: FLAG_FLOAT | FLAG_PACKED,
            ..int(32, 4, ch)
        }
    }

    fn ranged(format: Asbd, min: f64, max: f64) -> RangedAsbd {
        RangedAsbd {
            format,
            sample_rate_range: AudioValueRange {
                minimum: min,
                maximum: max,
            },
        }
    }

    #[test]
    fn physical_format_ranking() {
        let ranks: Vec<u32> = [
            float32(2),
            int(32, 4, 2),
            int(24, 4, 2),
            int(24, 3, 2),
            int(16, 2, 2),
        ]
        .iter()
        .map(|f| depth_rank(f).unwrap())
        .collect();
        assert!(ranks.windows(2).all(|w| w[0] > w[1]), "{ranks:?}");
        assert_eq!(
            integer_bits(&int(24, 4, 2)),
            Some(24),
            "24-in-32 counts as 24"
        );
        assert_eq!(integer_bits(&int(16, 2, 2)), Some(16));
        assert_eq!(integer_bits(&float32(2)), None);
        assert_eq!(format_name(&int(24, 4, 2)), "I24in32");
        assert_eq!(format_name(&int(16, 2, 2)), "I16");
        assert_eq!(format_name(&float32(2)), "F32");
        assert_eq!(fourcc_text(0x2168_6f67), "'!hog'");
        assert_eq!(fourcc_text(u32::MAX), "-1");
    }

    #[test]
    fn best_physical_format_raises_only_with_same_rate_and_channels() {
        let cur = int(16, 2, 2);
        let non_mixable = Asbd {
            format_flags: int(32, 4, 2).format_flags | FLAG_NON_MIXABLE,
            ..int(32, 4, 2)
        };
        let avail = [
            ranged(int(16, 2, 2), 44_100.0, 96_000.0),
            // Deeper, but only at another rate.
            ranged(int(32, 4, 2), 96_000.0, 96_000.0),
            // Deeper, but exclusive-only.
            ranged(non_mixable, 44_100.0, 96_000.0),
            // Deeper, wrong channel count.
            ranged(int(24, 4, 8), 44_100.0, 96_000.0),
            ranged(int(24, 3, 2), 44_100.0, 96_000.0),
            ranged(int(24, 4, 2), 48_000.0, 48_000.0),
        ];
        let best = best_physical_format(&cur, &avail, 48_000.0).expect("raised");
        assert_eq!(best.bits_per_channel, 24);
        assert_eq!(best.bytes_per_frame, 8, "24-in-32 beats packed 24");
        assert_eq!(best.sample_rate, 48_000.0, "the rate never changes");
        // At 96 kHz the int32 entry is eligible and wins.
        let best = best_physical_format(&cur, &avail, 96_000.0).expect("raised");
        assert_eq!((best.bits_per_channel, best.sample_rate), (32, 96_000.0));
        // A zero rate in the format itself (any rate in range) gets the nominal rate.
        let any_rate = Asbd {
            sample_rate: 0.0,
            ..int(24, 3, 2)
        };
        let best =
            best_physical_format(&cur, &[ranged(any_rate, 8_000.0, 192_000.0)], 44_100.0).unwrap();
        assert_eq!(best.sample_rate, 44_100.0);
    }

    #[test]
    fn best_physical_format_never_lowers() {
        let avail = [
            ranged(int(16, 2, 2), 44_100.0, 192_000.0),
            ranged(int(24, 3, 2), 44_100.0, 192_000.0),
            ranged(int(24, 4, 2), 44_100.0, 192_000.0),
        ];
        // Already at the best available: nothing.
        assert_eq!(best_physical_format(&int(24, 4, 2), &avail, 48_000.0), None);
        // Deeper than anything available: nothing.
        assert_eq!(best_physical_format(&int(32, 4, 2), &avail, 48_000.0), None);
        assert_eq!(best_physical_format(&float32(2), &avail, 48_000.0), None);
        // Nothing eligible / nothing available.
        assert_eq!(best_physical_format(&int(16, 2, 2), &avail, 22_050.0), None);
        assert_eq!(best_physical_format(&int(16, 2, 2), &[], 48_000.0), None);
        // Non-PCM current format: left alone.
        let ac3 = Asbd {
            format_id: u32::from_be_bytes(*b"ac-3"),
            ..int(16, 2, 2)
        };
        assert_eq!(best_physical_format(&ac3, &avail, 48_000.0), None);
    }

    #[test]
    fn device_restore_keeps_the_first_original() {
        let mut r = DeviceRestore::new(7, None);
        assert!(r.is_empty());
        r.note_rate(48_000.0, 44_100.0);
        let mut later = DeviceRestore::new(7, None);
        later.note_rate(44_100.0, 96_000.0);
        later.note_phys(PhysChange {
            stream_index: 0,
            orig: int(16, 2, 2),
            ours: int(24, 4, 2),
        });
        r.merge(later);
        assert_eq!((r.orig_rate, r.our_rate), (Some(48_000.0), Some(96_000.0)));
        r.note_phys(PhysChange {
            stream_index: 0,
            orig: int(24, 4, 2),
            ours: int(32, 4, 2),
        });
        assert_eq!(r.orig_phys.len(), 1);
        assert_eq!(r.orig_phys[0].orig, int(16, 2, 2));
        assert_eq!(r.orig_phys[0].ours, int(32, 4, 2));
        assert!(!r.is_empty());
    }

    /// A replugged device comes back with another HAL id but the same UID: it is the same
    /// device, and its first original state survives.
    #[test]
    fn device_restore_is_keyed_by_uid() {
        let mut r = DeviceRestore::new(7, Some("usb-dac".into()));
        r.note_rate(48_000.0, 44_100.0);
        assert!(r.is_device(7, Some("usb-dac")));
        assert!(r.is_device(12, Some("usb-dac")), "replugged: new id, same UID");
        assert!(!r.is_device(7, Some("other")), "id reused by another device");
        assert!(r.is_device(7, None), "UID unreadable: by id");
        assert!(!r.is_device(12, None));
        let mut later = DeviceRestore::new(12, Some("usb-dac".into()));
        later.note_rate(44_100.0, 96_000.0);
        r.merge(later);
        assert_eq!(r.id, 12, "the latest id is kept");
        assert_eq!((r.orig_rate, r.our_rate), (Some(48_000.0), Some(96_000.0)));
        // Without a UID, by id only.
        let r = DeviceRestore::new(7, None);
        assert!(r.is_device(7, Some("x")));
        assert!(!r.is_device(8, Some("x")));
    }

    /// The open switches the device only to rates the load/gapless decisions reopen for.
    #[test]
    fn mac_switch_target_follows_the_reopen_rule() {
        use super::super::output_wasapi::needs_rate_reopen;
        let ranges = [(8_000.0, 192_000.0)];
        assert_eq!(mac_switch_target(Some(44_100), &ranges), Some(44_100));
        assert_eq!(mac_switch_target(Some(96_000), &TITAN_X), Some(96_000));
        // In the device range but not a common rate: never switched to.
        for low in [8_000, 16_000, 22_050, 32_000] {
            assert_eq!(mac_switch_target(Some(low), &ranges), None, "{low}");
        }
        assert_eq!(mac_switch_target(Some(88_200), &TITAN_X), None);
        assert_eq!(mac_switch_target(None, &ranges), None);
        for ranges in [&ranges[..], &TITAN_X[..], &[]] {
            let caps = supported_rates(ranges);
            for current in [44_100, 48_000] {
                for src in [8_000, 22_050, 32_000, 44_100, 48_000, 88_200, 96_000, 384_000] {
                    let picked = mac_switch_target(Some(src), ranges);
                    assert_eq!(
                        picked.is_some_and(|r| r != current),
                        needs_rate_reopen(current, Some(src), &caps),
                        "{ranges:?} {current} {src}"
                    );
                }
            }
        }
    }

    /// Read-only probe of the real HAL (never changes any device): the helpers agree with
    /// each other on whatever default output this machine has (or report nothing).
    #[cfg(target_os = "macos")]
    #[test]
    fn hal_reads_are_consistent() {
        let Some(id) = device_id(None) else { return };
        let Some(rate) = nominal_rate(id) else { return };
        let ranges = rate_ranges(id);
        if !ranges.is_empty() {
            assert_eq!(pick_rate(rate, &ranges), Some(rate), "{ranges:?}");
        }
        if let Some(name) = device_name(id) {
            // The name lookup finds this device unless another output device shares the name.
            if let Some(found) = device_id(Some(&name)) {
                assert_eq!(found, id);
            }
        }
        if let Some(bits) = physical_bits(id) {
            assert!((8..=32).contains(&bits), "{bits}");
        }
        if let Some(uid) = device_uid(id) {
            assert_eq!(imp::device_for_uid(&uid), Some(id));
        }
        assert!(imp::device_for_uid("\u{1}no such uid\u{1}").is_none());
        let _ = physical_raisable(id);
        // Latency is a small number of frames on any real device (AirPlay ~2 s at most).
        assert!(presentation_latency_frames(id) < rate * 10);
        assert!(device_id(Some("\u{1}no such device\u{1}")).is_none());
    }
}
