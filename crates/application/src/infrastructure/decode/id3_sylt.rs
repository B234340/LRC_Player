//! Synchronised lyrics of an ID3v2 tag (`SYLT`, in ID3v2.2 `SLT`) as LRC text.
//!
//! symphonia 0.5 skips this frame, so the tag at the start of the file is walked here, after
//! the ID3v2.2 / 2.3 / 2.4 documents of id3.org. Only frame headers and the lyrics frames are
//! read (pictures are skipped over, the audio is never touched), and every size is checked
//! against the tag, the file and the limits below, so a damaged tag costs nothing.
//!
//! Left out on purpose: compressed and encrypted frames, time stamps counted in MPEG frames,
//! and content that is not lyrics (chords, events, links, ...).

use super::probe::MAX_EMBEDDED_LYRICS_BYTES;
use std::fmt::Write;
use std::io::{BufRead, Read, Seek, SeekFrom};

/// Largest lyrics frame read (UTF-16 text plus a time per syllable is a few 10 KiB).
const MAX_FRAME_BYTES: u64 = 4 * 1024 * 1024;
/// Part of the tag looked at. Unsynchronised tags cannot be seeked in, so this bounds the
/// reading as well.
const MAX_TAG_BYTES: u64 = 64 * 1024 * 1024;
/// Frames looked at (a real tag has some dozens).
const MAX_FRAMES: usize = 4096;
/// Latest time an LRC time stamp is accepted with (100 hours).
const MAX_TIME_MS: u32 = 100 * 3_600_000;

const TYPE_OTHER: u8 = 0;
const TYPE_LYRICS: u8 = 1;
const STAMP_MILLISECONDS: u8 = 2;

/// LRC text of the synchronised lyrics in the ID3v2 tag `reader` starts with. A frame marked
/// as lyrics is preferred to one of the type "other"; else the first one counts.
pub(super) fn read_synced_lyrics<R: BufRead + Seek>(reader: R) -> Option<String> {
    let mut tag = TagReader::open(reader)?;
    let mut other = None;
    for _ in 0..MAX_FRAMES {
        match tag.next_frame()? {
            Frame::End => break,
            Frame::Skipped => {}
            Frame::Lyrics(body) => match parse_sylt(&body) {
                Some((TYPE_LYRICS, lrc)) => return Some(lrc),
                Some((_, lrc)) => {
                    other.get_or_insert(lrc);
                }
                None => {}
            },
        }
    }
    other
}

enum Frame {
    /// Body with the unsynchronisation and the extra header fields removed.
    Lyrics(Vec<u8>),
    Skipped,
    /// End of the tag, or padding.
    End,
}

/// The body of an ID3v2 tag.
struct TagReader<R> {
    reader: R,
    version: u8,
    /// File position of the end of the tag.
    end: u64,
    pos: u64,
    /// The whole tag is unsynchronised (before ID3v2.4, where it is done per frame).
    unsync_stream: bool,
    /// ID3v2.4: the tag says that every frame is unsynchronised.
    unsync_frames: bool,
    last_was_ff: bool,
}

impl<R: BufRead + Seek> TagReader<R> {
    fn open(mut reader: R) -> Option<Self> {
        let mut header = [0u8; 10];
        reader.read_exact(&mut header).ok()?;
        let [b'I', b'D', b'3', version @ 2..=4, _, flags, size @ ..] = header else { return None };
        // In ID3v2.2 this bit means a compression that was never defined.
        if version == 2 && flags & 0x40 != 0 {
            return None;
        }
        let unsync = flags & 0x80 != 0;
        let mut tag = Self {
            reader,
            version,
            end: 10 + u64::from(syncsafe(size)?).min(MAX_TAG_BYTES),
            pos: 10,
            unsync_stream: unsync && version < 4,
            unsync_frames: unsync && version == 4,
            last_was_ff: false,
        };
        if version > 2 && flags & 0x40 != 0 {
            let size = tag.bytes::<4>()?;
            // ID3v2.4 counts the size field itself.
            let rest = if version == 4 { u64::from(syncsafe(size)?).checked_sub(4)? } else { u64::from(u32::from_be_bytes(size)) };
            tag.skip(rest)?;
        }
        Some(tag)
    }

    /// `None` = the tag is cut off or makes no sense from here on.
    fn next_frame(&mut self) -> Option<Frame> {
        let header_len = if self.version == 2 { 6 } else { 10 };
        if self.pos + header_len > self.end {
            return Some(Frame::End);
        }
        let (is_lyrics, size, flags) = if self.version == 2 {
            let [a, b, c, s @ ..] = self.bytes::<6>()?;
            if !is_frame_id(&[a, b, c]) {
                return Some(Frame::End);
            }
            (&[a, b, c] == b"SLT", u32::from_be_bytes([0, s[0], s[1], s[2]]), 0)
        } else {
            let id = self.bytes::<4>()?;
            if !is_frame_id(&id) {
                return Some(Frame::End);
            }
            let size = self.bytes::<4>()?;
            let [_, flags] = self.bytes::<2>()?;
            let size = if self.version == 4 { self.v24_size(size)? } else { u32::from_be_bytes(size) };
            (&id == b"SYLT", size, flags)
        };
        let mut size = u64::from(size);
        if !self.unsync_stream && self.pos + size > self.end {
            return None;
        }
        // compressed | encrypted, one group byte, data length indicator, unsynchronised
        let (unreadable, group, length, unsync) = match self.version {
            3 => (flags & 0xC0 != 0, flags & 0x20 != 0, false, false),
            4 => (flags & 0x0C != 0, flags & 0x40 != 0, flags & 0x01 != 0, self.unsync_frames || flags & 0x02 != 0),
            _ => (false, false, false, false),
        };
        if !is_lyrics || unreadable || size > MAX_FRAME_BYTES {
            self.skip(size)?;
            return Some(Frame::Skipped);
        }
        let extra = u64::from(group) + if length { 4 } else { 0 };
        if extra > size {
            self.skip(size)?;
            return Some(Frame::Skipped);
        }
        self.skip(extra)?;
        size -= extra;
        let body = self.read(size)?;
        Some(Frame::Lyrics(if unsync { remove_unsync(&body) } else { body }))
    }

    /// Frame size in ID3v2.4: seven bits per byte. Some programs wrote plain numbers; those
    /// are recognised by a set top bit, or by where the next frame is.
    fn v24_size(&mut self, bytes: [u8; 4]) -> Option<u32> {
        let plain = u32::from_be_bytes(bytes);
        let Some(size) = syncsafe(bytes) else { return Some(plain) };
        if size == plain || self.frame_boundary(size)? || !self.frame_boundary(plain)? {
            return Some(size);
        }
        Some(plain)
    }

    /// Whether a frame, padding or the end of the tag comes `size` bytes from here.
    fn frame_boundary(&mut self, size: u32) -> Option<bool> {
        let at = self.pos + u64::from(size);
        if at + 10 > self.end {
            return Some(at <= self.end);
        }
        let mut id = [0u8; 4];
        self.reader.seek(SeekFrom::Start(at)).ok()?;
        let read = self.reader.read_exact(&mut id);
        self.reader.seek(SeekFrom::Start(self.pos)).ok()?;
        Some(read.is_ok() && (id == [0; 4] || is_frame_id(&id)))
    }

    /// Next byte of an unsynchronised tag: the zero put in after each 0xFF is dropped.
    fn unsync_byte(&mut self) -> Option<u8> {
        loop {
            if self.pos >= self.end {
                return None;
            }
            let mut byte = [0u8];
            self.reader.read_exact(&mut byte).ok()?;
            self.pos += 1;
            let stuffed = self.last_was_ff && byte[0] == 0;
            self.last_was_ff = byte[0] == 0xFF;
            if !stuffed {
                return Some(byte[0]);
            }
        }
    }

    fn bytes<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.read(N as u64)?.try_into().ok()
    }

    fn read(&mut self, size: u64) -> Option<Vec<u8>> {
        if self.unsync_stream {
            return (0..size).map(|_| self.unsync_byte()).collect();
        }
        if self.pos + size > self.end {
            return None;
        }
        // Grows with what is really there, whatever the size field claims.
        let mut out = Vec::new();
        self.reader.by_ref().take(size).read_to_end(&mut out).ok()?;
        self.pos += size;
        (out.len() as u64 == size).then_some(out)
    }

    fn skip(&mut self, size: u64) -> Option<()> {
        if self.unsync_stream {
            return (0..size).try_for_each(|_| self.unsync_byte().map(|_| ()));
        }
        if self.pos + size > self.end {
            return None;
        }
        self.reader.seek_relative(size as i64).ok()?;
        self.pos += size;
        Some(())
    }
}

/// 28-bit number in four bytes of seven bits; `None` if a top bit is set.
fn syncsafe(bytes: [u8; 4]) -> Option<u32> {
    bytes.iter().try_fold(0u32, |n, &b| (b < 0x80).then_some(n << 7 | u32::from(b)))
}

fn is_frame_id(id: &[u8]) -> bool {
    id.iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn remove_unsync(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut last = 0u8;
    for &b in data {
        if !(last == 0xFF && b == 0) {
            out.push(b);
        }
        last = b;
    }
    out
}

/// Text encodings of ID3v2.
#[derive(Clone, Copy)]
enum TextEncoding {
    Latin1,
    /// Byte order from the last byte order mark seen (many programs write only one).
    Utf16 { big_endian: bool },
    Utf8,
}

/// Splits the text up to its terminator (or the end) off `data`. The flag says whether there
/// was a terminator.
fn take_text(data: &mut &[u8], encoding: &mut TextEncoding) -> (String, bool) {
    let input = *data;
    let wide = matches!(encoding, TextEncoding::Utf16 { .. });
    let (end, next) = if wide {
        let end = input.chunks_exact(2).position(|c| c == [0, 0]).map(|i| i * 2);
        (end, end.map(|e| e + 2))
    } else {
        let end = input.iter().position(|&b| b == 0);
        (end, end.map(|e| e + 1))
    };
    let raw = &input[..end.unwrap_or(input.len())];
    *data = &input[next.unwrap_or(input.len())..];
    let text = match encoding {
        TextEncoding::Latin1 => raw.iter().map(|&b| char::from(b)).collect(),
        TextEncoding::Utf8 => String::from_utf8_lossy(raw).into_owned(),
        TextEncoding::Utf16 { big_endian } => {
            let raw = match raw {
                [0xFF, 0xFE, rest @ ..] => {
                    *big_endian = false;
                    rest
                }
                [0xFE, 0xFF, rest @ ..] => {
                    *big_endian = true;
                    rest
                }
                _ => raw,
            };
            let units = raw.chunks_exact(2).map(|c| if *big_endian { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) });
            char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
        }
    };
    (text, end.is_some())
}

/// Content type and LRC text of a `SYLT` body: encoding, language (3), time stamp format,
/// content type, description, then text + time (32 bit) over and over.
fn parse_sylt(body: &[u8]) -> Option<(u8, String)> {
    let [encoding, _, _, _, stamp, content, rest @ ..] = body else { return None };
    if *stamp != STAMP_MILLISECONDS || !matches!(*content, TYPE_LYRICS | TYPE_OTHER) {
        return None;
    }
    let mut encoding = match encoding {
        0 => TextEncoding::Latin1,
        1 => TextEncoding::Utf16 { big_endian: false },
        2 => TextEncoding::Utf16 { big_endian: true },
        3 => TextEncoding::Utf8,
        _ => return None,
    };
    let mut data = rest;
    take_text(&mut data, &mut encoding);
    let mut entries = Vec::new();
    while !data.is_empty() {
        let (text, terminated) = take_text(&mut data, &mut encoding);
        let Some((time, rest)) = data.split_first_chunk::<4>().filter(|_| terminated) else { break };
        data = rest;
        let time = u32::from_be_bytes(*time);
        if time <= MAX_TIME_MS {
            entries.push((time, clean_text(&text)));
        }
    }
    let words: Vec<_> = entries.iter().filter(|(_, text)| !text.trim().is_empty()).collect();
    // All at one time: not synchronised, whatever the frame says.
    let timed = words.len() == 1 || words.windows(2).any(|w| w[0].0 != w[1].0);
    let plausible = *content == TYPE_LYRICS
        || (words.len() > 1 && words.windows(2).all(|w| w[0].0 <= w[1].0) && !words.iter().any(|(_, t)| t.contains("://")));
    if words.is_empty() || !timed || !plausible {
        return None;
    }
    let lrc = to_lrc(&entries);
    (lrc.len() <= MAX_EMBEDDED_LYRICS_BYTES).then_some((*content, lrc))
}

/// `\n` for every kind of line break, no other control characters, and no `[01:02.03]` /
/// `<01:02.03>` inside the text (it would be read as a time of its own).
fn clean_text(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(c) = rest.chars().next() {
        if let Some(len) = time_tag_len(rest) {
            rest = &rest[len..];
            continue;
        }
        if c == '\n' || !c.is_control() {
            out.push(c);
        } else if c == '\t' {
            out.push(' ');
        }
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// Length of the time tag `s` starts with.
fn time_tag_len(s: &str) -> Option<usize> {
    let close = match s.as_bytes().first()? {
        b'[' => ']',
        b'<' => '>',
        _ => return None,
    };
    let end = s.find(close)?;
    let (minutes, seconds) = s[1..end].split_once(':')?;
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit() || b == b'.' || b == b'+');
    (number(minutes) && number(seconds)).then_some(end + 1)
}

/// Entries as LRC. A line break at the start or the end of an entry (both are in use) separates
/// the lines of files with a time per syllable. Without any line break every entry is a line.
fn to_lrc(entries: &[(u32, String)]) -> String {
    let entry_per_line = !entries.iter().any(|(_, text)| text.contains('\n'));
    let mut lines: Vec<(u32, String)> = Vec::new();
    let mut line: Vec<(u32, &str)> = Vec::new();
    for (time, text) in entries {
        for (i, part) in text.split('\n').enumerate() {
            if i > 0 {
                finish_line(&mut lines, &mut line);
            }
            // An entry without any text ends the words before it.
            if !part.trim().is_empty() || (i == 0 && text.trim().is_empty()) {
                line.push((*time, part));
            }
        }
        if entry_per_line {
            finish_line(&mut lines, &mut line);
        }
    }
    finish_line(&mut lines, &mut line);

    let mut out = String::new();
    for (i, (time, text)) in lines.iter().enumerate() {
        // Silence that lasts until the next line starts says nothing.
        let ends_at_once = text.is_empty() && lines.get(i + 1).is_some_and(|(next, _)| next <= time);
        if !ends_at_once {
            let _ = writeln!(out, "[{}]{text}", lrc_time(*time));
        }
    }
    out
}

/// Moves `line` (its timed parts) to `lines` as start time and LRC text without that time.
/// Empty text = silence from then on.
fn finish_line(lines: &mut Vec<(u32, String)>, line: &mut Vec<(u32, &str)>) {
    let is_word = |(_, text): &(u32, &str)| !text.trim().is_empty();
    let Some(first) = line.iter().position(is_word) else {
        lines.extend(line.first().map(|(time, _)| (*time, String::new())));
        line.clear();
        return;
    };
    let last = line.iter().rposition(is_word).unwrap_or(first);
    let start = line[first].0;
    let end = line.last().filter(|_| line.len() > last + 1).map(|(time, _)| *time);
    if first == last {
        lines.push((start, line[first].1.trim().to_string()));
        lines.extend(end.filter(|end| *end > start).map(|end| (end, String::new())));
    } else {
        let mut out = String::new();
        // Times inside a line never run backwards.
        let mut latest = start;
        for (i, (time, text)) in line.iter().enumerate().take(last + 1).skip(first) {
            latest = latest.max(*time);
            let text = if i == first { text.trim_start() } else { text };
            let text = if i == last { text.trim_end() } else { text };
            let _ = write!(out, "<{}>{text}", lrc_time(latest));
        }
        if let Some(end) = end.filter(|end| *end > latest) {
            let _ = write!(out, "<{}>", lrc_time(end));
        }
        lines.push((start, out));
    }
    line.clear();
}

/// `mm:ss.xx`, with a third digit only when it is needed to be exact.
fn lrc_time(ms: u32) -> String {
    let (minutes, seconds, millis) = (ms / 60_000, ms / 1000 % 60, ms % 1000);
    if millis % 10 == 0 {
        format!("{minutes:02}:{seconds:02}.{:02}", millis / 10)
    } else {
        format!("{minutes:02}:{seconds:02}.{millis:03}")
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::io::{BufReader, Cursor};

    fn syncsafe_bytes(n: usize) -> [u8; 4] {
        [21, 14, 7, 0].map(|shift| (n >> shift & 0x7F) as u8)
    }

    /// A tag of `version` with the header `flags` around `body`.
    pub(in super::super) fn tag(version: u8, flags: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![b'I', b'D', b'3', version, 0, flags];
        out.extend(syncsafe_bytes(body.len()));
        out.extend(body);
        out
    }

    pub(in super::super) fn frame(version: u8, id: &str, flags: u8, body: &[u8]) -> Vec<u8> {
        let mut out = id.as_bytes().to_vec();
        match version {
            2 => out.extend(&(body.len() as u32).to_be_bytes()[1..]),
            3 => out.extend((body.len() as u32).to_be_bytes()),
            _ => out.extend(syncsafe_bytes(body.len())),
        }
        if version > 2 {
            out.extend([0, flags]);
        }
        out.extend(body);
        out
    }

    fn encode(encoding: u8, text: &str, bom: bool) -> Vec<u8> {
        let mut out: Vec<u8> = match encoding {
            0 => text.chars().map(|c| c as u8).collect(),
            1 => bom.then_some([0xFF, 0xFE]).into_iter().flatten().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect(),
            2 => text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
            _ => text.as_bytes().to_vec(),
        };
        out.extend(if matches!(encoding, 1 | 2) { &[0, 0][..] } else { &[0] });
        out
    }

    fn sylt_with(encoding: u8, stamp: u8, content: u8, entries: &[(&str, u32)]) -> Vec<u8> {
        let mut out = vec![encoding, b'j', b'p', b'n', stamp, content];
        out.extend(encode(encoding, "desc", true));
        for (text, time) in entries {
            out.extend(encode(encoding, text, true));
            out.extend(time.to_be_bytes());
        }
        out
    }

    /// UTF-8 lyrics in milliseconds.
    pub(in super::super) fn sylt(entries: &[(&str, u32)]) -> Vec<u8> {
        sylt_with(3, 2, 1, entries)
    }

    fn read(file: Vec<u8>) -> Option<String> {
        read_synced_lyrics(BufReader::new(Cursor::new(file)))
    }

    const LINES: &[(&str, u32)] = &[("One", 1_000), ("Two", 2_345), ("", 61_000)];
    const LINES_LRC: &str = "[00:01.00]One\n[00:02.345]Two\n[01:01.00]\n";

    #[test]
    fn every_tag_version_is_read_past_other_frames() {
        for (version, id, other) in [(2, "SLT", "TT2"), (3, "SYLT", "TIT2"), (4, "SYLT", "TIT2")] {
            let mut body = frame(version, other, 0, b"\x03Title");
            // A picture whose size reads differently as a plain and as a seven-bit number.
            body.extend(frame(version, if version == 2 { "PIC" } else { "APIC" }, 0, &[0xAB; 1000]));
            body.extend(frame(version, id, 0, &sylt(LINES)));
            body.extend([0; 64]);
            assert_eq!(read(tag(version, 0, &body)).as_deref(), Some(LINES_LRC), "ID3v2.{version}");
        }
    }

    #[test]
    fn every_text_encoding_is_read() {
        for (encoding, text) in [(0, "Caf\u{e9}"), (1, "夜の駅\u{1F319}"), (2, "夜の駅\u{1F319}"), (3, "夜の駅")] {
            let body = sylt_with(encoding, 2, 1, &[(text, 1_000), ("b", 2_000)]);
            let lrc = read(tag(3, 0, &frame(3, "SYLT", 0, &body)));
            assert_eq!(lrc, Some(format!("[00:01.00]{text}\n[00:02.00]b\n")), "encoding {encoding}");
        }
        // A byte order mark in the description only, for either order.
        for big in [false, true] {
            let units = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(|u| if big { u.to_be_bytes() } else { u.to_le_bytes() }).collect() };
            let mut body = vec![1, b'j', b'p', b'n', 2, 1];
            body.extend(units("\u{FEFF}\0夜\0"));
            body.extend(5_000u32.to_be_bytes());
            assert_eq!(parse_sylt(&body), Some((1, "[00:05.00]夜\n".to_string())));
        }
        assert_eq!(parse_sylt(&sylt_with(4, 2, 1, LINES)), None, "unknown encoding");
    }

    #[test]
    fn syllables_become_words_and_line_breaks_become_lines() {
        let expected = "[00:01.00]<00:01.00>Stran<00:01.20>gers <00:01.50>in\n[00:02.00]<00:02.00>the<00:02.50> night\n";
        // Break before the first syllable (as in the ID3 document), or after the last one.
        let before = [("Stran", 1_000), ("gers ", 1_200), ("in", 1_500), ("\nthe", 2_000), (" night", 2_500)];
        let after = [("Stran", 1_000), ("gers ", 1_200), ("in\r\n", 1_500), ("the", 2_000), (" night\n", 2_500)];
        assert_eq!(parse_sylt(&sylt(&before)), Some((1, expected.to_string())));
        assert_eq!(parse_sylt(&sylt(&after)), Some((1, expected.to_string())));
        // Whole lines with breaks are plain LRC; so are lines without any break.
        for entries in [[("\nOne", 1_000), ("\nTwo", 2_000)], [("One\n", 1_000), ("Two\n", 2_000)], [("One", 1_000), ("Two", 2_000)]] {
            assert_eq!(parse_sylt(&sylt(&entries)), Some((1, "[00:01.00]One\n[00:02.00]Two\n".to_string())));
        }
    }

    #[test]
    fn an_empty_entry_ends_the_words_before_it() {
        let words = [("a", 1_000), ("b", 1_500), ("\n", 2_000), ("c\n", 5_000)];
        assert_eq!(parse_sylt(&sylt(&words)).unwrap().1, "[00:01.00]<00:01.00>a<00:01.50>b<00:02.00>\n[00:05.00]c\n");
        let line = [("One", 1_000), ("\n", 2_000), ("Two", 5_000), ("\n", 6_000), ("Three", 6_000)];
        assert_eq!(parse_sylt(&sylt(&line)).unwrap().1, "[00:01.00]One\n[00:02.00]\n[00:05.00]Two\n[00:06.00]Three\n");
    }

    #[test]
    fn the_result_is_followed_like_an_lrc_file() {
        use lrc_player_adapters_lyrics::infrastructure::lyrics::LyricsTimeline;
        let (_, lrc) = parse_sylt(&sylt(&[("夜", 1_000), ("の", 1_234), ("駅", 1_500), ("", 1_900), ("\n[Chorus: A]", 3_000)])).unwrap();
        let t = LyricsTimeline::parse(&lrc);
        assert_eq!(t.lines().len(), 2, "{lrc}");
        assert_eq!((t.lines()[0].text.as_str(), t.lines()[0].start_ms, t.lines()[0].end_ms), ("夜の駅", 1_000, 1_900));
        assert_eq!(t.lines()[0].segments.iter().map(|s| s.start_ms).collect::<Vec<_>>(), [1_000, 1_234, 1_500]);
        assert_eq!(t.lines()[1].text, "[Chorus: A]");
    }

    #[test]
    fn time_tags_inside_the_text_are_removed() {
        let (_, lrc) = parse_sylt(&sylt(&[("[00:09.00]One <3", 1_000), ("T<00:07>wo [x:y]", 2_000)])).unwrap();
        assert_eq!(lrc, "[00:01.00]One <3\n[00:02.00]Two [x:y]\n");
    }

    #[test]
    fn only_lyrics_in_milliseconds_are_used() {
        assert_eq!(parse_sylt(&sylt_with(3, 1, 1, LINES)), None, "MPEG frames");
        for content in 2..=8 {
            assert_eq!(parse_sylt(&sylt_with(3, 2, content, LINES)), None, "content type {content}");
        }
        assert!(parse_sylt(&sylt_with(3, 2, 0, LINES)).is_some(), "'other' that looks like lyrics");
        assert_eq!(parse_sylt(&sylt_with(3, 2, 0, &[("mark", 5)])), None);
        assert_eq!(parse_sylt(&sylt_with(3, 2, 0, &[("https://a", 5), ("https://b", 9)])), None);
        assert_eq!(parse_sylt(&sylt_with(3, 2, 0, &[("b", 9), ("a", 5)])), None);
        assert_eq!(parse_sylt(&sylt(&[("a", 0), ("b", 0), ("c", 0)])), None, "no timing at all");
        assert_eq!(parse_sylt(&sylt(&[("", 0), (" ", 10)])), None, "no words");

        let mut body = frame(4, "SYLT", 0, &sylt_with(3, 2, 0, &[("other", 1), ("x", 2)]));
        body.extend(frame(4, "SYLT", 0, &sylt(&[])));
        body.extend(frame(4, "SYLT", 0, &sylt(LINES)));
        assert_eq!(read(tag(4, 0, &body)).as_deref(), Some(LINES_LRC), "an empty frame and 'other' come first in the file");
    }

    fn add_unsync(data: &[u8]) -> Vec<u8> {
        data.iter().flat_map(|&b| if b == 0xFF { vec![b, 0] } else { vec![b] }).collect()
    }

    #[test]
    fn unsynchronisation_is_undone() {
        // UTF-16 (FF FE) and a time with FF 00 in it.
        let body = sylt_with(1, 2, 1, &[("夜", 0x0000_FF00), ("駅", 0x0001_FFFF)]);
        let expected = "[01:05.28]夜\n[02:11.071]駅\n";
        for version in [2, 3] {
            let mut frames = frame(version, if version == 2 { "TT2" } else { "TIT2" }, 0, b"\x01\xFF\xFEa\0");
            frames.extend(frame(version, if version == 2 { "SLT" } else { "SYLT" }, 0, &body));
            assert_eq!(read(tag(version, 0x80, &add_unsync(&frames))).as_deref(), Some(expected), "whole tag, ID3v2.{version}");
        }
        let unsynced = add_unsync(&body);
        assert_eq!(read(tag(4, 0, &frame(4, "SYLT", 0x02, &unsynced))).as_deref(), Some(expected), "frame flag");
        assert_eq!(read(tag(4, 0x80, &frame(4, "SYLT", 0, &unsynced))).as_deref(), Some(expected), "tag flag");
        // With a group byte and the data length indicator.
        let mut long = vec![7];
        long.extend(syncsafe_bytes(body.len()));
        long.extend(&unsynced);
        assert_eq!(read(tag(4, 0x80, &frame(4, "SYLT", 0x43, &long))).as_deref(), Some(expected));
    }

    #[test]
    fn extended_headers_are_skipped() {
        let frames = frame(3, "SYLT", 0, &sylt(LINES));
        let v3 = [&[0, 0, 0, 6, 0, 0, 0, 0, 0, 0][..], &frames].concat();
        assert_eq!(read(tag(3, 0x40, &v3)).as_deref(), Some(LINES_LRC));
        let frames = frame(4, "SYLT", 0, &sylt(LINES));
        let v4 = [&[0, 0, 0, 12, 1, 0x20, 5, 0, 0, 0, 0, 0][..], &frames].concat();
        assert_eq!(read(tag(4, 0x40, &v4)).as_deref(), Some(LINES_LRC));
        assert_eq!(read(tag(4, 0x40, &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0])), None);
    }

    #[test]
    fn plain_sizes_in_id3v24_are_recognised() {
        let long: Vec<(&str, u32)> = (0..20).map(|i| ("some words", i * 1000)).collect();
        let body = sylt(&long);
        assert!(body.len() > 0x100 && body.len() & 0x80 == 0, "a valid seven-bit number too: {}", body.len());
        for picture in [200, 300, 0x4000] {
            let plain = |id: &str, body: &[u8]| [id.as_bytes(), &(body.len() as u32).to_be_bytes(), &[0, 0], body].concat();
            let frames = [plain("APIC", &vec![0xAB; picture]), plain("SYLT", &body)].concat();
            assert_eq!(read(tag(4, 0, &frames)).unwrap().lines().count(), 20, "picture of {picture} bytes");
        }
    }

    #[test]
    fn compressed_and_encrypted_frames_are_skipped() {
        for (version, flags) in [(3, 0x80), (3, 0x40), (4, 0x08), (4, 0x04)] {
            let mut frames = frame(version, "SYLT", flags, &sylt(&[("garbage", 1)]));
            assert_eq!(read(tag(version, 0, &frames)), None);
            frames.extend(frame(version, "SYLT", 0, &sylt(LINES)));
            assert_eq!(read(tag(version, 0, &frames)).as_deref(), Some(LINES_LRC));
        }
        let grouped = [&[1][..], &sylt(LINES)].concat();
        assert_eq!(read(tag(3, 0, &frame(3, "SYLT", 0x20, &grouped))).as_deref(), Some(LINES_LRC));
        assert_eq!(read(tag(2, 0x40, &frame(2, "SLT", 0, &sylt(LINES)))), None, "ID3v2.2 compression");
    }

    #[test]
    fn damaged_tags_neither_panic_nor_allocate_what_they_claim() {
        let good = tag(4, 0x80, &frame(4, "SYLT", 0x43, &[&[1, 0, 0, 0, 9][..], &sylt_with(1, 2, 1, &[("夜の", 1_000), ("駅\n", 2_000)])].concat()));
        for version in 2..=4u8 {
            for flags in [0, 0x40, 0x80, 0xC0] {
                let mut file = good.clone();
                (file[3], file[5]) = (version, flags);
                // Cut off anywhere, and any single byte changed.
                for len in 0..=file.len() {
                    let _ = read(file[..len].to_vec());
                }
                for i in 5..file.len() {
                    for value in [0x00, 0x01, 0x7F, 0x80, 0xFF] {
                        let mut bad = file.clone();
                        bad[i] = value;
                        let _ = read(bad);
                    }
                }
            }
        }
        // A frame of 200 MB in a file of a few bytes.
        let mut huge = vec![b'I', b'D', b'3', 3, 0, 0, 0x7F, 0x7F, 0x7F, 0x7F];
        huge.extend(b"SYLT\x0C\0\0\0\0\0\x03jpn");
        assert_eq!(read(huge), None);
        assert_eq!(read(b"ID3".to_vec()), None);
        assert_eq!(read(b"RIFF....WAVE".to_vec()), None);
    }

    #[test]
    fn oversized_lyrics_are_ignored() {
        let text = "x".repeat(1000);
        let entries: Vec<(&str, u32)> = (0..600).map(|i| (text.as_str(), i)).collect();
        assert_eq!(parse_sylt(&sylt(&entries)), None);
        let times: Vec<(&str, u32)> = vec![("a", 1_000), ("b", u32::MAX), ("c", 2_000)];
        assert_eq!(parse_sylt(&sylt(&times)).unwrap().1, "[00:01.00]a\n[00:02.00]c\n", "impossible times are dropped");
    }
}
