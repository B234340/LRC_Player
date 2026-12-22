//! What the player tells the screen saver (`saver.rs`), a program of its own: two small files in
//! the data folder. `now_playing.json` has the track and the position at a point in time and is
//! rewritten when something changes and every [`REFRESH`] while playing; the lyrics have a file
//! of their own, which is written only when they change.
//!
//! The player removes both when it ends. After a crash the time in the file gives it away
//! ([`NowPlaying::is_stale`]).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lrc_player_application::infrastructure::lyrics::LyricsTimeline;
use lrc_player_application::infrastructure::persistence::write_atomic;
use serde::{Deserialize, Serialize};

/// How often the position is written while playing.
pub const REFRESH: Duration = Duration::from_secs(10);
/// A playing track not refreshed for this long: the player is gone.
const STALE: Duration = Duration::from_secs(35);

const FILE: &str = "now_playing.json";
const LYRICS_FILE: &str = "now_playing_lyrics.json";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NowPlaying {
    /// Goes up with every track.
    #[serde(default)]
    pub track_no: u64,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Image file with the cover.
    pub cover: Option<PathBuf>,
    pub duration_ms: u64,
    /// Position at [`Self::written_ms`].
    pub position_ms: u64,
    /// The position advances.
    pub playing: bool,
    /// Playback speed (1 = normal).
    pub speed: f32,
    /// Milliseconds since 1970.
    pub written_ms: u64,
    /// Which lyrics belong to the track ([`Lyrics::id`]).
    pub lyrics: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Lyrics {
    pub id: u64,
    pub timeline: LyricsTimeline,
}

pub fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl NowPlaying {
    /// The position at `now_ms`.
    pub fn position_at(&self, now_ms: u64) -> u64 {
        if !self.playing {
            return self.position_ms;
        }
        let speed = if self.speed.is_finite() { self.speed.clamp(0.1, 10.0) } else { 1.0 };
        let passed = now_ms.saturating_sub(self.written_ms) as f64 * f64::from(speed);
        let position = self.position_ms.saturating_add(passed as u64);
        if self.duration_ms > 0 { position.min(self.duration_ms) } else { position }
    }

    pub fn is_stale(&self, now_ms: u64) -> bool {
        self.playing && now_ms.abs_diff(self.written_ms) > STALE.as_millis() as u64
    }
}

/// `None`: nothing is playing (or the player is not running).
pub fn write(dir: &Path, now: Option<&NowPlaying>) -> anyhow::Result<()> {
    match now {
        Some(now) => write_atomic(&dir.join(FILE), &serde_json::to_vec(now)?),
        None => {
            remove(dir);
            Ok(())
        }
    }
}

pub fn write_lyrics(dir: &Path, lyrics: &Lyrics) -> anyhow::Result<()> {
    write_atomic(&dir.join(LYRICS_FILE), &serde_json::to_vec(lyrics)?)
}

pub fn remove(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(FILE));
    let _ = std::fs::remove_file(dir.join(LYRICS_FILE));
}

pub fn read(dir: &Path) -> Option<NowPlaying> {
    serde_json::from_slice(&std::fs::read(dir.join(FILE)).ok()?).ok()
}

/// The lyrics with this id.
pub fn read_lyrics(dir: &Path, id: u64) -> Option<LyricsTimeline> {
    let lyrics: Lyrics = serde_json::from_slice(&std::fs::read(dir.join(LYRICS_FILE)).ok()?).ok()?;
    (lyrics.id == id).then_some(lyrics.timeline)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playing() -> NowPlaying {
        NowPlaying { position_ms: 10_000, duration_ms: 60_000, playing: true, speed: 1.0, written_ms: 1_000_000, ..Default::default() }
    }

    #[test]
    fn the_position_goes_on_from_the_time_it_was_written() {
        let n = playing();
        assert_eq!(n.position_at(1_004_000), 14_000);
        assert_eq!(NowPlaying { speed: 1.5, ..n.clone() }.position_at(1_004_000), 16_000);
        assert_eq!(n.position_at(9_000_000), 60_000, "not beyond the end");
        assert_eq!(n.position_at(5), 10_000, "clock set back");
        assert_eq!(NowPlaying { playing: false, ..n }.position_at(1_004_000), 10_000);
    }

    #[test]
    fn a_crashed_player_is_noticed() {
        let n = playing();
        assert!(!n.is_stale(1_000_000 + REFRESH.as_millis() as u64 * 2));
        assert!(n.is_stale(1_000_000 + 60_000));
        assert!(!NowPlaying { playing: false, ..n }.is_stale(9_000_000), "a pause may be long");
    }

    #[test]
    fn files_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path()), None);
        let mut timeline = LyricsTimeline::parse("[offset:+200]\n[00:01.00]<00:01.00>one <00:02.00>two\n[00:05.00]plain\n");
        timeline.set_user_offset_ms(-50);
        write_lyrics(dir.path(), &Lyrics { id: 7, timeline: timeline.clone() }).unwrap();
        let now = NowPlaying { title: "曲".into(), lyrics: Some(7), ..playing() };
        write(dir.path(), Some(&now)).unwrap();
        assert_eq!(read(dir.path()), Some(now));
        assert_eq!(read_lyrics(dir.path(), 7), Some(timeline));
        assert_eq!(read_lyrics(dir.path(), 8), None, "lyrics of another track");
        write(dir.path(), None).unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
