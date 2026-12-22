//! What the player writes for the screen saver.

use std::path::Path;
use std::time::{Duration, Instant};

use lrc_player_application::infrastructure::lyrics::LyricsTimeline;
use lrc_player_domain::model::PlaybackState;

use super::super::saver_feed::{SaverFeed, SAVER_FILE};
use super::shell_input::T;
use crate::presentation::now_playing_file::{read, read_lyrics, NowPlaying};

/// Waits for the writing thread.
fn wait(dir: &Path, what: &str, done: impl Fn(Option<&NowPlaying>) -> bool) -> Option<NowPlaying> {
    let start = Instant::now();
    loop {
        let now = read(dir);
        if done(now.as_ref()) {
            return now;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{what}: {now:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn the_screen_saver_hears_about_track_lyrics_and_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let mut t = T::new();
    let app = &mut t.app;
    app.saver_feed = SaverFeed::with(data.join(SAVER_FILE), data.to_owned());
    app.sync_saver_feed();

    app.play_path = "/music/a.flac".into();
    app.play_artist = Some("歌手".into());
    app.play_position_ms = 5_000;
    app.playback_state = PlaybackState::Playing;
    app.sync_saver_feed();
    let now = wait(data, "track", |n| n.is_some()).unwrap();
    assert_eq!((now.artist.as_str(), now.position_ms, now.playing, now.lyrics), ("歌手", 5_000, true, None));

    let timeline = LyricsTimeline::parse("[00:01.00]灯りが揺れる\n");
    app.loaded_timeline = Some(timeline.clone());
    app.lyrics_revision += 1;
    app.sync_saver_feed();
    let first = wait(data, "lyrics", |n| n.is_some_and(|n| n.lyrics.is_some())).unwrap().lyrics.unwrap();
    assert_eq!(read_lyrics(data, first), Some(timeline), "there before the track names them");

    // Shifting the lyrics changes what the screen saver has to show.
    app.loaded_timeline.as_mut().unwrap().set_user_offset_ms(300);
    app.sync_saver_feed();
    let shifted = wait(data, "offset", |n| n.is_some_and(|n| n.lyrics.is_some_and(|id| id != first))).unwrap().lyrics.unwrap();
    assert_eq!(read_lyrics(data, shifted).unwrap().total_offset_ms(), app.loaded_timeline.as_ref().unwrap().total_offset_ms());

    app.playback_state = PlaybackState::Paused;
    app.sync_saver_feed();
    wait(data, "pause", |n| n.is_some_and(|n| !n.playing));

    app.play_path.clear();
    app.sync_saver_feed();
    wait(data, "nothing playing", |n| n.is_none());

    app.play_path = "/music/b.flac".into();
    app.sync_saver_feed();
    wait(data, "next track", |n| n.is_some());
    assert_eq!(read(data).unwrap().track_no, 1, "the other side");
    app.saver_feed = SaverFeed::off();
    assert_eq!(std::fs::read_dir(data).unwrap().count(), 0, "nothing is left at the end");
}
