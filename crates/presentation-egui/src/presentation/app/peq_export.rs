//! Export of the parametric EQ as an Equalizer APO text file (the format
//! [`GuiApp::import_autoeq_text`] reads). The graphic EQ has no counterpart there that keeps
//! its exact shape, so it is not exported; the toast says so when it is on.

use std::path::{Path, PathBuf};

use eframe::egui;
use lrc_player_application::infrastructure::audio::engine::{write_apo, PeqSide};

use super::GuiApp;

/// What the "save as" worker did: `None` = cancelled.
pub(crate) type PeqExportResult = Option<PeqExport>;

pub(crate) struct PeqExport {
    path: PathBuf,
    result: Result<(), String>,
    /// The graphic EQ was on, so the file is not all that is heard.
    without_graphic: bool,
}

impl PeqExport {
    fn write(path: PathBuf, text: &str, without_graphic: bool) -> Self {
        let result = std::fs::write(&path, text).map_err(|e| e.to_string());
        Self { path, result, without_graphic }
    }
}

/// `name` as a file name on every OS.
pub(super) fn file_name(name: &str, extension: &str) -> String {
    let safe: String = name.chars().map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect();
    format!("{}.{extension}", safe.trim().trim_end_matches('.'))
}

impl GuiApp {
    /// File content for the PEQ in use; `None` when it has neither filters nor a preamp.
    fn peq_export_text(&self) -> Option<String> {
        let empty = [PeqSide::Left, PeqSide::Right].iter().all(|&side| {
            let (preamp_db, filters) = self.peq.channel_ref(side);
            preamp_db == 0.0 && filters.is_empty()
        });
        (!empty).then(|| write_apo(&self.peq))
    }

    /// Opens the native "save as" dialog on a worker thread; the PEQ as it is now is written
    /// there too.
    pub(crate) fn pick_peq_export(&mut self, ctx: &egui::Context) {
        if self.peq_export.is_some() {
            return;
        }
        let tr = self.tr();
        let Some(text) = self.peq_export_text() else {
            self.toast_info(tr.t("toast.peq_export_empty").to_owned());
            return;
        };
        let without_graphic = self.eq.enabled;
        let title = tr.t("peq.export_title");
        let filter_name = tr.t("peq.file_filter");
        let name = file_name(self.eq_preset_library().active().map_or("ParametricEQ", |p| p.name.as_str()), "txt");
        let (tx, rx) = crossbeam_channel::bounded(1);
        let wake = ctx.clone();
        let spawned = std::thread::Builder::new().name("peq-export".into()).spawn(move || {
            // Same arrangement as the import (`audio_quality.rs`).
            let done = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()
                .and_then(|rt| {
                    rt.block_on(
                        rfd::AsyncFileDialog::new()
                            .set_title(title)
                            .add_filter(filter_name, &["txt"])
                            .set_file_name(name)
                            .save_file(),
                    )
                })
                .map(|h| PeqExport::write(h.path().to_path_buf(), &text, without_graphic));
            let _ = tx.send(done);
            wake.request_repaint();
        });
        if spawned.is_ok() {
            self.peq_export = Some(rx);
        }
    }

    pub(crate) fn poll_peq_export(&mut self) {
        let Some(rx) = &self.peq_export else { return };
        let done = match rx.try_recv() {
            Ok(done) => done,
            Err(crossbeam_channel::TryRecvError::Empty) => return,
            Err(crossbeam_channel::TryRecvError::Disconnected) => None,
        };
        self.peq_export = None;
        if let Some(export) = done {
            self.toast_peq_export(export);
        }
    }

    fn toast_peq_export(&mut self, export: PeqExport) {
        let tr = self.tr();
        let name = export.path.file_name().unwrap_or(Path::new("").as_os_str()).to_string_lossy();
        match export.result {
            Ok(()) if export.without_graphic => self.toast_success(tr.f("toast.peq_exported_no_graphic", &[&name])),
            Ok(()) => self.toast_success(tr.f("toast.peq_exported", &[&name])),
            Err(err) => self.toast_error(tr.f("toast.peq_export_failed", &[&name, &err])),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::app::tests::test_app;
    use lrc_player_application::infrastructure::audio::engine::{
        EqSettings, FilterKind, ParametricEq, PeqChannel, PeqChannelMode, PeqFilter,
    };

    fn last_toast(app: &GuiApp) -> String {
        app.ui.last_toast.as_ref().map(|t| t.0.clone()).unwrap_or_default()
    }

    /// Export, change everything, import: the same L / R settings are back.
    #[test]
    fn an_exported_file_imports_as_the_same_eq() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        app.pick_peq_export(&ctx);
        assert!(app.peq_export.is_none(), "nothing to export: no dialog");
        assert!(last_toast(&app).contains("ありません"));

        let pk = |freq_hz, gain_db| PeqFilter { kind: FilterKind::Peak, freq_hz, gain_db, q: 1.41 };
        let lr = ParametricEq {
            enabled: true,
            preamp_db: -4.3,
            filters: vec![pk(105.5, 4.3), pk(3_210.0, -2.7)],
            channel_mode: PeqChannelMode::Separate,
            right: PeqChannel { preamp_db: -1.5, filters: Vec::new() },
        };
        app.set_parametric_eq(lr.clone());
        let path = dir.path().join("out.txt");
        let text = app.peq_export_text().unwrap();
        app.toast_peq_export(PeqExport::write(path.clone(), &text, app.eq.enabled));
        let toast = last_toast(&app);
        assert!(toast.contains("out.txt") && !toast.contains("グラフィック"), "{toast}");

        app.set_eq(EqSettings { enabled: true, ..Default::default() });
        app.toast_peq_export(PeqExport::write(path.clone(), &text, app.eq.enabled));
        assert!(last_toast(&app).contains("グラフィック EQ は含まれません"), "{}", last_toast(&app));

        app.set_parametric_eq(ParametricEq::default());
        assert!(app.import_autoeq_text(&std::fs::read_to_string(&path).unwrap()));
        assert_eq!(app.peq, lr);

        app.toast_peq_export(PeqExport::write(dir.path().join("no/such/dir.txt"), &text, false));
        assert!(last_toast(&app).contains("書き出せませんでした"));
    }

    /// Only a preamp, shared or the same on both separate sides: still a complete file.
    #[test]
    fn an_exported_preamp_without_filters_imports_again() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        for channel_mode in [PeqChannelMode::Linked, PeqChannelMode::Separate] {
            let right = PeqChannel { preamp_db: -4.5, filters: Vec::new() };
            app.set_parametric_eq(ParametricEq { enabled: true, preamp_db: -4.5, channel_mode, right, ..Default::default() });
            let text = app.peq_export_text().unwrap();
            app.set_parametric_eq(ParametricEq::default());
            assert!(app.import_autoeq_text(&text), "{text}");
            assert_eq!((app.peq.preamp_db, app.peq.filters.len()), (-4.5, 0), "{text}");
        }
    }

    #[test]
    fn preset_names_become_file_names() {
        assert_eq!(file_name("HD 600", "txt"), "HD 600.txt");
        assert_eq!(file_name("L/R: \"夜\"?", "m3u8"), "L_R_ _夜__.m3u8");
        assert_eq!(file_name("v1.", "txt"), "v1.txt");
    }
}
