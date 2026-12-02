use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::fs;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

pub struct JsonStore {
    path: PathBuf,
}

impl JsonStore {
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        Ok(JsonStore { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load<T>(&self) -> Result<T>
    where
        T: DeserializeOwned,
    {
        if !self.path.exists() {
            anyhow::bail!("file does not exist: {}", self.path.display());
        }
        let contents = fs::read_to_string(&self.path)
            .with_context(|| format!("reading json file {}", self.path.display()))?;
        match serde_json::from_str(&contents) {
            Ok(value) => Ok(value),
            Err(err) => {
                // Keep the file: the caller falls back to defaults and the next save would
                // otherwise replace it.
                let kept = lrc_player_shared::recovery::quarantine(&self.path, &err.to_string());
                Err(anyhow::Error::new(err).context(match kept {
                    Some(kept) => format!(
                        "parsing json file {} (kept as {})",
                        self.path.display(),
                        kept.display()
                    ),
                    None => format!("parsing json file {}", self.path.display()),
                }))
            }
        }
    }

    pub fn save<T>(&self, value: &T) -> Result<()>
    where
        T: Serialize + ?Sized,
    {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating parent directory {}", parent.display()))?;
        }

        let tmp_path = self.path.with_extension("tmp");
        let mut tmp_file = File::create(&tmp_path)
            .with_context(|| format!("creating temp json file {}", tmp_path.display()))?;
        let contents = serde_json::to_string_pretty(value)
            .with_context(|| format!("serializing json for {}", self.path.display()))?;
        tmp_file.write_all(contents.as_bytes())?;
        tmp_file.sync_all()?;
        fs::rename(&tmp_path, &self.path).with_context(|| {
            format!("renaming {} to {}", tmp_path.display(), self.path.display())
        })?;
        Ok(())
    }
}



#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unreadable_file_is_kept_aside_and_a_later_save_does_not_destroy_it() {
        let dir = std::env::temp_dir().join(format!("lrc_json_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("playlists.json");
        let original = r#"[{"id": "p1", "name": "mine", "tracks": ["a.flac"], "future_field": {"x": 1}}"#; // truncated
        std::fs::write(&path, original).unwrap();

        let store = JsonStore::open(&path).unwrap();
        let err = store.load::<Vec<String>>().unwrap_err();
        assert!(format!("{err:#}").contains("kept as"), "{err:#}");
        assert!(!path.exists());

        // The app carries on with defaults and saves: the old content must survive.
        store.save(&vec!["fresh".to_string()]).unwrap();
        let kept: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read_to_string(&kept[0]).unwrap(), original);
        assert_eq!(store.load::<Vec<String>>().unwrap(), ["fresh"]);

        // A file that simply is not there is not "corrupt".
        let missing = JsonStore::open(dir.join("none.json")).unwrap();
        assert!(missing.load::<Vec<String>>().is_err());
        assert!(!dir.join("none.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
