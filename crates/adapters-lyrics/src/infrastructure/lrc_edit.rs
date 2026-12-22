//! Editable lyrics for the timing editor (no GUI, no playback).
//!
//! [`LyricDocument`] holds the lines of one `.lrc` (or of lyric text without a file) together
//! with everything else the file contains, so that saving loses nothing:
//!
//! * Lyric lines, timed or not, in file order. Times have the `[offset:]` tag and the user
//!   offset baked in: a line's time is the playback position at which it starts.
//! * Blank rows, ID tags and comments are not lines. They are kept as written and stay in front
//!   of the line they preceded.
//! * `[t1][t2]text` becomes one line per time (each can then be moved alone).
//! * Word timings are stored relative to their line, so they follow it.
//!
//! The rules for what is a timed line are those of the tokenizer in `lrc_timeline`, so the
//! normal view shows what was edited. What a save changes beyond the edits is reported by
//! [`LyricDocument::open_report`] and [`LyricDocument::save_report`].

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use lrc_player_adapters_persistence::persistence::state_saver::write_atomic;

use crate::infrastructure::lrc_file::replace_file_with_backup;
use crate::infrastructure::lrc_text::decode_lrc;
use crate::infrastructure::lrc_timeline::{
    parse_id_tag, parse_offset_value, parse_segments, parse_timestamp, LyricsTimeline, RawSegment,
    DEFAULT_LAST_LINE_MS, MAX_TIMESTAMP_MS,
};
use crate::infrastructure::lyrics::LyricTagKind;

/// Undo steps kept (a step shares its unchanged lines with the others).
const MAX_UNDO: usize = 1_000;

/// Tags known as metadata. In text without any timing only these are taken as tags, so that a
/// pasted `[Verse: Name]` stays visible.
const KNOWN_TAGS: [&str; 14] =
    ["ti", "ar", "al", "au", "by", "la", "lr", "re", "tool", "ve", "id", "length", "offset", "#"];

/// A time inside a line: the text from `at` on is sung from the line's start + `rel_ms`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordMark {
    /// Byte offset in [`EditLine::text`]; the text's length for the end of the last word.
    pub at: usize,
    /// Relative to the line's time, so that moving the line moves its words.
    pub rel_ms: i64,
    /// Written as `[..]` in the source instead of `<..>`.
    bracket: bool,
}

/// One lyric line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditLine {
    id: u64,
    time_ms: Option<u64>,
    text: String,
    marks: Vec<WordMark>,
    /// Text in front of the first time tag of the row. Players do not show it; it is kept.
    lead: String,
    /// Rows without lyrics (blank, tags, comments) between the previous line and this one.
    before: Vec<String>,
}

impl EditLine {
    /// Stays the same while the line is edited or moved (for widget ids).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Playback position at which the line starts; `None` while it has no time.
    pub fn time_ms(&self) -> Option<u64> {
        self.time_ms
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn word_marks(&self) -> &[WordMark] {
        &self.marks
    }

    /// Whether words of the line have their own times (more than an end time).
    pub fn has_word_timing(&self) -> bool {
        self.marks.iter().any(|m| m.at < self.text.len())
    }

    pub fn is_blank(&self) -> bool {
        self.text.trim().is_empty()
    }
}

/// What opening already changed compared with the source, effective once saved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenReport {
    /// Value of the `[offset:]` tag now contained in the times (the tag is not written again).
    pub file_offset_ms: Option<i64>,
    /// Rows with several times, now one line per time.
    pub repeated_rows: usize,
    /// Encoding of the source when it is not UTF-8, which is what gets written.
    pub converted_from: Option<&'static str>,
    /// Some characters of the source could not be read and would be lost.
    pub damaged_text: bool,
    /// Lines the offsets would put before 0, now at 0.
    pub clamped_lines: usize,
}

/// What the file would lack or change if it were saved now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SaveReport {
    /// Lines with text but no time. They are written as rows without a time tag: kept in the
    /// file and in this editor, not shown by the normal view and most players.
    pub untimed_lines: usize,
    /// Lines that start before the timed line above them (players sort them by time).
    pub out_of_order_lines: usize,
    /// Untimed lines whose word timings cannot be written.
    pub lost_word_timings: usize,
    /// Lines whose text looks like a time, a metadata tag or a comment; the brackets (or `#`,
    /// `//`) are written full-width so that the text is not read as one.
    pub changed_brackets: usize,
}

/// The `.lrc` on disk compared with the one the document was opened from (or last saved to).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskState {
    Unchanged,
    Changed,
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveOutcome {
    /// Written; the backup (`None` when there was no file to back up).
    Saved { backup: Option<PathBuf> },
    /// Nothing was written: the file is not the one that was opened. Ask, then save with
    /// `overwrite`.
    NotWritten(DiskState),
}

/// The undoable part of the document.
#[derive(Debug, Clone, PartialEq, Eq)]
struct State {
    lines: Vec<Arc<EditLine>>,
    /// Rows after the last line.
    trailing: Arc<Vec<String>>,
}

struct Step {
    state: State,
    /// Line the edit was about.
    focus: usize,
}

struct Source {
    path: PathBuf,
    bytes: Vec<u8>,
}

/// See the module documentation. Line indexes refer to [`LyricDocument::lines`]; operations on
/// an index that does not exist do nothing.
pub struct LyricDocument {
    /// Rows before the first line. Never edited, so tags stay on top whatever happens below.
    header: Vec<String>,
    state: State,
    /// State in the file; `None` for text that exists nowhere else.
    saved: Option<State>,
    undo: Vec<Step>,
    redo: Vec<Step>,
    /// Line whose text is being typed: more typing there joins the last undo step.
    typing: Option<u64>,
    next_id: u64,
    crlf: bool,
    bom: bool,
    source: Option<Source>,
    open_report: OpenReport,
}

impl LyricDocument {
    /// Opens an `.lrc`. `user_offset_ms` is the user's lyric offset for the track (positive =
    /// lyrics earlier); reset it to 0 once the document is saved.
    pub fn open(path: impl AsRef<Path>, user_offset_ms: i64) -> Result<Self> {
        let path = path.as_ref();
        let bytes = std::fs::read(path).with_context(|| format!("reading lyrics file {}", path.display()))?;
        let decoded = decode_lrc(&bytes);
        let mut doc = Self::parse(&decoded.text, user_offset_ms);
        doc.bom = decoded.bom && decoded.encoding == "UTF-8";
        doc.open_report.converted_from = (decoded.encoding != "UTF-8").then_some(decoded.encoding);
        doc.open_report.damaged_text = decoded.damaged;
        doc.source = Some(Source { path: path.to_path_buf(), bytes });
        Ok(doc)
    }

    /// Lyrics that already exist somewhere else, such as the tags of the audio file. Unchanged
    /// until edited.
    pub fn parse(text: &str, user_offset_ms: i64) -> Self {
        Parser::new(text, user_offset_ms).run()
    }

    /// Text pasted by the user, one lyric line per row (LRC text is recognised). Counts as
    /// unsaved from the start.
    pub fn from_pasted_text(text: &str) -> Self {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let mut doc = Self::parse(&text, 0);
        doc.saved = None;
        doc
    }

    /// From parsed lyrics whose text is no longer available (comments and unknown tags are
    /// already gone there). Pass the original timeline, without a text shift; estimated karaoke
    /// is left out. The timeline's own user offset is ignored in favour of `user_offset_ms`.
    pub fn from_timeline(timeline: &LyricsTimeline, user_offset_ms: i64) -> Self {
        let meta = timeline.metadata();
        let header = [
            ("ti", &meta.title),
            ("ar", &meta.artist),
            ("al", &meta.album),
            ("by", &meta.author),
            ("length", &meta.length),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.as_ref().map(|v| format!("[{key}:{v}]")))
        .collect();

        let bake = Bake(timeline.file_offset_ms().saturating_add(user_offset_ms));
        let mut report = OpenReport {
            file_offset_ms: Some(timeline.file_offset_ms()).filter(|&ms| ms != 0),
            ..OpenReport::default()
        };
        let source = timeline.lines();
        let mut lines = Vec::with_capacity(source.len());
        for (i, line) in source.iter().enumerate() {
            let start = bake.time(line.start_ms);
            report.clamped_lines += usize::from(bake.clamps(line.start_ms));
            let mark = |at: usize, ms: u64| WordMark { at, rel_ms: relative(bake.time(ms), start), bracket: false };
            let mut marks = Vec::new();
            if !line.estimated {
                for (k, seg) in line.segments.iter().enumerate() {
                    marks.push(mark(seg.byte_range.start, seg.start_ms));
                    // A pause before the next word.
                    if line.segments.get(k + 1).is_some_and(|next| next.start_ms > seg.end_ms) {
                        marks.push(mark(seg.byte_range.end, seg.end_ms));
                    }
                }
            }
            // An end is only known to come from the file when it is not the assumed one.
            let assumed = source[i + 1..]
                .iter()
                .map(|l| l.start_ms)
                .find(|&s| s > line.start_ms)
                .unwrap_or(line.start_ms + DEFAULT_LAST_LINE_MS);
            if line.end_ms != assumed {
                marks.push(mark(line.text.len(), line.end_ms));
            }
            lines.push(Arc::new(EditLine {
                id: i as u64,
                time_ms: Some(start),
                text: line.text.clone(),
                marks,
                lead: String::new(),
                before: Vec::new(),
            }));
        }
        Self::with_lines(header, lines, Vec::new(), report)
    }

    fn with_lines(header: Vec<String>, lines: Vec<Arc<EditLine>>, trailing: Vec<String>, open_report: OpenReport) -> Self {
        let state = State { lines, trailing: Arc::new(trailing) };
        Self {
            header,
            next_id: state.lines.iter().map(|l| l.id + 1).max().unwrap_or(0),
            saved: Some(state.clone()),
            state,
            undo: Vec::new(),
            redo: Vec::new(),
            typing: None,
            crlf: false,
            bom: false,
            source: None,
            open_report,
        }
    }

    // -- Reading ------------------------------------------------------------------------------

    pub fn lines(&self) -> &[Arc<EditLine>] {
        &self.state.lines
    }

    /// The `.lrc` [`LyricDocument::save`] writes to.
    pub fn path(&self) -> Option<&Path> {
        self.source.as_ref().map(|s| s.path.as_path())
    }

    pub fn open_report(&self) -> &OpenReport {
        &self.open_report
    }

    /// Whether closing now would lose something. Undoing back to the saved state clears it.
    pub fn is_dirty(&self) -> bool {
        match &self.saved {
            Some(saved) => *saved != self.state,
            None => !self.state.lines.is_empty(),
        }
    }

    /// For each line, whether it starts before the timed line above it.
    pub fn out_of_order(&self) -> Vec<bool> {
        let mut previous = 0;
        self.state
            .lines
            .iter()
            .map(|line| line.time_ms.is_some_and(|t| t < std::mem::replace(&mut previous, t)))
            .collect()
    }

    fn is_timed(&self) -> bool {
        self.state.lines.iter().any(|l| l.time_ms.is_some())
    }

    pub fn save_report(&self) -> SaveReport {
        let mut report = SaveReport {
            out_of_order_lines: self.out_of_order().into_iter().filter(|&late| late).count(),
            ..SaveReport::default()
        };
        let timed = self.is_timed();
        for line in &self.state.lines {
            if line.time_ms.is_none() {
                report.untimed_lines += usize::from(!line.is_blank());
                report.lost_word_timings += usize::from(line.has_word_timing());
            }
            report.changed_brackets += usize::from(render_line(line, timed).1);
        }
        report
    }

    // -- Editing ------------------------------------------------------------------------------

    /// Tap: line `index` starts at `position_ms` (the audible position, rounded to the 10 ms
    /// that every player reads). Returns the line to select next, `None` after the last one.
    pub fn stamp(&mut self, index: usize, position_ms: u64) -> Option<usize> {
        self.set_time(index, Some(position_ms.saturating_add(5) / 10 * 10));
        (index + 1 < self.state.lines.len()).then_some(index + 1)
    }

    /// Sets or clears the time of a line; its words move along (also when it gets a time again
    /// after being cleared).
    pub fn set_time(&mut self, index: usize, time_ms: Option<u64>) -> bool {
        let time_ms = time_ms.map(|t| t.min(MAX_TIMESTAMP_MS));
        self.edit_line(index, |line| line.time_ms = time_ms)
    }

    /// Moves a timed line and its words by `delta_ms`, not before 0.
    pub fn nudge(&mut self, index: usize, delta_ms: i64) -> bool {
        match self.state.lines.get(index).and_then(|l| l.time_ms) {
            Some(time) => self.set_time(index, Some(time.saturating_add_signed(delta_ms))),
            None => false,
        }
    }

    /// Replaces the text of a line (line breaks become spaces). Consecutive calls for the same
    /// line are one undo step until [`LyricDocument::end_typing`] or another edit.
    ///
    /// Words that stay keep their times and inserted text joins the word before it. Returns how
    /// many word times were dropped because their words were deleted.
    pub fn set_text(&mut self, index: usize, text: &str) -> usize {
        let Some(line) = self.state.lines.get(index) else { return 0 };
        let text = text.replace("\r\n", " ").replace(['\r', '\n'], " ");
        if text == line.text {
            return 0;
        }
        let id = line.id;
        let mut edited = EditLine::clone(line);
        edited.marks = remap_marks(&line.marks, &line.text, &text);
        edited.text = text;
        let dropped = line.marks.len() - edited.marks.len();

        if self.typing != Some(id) {
            self.push_undo(index);
        }
        self.state.lines[index] = Arc::new(edited);
        self.typing = Some(id);
        // Typed back to where it started: no step that would undo nothing.
        if self.undo.last().is_some_and(|step| step.state == self.state) {
            self.undo.pop();
            self.typing = None;
        }
        dropped
    }

    /// The text field lost the focus: typing again starts a new undo step.
    pub fn end_typing(&mut self) {
        self.typing = None;
    }

    /// Inserts a line without a time at `index` (at most the end). Returns its index.
    pub fn insert_line(&mut self, index: usize, text: &str) -> usize {
        let index = index.min(self.state.lines.len());
        self.push_undo(index);
        let id = self.next_id;
        self.next_id += 1;
        let line = EditLine {
            id,
            time_ms: None,
            text: text.replace("\r\n", " ").replace(['\r', '\n'], " "),
            marks: Vec::new(),
            lead: String::new(),
            before: Vec::new(),
        };
        self.state.lines.insert(index, Arc::new(line));
        index
    }

    /// Deletes a line. Comments and tags in front of it stay in the file.
    pub fn delete_line(&mut self, index: usize) -> bool {
        if index >= self.state.lines.len() {
            return false;
        }
        self.push_undo(index);
        let line = self.state.lines.remove(index);
        let mut kept = line.before.clone();
        if !line.lead.trim().is_empty() {
            kept.push(line.lead.clone());
        }
        if !kept.is_empty() {
            match self.state.lines.get_mut(index) {
                Some(next) => {
                    let next = Arc::make_mut(next);
                    kept.append(&mut next.before);
                    next.before = kept;
                }
                None => {
                    kept.extend_from_slice(&self.state.trailing);
                    self.state.trailing = Arc::new(kept);
                }
            }
        }
        true
    }

    /// Sorts the lines by time. Untimed lines stay behind the timed line above them.
    pub fn sort_by_time(&mut self) -> bool {
        let mut groups: Vec<(u64, Vec<Arc<EditLine>>)> = vec![(0, Vec::new())];
        for line in &self.state.lines {
            match line.time_ms {
                Some(t) => groups.push((t, vec![line.clone()])),
                None => groups.last_mut().expect("never empty").1.push(line.clone()),
            }
        }
        groups.sort_by_key(|(t, _)| *t); // stable; the untimed start of the file has 0
        let lines: Vec<_> = groups.into_iter().flat_map(|(_, lines)| lines).collect();
        if lines == self.state.lines {
            return false;
        }
        self.push_undo(0);
        self.state.lines = lines;
        true
    }

    /// Gives every untimed line with text an estimated time: evenly between the timed lines
    /// around it, 5 s apart after the last one. Returns how many got one (0 when no line has a
    /// time to go by). One undo step.
    pub fn estimate_untimed(&mut self) -> usize {
        let needs_time = |l: &EditLine| l.time_ms.is_none() && !l.is_blank();
        let lines = &self.state.lines;
        let Some(first) = lines.iter().position(|l| needs_time(l)) else { return 0 };
        if lines.iter().all(|l| l.time_ms.is_none()) {
            return 0;
        }
        self.push_undo(first);
        let lines = &mut self.state.lines;
        let mut count = 0;
        let mut previous = 0;
        let mut i = 0;
        while i < lines.len() {
            if let Some(t) = lines[i].time_ms {
                previous = t;
                i += 1;
                continue;
            }
            let end = lines[i..].iter().position(|l| l.time_ms.is_some()).map_or(lines.len(), |n| i + n);
            let gap: Vec<usize> = (i..end).filter(|&k| needs_time(&lines[k])).collect();
            let step = match lines.get(end).and_then(|l| l.time_ms) {
                Some(next) => next.saturating_sub(previous) / (gap.len() as u64 + 1),
                None => DEFAULT_LAST_LINE_MS,
            };
            for (n, &k) in gap.iter().enumerate() {
                let time = previous.saturating_add(step * (n as u64 + 1)).min(MAX_TIMESTAMP_MS);
                Arc::make_mut(&mut lines[k]).time_ms = Some(time / 10 * 10);
            }
            count += gap.len();
            i = end;
        }
        count
    }

    fn edit_line(&mut self, index: usize, edit: impl FnOnce(&mut EditLine)) -> bool {
        let Some(line) = self.state.lines.get(index) else { return false };
        let mut edited = EditLine::clone(line);
        edit(&mut edited);
        if edited == **line {
            return false;
        }
        self.push_undo(index);
        self.state.lines[index] = Arc::new(edited);
        true
    }

    // -- Undo ---------------------------------------------------------------------------------

    fn push_undo(&mut self, focus: usize) {
        self.typing = None;
        self.redo.clear();
        if self.undo.len() == MAX_UNDO {
            self.undo.remove(0);
        }
        self.undo.push(Step { state: self.state.clone(), focus });
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Takes back the last edit. Returns the line it was about (to select it), `None` when
    /// there was nothing to undo.
    pub fn undo(&mut self) -> Option<usize> {
        let step = self.undo.pop()?;
        let focus = self.restore(step, false);
        Some(focus)
    }

    /// Repeats the last undone edit; returns like [`LyricDocument::undo`].
    pub fn redo(&mut self) -> Option<usize> {
        let step = self.redo.pop()?;
        let focus = self.restore(step, true);
        Some(focus)
    }

    fn restore(&mut self, step: Step, redo: bool) -> usize {
        self.typing = None;
        let current = Step { state: std::mem::replace(&mut self.state, step.state), focus: step.focus };
        if redo { &mut self.undo } else { &mut self.redo }.push(current);
        step.focus.min(self.state.lines.len().saturating_sub(1))
    }

    // -- Saving -------------------------------------------------------------------------------

    /// The document as LRC text (no `[offset:]` tag, no byte order mark).
    pub fn to_lrc_string(&self) -> String {
        let newline = if self.crlf { "\r\n" } else { "\n" };
        let mut out = String::new();
        let mut row = |text: &str| {
            out.push_str(text);
            out.push_str(newline);
        };
        let timed = self.is_timed();
        self.header.iter().for_each(|r| row(r));
        for line in &self.state.lines {
            line.before.iter().for_each(|r| row(r));
            render_line(line, timed).0.split('\n').for_each(&mut row);
        }
        self.state.trailing.iter().for_each(|r| row(r));
        out
    }

    /// What [`LyricDocument::save`] writes: UTF-8, with a byte order mark if the file had one.
    pub fn to_lrc_bytes(&self) -> Vec<u8> {
        let mut bytes = if self.bom { vec![0xEF, 0xBB, 0xBF] } else { Vec::new() };
        bytes.extend_from_slice(self.to_lrc_string().as_bytes());
        bytes
    }

    /// Compares the content of the file with what was opened or last saved. Lyrics without a
    /// file count as [`DiskState::Missing`].
    pub fn disk_state(&self) -> Result<DiskState> {
        let Some(source) = &self.source else { return Ok(DiskState::Missing) };
        match std::fs::read(&source.path) {
            Ok(bytes) if bytes == source.bytes => Ok(DiskState::Unchanged),
            Ok(_) => Ok(DiskState::Changed),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(DiskState::Missing),
            Err(err) => Err(err).with_context(|| format!("reading lyrics file {}", source.path.display())),
        }
    }

    /// Writes the document to its `.lrc` (atomic, original kept as `.bak`). A file that was
    /// changed or removed since is only written with `overwrite`. On an error the edits and the
    /// undo history are as before.
    pub fn save(&mut self, overwrite: bool) -> Result<SaveOutcome> {
        let path = self.path().context("these lyrics have no file yet")?.to_path_buf();
        let disk = self.disk_state()?;
        if disk != DiskState::Unchanged && !overwrite {
            return Ok(SaveOutcome::NotWritten(disk));
        }
        let bytes = self.to_lrc_bytes();
        let backup = if disk == DiskState::Missing {
            write_atomic(&path, &bytes)?;
            None
        } else {
            Some(replace_file_with_backup(&path, &bytes)?)
        };
        self.now_in_file(path, bytes);
        Ok(SaveOutcome::Saved { backup })
    }

    /// The caller wrote [`LyricDocument::to_lrc_string`] to the new file `path`: the document
    /// is saved and belongs to that file from now on.
    pub fn mark_saved_as(&mut self, path: impl Into<PathBuf>) {
        self.bom = false;
        let bytes = self.to_lrc_bytes();
        self.now_in_file(path.into(), bytes);
    }

    fn now_in_file(&mut self, path: PathBuf, bytes: Vec<u8>) {
        self.source = Some(Source { path, bytes });
        self.saved = Some(self.state.clone());
        self.typing = None;
        self.open_report = OpenReport::default();
    }
}

/// Bakes the total offset (positive = lyrics earlier) into file times.
#[derive(Clone, Copy)]
struct Bake(i64);

impl Bake {
    fn time(self, ms: u64) -> u64 {
        (ms as i64).saturating_sub(self.0).clamp(0, MAX_TIMESTAMP_MS as i64) as u64
    }

    fn clamps(self, ms: u64) -> bool {
        (ms as i64) < self.0
    }
}

fn relative(time: u64, start: u64) -> i64 {
    time as i64 - start as i64
}

struct Parser<'a> {
    rows: Vec<&'a str>,
    timed: bool,
    bake: Bake,
    crlf: bool,
    report: OpenReport,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str, user_offset_ms: i64) -> Self {
        let rows: Vec<&str> = text.lines().map(|r| r.trim_start_matches('\u{feff}')).collect();
        // The last valid tag counts, as in `LyricsTimeline`.
        let file_offset_ms = rows.iter().filter_map(|r| offset_tag(r)).next_back();
        Self {
            timed: rows.iter().any(|r| first_time_tag(r).is_some()),
            rows,
            bake: Bake(file_offset_ms.unwrap_or(0).saturating_add(user_offset_ms)),
            crlf: text.contains("\r\n"),
            report: OpenReport { file_offset_ms, ..OpenReport::default() },
        }
    }

    fn run(mut self) -> LyricDocument {
        let mut lines: Vec<EditLine> = Vec::new();
        let mut repeats: Vec<EditLine> = Vec::new();
        let mut other: Vec<String> = Vec::new();
        let mut header: Option<Vec<String>> = None;
        for raw in std::mem::take(&mut self.rows) {
            let row = raw.trim();
            if offset_tag(row).is_some() {
                continue;
            }
            if is_other(row, self.timed) {
                other.push(raw.to_string());
                continue;
            }
            let mut before = std::mem::take(&mut other);
            if header.is_none() {
                header = Some(std::mem::take(&mut before));
            }
            let mut found = self.lyric_row(row).into_iter();
            lines.extend(found.next().map(|line| EditLine { before, ..line }));
            repeats.extend(found);
        }

        // Repeats go where their time belongs, so that a file in singing order stays in order.
        repeats.sort_by_key(|l| l.time_ms);
        let mut merged: Vec<EditLine> = Vec::with_capacity(lines.len() + repeats.len());
        let mut repeats = repeats.into_iter().peekable();
        let last_timed = lines.iter().rposition(|l| l.time_ms.is_some());
        for (i, line) in lines.into_iter().enumerate() {
            if let Some(t) = line.time_ms {
                while let Some(repeat) = repeats.next_if(|r| r.time_ms < Some(t)) {
                    merged.push(repeat);
                }
            }
            merged.push(line);
            if Some(i) == last_timed {
                merged.extend(repeats.by_ref());
            }
        }
        for (id, line) in merged.iter_mut().enumerate() {
            line.id = id as u64;
        }

        let (header, trailing) = match header {
            Some(header) => (header, other),
            None => (other, Vec::new()),
        };
        let lines = merged.into_iter().map(Arc::new).collect();
        let mut doc = LyricDocument::with_lines(header, lines, trailing, self.report);
        doc.crlf = self.crlf;
        doc
    }

    /// One line per leading time tag (see `tokenize_lrc`), or an untimed line.
    fn lyric_row(&mut self, row: &str) -> Vec<EditLine> {
        let Some(tag_at) = first_time_tag(row) else {
            return vec![EditLine {
                id: 0,
                time_ms: None,
                text: row.to_string(),
                marks: Vec::new(),
                lead: String::new(),
                before: Vec::new(),
            }];
        };
        let mut starts = Vec::new();
        let mut rest = row;
        while let Some((tag, after)) = rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
            let Some(ms) = parse_timestamp(tag) else { break };
            starts.push(ms);
            rest = after;
        }
        if starts.len() < 2 {
            return vec![self.timed_line(&row[..tag_at], &parse_segments(row, None), 0, 0)];
        }
        self.report.repeated_rows += 1;
        let base = starts[0];
        let segments = parse_segments(rest, Some((base, LyricTagKind::Bracket)));
        starts.into_iter().map(|start| self.timed_line("", &segments, start, base)).collect()
    }

    /// `segments` (at least one) moved by `start - base`.
    fn timed_line(&mut self, lead: &str, segments: &[RawSegment], start: u64, base: u64) -> EditLine {
        let file_time = |seg: &RawSegment| seg.time_ms.saturating_add(start).saturating_sub(base);
        let first = file_time(&segments[0]);
        self.report.clamped_lines += usize::from(self.bake.clamps(first));
        let time = self.bake.time(first);
        let mut text = String::new();
        let mut marks = Vec::new();
        for (i, seg) in segments.iter().enumerate() {
            let bracket = seg.kind == LyricTagKind::Bracket;
            // The first `[t]` is the line's time; `<t>` also marks the first word.
            if i > 0 || !bracket {
                let rel_ms = relative(self.bake.time(file_time(seg)), time);
                marks.push(WordMark { at: text.len(), rel_ms, bracket });
            }
            text.push_str(&seg.text);
        }
        EditLine { id: 0, time_ms: Some(time), text, marks, lead: lead.to_string(), before: Vec::new() }
    }
}

/// Rows that are not lyrics: blank, ID tags and comments. `timed`: the text has time tags.
fn is_other(row: &str, timed: bool) -> bool {
    if row.is_empty() {
        return true;
    }
    if let Some((key, _)) = parse_id_tag(row) {
        return timed || KNOWN_TAGS.contains(&key.as_str());
    }
    // Without any timing, "#1" or "//" may well be sung.
    timed && first_time_tag(row).is_none() && (row.starts_with('#') || row.starts_with("//") || row.starts_with("[:]"))
}

/// Value of a valid `[offset:]` row.
fn offset_tag(row: &str) -> Option<i64> {
    parse_id_tag(row.trim()).filter(|(key, _)| key == "offset").and_then(|(_, value)| parse_offset_value(&value))
}

/// The bracket tags `[..]` / `<..>` holding a time: (start, end) byte range of the next one at
/// or after `from`.
fn next_time_tag(row: &str, from: usize) -> Option<(usize, usize)> {
    row[from..].match_indices(['[', '<']).find_map(|(at, open)| {
        let start = from + at;
        let close = if open == "[" { ']' } else { '>' };
        let len = row[start + 1..].find(close)?;
        parse_timestamp(&row[start + 1..start + 1 + len])?;
        Some((start, start + 1 + len + 1))
    })
}

fn first_time_tag(row: &str) -> Option<usize> {
    // An ID tag is a tag as a whole, whatever its value contains.
    if parse_id_tag(row.trim()).is_some() {
        return None;
    }
    next_time_tag(row, 0).map(|(start, _)| start)
}

/// Pushes `text`; brackets around something that reads as a time become full-width ones.
/// Returns whether that was needed.
fn push_text(out: &mut String, text: &str) -> bool {
    let mut at = 0;
    while let Some((start, end)) = next_time_tag(text, at) {
        let (open, close) = if text[start..].starts_with('[') { ('［', '］') } else { ('＜', '＞') };
        out.push_str(&text[at..start]);
        out.push(open);
        out.push_str(&text[start + 1..end - 1]);
        out.push(close);
        at = end;
    }
    out.push_str(&text[at..]);
    at > 0
}

/// The row of a line in a file with or without times, and whether brackets in its text had to
/// be changed.
fn render_line(line: &EditLine, timed: bool) -> (String, bool) {
    let mut out = String::new();
    let Some(time) = line.time_ms else {
        let mut changed = push_text(&mut out, &format!("{}{}", line.lead, line.text));
        // Text that would be read as metadata (an `[offset:]` would even move every line) or as
        // a comment, and not be a line any more when the file is opened again.
        let row = out.trim();
        if !row.is_empty() && is_other(row, timed) {
            out = match row.strip_prefix("//") {
                Some(rest) => format!("／／{rest}"),
                None if row.starts_with('#') => row.replacen('#', "＃", 1),
                None => row.replacen('[', "［", 1).replacen(']', "］", 1),
            };
            changed = true;
        }
        return (out, changed);
    };

    out.push_str(&line.lead);
    let _ = write!(out, "[{}]", format_time(time));
    let mut changed = false;
    let mut at = 0;
    for mark in &line.marks {
        changed |= push_text(&mut out, &line.text[at..mark.at]);
        at = mark.at;
        let word = format_time(time.saturating_add_signed(mark.rel_ms).min(MAX_TIMESTAMP_MS));
        // `[a][b]` at the start of a row would mean a repeated line.
        let _ = if mark.bracket && mark.at > 0 { write!(out, "[{word}]") } else { write!(out, "<{word}>") };
    }
    changed |= push_text(&mut out, &line.text[at..]);
    if parse_id_tag(out.trim()).is_some() {
        // Text in front of the time that would swallow it now that the line itself is empty:
        // on a row of its own.
        out.replace_range(..line.lead.len(), &format!("{}\n", line.lead));
    }
    (out, changed)
}

/// `mm:ss.xx`, with a third digit only when it is needed.
fn format_time(ms: u64) -> String {
    let (minutes, seconds, millis) = (ms / 60_000, ms / 1_000 % 60, ms % 1_000);
    if millis % 10 == 0 {
        format!("{minutes:02}:{seconds:02}.{:02}", millis / 10)
    } else {
        format!("{minutes:02}:{seconds:02}.{millis:03}")
    }
}

/// Carries word marks over to an edited text. The edit is taken as one replaced range: marks
/// outside it stay at their words, a word deleted as a whole loses its mark, and new text
/// belongs to the word before it.
fn remap_marks(marks: &[WordMark], old: &str, new: &str) -> Vec<WordMark> {
    if marks.is_empty() {
        return Vec::new();
    }
    let same = |a: &(char, char)| a.0 == a.1;
    let start: usize = old.chars().zip(new.chars()).take_while(same).map(|(c, _)| c.len_utf8()).sum();
    let tail: usize =
        old[start..].chars().rev().zip(new[start..].chars().rev()).take_while(same).map(|(c, _)| c.len_utf8()).sum();
    let (mut start, mut old_end, mut new_end) = (start, old.len() - tail, new.len() - tail);
    if new_end == start {
        // Which text was deleted can be ambiguous ("bar " or "r ba" in "bar baz"): prefer whole
        // words.
        let is_edge = |at: usize| at == old.len() || marks.iter().any(|m| m.at == at);
        let len = old_end - start;
        // The range can start one character earlier while that one equals the last one in it.
        let earlier = old[..start]
            .char_indices()
            .rev()
            .take_while(|&(at, c)| old.as_bytes()[at + len..].starts_with(c.encode_utf8(&mut [0; 4]).as_bytes()))
            .map(|(at, _)| at);
        if let Some(at) = std::iter::once(start).chain(earlier).find(|&at| is_edge(at) && is_edge(at + len)) {
            (start, old_end, new_end) = (at, at + len, at);
        }
    }

    let mut out: Vec<WordMark> = Vec::with_capacity(marks.len());
    for (i, mark) in marks.iter().enumerate() {
        let word_end = marks.get(i + 1).map_or(old.len(), |next| next.at);
        let at = if mark.at == old.len() {
            new.len() // the end of the last word
        } else if mark.at < start || (old_end == 0 && mark.at == 0) {
            mark.at // also for text typed in front of the first word: joins that word
        } else if mark.at >= old_end {
            mark.at - old_end + new_end
        } else if word_end > old_end {
            // The word lost its beginning (or got a new one).
            if mark.at == start { start } else { new_end }
        } else if mark.at == start && new_end > start && out.last().is_none_or(|m| m.at < start) {
            start // the word was replaced by the new text
        } else {
            continue;
        };
        out.push(WordMark { at, ..mark.clone() });
    }
    out
}

#[cfg(test)]
#[path = "lrc_edit_tests.rs"]
mod tests;
