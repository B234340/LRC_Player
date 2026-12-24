//! Keeps the screen saver up to date (`now_playing_file`) and sets it up in the system. Only where
//! there is one; elsewhere nothing is written.
//!
//! - Windows: it lies next to the program and reads the data folder.
//! - macOS: it is copied to the user's screen savers (`saver_install`) and can read neither the
//!   data folder nor the music for certain. It gets everything in a folder of its own
//!   (`saver::mac_feed_dir`): also the settings it needs and a copy of the cover.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::thread::JoinHandle;
use std::time::Instant;

use lrc_player_application::config::{AmbientSetting, Config, Language};
use lrc_player_application::infrastructure::lyrics::LyricsTimeline;
use lrc_player_application::infrastructure::persistence::write_atomic;
use lrc_player_domain::model::PlaybackState;

use super::GuiApp;
use crate::presentation::now_playing_file::{self as file, Lyrics, NowPlaying, REFRESH};

/// Name of the screen saver next to the program.
pub(crate) const SAVER_FILE: &str = if cfg!(target_os = "macos") { "LRCPlayer.saver" } else { "LRCPlayer.scr" };
/// Start of the name of the copied cover.
const COVER_PREFIX: &str = "cover-";
/// A position this far from the expected one was sought.
const JUMP_MS: u64 = 700;

enum Write {
    State(Option<NowPlaying>),
    Lyrics(Lyrics),
    Settings(Box<Config>),
}

/// The settings the screen saver uses.
type SaverSettings = (AmbientSetting, Language, bool, String);

/// Track, lyrics revision, offset.
type LyricsKey = (String, u64, i64);

pub(crate) struct SaverFeed {
    /// The screen saver, when there is one.
    pub(crate) saver: Option<PathBuf>,
    writer: Option<(Sender<Write>, JoinHandle<()>)>,
    sent: Option<(NowPlaying, Instant)>,
    /// The lyrics last written and their id.
    lyrics: Option<(LyricsKey, Option<u64>)>,
    /// The screen saver has a folder of its own: it needs copies of settings and cover.
    copies: bool,
    settings: Option<SaverSettings>,
}

impl SaverFeed {
    pub(crate) fn off() -> Self {
        Self { saver: None, writer: None, sent: None, lyrics: None, copies: false, settings: None }
    }

    /// For the screen saver of this user, if there is one; it is brought up to date with the one
    /// next to this program. Without it only the latter is known, to set it up.
    #[cfg(target_os = "macos")]
    pub(crate) fn start() -> Self {
        use super::saver_install;
        let bundled = std::env::current_exe().ok().and_then(|p| Some(p.parent()?.join(SAVER_FILE))).filter(|p| p.is_dir());
        let installed = saver_install::installed().filter(|p| p.is_dir());
        if let (Some(from), Some(to)) = (&bundled, &installed) {
            if let Err(err) = saver_install::update(from, to) {
                tracing::warn!("cannot update the screen saver: {err}");
            }
        }
        match (installed.is_some(), crate::presentation::saver::mac_feed_dir()) {
            (true, Some(dir)) => Self::with_copies(bundled.or(installed).unwrap_or_default(), dir),
            _ => {
                let mut feed = Self::off();
                feed.saver = bundled;
                feed
            }
        }
    }

    /// For the screen saver next to this program, if any (Windows).
    #[cfg(not(target_os = "macos"))]
    pub(crate) fn start() -> Self {
        let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_owned)) else { return Self::off() };
        let saver = dir.join(SAVER_FILE);
        if cfg!(windows) && saver.is_file() { Self::with(saver, dir.join("data")) } else { Self::off() }
    }

    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub(crate) fn with(saver: PathBuf, data: PathBuf) -> Self {
        Self::write_to(saver, data, false)
    }

    /// `dir` is only for the screen saver, which reads nothing else.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn with_copies(saver: PathBuf, dir: PathBuf) -> Self {
        Self::write_to(saver, dir, true)
    }

    fn write_to(saver: PathBuf, data: PathBuf, copies: bool) -> Self {
        // (files of a crashed run)
        file::remove(&data);
        if copies {
            remove_covers(&data, None);
        }
        let (tx, rx) = channel::<Write>();
        let writer = std::thread::Builder::new().name("saver-feed".into()).spawn(move || {
            let mut failed = false;
            let mut cover = CoverCopy::default();
            while let Ok(first) = rx.recv() {
                for mut write in std::iter::once(first).chain(rx.try_iter()) {
                    if let (true, Write::State(Some(now))) = (copies, &mut write) {
                        now.cover = cover.of(now.cover.take(), &data);
                    }
                    let done = match &write {
                        Write::State(now) => file::write(&data, now.as_ref()),
                        Write::Lyrics(lyrics) => file::write_lyrics(&data, lyrics),
                        Write::Settings(config) => {
                            serde_json::to_vec(config).map_err(Into::into).and_then(|json| write_atomic(&data.join("config.json"), &json))
                        }
                    };
                    if let (true, Write::State(now)) = (copies, &write) {
                        // (after the state that no longer names the old one)
                        remove_covers(&data, now.as_ref().and_then(|n| n.cover.as_deref()));
                        if now.is_none() {
                            cover = CoverCopy::default();
                        }
                    }
                    if let Err(err) = done {
                        if !std::mem::replace(&mut failed, true) {
                            tracing::warn!("cannot tell the screen saver what is playing: {err:#}");
                        }
                    }
                }
            }
            file::remove(&data);
            if copies {
                remove_covers(&data, None);
            }
        });
        Self { saver: Some(saver), writer: writer.ok().map(|w| (tx, w)), sent: None, lyrics: None, copies, settings: None }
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

/// The cover last copied for the screen saver: the original and the copy.
#[derive(Default)]
struct CoverCopy(Option<(PathBuf, Option<PathBuf>)>);

impl CoverCopy {
    fn of(&mut self, cover: Option<PathBuf>, dir: &Path) -> Option<PathBuf> {
        let cover = cover?;
        if self.0.as_ref().is_none_or(|(of, _)| *of != cover) {
            // A new name for every cover: the screen saver looks at the name. The extension says
            // what kind of image it is.
            let mut name = format!("{COVER_PREFIX}{}", file::unix_ms());
            if let Some(ext) = cover.extension() {
                name = format!("{name}.{}", ext.to_string_lossy());
            }
            let copy = dir.join(name);
            let copied = std::fs::create_dir_all(dir).and_then(|()| std::fs::read(&cover)).and_then(|image| std::fs::write(&copy, image));
            if let Err(err) = &copied {
                tracing::debug!("no cover for the screen saver: {err}");
            }
            self.0 = Some((cover, copied.is_ok().then_some(copy)));
        }
        self.0.as_ref().and_then(|(_, copy)| copy.clone())
    }
}

fn remove_covers(dir: &Path, keep: Option<&Path>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(COVER_PREFIX) && keep != Some(&entry.path()) {
            let _ = std::fs::remove_file(entry.path());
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
        if self.saver_feed.copies {
            let c = &self.config;
            let same = self.saver_feed.settings.as_ref().is_some_and(|(a, l, k, accent)| (*a, *l, *k) == (c.ambient, c.language, c.karaoke) && *accent == c.accent);
            if !same {
                self.saver_feed.settings = Some((c.ambient, c.language, c.karaoke, c.accent.clone()));
                // (nothing else of the settings leaves the data folder)
                let config = Config { ambient: c.ambient, language: c.language, karaoke: c.karaoke, accent: c.accent.clone(), ..Config::default() };
                self.saver_feed.send(Write::Settings(Box::new(config)));
            }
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

    /// Adds the screen saver to those of the user and opens the system's settings, where it has to
    /// be chosen.
    #[cfg(target_os = "macos")]
    pub(crate) fn set_up_saver(&mut self) {
        use super::saver_install;
        let Some(saver) = self.saver_feed.saver.clone() else { return };
        let tr = self.tr();
        let installed = saver_install::installed().ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound));
        if let Err(err) = installed.and_then(|to| saver_install::update(&saver, &to)) {
            tracing::warn!("cannot install the screen saver: {err}");
            self.toast_error(tr.f("toast.saver_install_failed", &[&err]));
            return;
        }
        if self.saver_feed.writer.is_none() {
            // (off first: ending the old one removes the files)
            self.saver_feed = SaverFeed::off();
            self.saver_feed = SaverFeed::start();
        }
        match saver_install::open_settings() {
            Ok(()) => self.toast_success(tr.t("toast.saver_installed").to_owned()),
            Err(err) => {
                tracing::warn!("cannot open the screen saver settings: {err}");
                self.toast_error(tr.t("toast.saver_failed").to_owned());
            }
        }
    }

    /// Opens Windows' own screen saver settings with ours chosen; the user confirms there.
    #[cfg(not(target_os = "macos"))]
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

#[cfg(not(any(windows, target_os = "macos")))]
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
