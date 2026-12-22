//! Keeps the screen saver up to date (`now_playing_file`) and sets it up in Windows. Only where
//! the screen saver lies next to the program; elsewhere nothing is written.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::thread::JoinHandle;
use std::time::Instant;

use lrc_player_application::infrastructure::lyrics::LyricsTimeline;
use lrc_player_domain::model::PlaybackState;

use super::GuiApp;
use crate::presentation::now_playing_file::{self as file, Lyrics, NowPlaying, REFRESH};

/// Name of the screen saver next to the program.
pub(crate) const SAVER_FILE: &str = "LRCPlayer.scr";
/// A position this far from the expected one was sought.
const JUMP_MS: u64 = 700;

enum Write {
    State(Option<NowPlaying>),
    Lyrics(Lyrics),
}

/// Track, lyrics revision, offset.
type LyricsKey = (String, u64, i64);

pub(crate) struct SaverFeed {
    /// The screen saver, when there is one.
    pub(crate) saver: Option<PathBuf>,
    writer: Option<(Sender<Write>, JoinHandle<()>)>,
    sent: Option<(NowPlaying, Instant)>,
    /// The lyrics last written and their id.
    lyrics: Option<(LyricsKey, Option<u64>)>,
}

impl SaverFeed {
    pub(crate) fn off() -> Self {
        Self { saver: None, writer: None, sent: None, lyrics: None }
    }

    /// For the screen saver next to this program, if any (Windows).
    pub(crate) fn start() -> Self {
        let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_owned)) else { return Self::off() };
        let saver = dir.join(SAVER_FILE);
        if cfg!(windows) && saver.is_file() { Self::with(saver, dir.join("data")) } else { Self::off() }
    }

    pub(crate) fn with(saver: PathBuf, data: PathBuf) -> Self {
        // (files of a crashed run)
        file::remove(&data);
        let (tx, rx) = channel::<Write>();
        let writer = std::thread::Builder::new().name("saver-feed".into()).spawn(move || {
            let mut failed = false;
            while let Ok(first) = rx.recv() {
                for write in std::iter::once(first).chain(rx.try_iter()) {
                    let done = match &write {
                        Write::State(now) => file::write(&data, now.as_ref()),
                        Write::Lyrics(lyrics) => file::write_lyrics(&data, lyrics),
                    };
                    if let Err(err) = done {
                        if !std::mem::replace(&mut failed, true) {
                            tracing::warn!("cannot tell the screen saver what is playing: {err:#}");
                        }
                    }
                }
            }
            file::remove(&data);
        });
        Self { saver: Some(saver), writer: writer.ok().map(|w| (tx, w)), sent: None, lyrics: None }
    }

    fn send(&self, write: Write) {
        if let Some((tx, _)) = &self.writer {
            let _ = tx.send(write);
        }
    }
}

impl Drop for SaverFeed {
    fn drop(&mut self) {
        if let Some((tx, writer)) = self.writer.take() {
            drop(tx);
            let _ = writer.join();
        }
    }
}

/// Whether the screen saver has to hear about `new`, `passed` after `old` was written.
fn changed(old: &NowPlaying, new: &NowPlaying, passed: std::time::Duration) -> bool {
    let same = NowPlaying { position_ms: old.position_ms, written_ms: old.written_ms, ..new.clone() } == *old;
    !same || (new.playing && passed >= REFRESH) || old.position_at(new.written_ms).abs_diff(new.position_ms) > JUMP_MS
}

impl GuiApp {
    /// Call after each frame. Cheap while nothing changes.
    pub(crate) fn sync_saver_feed(&mut self) {
        if self.saver_feed.writer.is_none() {
            return;
        }
        if self.play_path.is_empty() {
            if self.saver_feed.sent.take().is_some() {
                self.saver_feed.send(Write::State(None));
            }
            return;
        }
        let timeline = self.loaded_timeline.as_ref().filter(|t| !t.is_empty());
        let key = (self.play_path.clone(), self.lyrics_revision, timeline.map_or(0, LyricsTimeline::total_offset_ms));
        if self.saver_feed.lyrics.as_ref().is_none_or(|(k, _)| *k != key) {
            let id = timeline.map(|t| {
                // Above every id before it, also of an earlier run.
                let last = self.saver_feed.lyrics.as_ref().and_then(|(_, id)| *id).unwrap_or(0);
                let id = file::unix_ms().max(last + 1);
                self.saver_feed.send(Write::Lyrics(Lyrics { id, timeline: t.clone() }));
                id
            });
            self.saver_feed.lyrics = Some((key, id));
        }
        let now = NowPlaying {
            track_no: self.track_no(),
            title: self.current_title(),
            artist: self.play_artist.clone().unwrap_or_default(),
            album: self.play_album.clone().unwrap_or_default(),
            cover: self.play_online_cover.clone().or_else(|| self.play_cover_path.clone()),
            duration_ms: self.play_duration_ms.unwrap_or(0),
            position_ms: self.play_position_ms,
            playing: self.playback_state == PlaybackState::Playing,
            speed: self.config.playback_speed,
            written_ms: file::unix_ms(),
            lyrics: self.saver_feed.lyrics.as_ref().and_then(|(_, id)| *id),
        };
        if self.saver_feed.sent.as_ref().is_none_or(|(old, at)| changed(old, &now, at.elapsed())) {
            self.saver_feed.send(Write::State(Some(now.clone())));
            self.saver_feed.sent = Some((now, Instant::now()));
        }
    }

    /// Opens Windows' own screen saver settings with ours chosen; the user confirms there.
    pub(crate) fn set_up_saver(&mut self) {
        let Some(saver) = self.saver_feed.saver.clone() else { return };
        if let Err(err) = open_saver_settings(&saver) {
            tracing::warn!("cannot open the screen saver settings: {err}");
            let tr = self.tr();
            self.toast_error(tr.t("toast.saver_failed").to_owned());
        }
    }
}

/// What "Install" in Explorer's menu of a `.scr` file does. The path is the rest of the command
/// line: quotes would become part of it.
#[cfg(windows)]
fn open_saver_settings(saver: &Path) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    let system = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from).join("System32");
    let mut args = std::ffi::OsString::from("desk.cpl,InstallScreenSaver ");
    args.push(saver);
    std::process::Command::new(system.join("rundll32.exe")).raw_arg(args).spawn().map(drop)
}

#[cfg(not(windows))]
fn open_saver_settings(_saver: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn writes_only_what_the_saver_cannot_know() {
        let old = NowPlaying { position_ms: 1_000, duration_ms: 90_000, playing: true, speed: 1.0, written_ms: 50_000, ..Default::default() };
        let later = |position_ms, ms: u64| NowPlaying { position_ms, written_ms: 50_000 + ms, ..old.clone() };
        let secs = Duration::from_secs;
        assert!(!changed(&old, &later(4_000, 3_000), secs(3)), "plays on as expected");
        assert!(!changed(&old, &later(4_300, 3_000), secs(3)), "small differences are left for the refresh");
        assert!(changed(&old, &later(40_000, 3_000), secs(3)), "sought");
        assert!(changed(&old, &later(11_000, 10_000), secs(10)), "sign of life");
        assert!(changed(&old, &NowPlaying { playing: false, ..later(4_000, 3_000) }, secs(3)), "paused");
        assert!(changed(&old, &NowPlaying { title: "b".into(), ..later(4_000, 3_000) }, secs(3)));
        let paused = NowPlaying { playing: false, ..old.clone() };
        assert!(!changed(&paused, &NowPlaying { written_ms: 900_000, ..paused.clone() }, secs(850)), "a pause writes nothing");
    }
}
