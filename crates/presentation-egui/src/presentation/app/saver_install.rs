//! macOS: puts the screen saver (a bundle, `apps/saver-macos`) among those of the user and opens
//! the system's settings. Which screen saver is used can only be chosen there.

use std::io;
use std::path::{Path, PathBuf};

use super::saver_feed::SAVER_FILE;
use crate::presentation::saver::mac_home;

/// Where it belongs for this user (also when it is not there yet).
pub(super) fn installed() -> Option<PathBuf> {
    Some(mac_home()?.join("Library/Screen Savers").join(SAVER_FILE))
}

/// Copies the bundle `from` to `to` unless the same one is there already.
///
/// The system may have the old one loaded: its files must not change, so the new one is written
/// beside it and takes its place as a whole.
pub(super) fn update(from: &Path, to: &Path) -> io::Result<()> {
    if from == to || same(from, to)? {
        return Ok(());
    }
    let dir = to.parent().ok_or(io::ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(dir)?;
    // (without the extension, so it is not taken for a screen saver)
    let temp = |what: &str| dir.join(format!(".LRCPlayer-{what}-{}", std::process::id()));
    let (new, old) = (temp("new"), temp("old"));
    let result = copy(from, &new).and_then(|()| {
        let replaces = to.exists();
        if replaces {
            std::fs::rename(to, &old)?;
        }
        std::fs::rename(&new, to).inspect_err(|_| {
            if replaces {
                let _ = std::fs::rename(&old, to);
            }
        })
    });
    let _ = std::fs::remove_dir_all(&new);
    let _ = std::fs::remove_dir_all(&old);
    result
}

fn copy(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let to = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy(&entry.path(), &to)?;
        } else {
            std::fs::write(&to, std::fs::read(entry.path())?)?;
            std::fs::set_permissions(&to, entry.metadata()?.permissions())?;
        }
    }
    Ok(())
}

/// Whether every file of the bundle `from` is in `to`, unchanged.
fn same(from: &Path, to: &Path) -> io::Result<bool> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let to = to.join(entry.file_name());
        let same = if entry.file_type()?.is_dir() {
            same(&entry.path(), &to)?
        } else {
            to.metadata().is_ok_and(|m| entry.metadata().is_ok_and(|e| e.len() == m.len())) && std::fs::read(entry.path())? == std::fs::read(&to)?
        };
        if !same {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Opens the settings for screen savers (part of "Wallpaper" in newer versions of macOS).
pub(super) fn open_settings() -> io::Result<()> {
    let own_page = Path::new("/System/Library/ExtensionKit/Extensions/ScreenSaver.appex").exists();
    let page = if own_page { "com.apple.ScreenSaver-Settings.extension" } else { "com.apple.Wallpaper-Settings.extension" };
    let status = std::process::Command::new("/usr/bin/open").arg(format!("x-apple.systempreferences:{page}")).status()?;
    if status.success() { Ok(()) } else { Err(io::Error::other(status.to_string())) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_and_replaces_the_whole_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("app/LRCPlayer.saver"), dir.path().join("Screen Savers/LRCPlayer.saver"));
        let program = |root: &Path| root.join("Contents/MacOS/LRCPlayerSaver");
        std::fs::create_dir_all(program(&from).parent().unwrap()).unwrap();
        std::fs::write(program(&from), "one").unwrap();
        std::fs::write(from.join("Contents/old"), "").unwrap();
        update(&from, &to).unwrap();
        assert!(same(&from, &to).unwrap());

        // Loaded by the system: the old file stays as it was.
        let mut loaded = std::fs::File::open(program(&to)).unwrap();
        std::fs::write(program(&from), "two").unwrap();
        std::fs::remove_file(from.join("Contents/old")).unwrap();
        update(&from, &to).unwrap();
        assert_eq!(std::fs::read_to_string(program(&to)).unwrap(), "two");
        assert!(!to.join("Contents/old").exists());
        assert_eq!(io::read_to_string(&mut loaded).unwrap(), "one");
        assert_eq!(std::fs::read_dir(to.parent().unwrap()).unwrap().count(), 1, "nothing else is left there");

        assert!(update(&dir.path().join("missing"), &to).is_err());
        assert_eq!(std::fs::read_to_string(program(&to)).unwrap(), "two");
    }
}
