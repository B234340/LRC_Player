use super::*;
use std::fs;

const AWKWARD: &str = "\u{feff}[ti:Song]\r\n[xx:unknown: tag]\r\n[offset:+200]\r\n\r\n# a comment\r\n\
[00:10.00]First\r\n\r\n[00:12.00][00:30.00]Chorus\r\n[#:inline note]\r\n[00:14.00]<00:14.00>Ka<00:14.50>ra<00:15.123>\r\n\
no time here\r\n[00:20.00]foo[00:20.50]bar\r\nhidden [00:22.00]seen\r\n[00:24.00]\r\n// end\r\n\r\n";

fn texts(doc: &LyricDocument) -> Vec<&str> {
    doc.lines().iter().map(|l| l.text()).collect()
}

fn times(doc: &LyricDocument) -> Vec<Option<u64>> {
    doc.lines().iter().map(|l| l.time_ms()).collect()
}

/// What the normal view shows: text, start and word starts with all offsets applied.
type Shown = Vec<(String, u64, Vec<(u64, String)>)>;
fn shown(timeline: &LyricsTimeline) -> Shown {
    let t = |ms: u64| (ms as i64 - timeline.total_offset_ms()).max(0) as u64;
    timeline
        .lines()
        .iter()
        .map(|l| {
            let words = l.segments.iter().map(|s| (t(s.start_ms), l.text[s.byte_range.clone()].to_string())).collect();
            (l.text.clone(), t(l.start_ms), words)
        })
        .collect()
}

fn assert_shown_unchanged(source: &str, user_offset: i64) {
    let mut before = LyricsTimeline::parse(source);
    before.set_user_offset_ms(user_offset);
    let doc = LyricDocument::parse(source, user_offset);
    let written = doc.to_lrc_string();
    let after = LyricsTimeline::parse(&written);
    assert_eq!(after.total_offset_ms(), 0);
    assert_eq!(shown(&before), shown(&after), "{source:?} became {written:?}");
    // A second round changes nothing at all.
    assert_eq!(LyricDocument::parse(&written, 0).to_lrc_string(), written);
}

#[test]
fn an_awkward_file_keeps_everything() {
    let doc = LyricDocument::parse(AWKWARD, 300);
    assert_eq!(
        doc.to_lrc_string(),
        "[ti:Song]\r\n[xx:unknown: tag]\r\n\r\n# a comment\r\n[00:09.50]First\r\n\r\n[00:11.50]Chorus\r\n\
[#:inline note]\r\n[00:13.50]<00:13.50>Ka<00:14.00>ra<00:14.623>\r\nno time here\r\n[00:19.50]foo[00:20.00]bar\r\n\
hidden [00:21.50]seen\r\n[00:23.50]\r\n[00:29.50]Chorus\r\n// end\r\n\r\n"
    );
    assert_eq!(texts(&doc), ["First", "Chorus", "Kara", "no time here", "foobar", "seen", "", "Chorus"]);
    assert_eq!(doc.open_report().file_offset_ms, Some(200));
    assert_eq!(doc.open_report().repeated_rows, 1);
    assert_eq!(doc.save_report(), SaveReport { untimed_lines: 1, ..SaveReport::default() });
    assert!(!doc.is_dirty());
}

#[test]
fn the_normal_view_shows_the_same_after_a_round_trip() {
    for offset in [0, 300, -450] {
        assert_shown_unchanged(AWKWARD, offset);
        assert_shown_unchanged("[00:01.00]<00:01.00>a <00:01.50>b\n<00:03.00>c<00:03.20>d<00:03.40>\n", offset);
        assert_shown_unchanged("[00:20]b\n[00:10.5][00:40.123]<00:10.5>x <00:11.00>y\n[00:05.00]a<00:06.00>\n", offset);
        assert_shown_unchanged("[offset:100]\n[offset:-50]\n[offset:bad]\n[00:01.00]a\n", offset);
        assert_shown_unchanged("[00:00.10]early<00:00.20>\n[00:00.30]next\n", offset);
        assert_shown_unchanged("[ab: note [00:01.00]x\n[00:02.00][Verse: A]\n[00:03.00][la:la]\n", offset);
    }
}

#[test]
fn word_times_follow_their_line_through_moves_and_a_cleared_time() {
    let mut doc = LyricDocument::parse("[00:01.00]<00:01.00>a<00:01.50>b<00:02.00>\n", 0);
    assert!(doc.lines()[0].has_word_timing());
    assert!(doc.nudge(0, 100));
    assert_eq!(doc.to_lrc_string(), "[00:01.10]<00:01.10>a<00:01.60>b<00:02.10>\n");
    // Stopped at 0 the words keep their distances.
    doc.nudge(0, -5_000);
    assert_eq!(doc.to_lrc_string(), "[00:00.00]<00:00.00>a<00:00.50>b<00:01.00>\n");
    assert!(!doc.nudge(0, -10), "already at 0: not an edit");

    doc.set_time(0, None);
    assert_eq!(doc.to_lrc_string(), "ab\n");
    assert_eq!(doc.save_report().lost_word_timings, 1);
    assert!(!doc.nudge(0, 100), "nothing to move");
    doc.stamp(0, 10_004);
    assert_eq!(doc.to_lrc_string(), "[00:10.00]<00:10.00>a<00:10.50>b<00:11.00>\n");
}

#[test]
fn tapping_pasted_text_gives_a_timed_file() {
    let mut doc = LyricDocument::from_pasted_text("[ti:T]\r\nOne\r\n\r\n[Verse: X]\r# two\r\n");
    assert!(doc.is_dirty(), "pasted text exists nowhere else");
    assert_eq!(texts(&doc), ["One", "[Verse: X]", "# two"]);
    assert_eq!(doc.stamp(0, 1_234), Some(1));
    assert_eq!(doc.stamp(1, 2_345), Some(2));
    assert_eq!(doc.stamp(2, 3_456), None);
    let written = doc.to_lrc_string();
    assert_eq!(written, "[ti:T]\n[00:01.23]One\n\n[00:02.35][Verse: X]\n[00:03.46]# two\n");
    let timeline = LyricsTimeline::parse(&written);
    assert_eq!(timeline.lines().iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), ["One", "[Verse: X]", "# two"]);
    assert!(!LyricDocument::from_pasted_text("").is_dirty());
    // Pasted LRC keeps its times.
    assert_eq!(times(&LyricDocument::from_pasted_text("[00:01.00]a\nb")), [Some(1_000), None]);
}

#[test]
fn untimed_lines_survive_or_get_estimated_times() {
    let source = "x\n[00:10.00]a\nb\n\nc\n[00:13.00]d\ne\nf\n";
    let mut doc = LyricDocument::parse(source, 0);
    assert_eq!(doc.save_report().untimed_lines, 5);
    assert_eq!(doc.to_lrc_string(), source);
    assert_eq!(times(&LyricDocument::parse(&doc.to_lrc_string(), 0)), times(&doc));

    assert_eq!(doc.estimate_untimed(), 5);
    assert_eq!(times(&doc), [5_000, 10_000, 11_000, 12_000, 13_000, 18_000, 23_000].map(Some));
    doc.undo();
    assert_eq!(doc.to_lrc_string(), source);
    assert_eq!(LyricDocument::parse("a\nb\n", 0).estimate_untimed(), 0, "nothing to go by");
}

#[test]
fn text_that_looks_like_a_tag_is_not_read_as_one() {
    let mut doc = LyricDocument::parse("[00:05.00]a\n[00:06.00]b\n", 0);
    doc.set_text(0, "see [00:01.00] and <00:02>\nnow");
    doc.insert_line(2, "[offset:5000]");
    assert_eq!(doc.save_report().changed_brackets, 2);
    let written = doc.to_lrc_string();
    assert_eq!(written, "[00:05.00]see ［00:01.00］ and ＜00:02＞ now\n[00:06.00]b\n［offset:5000］\n");
    let again = LyricDocument::parse(&written, 0);
    assert_eq!(times(&again), [Some(5_000), Some(6_000), None]);
}

#[test]
fn lines_like_comments_stay_lines_in_a_partly_timed_file() {
    let rows = "first\n#1 fan\n// x\n[Chorus: Both]\n[:] y\nlast\n";
    let mut doc = LyricDocument::from_pasted_text(rows);
    assert_eq!((doc.to_lrc_string().as_str(), doc.save_report().changed_brackets), (rows, 0), "nothing timed: as they are");
    doc.stamp(0, 1_000);
    assert_eq!(doc.save_report().changed_brackets, 4);
    let written = doc.to_lrc_string();
    assert_eq!(written, "[00:01.00]first\n＃1 fan\n／／ x\n［Chorus: Both］\n［:］ y\nlast\n");
    let again = LyricDocument::parse(&written, 0);
    assert_eq!(times(&again), [Some(1_000), None, None, None, None, None]);
    // The line itself is unchanged, and written so once it has a time.
    doc.stamp(1, 2_000);
    assert!(doc.to_lrc_string().contains("[00:02.00]#1 fan\n"));
    // What was a comment in a timed file is still one.
    let source = "[00:01.00]a\n# note\nb\n";
    assert_eq!(LyricDocument::parse(source, 0).to_lrc_string(), source);
}

#[test]
fn editing_text_keeps_the_times_of_the_words_that_stay() {
    let line = "[00:01.00]<00:01.00>foo <00:02.00>bar <00:03.00>baz<00:04.00>\n";
    let edit = |text: &str| {
        let mut doc = LyricDocument::parse(line, 0);
        let dropped = doc.set_text(0, text);
        (doc.to_lrc_string(), dropped)
    };
    let row = |s: &str| format!("[00:01.00]{s}\n");
    // Typo, prefix, end, whole word deleted, word replaced, everything replaced.
    assert_eq!(edit("foo ber baz"), (row("<00:01.00>foo <00:02.00>ber <00:03.00>baz<00:04.00>"), 0));
    assert_eq!(edit("Xfoo bar baz"), (row("<00:01.00>Xfoo <00:02.00>bar <00:03.00>baz<00:04.00>"), 0));
    assert_eq!(edit("foo bar baz!"), (row("<00:01.00>foo <00:02.00>bar <00:03.00>baz!<00:04.00>"), 0));
    assert_eq!(edit("foo baz"), (row("<00:01.00>foo <00:03.00>baz<00:04.00>"), 1));
    assert_eq!(edit("foo 夜 baz"), (row("<00:01.00>foo <00:02.00>夜 <00:03.00>baz<00:04.00>"), 0));
    assert_eq!(edit("夜の駅"), (row("<00:01.00>夜の駅<00:04.00>"), 2));
    assert_eq!(edit(""), (row("<00:04.00>"), 3));
}

#[test]
fn removing_the_first_word_does_not_make_a_repeated_line() {
    let mut doc = LyricDocument::parse("[00:01.00]foo[00:02.00]bar\n", 0);
    doc.set_text(0, "bar");
    let written = doc.to_lrc_string();
    assert_eq!(written, "[00:01.00]<00:02.00>bar\n");
    assert_eq!(LyricsTimeline::parse(&written).len(), 1);
}

#[test]
fn text_in_front_of_the_time_cannot_swallow_an_emptied_line() {
    let mut doc = LyricDocument::parse("[ab: note [00:01.00]x\r\n", 0);
    doc.set_text(0, "");
    let written = doc.to_lrc_string();
    assert_eq!(written, "[ab: note \r\n[00:01.00]\r\n");
    assert_eq!(LyricsTimeline::parse(&written).lines()[0].start_ms, 1_000);
}

#[test]
fn any_text_edit_leaves_valid_ordered_marks() {
    let marks: Vec<WordMark> =
        [0, 0, 3, 3, 6, 9, 9].iter().map(|&at| WordMark { at, rel_ms: at as i64, bracket: false }).collect();
    let old = "aあbいc";
    assert_eq!(old.len(), 9);
    let marks: Vec<WordMark> = marks.into_iter().filter(|m| old.is_char_boundary(m.at)).collect();
    let pieces = ["", "a", "あ", "aあb", "bいc", "c", "いい", "a b"];
    for a in pieces {
        for b in pieces {
            let new = format!("{a}{b}");
            let out = remap_marks(&marks, old, &new);
            assert!(out.iter().all(|m| new.is_char_boundary(m.at)), "{new}");
            assert!(out.windows(2).all(|w| w[0].at <= w[1].at), "{new}: {out:?}");
        }
    }
}

#[test]
fn typing_is_one_undo_step_per_line_and_visit() {
    let mut doc = LyricDocument::parse("[00:01.00]a\n[00:02.00]b\n", 0);
    for text in ["ab", "abc", "abcd"] {
        doc.set_text(0, text);
    }
    doc.set_text(1, "bb");
    doc.end_typing();
    doc.set_text(1, "bbb");
    assert_eq!(doc.undo(), Some(1));
    assert_eq!(texts(&doc), ["abcd", "bb"]);
    assert_eq!(doc.undo(), Some(1));
    assert_eq!(doc.undo(), Some(0));
    assert_eq!(texts(&doc), ["a", "b"]);
    assert!(!doc.is_dirty() && !doc.can_undo());
    assert_eq!(doc.redo(), Some(0));
    assert_eq!(texts(&doc), ["abcd", "b"]);
    // After an undo or redo, typing is a new step.
    doc.set_text(0, "x");
    assert!(!doc.can_redo());
    doc.undo();
    assert_eq!(texts(&doc), ["abcd", "b"]);
    // Typed back to the start: no empty step.
    doc.undo();
    doc.set_text(0, "ax");
    doc.set_text(0, "a");
    assert!(!doc.can_undo() && !doc.is_dirty());
}

#[test]
fn every_edit_can_be_undone_and_redone() {
    let source = "[ti:x]\n[00:03.00]c\n# note\n[00:01.00]a<00:01.50>b\nplain\n// end\n";
    let mut doc = LyricDocument::parse(source, 0);
    let mut history = vec![doc.to_lrc_string()];
    type Edit = fn(&mut LyricDocument);
    let edits: [Edit; 9] = [
        |d| assert!(d.sort_by_time()),
        |d| assert!(d.nudge(0, -10)),
        |d| assert_eq!(d.stamp(1, 2_000), Some(2)),
        |d| assert!(d.set_time(1, None)),
        |d| assert_eq!(d.insert_line(99, "new"), 3),
        |d| assert!(d.delete_line(2)),
        |d| assert_eq!(d.set_text(0, "z"), 1),
        |d| assert_eq!(d.estimate_untimed(), 2),
        |d| assert!(d.delete_line(0)),
    ];
    for edit in edits {
        edit(&mut doc);
        assert_ne!(Some(&doc.to_lrc_string()), history.last());
        history.push(doc.to_lrc_string());
    }
    for expected in history.iter().rev().skip(1) {
        assert!(doc.undo().is_some());
        assert_eq!(&doc.to_lrc_string(), expected);
    }
    assert_eq!(doc.undo(), None);
    for expected in history.iter().skip(1) {
        assert!(doc.redo().is_some());
        assert_eq!(&doc.to_lrc_string(), expected);
    }
    assert_eq!(doc.redo(), None);
}

#[test]
fn deleting_lines_keeps_comments_and_tags() {
    let mut doc = LyricDocument::parse("[ti:x]\n[00:01.00]a\n# one\nlead [00:02.00]b\n# two\n[00:03.00]c\n# end\n", 0);
    doc.delete_line(1);
    assert_eq!(doc.to_lrc_string(), "[ti:x]\n[00:01.00]a\n# one\nlead \n# two\n[00:03.00]c\n# end\n");
    doc.delete_line(1);
    doc.delete_line(0);
    assert_eq!(doc.to_lrc_string(), "[ti:x]\n# one\nlead \n# two\n# end\n");
    assert!(!doc.delete_line(0));
    assert_eq!(doc.stamp(0, 5), None);
    assert_eq!(doc.insert_line(0, "new"), 0);
    assert_eq!(texts(&doc), ["new"]);
}

#[test]
fn lines_out_of_order_are_marked_and_only_sorted_on_request() {
    let mut doc = LyricDocument::parse("intro\n[00:03.00]c\n[00:01.00]a\nafter a\n[00:02.00]b\n[00:02.00]b2\n", 0);
    assert_eq!(doc.out_of_order(), [false, false, true, false, false, false]);
    assert_eq!(doc.save_report().out_of_order_lines, 1);
    assert_eq!(texts(&LyricDocument::parse(&doc.to_lrc_string(), 0)), texts(&doc));
    assert!(doc.sort_by_time());
    assert_eq!(texts(&doc), ["intro", "a", "after a", "b", "b2", "c"]);
    assert!(!doc.sort_by_time());
}

#[test]
fn a_timeline_becomes_a_document_without_estimates_or_a_doubled_offset() {
    let source = "[ti:T]\n[offset:100]\n[00:01.00]plain line\n[00:02.00]<00:02.00>Ka<00:02.50>\u{3000}<00:03.00>ra<00:03.50>\n\
[00:05.00]ends<00:06.00>\n[00:09.00]last\n";
    let mut timeline = LyricsTimeline::parse(source).with_estimated_karaoke();
    timeline.set_user_offset_ms(9_999);
    let doc = LyricDocument::from_timeline(&timeline, 200);
    assert_eq!(
        doc.to_lrc_string(),
        "[ti:T]\n[00:00.70]plain line\n[00:01.70]<00:01.70>Ka<00:02.20>\u{3000}<00:02.70>ra<00:03.20>\n\
[00:04.70]ends<00:05.70>\n[00:08.70]last\n"
    );
    assert_eq!(doc.open_report().file_offset_ms, Some(100));
    assert!(!doc.is_dirty());
}

#[test]
fn embedded_candidates_keep_their_tag_text() {
    use crate::infrastructure::lyrics::Lyrics;
    let text = "# note\n[00:01.00]a\n";
    let candidate = Lyrics::embedded_candidate(Path::new("a.flac"), text).unwrap();
    assert_eq!(LyricDocument::parse(&candidate.embedded_text.unwrap(), 0).to_lrc_string(), text);
}

#[test]
fn a_shift_jis_file_is_saved_as_utf8_with_the_original_as_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("song.lrc");
    let (bytes, _, _) = encoding_rs::SHIFT_JIS.encode("[offset:-500]\r\n[00:01.00]夜の駅\r\n");
    fs::write(&path, &bytes).unwrap();
    let mut doc = LyricDocument::open(&path, 0).unwrap();
    assert_eq!(doc.open_report().converted_from, Some("Shift_JIS"));
    assert!(!doc.open_report().damaged_text);
    doc.nudge(0, 10);
    let SaveOutcome::Saved { backup: Some(backup) } = doc.save(false).unwrap() else { panic!() };
    assert_eq!(fs::read(backup).unwrap(), bytes.as_ref());
    assert_eq!(fs::read_to_string(&path).unwrap(), "[00:01.51]夜の駅\r\n");
    assert!(!doc.is_dirty());
    assert_eq!(doc.open_report(), &OpenReport::default(), "the file is now as reported");
}

#[test]
fn a_utf8_bom_is_kept_and_damaged_text_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.lrc");
    fs::write(&path, "\u{feff}[00:01.00]a\n").unwrap();
    let mut doc = LyricDocument::open(&path, 0).unwrap();
    assert_eq!(doc.open_report(), &OpenReport::default());
    doc.nudge(0, 10);
    doc.save(false).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "\u{feff}[00:01.01]a\n");

    fs::write(&path, b"[00:01.00]\xff\xff\xff\n").unwrap();
    assert!(LyricDocument::open(&path, 0).unwrap().open_report().damaged_text);
}

#[test]
fn a_file_changed_or_removed_by_someone_else_is_not_overwritten_unasked() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.lrc");
    fs::write(&path, "[00:01.00]a\n").unwrap();
    let mut doc = LyricDocument::open(&path, 0).unwrap();
    doc.nudge(0, 100);
    fs::write(&path, "[00:01.00]b\n").unwrap();
    assert_eq!(doc.save(false).unwrap(), SaveOutcome::NotWritten(DiskState::Changed));
    assert_eq!(fs::read_to_string(&path).unwrap(), "[00:01.00]b\n");
    assert!(doc.is_dirty() && doc.can_undo());
    assert!(matches!(doc.save(true).unwrap(), SaveOutcome::Saved { backup: Some(_) }));
    assert_eq!(doc.disk_state().unwrap(), DiskState::Unchanged);

    doc.nudge(0, 100);
    fs::remove_file(&path).unwrap();
    assert_eq!(doc.save(false).unwrap(), SaveOutcome::NotWritten(DiskState::Missing));
    assert_eq!(doc.save(true).unwrap(), SaveOutcome::Saved { backup: None });
    assert_eq!(fs::read_to_string(&path).unwrap(), "[00:01.20]a\n");
}

#[test]
fn a_failed_save_keeps_the_edits_and_undoing_past_a_save_is_dirty() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = LyricDocument::from_pasted_text("a\nb");
    assert!(doc.save(false).is_err(), "no file yet");
    doc.stamp(0, 1_000);
    let path = dir.path().join("new.lrc");
    fs::write(&path, doc.to_lrc_string()).unwrap();
    doc.mark_saved_as(&path);
    assert!(!doc.is_dirty());
    assert_eq!(doc.disk_state().unwrap(), DiskState::Unchanged);

    // The file cannot be replaced: a folder has taken its place.
    doc.stamp(1, 2_000);
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(doc.save(true).is_err());
    assert!(doc.is_dirty() && doc.can_undo());
    assert_eq!(times(&doc), [Some(1_000), Some(2_000)]);

    doc.undo();
    assert!(!doc.is_dirty(), "back at the saved state");
    doc.undo();
    assert!(doc.is_dirty(), "the file has a time that the editor no longer has");
}

#[test]
fn absurd_times_and_offsets_do_not_overflow() {
    for source in ["[offset:-9223372036854775808]\n[00:01.00]a<00:02.00>b\n", "[offset:9223372036854775807]\n[99:01.00]a\n"] {
        for user in [i64::MIN, 0, i64::MAX] {
            let mut doc = LyricDocument::parse(source, user);
            doc.nudge(0, i64::MAX);
            doc.nudge(0, i64::MIN);
            doc.stamp(0, u64::MAX);
            assert_eq!(LyricsTimeline::parse(&doc.to_lrc_string()).len(), 1);
        }
    }
    assert_eq!(LyricDocument::parse("[00:01.00]a\n[00:09.00]b\n", 2_000).open_report().clamped_lines, 1);
}
