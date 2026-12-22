//! JSON file with a `version` field that never destroys what it cannot read.
//!
//! On top of [`JsonStore`] (atomic save, unreadable file kept as `*.corrupt-*`):
//!
//! * a file written by a newer version of the app is left exactly where it is, and saving is
//!   refused, so going back to the newer version finds everything again;
//! * a file that exists but could be neither read nor moved aside also blocks saving.
//!
//! Loading never fails: the caller starts with defaults and [`VersionedLoad`] says why.

use crate::infrastructure::persistence::json_store::JsonStore;
use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::io::ErrorKind;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// What [`VersionedFile::load`] found.
#[derive(Debug, Clone, PartialEq)]
pub enum VersionedLoad<T> {
    /// No file yet.
    Missing,
    Loaded(T),
    /// Written by a newer version of the app: untouched, and saving is refused.
    Newer { version: u64 },
    /// Moved aside to `kept`. `None` = still in place (it cannot be read or moved), and
    /// saving is refused.
    Unreadable { reason: String, kept: Option<PathBuf> },
}

pub struct VersionedFile<T> {
    store: JsonStore,
    version: u32,
    /// Why saving is refused (set when loading found a file that must not be replaced).
    blocked: Mutex<Option<String>>,
    _marker: PhantomData<fn() -> T>,
}

impl<T> VersionedFile<T>
where
    T: Serialize + DeserializeOwned,
{
    /// `data/<file_name>` next to the executable; `version` is the newest one understood.
    pub fn open(file_name: &str, version: u32) -> Result<Self> {
        let exe_path = std::env::current_exe().context("unable to determine current executable path")?;
        let exe_dir = exe_path
            .parent()
            .context("current executable has no parent directory")?;
        Self::open_with_path(exe_dir.join("data").join(file_name), version)
    }

    pub fn open_with_path<P: AsRef<Path>>(path: P, version: u32) -> Result<Self> {
        Ok(VersionedFile {
            store: JsonStore::open(path)?,
            version,
            blocked: Mutex::new(None),
            _marker: PhantomData,
        })
    }

    pub fn path(&self) -> &Path {
        self.store.path()
    }

    /// Why [`VersionedFile::save`] is refused, if it is.
    pub fn save_blocked(&self) -> Option<String> {
        self.blocked.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn load(&self) -> VersionedLoad<T> {
        let found = self.read();
        *self.blocked.lock().unwrap_or_else(|p| p.into_inner()) = self.must_be_kept(&found);
        found
    }

    /// Why the file `found` must not be replaced, if so.
    fn must_be_kept(&self, found: &VersionedLoad<T>) -> Option<String> {
        match found {
            VersionedLoad::Newer { version } => Some(format!(
                "{} was written by a newer version of the app (format {version})",
                self.path().display()
            )),
            VersionedLoad::Unreadable { reason, kept: None } => {
                Some(format!("{} cannot be read or moved aside: {reason}", self.path().display()))
            }
            _ => None,
        }
    }

    fn read(&self) -> VersionedLoad<T> {
        let bytes = match std::fs::read(self.path()) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => return VersionedLoad::Missing,
            // The content may be fine (permissions, a lock): leave the file alone.
            Err(err) => return VersionedLoad::Unreadable { reason: err.to_string(), kept: None },
        };
        // The version first: a newer file may well not fit `T`, which does not make it corrupt.
        let parsed = serde_json::from_slice::<serde_json::Value>(&bytes).and_then(|value| {
            match value.get("version").and_then(|v| v.as_u64()) {
                Some(version) if version > u64::from(self.version) => Ok(VersionedLoad::Newer { version }),
                _ => serde_json::from_value(value).map(VersionedLoad::Loaded),
            }
        });
        parsed.unwrap_or_else(|err| {
            let reason = err.to_string();
            let kept = lrc_player_shared::recovery::quarantine(self.path(), &reason);
            VersionedLoad::Unreadable { reason, kept }
        })
    }

    /// Replaces the file atomically. Refused while it holds something that must be kept. The
    /// file is looked at again first, in case another instance of the app changed it. What is
    /// found then refuses this save only: `value` is complete, so once the file can be read
    /// again (another program held it) the next save may go ahead.
    pub fn save(&self, value: &T) -> Result<()> {
        if let Some(reason) = self.save_blocked().or_else(|| self.must_be_kept(&self.read())) {
            bail!("not saved: {reason}");
        }
        self.store.save(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct Doc {
        #[serde(default)]
        version: u32,
        items: Vec<String>,
    }

    fn doc(items: &[&str]) -> Doc {
        Doc { version: 1, items: items.iter().map(|s| s.to_string()).collect() }
    }

    fn open(dir: &tempfile::TempDir) -> VersionedFile<Doc> {
        VersionedFile::open_with_path(dir.path().join("sub").join("doc.json"), 1).unwrap()
    }

    fn write(file: &VersionedFile<Doc>, bytes: &[u8]) {
        std::fs::create_dir_all(file.path().parent().unwrap()).unwrap();
        std::fs::write(file.path(), bytes).unwrap();
    }

    #[test]
    fn missing_then_saved_then_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let file = open(&dir);
        assert_eq!(file.load(), VersionedLoad::Missing);
        file.save(&doc(&["a"])).unwrap();
        file.save(&doc(&["a", "b"])).unwrap();
        assert_eq!(open(&dir).load(), VersionedLoad::Loaded(doc(&["a", "b"])));
    }

    #[test]
    fn a_newer_file_is_neither_moved_nor_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let file = open(&dir);
        // Does not fit `Doc` at all.
        let text = br#"{"version": 2, "items": {"moved": "elsewhere"}}"#;
        write(&file, text);
        assert_eq!(file.load(), VersionedLoad::Newer { version: 2 });
        assert!(file.save(&doc(&["x"])).is_err());
        // Also when it was never loaded by this handle.
        assert!(open(&dir).save(&doc(&["x"])).is_err());
        assert_eq!(std::fs::read(file.path()).unwrap(), text);
        assert_eq!(std::fs::read_dir(file.path().parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn an_unreadable_file_is_kept_aside_and_saving_goes_on() {
        // Truncated, wrong shape, wrong version type, not UTF-8.
        for text in [&b"{\"version\": 1, \"items\": ["[..], b"[1, 2]", br#"{"version": "x", "items": []}"#, b"\xff\xfe"] {
            let dir = tempfile::tempdir().unwrap();
            let file = open(&dir);
            write(&file, text);
            let VersionedLoad::Unreadable { kept: Some(kept), .. } = file.load() else { panic!("not kept aside") };
            assert!(kept.to_string_lossy().contains("doc.json.corrupt-"));
            assert!(!file.path().exists());
            file.save(&doc(&["fresh"])).unwrap();
            assert_eq!(std::fs::read(&kept).unwrap(), text);
            assert_eq!(file.load(), VersionedLoad::Loaded(doc(&["fresh"])));
        }
    }

    #[test]
    fn a_file_that_is_unreadable_for_a_moment_blocks_only_that_save() {
        let dir = tempfile::tempdir().unwrap();
        let file = open(&dir);
        assert_eq!(file.load(), VersionedLoad::Missing);
        file.save(&doc(&["a"])).unwrap();
        // (a directory stands for a file another program holds: reading it fails)
        std::fs::remove_file(file.path()).unwrap();
        std::fs::create_dir(file.path()).unwrap();
        assert!(file.save(&doc(&["a", "b"])).is_err());
        assert!(file.save_blocked().is_none());
        std::fs::remove_dir(file.path()).unwrap();
        file.save(&doc(&["a", "b"])).unwrap();
        assert_eq!(open(&dir).load(), VersionedLoad::Loaded(doc(&["a", "b"])));
    }

    #[test]
    fn a_path_that_cannot_be_read_blocks_saving() {
        let dir = tempfile::tempdir().unwrap();
        let file = open(&dir);
        std::fs::create_dir_all(file.path()).unwrap();
        assert!(matches!(file.load(), VersionedLoad::Unreadable { kept: None, .. }));
        assert!(file.save_blocked().is_some());
        assert!(file.save(&doc(&[])).is_err());
        assert!(file.path().is_dir());
    }
}
