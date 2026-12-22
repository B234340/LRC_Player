//! M3U / M3U8 playlist files: text encoding, entries, and the paths in them.
//!
//! There is no formal standard. What is common: one location per line, `#` lines are comments
//! or extensions (`#EXTM3U`, `#EXTINF`, `#PLAYLIST`), relative locations start at the folder
//! of the playlist file, `.m3u8` is UTF-8 and `.m3u` is in the system's legacy encoding
//! (Shift_JIS here).
//!
//! Paths are handled as text, with the rules of Windows or of the other systems chosen by a
//! flag, so that both can be tested anywhere. Reading a playlist does not look at the files it
//! names; see `usecases::playlist_files` in the application crate.

use crate::infrastructure::persistence::state_saver::write_atomic;
use encoding_rs::{Encoding, SHIFT_JIS, UTF_16BE, UTF_16LE};
use std::fmt::Write;
use std::path::Path;

/// What a playlist file contains.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct M3uPlaylist {
    /// `#PLAYLIST:` name.
    pub name: Option<String>,
    /// Locations in file order, as written (see [`resolve_location`]).
    pub locations: Vec<String>,
}

/// Text of a playlist file: byte order mark, then the encoding named by `#EXTENC`, then UTF-8,
/// otherwise Shift_JIS.
pub fn decode_m3u(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    for (mark, encoding) in [([0xFF, 0xFE], UTF_16LE), ([0xFE, 0xFF], UTF_16BE)] {
        if let Some(rest) = bytes.strip_prefix(&mark) {
            return encoding.decode_without_bom_handling(rest).0.into_owned();
        }
    }
    let named = declared_encoding(bytes).map(|e| e.decode_without_bom_handling(bytes)).filter(|(_, bad)| !bad);
    if let Some((text, _)) = named {
        return text.into_owned();
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => SHIFT_JIS.decode_without_bom_handling(bytes).0.into_owned(),
    }
}

/// `#EXTENC:<name>` near the start of the file.
fn declared_encoding(bytes: &[u8]) -> Option<&'static Encoding> {
    let line = bytes.split(|&b| b == b'\n' || b == b'\r').take(10).find(|l| starts_with_ignore_case(l, b"#EXTENC:"))?;
    Encoding::for_label(&line[8..]).filter(|e| e.is_ascii_compatible())
}

fn starts_with_ignore_case(s: &[u8], prefix: &[u8]) -> bool {
    s.get(..prefix.len()).is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

pub fn parse_m3u(text: &str) -> M3uPlaylist {
    let mut playlist = M3uPlaylist::default();
    for line in text.split(['\n', '\r']) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !trimmed.starts_with('#') {
            playlist.locations.push(line.to_string());
        } else if starts_with_ignore_case(trimmed.as_bytes(), b"#PLAYLIST:") {
            let name = trimmed["#PLAYLIST:".len()..].trim();
            if playlist.name.is_none() && !name.is_empty() {
                playlist.name = Some(name.to_string());
            }
        }
    }
    playlist
}

/// What a location in a playlist stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum M3uLocation {
    /// Absolute paths to try in this order: as written, then other readings (backslashes as
    /// separators, percent-encoding). Empty when it cannot be a path on this system.
    File(Vec<String>),
    /// A network stream (`http://`, ...).
    Stream,
}

/// Resolves a location of a playlist file in the folder `dir` (absolute).
pub fn resolve_location(location: &str, dir: &str) -> M3uLocation {
    resolve_for(location, dir, cfg!(windows))
}

fn resolve_for(location: &str, dir: &str, windows: bool) -> M3uLocation {
    let mut paths: Vec<String> = Vec::new();
    let mut add = |path: &str| {
        // Windows ignores these at the end when it opens a file, so the untrimmed path would be
        // found, with an extension like "mp3 ".
        let path = if windows { path.trim_end_matches([' ', '.']) } else { path };
        if let Some(path) = join(dir, path, windows).filter(|p| !paths.contains(p)) {
            paths.push(path);
        }
    };
    let trimmed = location.trim();
    if starts_with_ignore_case(trimmed.as_bytes(), b"file:") {
        let url = &trimmed["file:".len()..];
        for path in [percent_decode(url).as_deref(), Some(url)].into_iter().flatten() {
            add(&file_url_path(path, windows));
        }
        return M3uLocation::File(paths);
    }
    if is_url(trimmed) {
        return M3uLocation::Stream;
    }
    // A file name may start or end with a space, although it is far more often an accident.
    for text in [location, trimmed] {
        for text in [Some(text.to_string()), percent_decode(text)].into_iter().flatten() {
            add(&text);
            if !windows && text.contains('\\') {
                add(&text.replace('\\', "/"));
            }
        }
    }
    M3uLocation::File(paths)
}

fn is_url(s: &str) -> bool {
    s.split_once("://").is_some_and(|(scheme, _)| {
        scheme.len() > 1
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    })
}

/// Path of a `file:` URL (without the scheme, percent-encoding undone).
fn file_url_path(url: &str, windows: bool) -> String {
    let Some(rest) = url.strip_prefix("//") else { return drive_path(url, windows) };
    let (host, path) = rest.split_at(rest.find(['/', '\\']).unwrap_or(rest.len()));
    if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
        drive_path(path, windows)
    } else if is_drive(host) {
        // `file://C:/...`, wrong but common
        drive_path(rest, windows)
    } else {
        format!("//{host}{path}")
    }
}

/// `/C:/...` and `/C|/...` as `C:/...`.
fn drive_path(path: &str, windows: bool) -> String {
    let bare = path.trim_start_matches('/');
    if windows && is_drive(bare.get(..2).unwrap_or_default()) {
        format!("{}:{}", &bare[..1], &bare[2..])
    } else {
        path.to_string()
    }
}

/// `C:` or `C|`.
fn is_drive(s: &str) -> bool {
    matches!(s.as_bytes(), [letter, b':' | b'|'] if letter.is_ascii_alphabetic())
}

/// `None` when there is nothing to decode.
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let hex = |b: Option<&u8>| b.and_then(|b| char::from(*b).to_digit(16));
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match (bytes[i], hex(bytes.get(i + 1)), hex(bytes.get(i + 2))) {
            (b'%', Some(high), Some(low)) => {
                out.push((high * 16 + low) as u8);
                i += 3;
            }
            (b, ..) => {
                out.push(b);
                i += 1;
            }
        }
    }
    if out.len() == bytes.len() {
        return None;
    }
    // Old programs encoded the bytes of the legacy encoding.
    Some(String::from_utf8(out).unwrap_or_else(|e| SHIFT_JIS.decode_without_bom_handling(e.as_bytes()).0.into_owned()))
}

/// Root (`/`, `C:` or `\\server\share`) and components of an absolute path. The Windows prefix
/// `\\?\` (`\\?\UNC\server\...`) is dropped.
fn split_absolute(path: &str, windows: bool) -> Option<(String, Vec<&str>)> {
    if !windows {
        let rest = path.strip_prefix('/')?;
        return Some(("/".to_string(), rest.split('/').filter(|c| !c.is_empty()).collect()));
    }
    let separator = ['\\', '/'];
    let (path, unc) = match path.strip_prefix(r"\\?\") {
        Some(rest) => rest.strip_prefix(r"UNC\").map_or((rest, false), |rest| (rest, true)),
        None => path.strip_prefix(r"\\").or_else(|| path.strip_prefix("//")).map_or((path, false), |rest| (rest, true)),
    };
    if unc {
        let mut parts = path.split(separator).filter(|c| !c.is_empty());
        let (server, share) = (parts.next()?, parts.next()?);
        return Some((format!(r"\\{server}\{share}"), parts.collect()));
    }
    let (drive, rest) = path.split_at_checked(2)?;
    if !drive.ends_with(':') || !is_drive(drive) || !rest.starts_with(separator) {
        return None;
    }
    Some((drive.to_string(), rest.split(separator).filter(|c| !c.is_empty()).collect()))
}

fn build_absolute(root: &str, components: &[&str], windows: bool) -> String {
    match windows {
        true => format!(r"{root}\{}", components.join(r"\")),
        false => format!("/{}", components.join("/")),
    }
}

/// `path` from the folder `dir`, without `.` and `..`.
fn join(dir: &str, path: &str, windows: bool) -> Option<String> {
    let drive_relative = || windows && path.starts_with(['\\', '/']) && split_absolute(path, true).is_none();
    let full = match split_absolute(path, windows) {
        Some(_) => path.to_string(),
        None if drive_relative() => format!("{}{path}", split_absolute(dir, true)?.0),
        // A Windows path means nothing on another system, and `C:name` nothing at all.
        None if is_drive(path.get(..2).unwrap_or_default()) => return None,
        None => format!("{dir}/{path}"),
    };
    let (root, components) = split_absolute(&full, windows)?;
    let mut out: Vec<&str> = Vec::new();
    for c in components {
        match c {
            "." => {}
            ".." => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    Some(build_absolute(&root, &out, windows))
}

/// One track of a playlist to be written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct M3uTrack {
    /// Absolute path, as kept in the app's playlists.
    pub path: String,
    pub artist: Option<String>,
    pub title: Option<String>,
    pub duration_ms: Option<u64>,
}

#[derive(Debug)]
pub enum M3uWriteError {
    /// The path has characters Shift_JIS does not have: only `.m3u8` can hold it.
    NotInShiftJis { path: String },
    /// The path contains a line break, which no playlist file can hold.
    LineBreak { path: String },
    /// Writing failed; a file that was there before is untouched.
    Io(anyhow::Error),
}

impl std::fmt::Display for M3uWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInShiftJis { path } => write!(f, "{path} cannot be written in Shift_JIS; use .m3u8"),
            Self::LineBreak { path } => write!(f, "{path:?} contains a line break"),
            Self::Io(err) => write!(f, "{err:#}"),
        }
    }
}

impl std::error::Error for M3uWriteError {}

/// Writes a playlist to `file`, replacing it atomically: Shift_JIS for `.m3u`, UTF-8 for
/// everything else. Does blocking file I/O.
pub fn write_m3u(file: &Path, name: &str, tracks: &[M3uTrack]) -> Result<(), M3uWriteError> {
    let file = std::path::absolute(file).map_err(|e| M3uWriteError::Io(e.into()))?;
    let dir = file.parent().unwrap_or(&file);
    // `..` of a folder reached through a link leads elsewhere for the file system than for the
    // text of the path, so it is only used without links. (Windows goes by the text.)
    let up = cfg!(windows) || std::fs::canonicalize(dir).is_ok_and(|real| real == dir);
    let shift_jis = file.extension().is_some_and(|e| e.eq_ignore_ascii_case("m3u"));
    let bytes = encode_m3u(name, tracks, &dir.to_string_lossy(), up, shift_jis, cfg!(windows))?;
    write_atomic(&file, &bytes).map_err(M3uWriteError::Io)
}

fn encode_m3u(name: &str, tracks: &[M3uTrack], dir: &str, up: bool, shift_jis: bool, windows: bool) -> Result<Vec<u8>, M3uWriteError> {
    let mut out = String::from("#EXTM3U\n");
    if shift_jis {
        // Some Shift_JIS texts are valid UTF-8 as well (half-width kana).
        out.push_str("#EXTENC:Shift_JIS\n");
    }
    let one_line = |s: &str| s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().trim().to_string();
    let _ = writeln!(out, "#PLAYLIST:{}", one_line(name));
    for track in tracks {
        if track.path.contains(['\n', '\r']) {
            return Err(M3uWriteError::LineBreak { path: track.path.clone() });
        }
        let location = location_for(&track.path, dir, up, windows);
        if shift_jis && !fits_shift_jis(&location) {
            return Err(M3uWriteError::NotInShiftJis { path: track.path.clone() });
        }
        let seconds = track.duration_ms.map_or(-1, |ms| (ms.saturating_add(500) / 1000) as i64);
        let text = |s: &Option<String>| s.as_deref().map(one_line).filter(|s| !s.is_empty());
        let title = text(&track.title).unwrap_or_else(|| {
            let file = track.path.rsplit(if windows { &['\\', '/'][..] } else { &['/'] }).next().unwrap_or_default();
            one_line(file.rsplit_once('.').map_or(file, |(stem, _)| stem))
        });
        let _ = match text(&track.artist) {
            Some(artist) => writeln!(out, "#EXTINF:{seconds},{artist} - {title}"),
            None => writeln!(out, "#EXTINF:{seconds},{title}"),
        };
        out.push_str(&location);
        out.push('\n');
    }
    if !shift_jis {
        return Ok(out.into_bytes());
    }
    // Paths were checked; a title may lose a character.
    let known: String = out.chars().map(|c| if fits_shift_jis(c.encode_utf8(&mut [0; 4])) { c } else { '?' }).collect();
    Ok(SHIFT_JIS.encode(&known).0.into_owned())
}

/// Whether `s` comes back unchanged. (The encoder writes `¥` as a backslash, for example.)
fn fits_shift_jis(s: &str) -> bool {
    let (bytes, _, bad) = SHIFT_JIS.encode(s);
    !bad && SHIFT_JIS.decode_without_bom_handling(&bytes).0 == s
}

/// `track` as written in a playlist in `dir`: relative when both have the same root (and `..`
/// may be used, or is not needed), else as it is.
fn location_for(track: &str, dir: &str, up: bool, windows: bool) -> String {
    let same = |a: &str, b: &str| if windows { a.to_lowercase() == b.to_lowercase() } else { a == b };
    let (Some((root, path)), Some((dir_root, dir))) = (split_absolute(track, windows), split_absolute(dir, windows)) else {
        return track.to_string();
    };
    let dots = path.iter().chain(&dir).any(|c| matches!(*c, "." | ".."));
    let common = path.iter().zip(&dir).take_while(|(a, b)| same(a, b)).count();
    if dots || !same(&root, &dir_root) || (common < dir.len() && !up) || common == path.len() {
        return track.to_string();
    }
    let separator = if windows { r"\" } else { "/" };
    let mut parts = vec![".."; dir.len() - common];
    parts.extend(&path[common..]);
    let relative = parts.join(separator);
    // A name that would be read as a comment, a URL or a drive, or lose its first space.
    let first = parts[0];
    if first.starts_with(|c: char| c == '#' || c.is_whitespace()) || first.contains(':') {
        return format!(".{separator}{relative}");
    }
    relative
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(location: &str, dir: &str, windows: bool) -> Vec<String> {
        match resolve_for(location, dir, windows) {
            M3uLocation::File(paths) => paths,
            M3uLocation::Stream => panic!("{location} is not a stream"),
        }
    }

    #[test]
    fn encodings_are_detected() {
        let text = "#EXTM3U\n#PLAYLIST:夏の曲\n夜の駅.mp3\n";
        let sjis = SHIFT_JIS.encode(text).0;
        let bom = [&[0xEF, 0xBB, 0xBF][..], text.as_bytes()].concat();
        let utf16: Vec<u8> = [0xFF, 0xFE].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect();
        for bytes in [text.as_bytes(), &sjis, &bom, &utf16] {
            assert_eq!(decode_m3u(bytes), text);
        }
        // Half-width kana in Shift_JIS that is valid UTF-8 too: the declaration decides.
        let kana = "#EXTENC:Shift_JIS\nﾂｱ.mp3\n";
        let bytes = SHIFT_JIS.encode(kana).0;
        assert!(std::str::from_utf8(&bytes).is_ok());
        assert_eq!(decode_m3u(&bytes), kana);
        // A wrong or unknown declaration is ignored.
        for wrong in ["#EXTENC: UTF-8\n夜.mp3", "#EXTENC:klingon\n夜.mp3", "#EXTENC:utf-16le\n夜.mp3"] {
            assert_eq!(decode_m3u(&SHIFT_JIS.encode(wrong).0), wrong);
        }
        let _ = decode_m3u(&[0x81, 0xFF, 0x00, b'a']);
    }

    #[test]
    fn lines_comments_and_name() {
        let text = "#EXTM3U\r\n#playlist: My list \r\n\r\n#EXTINF:123,Artist - Title\r\na.mp3\r\n  \r\n #comment\r\n b.mp3 \r\n#PLAYLIST:second";
        let expected = M3uPlaylist { name: Some("My list".into()), locations: vec!["a.mp3".into(), " b.mp3 ".into()] };
        assert_eq!(parse_m3u(text), expected);
        assert_eq!(parse_m3u(&text.replace("\r\n", "\n")), expected);
        assert_eq!(parse_m3u(&text.replace("\r\n", "\r")), expected);
        assert_eq!(parse_m3u("#PLAYLIST:\n"), M3uPlaylist::default());
        // Not at a character boundary.
        assert_eq!(parse_m3u("#PLAYLIS夏:x").name, None);
    }

    #[test]
    fn relative_and_absolute_paths_on_unix() {
        assert_eq!(files("a.mp3", "/m/lists", false), ["/m/lists/a.mp3"]);
        assert_eq!(files("./x/../../b/a.mp3", "/m/lists", false), ["/m/b/a.mp3"]);
        assert_eq!(files("../../../../a.mp3", "/m", false), ["/a.mp3"]);
        assert_eq!(files("/n/a.mp3", "/m", false), ["/n/a.mp3"]);
        assert_eq!(files(r"..\b\a.mp3", "/m/lists", false), [r"/m/lists/..\b\a.mp3", "/m/b/a.mp3"]);
        assert_eq!(files(" a.mp3 ", "/m", false), ["/m/ a.mp3 ", "/m/a.mp3"]);
        assert_eq!(files("50%20off%.mp3", "/m", false), ["/m/50%20off%.mp3", "/m/50 off%.mp3"]);
        assert_eq!(files("a.mp3", "/", false), ["/a.mp3"]);
        for foreign in [r"C:\Music\a.mp3", "c:/Music/a.mp3"] {
            assert!(files(foreign, "/m", false).is_empty());
        }
    }

    /// Windows finds `a.mp3` under these names too, but then it is no `.mp3` for the app.
    #[test]
    fn spaces_and_dots_at_the_end_go_on_windows() {
        for text in ["a.mp3 ", "a.mp3  \t", "a.mp3. .", "a.mp3%20", r"C:\m\a.mp3 ", "file:///C:/m/a.mp3%20"] {
            let files = files(text, r"C:\m", true);
            let found = files.iter().find(|f| f.trim_end_matches([' ', '.']) == r"C:\m\a.mp3");
            assert_eq!(found.map(String::as_str), Some(r"C:\m\a.mp3"), "{text:?}");
        }
        assert_eq!(files(" a.mp3 ", r"C:\m", true), [r"C:\m\ a.mp3", r"C:\m\a.mp3"], "in front it counts");
        assert_eq!(files("a.mp3 ", "/m", false), ["/m/a.mp3 ", "/m/a.mp3"]);
    }

    #[test]
    fn relative_and_absolute_paths_on_windows() {
        let dir = r"D:\Music\lists";
        for (location, path) in [
            ("a.mp3", r"D:\Music\lists\a.mp3"),
            ("../b/a.mp3", r"D:\Music\b\a.mp3"),
            (r"..\..\..\a.mp3", r"D:\a.mp3"),
            (r"E:\x\.\a.mp3", r"E:\x\a.mp3"),
            ("E:/x/a.mp3", r"E:\x\a.mp3"),
            (r"\x\a.mp3", r"D:\x\a.mp3"),
            (r"\\nas\music\x\a.mp3", r"\\nas\music\x\a.mp3"),
            ("//nas/music/../a.mp3", r"\\nas\music\a.mp3"),
            (r"\\?\E:\x\a.mp3", r"E:\x\a.mp3"),
            (r"\\?\UNC\nas\music\a.mp3", r"\\nas\music\a.mp3"),
        ] {
            assert_eq!(files(location, dir, true), [path], "{location}");
        }
        assert_eq!(files(r"\x\a.mp3", r"\\nas\music\lists", true), [r"\\nas\music\x\a.mp3"]);
        assert_eq!(files("a.mp3", r"\\?\D:\Music", true), [r"D:\Music\a.mp3"]);
        assert!(files("E:a.mp3", dir, true).is_empty());
    }

    #[test]
    fn file_urls() {
        assert_eq!(files("file:///m/a%20b/%E5%A4%9C.mp3", "/x", false)[0], "/m/a b/夜.mp3");
        assert_eq!(files("FILE://localhost/m/a.mp3", "/x", false), ["/m/a.mp3"]);
        assert_eq!(files("file:/m/100%.mp3", "/x", false), ["/m/100%.mp3"]);
        assert_eq!(files("file:///m/%96%E9.mp3", "/x", false)[0], "/m/夜.mp3", "Shift_JIS bytes");
        for url in ["file:///C:/My%20Music/a.mp3", "file:///C|/My%20Music/a.mp3", "file://C:/My%20Music/a.mp3", "file:/C:/My%20Music/a.mp3"] {
            assert_eq!(files(url, r"D:\x", true)[0], r"C:\My Music\a.mp3", "{url}");
        }
        for url in ["file://nas/music/a%20b.mp3", "file:////nas/music/a%20b.mp3"] {
            assert_eq!(files(url, r"D:\x", true)[0], r"\\nas\music\a b.mp3", "{url}");
        }
    }

    #[test]
    fn streams_are_told_from_files() {
        for url in ["http://a/b.mp3", " HTTPS://radio.example/live ", "mms://x", "rtsp://x/y"] {
            assert_eq!(resolve_for(url, "/m", false), M3uLocation::Stream, "{url}");
        }
        assert_eq!(files("AC//DC.mp3", "/m", false), ["/m/AC/DC.mp3"]);
    }

    #[test]
    fn odd_locations_do_not_panic() {
        for location in ["夏", "é", "夏:/x", "file:", "file:/", "file://", "file://夏", "file:///夏", "%", "%4", "%E5", "\\", "\\\\", "//", r"\\?\", r"\\?\UNC\", "C:", ":", "..", "/"] {
            for windows in [false, true] {
                let _ = resolve_for(location, r"C:\x", windows);
                let _ = resolve_for(location, "/x", windows);
                let _ = resolve_for(location, "", windows);
                let _ = location_for(location, location, true, windows);
            }
        }
    }

    #[test]
    fn written_locations_are_relative_where_possible() {
        let unix = |track: &str, up: bool| location_for(track, "/home/a/lists", up, false);
        assert_eq!(unix("/home/a/lists/x/a.mp3", false), "x/a.mp3");
        assert_eq!(unix("/home/a/music/a.mp3", true), "../music/a.mp3");
        assert_eq!(unix("/home/a/music/a.mp3", false), "/home/a/music/a.mp3");
        assert_eq!(unix("/home/a/lists/#1.mp3", true), "./#1.mp3");
        assert_eq!(unix("/home/a/lists/ a.mp3", true), "./ a.mp3");
        assert_eq!(unix("/home/a/lists/c:/a.mp3", true), "./c:/a.mp3");
        let windows = |track: &str| location_for(track, r"D:\Music\Lists", true, true);
        assert_eq!(windows(r"d:\music\LISTS\a.mp3"), "a.mp3");
        assert_eq!(windows(r"D:\Other\a.mp3"), r"..\..\Other\a.mp3");
        assert_eq!(windows(r"E:\a.mp3"), r"E:\a.mp3");
        assert_eq!(windows(r"\\nas\m\a.mp3"), r"\\nas\m\a.mp3");
        assert_eq!(location_for(r"\\NAS\m\b\a.mp3", r"\\nas\M\lists", true, true), r"..\b\a.mp3");
        assert_eq!(location_for(r"\\nas\other\a.mp3", r"\\nas\m\lists", true, true), r"\\nas\other\a.mp3");
    }

    #[test]
    fn what_is_written_resolves_to_the_same_paths() {
        let unix = ["/m/a.mp3", "/m/lists/#1 100%25 [x].mp3", "/m/lists/ b .mp3 ", "/n/夜の駅.flac", r"/m/a\b.mp3", "/m/lists/x:y.mp3", "/m/lists/http:/a.mp3", "/m/lists/file:a.mp3"];
        let windows = [r"D:\m\a.mp3", r"D:\m\lists\#1 100%25.mp3", r"E:\夜の駅.flac", r"\\nas\m\a.mp3"];
        for (paths, dir, is_windows) in [(&unix[..], "/m/lists", false), (&windows[..], r"D:\m\lists", true)] {
            for shift_jis in [false, true] {
                let tracks: Vec<M3uTrack> = paths.iter().map(|p| M3uTrack { path: p.to_string(), ..Default::default() }).collect();
                let bytes = encode_m3u("夏 – 2026", &tracks, dir, true, shift_jis, is_windows).unwrap();
                let read = parse_m3u(&decode_m3u(&bytes));
                assert_eq!(read.name.as_deref(), Some(if shift_jis { "夏 ? 2026" } else { "夏 – 2026" }));
                let first: Vec<String> = read.locations.iter().map(|l| files(l, dir, is_windows)[0].clone()).collect();
                assert_eq!(first, paths);
            }
        }
    }

    #[test]
    fn extended_information_is_written_on_one_line() {
        let track = |artist: Option<&str>, title: Option<&str>, ms| M3uTrack {
            path: "/m/file.name.mp3".into(),
            artist: artist.map(Into::into),
            title: title.map(Into::into),
            duration_ms: ms,
        };
        let tracks = [track(Some("A\nB"), Some("T"), Some(61_500)), track(None, Some("T"), None), track(Some(" "), None, Some(400))];
        let text = String::from_utf8(encode_m3u("x\ny", &tracks, "/m", true, false, false).unwrap()).unwrap();
        assert_eq!(
            text,
            "#EXTM3U\n#PLAYLIST:x y\n#EXTINF:62,A B - T\nfile.name.mp3\n#EXTINF:-1,T\nfile.name.mp3\n#EXTINF:0,file.name\nfile.name.mp3\n"
        );
    }

    #[test]
    fn paths_that_cannot_be_represented_are_refused() {
        let encode = |path: &str, shift_jis| encode_m3u("x", &[M3uTrack { path: path.into(), ..Default::default() }], "/m", true, shift_jis, false);
        // Not in Shift_JIS; written as another character; a different kind of tilde.
        for path in ["/m/한국어.mp3", "/m/a¥b.mp3", "/m/〜.mp3", "/m/Café.mp3"] {
            assert!(matches!(encode(path, true), Err(M3uWriteError::NotInShiftJis { path: p }) if p == path), "{path}");
            assert!(encode(path, false).is_ok());
        }
        assert!(matches!(encode("/m/a\nb.mp3", false), Err(M3uWriteError::LineBreak { .. })));
        // Only what is written counts: the folder is not.
        assert!(encode_m3u("x", &[M3uTrack { path: "/한/a.mp3".into(), ..Default::default() }], "/한", true, true, false).is_ok());
    }

    #[test]
    fn a_refused_or_failed_write_keeps_the_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("list.m3u");
        std::fs::write(&file, "old").unwrap();
        let track = M3uTrack { path: dir.path().join("한.mp3").to_string_lossy().into_owned(), ..Default::default() };
        assert!(write_m3u(&file, "x", std::slice::from_ref(&track)).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old");
        write_m3u(&file.with_extension("M3U8"), "x", &[track]).unwrap();
        assert!(std::fs::read_to_string(file.with_extension("M3U8")).unwrap().ends_with("\n한.mp3\n"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2, "no temporary files");
        std::fs::create_dir(dir.path().join("folder.m3u8")).unwrap();
        assert!(matches!(write_m3u(&dir.path().join("folder.m3u8"), "x", &[]), Err(M3uWriteError::Io(_))));
    }
}
