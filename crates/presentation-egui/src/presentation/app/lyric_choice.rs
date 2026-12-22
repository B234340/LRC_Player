//! Which lyrics a track uses: the `.lrc` files found for it, the files assigned to it (dropped,
//! or downloaded to the data folder) and the lyrics in its tags.
//!
//! - `lyrics_overrides` remembers the user's choice per track (the audio file itself stands for
//!   its tags). Without a choice, or when that file is gone, the best ranked lyrics are used;
//!   the choice is kept in case the file comes back.
//! - `lyrics_attached` holds the assigned files. They stay on offer until the assignment is
//!   removed, which never deletes a file.
//! - `lyrics_declined`: tracks an assignment was removed from. The automatic download leaves them
//!   alone until they get other lyrics.
//! - Offset and text shift were made for the lyrics in use, so using others resets them. The
//!   toast offers to undo both.

use std::path::Path;

use lrc_player_application::dto::LyricsShiftDto;
use lrc_player_application::infrastructure::lyrics::{Lyrics, LyricsCandidate, LyricsTimeline};

use super::undo::{UndoStep, UNDO_SECS};
use super::GuiApp;
use crate::presentation::ui::{
    views::lyric_files::{LyricFile, LyricFileKind, LyricFilesProps},
    widgets::ToastKind,
    UiAction,
};

/// Everything remembered about the lyrics of one track.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct LyricsMemory {
    choice: Option<String>,
    attached: Vec<String>,
    offset_ms: i64,
    shift: LyricsShiftDto,
    /// An assignment was removed: no automatic download.
    declined: bool,
}

pub(crate) struct LyricsUndo {
    track: String,
    before: LyricsMemory,
    after: LyricsMemory,
}

/// The lyrics of the playing track as the menu lists them (rebuilt with `lyrics_revision`).
#[derive(Default)]
pub(crate) struct LyricFiles {
    /// Files found without an assignment.
    found: Vec<std::path::PathBuf>,
    listed_for: u64,
    list: Vec<LyricFile>,
}

/// The same file, also when one path is spelled differently (Windows' `\\?\` form, links).
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

fn is_file_candidate(c: &LyricsCandidate, path: &Path) -> bool {
    !c.embedded && same_file(&c.path, path)
}

/// Has lines to show.
fn usable(c: &LyricsCandidate) -> bool {
    c.timeline.as_ref().is_some_and(|t| !t.is_empty())
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The assigned files that exist and are not among `found` (blocking; on the track-info worker).
pub(crate) fn read_attached(attached: &[String], found: &[LyricsCandidate]) -> Vec<LyricsCandidate> {
    let paths = attached.iter().map(std::path::PathBuf::from);
    Lyrics::rank_candidates(paths.filter(|p| p.is_file() && !found.iter().any(|c| is_file_candidate(c, p))))
}

impl LyricFiles {
    pub(crate) fn props<'a>(&'a self, track: &'a str, searching: bool) -> LyricFilesProps<'a> {
        LyricFilesProps { track, files: &self.list, searching }
    }
}

impl GuiApp {
    #[cfg(test)]
    pub(crate) fn set_lyrics_candidates(&mut self, found: Vec<LyricsCandidate>) {
        self.set_lyrics_files(found, Vec::new());
    }

    /// Installs the lyrics found for the playing track (`attached`: the assigned files the worker
    /// has read already) and loads the remembered or best ones.
    pub(crate) fn set_lyrics_files(&mut self, found: Vec<LyricsCandidate>, attached: Vec<LyricsCandidate>) {
        self.lyric_files.found = found.iter().filter(|c| !c.embedded).map(|c| c.path.clone()).collect();
        self.lyrics_candidates = found;
        for candidate in attached {
            Lyrics::insert_ranked(&mut self.lyrics_candidates, candidate);
        }
        self.load_lyrics_in_use();
    }

    /// Brings the list in line with the assignments, then loads the remembered lyrics, else the
    /// best ranked ones with lines to show.
    fn load_lyrics_in_use(&mut self) {
        let track = self.play_path.clone();
        let choice = self.lyrics_overrides.get(&track).cloned();
        let mut wanted = self.lyrics_attached.get(&track).cloned().unwrap_or_default();
        wanted.extend(choice.clone().filter(|c| *c != track));
        let found = &self.lyric_files.found;
        self.lyrics_candidates
            .retain(|c| c.embedded || found.contains(&c.path) || wanted.iter().any(|w| same_file(&c.path, Path::new(w))));
        for path in wanted.iter().map(Path::new) {
            if !self.lyrics_candidates.iter().any(|c| is_file_candidate(c, path)) && path.is_file() {
                self.read_lyrics_candidate(path);
            }
        }

        self.selected_lyrics_index = None;
        self.loaded_timeline = None;
        self.lyrics_revision += 1;
        let list = &self.lyrics_candidates;
        let chosen = choice.and_then(|p| list.iter().position(|c| if p == track { c.embedded } else { is_file_candidate(c, Path::new(&p)) }));
        let index = chosen.filter(|&i| usable(&list[i])).or_else(|| list.iter().position(usable)).or(chosen);
        if !self.lyrics_candidates.is_empty() {
            self.load_lyrics_file(index.unwrap_or(0));
        }
    }

    /// Reads `path` into the list, replacing what was read of it before.
    fn read_lyrics_candidate(&mut self, path: &Path) {
        if let Some(candidate) = Lyrics::rank_candidates([path.to_path_buf()]).pop() {
            self.lyrics_candidates.retain(|c| !is_file_candidate(c, path));
            Lyrics::insert_ranked(&mut self.lyrics_candidates, candidate);
        }
    }

    /// The lyrics that are shown.
    fn lyrics_in_use(&self) -> Option<&LyricsCandidate> {
        self.selected_lyrics_index.and_then(|i| self.lyrics_candidates.get(i)).filter(|c| usable(c))
    }

    /// Path of the lyrics that are shown (the audio file for those in its tags).
    pub(crate) fn lyrics_path_in_use(&self) -> Option<String> {
        self.lyrics_in_use().map(|c| if c.embedded { self.play_path.clone() } else { c.path.to_string_lossy().into_owned() })
    }

    /// The online search is offered: the local lookup is done and no lyrics are shown.
    pub(crate) fn lyrics_missing(&self) -> bool {
        !self.play_path.is_empty() && self.lyrics_discovered_for == self.play_path && self.lyrics_in_use().is_none()
    }

    // ---- what is remembered ----

    fn lyrics_memory(&self, track: &str) -> LyricsMemory {
        LyricsMemory {
            choice: self.lyrics_overrides.get(track).cloned(),
            attached: self.lyrics_attached.get(track).cloned().unwrap_or_default(),
            offset_ms: self.lyrics_offsets.get(track).copied().unwrap_or(0),
            shift: self.lyrics_shifts.get(track).copied().unwrap_or_default(),
            declined: self.lyrics_declined.contains(track),
        }
    }

    fn set_lyrics_memory(&mut self, track: &str, memory: LyricsMemory) {
        fn put<V>(map: &mut std::collections::HashMap<String, V>, track: &str, value: Option<V>) {
            match value {
                Some(v) => map.insert(track.to_owned(), v),
                None => map.remove(track),
            };
        }
        let LyricsMemory { choice, attached, offset_ms, shift, declined } = memory;
        put(&mut self.lyrics_overrides, track, choice);
        put(&mut self.lyrics_attached, track, Some(attached).filter(|a| !a.is_empty()));
        put(&mut self.lyrics_offsets, track, Some(offset_ms).filter(|o| *o != 0));
        put(&mut self.lyrics_shifts, track, Some(shift).filter(|s| !s.is_zero()));
        if declined {
            self.lyrics_declined.insert(track.to_owned());
        } else {
            self.lyrics_declined.remove(track);
        }
        if track == self.play_path {
            self.lyrics_offset_ms = offset_ms;
            self.lyrics_shift = shift;
        }
        self.save_state();
    }

    /// The timing editor works on this track's lyrics.
    fn lyrics_locked(&self, track: &str) -> bool {
        self.ui.lyric_editor.as_ref().is_some_and(|e| e.track == track) || (track == self.play_path && self.lyrics_in_editor())
    }

    pub(crate) fn lyrics_undo_holds(&self, undo: &LyricsUndo) -> bool {
        !self.lyrics_locked(&undo.track) && self.lyrics_memory(&undo.track) == undo.after
    }

    pub(crate) fn undo_lyrics_choice(&mut self, undo: LyricsUndo) {
        self.set_lyrics_memory(&undo.track, undo.before);
        if undo.track == self.play_path {
            self.load_lyrics_in_use();
        }
    }

    /// Announces other lyrics for `track`, with an undo; `message` gets their file name.
    fn announce_lyrics(&mut self, track: String, before: LyricsMemory, message: &'static str, name: &str) {
        let after = self.lyrics_memory(&track);
        let tr = self.tr();
        let mut text = tr.f(message, &[&name]);
        if (before.offset_ms, before.shift) != (after.offset_ms, after.shift) {
            text.push_str(tr.t("toast.lyrics_adjust_reset"));
        }
        self.offer_undo(text, UndoStep::Lyrics(LyricsUndo { track, before, after }));
    }

    // ---- choosing and assigning ----

    /// Uses `path` (the audio file itself: the lyrics in its tags) for `track` from now on.
    pub(crate) fn choose_lyrics(&mut self, track: String, path: &Path) {
        let playing = track == self.play_path;
        if playing && self.refuse_during_lyric_edit() {
            return;
        }
        if self.lyrics_locked(&track) {
            return;
        }
        let embedded = path == Path::new(&track);
        if playing {
            let at = self.lyrics_candidates.iter().position(|c| if embedded { c.embedded } else { is_file_candidate(c, path) });
            // (the row of an unusable file cannot be clicked)
            let Some(at) = at.filter(|&i| usable(&self.lyrics_candidates[i])) else { return };
            if self.selected_lyrics_index == Some(at) {
                return;
            }
        }
        let before = self.lyrics_memory(&track);
        let choice = Some(path.to_string_lossy().into_owned());
        self.set_lyrics_memory(&track, LyricsMemory { choice, attached: before.attached.clone(), ..Default::default() });
        if playing {
            self.load_lyrics_in_use();
        }
        let name = if embedded { self.tr().t("lyrics.from_tags").to_owned() } else { file_name(path) };
        self.announce_lyrics(track, before, "toast.lyrics_chosen", &name);
    }

    /// Assigns a dropped `.lrc` to the current track and uses it.
    pub(crate) fn attach_lrc(&mut self, lrc: &Path) {
        let tr = self.tr();
        if self.play_path.is_empty() {
            self.toast_warning(tr.t("toast.lrc_no_track").to_string());
            return;
        }
        if self.refuse_during_lyric_edit() {
            return;
        }
        let Some(candidate) = Lyrics::rank_candidates([lrc.to_path_buf()]).pop() else { return };
        if candidate.timeline.as_ref().is_none_or(LyricsTimeline::is_empty) {
            let err = candidate.error.unwrap_or_else(|| tr.t("toast.lrc_empty").to_string());
            self.toast_error(tr.f("toast.lyrics_load_failed", &[&err]));
            return;
        }
        let track = self.play_path.clone();
        let same = self.lyrics_in_use().is_some_and(|c| is_file_candidate(c, lrc));
        let before = self.lyrics_memory(&track);
        let mut after = if same { before.clone() } else { LyricsMemory { attached: before.attached.clone(), ..Default::default() } };
        after.choice = Some(lrc.to_string_lossy().into_owned());
        self.set_lyrics_memory(&track, after);
        self.remember_attached(&track, lrc);
        self.read_lyrics_candidate(lrc);
        self.load_lyrics_in_use();
        let name = file_name(lrc);
        if same {
            // Already in use: the adjustments were made for it.
            self.toast_success(tr.f("toast.lrc_attached", &[&name]));
        } else {
            self.announce_lyrics(track, before, "toast.lrc_attached", &name);
        }
    }

    fn remember_attached(&mut self, track: &str, path: &Path) {
        let files = self.lyrics_attached.entry(track.to_owned()).or_default();
        if !files.iter().any(|f| same_file(Path::new(f), path)) {
            files.push(path.to_string_lossy().into_owned());
        }
        self.save_state();
    }

    /// Takes an assigned file off the current track's list (unless it is also found without the
    /// assignment). If it was in use, the best of the others follows.
    pub(crate) fn unassign_lyrics(&mut self, path: &Path) {
        if self.play_path.is_empty() || self.refuse_during_lyric_edit() {
            return;
        }
        let track = self.play_path.clone();
        let before = self.lyrics_memory(&track);
        let other = |f: &String| !same_file(Path::new(f), path);
        let mut after = before.clone();
        after.attached.retain(other);
        // The automatic download must not answer this by bringing lyrics back.
        after.declined = true;
        after.choice = after.choice.filter(other);
        let was_in_use = self.lyrics_path_in_use();
        self.set_lyrics_memory(&track, after.clone());
        self.load_lyrics_in_use();
        if self.lyrics_path_in_use() != was_in_use {
            self.set_lyrics_memory(&track, LyricsMemory { offset_ms: 0, shift: Default::default(), ..after });
            self.reload_lyrics_display();
        }
        self.announce_lyrics(track, before, "toast.lyrics_unassigned", &file_name(path));
    }

    /// Uses a file just written for `track` (downloaded, or saved from the tags or the timing
    /// editor); `attached`: it lies where it would not be found by itself.
    pub(crate) fn install_fetched_lyrics(&mut self, track: &str, path: &Path, attached: bool) {
        let choice = path.to_string_lossy().into_owned();
        self.lyrics_declined.remove(track);
        if attached {
            self.remember_attached(track, path);
        }
        if attached || self.lyrics_overrides.contains_key(track) {
            self.lyrics_overrides.insert(track.to_owned(), choice.clone());
            self.save_state();
        }
        if track == self.play_path {
            self.add_found_lyrics(path, attached);
            self.load_lyrics_in_use();
            // Another file ranks higher.
            if !self.lyrics_in_use().is_some_and(|c| is_file_candidate(c, path)) {
                self.lyrics_overrides.insert(track.to_owned(), choice);
                self.save_state();
                self.load_lyrics_in_use();
            }
        }
    }

    /// The same for a file of the bulk download, which only joins lyrics the track got meanwhile.
    pub(crate) fn install_batch_lyrics(&mut self, track: &str, path: &Path, attached: bool) {
        match self.lyrics_to_keep(track, None).filter(|p| !same_file(Path::new(p), path)) {
            Some(in_use) => self.add_fetched_lyrics(track, path, attached, in_use),
            None => self.install_fetched_lyrics(track, path, attached),
        }
    }

    /// The lyrics of `track` that a downloaded file must not replace: those shown. While it does
    /// not play, the remembered ones, else `seen` (shown when it last played) or an assigned
    /// file, as far as they can still be read.
    pub(crate) fn lyrics_to_keep(&self, track: &str, seen: Option<String>) -> Option<String> {
        if track == self.play_path {
            let in_use = self.lyrics_path_in_use();
            if in_use.is_some() || self.lyrics_discovered_for == track {
                return in_use;
            }
        }
        let readable = |p: &String| p == track || Lyrics::rank_candidates([p.into()]).first().is_some_and(usable);
        let choice = self.lyrics_overrides.get(track).cloned();
        let attached = self.lyrics_attached.get(track).cloned().unwrap_or_default();
        choice.into_iter().chain(seen).chain(attached).find(readable)
    }

    fn add_found_lyrics(&mut self, path: &Path, attached: bool) {
        self.read_lyrics_candidate(path);
        if !attached && !self.lyric_files.found.iter().any(|f| f == path) {
            self.lyric_files.found.push(path.to_path_buf());
        }
    }

    /// Adds a downloaded file to the choices of `track` and keeps using `in_use`, which is
    /// remembered from now on because the new file may rank higher (also instead of an earlier
    /// choice whose file is gone).
    fn add_fetched_lyrics(&mut self, track: &str, path: &Path, attached: bool, in_use: String) {
        if attached {
            self.remember_attached(track, path);
        }
        self.lyrics_overrides.insert(track.to_owned(), in_use);
        self.save_state();
        if track == self.play_path {
            self.add_found_lyrics(path, attached);
            self.load_lyrics_in_use();
        }
    }

    /// [`Self::add_fetched_lyrics`] with a toast that offers the switch.
    pub(crate) fn offer_fetched_lyrics(&mut self, track: &str, path: &Path, attached: bool, in_use: String) {
        self.add_fetched_lyrics(track, path, attached, in_use);
        let tr = self.tr();
        let action = UiAction::ChooseLyrics { track: track.to_owned(), path: path.to_path_buf() };
        let text = tr.f("toast.lyrics_fetched_added", &[&file_name(path)]);
        self.ui.toasts.push_with_action(ToastKind::Success, text, UNDO_SECS, tr.t("toast.lyrics_use"), action);
    }

    /// The remembered and assigned files per track, for the count of tracks without lyrics.
    pub(crate) fn tracks_with_lyrics_files(&self) -> std::collections::HashMap<String, Vec<String>> {
        let mut files = self.lyrics_attached.clone();
        for (track, choice) in &self.lyrics_overrides {
            files.entry(track.clone()).or_default().push(choice.clone());
        }
        files
    }

    // ---- menu ----

    /// Updates [`LyricFiles::props`] (cheap while the lyrics stay the same).
    pub(crate) fn refresh_lyric_file_list(&mut self) {
        if self.lyric_files.listed_for == self.lyrics_revision {
            return;
        }
        let attached = self.lyrics_attached.get(&self.play_path);
        let list = self.lyrics_candidates.iter().enumerate().map(|(i, c)| {
            let assigned = !c.embedded && attached.is_some_and(|a| a.iter().any(|f| same_file(Path::new(f), &c.path)));
            LyricFile {
                name: file_name(&c.path),
                path: c.path.clone(),
                kind: match (c.embedded, assigned) {
                    (true, _) => LyricFileKind::Tags,
                    (_, true) => LyricFileKind::Assigned,
                    _ => LyricFileKind::Found,
                },
                in_use: self.selected_lyrics_index == Some(i),
                usable: usable(c),
            }
        });
        self.lyric_files.list = list.collect();
        self.lyric_files.listed_for = self.lyrics_revision;
    }
}

#[cfg(test)]
#[path = "tests/test_lyric_choice.rs"]
mod tests;
