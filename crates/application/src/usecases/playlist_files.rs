//! Importing and exporting playlists as M3U / M3U8 files.
//!
//! Everything here reads or writes files, and the tracks may be on a network drive that is
//! slow or gone: call it from a worker thread.
//!
//! An imported playlist holds what the app's own playlists hold: paths as text, each at most
//! once, of files the app can play, whether or not they are in the library.

use crate::infrastructure::persistence::m3u::{decode_m3u, parse_m3u, resolve_location, M3uLocation};
use crate::infrastructure::scan::file_scanner::FileScanner;
use crate::usecases::eq_presets::{numbered_name, truncated};
use anyhow::{bail, Context, Result};
use icu_normalizer::ComposingNormalizer;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub use crate::infrastructure::persistence::m3u::{write_m3u as export_playlist, M3uTrack, M3uWriteError};

/// Largest playlist file read (some 100,000 tracks).
const MAX_PLAYLIST_BYTES: u64 = 32 * 1024 * 1024;
/// Longest name taken over from a playlist file.
const NAME_MAX_CHARS: usize = 100;

/// Result of [`import_playlist`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaylistImport {
    /// Name from `#PLAYLIST`, else the file name; may be taken (see [`free_playlist_name`]).
    pub name: String,
    /// Paths in the order of the file.
    pub tracks: Vec<String>,
    /// Entries whose file does not exist or cannot be reached, as written in the file.
    pub missing: Vec<String>,
    /// Network streams, which were skipped.
    pub streams: usize,
    /// Existing files the app cannot play, which were skipped.
    pub unsupported: usize,
    /// Repeated entries, which were dropped: a playlist holds each track once.
    pub duplicates: usize,
}

/// Reads the playlist at `file` and looks its tracks up on disk. Files that are in `library`
/// (paths) get the path they have there, also when the playlist spells it differently and the
/// file system does not care (upper and lower case, composed and decomposed characters, a
/// link). `Ok(None)` = `cancel` was set.
pub fn import_playlist(file: &Path, library: &[String], cancel: &AtomicBool) -> Result<Option<PlaylistImport>> {
    let file = std::path::absolute(file).with_context(|| format!("reading {}", file.display()))?;
    let mut bytes = Vec::new();
    std::fs::File::open(&file)
        .and_then(|f| f.take(MAX_PLAYLIST_BYTES + 1).read_to_end(&mut bytes))
        .with_context(|| format!("reading {}", file.display()))?;
    if bytes.len() as u64 > MAX_PLAYLIST_BYTES {
        bail!("{} is too large for a playlist", file.display());
    }
    let playlist = parse_m3u(&decode_m3u(&bytes));
    let dir = file.parent().unwrap_or(&file).to_string_lossy();
    let stem = file.file_stem().unwrap_or_default().to_string_lossy();
    let mut import = PlaylistImport {
        name: [playlist.name.as_deref().unwrap_or_default(), &stem].into_iter().map(clean_name).find(|n| !n.is_empty()).unwrap_or_default(),
        ..Default::default()
    };

    let scanner = FileScanner::new();
    let mut disk = Disk::default();
    let mut known = KnownPaths::new(library);
    let mut added: HashSet<String> = HashSet::new();
    for location in playlist.locations {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let paths = match resolve_location(&location, &dir) {
            M3uLocation::Stream => {
                import.streams += 1;
                continue;
            }
            M3uLocation::File(paths) => paths,
        };
        let Some(path) = paths.into_iter().find(|p| disk.is_file(p)) else {
            import.missing.push(location.trim().to_string());
            continue;
        };
        if !scanner.is_audio_file(Path::new(&path)) {
            import.unsupported += 1;
            continue;
        }
        let path = known.spelling_of(path);
        if added.insert(path.clone()) {
            import.tracks.push(path);
        } else {
            import.duplicates += 1;
        }
    }
    Ok(Some(import))
}

fn clean_name(name: &str) -> String {
    let line: String = name.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    truncated(line.trim(), NAME_MAX_CHARS)
}

/// `name` if it is not `taken`, else with a number: "Name (2)", "Name (3)", ... `fallback` is
/// used for an empty name.
pub fn free_playlist_name(name: &str, fallback: &str, taken: impl Fn(&str) -> bool) -> String {
    let name = clean_name(name);
    numbered_name(if name.is_empty() { fallback } else { &name }, NAME_MAX_CHARS, taken)
}

/// Whether files exist. Missing folders are remembered, so that a playlist full of files on a
/// drive that is gone does not wait for each of them.
#[derive(Default)]
struct Disk {
    /// Topmost folders that do not exist, and folders that do.
    missing: HashSet<PathBuf>,
    present: HashSet<PathBuf>,
}

impl Disk {
    fn is_file(&mut self, path: &str) -> bool {
        let path = Path::new(path);
        let Some(folder) = path.parent() else { return false };
        if folder.ancestors().any(|f| self.missing.contains(f)) {
            return false;
        }
        if path.is_file() {
            return true;
        }
        if !self.present.contains(folder) {
            match folder.ancestors().take_while(|f| !f.is_dir()).last() {
                Some(top) => self.missing.insert(top.to_path_buf()),
                None => self.present.insert(folder.to_path_buf()),
            };
        }
        false
    }
}

/// The library paths and the paths imported so far.
struct KnownPaths<'a> {
    library: &'a [String],
    exact: HashSet<String>,
    /// By [`folded`] path; built when the first path is not found as it is.
    by_folded: Option<HashMap<String, Vec<String>>>,
}

impl<'a> KnownPaths<'a> {
    fn new(library: &'a [String]) -> Self {
        Self { library, exact: library.iter().cloned().collect(), by_folded: None }
    }

    /// The known path of the existing file `path`, or `path`, which is then known.
    fn spelling_of(&mut self, path: String) -> String {
        if self.exact.contains(&path) {
            return path;
        }
        let library = self.library;
        let by_folded = self.by_folded.get_or_insert_with(|| {
            let mut map: HashMap<String, Vec<String>> = HashMap::new();
            for path in library {
                map.entry(folded(path)).or_default().push(path.clone());
            }
            map
        });
        let real = std::fs::canonicalize(&path).ok().map(|p| p.to_string_lossy().into_owned());
        for key in [Some(folded(&path)), real.as_deref().map(folded)].into_iter().flatten() {
            let found = by_folded.get(&key).into_iter().flatten().find(|known| same_file(known, &path));
            if let Some(known) = found {
                return known.clone();
            }
        }
        by_folded.entry(folded(&path)).or_default().push(path.clone());
        self.exact.insert(path.clone());
        path
    }
}

/// The same for paths that some file system takes as equal. Says only what is worth comparing:
/// [`same_file`] decides.
fn folded(path: &str) -> String {
    let path = match path.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None => path.strip_prefix(r"\\?\").unwrap_or(path).to_string(),
    };
    // Lower case can bring in a combining character (İ), hence in this order.
    ComposingNormalizer::new_nfc().normalize(&path.to_lowercase()).into_owned()
}

#[cfg(unix)]
fn same_file(a: &str, b: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    let id = |path: &str| std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()));
    id(a).is_some_and(|a| id(b) == Some(a))
}

#[cfg(not(unix))]
fn same_file(a: &str, b: &str) -> bool {
    std::fs::canonicalize(a).is_ok_and(|a| std::fs::canonicalize(b).is_ok_and(|b| a == b))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Music {
        _dir: tempfile::TempDir,
        /// Without links, as the library has it.
        root: PathBuf,
    }

    impl Music {
        fn new(files: &[&str]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = PathBuf::from(std::fs::canonicalize(dir.path()).unwrap().to_string_lossy().trim_start_matches(r"\\?\"));
            for file in files {
                let path = root.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, b"x").unwrap();
            }
            Self { _dir: dir, root }
        }

        fn path(&self, file: &str) -> String {
            file.split('/').fold(self.root.clone(), |p, c| p.join(c)).to_string_lossy().into_owned()
        }

        fn import(&self, playlist: &str, content: impl AsRef<[u8]>, library: &[String]) -> PlaylistImport {
            let file = PathBuf::from(self.path(playlist));
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, content).unwrap();
            import_playlist(&file, library, &AtomicBool::new(false)).unwrap().unwrap()
        }
    }

    #[test]
    fn a_mixed_playlist_is_imported_in_order_with_everything_counted() {
        let m = Music::new(&["a/one.mp3", "a/two.flac", "lists/three.ogg", "a/notes.txt", "a/50% off.mp3"]);
        let absolute = m.path("a/two.flac");
        let text = format!(
            "#EXTM3U\r\n#PLAYLIST:Summer\r\n#EXTINF:1,x\r\n{absolute}\r\n../a/one.mp3\r\n..\\a\\one.mp3\r\nthree.ogg\r\n\
             http://radio/live\r\n../a/gone.mp3\r\ngone/x.mp3\r\ngone/y.mp3\r\n../a/notes.txt\r\n../a\r\n../a/50%25%20off.mp3\r\n"
        );
        let import = m.import("lists/x.m3u", text, &[]);
        assert_eq!(
            import,
            PlaylistImport {
                name: "Summer".into(),
                tracks: ["a/two.flac", "a/one.mp3", "lists/three.ogg", "a/50% off.mp3"].map(|p| m.path(p)).to_vec(),
                missing: ["../a/gone.mp3", "gone/x.mp3", "gone/y.mp3", "../a"].map(String::from).to_vec(),
                streams: 1,
                unsupported: 1,
                duplicates: 1,
            }
        );
    }

    #[test]
    fn a_missing_drive_is_asked_once() {
        let m = Music::new(&["a.mp3"]);
        let mut disk = Disk::default();
        for file in ["gone/x/1.mp3", "gone/y/z/2.mp3", "gone/3.mp3", "4.mp3"] {
            assert!(!disk.is_file(&m.path(file)));
        }
        assert_eq!(disk.missing, HashSet::from([PathBuf::from(m.path("gone"))]));
        assert!(disk.is_file(&m.path("a.mp3")));
    }

    #[test]
    fn shift_jis_names_and_the_file_name_as_playlist_name() {
        let m = Music::new(&["夜の駅/ソース.mp3"]);
        // ソ and 表 end with the byte of a backslash in Shift_JIS.
        let text = "夜の駅/ソース.mp3\r\n夜の駅\\ソース.mp3\r\n表.mp3\r\n";
        let bytes: Vec<u8> = encode_sjis(text);
        assert!(std::str::from_utf8(&bytes).is_err());
        let import = m.import("夏.m3u", bytes, &[]);
        assert_eq!((import.name.as_str(), import.tracks, import.duplicates), ("夏", vec![m.path("夜の駅/ソース.mp3")], 1));
        assert_eq!(import.missing, ["表.mp3"]);
    }

    /// Through the exporter, which is the encoder this crate has.
    fn encode_sjis(text: &str) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x.m3u");
        let mut out = Vec::new();
        for line in text.split_inclusive("\r\n") {
            let track = M3uTrack { path: line.trim_end().replace('\\', "|"), ..Default::default() };
            export_playlist(&file, "", &[track]).unwrap();
            let bytes = std::fs::read(&file).unwrap();
            let last = bytes[..bytes.len() - 1].rsplit(|&b| b == b'\n').next().unwrap();
            out.extend(last.iter().map(|&b| if b == b'|' { b'\\' } else { b }));
            out.extend(b"\r\n");
        }
        out
    }

    #[test]
    fn export_then_import_gives_the_same_list() {
        let files = ["lists/#1.mp3", "a/夜の駅.mp3", "a/ x .flac", "a/50%25.mp3", "b/c/z.ogg", "a/b.mp3"];
        let m = Music::new(&files);
        let paths: Vec<String> = files.iter().map(|f| m.path(f)).collect();
        let tracks: Vec<M3uTrack> = paths.iter().map(|p| M3uTrack { path: p.clone(), title: Some("T".into()), ..Default::default() }).collect();
        for name in ["lists/out.m3u8", "lists/out.m3u"] {
            let file = PathBuf::from(m.path(name));
            export_playlist(&file, "お気に入り", &tracks).unwrap();
            let import = import_playlist(&file, &paths, &AtomicBool::new(false)).unwrap().unwrap();
            assert_eq!(import, PlaylistImport { name: "お気に入り".into(), tracks: paths.clone(), ..Default::default() }, "{name}");
        }
    }

    /// What a file system that ignores case (Windows, macOS) does is imitated with hard links:
    /// both spellings exist and are the same file.
    #[test]
    fn other_spellings_of_a_library_track_become_the_library_path() {
        let composed = "Caf\u{e9} \u{304C}.mp3";
        let decomposed = "CAFE\u{301} \u{304B}\u{3099}.MP3";
        let m = Music::new(&[composed, "other/x.mp3", "x/y.mp3"]);
        let library = [m.path(composed), m.path("x/y.mp3")];
        if std::fs::hard_link(m.path(composed), m.path(decomposed)).is_err() && !Path::new(&m.path(decomposed)).exists() {
            return; // no hard links here
        }
        let import = m.import("a.m3u8", format!("{decomposed}\n{composed}\nother/x.mp3\n"), &library);
        assert_eq!(import.tracks, [library[0].clone(), m.path("other/x.mp3")]);
        assert_eq!(import.duplicates, 1, "both name one track");
        // Outside the library the first spelling is kept, and still counts once.
        let import = m.import("a.m3u8", format!("{decomposed}\n{composed}\n"), &[]);
        assert_eq!((import.tracks, import.duplicates), (vec![m.path(decomposed)], 1));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn different_files_that_differ_only_in_case_stay_apart() {
        let m = Music::new(&["a.mp3", "A.mp3"]);
        let import = m.import("x.m3u8", "a.mp3\nA.mp3\nA.MP3\n", &[m.path("a.mp3")]);
        assert_eq!(import.tracks, [m.path("a.mp3"), m.path("A.mp3")]);
        assert_eq!(import.missing, ["A.MP3"], "not the same file here");
    }

    #[cfg(unix)]
    #[test]
    fn a_library_track_is_found_through_a_link() {
        let m = Music::new(&["music/a.mp3"]);
        std::os::unix::fs::symlink(m.path("music"), m.path("link")).unwrap();
        let import = m.import("x.m3u8", "link/a.mp3\n", &[m.path("music/a.mp3")]);
        assert_eq!(import.tracks, [m.path("music/a.mp3")]);
    }

    #[test]
    fn cancelled_unreadable_and_empty_playlists() {
        let m = Music::new(&["a.mp3"]);
        assert_eq!(m.import("empty.m3u8", "", &[]), PlaylistImport { name: "empty".into(), ..Default::default() });
        let file = PathBuf::from(m.path("x.m3u8"));
        assert!(import_playlist(&file, &[], &AtomicBool::new(false)).is_err());
        std::fs::write(&file, "a.mp3\n").unwrap();
        assert_eq!(import_playlist(&file, &[], &AtomicBool::new(true)).unwrap(), None);
    }

    #[test]
    fn names_are_cleaned_and_made_unique() {
        let taken = |n: &str| ["Road", "Road (2)", "favorite", "List"].iter().any(|t| t.eq_ignore_ascii_case(n));
        assert_eq!(free_playlist_name(" New\tone ", "List", taken), "New one");
        assert_eq!(free_playlist_name("road", "List", taken), "road (3)");
        assert_eq!(free_playlist_name("Favorite", "List", taken), "Favorite (2)");
        assert_eq!(free_playlist_name("  ", "List", taken), "List (2)");
        let long = free_playlist_name(&"夏".repeat(500), "List", |n| n.chars().count() == NAME_MAX_CHARS && !n.ends_with(')'));
        assert_eq!(long.chars().count(), NAME_MAX_CHARS);
        assert!(long.ends_with("夏 (2)"));
    }
}
