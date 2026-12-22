//! Playlists as M3U / M3U8 files: import (file dialog or files dropped on the window) and
//! export. Dialogs, file checks and writing run on worker threads, as the files can be on a
//! slow or missing network drive; the logic is in `application::usecases::playlist_files`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crossbeam_channel::{Receiver, TryRecvError};
use eframe::egui::{self, FontId, Id, Ui};
use lrc_player_application::usecases::playlist_files::{
    export_playlist, free_playlist_name, import_playlist, M3uTrack, M3uWriteError, PlaylistImport,
};

use super::{native_dialog, peq_export::file_name, playlists, GuiApp};
use crate::presentation::ui::{
    actions::PlaylistImportSummary,
    format::format_count,
    i18n::Tr,
    theme,
    views::settings::middle_ellipsis,
    widgets::{dialog, dialog_text, DialogButton, DialogResult, DialogSpec, ToastKind},
    UiAction,
};

/// (both cases: some file dialogs compare extensions exactly)
const IMPORT_EXTENSIONS: &[&str] = &["m3u8", "m3u", "M3U8", "M3U"];

pub(crate) fn is_playlist_file(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("m3u8") || e.eq_ignore_ascii_case("m3u"))
}

/// A playlist file and what was read from it.
type ReadPlaylist = (PathBuf, Result<PlaylistImport, String>);

pub(crate) enum PlaylistImportJob {
    /// The file dialog is open (empty answer = cancelled).
    Choosing(Receiver<Vec<PathBuf>>),
    Reading { rx: Receiver<Vec<ReadPlaylist>>, cancel: Arc<AtomicBool> },
}

pub(crate) struct PlaylistExport {
    id: String,
    path: PathBuf,
    tracks: usize,
    result: Result<(), M3uWriteError>,
}

/// `path` with an extension that says what it is. A name the user did not see (and was not
/// asked about) never replaces a file.
fn with_playlist_extension(path: PathBuf) -> PathBuf {
    if is_playlist_file(&path) {
        return path;
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    (1u32..)
        .map(|n| path.with_file_name(if n == 1 { format!("{name}.m3u8") } else { format!("{name} ({n}).m3u8") }))
        .find(|p| !p.exists())
        .unwrap_or(path)
}

fn short_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

impl GuiApp {
    // ---- import ----

    /// Opens the file dialog; the chosen playlists are read afterwards.
    pub(crate) fn pick_playlist_import(&mut self, ctx: &egui::Context) {
        if self.ui.playlist_import.is_some() {
            return;
        }
        let tr = self.tr();
        let (title, filter) = (tr.t("playlist.import_title"), tr.t("playlist.import_filter"));
        let (tx, rx) = crossbeam_channel::bounded(1);
        let wake = ctx.clone();
        let spawned = std::thread::Builder::new().name("playlist-picker".into()).spawn(move || {
            let _ = tx.send(native_dialog::pick_files(title, &[(filter, IMPORT_EXTENSIONS)]));
            wake.request_repaint();
        });
        if spawned.is_ok() {
            self.ui.playlist_import = Some(PlaylistImportJob::Choosing(rx));
        }
    }

    /// Whether playlist files are being read (not while the file dialog is open).
    pub(crate) fn playlist_import_reading(&self) -> bool {
        matches!(self.ui.playlist_import, Some(PlaylistImportJob::Reading { .. }))
    }

    /// Reads playlist files on a worker thread; each becomes a new playlist.
    pub(crate) fn start_playlist_import(&mut self, ctx: &egui::Context, files: Vec<PathBuf>) {
        if self.ui.playlist_import.is_some() {
            self.toast_info(self.tr().t("toast.playlist_import_busy").to_owned());
            return;
        }
        let rows = self.library.rows.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelled = cancel.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        let wake = ctx.clone();
        let spawned = std::thread::Builder::new().name("playlist-import".into()).spawn(move || {
            let library: Vec<String> = rows.iter().map(|r| r.path.to_string_lossy().into_owned()).collect();
            let mut read = Vec::new();
            for file in files {
                match import_playlist(&file, &library, &cancelled) {
                    Ok(Some(import)) => read.push((file, Ok(import))),
                    Ok(None) => return,
                    Err(err) => read.push((file, Err(format!("{:#}", err.root_cause())))),
                }
            }
            let _ = tx.send(read);
            wake.request_repaint();
        });
        if spawned.is_ok() {
            self.ui.playlist_import = Some(PlaylistImportJob::Reading { rx, cancel });
        }
    }

    /// Gives up at once, also when the worker still waits for a drive.
    pub(crate) fn cancel_playlist_import(&mut self) {
        if let Some(PlaylistImportJob::Reading { cancel, .. }) = &self.ui.playlist_import {
            cancel.store(true, Ordering::Relaxed);
            self.ui.playlist_import = None;
        }
    }

    pub(crate) fn poll_playlist_files(&mut self, ctx: &egui::Context) {
        match &self.ui.playlist_import {
            Some(PlaylistImportJob::Choosing(rx)) => {
                let files = match rx.try_recv() {
                    Err(TryRecvError::Empty) => None,
                    answer => Some(answer.unwrap_or_default()),
                };
                if let Some(files) = files {
                    self.ui.playlist_import = None;
                    if !files.is_empty() {
                        self.start_playlist_import(ctx, files);
                    }
                }
            }
            Some(PlaylistImportJob::Reading { rx, .. }) => {
                let read = match rx.try_recv() {
                    Err(TryRecvError::Empty) => None,
                    answer => Some(answer.unwrap_or_default()),
                };
                if let Some(read) = read {
                    self.ui.playlist_import = None;
                    for (file, result) in read {
                        self.add_imported_playlist(&file, result);
                    }
                }
            }
            None => {}
        }
        if let Some(rx) = &self.ui.playlist_export {
            let done = match rx.try_recv() {
                Err(TryRecvError::Empty) => return,
                answer => answer.unwrap_or_default(),
            };
            self.ui.playlist_export = None;
            if let Some(done) = done {
                self.toast_playlist_export(done);
            }
        }
    }

    fn add_imported_playlist(&mut self, file: &Path, result: Result<PlaylistImport, String>) {
        let tr = self.tr();
        let file = short_name(file);
        let import = match result {
            Ok(import) => import,
            Err(err) => return self.toast_error(tr.f("toast.playlist_import_failed", &[&file, &err])),
        };
        let added = import.tracks.len();
        let mut summary = PlaylistImportSummary {
            name: file,
            playlist_id: None,
            added,
            missing: import.missing,
            streams: import.streams,
            unsupported: import.unsupported,
            duplicates: import.duplicates,
        };
        if added > 0 {
            let taken = |name: &str| playlists::validate_name(&self.playlists, name, None).is_err();
            let name = free_playlist_name(&import.name, tr.t("playlist.default_name"), taken);
            match self.add_playlist(&name, import.tracks) {
                Ok(id) => (summary.name, summary.playlist_id) = (name, Some(id)),
                Err(err) => return self.toast_error(tr.f("toast.playlist_import_failed", &[&summary.name, &tr.t(err.key())])),
            }
        }
        let left_out = summary.left_out();
        match (summary.playlist_id.clone(), left_out) {
            (None, 0) => self.toast_warning(tr.f("toast.playlist_import_empty", &[&summary.name])),
            (Some(id), 0) => {
                let text = tr.f("toast.playlist_imported", &[&summary.name, &format_count(added)]);
                self.toast_with_action(ToastKind::Success, text, tr.t("playlist.open"), UiAction::OpenPlaylist(id));
            }
            (id, _) => {
                let text = match id {
                    Some(_) => tr.f("toast.playlist_imported_part", &[&summary.name, &format_count(added), &format_count(left_out)]),
                    None => tr.f("toast.playlist_import_none", &[&summary.name, &format_count(left_out)]),
                };
                self.toast_with_action(ToastKind::Warning, text, tr.t("playlist.import_details"), UiAction::ShowPlaylistImport(Arc::new(summary)));
            }
        }
    }

    /// What an import left out; returns whether the dialog stays open.
    pub(crate) fn playlist_import_dialog(&mut self, ctx: &egui::Context, summary: &PlaylistImportSummary, tr: Tr, actions: &mut Vec<UiAction>) -> bool {
        let spec = DialogSpec {
            id: Id::new("playlist_import_modal"),
            title: tr.t("playlist.import_result"),
            width: 480.0,
            confirm: DialogButton::primary(tr.t("dialog.close")),
            cancel: None,
            extra: summary.playlist_id.as_ref().map(|_| DialogButton::secondary(None, tr.t("playlist.open"))),
        };
        let result = dialog(ctx, &spec, |ui, _| {
            dialog_text(ui, &tr.f("playlist.import_added", &[&summary.name, &format_count(summary.added)]));
            for (key, count) in [
                ("playlist.import_duplicates", summary.duplicates),
                ("playlist.import_streams", summary.streams),
                ("playlist.import_unsupported", summary.unsupported),
                ("playlist.import_missing", summary.missing.len()),
            ] {
                if count > 0 {
                    dialog_text(ui, &tr.f(key, &[&format_count(count)]));
                }
            }
            missing_list(ui, &summary.missing);
            true
        });
        if result == DialogResult::Extra {
            actions.extend(summary.playlist_id.clone().map(UiAction::OpenPlaylist));
        }
        result == DialogResult::Open
    }

    // ---- export ----

    fn export_tracks(&self, tracks: &[String]) -> Vec<M3uTrack> {
        let text = |s: String| Some(s).filter(|s| !s.is_empty());
        tracks
            .iter()
            .map(|path| {
                let row = self.library.display_row(path);
                M3uTrack { path: path.clone(), artist: text(row.artist), title: text(row.title), duration_ms: row.duration_ms }
            })
            .collect()
    }

    /// Opens "save as" for a playlist on a worker thread, which also writes the file.
    pub(crate) fn pick_playlist_export(&mut self, ctx: &egui::Context, id: &str) {
        if self.ui.playlist_export.is_some() {
            return;
        }
        let Some(list) = self.playlist_index(id).map(|i| &self.playlists[i]).filter(|l| !l.tracks.is_empty()) else { return };
        let tr = self.tr();
        let name = playlists::display_name(list, &tr).to_owned();
        let tracks = self.export_tracks(&list.tracks);
        let id = id.to_owned();
        let (title, utf8, shift_jis) = (tr.t("playlist.export_title"), tr.t("playlist.export_m3u8"), tr.t("playlist.export_m3u"));
        let (tx, rx) = crossbeam_channel::bounded(1);
        let wake = ctx.clone();
        let spawned = std::thread::Builder::new().name("playlist-export".into()).spawn(move || {
            let path = native_dialog::save_file(title, &[(utf8, &["m3u8"]), (shift_jis, &["m3u"])], &file_name(&name, "m3u8"));
            let _ = tx.send(path.map(|path| PlaylistExport::write(id, &name, path, &tracks)));
            wake.request_repaint();
        });
        if spawned.is_ok() {
            self.ui.playlist_export = Some(rx);
        }
    }

    fn toast_playlist_export(&mut self, done: PlaylistExport) {
        let tr = self.tr();
        let file = short_name(&done.path);
        match done.result {
            Ok(()) => {
                let text = tr.f("toast.playlist_exported", &[&file, &format_count(done.tracks)]);
                self.toast_with_action(ToastKind::Success, text, tr.t("menu.open_folder"), UiAction::OpenContainingFolder(done.path));
            }
            Err(M3uWriteError::NotInShiftJis { path }) => {
                let text = tr.f("toast.playlist_export_shift_jis", &[&short_name(Path::new(&path))]);
                self.toast_with_action(ToastKind::Error, text, tr.t("playlist.export"), UiAction::ExportPlaylist(done.id));
            }
            Err(M3uWriteError::LineBreak { path }) => {
                self.toast_error(tr.f("toast.playlist_export_line_break", &[&short_name(Path::new(&path)).replace(['\n', '\r'], " ")]));
            }
            Err(M3uWriteError::Io(err)) => self.toast_error(tr.f("toast.playlist_export_failed", &[&file, &err.root_cause()])),
        }
    }
}

impl PlaylistExport {
    fn write(id: String, name: &str, path: PathBuf, tracks: &[M3uTrack]) -> Self {
        let path = with_playlist_extension(path);
        let result = export_playlist(&path, name, tracks);
        Self { id, path, tracks: tracks.len(), result }
    }
}

/// The entries as they are in the playlist file, one per line; the full text on hover.
fn missing_list(ui: &mut Ui, missing: &[String]) {
    if missing.is_empty() {
        return;
    }
    let pal = theme::palette(ui);
    let font = FontId::proportional(12.0);
    egui::Frame::new().fill(pal.input_bg).corner_radius(theme::radius::MD).inner_margin(8).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        egui::ScrollArea::vertical().max_height(150.0).auto_shrink([false, true]).show_rows(ui, 16.0, missing.len(), |ui, rows| {
            for entry in &missing[rows] {
                let (shown, cut) = middle_ellipsis(ui, entry, &font, ui.available_width() - 12.0);
                let label = ui.label(egui::RichText::new(shown).font(font.clone()).color(pal.text));
                if cut {
                    label.on_hover_text(entry);
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::app::{tests::test_app, Modal};
    use std::time::{Duration, Instant};

    fn last_toast(app: &GuiApp) -> String {
        app.ui.last_toast.as_ref().map(|t| t.0.clone()).unwrap_or_default()
    }

    fn wait(ctx: &egui::Context, app: &mut GuiApp) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.ui.playlist_import.is_some() || app.ui.playlist_export.is_some() {
            assert!(Instant::now() < deadline);
            app.poll_playlist_files(ctx);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Empty files with these names in `dir`; returns their paths.
    fn tracks(dir: &Path, names: &[&str]) -> Vec<String> {
        names
            .iter()
            .map(|n| {
                let path = dir.join(n);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, b"").unwrap();
                path.to_string_lossy().into_owned()
            })
            .collect()
    }

    #[test]
    fn an_exported_playlist_imports_as_the_same_list() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        let files = tracks(dir.path(), &["music/b.flac", "music/夜の灯台.mp3", "other/a #1.wav"]);
        app.set_favorite(files.clone(), true);
        let favorites = app.playlists[0].id.clone();
        for ext in ["m3u8", "m3u"] {
            let list = app.export_tracks(&app.playlists[0].tracks);
            let path = dir.path().join(format!("lists/{ext}/out.{ext}"));
            app.toast_playlist_export(PlaylistExport::write(favorites.clone(), "お気に入り", path.clone(), &list));
            assert!(last_toast(&app).contains(&format!("out.{ext}")), "{}", last_toast(&app));

            app.start_playlist_import(&ctx, vec![path]);
            assert!(app.playlist_import_reading());
            wait(&ctx, &mut app);
            let imported = app.playlists.last().unwrap();
            assert_eq!(imported.tracks, files);
            assert!(last_toast(&app).contains(&imported.name), "{}", last_toast(&app));
        }
        let names: Vec<&str> = app.playlists[1..].iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["お気に入り", "お気に入り (2)"]);
    }

    #[test]
    fn what_an_import_left_out_is_told() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        let files = tracks(dir.path(), &["a.flac", "notes.txt"]);
        let list = dir.path().join("favorite.m3u8");
        std::fs::write(&list, "a.flac\ngone/b.flac\na.flac\nhttp://radio.example/x\nnotes.txt\n").unwrap();
        let only_missing = dir.path().join("gone.m3u8");
        std::fs::write(&only_missing, "x.flac\n").unwrap();
        let empty = dir.path().join("empty.m3u");
        std::fs::write(&empty, "#EXTM3U\n").unwrap();

        app.start_playlist_import(&ctx, vec![list]);
        wait(&ctx, &mut app);
        let imported = app.playlists.last().unwrap().clone();
        assert_eq!((imported.name.as_str(), &imported.tracks), ("favorite (2)", &files[..1].to_vec()), "the name of the favourites is taken");
        assert!(last_toast(&app).contains("4"), "{}", last_toast(&app));
        let summary = PlaylistImportSummary {
            name: imported.name,
            playlist_id: Some(imported.id),
            added: 1,
            missing: vec!["gone/b.flac".into()],
            streams: 1,
            unsupported: 1,
            duplicates: 1,
        };
        app.dispatch(&ctx, UiAction::ShowPlaylistImport(Arc::new(summary.clone())));
        assert_eq!(app.ui.modal, Some(Modal::PlaylistImport(Arc::new(summary))));

        let before = app.playlists.len();
        for (file, toast) in [(only_missing, "追加できる曲がありません"), (empty, "曲がありません"), (dir.path().join("no.m3u8"), "読み込めませんでした")] {
            app.start_playlist_import(&ctx, vec![file]);
            wait(&ctx, &mut app);
            assert!(last_toast(&app).contains(toast), "{}", last_toast(&app));
        }
        assert_eq!(app.playlists.len(), before, "no empty playlist is made");
    }

    #[test]
    fn a_cancelled_import_adds_nothing_and_another_can_start() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        let (tx, rx) = crossbeam_channel::bounded(1);
        let cancel = Arc::new(AtomicBool::new(false));
        app.ui.playlist_import = Some(PlaylistImportJob::Reading { rx, cancel: cancel.clone() });
        app.start_playlist_import(&ctx, vec![dir.path().join("x.m3u8")]);
        assert!(last_toast(&app).contains("読み込んでいます"), "one at a time: {}", last_toast(&app));
        app.dispatch(&ctx, UiAction::CancelPlaylistImport);
        assert!(cancel.load(Ordering::Relaxed) && app.ui.playlist_import.is_none());
        assert!(tx.send(Vec::new()).is_err());
        assert_eq!(app.playlists.len(), 1);
    }

    #[test]
    fn m3u_refuses_what_shift_jis_does_not_have() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        let files = tracks(dir.path(), &["밤.flac"]);
        let id = app.create_playlist("K", files).unwrap();
        let list = app.export_tracks(&app.playlists[1].tracks);
        let path = dir.path().join("k.m3u");
        app.toast_playlist_export(PlaylistExport::write(id, "K", path.clone(), &list));
        assert!(last_toast(&app).contains(".m3u8") && last_toast(&app).contains("밤.flac"), "{}", last_toast(&app));
        assert!(!path.exists());
    }

    #[test]
    fn a_name_without_a_playlist_extension_gets_one_and_replaces_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        assert_eq!(with_playlist_extension(path("a.M3U")), path("a.M3U"));
        assert_eq!(with_playlist_extension(path("vol. 1")), path("vol. 1.m3u8"));
        std::fs::write(path("vol. 1.m3u8"), b"").unwrap();
        assert_eq!(with_playlist_extension(path("vol. 1")), path("vol. 1 (2).m3u8"));
    }

    /// A playlist dropped on the window is imported; music dropped with it is queued.
    #[test]
    fn dropped_playlists_are_imported() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        let files = tracks(dir.path(), &["a.flac", "b.flac"]);
        let list = dir.path().join("Road.M3U8");
        std::fs::write(&list, "a.flac\n").unwrap();
        app.dispatch(&ctx, UiAction::DropFiles(vec![list, files[1].clone().into()]));
        wait(&ctx, &mut app);
        assert_eq!((app.playlists[1].name.as_str(), &app.playlists[1].tracks), ("Road", &files[..1].to_vec()));
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.queue.is_empty() && Instant::now() < deadline {
            app.poll_dropped();
        }
        assert_eq!(app.queue, files[1..]);
    }
}
