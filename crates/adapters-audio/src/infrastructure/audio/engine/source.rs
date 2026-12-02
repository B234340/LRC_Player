//! Track decoding (symphonia): open/probe, packet filtering by track id, buffer-spec driven
//! format detection, fast accurate seeking, and metadata probing without decoding.

use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, MetadataRevision, StandardTagKey};
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

use super::convert::SourceFormat;
use super::normalization::{parse_gain_db, parse_peak, ReplayGainTags};

/// Static information about a track, obtained without decoding audio.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackInfo {
    pub path: PathBuf,
    /// From the container's frame count / time base (no decode). `None` if unknown.
    pub duration_ms: Option<u64>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
}

/// Probes `path` for duration, format and tags. Reads only headers/metadata (fast).
pub fn probe_track(path: impl AsRef<Path>) -> Result<TrackInfo> {
    let path = path.as_ref();
    let (format, mut probed_meta) = open_format(path)?;
    let track = select_track(format.as_ref())?;
    let mut info = info_from_track(path, track);
    if let Some(m) = probed_meta.as_mut() {
        if let Some(rev) = m.get().as_ref().and_then(|m| m.current().cloned()) {
            apply_tags(&mut info, &rev);
        }
    }
    let mut format = format;
    if let Some(rev) = format.metadata().skip_to_latest() {
        apply_tags(&mut info, rev);
    }
    Ok(info)
}

/// Runs `f` and turns a panic into an error. symphonia panics on some malformed files (for
/// example a WAV whose `fmt ` chunk says 0 Hz); on the engine thread such a panic would end
/// playback for the rest of the session without any event.
pub(crate) fn guard<T>(what: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(result) => result,
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            tracing::error!("{what} panicked: {detail}");
            Err(anyhow!("{what}: the file is damaged or unsupported ({detail})"))
        }
    }
}

type ProbedMeta = Option<symphonia::core::probe::ProbedMetadata>;

fn open_format(path: &Path) -> Result<(Box<dyn FormatReader>, ProbedMeta)> {
    guard("reading the file header", || open_format_unguarded(path))
}

fn open_format_unguarded(path: &Path) -> Result<(Box<dyn FormatReader>, ProbedMeta)> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let format_opts = FormatOptions {
        enable_gapless: true,
        ..Default::default()
    };
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &format_opts, &MetadataOptions::default())
        .with_context(|| format!("unsupported or corrupt file {}", path.display()))?;
    Ok((probed.format, Some(probed.metadata)))
}

fn select_track(format: &dyn FormatReader) -> Result<&symphonia::core::formats::Track> {
    format
        .default_track()
        .filter(|t| t.codec_params.codec != CODEC_TYPE_NULL && t.codec_params.sample_rate.is_some())
        .or_else(|| {
            format.tracks().iter().find(|t| {
                t.codec_params.codec != CODEC_TYPE_NULL && t.codec_params.sample_rate.is_some()
            })
        })
        .ok_or_else(|| anyhow!("no decodable audio track"))
}

fn info_from_track(path: &Path, track: &symphonia::core::formats::Track) -> TrackInfo {
    let p = &track.codec_params;
    let duration_ms = match (p.n_frames, p.time_base, p.sample_rate) {
        (Some(n), Some(tb), _) => Some(time_to_ms(tb.calc_time(n))),
        // u128: a corrupt header can claim an absurd frame count.
        (Some(n), None, Some(sr)) if sr > 0 => Some((n as u128 * 1000 / sr as u128) as u64),
        _ => None,
    };
    TrackInfo {
        path: path.to_path_buf(),
        duration_ms,
        sample_rate: p.sample_rate,
        channels: p.channels.map(|c| c.count() as u16),
        ..Default::default()
    }
}

/// Source properties used by the engine (signal path, normalization).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct TrackMeta {
    /// symphonia codec short name ("flac", "mp3", "pcm_s16le", ...).
    pub(crate) codec: &'static str,
    pub(crate) sample_rate: u32,
    pub(crate) bits: Option<u32>,
    pub(crate) channels: u16,
    pub(crate) replay_gain: ReplayGainTags,
}

fn meta_from_track(track: &symphonia::core::formats::Track) -> TrackMeta {
    let p = &track.codec_params;
    TrackMeta {
        codec: symphonia::default::get_codecs()
            .get_codec(p.codec)
            .map(|d| d.short_name)
            .unwrap_or("unknown"),
        sample_rate: p.sample_rate.unwrap_or(0),
        bits: p.bits_per_sample.or(p.bits_per_coded_sample),
        channels: p.channels.map(|c| c.count() as u16).unwrap_or(0),
        replay_gain: ReplayGainTags::default(),
    }
}

/// Which ReplayGain field a tag holds: the standard key, else the raw key's last component
/// (handles `REPLAYGAIN_TRACK_GAIN`, ID3 `TXXX:replaygain_track_gain`, MP4
/// `----:com.apple.iTunes:replaygain_track_gain`, any case).
fn replay_gain_field(tag: &symphonia::core::meta::Tag) -> Option<u8> {
    match tag.std_key {
        Some(StandardTagKey::ReplayGainTrackGain) => return Some(0),
        Some(StandardTagKey::ReplayGainTrackPeak) => return Some(1),
        Some(StandardTagKey::ReplayGainAlbumGain) => return Some(2),
        Some(StandardTagKey::ReplayGainAlbumPeak) => return Some(3),
        _ => {}
    }
    let key = tag.key.rsplit(':').next().unwrap_or(&tag.key).trim();
    let key = key.to_ascii_uppercase();
    match key.as_str() {
        "REPLAYGAIN_TRACK_GAIN" => Some(0),
        "REPLAYGAIN_TRACK_PEAK" => Some(1),
        "REPLAYGAIN_ALBUM_GAIN" => Some(2),
        "REPLAYGAIN_ALBUM_PEAK" => Some(3),
        _ => None,
    }
}

/// Fills missing ReplayGain values from `tags` (the first valid value of each field wins).
pub(crate) fn apply_replay_gain<'a>(
    rg: &mut ReplayGainTags,
    tags: impl IntoIterator<Item = &'a symphonia::core::meta::Tag>,
) {
    for tag in tags {
        let Some(field) = replay_gain_field(tag) else {
            continue;
        };
        let v = tag.value.to_string();
        match field {
            0 if rg.track_gain_db.is_none() => rg.track_gain_db = parse_gain_db(&v),
            1 if rg.track_peak.is_none() => rg.track_peak = parse_peak(&v),
            2 if rg.album_gain_db.is_none() => rg.album_gain_db = parse_gain_db(&v),
            3 if rg.album_peak.is_none() => rg.album_peak = parse_peak(&v),
            _ => {}
        }
    }
}

fn time_to_ms(t: Time) -> u64 {
    t.seconds
        .saturating_mul(1000)
        .saturating_add((t.frac * 1000.0).round() as u64)
}

fn apply_tags(info: &mut TrackInfo, rev: &MetadataRevision) {
    for tag in rev.tags() {
        let slot = match tag.std_key {
            Some(StandardTagKey::TrackTitle) => &mut info.title,
            Some(StandardTagKey::Artist) => &mut info.artist,
            Some(StandardTagKey::Album) => &mut info.album,
            _ => continue,
        };
        if slot.is_none() {
            let v = tag.value.to_string();
            if !v.trim().is_empty() {
                *slot = Some(v);
            }
        }
    }
}

/// Corrupt packets in a row before a track is abandoned.
const MAX_CONSECUTIVE_ERRORS: u32 = 64;

/// An open, decodable track.
pub(crate) struct TrackSource {
    path: PathBuf,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    sample_rate: u32,
    info: TrackInfo,
    meta: TrackMeta,
    sample_buf: Option<SampleBuffer<f32>>,
    /// Range of `sample_buf.samples()` holding the current block.
    block: (usize, usize),
    /// After a seek: discard decoded audio before this timestamp (track time base units).
    discard_until_ts: Option<u64>,
    eof: bool,
    consecutive_errors: u32,
}

impl TrackSource {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        guard("opening the track", || Self::open_unguarded(path))
    }

    fn open_unguarded(path: &Path) -> Result<Self> {
        let (format, mut probed_meta) = open_format_unguarded(path)?;
        let track = select_track(format.as_ref())?;
        let track_id = track.id;
        let mut info = info_from_track(path, track);
        let mut meta = meta_from_track(track);
        let time_base = track.codec_params.time_base;
        let sample_rate = track.codec_params.sample_rate.unwrap_or(44_100);
        let decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .with_context(|| format!("no decoder for {}", path.display()))?;
        if let Some(m) = probed_meta.as_mut() {
            if let Some(rev) = m.get().as_ref().and_then(|m| m.current().cloned()) {
                apply_tags(&mut info, &rev);
                apply_replay_gain(&mut meta.replay_gain, rev.tags());
            }
        }
        let mut format = format;
        if let Some(rev) = format.metadata().skip_to_latest() {
            apply_tags(&mut info, rev);
            apply_replay_gain(&mut meta.replay_gain, rev.tags());
        }
        Ok(Self {
            path: path.to_path_buf(),
            format,
            decoder,
            track_id,
            time_base,
            sample_rate,
            info,
            meta,
            sample_buf: None,
            block: (0, 0),
            discard_until_ts: None,
            eof: false,
            consecutive_errors: 0,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn info(&self) -> &TrackInfo {
        &self.info
    }

    pub(crate) fn meta(&self) -> &TrackMeta {
        &self.meta
    }

    fn ts_to_frames(&self, ts: u64) -> u64 {
        match self.time_base {
            Some(tb) if tb.numer == 1 && tb.denom == self.sample_rate => ts,
            Some(tb) => {
                (ts as u128 * tb.numer as u128 * self.sample_rate as u128 / tb.denom.max(1) as u128)
                    as u64
            }
            None => ts,
        }
    }

    fn ms_to_ts(&self, ms: u64) -> u64 {
        let time = Time::new(ms / 1000, (ms % 1000) as f64 / 1000.0);
        match self.time_base {
            Some(tb) => tb.calc_timestamp(time),
            None => ms * self.sample_rate as u64 / 1000,
        }
    }

    /// Seeks so that the next decoded frame is exactly at `ms` (sample accurate). Uses the
    /// container's seek index (no decode-from-start). Seeking past the end yields EOF.
    pub(crate) fn seek_ms(&mut self, ms: u64) -> Result<()> {
        let result = guard("seeking", || self.seek_ms_unguarded(ms));
        if result.is_err() {
            // The reader's state is unknown after a panic: end the track instead of reading on.
            self.eof = true;
        }
        result
    }

    fn seek_ms_unguarded(&mut self, ms: u64) -> Result<()> {
        self.eof = false;
        self.block = (0, 0);
        let required = self.ms_to_ts(ms);
        let res = self.format.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::new(ms / 1000, (ms % 1000) as f64 / 1000.0),
                track_id: Some(self.track_id),
            },
        );
        self.decoder.reset();
        match res {
            Ok(seeked) => {
                self.discard_until_ts = Some(seeked.required_ts);
                Ok(())
            }
            Err(SymError::SeekError(symphonia::core::errors::SeekErrorKind::OutOfRange)) => {
                self.eof = true;
                Ok(())
            }
            // The MP3 / ADTS readers report a seek past the end as a read hitting EOF. Treated
            // as "unseekable" it would re-open the file and decode all of it (seconds of work on
            // the engine thread for a long file) just to find that there is nothing left.
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                self.eof = true;
                Ok(())
            }
            Err(e) => {
                // Unseekable stream: reopen and skip by decoding (slow fallback, rare).
                tracing::warn!(
                    "seek failed on {} ({e}); falling back to decode-skip",
                    self.path.display()
                );
                let mut fresh = TrackSource::open(&self.path.clone())?;
                fresh.discard_until_ts = Some(required);
                *self = fresh;
                Ok(())
            }
        }
    }

    /// Decodes the next block. Returns its format, or `None` at end of stream. The samples
    /// are available through [`TrackSource::block`] until the next call.
    pub(crate) fn decode_next(&mut self) -> Result<Option<SourceFormat>> {
        let result = guard("decoding", || self.decode_next_unguarded());
        if result.is_err() {
            self.eof = true;
        }
        result
    }

    fn decode_next_unguarded(&mut self) -> Result<Option<SourceFormat>> {
        if self.eof {
            return Ok(None);
        }
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    self.eof = true;
                    return Ok(None);
                }
                Err(SymError::ResetRequired) => {
                    // Chained stream with a new track list: treat as end of this track.
                    self.eof = true;
                    return Ok(None);
                }
                Err(SymError::IoError(e)) => {
                    self.eof = true;
                    return Err(anyhow!("read error: {e}"));
                }
                Err(SymError::DecodeError(e)) => {
                    // Corrupt container data (bad frame header, lost sync...): the reader
                    // resynchronises on the next call. Give up only on a long run of errors.
                    self.consecutive_errors += 1;
                    tracing::debug!("demux error in {}: {e}", self.path.display());
                    if self.consecutive_errors > MAX_CONSECUTIVE_ERRORS {
                        self.eof = true;
                        return Err(anyhow!("too many demux errors: {e}"));
                    }
                    continue;
                }
                Err(e) => {
                    self.eof = true;
                    return Err(anyhow!("demux error: {e}"));
                }
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            let packet_ts = packet.ts();
            let decoded = match self.decoder.decode(&packet) {
                Ok(d) => d,
                Err(SymError::DecodeError(e)) => {
                    self.consecutive_errors += 1;
                    tracing::debug!("decode error in {}: {e}", self.path.display());
                    if self.consecutive_errors > MAX_CONSECUTIVE_ERRORS {
                        self.eof = true;
                        return Err(anyhow!("too many decode errors: {e}"));
                    }
                    continue;
                }
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    self.eof = true;
                    return Ok(None);
                }
                Err(e) => {
                    self.eof = true;
                    return Err(anyhow!("decode failed: {e}"));
                }
            };
            self.consecutive_errors = 0;
            let spec = *decoded.spec();
            let frames = decoded.frames();
            if frames == 0 || spec.channels.count() == 0 {
                continue;
            }
            let ch = spec.channels.count();
            let need_new = match &self.sample_buf {
                Some(sb) => sb.capacity() < frames * ch,
                None => true,
            };
            if need_new {
                self.sample_buf = Some(SampleBuffer::<f32>::new((frames as u64).max(4096), spec));
            }
            let sb = self.sample_buf.as_mut().expect("sample buffer");
            sb.copy_interleaved_ref(decoded);
            let len = sb.samples().len().min(frames * ch);

            let mut skip_frames = 0usize;
            if let Some(until) = self.discard_until_ts {
                if packet_ts >= until {
                    self.discard_until_ts = None;
                } else {
                    let delta = self.ts_to_frames(until - packet_ts) as usize;
                    if delta >= frames {
                        continue;
                    }
                    skip_frames = delta;
                    self.discard_until_ts = None;
                }
            }
            self.sample_rate = spec.rate;
            self.block = (skip_frames * ch, len);
            return Ok(Some(SourceFormat {
                rate: spec.rate,
                channels: ch,
                layout: Some(spec.channels.bits()),
            }));
        }
    }

    /// Samples of the block returned by the last successful [`TrackSource::decode_next`].
    pub(crate) fn block(&self) -> &[f32] {
        match &self.sample_buf {
            Some(sb) => &sb.samples()[self.block.0..self.block.1],
            None => &[],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use symphonia::core::meta::{Tag, Value};

    fn tag(std: Option<StandardTagKey>, key: &str, v: &str) -> Tag {
        Tag::new(std, key, Value::from(v))
    }

    /// A WAV whose `fmt ` chunk claims `sample_rate` Hz (16-bit mono PCM, 100 silent frames).
    fn wav_with_rate(sample_rate: u32) -> Vec<u8> {
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&1u16.to_le_bytes()); // PCM
        fmt.extend_from_slice(&1u16.to_le_bytes()); // mono
        fmt.extend_from_slice(&sample_rate.to_le_bytes());
        fmt.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        fmt.extend_from_slice(&2u16.to_le_bytes());
        fmt.extend_from_slice(&16u16.to_le_bytes());
        let data = vec![0u8; 200];
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&((4 + 8 + fmt.len() + 8 + data.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        out.extend(fmt);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend(data);
        out
    }

    #[test]
    fn a_file_that_makes_symphonia_panic_is_an_error_not_a_dead_engine() {
        let dir = std::env::temp_dir().join(format!("lrc_guard_{}_{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("zero_rate.wav");
        std::fs::write(&bad, wav_with_rate(0)).unwrap();
        let good = dir.join("ok.wav");
        std::fs::write(&good, wav_with_rate(8_000)).unwrap();

        // (symphonia panics on a 0 Hz time base while building the reader.)
        assert!(TrackSource::open(&bad).is_err());
        assert!(probe_track(&bad).is_err());
        // The thread is still usable afterwards.
        assert!(TrackSource::open(&good).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ID3-less MP3 of `frames` silent MPEG-1 Layer III frames (128 kbps, 44.1 kHz).
    fn silent_mp3(frames: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..frames {
            let mut f = vec![0xFF, 0xFB, 0x90, 0x00];
            f.resize(417, 0);
            out.extend(f);
        }
        out
    }

    #[test]
    fn seeking_past_the_end_of_an_mp3_ends_the_track_without_decoding_it() {
        let dir = std::env::temp_dir().join(format!("lrc_seek_end_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("short.mp3");
        std::fs::write(&path, silent_mp3(60)).unwrap();

        let mut src = TrackSource::open(&path).unwrap();
        // Ten minutes into a file that lasts about a second and a half.
        src.seek_ms(600_000).unwrap();
        assert!(src.eof, "a seek past the end is the end of the track, not a reason to decode");
        assert!(src.decode_next().unwrap().is_none());

        // A seek inside the file still works afterwards.
        src.seek_ms(0).unwrap();
        assert!(!src.eof);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn guard_converts_panics_and_passes_results_through() {
        assert_eq!(guard("t", || Ok(3)).unwrap(), 3);
        assert!(guard::<()>("t", || Err(anyhow!("plain"))).unwrap_err().to_string().contains("plain"));
        let err = guard::<()>("decoding", || panic!("boom")).unwrap_err().to_string();
        assert!(err.contains("decoding") && err.contains("boom"), "{err}");
    }

    #[test]
    fn reads_replay_gain_from_standard_and_raw_keys() {
        let tags = [
            tag(
                Some(StandardTagKey::ReplayGainTrackGain),
                "REPLAYGAIN_TRACK_GAIN",
                "-6.53 dB",
            ),
            tag(
                Some(StandardTagKey::ReplayGainTrackPeak),
                "REPLAYGAIN_TRACK_PEAK",
                "0.988",
            ),
            tag(None, "TXXX:replaygain_album_gain", "-7.10 dB"),
            tag(
                None,
                "----:com.apple.iTunes:REPLAYGAIN_ALBUM_PEAK",
                "1.000000",
            ),
            tag(None, "TITLE", "x"),
        ];
        let mut rg = ReplayGainTags::default();
        apply_replay_gain(&mut rg, tags.iter());
        assert_eq!(rg.track_gain_db, Some(-6.53));
        assert_eq!(rg.track_peak, Some(0.988));
        assert_eq!(rg.album_gain_db, Some(-7.10));
        assert_eq!(rg.album_peak, Some(1.0));
    }

    #[test]
    fn first_valid_replay_gain_value_wins_and_garbage_is_ignored() {
        let tags = [
            tag(None, "replaygain_track_gain", "loud"),
            tag(None, "REPLAYGAIN_TRACK_GAIN", "+1.5 dB"),
            tag(None, "REPLAYGAIN_TRACK_GAIN", "-9 dB"),
        ];
        let mut rg = ReplayGainTags::default();
        apply_replay_gain(&mut rg, tags.iter());
        assert_eq!(rg.track_gain_db, Some(1.5));
        assert_eq!(rg.album_gain_db, None);
    }
}
