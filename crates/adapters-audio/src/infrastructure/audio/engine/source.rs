//! Track decoding (symphonia): open/probe, packet filtering by track id, buffer-spec driven
//! format detection, fast accurate seeking, and metadata probing without decoding.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{
    CodecParameters, Decoder, DecoderOptions, CODEC_TYPE_ALAC, CODEC_TYPE_NULL,
};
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
    let mut smpb = probed_meta
        .as_mut()
        .and_then(|m| m.get().as_ref().and_then(|m| m.current().and_then(itunsmpb)));
    let params = track.codec_params.clone();
    let mut format = format;
    if let Some(rev) = format.metadata().skip_to_latest() {
        apply_tags(&mut info, rev);
        smpb = smpb.or_else(|| itunsmpb(rev));
    }
    // Library durations match what the player plays (iTunSMPB only: no second file read here).
    if let Some(trim) = smpb.and_then(|s| itunsmpb_trim(&params, s)) {
        info.duration_ms = trimmed_duration_ms(&params, trim);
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
        // CAF reports 0 for compressed formats (ALAC): read the depth from the ALAC cookie.
        bits: p
            .bits_per_sample
            .filter(|&b| b > 0)
            .or(p.bits_per_coded_sample.filter(|&b| b > 0))
            .or_else(|| alac_cookie_bits(p)),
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

/// Bit depth from an ALAC magic cookie (24 or 48 bytes; the depth is byte 5).
fn alac_cookie_bits(p: &CodecParameters) -> Option<u32> {
    if p.codec != CODEC_TYPE_ALAC {
        return None;
    }
    let cookie = p.extra_data.as_deref().filter(|c| matches!(c.len(), 24 | 48))?;
    Some(u32::from(cookie[5])).filter(|b| (1..=32).contains(b))
}

// ---------- AAC gapless (encoder delay / padding) --------------------------------------------

/// The real audio of a gapless AAC track: `start_ts..end_ts` in track time-base units. What
/// lies before is the encoder's priming (2112 frames for Apple/iTunes), what lies after is
/// padding up to a whole packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Trim {
    start_ts: u64,
    end_ts: u64,
}

/// Minimal MSB-first bit reader (AudioSpecificConfig).
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn read(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = *self.data.get(self.pos / 8)?;
            v = (v << 1) | u32::from((byte >> (7 - self.pos % 8)) & 1);
            self.pos += 1;
        }
        Some(v)
    }

    fn remaining(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.pos)
    }
}

/// Whether an MPEG-4 AudioSpecificConfig is plain AAC-LC (object type 2) without explicit
/// SBR/PS signalling. iTunSMPB and edit lists count output-rate samples, but symphonia
/// decodes only the core of HE-AAC (object types 5 and 29), so a trim would cut the wrong
/// amount there. Anything unusual (a program config element) is not trimmed either.
fn is_plain_aac_lc(asc: &[u8]) -> bool {
    let mut b = Bits { data: asc, pos: 0 };
    let header = (|| {
        if b.read(5)? != 2 {
            return None;
        }
        if b.read(4)? == 15 {
            b.read(24)?; // explicit sampling frequency
        }
        let channel_config = b.read(4)?;
        b.read(1)?; // frameLengthFlag
        if b.read(1)? == 1 {
            b.read(14)?; // coreCoderDelay
        }
        b.read(1)?; // extensionFlag (0 for object type 2)
        Some(channel_config)
    })();
    match header {
        Some(0) | None => return false,
        Some(_) => {}
    }
    // Backward-compatible explicit signalling: syncExtensionType 0x2b7 after the GA config.
    if b.remaining() >= 16 && b.read(11) == Some(0x2b7) {
        return match b.read(5) {
            Some(5) => b.read(1) == Some(0), // sbrPresentFlag
            Some(29) | None => false,
            Some(_) => true,
        };
    }
    true
}

/// Core sampling rate of an AudioSpecificConfig (the rate symphonia decodes at), from the
/// frequency index. An explicit 24-bit frequency (index 15) is not trusted: `None`.
fn asc_sample_rate(asc: &[u8]) -> Option<u32> {
    const RATES: [u32; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];
    let mut b = Bits { data: asc, pos: 0 };
    b.read(5)?;
    RATES.get(b.read(4)? as usize).copied()
}

/// Whether a gapless trim may be applied to this track: AAC-LC whose time base counts
/// samples at the coded rate. Implicit SBR (HE-AAC signalled only in the stream) shows as a
/// container rate or time scale of twice the core rate in the AudioSpecificConfig.
fn trimmable_aac(p: &CodecParameters) -> bool {
    p.codec == symphonia::core::codecs::CODEC_TYPE_AAC
        && p.extra_data.as_deref().is_some_and(is_plain_aac_lc)
        && p.extra_data.as_deref().and_then(asc_sample_rate) == p.sample_rate
        && p.n_frames.is_some()
        && match (p.time_base, p.sample_rate) {
            (Some(tb), Some(sr)) => !(tb.numer == 1 && u64::from(tb.denom) == 2 * u64::from(sr)),
            (None, Some(_)) => true,
            _ => false,
        }
}

/// `(delay, length)` in samples from an iTunSMPB tag
/// (`" 00000000 00000840 000003D0 0000000000285FF0 ..."`: words 1-3 are delay, padding and
/// valid length in hex). The key may carry a namespace (`com.apple.iTunes:iTunSMPB`).
fn itunsmpb(rev: &MetadataRevision) -> Option<(u64, u64)> {
    rev.tags().iter().find_map(|tag| {
        let key = tag.key.rsplit(':').next().unwrap_or(&tag.key).trim();
        if !key.eq_ignore_ascii_case("iTunSMPB") {
            return None;
        }
        let v = tag.value.to_string();
        let mut words = v.split_whitespace().skip(1);
        let mut hex = || u64::from_str_radix(words.next()?, 16).ok();
        let (delay, _padding, length) = (hex()?, hex()?, hex()?);
        Some((delay, length))
    })
}

/// Samples at the coded rate to track time-base units (identity for a 1/rate time base).
fn samples_to_ts(p: &CodecParameters, samples: u64) -> Option<u64> {
    match (p.time_base, p.sample_rate) {
        (Some(tb), Some(sr)) if tb.numer == 1 && tb.denom == sr => Some(samples),
        (Some(tb), Some(sr)) if tb.numer > 0 && sr > 0 => u64::try_from(
            samples as u128 * u128::from(tb.denom) / (u128::from(tb.numer) * u128::from(sr)),
        )
        .ok(),
        (None, Some(_)) => Some(samples),
        _ => None,
    }
}

fn itunsmpb_trim(p: &CodecParameters, (delay, length): (u64, u64)) -> Option<Trim> {
    if !trimmable_aac(p) || length == 0 || delay >= 8192 {
        return None;
    }
    let start_ts = samples_to_ts(p, delay)?;
    let end_ts = samples_to_ts(p, delay.checked_add(length)?)?;
    (end_ts > start_ts && end_ts <= p.n_frames?).then_some(Trim { start_ts, end_ts })
}

/// Trim from the MP4 edit list of the track (when the file has no iTunSMPB): a single
/// non-empty edit, optionally after one leading empty edit, whose media time is the
/// encoder delay and whose duration is the valid length (as written by ffmpeg and others).
fn elst_trim(path: &Path, track_id: u32, p: &CodecParameters) -> Option<Trim> {
    if !trimmable_aac(p) {
        return None;
    }
    let mut file = std::io::BufReader::new(File::open(path).ok()?);
    let edit = read_mp4_edit(&mut file, track_id)?;
    // symphonia's MP4 time base is 1/mdhd timescale: the cross-check that the right trak
    // was read, and media units are track time-base units.
    let tb = p.time_base?;
    if tb.numer != 1 || tb.denom != edit.media_timescale {
        return None;
    }
    let end_ts = edit.media_time.checked_add(edit.length)?;
    if edit.length == 0 || end_ts > p.n_frames? || (edit.media_time == 0 && end_ts == p.n_frames?) {
        return None; // invalid, or a no-op edit
    }
    Some(Trim { start_ts: edit.media_time, end_ts })
}

fn trimmed_duration_ms(p: &CodecParameters, trim: Trim) -> Option<u64> {
    let n = trim.end_ts - trim.start_ts;
    match (p.time_base, p.sample_rate) {
        (Some(tb), _) => Some(time_to_ms(tb.calc_time(n))),
        (None, Some(sr)) if sr > 0 => Some((n as u128 * 1000 / sr as u128) as u64),
        _ => None,
    }
}

/// The edit that selects a track's real audio, in its media (mdhd) time scale.
#[derive(Debug, PartialEq, Eq)]
struct Mp4Edit {
    media_time: u64,
    length: u64,
    media_timescale: u32,
}

/// Most boxes visited while looking for the edit list (a sane file needs a few dozen).
const MP4_MAX_BOXES: u32 = 4096;

/// Reads `moov/mvhd`, then the `track_index`-th `moov/trak` (symphonia numbers MP4 tracks by
/// their position, not by tkhd id) and its `edts/elst` and `mdia/mdhd`. Box bodies other
/// than those are skipped by seeking (so `mdat` is never read); the depth is fixed at 3.
fn read_mp4_edit<R: Read + Seek>(r: &mut R, track_index: u32) -> Option<Mp4Edit> {
    type Box4 = ([u8; 4], u64, u64); // type, body start, body end
    fn children<R: Read + Seek>(
        r: &mut R,
        (start, end): (u64, u64),
        budget: &mut u32,
    ) -> Option<Vec<Box4>> {
        let mut out = Vec::new();
        let mut pos = start;
        while pos + 8 <= end {
            *budget = budget.checked_sub(1)?;
            let mut h = [0u8; 16];
            r.seek(SeekFrom::Start(pos)).ok()?;
            r.read_exact(&mut h[..8]).ok()?;
            let kind: [u8; 4] = h[4..8].try_into().ok()?;
            let (size, header) = match u32::from_be_bytes(h[..4].try_into().ok()?) {
                0 => (end - pos, 8),
                1 => {
                    r.read_exact(&mut h[8..]).ok()?;
                    (u64::from_be_bytes(h[8..].try_into().ok()?), 16)
                }
                s => (u64::from(s), 8),
            };
            if size < header || size > end - pos {
                return None;
            }
            out.push((kind, pos + header, pos + size));
            pos += size;
        }
        Some(out)
    }
    fn find(boxes: &[Box4], kind: &[u8; 4]) -> Option<(u64, u64)> {
        boxes.iter().find(|b| &b.0 == kind).map(|b| (b.1, b.2))
    }
    fn body<R: Read + Seek>(r: &mut R, (start, end): (u64, u64), max: u64) -> Option<Vec<u8>> {
        let mut v = vec![0u8; (end - start).min(max) as usize];
        r.seek(SeekFrom::Start(start)).ok()?;
        r.read_exact(&mut v).ok()?;
        Some(v)
    }
    let be32 = |b: &[u8], at: usize| Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?));
    let be64 = |b: &[u8], at: usize| Some(u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?));

    let mut budget = MP4_MAX_BOXES;
    let len = r.seek(SeekFrom::End(0)).ok()?;
    let moov = find(&children(r, (0, len), &mut budget)?, b"moov")?;
    let moov = children(r, moov, &mut budget)?;
    let mvhd = body(r, find(&moov, b"mvhd")?, 32)?;
    let movie_timescale = be32(&mvhd, if mvhd.first()? == &1 { 20 } else { 12 })?;
    let trak = moov.iter().filter(|b| &b.0 == b"trak").nth(track_index as usize)?;
    let trak = children(r, (trak.1, trak.2), &mut budget)?;
    let mdia = children(r, find(&trak, b"mdia")?, &mut budget)?;
    let mdhd = body(r, find(&mdia, b"mdhd")?, 32)?;
    let media_timescale = be32(&mdhd, if mdhd.first()? == &1 { 20 } else { 12 })?;
    let edts = children(r, find(&trak, b"edts")?, &mut budget)?;
    let elst = body(r, find(&edts, b"elst")?, 8 + 2 * 20)?;
    if movie_timescale == 0 || media_timescale == 0 {
        return None;
    }

    // Entries: segment duration (movie scale), media time (media scale, -1 = empty edit),
    // media rate (16.16).
    let v1 = *elst.first()? == 1;
    let entry = |i: usize| -> Option<(u64, i64, u32)> {
        let at = 8 + i * if v1 { 20 } else { 12 };
        Some(if v1 {
            (be64(&elst, at)?, be64(&elst, at + 8)? as i64, be32(&elst, at + 16)?)
        } else {
            (
                u64::from(be32(&elst, at)?),
                i64::from(be32(&elst, at + 4)? as i32),
                be32(&elst, at + 8)?,
            )
        })
    };
    let edit = match be32(&elst, 4)? {
        1 => entry(0)?,
        2 if entry(0)?.1 == -1 => entry(1)?,
        _ => return None,
    };
    let (duration, media_time, rate) = edit;
    if media_time < 0 || duration == 0 || rate != 0x0001_0000 {
        return None;
    }
    let length = (u128::from(duration) * u128::from(media_timescale)
        + u128::from(movie_timescale) / 2)
        / u128::from(movie_timescale);
    Some(Mp4Edit {
        media_time: media_time as u64,
        length: u64::try_from(length).ok()?,
        media_timescale,
    })
}

// ---------- APEv2 ReplayGain ------------------------------------------------------------------

/// Largest APEv2 tag read (items + footer). ReplayGain tags are a few hundred bytes.
const APE_MAX_TAG_BYTES: u32 = 64 * 1024;
const APE_MAX_ITEMS: u32 = 256;

/// ReplayGain from an APEv2 tag at the end of `r` (mp3gain/aacgain, older foobar2000), or
/// nothing. The tag may be followed by a 128-byte ID3v1 tag. Untrusted input: every read is
/// bounded (64 KiB, 256 items), slicing is checked, and a damaged tag yields nothing.
pub(crate) fn read_ape_replay_gain<R: Read + Seek>(r: &mut R) -> ReplayGainTags {
    read_ape_replay_gain_inner(r).unwrap_or_default()
}

fn read_ape_replay_gain_inner<R: Read + Seek>(r: &mut R) -> Option<ReplayGainTags> {
    let le32 = |b: &[u8], at: usize| Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?));
    let len = r.seek(SeekFrom::End(0)).ok()?;
    let mut end = len;
    if len >= 128 {
        let mut id3v1 = [0u8; 3];
        r.seek(SeekFrom::Start(len - 128)).ok()?;
        r.read_exact(&mut id3v1).ok()?;
        if &id3v1 == b"TAG" {
            end = len - 128;
        }
    }
    let mut footer = [0u8; 32];
    r.seek(SeekFrom::Start(end.checked_sub(32)?)).ok()?;
    r.read_exact(&mut footer).ok()?;
    if &footer[..8] != b"APETAGEX" || !matches!(le32(&footer, 8)?, 1000 | 2000) {
        return None;
    }
    // `size` covers the items and the footer, not the optional header.
    let size = le32(&footer, 12)?;
    let count = le32(&footer, 16)?;
    if !(32..=APE_MAX_TAG_BYTES).contains(&size) || u64::from(size) > end || count > APE_MAX_ITEMS {
        return None;
    }
    let mut items = vec![0u8; size as usize - 32];
    r.seek(SeekFrom::Start(end - u64::from(size))).ok()?;
    r.read_exact(&mut items).ok()?;

    let mut rg = ReplayGainTags::default();
    let mut rest = &items[..];
    for _ in 0..count {
        let value_len = le32(rest, 0)? as usize;
        let flags = le32(rest, 4)?;
        let key_len = rest.get(8..)?.iter().take(256).position(|&b| b == 0)?;
        let key = rest.get(8..8 + key_len)?;
        let value_start = 8 + key_len + 1;
        let value = rest.get(value_start..value_start.checked_add(value_len)?)?;
        rest = &rest[value_start + value_len..];
        if (flags >> 1) & 3 != 0 {
            continue; // binary or external item
        }
        let key = std::str::from_utf8(key).unwrap_or("");
        let v = String::from_utf8_lossy(value);
        let is = |k: &str| key.eq_ignore_ascii_case(k);
        if is("REPLAYGAIN_TRACK_GAIN") && rg.track_gain_db.is_none() {
            rg.track_gain_db = parse_gain_db(&v);
        } else if is("REPLAYGAIN_TRACK_PEAK") && rg.track_peak.is_none() {
            rg.track_peak = parse_peak(&v);
        } else if is("REPLAYGAIN_ALBUM_GAIN") && rg.album_gain_db.is_none() {
            rg.album_gain_db = parse_gain_db(&v);
        } else if is("REPLAYGAIN_ALBUM_PEAK") && rg.album_peak.is_none() {
            rg.album_peak = parse_peak(&v);
        }
    }
    Some(rg)
}

/// [`read_ape_replay_gain`] for a file, for the formats that carry APEv2 tags and that
/// symphonia decodes (MP3, raw AAC). Other files are not read.
pub(crate) fn ape_replay_gain_for(path: &Path) -> ReplayGainTags {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if !(ext.eq_ignore_ascii_case("mp3") || ext.eq_ignore_ascii_case("aac")) {
        return ReplayGainTags::default();
    }
    match File::open(path) {
        Ok(mut f) => read_ape_replay_gain(&mut f),
        Err(_) => ReplayGainTags::default(),
    }
}

/// Fills each missing field of `rg` from `other`.
fn fill_missing_replay_gain(rg: &mut ReplayGainTags, other: ReplayGainTags) {
    rg.track_gain_db = rg.track_gain_db.or(other.track_gain_db);
    rg.track_peak = rg.track_peak.or(other.track_peak);
    rg.album_gain_db = rg.album_gain_db.or(other.album_gain_db);
    rg.album_peak = rg.album_peak.or(other.album_peak);
}

// ---------- seeking ---------------------------------------------------------------------------

/// Audio decoded before a lossy seek target and thrown away. It primes the decoder state a
/// fresh decoder lacks (AAC/Vorbis MDCT overlap, the MP3 bit reservoir and filter bank), so
/// the first frame at the target equals a continuous decode. 200 ms covers Vorbis' longest
/// blocks (8192 samples) at any common rate.
const SEEK_PREROLL_MS: u64 = 200;

/// symphonia short names of the lossy codecs (checked against symphonia's registry in a test,
/// so the pre-roll gate cannot silently stop matching).
const LOSSY_CODECS: &[&str] = &["aac", "mp3", "mp2", "mp1", "vorbis"];

fn is_lossy(codec: &str) -> bool {
    LOSSY_CODECS.contains(&codec)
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
    /// Gapless AAC: only this range of the track is audio (encoder delay and padding cut).
    trim: Option<Trim>,
    /// Nothing has been decoded or sought yet: the next block is the track's first.
    pristine: bool,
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
        let params = track.codec_params.clone();
        let time_base = params.time_base;
        let sample_rate = params.sample_rate.unwrap_or(44_100);
        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .with_context(|| format!("no decoder for {}", path.display()))?;
        let mut smpb = None;
        if let Some(m) = probed_meta.as_mut() {
            if let Some(rev) = m.get().as_ref().and_then(|m| m.current().cloned()) {
                apply_tags(&mut info, &rev);
                apply_replay_gain(&mut meta.replay_gain, rev.tags());
                smpb = itunsmpb(&rev);
            }
        }
        let mut format = format;
        if let Some(rev) = format.metadata().skip_to_latest() {
            apply_tags(&mut info, rev);
            apply_replay_gain(&mut meta.replay_gain, rev.tags());
            smpb = smpb.or_else(|| itunsmpb(rev));
        }
        if !meta.replay_gain.has_gain() {
            fill_missing_replay_gain(&mut meta.replay_gain, ape_replay_gain_for(path));
        }
        let trim = if trimmable_aac(&params) {
            smpb.and_then(|s| itunsmpb_trim(&params, s))
                .or_else(|| elst_trim(path, track_id, &params))
        } else {
            None
        };
        if let Some(trim) = trim {
            info.duration_ms = trimmed_duration_ms(&params, trim);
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
            trim,
            pristine: true,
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

    /// Whether nothing has been decoded from or sought in this source since it was opened, so
    /// it can be played from the start as it is (no reopen needed).
    #[allow(dead_code)] // consumed by the engine thread's restart path (P2-engine-core)
    pub(crate) fn is_pristine(&self) -> bool {
        self.pristine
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
        // Here, not in the unguarded body: its decode-skip fallback replaces `*self` with a
        // fresh (pristine) source that already has a discard pending.
        self.pristine = false;
        if result.is_err() {
            // The reader's state is unknown after a panic: end the track instead of reading on.
            self.eof = true;
        }
        result
    }

    fn seek_ms_unguarded(&mut self, ms: u64) -> Result<()> {
        self.eof = false;
        self.block = (0, 0);
        // Gapless AAC: track time 0 is the first frame after the encoder delay.
        let start_ts = self.trim.map_or(0, |t| t.start_ts);
        let required = self.ms_to_ts(ms).saturating_add(start_ts);
        if self.trim.is_some_and(|t| required >= t.end_ts) {
            self.discard_until_ts = None;
            self.eof = true;
            return Ok(());
        }
        // Lossy codecs: land early and decode up to the target (see SEEK_PREROLL_MS).
        // Lossless ones keep the exact seek.
        let lossy = is_lossy(self.meta.codec);
        let pre_ms = if lossy {
            ms.saturating_sub(SEEK_PREROLL_MS)
        } else {
            ms
        };
        let to = if self.trim.is_some() {
            // The pre-roll may reach into the encoder delay, so a seek near 0 decodes exactly
            // what playing from the start decodes.
            let preroll_ts = if lossy {
                self.ms_to_ts(SEEK_PREROLL_MS)
            } else {
                0
            };
            SeekTo::TimeStamp {
                ts: required.saturating_sub(preroll_ts),
                track_id: self.track_id,
            }
        } else {
            SeekTo::Time {
                time: Time::new(pre_ms / 1000, (pre_ms % 1000) as f64 / 1000.0),
                track_id: Some(self.track_id),
            }
        };
        let res = self.format.seek(SeekMode::Accurate, to);
        self.decoder.reset();
        match res {
            Ok(seeked) => {
                self.discard_until_ts = Some(if lossy {
                    required
                } else {
                    seeked.required_ts
                });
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
        self.pristine = false;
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
            let mut end = len;
            if let Some(trim) = self.trim {
                // Cut the encoder delay before `start_ts` and the padding from `end_ts` on.
                let pf = self.ts_to_frames(packet_ts);
                let s = self.ts_to_frames(trim.start_ts);
                let e = self.ts_to_frames(trim.end_ts);
                if pf >= e {
                    self.eof = true;
                    return Ok(None);
                }
                let lo = s.saturating_sub(pf);
                let hi = (frames as u64).min(e - pf);
                if lo >= hi {
                    continue;
                }
                skip_frames = skip_frames.max(lo as usize);
                end = len.min(hi as usize * ch);
                if skip_frames * ch >= end {
                    continue;
                }
            }
            self.sample_rate = spec.rate;
            self.block = (skip_frames * ch, end);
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

    // ---------- decoder tests: gapless AAC, lossy seek pre-roll, AIFF/CAF, APEv2, pristine ----

    /// A unique, self-removing temp folder.
    struct Tmp(PathBuf);

    impl Tmp {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos();
            let p = std::env::temp_dir().join(format!(
                "lrc_source_{}_{name}_{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Tmp(p)
        }

        fn file(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Small checked-in lossy files (see tests/fixtures/SOURCES.txt).
    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    fn write_wav16(path: &Path, rate: u32, channels: u16, samples: &[i16]) {
        let data_len = (samples.len() * 2) as u32;
        let mut b = Vec::with_capacity(44 + data_len as usize);
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36 + data_len).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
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

    /// The fixtures' two-tone stereo signal at frame `n` (never silent for long).
    fn tone_at(rate: u32, n: usize) -> [f64; 2] {
        let t = n as f64 / rate as f64;
        let w = |f: f64| (2.0 * std::f64::consts::PI * f * t).sin();
        [
            0.4 * w(440.0) + 0.1 * w(3000.0),
            0.3 * w(660.0) + 0.05 * w(5000.0),
        ]
    }

    /// 16-bit interleaved stereo `tone_at` for frames `start..start + frames` (the source for
    /// the afconvert tests).
    #[cfg(target_os = "macos")]
    fn tone16(rate: u32, start: usize, frames: usize) -> Vec<i16> {
        (start..start + frames)
            .flat_map(|n| tone_at(rate, n).map(|v| (v * 32767.0).round() as i16))
            .collect()
    }

    /// Runs `afconvert <args> src dst`; false (and the test is skipped) when the tool is
    /// missing or fails. It only converts files: no audio device is touched.
    #[cfg(target_os = "macos")]
    fn afconvert(args: &[&str], src: &Path, dst: &Path) -> bool {
        match std::process::Command::new("afconvert")
            .args(args)
            .arg(src)
            .arg(dst)
            .status()
        {
            Ok(s) if s.success() => true,
            other => {
                eprintln!("skipping: afconvert {args:?} unavailable or failed ({other:?})");
                false
            }
        }
    }

    fn decode_rest(src: &mut TrackSource) -> Vec<f32> {
        let mut out = Vec::new();
        while src.decode_next().unwrap().is_some() {
            out.extend_from_slice(src.block());
        }
        out
    }

    /// The next `samples` samples (fewer at the end of the track).
    fn decode_samples(src: &mut TrackSource, samples: usize) -> Vec<f32> {
        let mut out = Vec::new();
        while out.len() < samples && src.decode_next().unwrap().is_some() {
            out.extend_from_slice(src.block());
        }
        out.truncate(samples);
        out
    }

    fn max_diff(a: &[f32], b: &[f32]) -> f32 {
        assert_eq!(a.len(), b.len());
        a.iter()
            .zip(b)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0, f32::max)
    }

    /// Lag (in frames, within ±`range`) at which decoded stereo audio best matches the
    /// source tone over `frames`: 0 means the decoder output is aligned with the source.
    fn best_lag(decoded: &[f32], rate: u32, frames: std::ops::Range<usize>, range: i64) -> i64 {
        let err = |lag: i64| -> f64 {
            frames
                .clone()
                .map(|n| {
                    let r = tone_at(rate, (n as i64 + lag) as usize);
                    (0..2)
                        .map(|c| (decoded[n * 2 + c] as f64 - r[c]).powi(2))
                        .sum::<f64>()
                })
                .sum()
        };
        (-range..=range)
            .min_by(|a, b| err(*a).total_cmp(&err(*b)))
            .unwrap()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn afconvert_aac_is_trimmed_to_the_exact_source_length_and_seeks_exactly() {
        let tmp = Tmp::new("aac60");
        let (wav, m4a) = (tmp.file("src.wav"), tmp.file("t.m4a"));
        let frames = 2_646_000; // 60 s at 44.1 kHz
        write_wav16(&wav, 44_100, 2, &tone16(44_100, 0, frames));
        if !afconvert(&["-f", "m4af", "-d", "aac"], &wav, &m4a) {
            return;
        }
        let mut src = TrackSource::open(&m4a).unwrap();
        // iTunSMPB: 2112 frames of encoder delay, then the 60 s of audio.
        assert_eq!(
            src.trim,
            Some(Trim {
                start_ts: 2112,
                end_ts: 2112 + frames as u64
            })
        );
        assert_eq!(src.info().duration_ms, Some(60_000));
        assert_eq!(probe_track(&m4a).unwrap().duration_ms, Some(60_000));
        let all = decode_rest(&mut src);
        assert_eq!(all.len(), frames * 2, "decoded frames");
        // The first decoded frame is the source's first frame (not 2112 frames of priming,
        // and not shifted by a frame either way).
        // (The tone repeats every 2205 frames: search less than half of that.)
        assert_eq!(best_lag(&all, 44_100, 1024..5120, 1000), 0);
        assert_eq!(best_lag(&all, 44_100, 1_000_000..1_004_096, 40), 0);

        // A seek lands on what a continuous decode plays at that position.
        let mut seeked = TrackSource::open(&m4a).unwrap();
        seeked.seek_ms(10_000).unwrap();
        let got = decode_samples(&mut seeked, 4096 * 2);
        assert!(max_diff(&got, &all[441_000 * 2..][..4096 * 2]) <= 1e-5);
        // Seeking into the encoder padding is the end of the track.
        seeked.seek_ms(60_000).unwrap();
        assert!(seeked.decode_next().unwrap().is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn two_afconvert_aac_halves_join_without_a_gap_in_the_engine() {
        use super::super::{AudioEngine, EngineConfig, EngineEvent, OutputMode};
        use std::time::{Duration, Instant};

        let tmp = Tmp::new("aac_join");
        let rate = 44_100u32;
        let (na, nb) = (rate as usize * 3 / 2 + 333, rate as usize * 3 / 2);
        let (wa, wb) = (tmp.file("a.wav"), tmp.file("b.wav"));
        let (a, b) = (tmp.file("a.m4a"), tmp.file("b.m4a"));
        write_wav16(&wa, rate, 2, &tone16(rate, 0, na));
        write_wav16(&wb, rate, 2, &tone16(rate, na, nb));
        if !afconvert(&["-f", "m4af", "-d", "aac"], &wa, &a)
            || !afconvert(&["-f", "m4af", "-d", "aac"], &wb, &b)
        {
            return;
        }

        let engine = AudioEngine::new(EngineConfig {
            output: OutputMode::Manual {
                sample_rate: rate,
                channels: 2,
            },
            ring_ms: 500,
            prebuffer_ms: 100,
            fade_ms: 5,
            ..Default::default()
        })
        .unwrap();
        engine.load(a, 0, true);
        engine.set_next(Some(b.clone()));
        let chunk = 512usize;
        let mut out = Vec::new();
        let mut finished = false;
        let start = Instant::now();
        while !finished && out.len() < (na + nb) * 2 * 3 {
            assert!(start.elapsed() < Duration::from_secs(30), "timeout");
            // Never render faster than the decoder fills the ring (or it has finished).
            let wait = Instant::now();
            while engine.manual_available().unwrap_or(0) < chunk * 2 + rate as usize / 10 * 2
                && wait.elapsed() < Duration::from_millis(200)
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut buf = vec![0.0f32; chunk * 2];
            assert!(engine.render_manual(&mut buf));
            out.extend(buf);
            while let Some(ev) = engine.try_recv_event() {
                finished |= matches!(ev, EngineEvent::TrackFinished { ref path } if *path == b);
            }
        }
        assert!(finished, "the second half never finished");
        let first = out
            .chunks(2)
            .position(|f| f.iter().any(|&s| s != 0.0))
            .unwrap();
        let played = &out[first * 2..];
        assert!(played.len() >= (na + nb) * 2);
        // No hole: the priming/padding (about 3000 frames) would be a long near-silent run.
        let fade = rate as usize * 5 / 1000;
        let mut run = 0usize;
        let mut longest = 0usize;
        for &s in &played[fade * 2..(na + nb - fade) * 2] {
            run = if s.abs() < 1e-3 { run + 1 } else { 0 };
            longest = longest.max(run);
        }
        assert!(longest <= 64, "near-silent run of {longest} samples");
        // No phase jump: on both sides of the join the output is aligned with the continuous
        // source signal, and close to it right at the join (each half was encoded on its
        // own, so a few hundred frames there carry some extra codec error; 2112 frames of
        // priming in between would be off by up to the full amplitude).
        for w in [na - 1536..na - 512, na + 512..na + 1536] {
            assert_eq!(best_lag(played, rate, w.clone(), 1000), 0, "lag around {w:?}");
        }
        let err = (na - 2048..na + 2048)
            .flat_map(|n| {
                let r = tone_at(rate, n);
                [
                    (played[n * 2] as f64 - r[0]).abs(),
                    (played[n * 2 + 1] as f64 - r[1]).abs(),
                ]
            })
            .fold(0.0, f64::max);
        assert!(err < 0.1, "max error around the join {err}");
    }

    #[test]
    fn mp4_edit_list_trims_ffmpeg_aac() {
        let path = fixture("sine_2s_elst.m4a");
        let mut src = TrackSource::open(&path).unwrap();
        // No iTunSMPB in this file: ffmpeg's 1024-frame delay comes from moov/trak/edts/elst.
        assert_eq!(
            src.trim,
            Some(Trim {
                start_ts: 1024,
                end_ts: 1024 + 88_200
            })
        );
        assert_eq!(src.info().duration_ms, Some(2_000));
        let all = decode_rest(&mut src);
        assert_eq!(all.len(), 88_200 * 2);
        assert_eq!(best_lag(&all, 44_100, 22_050..26_146, 1000), 0);
    }

    #[test]
    fn lossy_seeks_land_on_the_continuous_decode() {
        for name in ["sine_2s.ogg", "sine_2s.mp3", "sine_2s_elst.m4a"] {
            let path = fixture(name);
            let reference = decode_rest(&mut TrackSource::open(&path).unwrap());
            for ms in [0, 150, 1234] {
                let mut src = TrackSource::open(&path).unwrap();
                src.seek_ms(ms).unwrap();
                let at = src.ms_to_ts(ms) as usize * 2;
                let got = decode_samples(&mut src, 4096 * 2);
                let d = max_diff(&got, &reference[at..at + 4096 * 2]);
                assert!(d <= 1e-5, "{name} at {ms} ms: max difference {d}");
            }
        }
    }

    #[test]
    fn lossy_codec_names_match_symphonia_descriptors() {
        use symphonia::core::codecs::*;
        let registry = symphonia::default::get_codecs();
        let name = |t| registry.get_codec(t).map(|d| d.short_name);
        for t in [CODEC_TYPE_AAC, CODEC_TYPE_MP3, CODEC_TYPE_VORBIS] {
            let n = name(t).expect("lossy decoder is registered");
            assert!(is_lossy(n), "{n} is not in LOSSY_CODECS");
        }
        // Not enabled today; if they ever are, their names must be in the list too.
        for t in [CODEC_TYPE_MP1, CODEC_TYPE_MP2] {
            if let Some(n) = name(t) {
                assert!(is_lossy(n), "{n} is not in LOSSY_CODECS");
            }
        }
        for t in [
            CODEC_TYPE_FLAC,
            CODEC_TYPE_ALAC,
            CODEC_TYPE_PCM_S16LE,
            CODEC_TYPE_PCM_S24BE,
            CODEC_TYPE_PCM_F32LE,
        ] {
            let n = name(t).expect("lossless decoder is registered");
            assert!(!is_lossy(n), "{n} must keep the exact seek");
        }
        // Every listed name is one of those decoders' (no typo can hide in the list).
        let lossy_names: Vec<&str> = [CODEC_TYPE_AAC, CODEC_TYPE_MP3, CODEC_TYPE_VORBIS]
            .into_iter()
            .filter_map(name)
            .chain(["mp1", "mp2"])
            .collect();
        for n in LOSSY_CODECS {
            assert!(lossy_names.contains(n), "{n} is not a symphonia codec name");
        }
    }

    #[test]
    fn audio_specific_config_gate() {
        assert!(is_plain_aac_lc(&[0x12, 0x10])); // LC, 44.1 kHz, stereo
        assert!(is_plain_aac_lc(&[0x12, 0x08])); // LC, 44.1 kHz, mono
        assert!(!is_plain_aac_lc(&[0x2b, 0x92, 0x08, 0x00])); // HE-AAC (object type 5)
        assert!(!is_plain_aac_lc(&[0xeb, 0x09, 0x88, 0x00])); // HE-AACv2 (object type 29)
        // LC with backward-compatible explicit SBR (sync extension 0x2b7, SBR present).
        assert!(!is_plain_aac_lc(&[0x13, 0x10, 0x56, 0xe5, 0x98]));
        // The same extension saying "no SBR" is plain LC.
        assert!(is_plain_aac_lc(&[0x12, 0x10, 0x56, 0xe5, 0x00]));
        assert!(!is_plain_aac_lc(&[0x12, 0x00])); // program config element: not trimmed
        assert!(!is_plain_aac_lc(&[0x12]));
        assert!(!is_plain_aac_lc(&[]));
    }

    /// `[size][type][body]` MP4 box.
    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }

    /// v0 `mvhd`/`mdhd` body with `timescale`.
    fn mp4_timescale_body(timescale: u32) -> Vec<u8> {
        let mut b = vec![0u8; 12];
        b.extend_from_slice(&timescale.to_be_bytes());
        b.extend_from_slice(&[0u8; 8]);
        b
    }

    fn mp4_elst(v1: bool, entries: &[(u64, i64)]) -> Vec<u8> {
        let mut b = vec![u8::from(v1), 0, 0, 0];
        b.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for &(dur, media_time) in entries {
            if v1 {
                b.extend_from_slice(&dur.to_be_bytes());
                b.extend_from_slice(&media_time.to_be_bytes());
            } else {
                b.extend_from_slice(&(dur as u32).to_be_bytes());
                b.extend_from_slice(&(media_time as i32).to_be_bytes());
            }
            b.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        }
        mp4_box(b"elst", &b)
    }

    fn mp4_trak(elst: &[u8], media_timescale: u32) -> Vec<u8> {
        let mut t = mp4_box(b"tkhd", &[0u8; 84]);
        t.extend(mp4_box(b"edts", elst));
        t.extend(mp4_box(
            b"mdia",
            &mp4_box(b"mdhd", &mp4_timescale_body(media_timescale)),
        ));
        mp4_box(b"trak", &t)
    }

    fn mp4_file(movie_timescale: u32, traks: &[Vec<u8>], big_mdat_first: bool) -> Vec<u8> {
        let mut moov = mp4_box(b"mvhd", &mp4_timescale_body(movie_timescale));
        for t in traks {
            moov.extend_from_slice(t);
        }
        let mut f = mp4_box(b"ftyp", b"M4A \0\0\0\0");
        if big_mdat_first {
            // 64-bit size: header 16 bytes + 1000 bytes of "audio".
            f.extend_from_slice(&1u32.to_be_bytes());
            f.extend_from_slice(b"mdat");
            f.extend_from_slice(&1016u64.to_be_bytes());
            f.extend(std::iter::repeat_n(0xAA, 1000));
        }
        f.extend(mp4_box(b"moov", &moov));
        f
    }

    #[test]
    fn mp4_edit_list_walker() {
        use std::io::Cursor;
        let edit = |file: Vec<u8>, track: u32| read_mp4_edit(&mut Cursor::new(file), track);
        let want = |media_time, length| {
            Some(Mp4Edit {
                media_time,
                length,
                media_timescale: 44_100,
            })
        };
        // ffmpeg: one edit, movie and media time scales equal.
        let ffmpeg_trak = || mp4_trak(&mp4_elst(false, &[(88_200, 1024)]), 44_100);
        let ffmpeg = mp4_file(44_100, &[ffmpeg_trak()], false);
        assert_eq!(edit(ffmpeg.clone(), 0), want(1024, 88_200));
        // The mdat before moov (64-bit size) is skipped; v1 entries; movie time scale 1000
        // (the length is rounded from 2000.0 ms).
        let v1 = mp4_file(1000, &[mp4_trak(&mp4_elst(true, &[(2000, 2112)]), 44_100)], true);
        assert_eq!(edit(v1, 0), want(2112, 88_200));
        // A leading empty edit is skipped.
        let empty_first = mp4_trak(&mp4_elst(false, &[(500, -1), (88_200, 1024)]), 44_100);
        assert_eq!(edit(mp4_file(44_100, &[empty_first], false), 0), want(1024, 88_200));
        // The trak is chosen by position (symphonia's track id).
        let other = mp4_trak(&mp4_elst(false, &[(10, 0)]), 48_000);
        let two = mp4_file(44_100, &[other, ffmpeg_trak()], false);
        assert_eq!(edit(two.clone(), 1), want(1024, 88_200));
        assert_eq!(edit(two, 2), None);
        // Rejected: several real edits, an empty edit alone, no edit list, garbage.
        let multi = mp4_trak(&mp4_elst(false, &[(1000, 0), (1000, 5000)]), 44_100);
        assert_eq!(edit(mp4_file(44_100, &[multi], false), 0), None);
        let only_empty = mp4_trak(&mp4_elst(false, &[(1000, -1)]), 44_100);
        assert_eq!(edit(mp4_file(44_100, &[only_empty], false), 0), None);
        let mdhd = mp4_box(b"mdhd", &mp4_timescale_body(44_100));
        let no_edts = mp4_box(b"trak", &mp4_box(b"mdia", &mdhd));
        assert_eq!(edit(mp4_file(44_100, &[no_edts], false), 0), None);
        let mut truncated = ffmpeg.clone();
        truncated.truncate(ffmpeg.len() - 10);
        assert_eq!(edit(truncated, 0), None);
        assert_eq!(edit(vec![0xFF; 64], 0), None);
        assert_eq!(edit(Vec::new(), 0), None);
        // A huge number of tiny boxes stops at the box cap instead of walking them all.
        let mut many = Vec::new();
        for _ in 0..(MP4_MAX_BOXES + 10) {
            many.extend(mp4_box(b"free", &[]));
        }
        many.extend(ffmpeg);
        assert_eq!(edit(many, 0), None);
    }

    #[test]
    fn itunsmpb_parsing_and_validation() {
        let rev = |key: &str, v: &str| {
            let mut b = symphonia::core::meta::MetadataBuilder::new();
            b.add_tag(tag(None, key, v));
            b.metadata()
        };
        let smpb = " 00000000 00000840 000003D0 0000000000285FF0 00000000 00000000";
        assert_eq!(itunsmpb(&rev("com.apple.iTunes:iTunSMPB", smpb)), Some((2112, 2_646_000)));
        assert_eq!(itunsmpb(&rev("ITUNSMPB", smpb)), Some((2112, 2_646_000)));
        assert_eq!(itunsmpb(&rev("com.apple.iTunes:iTunNORM", smpb)), None);
        assert_eq!(itunsmpb(&rev("iTunSMPB", " 00000000 zz")), None);

        let mut p = CodecParameters::new();
        p.for_codec(symphonia::core::codecs::CODEC_TYPE_AAC)
            .with_sample_rate(44_100)
            .with_time_base(TimeBase::new(1, 44_100))
            .with_n_frames(2_649_088)
            .with_extra_data(vec![0x12, 0x10].into_boxed_slice());
        let trim = |d, l| itunsmpb_trim(&p, (d, l));
        assert_eq!(
            trim(2112, 2_646_000),
            Some(Trim {
                start_ts: 2112,
                end_ts: 2_648_112
            })
        );
        assert_eq!(trim(2112, 0), None, "no length");
        assert_eq!(trim(9000, 1000), None, "implausible delay");
        assert_eq!(trim(2112, 2_648_000), None, "longer than the track");
        // HE-AAC is never trimmed (symphonia decodes only its core).
        p.with_extra_data(vec![0x2b, 0x92, 0x08, 0x00].into_boxed_slice());
        assert_eq!(itunsmpb_trim(&p, (2112, 2_646_000)), None);
        // Neither is a track whose time scale is twice the AAC rate (implicit SBR).
        p.with_extra_data(vec![0x13, 0x88].into_boxed_slice())
            .with_sample_rate(22_050);
        assert_eq!(itunsmpb_trim(&p, (2112, 1_000_000)), None);
        // Nor one whose container says 44.1 kHz over a 22.05 kHz AAC-LC core (implicit SBR
        // with the output rate in the sample entry: symphonia decodes the core at 22.05 kHz).
        p.with_sample_rate(44_100);
        assert_eq!(itunsmpb_trim(&p, (2112, 1_000_000)), None);
        // The same core rate in the container is plain LC again.
        p.with_extra_data(vec![0x12, 0x10].into_boxed_slice());
        assert!(itunsmpb_trim(&p, (2112, 1_000_000)).is_some());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn aiff_and_caf_decode_bit_identical_to_the_wav_and_seek() {
        let tmp = Tmp::new("aiffcaf");
        let wav = tmp.file("src.wav");
        let rate = 44_100;
        write_wav16(&wav, rate, 2, &tone16(rate, 0, rate as usize + 1234));
        let reference = decode_rest(&mut TrackSource::open(&wav).unwrap());
        let cases: [(&str, &[&str], u32); 3] = [
            ("t.aiff", &["-f", "AIFF", "-d", "BEI24"], 24),
            ("t.caf", &["-f", "caff", "-d", "LEI16"], 16),
            ("alac.caf", &["-f", "caff", "-d", "alac"], 16),
        ];
        for (name, args, bits) in cases {
            let path = tmp.file(name);
            if !afconvert(args, &wav, &path) {
                return;
            }
            let mut src = TrackSource::open(&path).unwrap();
            assert_eq!(src.meta().bits, Some(bits), "{name}");
            assert_eq!(src.meta().sample_rate, rate);
            let all = decode_rest(&mut src);
            assert_eq!(all.len(), reference.len(), "{name}");
            assert!(
                all.iter().zip(&reference).all(|(a, b)| a.to_bits() == b.to_bits()),
                "{name} is not bit-identical to the WAV"
            );
            let mut src = TrackSource::open(&path).unwrap();
            src.seek_ms(500).unwrap();
            let at = rate as usize / 2 * 2;
            let got = decode_samples(&mut src, 2048);
            assert_eq!(got, reference[at..at + 2048], "{name} after seek_ms(500)");
        }
    }

    /// APEv2 tag (optional header, items, footer).
    fn ape_tag(version: u32, items: &[(&str, &[u8], u32)], header: bool) -> Vec<u8> {
        let mut body = Vec::new();
        for (key, value, flags) in items {
            body.extend_from_slice(&(value.len() as u32).to_le_bytes());
            body.extend_from_slice(&flags.to_le_bytes());
            body.extend_from_slice(key.as_bytes());
            body.push(0);
            body.extend_from_slice(value);
        }
        let size = (body.len() + 32) as u32;
        let block = |is_header: bool| {
            let mut b = b"APETAGEX".to_vec();
            b.extend_from_slice(&version.to_le_bytes());
            b.extend_from_slice(&size.to_le_bytes());
            b.extend_from_slice(&(items.len() as u32).to_le_bytes());
            let has_header = if header { 0x8000_0000u32 } else { 0 };
            let flags = has_header | if is_header { 0x2000_0000 } else { 0 };
            b.extend_from_slice(&flags.to_le_bytes());
            b.extend_from_slice(&[0u8; 8]);
            b
        };
        let mut out = if header { block(true) } else { Vec::new() };
        out.extend(body);
        out.extend(block(false));
        out
    }

    fn id3v1() -> Vec<u8> {
        let mut t = b"TAG".to_vec();
        t.resize(128, b' ');
        t
    }

    fn ape_rg(bytes: Vec<u8>) -> ReplayGainTags {
        read_ape_replay_gain(&mut std::io::Cursor::new(bytes))
    }

    #[test]
    fn apev2_replay_gain_parser() {
        let audio = vec![0x55u8; 300];
        let items: &[(&str, &[u8], u32)] = &[
            ("Artist", b"Someone", 0),
            ("REPLAYGAIN_TRACK_GAIN", b"-7.50 dB", 0),
            ("REPLAYGAIN_TRACK_PEAK", b"0.912", 0),
            ("REPLAYGAIN_ALBUM_GAIN", b"-6.25 dB", 0),
            ("REPLAYGAIN_ALBUM_PEAK", b"1.000000", 0),
        ];
        let full = ReplayGainTags {
            track_gain_db: Some(-7.5),
            track_peak: Some(0.912),
            album_gain_db: Some(-6.25),
            album_peak: Some(1.0),
        };
        let with = |tail: &[Vec<u8>]| {
            let mut f = audio.clone();
            for t in tail {
                f.extend_from_slice(t);
            }
            f
        };
        // Footer only (v2), header + footer, followed by ID3v1, version 1000.
        assert_eq!(ape_rg(with(&[ape_tag(2000, items, false)])), full);
        assert_eq!(ape_rg(with(&[ape_tag(2000, items, true)])), full);
        assert_eq!(ape_rg(with(&[ape_tag(2000, items, true), id3v1()])), full);
        assert_eq!(ape_rg(with(&[ape_tag(1000, items, false)])), full);
        // Keys in any case; binary items skipped; the first valid value of a field wins.
        let lower = ape_tag(
            2000,
            &[
                ("replaygain_track_gain", b"\x00\x01", 1 << 1),
                ("replaygain_track_gain", b"+1.5 dB", 0),
                ("Replaygain_Track_Gain", b"-3 dB", 0),
            ],
            false,
        );
        let rg = ape_rg(with(&[lower]));
        assert_eq!(rg.track_gain_db, Some(1.5));
        assert_eq!(rg.album_gain_db, None);
        // Nothing there, or not an APE tag.
        assert_eq!(ape_rg(audio.clone()), ReplayGainTags::default());
        assert_eq!(ape_rg(Vec::new()), ReplayGainTags::default());
        assert_eq!(ape_rg(with(&[id3v1()])), ReplayGainTags::default());
        assert_eq!(ape_rg(with(&[ape_tag(3000, items, false)])), ReplayGainTags::default());
    }

    #[test]
    fn damaged_apev2_tags_are_ignored_without_panicking() {
        let good = ape_tag(2000, &[("REPLAYGAIN_TRACK_GAIN", b"-7.50 dB", 0)], false);
        let mut file = vec![0x55u8; 100];
        file.extend_from_slice(&good);
        assert_eq!(ape_rg(file.clone()).track_gain_db, Some(-7.5));
        let item = 100; // offset of the first item's value_len
        // value_len one past the tag, and absurdly large.
        for value_len in [8 + 33, u32::MAX] {
            let mut bad = file.clone();
            bad[item..item + 4].copy_from_slice(&value_len.to_le_bytes());
            assert_eq!(ape_rg(bad), ReplayGainTags::default(), "value_len {value_len}");
        }
        // Size larger than the 64 KiB cap, larger than the file, smaller than a footer.
        let footer = file.len() - 32;
        for size in [64 * 1024 + 1, 10_000, 31] {
            let mut bad = file.clone();
            bad[footer + 12..footer + 16].copy_from_slice(&(size as u32).to_le_bytes());
            assert_eq!(ape_rg(bad), ReplayGainTags::default(), "size {size}");
        }
        // A genuine 64 KiB+ tag is rejected as a whole.
        let big = vec![b'x'; 64 * 1024];
        let mut huge = vec![0x55u8; 100];
        let items: &[(&str, &[u8], u32)] =
            &[("Comment", &big, 0), ("REPLAYGAIN_TRACK_GAIN", b"-1 dB", 0)];
        huge.extend(ape_tag(2000, items, false));
        assert_eq!(ape_rg(huge), ReplayGainTags::default());
        // Too many items claimed; a key without its terminator; truncated everywhere.
        let mut bad = file.clone();
        bad[footer + 16..footer + 20].copy_from_slice(&257u32.to_le_bytes());
        assert_eq!(ape_rg(bad), ReplayGainTags::default());
        let mut bad = file.clone();
        bad[footer + 16..footer + 20].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(ape_rg(bad), ReplayGainTags::default());
        for cut in 1..good.len() {
            let _ = ape_rg(file[..file.len() - cut].to_vec());
            let mut tail = file.clone();
            tail.drain(100..100 + cut.min(good.len() - 32));
            let _ = ape_rg(tail);
        }
    }

    #[test]
    fn mp3_with_an_apev2_footer_gets_its_replay_gain_and_the_same_audio() {
        let tmp = Tmp::new("ape_mp3");
        let plain = tmp.file("plain.mp3");
        std::fs::write(&plain, silent_mp3(60)).unwrap();
        let frames = decode_rest(&mut TrackSource::open(&plain).unwrap()).len();
        assert!(frames > 0);
        let tag = ape_tag(2000, &[("REPLAYGAIN_TRACK_GAIN", b"-7.50 dB", 0)], true);
        for with_id3v1 in [false, true] {
            let mut bytes = silent_mp3(60);
            bytes.extend_from_slice(&tag);
            if with_id3v1 {
                bytes.extend(id3v1());
            }
            let path = tmp.file(&format!("tagged_{with_id3v1}.mp3"));
            std::fs::write(&path, &bytes).unwrap();
            let mut src = TrackSource::open(&path).unwrap();
            assert_eq!(src.meta().replay_gain.track_gain_db, Some(-7.5));
            assert_eq!(decode_rest(&mut src).len(), frames, "the tag is not audio");
            // Only MP3/AAC files are read for APE tags.
            let other = tmp.file(&format!("tagged_{with_id3v1}.flac"));
            std::fs::write(&other, &bytes).unwrap();
            assert_eq!(ape_replay_gain_for(&other), ReplayGainTags::default());
        }
    }

    #[test]
    fn a_source_is_pristine_until_decoded_or_sought() {
        let tmp = Tmp::new("pristine");
        let wav = tmp.file("a.wav");
        write_wav16(&wav, 8_000, 1, &vec![1000i16; 8_000]);
        let mut src = TrackSource::open(&wav).unwrap();
        assert!(src.is_pristine());
        src.decode_next().unwrap().unwrap();
        assert!(!src.is_pristine());
        let mut src = TrackSource::open(&wav).unwrap();
        src.seek_ms(0).unwrap();
        assert!(!src.is_pristine());
        // So does a seek that only reaches the end of the track.
        let mut src = TrackSource::open(&wav).unwrap();
        src.seek_ms(10_000).unwrap();
        assert!(!src.is_pristine());
    }

    /// The decode-skip fallback replaces the whole source with a freshly opened (pristine)
    /// one; the public `seek_ms` must still leave it marked as used.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_source_is_not_pristine_after_the_reopen_seek_fallback() {
        let tmp = Tmp::new("pristine_fallback");
        let (wav, caf) = (tmp.file("a.wav"), tmp.file("a.caf"));
        write_wav16(&wav, 44_100, 2, &tone16(44_100, 0, 44_100));
        if !afconvert(&["-f", "caff", "-d", "alac"], &wav, &caf) {
            return;
        }
        let reference = decode_rest(&mut TrackSource::open(&wav).unwrap());
        let mut src = TrackSource::open(&caf).unwrap();
        decode_rest(&mut src);
        // symphonia's CAF reader cannot seek compressed audio once it is at the end, so
        // this seek reopens the file and skips by decoding.
        src.seek_ms(500).unwrap();
        assert!(src.sample_buf.is_none(), "expected the reopen fallback");
        assert!(!src.is_pristine());
        let got = decode_samples(&mut src, 2048);
        assert_eq!(got, reference[44_100..44_100 + 2048]);
    }
}
