//! Description of the audible track's signal chain ([`SignalPath`], in `EngineSnapshot`).

use super::channel_tools::ChannelTools;
use super::convert::ResamplerKind;
use super::crossfeed::CrossfeedLevel;
use super::low_volume::LowVolumeBoost;
use super::normalization::GainSource;
use super::DeviceInfo;

/// What happens to the audible track between the file and the device.
#[derive(Clone, Debug, PartialEq)]
pub struct SignalPath {
    /// Source codec (symphonia short name, e.g. "flac", "mp3", "pcm_s16le").
    pub codec: String,
    pub source_rate: u32,
    /// Bits per sample of the source, when the codec has one (lossless/PCM).
    pub source_bits: Option<u32>,
    pub source_channels: u16,
    /// The source rate differs from the device rate.
    pub resampled: bool,
    /// The resampler in use (`Some` only when `resampled`).
    pub resampler: Option<ResamplerKind>,
    /// Source channels differ from the device channels (up/down-mix).
    pub channels_mapped: bool,
    /// The output device (rate, format, channels, ...).
    pub output: DeviceInfo,
    /// The 10-band EQ is active (enabled and not flat).
    pub eq: bool,
    /// The parametric EQ is active (enabled with at least one effective filter or a preamp).
    pub parametric_eq: bool,
    /// Boost of the low-volume compensation at the current volume (`None` while it does
    /// nothing). Unchanged by mute.
    pub low_volume: Option<LowVolumeBoost>,
    /// Crossfeed level, when crossfeed is enabled and the output is stereo.
    pub crossfeed: Option<CrossfeedLevel>,
    /// Channel tools (swap, polarity, balance), when they change the signal: not neutral and
    /// the output has at least two channels.
    pub channel_tools: Option<ChannelTools>,
    /// Normalization gain of this track (dB; 0 when off or without loudness data).
    pub normalization_db: f32,
    pub normalization_source: GainSource,
    /// Fixed attenuation of the EQ stage (dB, <= 0): automatic headroom for EQ boosts, the
    /// resample headroom and the trim of [`super::AudioEngine::set_eq_chain`].
    pub headroom_db: f32,
    /// Effective volume (0 when muted).
    pub volume: f32,
    /// Volume differs from 1.0 (or muted).
    pub volume_active: bool,
    /// The output limiter changed samples within the last second.
    pub limiter_engaged: bool,
    /// The device receives the decoded samples unchanged: equal rate and channels, every
    /// stage off/unity, volume exactly 1.0, and a device that holds every source sample (see
    /// `source_fits_device`): an integer source of at most 24 bits (what the engine's f32 path
    /// carries exactly) no wider than the device format, or an f32/lossy source on a float
    /// device.
    pub bit_perfect: bool,
}

/// Effective resolution (bits) of a device sample format name ("I16", "F32", ...).
fn format_bits(fmt: &str) -> Option<u32> {
    let f = fmt.trim().to_ascii_uppercase();
    match f.as_str() {
        // f32 represents every integer sample up to 24 bits exactly.
        "F32" => Some(24),
        "F64" => Some(53),
        _ => {
            let digits = f.strip_prefix('I').or_else(|| f.strip_prefix('U'))?;
            let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
            // "I24in32": 24 significant bits in a 32-bit container.
            match &digits[end..] {
                "" | "IN32" => digits[..end].parse().ok(),
                _ => None,
            }
        }
    }
}

/// Integer bits the engine carries exactly: every source is decoded into f32 (24-bit
/// mantissa), so deeper integer sources are already rounded before they reach the device.
const ENGINE_INT_BITS: u32 = 24;

/// Lossy codecs (symphonia short names): their decoded samples are arbitrary floats.
fn is_lossy(codec: &str) -> bool {
    matches!(codec, "mp1" | "mp2" | "mp3" | "aac" | "vorbis" | "opus")
}

/// Whether a device carries every decoded sample of a source exactly, i.e. the output stage
/// neither rounds nor clips it (the one bit-depth rule behind both [`SignalPath::bit_perfect`]
/// and the dither gate).
///
/// - `codec`/`source_bits`: the source ([`super::source::TrackMeta`]);
/// - `device_fmt`: the stream format ("F32", "I16", "I24in32", ...);
/// - `physical_bits`: macOS, the integer depth the system converts a float stream to.
///
/// f64 sources are already rounded to f32 by the decoder; f32 sources fit only a float
/// device; integer sources fit when they are no wider than the device and at most 24 bits;
/// sources without a depth fit a float device, and an integer device unless lossy (ADPCM and
/// lossless codecs of unknown depth count as fitting).
pub(crate) fn source_fits_device(
    codec: &str,
    source_bits: Option<u32>,
    device_fmt: &str,
    physical_bits: Option<u32>,
) -> bool {
    let fmt = device_fmt.trim().to_ascii_uppercase();
    let float_dev = (fmt == "F32" || fmt == "F64") && physical_bits.is_none();
    if codec.starts_with("pcm_f64") {
        return false;
    }
    if codec.starts_with("pcm_f") {
        return float_dev;
    }
    let dev_bits = match (format_bits(&fmt), physical_bits) {
        (Some(d), Some(p)) => Some(d.min(p)),
        (d, None) => d,
        (None, p) => p,
    };
    match (source_bits, dev_bits) {
        (Some(s), Some(d)) => s <= d.min(ENGINE_INT_BITS),
        (None, _) => float_dev || !is_lossy(codec),
        (Some(_), None) => false,
    }
}

impl SignalPath {
    /// The device format can carry every source sample exactly (see [`source_fits_device`]).
    fn device_holds_source(&self) -> bool {
        source_fits_device(
            &self.codec,
            self.source_bits,
            &self.output.sample_format,
            self.output.physical_bits,
        )
    }

    /// Recomputes [`SignalPath::bit_perfect`] from the other fields.
    pub(crate) fn compute_bit_perfect(&self) -> bool {
        let wide_enough = self.device_holds_source();
        !self.resampled
            && !self.channels_mapped
            && !self.eq
            && !self.parametric_eq
            && self.low_volume.is_none()
            && self.crossfeed.is_none()
            && self.channel_tools.is_none()
            && self.normalization_db == 0.0
            && self.headroom_db == 0.0
            && self.volume == 1.0
            && wide_enough
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain() -> SignalPath {
        let mut s = SignalPath {
            codec: "flac".into(),
            source_rate: 48_000,
            source_bits: Some(16),
            source_channels: 2,
            resampled: false,
            resampler: None,
            channels_mapped: false,
            output: DeviceInfo {
                name: "dev".into(),
                sample_rate: 48_000,
                channels: 2,
                sample_format: "F32".into(),
                ..Default::default()
            },
            eq: false,
            parametric_eq: false,
            low_volume: None,
            crossfeed: None,
            channel_tools: None,
            normalization_db: 0.0,
            normalization_source: GainSource::None,
            headroom_db: 0.0,
            volume: 1.0,
            volume_active: false,
            limiter_engaged: false,
            bit_perfect: false,
        };
        s.bit_perfect = s.compute_bit_perfect();
        s
    }

    #[test]
    fn bit_perfect_only_when_everything_is_off() {
        assert!(plain().compute_bit_perfect());
        let cases: [fn(&mut SignalPath); 11] = [
            |s| s.resampled = true,
            |s| s.channels_mapped = true,
            |s| s.eq = true,
            |s| s.parametric_eq = true,
            |s| s.low_volume = Some(LowVolumeBoost { low_db: 0.4, high_db: 0.2 }),
            |s| s.crossfeed = Some(CrossfeedLevel::Strong),
            |s| s.channel_tools = Some(ChannelTools { invert_left: true, ..Default::default() }),
            |s| s.normalization_db = -3.0,
            |s| s.headroom_db = -1.0,
            |s| s.volume = 0.5,
            |s| {
                s.source_bits = Some(24);
                s.output.sample_format = "I16".into();
            },
        ];
        for (i, f) in cases.iter().enumerate() {
            let mut s = plain();
            f(&mut s);
            assert!(!s.compute_bit_perfect(), "case {i}");
        }
        let mut s = plain();
        s.output.sample_format = "I16".into();
        assert!(s.compute_bit_perfect(), "16-bit source on a 16-bit device");
        s.source_bits = None;
        assert!(s.compute_bit_perfect(), "unknown source depth (lossless)");

        // A lossy decode is arbitrary f32: exact on a float device only.
        let mut m = plain();
        m.codec = "mp3".into();
        m.source_bits = None;
        m.output.sample_format = "I16".into();
        assert!(!m.compute_bit_perfect(), "mp3 on I16");
        m.output.sample_format = "I32".into();
        assert!(!m.compute_bit_perfect(), "mp3 on I32");
        m.output.sample_format = "F32".into();
        assert!(m.compute_bit_perfect(), "mp3 on F32");
        // ... but not when the system converts the float stream to 16-bit integers (macOS).
        m.output.physical_bits = Some(16);
        assert!(
            !m.compute_bit_perfect(),
            "mp3 on F32 with a 16-bit physical format"
        );
    }

    #[test]
    fn source_fits_device_follows_the_f32_engine_path() {
        let fits = |codec: &str, bits: Option<u32>, fmt: &str, phys: Option<u32>| {
            source_fits_device(codec, bits, fmt, phys)
        };
        // 32-bit integers are rounded to 24 bits by the f32 decode.
        assert!(!fits("pcm_s32le", Some(32), "I32", None));
        assert!(!fits("pcm_s32le", Some(32), "F64", None));
        assert!(fits("flac", Some(24), "I32", None));
        assert!(fits("flac", Some(24), "I24in32", None));
        assert!(!fits("flac", Some(24), "I16", None));
        assert!(fits("flac", Some(16), "I16", None));
        // macOS: a float stream to a device with an integer physical format.
        assert!(!fits("flac", Some(24), "F32", Some(16)));
        assert!(fits("flac", Some(16), "F32", Some(16)));
        assert!(fits("flac", Some(24), "F32", Some(32)));
        assert!(fits("flac", Some(24), "F32", Some(24)));
        // Float sources.
        assert!(fits("pcm_f32le", Some(32), "F32", None));
        assert!(!fits("pcm_f32le", Some(32), "F32", Some(24)));
        assert!(!fits("pcm_f32le", Some(32), "I32", None));
        assert!(!fits("pcm_f64le", Some(64), "F64", None));
        // No depth: lossy needs a float device; ADPCM / unknown lossless count as fitting.
        for lossy in ["mp3", "aac", "vorbis", "opus", "mp2", "mp1"] {
            assert!(!fits(lossy, None, "I16", None), "{lossy}");
            assert!(!fits(lossy, None, "I24", None), "{lossy}");
            assert!(fits(lossy, None, "F32", None), "{lossy}");
        }
        assert!(fits("adpcm_ima_wav", None, "I16", None));
        assert!(fits("flac", None, "I16", None));
        // Unknown device format: an integer source cannot be shown to fit.
        assert!(!fits("flac", Some(16), "weird", None));
        assert!(fits("flac", Some(16), "weird", Some(24)));
    }

    #[test]
    fn format_bits_parses_cpal_names() {
        assert_eq!(format_bits("I16"), Some(16));
        assert_eq!(format_bits("I24"), Some(24));
        assert_eq!(format_bits("U8"), Some(8));
        assert_eq!(format_bits("F32"), Some(24));
        assert_eq!(format_bits("I24in32"), Some(24));
        assert_eq!(format_bits("I24IN32"), Some(24));
        assert_eq!(format_bits("I32"), Some(32));
        assert_eq!(format_bits("weird"), None);
        assert_eq!(format_bits("I24in16"), None);
    }

    #[test]
    fn bit_perfect_with_24_in_32_devices_and_float_sources() {
        // 32-bit integer source on a device that only took 24 significant bits: truncated.
        let mut s = plain();
        s.source_bits = Some(32);
        s.output.sample_format = "I24in32".into();
        assert!(!s.compute_bit_perfect());
        // A 24-bit source fits it exactly.
        s.source_bits = Some(24);
        assert!(s.compute_bit_perfect());

        // A float source is exact on a float device only.
        let mut f = plain();
        f.codec = "pcm_f32le".into();
        f.source_bits = Some(32);
        f.output.sample_format = "F32".into();
        assert!(f.compute_bit_perfect(), "float to float");
        f.output.sample_format = "I32".into();
        assert!(!f.compute_bit_perfect(), "float to int32 rounds and clips");
        f.codec = "pcm_f64le".into();
        f.output.sample_format = "F32".into();
        assert!(!f.compute_bit_perfect(), "f64 to f32 loses precision");
        f.output.sample_format = "F64".into();
        assert!(!f.compute_bit_perfect(), "f64 source is decoded to f32");

        // A 32-bit integer source is rounded to 24 bits by the f32 engine path.
        let mut i = plain();
        i.codec = "pcm_s32le".into();
        i.source_bits = Some(32);
        i.output.sample_format = "I32".into();
        assert!(!i.compute_bit_perfect(), "32-bit int source on I32");
        i.codec = "flac".into();
        i.source_bits = Some(24);
        assert!(i.compute_bit_perfect(), "24-bit on I32");
    }
}
