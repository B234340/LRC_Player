//! Removes private data from log text before it goes into a diagnostic report.
//!
//! The log is free text: messages of the app with paths, artist and album names in them, error
//! texts of the system in its language, panics. There is no reliable way to tell where a name
//! ends, so the rule is: when in doubt, hide. Everything from the start of a path (or of
//! something that may be a name) to the end of the line goes; what is known to be harmless
//! (time, level, module, the start of the message, error codes, device names, the backtrace of
//! a panic) stays.

use std::borrow::Cow;

const PATH: &str = "<path>";
const TEXT: &str = "<text>";
const FILE: &str = "<file>";
const URL: &str = "<url>";

/// Known values: private ones to be replaced wherever they appear, and device names, which a
/// report is about.
#[derive(Debug, Clone, Default)]
pub struct KnownNames {
    /// Login and display names of the user.
    pub users: Vec<String>,
    pub computers: Vec<String>,
    /// Other private texts (titles, artists, albums, playlist and preset names, ...). A second
    /// line of defence for text without any mark: complete coverage is not needed.
    pub private: Vec<String>,
    /// Names of output devices: kept, except for a user or computer name in them.
    pub devices: Vec<String>,
}

/// Private-use characters around the number of a device name while a line is worked on.
const MARK_START: char = '\u{E000}';
const MARK_END: char = '\u{E001}';

pub struct Redactor {
    /// (lower case, replacement, also inside words), longest first.
    names: Vec<(Vec<char>, &'static str, bool)>,
    /// (name, name without private parts), longest first.
    devices: Vec<(String, String)>,
}

impl Redactor {
    pub fn new(known: &KnownNames) -> Self {
        let mut names: Vec<(Vec<char>, &'static str, bool)> = Vec::new();
        for (list, replacement) in [(&known.users, "<user>"), (&known.computers, "<computer>"), (&known.private, "<name>")] {
            for name in list {
                let name: Vec<char> = name.trim().chars().map(lower).collect();
                // One letter would hit everywhere.
                if name.len() > 1 || name.iter().any(|c| !c.is_ascii()) {
                    let inside_words = replacement != "<name>" && name.len() >= 4;
                    names.push((name, replacement, inside_words));
                }
            }
        }
        names.sort_by_key(|(name, ..)| std::cmp::Reverse(name.len()));
        let mut redactor = Self { names, devices: Vec::new() };
        let mut devices: Vec<(String, String)> =
            known.devices.iter().filter(|d| !d.trim().is_empty()).map(|d| (d.clone(), redactor.without_names(d))).collect();
        devices.sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
        redactor.devices = devices;
        redactor
    }

    /// Text put together by the app itself (a setting, a line of the signal path): known names,
    /// paths and URLs are hidden, other words are not in doubt.
    pub fn value(&self, text: &str) -> String {
        let marked = self.mark_devices(&clean(text));
        let text = hide_urls(&self.without_names(&marked));
        let text = match find_path(&text) {
            Some(at) => hide_from(&text, at, PATH),
            None => text,
        };
        self.unmark_devices(&text)
    }

    /// The lines of a log file or crash record.
    pub fn log(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        // Number of the next frame while inside a backtrace.
        let mut frame: Option<u32> = None;
        let mut hidden_before = false;
        for line in text.lines() {
            let (kept, hidden) = self.log_line(line, &mut frame);
            // One mark for a whole block of hidden lines.
            if !(hidden && hidden_before) {
                out.push_str(&kept);
                out.push('\n');
            }
            hidden_before = hidden;
        }
        out
    }

    /// The line to show, and whether nothing of it was kept.
    fn log_line(&self, line: &str, frame: &mut Option<u32>) -> (String, bool) {
        if line.trim().is_empty() {
            return (String::new(), false);
        }
        if let Some((prefix, own, message)) = split_log_line(line) {
            *frame = message.starts_with("panic in thread ").then_some(0);
            let message = if own { self.message(message) } else { "<message of a library>".to_string() };
            return (format!("{prefix}{message}"), false);
        }
        if line.starts_with("panic in thread ") {
            *frame = Some(0);
            return (self.message(line), false);
        }
        if is_crash_header(line) {
            *frame = None;
            return (line.to_string(), false);
        }
        if let Some(next) = frame {
            if let Some(kept) = backtrace_line(line, next) {
                return (kept, false);
            }
        }
        // The rest of a message of several lines: could be anything.
        (TEXT.to_string(), true)
    }

    fn message(&self, message: &str) -> String {
        let text = self.mark_devices(&clean(message));
        let text = self.without_names(&text);
        let text = shorten_source_locations(&text);
        let text = hide_urls(&text);
        let text = hide_quoted(&text);
        self.unmark_devices(&hide_doubtful(&text))
    }

    fn without_names(&self, text: &str) -> String {
        if self.names.is_empty() {
            return text.to_string();
        }
        let chars: Vec<char> = text.chars().collect();
        let folded: Vec<char> = chars.iter().copied().map(lower).collect();
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        while i < chars.len() {
            let found = self.names.iter().find(|(name, _, inside_words)| {
                folded[i..].starts_with(name) && (*inside_words || at_word_edges(&folded, i, name.len()))
            });
            match found {
                Some((name, replacement, _)) => {
                    out.push_str(replacement);
                    i += name.len();
                }
                None => {
                    out.push(chars[i]);
                    i += 1;
                }
            }
        }
        out
    }

    fn mark_devices(&self, text: &str) -> String {
        let mut text = text.to_string();
        for (i, (name, _)) in self.devices.iter().enumerate() {
            let mark = format!("{MARK_START}{i}{MARK_END}");
            // (as `{name:?}` writes it, and as it is)
            text = replace_words(&text.replace(&format!("{name:?}"), &mark), name, &mark);
        }
        text
    }

    fn unmark_devices(&self, text: &str) -> String {
        let mut text = text.to_string();
        for (i, (_, shown)) in self.devices.iter().enumerate() {
            text = text.replace(&format!("{MARK_START}{i}{MARK_END}"), shown);
        }
        text
    }
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Whether the ASCII letters and digits of a name end where the name does. (Japanese has no
/// word limits to look at.)
fn at_word_edges(text: &[char], start: usize, len: usize) -> bool {
    let joined = |a: Option<&char>, b: Option<&char>| a.is_some_and(char::is_ascii_alphanumeric) && b.is_some_and(char::is_ascii_alphanumeric);
    let before = start.checked_sub(1).and_then(|i| text.get(i));
    !joined(before, text.get(start)) && !joined(text.get(start + len - 1), text.get(start + len))
}

/// Replaces `name` where it is not a part of a longer word ("default" in "defaults").
fn replace_words(text: &str, name: &str, by: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let joined = |a: Option<char>, b: Option<char>| a.is_some_and(|c| c.is_ascii_alphanumeric()) && b.is_some_and(|c| c.is_ascii_alphanumeric());
    for (at, found) in text.match_indices(name) {
        let end = at + found.len();
        if joined(text[..at].chars().next_back(), name.chars().next()) || joined(name.chars().next_back(), text[end..].chars().next()) {
            continue;
        }
        out.push_str(&text[copied..at]);
        out.push_str(by);
        copied = end;
    }
    out.push_str(&text[copied..]);
    out
}

/// Without control characters and the characters used as marks.
fn clean(text: &str) -> String {
    text.chars().map(|c| if c.is_control() || matches!(c, MARK_START | MARK_END) { ' ' } else { c }).collect()
}

/// Splits `2026-12-22T10:00:00.123456Z  INFO some::module: message` before the message, and
/// says whether to show the message: those of the app, and warnings and errors of others
/// (the detailed messages of libraries can hold whatever was passed to them).
fn split_log_line(line: &str) -> Option<(&str, bool, &str)> {
    let (time, rest) = line.split_once(' ')?;
    let is_time = time.len() >= 20 && time.ends_with('Z') && time.bytes().all(|b| b.is_ascii_digit() || b"-:.TZ".contains(&b));
    let (level, rest) = rest.trim_start().split_once(' ')?;
    if !is_time || !["ERROR", "WARN", "INFO", "DEBUG", "TRACE"].contains(&level) {
        return None;
    }
    let is_module = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_:-".contains(&b));
    let (module, message) = rest.split_once(": ").filter(|(module, _)| is_module(module)).unwrap_or(("", rest));
    let own = module.is_empty() || module.starts_with("lrc_player") || matches!(level, "ERROR" | "WARN");
    Some((&line[..line.len() - message.len()], own, message))
}

/// `==== unix time 123, version 0.1.0 ====`
fn is_crash_header(line: &str) -> bool {
    line.strip_prefix("==== unix time ").and_then(|s| s.strip_suffix(" ====")).is_some_and(|s| {
        s.split_once(", version ").is_some_and(|(time, version)| {
            time.bytes().all(|b| b.is_ascii_digit()) && version.bytes().all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
        })
    })
}

/// A line of a Rust backtrace: `  12: module::function`, or `at <source file>:<line>:<column>`
/// with only the name of the source file. `None` = something else.
fn backtrace_line(line: &str, next: &mut u32) -> Option<String> {
    let text = line.trim();
    if let Some(source) = text.strip_prefix("at ") {
        if *next == 0 {
            return None;
        }
        let name = source.rsplit(['/', '\\']).next().unwrap_or_default();
        let is_source = [".rs:", ".c:", ".cpp:", ".S:"].iter().any(|ext| {
            name.split_once(ext).is_some_and(|(stem, position)| {
                stem.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)) && position.bytes().all(|b| b.is_ascii_digit() || b == b':')
            })
        });
        return Some(format!("             at {}", if is_source { name } else { PATH }));
    }
    let (number, symbol) = text.split_once(": ")?;
    if number.parse() != Ok(*next) || !symbol.is_ascii() || symbol.contains(['/', '\\', '"']) {
        return None;
    }
    // A plain word is a C function; words with spaces are not a symbol unless there is a `::`.
    if symbol.contains(' ') && !symbol.contains("::") {
        return None;
    }
    *next += 1;
    Some(line.to_string())
}

/// `<folder>/file.rs:12:5` as `file.rs:12:5`: where the app was built is private as well.
fn shorten_source_locations(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(".rs:").filter(|&at| rest[at + 4..].starts_with(|c: char| c.is_ascii_digit())) {
        let (before, after) = rest.split_at(at);
        let name = before.rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).map_or(0, |i| i + char_len(before, i));
        let mut start = name;
        if before[..name].ends_with(['/', '\\']) {
            // A folder may have spaces in it: back to "at", as panics put it.
            start = before.rfind(" at ").map(|i| i + 4).or_else(|| before.rfind(char::is_whitespace).map(|i| i + char_len(before, i))).unwrap_or(0);
        }
        out.push_str(&before[..start]);
        out.push_str(&before[name..]);
        out.push_str(".rs:");
        rest = &after[4..];
    }
    out.push_str(rest);
    out
}

fn char_len(s: &str, at: usize) -> usize {
    s[at..].chars().next().map_or(0, char::len_utf8)
}

/// Servers the app talks to.
const KNOWN_HOSTS: &[&str] = &["lrclib.net", "itunes.apple.com", "musicbrainz.org", "coverartarchive.org", "archive.org"];

/// Hides the first URL (all but the scheme and a known server) and everything after it.
fn hide_urls(text: &str) -> String {
    let Some(colon) = text.find("://") else { return text.to_string() };
    let start = text[..colon].rfind(|c: char| !c.is_ascii_alphanumeric()).map_or(0, |i| i + char_len(text, i));
    let host = text[colon + 3..].split(['/', ':', '?', '#', ' ', '"', ')']).next().unwrap_or_default();
    if KNOWN_HOSTS.iter().any(|h| host.eq_ignore_ascii_case(h) || host.to_ascii_lowercase().ends_with(&format!(".{h}"))) {
        let end = colon + 3 + host.len();
        return if text[end..].trim().is_empty() { text.to_string() } else { hide_from(text, end, &format!("/{TEXT}")) };
    }
    hide_from(text, start, URL)
}

/// Panic messages of the standard library with code in backticks.
const STD_PHRASES: &[&str] = &[
    "called `Option::unwrap()` on a `None` value",
    "called `Result::unwrap()` on an `Err` value",
    "called `Result::unwrap_err()` on an `Ok` value",
    "assertion `left == right` failed",
    "assertion `left != right` failed",
];

/// Hides what is in quotes, from the first quote to the last: names with quotes in them cannot
/// be told from two names.
fn hide_quoted(text: &str) -> String {
    let replacement = |inside: &str| if find_path(inside).is_some() { PATH } else { TEXT };
    let mut text = text.to_string();
    // Backticks: the standard library puts the text around them that a slice was out of.
    for quote in ['`', '"'] {
        let from = if quote == '`' { STD_PHRASES.iter().filter_map(|p| Some(text.find(p)? + p.len())).max().unwrap_or(0) } else { 0 };
        let Some(open) = text[from..].find(quote).map(|i| i + from) else { continue };
        match text.rfind(quote).filter(|&close| close > open) {
            Some(close) => {
                let hidden = replacement(&text[open + 1..close]);
                text.replace_range(open..=close, hidden);
            }
            None => text.replace_range(open.., TEXT),
        }
    }
    let is_word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    let mut from = 0;
    while let Some(open) = text[from..].find('\'').map(|i| i + from) {
        if is_word(text[..open].chars().next_back()) {
            from = open + 1; // "can't"
            continue;
        }
        if text[..open].ends_with("thread ") {
            let name = text[open + 1..].split('\'').next().unwrap_or_default();
            if name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-<>:".contains(&b)) && text[open + 1 + name.len()..].starts_with('\'') {
                from = open + 2 + name.len();
                continue;
            }
        }
        let close = text.rmatch_indices('\'').map(|(i, _)| i).find(|&i| i > open && !is_word(text[i + 1..].chars().next()));
        let end = close.map_or(text.len(), |i| i + 1);
        let hidden = replacement(&text[open + 1..close.unwrap_or(text.len())]);
        text.replace_range(open..end, hidden);
        break;
    }
    text
}

/// Extensions of files the app handles; a name with one of them is private.
const FILE_EXTENSIONS: &[&str] = &[
    "mp3", "wav", "wave", "flac", "aac", "m4a", "mp4", "alac", "ogg", "oga", "opus", "aif", "aiff", "aifc", "caf", "mka", "webm", "wma",
    "ape", "wv", "dsf", "dff", "lrc", "txt", "csv", "jpg", "jpeg", "png", "webp", "gif", "bmp", "m3u", "m3u8", "cue", "bak",
];

/// Words after which a message names something.
const NAMING_WORDS: &[&str] = &[" for ", " named ", " called ", " titled ", " command failed: "];

/// Fields and labels with a name as value (`title=...`, `path: ...`).
const NAMING_KEYS: &[&str] = &[
    "title", "artist", "album", "album_artist", "albumartist", "track", "song", "name", "playlist", "preset", "path", "file", "filename",
    "folder", "dir", "directory", "query", "lyrics", "lrc", "text", "line", "user", "username", "host", "hostname", "computer", "stderr",
];

/// Words with a slash that are not paths.
const SLASH_WORDS: &[&str] = &["and/or", "i/o", "l/r", "n/a", "tcp/ip", "m3u/m3u8"];

/// Hides everything from the first doubtful place to the end.
fn hide_doubtful(text: &str) -> String {
    let path = find_path(text);
    let named = find_named(text);
    // A name whose start is unknown: hide everything after the app's own words ("Saving: ").
    let loose = find_loose_name(text).map(|at| match text.find(": ") {
        Some(colon) if colon < at && text[..colon].is_ascii() => colon + 2,
        _ => 0,
    });
    // (a loose name inside a path is part of that path)
    let loose = loose.filter(|_| path.is_none_or(|p| find_loose_name(&text[..p]).is_some()));
    let first = [path.map(|at| (at, PATH)), named.map(|at| (at, TEXT)), loose.map(|at| (at, if has_file_name(text) { FILE } else { TEXT }))];
    match first.into_iter().flatten().min_by_key(|(at, _)| *at) {
        Some((at, replacement)) => {
            let replacement = if path == Some(at) || path.is_some_and(|p| text[at..p].trim().is_empty()) { PATH } else { replacement };
            hide_from(text, at, replacement)
        }
        None => text.to_string(),
    }
}

/// `text` up to `at`, then `replacement`, then the end of the text if it is known to be
/// harmless.
fn hide_from(text: &str, at: usize, replacement: &str) -> String {
    format!("{}{replacement}{}", &text[..at], harmless_end(&text[at..]))
}

/// Start of an absolute path, or one below the home folder: `C:\`, `\\server`, `/`, `~/`.
fn find_path(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let before = |at: usize| text[..at].chars().next_back();
    text.char_indices().map(|(at, _)| at).find(|&at| {
        let next = |n: usize| bytes.get(at + n).copied();
        let separator = |b: Option<u8>| matches!(b, Some(b'\\' | b'/'));
        match bytes[at] {
            b'\\' => !before(at).is_some_and(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '%' | ')')),
            // Not "24/32", "</name>", a slash between spaces, or the URL left by `hide_urls`.
            b'/' => {
                next(1).is_some_and(|b| b != b' ' && (b != b'/' || (before(at) != Some(':') && next(2).is_some_and(|b| b.is_ascii_alphanumeric()))))
                    && !before(at).is_some_and(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '%' | ')' | '<' | '>' | MARK_END))
            }
            b'~' => separator(next(1)),
            drive if drive.is_ascii_alphabetic() => next(1) == Some(b':') && separator(next(2)) && !before(at).is_some_and(char::is_alphanumeric),
            _ => false,
        }
    })
}

/// Position after a word or key that is followed by a name. A device name there may stay, but
/// not what comes after it.
fn find_named(text: &str) -> Option<usize> {
    let lower = text.to_ascii_lowercase();
    let name_at = |at: usize| {
        let mut rest = text[at..].trim_start();
        while let Some(end) = rest.find(MARK_END).filter(|_| rest.starts_with(MARK_START)) {
            let after = &rest[end + MARK_END.len_utf8()..];
            if harmless_end(after) == after {
                return None;
            }
            rest = after.trim_start();
        }
        (!rest.is_empty()).then(|| text.len() - rest.len())
    };
    let words = NAMING_WORDS.iter().flat_map(|w| lower.match_indices(w).map(|(at, w)| at + w.len()));
    let keys = NAMING_KEYS.iter().flat_map(|key| {
        let lower = &lower;
        lower.match_indices(key).filter_map(move |(at, _)| {
            let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
            let end = at + key.len();
            let separated = lower[end..].starts_with('=') || lower[end..].starts_with(": ");
            let own = *key == "lyrics" && lower[..at].ends_with("desktop "); // the lyrics window
            (separated && !own && !lower[..at].ends_with(word)).then_some(end + 1)
        })
    });
    words.chain(keys).filter_map(name_at).min()
}

/// Something that looks like (a part of) a name although nothing announces it: a file name, a
/// relative path, or characters the app's own messages do not have.
fn find_loose_name(text: &str) -> Option<usize> {
    let foreign = text.find(|c: char| !c.is_ascii() && !matches!(c, MARK_START | MARK_END));
    let word = text.split_whitespace().find(|w| is_file_name(w) || is_relative_path(w));
    let word = word.map(|w| w.as_ptr() as usize - text.as_ptr() as usize);
    [foreign, word].into_iter().flatten().min()
}

fn has_file_name(text: &str) -> bool {
    text.split_whitespace().any(is_file_name)
}

fn is_file_name(word: &str) -> bool {
    word.match_indices('.').any(|(at, _)| {
        let ext: Cow<str> = word[at + 1..].chars().take_while(char::is_ascii_alphanumeric).collect::<String>().to_ascii_lowercase().into();
        FILE_EXTENSIONS.contains(&&*ext)
    })
}

fn is_relative_path(word: &str) -> bool {
    if word.contains('\\') {
        return true;
    }
    if word.starts_with("https://") || word.starts_with("http://") {
        return false; // what `hide_urls` left
    }
    let word = word.trim_matches(|c: char| c.is_ascii_punctuation() && !matches!(c, '/' | '.' | '~' | '$'));
    let Some((before, after)) = word.split_once('/') else { return false };
    let unit = after.len() <= 2 && after.bytes().all(|b| b.is_ascii_alphabetic()); // "MB/s"
    word.contains(char::is_alphabetic)
        && !before.is_empty()
        && !unit
        && !["audio", "image", "application"].contains(&before)
        && !SLASH_WORDS.contains(&word.to_ascii_lowercase().as_str())
}

/// Ends of error messages that name nothing. Only these are kept after something hidden.
const HARMLESS_ENDS: &[&str] = &[
    "no such file or directory",
    "permission denied",
    "access is denied.",
    "file exists",
    "is a directory",
    "not a directory",
    "directory not empty",
    "no space left on device",
    "read-only file system",
    "input/output error",
    "connection refused",
    "connection reset by peer",
    "connection timed out",
    "timed out",
    "the system cannot find the file specified.",
    "the system cannot find the path specified.",
    "the process cannot access the file because it is being used by another process.",
    "unexpected end of file",
    "end of stream",
    "stream did not contain valid utf-8",
    "falling back to decode-skip",
    "database is locked",
    "failed",
];

/// The end of `text` that may be shown: a phrase of [`HARMLESS_ENDS`] after ": ", "; " or a
/// space, and `(os error 2)`.
fn harmless_end(text: &str) -> &str {
    let lower = text.to_ascii_lowercase();
    let mut start = text.len();
    if let Some(at) = lower.rfind(" (os error ") {
        let code = &lower[at + 11..];
        if code.strip_suffix(')').is_some_and(|n| n.strip_prefix('-').unwrap_or(n).bytes().all(|b| b.is_ascii_digit())) {
            start = at;
        }
    }
    let body = &lower[..start];
    let phrase = HARMLESS_ENDS.iter().filter_map(|phrase| {
        let before = body.strip_suffix(phrase)?;
        [": ", "; "].iter().find(|s| before.ends_with(**s)).map(|s| before.len() - s.len())
    });
    let status = body.rfind(": status code ").filter(|at| body[at + 14..].bytes().all(|b| b.is_ascii_digit()));
    &text[phrase.chain(status).min().unwrap_or(start)..]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn redactor() -> Redactor {
        Redactor::new(&KnownNames {
            users: names(&["taro", "山田 太郎"]),
            computers: names(&["DESKTOP-AB12"]),
            private: names(&["夜の駅", "Blue Album", "Ok"]),
            devices: names(&["スピーカー (Realtek(R) Audio)", "Taro's AirPods", "Speakers"]),
        })
    }

    /// `message` as the app logs it, without the part before the message.
    fn message(message: &str) -> String {
        let prefix = "2026-12-22T10:00:00.123456Z  WARN lrc_player::presentation::app::x: ";
        let out = redactor().log(&format!("{prefix}{message}"));
        out.strip_prefix(prefix).unwrap_or_else(|| panic!("{out}")).trim_end_matches('\n').to_string()
    }

    #[test]
    fn paths_go_and_the_reason_stays() {
        for path in [
            r"C:\Users\taro\Music\My Album\01 - Song.flac",
            r"c:/Users/x/Music/a b.mp3",
            r"D:\音楽\夜 の 駅\曲.mp3",
            r"\\NAS\share\My Music\a.mp3",
            r"\\?\C:\very long\a.mp3",
            r"\\?\UNC\nas\music\a.mp3",
            "//nas/music/a b.mp3",
            "/home/taro/Music/My Album/song.mp3",
            "/mnt/d/音楽/夜 の 駅/曲.mp3",
            "/Volumes/My Disk/a: b, (live) [x]/c.mp3",
            "/x",
            "~/Music/a b.mp3",
            r"~\Music\a b.mp3",
        ] {
            assert_eq!(message(&format!("cannot open {path}")), "cannot open <path>", "{path}");
            assert_eq!(message(&format!("seek failed on {path}; falling back to decode-skip")), "seek failed on <path>; falling back to decode-skip");
            assert_eq!(message(&format!("reading {path}: No such file or directory (os error 2)")), "reading <path>: No such file or directory (os error 2)");
            assert_eq!(message(&format!("reading {path}: 指定されたファイルが見つかりません。 (os error 2)")), "reading <path> (os error 2)");
            assert_eq!(message(&format!("{path} is corrupt, starting over")), "<path>");
            assert_eq!(message(&format!("({path})")), "(<path>");
            assert_eq!(message(&format!("a={path}")), "a=<path>");
        }
    }

    #[test]
    fn quoted_and_escaped_paths_go() {
        for path in [r"C:\Users\x\My Music\a.mp3", r"\\nas\share\夜 a.mp3", "/home/x/My Music/say \"hi\".mp3", "/m/Don't Stop.mp3"] {
            let expected = "engine error (Some(<path>)): stopped";
            assert_eq!(message(&format!("engine error (Some({path:?})): stopped")), expected, "{path}");
            assert_eq!(message(&format!("engine error (Some(\"{path}\")): stopped")), expected, "{path}");
            assert_eq!(message(&format!("cannot read '{path}' now")), "cannot read <path> now", "{path}");
        }
        assert_eq!(message(r#"scan request: ["/a b/c", "D:\\x y"] (full: true)"#), "scan request: [<path>] (full: true)");
        // A quote that is never closed.
        assert_eq!(message("cannot read \"My Song"), "cannot read <text>");
        assert_eq!(message("cannot read 'My Song"), "cannot read <text>");
    }

    #[test]
    fn names_without_a_path_go() {
        assert_eq!(message("album art (bulk): 1200 px cover from ITunes for Some Artist / Some Album"), "album art (bulk): 1200 px cover from ITunes for <text>");
        assert_eq!(message("lookup failed for Artist / Album: timed out"), "lookup failed for <text>: timed out");
        assert_eq!(message("playing \"Some Song\" now"), "playing <text> now");
        assert_eq!(message("loaded title=Some Song artist=Some One"), "loaded title=<text>");
        assert_eq!(message("Artist: Some One"), "Artist: <text>");
        assert_eq!(message("lyric timing command failed: Traceback, Some Song"), "lyric timing command failed: <text>");
        // Known names, wherever they are.
        assert_eq!(message("user TARO on desktop-ab12 plays blue album"), "user <user> on <computer> plays <name>");
        assert_eq!(message("tarot, Okay, taro_x"), "<user>t, Okay, <user>_x", "short names only as words");
    }

    #[test]
    fn file_names_and_foreign_characters_hide_the_whole_doubtful_part() {
        for name in ["Don't Stop Me Now.mp3", "My Song (live).FLAC", "Album/01 Song", r"My Music\Song", "YOASOBI 夜に駆ける", "Song.lrc.bak", "./x/Song", "Café del Mar"] {
            for text in [format!("saving {name} failed"), format!("saving failed: {name}")] {
                let out = message(&text);
                assert!(!out.contains("Song") && !out.contains("Don") && !out.contains("YOASOBI") && !out.contains("Caf") && !out.contains("My"), "{text} -> {out}");
            }
            let out = message(&format!("saving failed: {name}"));
            assert!(out.starts_with("saving failed: <"), "{out}");
        }
        assert_eq!(message("cannot start: アクセスが拒否されました。 (os error 5)"), "cannot start: <text> (os error 5)");
    }

    #[test]
    fn urls_keep_only_known_servers() {
        assert_eq!(message("GET https://lrclib.net/api/get?track_name=Song: status code 404"), "GET https://lrclib.net/<text>: status code 404");
        assert_eq!(message("GET https://ia800.us.archive.org/x"), "GET https://ia800.us.archive.org/<text>");
        assert_eq!(message("GET http://my-nas.local:8000/Song"), "GET <url>");
        assert_eq!(message("open file:///home/x/My%20Song.mp3 now"), "open <url>");
        assert_eq!(message("GET https://evil-lrclib.net/Song"), "GET <url>");
    }

    #[test]
    fn technical_messages_are_unchanged() {
        for text in [
            "media controls attached",
            "frame clock: 60.0 cycles/s, 2 overrun, 16.7 ms per cycle (120 refreshes)",
            "desktop lyrics: 30.0 fps, frames late by 0.2 ms on average",
            "stream 1: physical format 24/32 -> 16/16 at 44100 Hz",
            "the device can't be opened: 0x88890004",
            "EQ presets unavailable: not saved",
            "resampling 44100/48000, L/R swapped, codec audio/flac",
            "saving config failed: permission denied (os error 13)",
        ] {
            assert_eq!(message(text), text);
        }
    }

    #[test]
    fn device_names_stay_without_the_user_in_them() {
        assert_eq!(
            message("audio output: スピーカー (Realtek(R) Audio) 48000 Hz 2 ch F32"),
            "audio output: スピーカー (Realtek(R) Audio) 48000 Hz 2 ch F32"
        );
        assert_eq!(message("preferred output device \"Taro's AirPods\" not found; using default \"Speakers\""), "preferred output device <user>'s AirPods not found; using default Speakers");
        assert_eq!(message(r"reading D:\Speakers\a.mp3"), "reading <path>");
        assert_eq!(message("no stream for Speakers"), "no stream for Speakers");
        // An unknown device is not told from a name.
        assert_eq!(message("device \"Other\" is gone"), "device <text> is gone");
        assert_eq!(message("\u{E000}0\u{E001} x"), " 0  x", "marks in the log are not taken for ours");
    }

    #[test]
    fn only_the_device_name_itself_stays() {
        let r = Redactor::new(&KnownNames { devices: names(&["Headphones", "default"]), ..Default::default() });
        let message = |m: &str| r.log(&format!("2026-12-22T10:00:00.1Z  WARN lrc_player::x: {m}")).split_once("x: ").unwrap().1.trim_end().to_string();
        assert_eq!(message("album art: 1200 px cover from ITunes for Headphones / Secret Album"), "album art: 1200 px cover from ITunes for Headphones <text>");
        assert_eq!(message("album art lookup failed for default Song / Secret"), "album art lookup failed for default <text>");
        assert_eq!(message("title=Headphones Song"), "title=Headphones <text>");
        assert_eq!(message("opening failed for Headphones: timed out"), "opening failed for Headphones: timed out");
        assert_eq!(message("no stream for default"), "no stream for default");
        assert_eq!(message("lookup failed for defaults"), "lookup failed for <text>", "a part of a word is no device");
    }

    #[test]
    fn text_quoted_by_a_panic_goes() {
        // The real messages of the installed standard library. Newer ones no longer quote the text.
        fn panic_text(f: impl FnOnce() + std::panic::UnwindSafe) -> String {
            let payload = std::panic::catch_unwind(f).unwrap_err();
            payload.downcast_ref::<String>().cloned().unwrap_or_else(|| payload.downcast_ref::<&str>().unwrap().to_string())
        }
        let long = format!("{}é", "Never gonna give you up ".repeat(20));
        let inside = long.len() - 1;
        let ascii = "Never gonna give you up".to_string();
        let quoted = "Never `gonna` give \"you\" up".to_string();
        let lines = "Never gonna\ngive you up".to_string();
        let real = [
            panic_text(move || _ = std::hint::black_box(&ascii[40..]).len()),
            panic_text(move || _ = std::hint::black_box(&long[inside..]).len()),
            panic_text(move || _ = std::hint::black_box(&quoted[40..]).len()),
            panic_text(move || _ = std::hint::black_box(&lines[40..]).len()),
        ];
        // Those of older ones, which do.
        let quoting = [
            "start byte index 40 is out of bounds of `Never gonna give you up`".to_string(),
            format!("start byte index 481 is not a char boundary; it is inside 'é' (bytes 480..482) of `{}`[...]", "Never gonna give you up ".repeat(10)),
            "start byte index 40 is out of bounds of `Never `gonna` give \"you\" up`".to_string(),
            "start byte index 40 is out of bounds of `Never gonna\ngive you up`".to_string(),
            "byte index 40 is out of bounds of `Never gonna".to_string(),
        ];
        for m in real.into_iter().chain(quoting) {
            let out = redactor().log(&format!("panic in thread 'main' at b.rs:1: {m}"));
            assert!(out.starts_with("panic in thread 'main' at b.rs:1: "), "{out}");
            assert!(out.contains("<text>") || !m.contains("Never"), "{m} -> {out}");
            assert!(!["Never", "gonna", "give", "you", "up"].iter().any(|w| out.contains(w)), "{m} -> {out}");
        }
        for m in ["called `Option::unwrap()` on a `None` value", "assertion `left == right` failed"] {
            assert_eq!(message(m), m);
        }
        assert_eq!(message("called `Result::unwrap()` on an `Err` value: `My Song`"), "called `Result::unwrap()` on an `Err` value: <text>");
    }

    #[test]
    fn detailed_messages_of_libraries_are_dropped() {
        let log = "2026-12-22T10:00:00.1Z DEBUG zbus::connection: metadata Some Song\n\
                   2026-12-22T10:00:00.12345Z  INFO symphonia_metadata::id3v2: unsupported frame SYLT\n\
                   2026-12-22T10:00:00.12345Z ERROR winit::x11: lost the display\n";
        let out = redactor().log(log);
        assert!(!out.contains("Some Song") && !out.contains("SYLT"));
        assert!(out.contains("DEBUG zbus::connection: <message of a library>"));
        assert!(out.contains("ERROR winit::x11: lost the display"));
    }

    #[test]
    fn a_panic_keeps_its_backtrace_and_loses_the_rest() {
        let record = "==== unix time 1766000000, version 0.1.0 ====\n\
            panic in thread 'track-info' at /home/taro/.cargo/registry/src/x-1.0/src/lib.rs:12:5: bad file /m/My Song.mp3\n\
            second line with My Song\n\
            third line: My Song\n\
            \x20  0: std::backtrace::Backtrace::force_capture\n\
            \x20            at /rustc/abc/library/std/src/backtrace.rs:312:9\n\
            \x20  1: <core::pin::Pin<P> as core::future::Future>::poll::{{closure}}\n\
            \x20            at C:\\Users\\Taro Yamada\\dev\\crates\\a\\src\\engine_thread.rs:10\n\
            \x20  2: __libc_start_main\n\
            \x20            at /home/taro/My Song\n\
            \x20  9: Song\n\
            \x20  3: My Song\n\
            \n\
            ==== unix time 1766000001, version 0.1.0 ====\n\
            panic in thread '<unnamed>' at crates/a/src/x.rs:7: index out of bounds\n";
        let expected = "==== unix time 1766000000, version 0.1.0 ====\n\
            panic in thread 'track-info' at lib.rs:12:5: bad file <path>\n\
            <text>\n\
            \x20  0: std::backtrace::Backtrace::force_capture\n\
            \x20            at backtrace.rs:312:9\n\
            \x20  1: <core::pin::Pin<P> as core::future::Future>::poll::{{closure}}\n\
            \x20            at engine_thread.rs:10\n\
            \x20  2: __libc_start_main\n\
            \x20            at <path>\n\
            <text>\n\
            \n\
            ==== unix time 1766000001, version 0.1.0 ====\n\
            panic in thread '<unnamed>' at x.rs:7: index out of bounds\n";
        assert_eq!(redactor().log(record), expected);
        // The same record in the log file.
        let logged = redactor().log("2026-12-22T10:00:00.123456Z ERROR lrc_player_gui::logging: panic in thread 'main' at a/b.rs:1: x\n   0: a::b\nMy Song");
        assert_eq!(logged, "2026-12-22T10:00:00.123456Z ERROR lrc_player_gui::logging: panic in thread 'main' at b.rs:1: x\n   0: a::b\n<text>\n");
    }

    #[test]
    fn lines_that_are_no_log_lines_are_hidden() {
        for line in ["My Song", "   0: My Song", "0: Song", "at /home/x/lib.rs:1", "==== unix time My Song ====", "2026-12-22 My Song", "2026-12-22T10:00:00.1Z Song: x", "[00:01.00]lyrics"] {
            assert_eq!(redactor().log(line), "<text>\n", "{line}");
        }
    }

    #[test]
    fn values_keep_their_words() {
        let r = redactor();
        assert_eq!(r.value("44.1 kHz → 48 kHz (高品質), L/R 入れ替え"), "44.1 kHz → 48 kHz (高品質), L/R 入れ替え");
        assert_eq!(r.value("スピーカー (Realtek(R) Audio)"), "スピーカー (Realtek(R) Audio)");
        assert_eq!(r.value(r"python C:\Users\Hanako\align.py"), "python <path>");
        assert_eq!(r.value("プリセット: 夜の駅 / 山田 太郎"), "プリセット: <name> / <user>");
        assert_eq!(r.value("a\nb"), "a b");
    }

    #[test]
    fn nothing_known_and_odd_input_do_not_panic() {
        let r = Redactor::new(&KnownNames { users: names(&["", " ", "a"]), devices: names(&[""]), ..Default::default() });
        for text in ["", "\n\n", "'", "\"", "/", "\\", "://", "a://", "é.rs:1", "/é.rs:1 at é/é.rs:2", ".rs:", "é'é", "'é", " for ", "title=", "title: 夏", "~", "C:", "(os error )", "\u{E000}", "İ İ"] {
            let _ = r.value(text);
            let _ = r.log(text);
            let _ = r.log(&format!("2026-12-22T10:00:00.123456Z  WARN lrc_player: {text}"));
        }
        assert_eq!(r.value("a b"), "a b", "one letter is not a name");
    }
}
