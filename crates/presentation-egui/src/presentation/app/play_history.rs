//! Play counts and "recently played": `data/play_history.json`.
//!
//! A play counts once the track has played past half its length or 4 minutes, whichever comes
//! first (30 s when the length is unknown), once per start of the track. The list keeps the
//! [`MAX_ENTRIES`] most recently played tracks. Shown as two smart lists at the top of the
//! Playlists page ([`RECENT_ID`], [`MOST_PLAYED_ID`]).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::GuiApp;

const FILE_NAME: &str = "play_history.json";
/// Tracks kept in the history (the least recently played ones are dropped).
pub(crate) const MAX_ENTRIES: usize = 5_000;
/// Rows shown in the smart lists.
pub(crate) const RECENT_LIMIT: usize = 200;
pub(crate) const MOST_PLAYED_LIMIT: usize = 100;
/// Playlist-page ids of the smart lists (user playlists use generated ids without `@`).
pub(crate) const RECENT_ID: &str = "@recent";
pub(crate) const MOST_PLAYED_ID: &str = "@most_played";

const COUNT_AFTER_MS: u64 = 240_000;
const COUNT_UNKNOWN_LENGTH_MS: u64 = 30_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PlayStat {
    pub(crate) count: u32,
    /// Unix seconds of the last counted play.
    pub(crate) last: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct PlayHistory {
    #[serde(default)]
    tracks: HashMap<String, PlayStat>,
    /// Bumped on every change (cache key of the smart-list rows).
    #[serde(skip)]
    pub(crate) revision: u64,
    /// Where to save (`None`: not persisted, e.g. tests).
    #[serde(skip)]
    path: Option<PathBuf>,
}

/// Position after which a play counts.
pub(crate) fn count_threshold_ms(duration_ms: Option<u64>) -> u64 {
    match duration_ms {
        Some(d) if d > 0 => (d / 2).min(COUNT_AFTER_MS),
        _ => COUNT_UNKNOWN_LENGTH_MS,
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// One write at a time (saves run on short-lived threads).
static SAVE_LOCK: Mutex<()> = Mutex::new(());

impl PlayHistory {
    pub(crate) fn default_path() -> Option<PathBuf> {
        Some(std::env::current_exe().ok()?.parent()?.join("data").join(FILE_NAME))
    }

    /// Loads the history (empty when missing or unreadable; an unreadable file is kept aside
    /// by the JSON store).
    pub(crate) fn load(path: Option<PathBuf>) -> Self {
        let mut history = path
            .as_ref()
            .filter(|p| p.exists())
            .and_then(|p| {
                lrc_player_application::infrastructure::persistence::JsonStore::open(p)
                    .and_then(|s| s.load::<PlayHistory>())
                    .map_err(|e| tracing::warn!("play history: {e:#}"))
                    .ok()
            })
            .unwrap_or_default();
        history.path = path;
        history
    }

    pub(crate) fn stat(&self, path: &str) -> Option<PlayStat> {
        self.tracks.get(path).copied()
    }

    /// Counts one play of `path` at `now` (unix seconds).
    pub(crate) fn record_at(&mut self, path: &str, now: u64) {
        let stat = self.tracks.entry(path.to_owned()).or_default();
        stat.count = stat.count.saturating_add(1);
        stat.last = now;
        if self.tracks.len() > MAX_ENTRIES {
            let mut lasts: Vec<u64> = self.tracks.values().map(|s| s.last).collect();
            let cut = lasts.len() - MAX_ENTRIES;
            let (_, &mut oldest_kept, _) = lasts.select_nth_unstable(cut);
            self.tracks.retain(|_, s| s.last >= oldest_kept);
            // Ties at the cut can keep a few extra; trim them by path for determinism.
            if self.tracks.len() > MAX_ENTRIES {
                let mut ties: Vec<String> =
                    self.tracks.iter().filter(|(_, s)| s.last == oldest_kept).map(|(p, _)| p.clone()).collect();
                ties.sort();
                for p in ties.into_iter().take(self.tracks.len() - MAX_ENTRIES) {
                    self.tracks.remove(&p);
                }
            }
        }
        self.revision += 1;
    }

    /// Most recently played first.
    pub(crate) fn recent(&self, limit: usize) -> Vec<String> {
        let mut v: Vec<(&String, &PlayStat)> = self.tracks.iter().collect();
        v.sort_by(|a, b| b.1.last.cmp(&a.1.last).then_with(|| a.0.cmp(b.0)));
        v.into_iter().take(limit).map(|(p, _)| p.clone()).collect()
    }

    /// Most played first (ties: the more recent first).
    pub(crate) fn most_played(&self, limit: usize) -> Vec<String> {
        let mut v: Vec<(&String, &PlayStat)> = self.tracks.iter().collect();
        v.sort_by(|a, b| {
            b.1.count.cmp(&a.1.count).then_with(|| b.1.last.cmp(&a.1.last)).then_with(|| a.0.cmp(b.0))
        });
        v.into_iter().take(limit).map(|(p, _)| p.clone()).collect()
    }

    pub(crate) fn clear(&mut self) {
        self.tracks.clear();
        self.revision += 1;
    }

    /// Writes the file on a background thread (no-op without a path).
    pub(crate) fn save(&self) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let json = match serde_json::to_value(self) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("play history: {e}");
                return;
            }
        };
        std::thread::spawn(move || {
            let _guard = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let result = lrc_player_application::infrastructure::persistence::JsonStore::open(&path)
                .and_then(|s| s.save(&json));
            if let Err(e) = result {
                tracing::warn!("saving play history: {e:#}");
            }
        });
    }
}

impl GuiApp {
    /// Per-frame: counts the playing track once it has played long enough.
    pub(crate) fn poll_play_count(&mut self) {
        if self.play_counted || self.play_path.is_empty() || !self.is_playing() {
            return;
        }
        if self.play_position_ms < count_threshold_ms(self.play_duration_ms) {
            return;
        }
        self.play_counted = true;
        let path = self.play_path.clone();
        self.play_history.record_at(&path, now_secs());
        self.play_history.save();
    }

    /// The track (re)started: its next play counts again.
    pub(crate) fn reset_play_count(&mut self) {
        self.play_counted = false;
    }

    pub(crate) fn clear_play_history(&mut self) {
        self.play_history.clear();
        self.play_history.save();
        let tr = self.tr();
        self.toast_info(tr.t("toast.history_cleared").to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plays_count_after_half_the_track_or_four_minutes() {
        assert_eq!(count_threshold_ms(Some(180_000)), 90_000);
        assert_eq!(count_threshold_ms(Some(1_200_000)), 240_000);
        assert_eq!(count_threshold_ms(None), 30_000);
        assert_eq!(count_threshold_ms(Some(0)), 30_000);
    }

    #[test]
    fn recent_and_most_played_orders() {
        let mut h = PlayHistory::default();
        h.record_at("a", 10);
        h.record_at("b", 20);
        h.record_at("a", 30);
        h.record_at("c", 40);
        assert_eq!(h.recent(10), vec!["c", "a", "b"]);
        assert_eq!(h.recent(2), vec!["c", "a"]);
        assert_eq!(h.most_played(10), vec!["a", "c", "b"]);
        assert_eq!(h.stat("a"), Some(PlayStat { count: 2, last: 30 }));
        let rev = h.revision;
        h.clear();
        assert!(h.tracks.is_empty() && h.revision > rev);
    }

    #[test]
    fn the_least_recently_played_are_dropped() {
        let mut h = PlayHistory::default();
        for i in 0..MAX_ENTRIES as u64 + 3 {
            h.record_at(&format!("t{i}"), i);
        }
        assert_eq!(h.tracks.len(), MAX_ENTRIES);
        assert!(h.stat("t0").is_none() && h.stat("t2").is_none());
        assert!(h.stat("t3").is_some());
    }

    #[test]
    fn saves_and_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let mut h = PlayHistory::load(Some(path.clone()));
        assert!(h.tracks.is_empty());
        h.record_at("/m/a.flac", 5);
        h.save();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !path.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _g = SAVE_LOCK.lock().unwrap();
        let h = PlayHistory::load(Some(path));
        assert_eq!(h.stat("/m/a.flac"), Some(PlayStat { count: 1, last: 5 }));
    }
}
