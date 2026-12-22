//! Reading `.lrc` files in the encodings they come in.
//!
//! Lyrics files from Japanese (and Chinese) sources are often Shift_JIS or GBK, and Windows
//! editors save UTF-16 with a byte order mark. `fs::read_to_string` rejects all of those, so
//! such a file used to show up as "could not read", and the scanner dropped it from the
//! library. The text is decoded here instead: BOM first, then UTF-8, then Shift_JIS, then
//! GB18030 (the two legacy encodings overlap, so a file that is valid Shift_JIS is taken as
//! Shift_JIS).

use std::io;
use std::path::Path;

use encoding_rs::{Encoding, GB18030, SHIFT_JIS, UTF_16BE, UTF_16LE};

/// Text of an `.lrc` file and how it was stored (the timing editor tells the user when saving
/// changes that).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedLrc {
    pub text: String,
    /// Encoding name; "UTF-8" with or without a byte order mark.
    pub encoding: &'static str,
    pub bom: bool,
    /// Some bytes fit no encoding and were replaced: `text` is not everything the file holds.
    pub damaged: bool,
}

/// Decodes the bytes of an `.lrc` file. A leading byte order mark is removed.
pub fn decode_lrc_bytes(bytes: &[u8]) -> String {
    decode_lrc(bytes).text
}

/// [`decode_lrc_bytes`] with the detected encoding.
pub fn decode_lrc(bytes: &[u8]) -> DecodedLrc {
    let utf8 = |text: String, bom, damaged| DecodedLrc { text, encoding: "UTF-8", bom, damaged };
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        let text = String::from_utf8_lossy(rest);
        let damaged = matches!(text, std::borrow::Cow::Owned(_));
        return utf8(text.into_owned(), true, damaged);
    }
    for (mark, encoding) in [([0xFF, 0xFE], UTF_16LE), ([0xFE, 0xFF], UTF_16BE)] {
        if let Some(rest) = bytes.strip_prefix(&mark) {
            let (text, damaged) = encoding.decode_without_bom_handling(rest);
            return DecodedLrc { text: text.into_owned(), encoding: encoding.name(), bom: true, damaged };
        }
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return utf8(text.to_owned(), false, false);
    }
    for encoding in [SHIFT_JIS, GB18030] {
        if let Some(text) = decode_exact(encoding, bytes) {
            return DecodedLrc { text, encoding: encoding.name(), bom: false, damaged: false };
        }
    }
    // Nothing fits cleanly: show what can be shown.
    let text = SHIFT_JIS.decode_without_bom_handling(bytes).0.into_owned();
    DecodedLrc { text, encoding: SHIFT_JIS.name(), bom: false, damaged: true }
}

fn decode_exact(encoding: &'static Encoding, bytes: &[u8]) -> Option<String> {
    let (text, had_errors) = encoding.decode_without_bom_handling(bytes);
    (!had_errors).then(|| text.into_owned())
}

/// Reads an `.lrc` file as text (see [`decode_lrc_bytes`]).
pub fn read_lrc_text(path: impl AsRef<Path>) -> io::Result<String> {
    Ok(decode_lrc_bytes(&std::fs::read(path)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LRC: &str = "[00:01.00]あいう\n[00:02.00]夜の駅\n";

    #[test]
    fn utf8_is_unchanged_and_a_bom_is_removed() {
        assert_eq!(decode_lrc_bytes(LRC.as_bytes()), LRC);
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice(LRC.as_bytes());
        assert_eq!(decode_lrc_bytes(&with_bom), LRC);
    }

    #[test]
    fn utf16_with_a_bom_is_decoded() {
        let le: Vec<u8> = [0xFF, 0xFE].into_iter().chain(LRC.encode_utf16().flat_map(u16::to_le_bytes)).collect();
        let be: Vec<u8> = [0xFE, 0xFF].into_iter().chain(LRC.encode_utf16().flat_map(u16::to_be_bytes)).collect();
        assert_eq!(decode_lrc_bytes(&le), LRC);
        assert_eq!(decode_lrc_bytes(&be), LRC);
    }

    #[test]
    fn shift_jis_and_gbk_are_detected() {
        let (sjis, _, bad) = SHIFT_JIS.encode(LRC);
        assert!(!bad);
        assert_eq!(decode_lrc_bytes(&sjis), LRC);

        let zh = "[00:01.00]我爱你\n[00:02.00]月亮代表我的心\n";
        let (gbk, _, bad) = GB18030.encode(zh);
        assert!(!bad);
        assert_eq!(decode_lrc_bytes(&gbk), zh);
    }

    #[test]
    fn garbage_still_yields_text_instead_of_failing() {
        let text = decode_lrc_bytes(&[b'[', b'0', 0xFF, 0xFF, 0xFF, b']']);
        assert!(text.starts_with("[0"));
    }
}
