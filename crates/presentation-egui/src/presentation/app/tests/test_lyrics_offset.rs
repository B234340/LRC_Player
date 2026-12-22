use super::overlay_time_ms;
use lrc_player_application::infrastructure::lyrics::{save_lrc_offset, LyricsTimeline};

#[test]
fn user_offset_is_applied_exactly_once() {
    let mut timeline = LyricsTimeline::parse("[00:01.000]A\n[00:02.000]B\n");
    timeline.set_user_offset_ms(500);
    // Positive offset = lyrics earlier: at 1.6 s playback the lyric clock is 2.1 s.
    assert_eq!(overlay_time_ms(Some(&timeline), 1_600), 2_100);
    assert_eq!(timeline.line_index_at(1_600), Some(1));
}

#[test]
fn negative_offset_clamps_at_zero() {
    let mut timeline = LyricsTimeline::parse("[00:01.000]A\n");
    timeline.set_user_offset_ms(-2_000);
    assert_eq!(overlay_time_ms(Some(&timeline), 500), 0);
    assert_eq!(overlay_time_ms(None, 500), 500);
}

#[test]
fn file_offset_tag_and_user_offset_add_once() {
    let mut timeline = LyricsTimeline::parse("[offset:+200]\n[00:01.000]A\n");
    timeline.set_user_offset_ms(100);
    assert_eq!(overlay_time_ms(Some(&timeline), 1_000), 1_300);
}

#[test]
fn saving_offset_keeps_display_identical_after_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("song.lrc");
    std::fs::write(&path, "[offset:+200]\n[00:01.000]A\n[00:03.000]B\n").unwrap();

    let mut before = LyricsTimeline::from_lrc(&path).unwrap();
    before.set_user_offset_ms(-700);
    let probes = [0u64, 900, 1_500, 2_400, 3_600];
    let expected: Vec<_> = probes.iter().map(|&p| before.line_index_at(p)).collect();

    let saved = save_lrc_offset(&path, -700).unwrap();
    assert!(saved.backup_path.is_some());

    // After saving, the user offset is reset to 0 and the file carries the shift.
    let after = LyricsTimeline::from_lrc(&path).unwrap();
    assert_eq!(after.user_offset_ms(), 0);
    assert_eq!(after.file_offset_ms(), 0);
    let actual: Vec<_> = probes.iter().map(|&p| after.line_index_at(p)).collect();
    assert_eq!(actual, expected);
}

#[test]
fn changing_track_drops_the_previous_tracks_lyrics_until_the_new_ones_arrive() {
    use crate::presentation::app::tests::test_app;
    use lrc_player_application::infrastructure::lyrics::Lyrics;
    let dir = tempfile::tempdir().unwrap();
    let ctx = eframe::egui::Context::default();
    let mut app = test_app(&ctx, dir.path(), false);
    let (a, b) = (dir.path().join("a.flac"), dir.path().join("b.flac"));
    let lrc = dir.path().join("a.lrc");
    std::fs::write(&lrc, "[00:01.00]one\n[00:02.00]two\n").unwrap();

    app.on_track_changed(None, a.to_string_lossy().into_owned());
    app.lyrics_discovered_for = app.play_path.clone();
    app.set_lyrics_candidates(Lyrics::rank_candidates([lrc.clone()]));
    assert!(app.selected_lyrics_index.is_some() && app.loaded_timeline.is_some());
    let revision = app.lyrics_revision;

    // Skip to b: a's lyrics must not remain selectable for b (align / save offset use them).
    app.on_track_changed(None, b.to_string_lossy().into_owned());
    assert!(app.lyrics_candidates.is_empty());
    assert_eq!(app.selected_lyrics_index, None);
    assert!(app.loaded_timeline.is_none());
    assert_ne!(app.lyrics_discovered_for, app.play_path, "lookup for b not finished yet");
    assert!(app.lyrics_revision > revision);

    // Re-announcing the same track keeps what the worker found for it.
    app.lyrics_discovered_for = app.play_path.clone();
    app.set_lyrics_candidates(Lyrics::rank_candidates([lrc]));
    app.on_track_changed(None, b.to_string_lossy().into_owned());
    assert!(app.selected_lyrics_index.is_some(), "same track: nothing is reset");
}

/// Lyrics from the tags: saving the offset writes a new `.lrc` next to the track and loads
/// it; the audio file is never written to.
#[test]
fn embedded_lyrics_are_saved_as_a_new_lrc_without_touching_the_audio() {
    use crate::presentation::app::tests::test_app;
    use eframe::egui;
    use lrc_player_application::infrastructure::lyrics::Lyrics;

    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let mut app = test_app(&ctx, dir.path(), false);
    let audio = dir.path().join("song.flac");
    std::fs::write(&audio, b"audio bytes").unwrap();
    app.play_path = audio.to_string_lossy().into_owned();
    let embedded = Lyrics::embedded_candidate(&audio, "[00:01.00]A\n[00:03.00]B\n").expect("timed lyrics");
    assert!(Lyrics::embedded_candidate(&audio, "plain\nwords\n").is_none(), "untimed lyrics are not a candidate");
    app.set_lyrics_candidates(vec![embedded]);
    assert!(app.selected_lyrics_embedded());

    app.set_lyrics_offset(500);
    app.save_lyrics_offset_to_selected_file();

    assert_eq!(std::fs::read(&audio).unwrap(), b"audio bytes", "the audio file is unchanged");
    let lrc = dir.path().join("song.lrc");
    assert_eq!(std::fs::read_to_string(&lrc).unwrap(), "[00:00.50]A\n[00:02.50]B\n", "offset baked in");
    assert!(!app.selected_lyrics_embedded(), "the new file is loaded");
    assert_eq!(app.lyrics_offset_ms, 0);
    assert_eq!(app.lyrics_candidates[0].path, lrc);

    // An existing .lrc is never replaced.
    let embedded = Lyrics::embedded_candidate(&audio, "[00:05.00]C\n").unwrap();
    app.set_lyrics_candidates(vec![embedded]);
    let _ = app.export_embedded_lyrics();
    assert_eq!(std::fs::read_to_string(&lrc).unwrap(), "[00:00.50]A\n[00:02.50]B\n");
}

/// The tooltips of − / ＋ and of the number say what the press does to the lyrics.
#[test]
fn offset_tooltips_say_what_the_buttons_do() {
    use crate::presentation::app::tests::test_app;
    use crate::presentation::ui::views::lyrics_view::{offset_step_tip, offset_text};
    use crate::presentation::ui::{Tr, UiAction};
    let dir = tempfile::tempdir().unwrap();
    let ctx = eframe::egui::Context::default();
    let mut app = test_app(&ctx, dir.path(), false);
    let lrc = dir.path().join("song.lrc");
    std::fs::write(&lrc, "[00:01.00]one\n[00:02.00]two\n[00:03.00]three\n").unwrap();
    app.play_path = dir.path().join("song.flac").to_string_lossy().into_owned();
    app.set_lyrics_candidates(lrc_player_application::infrastructure::lyrics::Lyrics::rank_candidates([lrc]));
    let line_at_2s = |app: &crate::presentation::app::GuiApp| app.loaded_timeline.as_ref().unwrap().line_index_at(2_000).unwrap();
    assert_eq!(line_at_2s(&app), 1);
    for step in [1_000, -100] {
        app.dispatch(&ctx, UiAction::LyricOffsetReset);
        app.dispatch(&ctx, UiAction::LyricOffsetDelta(step));
        let earlier = line_at_2s(&app) > 1;
        assert_ne!(earlier, line_at_2s(&app) < 1, "the press moves the lyrics");
        let (ja, en) = if earlier { ("早", "earlier") } else { ("遅", "later") };
        for (tr, word) in [(Tr::JA, ja), (Tr::EN, en)] {
            for text in [offset_step_tip(step, tr).to_owned(), offset_text(app.lyrics_offset_ms, tr)] {
                assert!(text.contains(word), "{step}: {text}");
            }
        }
    }
    assert_eq!(offset_text(300, Tr::JA), "歌詞を 0.30 秒早く表示しています");
    assert_eq!(offset_text(-1_250, Tr::EN), "Lyrics are shown 1.25 s later");
}
