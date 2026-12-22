//! The diagnostic report: collects what goes into it, asks where to save it and writes it on a
//! worker thread. The text and the removal of private data are in
//! `application::usecases::diagnostic_report`. Nothing is sent anywhere.

use std::path::{Path, PathBuf};

use eframe::egui::{self, Id, Key, Modifiers};
use lrc_player_application::config::Config;
use lrc_player_application::dto::EqDto;
use lrc_player_application::infrastructure::persistence::write_atomic;
use lrc_player_application::usecases::diagnostic_report::{build_report, read_tail, ReportInput, ReportItem, CRASH_TAIL_BYTES, LOG_TAIL_BYTES};
use lrc_player_application::usecases::redact::KnownNames;

use super::{native_dialog, playback::eq_to_dto, playlists, system_info, GuiApp, Modal};
use crate::presentation::ui::{
    i18n::Tr,
    theme,
    views::signal_path::signal_items,
    widgets::{dialog, dialog_text, toggle_switch, DialogButton, DialogResult, DialogSpec, ToastKind},
    UiAction,
};

/// Where the binary writes its log.
#[derive(Debug, Clone, Default)]
pub struct LogFiles {
    /// Oldest first: the log before the last rotation and the current one.
    pub logs: Vec<PathBuf>,
    pub crash: PathBuf,
}

impl LogFiles {
    /// The end of the log, over the rotation.
    fn log(&self) -> Option<String> {
        let mut text: Option<String> = None;
        for path in self.logs.iter().rev() {
            let room = LOG_TAIL_BYTES.saturating_sub(text.as_ref().map_or(0, String::len));
            if room == 0 {
                break;
            }
            if let Some(before) = read_tail(path, room) {
                text = Some(before + text.as_deref().unwrap_or_default());
            }
        }
        text
    }
}

/// Everything the app itself knows for a report; the rest is read by the worker.
struct ReportData {
    include_private: bool,
    output: Vec<ReportItem>,
    signal_path: Vec<ReportItem>,
    underruns: Option<u64>,
    volume: f32,
    muted: bool,
    eq: EqDto,
    config: Config,
    counts: Vec<(String, usize)>,
    /// Without the names of the user and the computer.
    known: KnownNames,
    logs: LogFiles,
}

impl ReportData {
    fn text(mut self) -> String {
        self.known.users = system_info::user_names();
        self.known.computers = system_info::computer_names();
        let (date, time) = system_info::date_and_time();
        let input = ReportInput {
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            os: system_info::os(),
            arch: system_info::arch(),
            created: format!("{date} {time}"),
            output: self.output,
            signal_path: self.signal_path,
            underruns: self.underruns,
            volume: self.volume,
            muted: self.muted,
            eq: &self.eq,
            config: &self.config,
            counts: self.counts,
            log: self.logs.log(),
            crash_log: read_tail(&self.logs.crash, CRASH_TAIL_BYTES),
            known: self.known,
        };
        build_report(&input, self.include_private, self.config.language)
    }

    fn write(self, path: PathBuf) -> SavedReport {
        let result = write_atomic(&path, self.text().as_bytes()).map_err(|e| format!("{e:#}"));
        SavedReport { path, result }
    }
}

pub(crate) struct SavedReport {
    path: PathBuf,
    result: Result<(), String>,
}

impl GuiApp {
    /// The log files a report quotes.
    pub fn with_log_files(mut self, logs: LogFiles) -> Self {
        self.log_files = logs;
        self
    }

    fn report_data(&self, include_private: bool) -> ReportData {
        let tr = self.tr();
        let item = |label: &'static str, value: String| (tr.t(label).to_owned(), value);
        let snapshot = self.engine_snapshot.as_ref();
        let mut output = Vec::new();
        if let Some(d) = snapshot.and_then(|s| s.device.as_ref()) {
            output.push(item("report.device", d.name.clone()));
            output.push(item("report.format", format!("{} Hz, {} ch, {}", d.sample_rate, d.channels, d.sample_format)));
            let mode = match (d.exclusive, d.system_effects_bypassed) {
                (true, _) => "signal.exclusive",
                (false, true) => "signal.shared_raw",
                (false, false) => "signal.shared",
            };
            output.push(item("report.mode", tr.t(mode).to_owned()));
            let buffer = d.buffer_frames.map_or_else(|| tr.t("report.default").to_owned(), |f| f.to_string());
            output.push(item("report.buffer", buffer));
            if let Some(bits) = d.physical_bits {
                output.push(item("report.physical", format!("{bits} bit")));
            }
            if let Some(frames) = d.presentation_latency_frames {
                output.push(item("report.latency", frames.to_string()));
            }
            if let Some(reason) = self.exclusive_unavailable_reason() {
                output.push(item("report.no_exclusive", reason.to_owned()));
            }
        }
        let mut signal_path = self.signal_path().map(|s| signal_items(s, tr)).unwrap_or_default();
        if self.eq_compare_blind() {
            signal_path.push(item("settings.signal_path", tr.t("signal.hidden_blind").to_owned()));
        } else if self.eq_compare.is_some() && !signal_path.is_empty() {
            // The EQ stages are those of the comparison, not of the settings below.
            signal_path.push(item("report.comparing", tr.t("signal.on").to_owned()));
        }

        let presets = self.eq_preset_library();
        let named = self.playlists.iter().filter(|p| !playlists::is_favorite(p));
        let count = |label: &'static str, n: usize| (tr.t(label).to_owned(), n);
        let counts = vec![
            count("report.tracks", self.library.rows.len()),
            count("nav.albums", self.library.albums.len()),
            count("nav.playlists", named.clone().count()),
            count("report.playlist_tracks", named.clone().map(|p| p.tracks.len()).sum()),
            count("playlist.favorite", self.favorites.len()),
            count("report.queue", self.queue.len()),
            count("report.music_folders", self.scan_targets.len()),
            count("report.lyrics_folders", self.scan_lrc_targets.len()),
            count("report.eq_presets", presets.presets.len()),
        ];

        let mut private: Vec<String> = [&self.play_title, &self.play_artist, &self.play_album].into_iter().flatten().cloned().collect();
        if !self.play_path.is_empty() {
            private.push(self.current_title());
        }
        private.extend(named.map(|p| p.name.clone()));
        private.extend(presets.presets.iter().map(|p| p.name.clone()));
        let curves = [&self.auto_eq.target, &self.auto_eq.source, &self.auto_eq.source_r];
        private.extend(curves.into_iter().flatten().map(|c| c.name.clone()));
        let mut devices = self.device_names.clone();
        devices.extend(snapshot.and_then(|s| s.device.as_ref()).map(|d| d.name.clone()));
        devices.extend([&self.preferred_output_device, &self.active_output_device].into_iter().flatten().cloned());
        devices.extend(self.config.device_settings.keys().cloned());
        devices.extend(presets.device_eq.assignments.keys().cloned());

        ReportData {
            include_private,
            output,
            signal_path,
            underruns: snapshot.map(|s| s.underruns),
            volume: self.volume,
            muted: self.muted,
            eq: eq_to_dto(&self.eq),
            config: self.config.clone(),
            counts,
            known: KnownNames { private, devices, ..Default::default() },
            logs: self.log_files.clone(),
        }
    }

    pub(crate) fn report_running(&self) -> bool {
        self.report_job.is_some()
    }

    /// Asks where to save the report and writes it, on a worker thread.
    fn save_report(&mut self, ctx: &egui::Context, include_private: bool) {
        if self.report_running() {
            return;
        }
        let tr = self.tr();
        let (title, filter) = (tr.t("report.title"), tr.t("report.file_filter"));
        let data = self.report_data(include_private);
        let (tx, rx) = crossbeam_channel::bounded(1);
        let wake = ctx.clone();
        let spawned = std::thread::Builder::new().name("report".into()).spawn(move || {
            let name = format!("LRC_Player_report_{}.txt", system_info::date_and_time().0);
            let path = native_dialog::save_file(title, &[(filter, &["txt"])], &name);
            let _ = tx.send(path.map(|path| data.write(path)));
            wake.request_repaint();
        });
        if spawned.is_ok() {
            self.report_job = Some(rx);
        }
    }

    pub(crate) fn poll_report(&mut self) {
        let Some(rx) = &self.report_job else { return };
        let saved = match rx.try_recv() {
            Ok(saved) => saved,
            Err(crossbeam_channel::TryRecvError::Empty) => return,
            Err(crossbeam_channel::TryRecvError::Disconnected) => None,
        };
        self.report_job = None;
        if let Some(saved) = saved {
            self.toast_report(saved);
        }
    }

    fn toast_report(&mut self, saved: SavedReport) {
        let tr = self.tr();
        let name = saved.path.file_name().unwrap_or(Path::new("").as_os_str()).to_string_lossy().into_owned();
        match saved.result {
            Ok(()) => {
                let open = UiAction::OpenContainingFolder(saved.path);
                self.toast_with_action(ToastKind::Success, tr.f("toast.report_saved", &[&name]), tr.t("menu.open_folder"), open);
            }
            Err(err) => self.toast_error(tr.f("toast.report_failed", &[&name, &err])),
        }
    }

    /// The question before a report is made; returns the dialog as it stays open.
    pub(crate) fn report_modal_ui(&mut self, ctx: &egui::Context, mut include_private: bool, tr: Tr) -> Option<Modal> {
        let spec = DialogSpec {
            id: Id::new("report_modal"),
            title: tr.t("report.title"),
            width: 460.0,
            confirm: DialogButton::primary(tr.t("report.save")),
            cancel: Some(tr.t("dialog.cancel")),
            extra: None,
        };
        let result = dialog(ctx, &spec, |ui, _| {
            dialog_text(ui, tr.t("report.body"));
            dialog_text(ui, tr.t("report.not_sent"));
            ui.add_space(theme::space::SM);
            ui.horizontal(|ui| {
                let switch = toggle_switch(ui, &mut include_private);
                // Enter on the switch must not also save.
                if switch.has_focus() {
                    ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
                }
                ui.add(egui::Label::new(tr.t("report.include_private")).wrap());
            });
            let pal = theme::palette(ui);
            let (note, color) = if include_private { ("report.private_shown", pal.warning) } else { ("report.private_hidden", pal.text_muted) };
            ui.add(egui::Label::new(egui::RichText::new(tr.t(note)).size(12.0).color(color)).wrap());
            true
        });
        match result {
            DialogResult::Confirm => {
                self.save_report(ctx, include_private);
                None
            }
            DialogResult::Cancel => None,
            _ => Some(Modal::Report { include_private }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::app::tests::test_app;
    use lrc_player_application::config::Language;
    use lrc_player_application::infrastructure::audio::engine::{ChannelTools, DeviceInfo, EngineSnapshot, EngineState, SignalPath};

    fn signal(device: &DeviceInfo) -> SignalPath {
        SignalPath {
            codec: "flac".into(),
            source_rate: 44_100,
            source_bits: Some(16),
            source_channels: 2,
            resampled: true,
            resampler: None,
            channels_mapped: false,
            output: device.clone(),
            eq: true,
            parametric_eq: false,
            crossfeed: None,
            channel_tools: Some(ChannelTools { invert_left: true, ..Default::default() }),
            low_volume: None,
            normalization_db: -3.0,
            normalization_source: Default::default(),
            headroom_db: 0.0,
            volume: 0.5,
            volume_active: true,
            limiter_engaged: false,
            bit_perfect: false,
        }
    }

    /// An app that plays a track, with private names everywhere they can be.
    fn busy_app(ctx: &egui::Context, dir: &Path) -> GuiApp {
        let mut app = test_app(ctx, dir, false);
        let device = DeviceInfo { name: "Studio DAC".into(), sample_rate: 48_000, channels: 2, sample_format: "F32".into(), ..Default::default() };
        app.play_path = "/home/hanako/音楽/秘密の歌手/ひみつの曲.flac".into();
        (app.play_title, app.play_artist) = (Some("Secret Song".into()), Some("Secret Singer".into()));
        app.scan_targets = vec!["/home/hanako/音楽".into()];
        app.create_playlist("Secret List", vec![app.play_path.clone()]).unwrap();
        app.save_eq_preset("Secret Preset");
        app.engine_snapshot = Some(EngineSnapshot {
            state: EngineState::Playing,
            path: None,
            position_ms: 0,
            duration_ms: None,
            signal: Some(signal(&device)),
            device: Some(device),
            underruns: 7,
            volume: 0.5,
            muted: false,
        });
        std::fs::write(dir.join("log.1"), "2026-12-21T10:00:00.000000Z  WARN lrc_player: an older line\n").unwrap();
        std::fs::write(
            dir.join("log"),
            "2026-12-22T10:00:00.000000Z  WARN lrc_player: cannot read /home/hanako/音楽/ひみつの曲.flac\n\
             2026-12-22T10:00:01.000000Z  INFO lrc_player: Secret Song is loud\n",
        )
        .unwrap();
        std::fs::write(dir.join("crash"), "==== unix time 1, version 0.1.0 ====\npanic in thread 'main' at /home/hanako/x.rs:1: boom\n").unwrap();
        app.with_log_files(LogFiles { logs: vec![dir.join("log.1"), dir.join("log")], crash: dir.join("crash") })
    }

    #[test]
    fn a_report_describes_the_sound_and_hides_names() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = busy_app(&ctx, dir.path());
        for language in [Language::Ja, Language::En] {
            app.config.language = language;
            let text = app.report_data(false).text();
            let tr = app.tr();
            for expected in [
                "Studio DAC".to_owned(),
                "48000 Hz, 2 ch, F32".to_owned(),
                format!("{}: {}", tr.t("signal.channels"), tr.t("signal.invert_left")),
                format!("{}: FLAC · 44.1 kHz · 16 bit · 2 ch", tr.t("signal.source")),
                format!("{}: 1\n", tr.t("nav.playlists")),
                format!("{}: 1\n", tr.t("report.music_folders")),
                ": 7\n".to_owned(),
                "an older line".to_owned(),
                "cannot read".to_owned(),
                "panic in thread 'main'".to_owned(),
                "volume_compensation.enabled: false".to_owned(),
                std::env::consts::ARCH.to_owned(),
            ] {
                assert!(text.contains(&expected), "{expected:?} is missing in\n{text}");
            }
            for private in ["hanako", "ひみつ", "秘密", "歌手", "Secret"] {
                assert!(!text.contains(private), "{private:?} is in\n{text}");
            }
            assert!(text.find("an older line") < text.find("cannot read"), "oldest first");
        }
        let text = app.report_data(true).text();
        assert!(text.contains("/home/hanako/音楽/ひみつの曲.flac") && text.contains("Secret Song is loud"));
    }

    /// No engine, no device, no log: a report all the same, saved where the user chose.
    #[test]
    fn a_report_without_anything_is_saved_and_failures_are_told() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        let path = dir.path().join("report.txt");
        let saved = app.report_data(false).write(path.clone());
        app.toast_report(saved);
        assert!(app.ui.last_toast.as_ref().unwrap().0.contains("report.txt"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("（出力デバイスは開かれていません）") && text.contains("（再生していません）"), "{text}");
        assert_eq!(text.matches("（ありません）").count(), 2);

        std::fs::create_dir(dir.path().join("folder")).unwrap();
        let saved = app.report_data(false).write(dir.path().join("folder"));
        app.toast_report(saved);
        assert!(app.ui.last_toast.as_ref().unwrap().0.contains("保存できませんでした"));
    }

    /// A report made during blind rounds must not tell the candidates apart.
    #[test]
    fn a_blind_comparison_stays_blind() {
        use crate::presentation::ui::actions::EqCompareSource::{Current, Off};
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = busy_app(&ctx, dir.path());
        app.eq.enabled = true;
        app.eq.bands_db[3] = 5.0;
        app.start_eq_compare(Current, Off, true);
        let data = app.report_data(false);
        assert_eq!(data.signal_path, [("信号経路".to_owned(), app.tr().t("signal.hidden_blind").to_owned())]);
        app.reveal_eq_compare();
        assert_eq!(app.report_data(false).signal_path.last().unwrap().0, app.tr().t("report.comparing"));
    }

    /// Private data is left out unless switched on each time, and Enter on that switch only
    /// turns it.
    #[test]
    fn the_dialog_starts_private_and_enter_on_the_switch_does_not_save() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        // (as if one were running, so that no real file dialog opens)
        let (_tx, rx) = crossbeam_channel::bounded(1);
        app.report_job = Some(rx);
        app.ui.modal = Some(Modal::Report { include_private: false });
        let press = |app: &mut GuiApp, key: Option<Key>| {
            let events = key.map(|key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE });
            let input = egui::RawInput { events: events.into_iter().collect(), ..Default::default() };
            let _ = ctx.run_ui(input, |ui| app.draw_shell(ui));
        };
        for _ in 0..3 {
            press(&mut app, None);
        }
        press(&mut app, Some(Key::Tab));
        press(&mut app, None);
        press(&mut app, Some(Key::Enter));
        press(&mut app, None);
        assert_eq!(app.ui.modal, Some(Modal::Report { include_private: true }));
        press(&mut app, Some(Key::Escape));
        assert_eq!(app.ui.modal, None);
    }

    #[test]
    fn the_log_is_read_across_a_rotation_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let logs = LogFiles { logs: vec![dir.path().join("log.1"), dir.path().join("log")], crash: PathBuf::new() };
        assert_eq!(logs.log(), None);
        std::fs::write(&logs.logs[0], "old line\n".repeat(20_000)).unwrap();
        assert!(logs.log().unwrap().len() <= LOG_TAIL_BYTES);
        std::fs::write(&logs.logs[1], "new line\n").unwrap();
        let text = logs.log().unwrap();
        assert!(text.len() <= LOG_TAIL_BYTES && text.len() > LOG_TAIL_BYTES - 20 && text.ends_with("old line\nnew line\n"));
        std::fs::write(&logs.logs[1], "new line\n".repeat(20_000)).unwrap();
        assert!(!logs.log().unwrap().contains("old"));
    }
}
