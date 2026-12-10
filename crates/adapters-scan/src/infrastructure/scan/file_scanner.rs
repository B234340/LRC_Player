use std::fs;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Formats the playback engine can decode (symphonia: MP3, AAC/ALAC in MP4, FLAC, Vorbis in
/// Ogg, WAV, AIFF, CAF, Matroska audio). Kept in step with the app's drop list
/// (`presentation-egui` `app/drop.rs`) and its library watcher.
const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "wav", "wave", "flac", "aac", "m4a", "mp4", "alac", "ogg", "oga", "aif", "aiff", "aifc",
    "caf", "mka",
];
const LRC_EXTENSIONS: &[&str] = &["lrc", "LRC"];

#[derive(Default)]
pub struct FileScanner;

/// Excluded folders: absolute ones match as a path prefix, relative ones as a substring of
/// the path (both prepared once per walk, not per file).
struct Excludes<'a> {
    absolute: Vec<&'a Path>,
    relative: Vec<String>,
}

impl<'a> Excludes<'a> {
    fn new(excludes: &'a [PathBuf]) -> Self {
        let (absolute, relative): (Vec<&PathBuf>, Vec<&PathBuf>) = excludes.iter().partition(|e| e.is_absolute());
        Self {
            absolute: absolute.into_iter().map(PathBuf::as_path).collect(),
            relative: relative.into_iter().map(|e| e.to_string_lossy().into_owned()).collect(),
        }
    }

    fn matches(&self, path: &Path) -> bool {
        if self.absolute.iter().any(|e| path.starts_with(e)) {
            return true;
        }
        !self.relative.is_empty() && {
            let p = path.to_string_lossy();
            self.relative.iter().any(|e| p.contains(e.as_str()))
        }
    }
}

/// Result of walking one root.
#[derive(Debug, Default)]
pub struct Enumeration {
    /// Supported (audio and lyrics) files found.
    pub files: Vec<PathBuf>,
    /// Folders whose contents could not be listed, including a root that does not exist.
    pub unreadable: Vec<PathBuf>,
}

impl FileScanner {
    pub fn new() -> Self {
        Self
    }

    pub fn enumerate_paths(&self, path: &Path, excludes: &[PathBuf]) -> Vec<PathBuf> {
        self.enumerate_checked(path, excludes).files
    }

    /// Like [`Self::enumerate_paths`], but also reports the folders that could not be read
    /// (the root itself when it is missing), so their previously found files are not
    /// mistaken for deleted ones.
    pub fn enumerate_checked(&self, path: &Path, excludes: &[PathBuf]) -> Enumeration {
        let mut out = Enumeration::default();
        self.collect_paths(path, &mut out, true, excludes);
        out
    }

    pub fn is_audio_file(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| {
                AUDIO_EXTENSIONS
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(ext))
            })
            .unwrap_or(false)
    }

    pub fn is_lyrics_file(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| {
                LRC_EXTENSIONS
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(ext))
            })
            .unwrap_or(false)
    }

    pub fn generate_dummy_track_files(root: &Path, count: usize) {
        fs::create_dir_all(root).unwrap();
        let dirs = 10.min(count);
        let files_per_dir = count.div_ceil(dirs);

        for dir_index in 0..dirs {
            let dir = root.join(format!("batch_{:02}", dir_index));
            fs::create_dir_all(&dir).unwrap();

            for file_index in 0..files_per_dir {
                let global_index = dir_index * files_per_dir + file_index;
                if global_index >= count {
                    break;
                }
                let file_name = format!("track_{:06}.mp3", global_index);
                let file_path = dir.join(file_name);
                let mut file = File::create(&file_path).unwrap();
                file.write_all(b"dummy audio content\n").unwrap();
            }
        }
    }

    fn collect_paths(&self, path: &Path, out: &mut Enumeration, is_root: bool, excludes: &[PathBuf]) {
        let excludes = Excludes::new(excludes);
        if excludes.matches(path) {
            return;
        }
        // A root may itself be a symlink (e.g. ~/Music -> /data/music), so it is followed;
        // links below it are skipped so a loop can never be followed.
        match fs::metadata(path) {
            Ok(m) if m.is_file() => {
                if self.is_supported_file(path) {
                    out.files.push(path.to_path_buf());
                }
            }
            Ok(m) if m.is_dir() => self.walk_dir(path, out, &excludes),
            Ok(_) => {}
            Err(_) => {
                if is_root {
                    out.unreadable.push(path.to_path_buf());
                }
            }
        }
    }

    /// Lists `dir` recursively. Entry types come from the directory listing itself (no `stat`
    /// per file on Windows and on Linux file systems that report them), and do not follow
    /// symlinks.
    fn walk_dir(&self, dir: &Path, out: &mut Enumeration, excludes: &Excludes) {
        let read_dir = match fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(_) => {
                out.unreadable.push(dir.to_path_buf());
                return;
            }
        };
        for entry in read_dir {
            let entry = match entry {
                Ok(entry) => entry,
                // The listing broke off part-way: what was not listed is unknown.
                Err(_) => {
                    out.unreadable.push(dir.to_path_buf());
                    break;
                }
            };
            let path = entry.path();
            if excludes.matches(&path) || self.is_hidden(&path) {
                continue;
            }
            let Ok(file_type) = entry.file_type() else { continue };
            if file_type.is_dir() {
                self.walk_dir(&path, out, excludes);
            } else if file_type.is_file() && self.is_supported_file(&path) {
                out.files.push(path);
            }
        }
    }

    fn is_hidden(&self, path: &Path) -> bool {
        path.file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.starts_with('.'))
            .unwrap_or(false)
    }

    fn is_supported_file(&self, path: &Path) -> bool {
        self.is_audio_file(path) || self.is_lyrics_file(path)
    }
}



#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodable_formats_are_audio_files() {
        let scanner = FileScanner::new();
        for name in [
            "a.mp3", "a.flac", "a.wav", "a.wave", "a.m4a", "a.mp4", "a.aac", "a.ogg", "a.oga",
            "a.aif", "a.AIFF", "a.aifc", "a.caf", "a.mka",
        ] {
            assert!(scanner.is_audio_file(Path::new(name)), "{name}");
        }
        // No decoder for these (Opus, WebM), or not audio at all.
        for name in ["a.opus", "a.webm", "a.lrc", "a.jpg", "aiff"] {
            assert!(!scanner.is_audio_file(Path::new(name)), "{name}");
        }
    }
}
