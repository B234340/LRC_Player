//! Keeping unreadable data files instead of overwriting them.
//!
//! When `config.json`, `state.json` or `playlists.json` cannot be parsed (a hand edit, a
//! file written by a newer version, a crash that predates atomic saves), the app starts
//! with defaults, and the next save would replace the file for good: library folders,
//! playlists and settings gone. The unreadable file is renamed to `<name>.corrupt-<time>`
//! first, and the rename is recorded so the UI can tell the user.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

static QUARANTINED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Renames `path` to `<name>.corrupt-<unix time>` next to it and records the new path.
/// Returns `None` when the file cannot be moved (it then stays where it is).
pub fn quarantine(path: &Path, reason: &str) -> Option<PathBuf> {
    let name = path.file_name()?.to_string_lossy().into_owned();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut target = path.with_file_name(format!("{name}.corrupt-{stamp}"));
    // Two failures within a second must not overwrite the first copy.
    let mut n = 1;
    while target.exists() {
        target = path.with_file_name(format!("{name}.corrupt-{stamp}-{n}"));
        n += 1;
    }
    match std::fs::rename(path, &target) {
        Ok(()) => {
            tracing::warn!("{} is unreadable ({reason}); kept as {}", path.display(), target.display());
            QUARANTINED.lock().unwrap_or_else(|p| p.into_inner()).push(target.clone());
            Some(target)
        }
        Err(err) => {
            tracing::warn!("{} is unreadable ({reason}) and cannot be moved aside: {err}", path.display());
            None
        }
    }
}

/// The files moved aside since the last call (for a one-time notice in the UI).
pub fn take_quarantined() -> Vec<PathBuf> {
    std::mem::take(&mut *QUARANTINED.lock().unwrap_or_else(|p| p.into_inner()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unreadable_file_is_kept_under_a_new_name_and_reported_once() {
        let dir = std::env::temp_dir().join(format!("lrc_recovery_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("state.json");
        std::fs::write(&file, b"{ broken").unwrap();

        let kept = quarantine(&file, "test").unwrap();
        assert!(!file.exists());
        assert_eq!(std::fs::read(&kept).unwrap(), b"{ broken");
        assert!(kept.file_name().unwrap().to_string_lossy().starts_with("state.json.corrupt-"));
        assert!(take_quarantined().contains(&kept));
        assert!(!take_quarantined().contains(&kept), "reported once");

        // A second failure in the same second keeps both copies.
        std::fs::write(&file, b"{ broken again").unwrap();
        let again = quarantine(&file, "test").unwrap();
        assert_ne!(again, kept);
        assert_eq!(std::fs::read(&kept).unwrap(), b"{ broken");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_file_is_not_quarantined() {
        assert!(quarantine(Path::new("/nonexistent/dir/none.json"), "test").is_none());
    }
}
