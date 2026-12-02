//! One running instance per data folder.
//!
//! The app keeps its configuration, playlists and library database in a `data` folder next to
//! the executable, and two processes writing the same files corrupt them (and a stale
//! "full library" scan of one removes what the other just added). The first instance takes an
//! exclusive lock on a file in that folder; the OS releases it when the process ends, however
//! it ends, so there is no stale state to clean up. Portable copies in different folders do
//! not block each other.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Name of the lock file inside the data folder.
pub const LOCK_FILE_NAME: &str = "instance.lock";

/// Holds the instance lock until dropped (or the process exits).
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
}

/// Takes the lock for the data folder `dir` (created if missing).
///
/// - `Ok(Some(lock))`: this is the only instance; keep the lock alive.
/// - `Ok(None)`: another instance is running.
/// - `Err(_)`: the folder is not usable (read-only, ...); the caller decides whether to go on
///   without the protection.
pub fn acquire(dir: &Path) -> io::Result<Option<InstanceLock>> {
    std::fs::create_dir_all(dir)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK_FILE_NAME))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(InstanceLock { _file: file })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(err)) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lrc_instance_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos()
        ));
        dir
    }

    #[test]
    fn the_second_instance_is_refused_until_the_first_ends() {
        let dir = temp_dir("a");
        let first = acquire(&dir).unwrap().expect("first instance gets the lock");
        assert!(acquire(&dir).unwrap().is_none(), "second instance is refused");
        drop(first);
        assert!(acquire(&dir).unwrap().is_some(), "lock is free again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn different_data_folders_do_not_block_each_other() {
        let (a, b) = (temp_dir("b1"), temp_dir("b2"));
        let _la = acquire(&a).unwrap().unwrap();
        assert!(acquire(&b).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn an_unusable_folder_is_an_error_not_a_refusal() {
        let dir = temp_dir("c");
        std::fs::create_dir_all(&dir).unwrap();
        let blocker = dir.join("file");
        std::fs::write(&blocker, b"x").unwrap();
        // A path below a regular file cannot be created.
        assert!(acquire(&blocker.join("data")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
