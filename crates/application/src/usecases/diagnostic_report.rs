//! The text of a diagnostic report: what is needed to look into a sound or start-up problem,
//! put together from plain data. Nothing is sent anywhere; the caller saves the text to a file
//! the user chose.
//!
//! By default the report holds no titles, names, paths or lyrics (see [`super::redact`]); with
//! `include_private` everything is shown as it is.

use crate::config::{Config, Language};
use crate::dto::EqDto;
use crate::usecases::redact::{KnownNames, Redactor};
use serde_json::Value;
use std::fmt::{Display, Write};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Part of the log file and of the crash record that goes into a report.
pub const LOG_TAIL_BYTES: usize = 64 * 1024;
pub const CRASH_TAIL_BYTES: usize = 32 * 1024;

/// A labelled value; the label is shown as it is and must not contain anything private.
pub type ReportItem = (String, String);

/// Everything a report is made of.
pub struct ReportInput<'a> {
    pub app_version: String,
    /// Name and version of the operating system.
    pub os: String,
    pub arch: String,
    /// When the report was made.
    pub created: String,
    /// The open output device and its format; empty when no device is open.
    pub output: Vec<ReportItem>,
    /// From the file to the device; empty when nothing is playing.
    pub signal_path: Vec<ReportItem>,
    pub underruns: Option<u64>,
    /// UI volume (0..=1).
    pub volume: f32,
    pub muted: bool,
    pub eq: &'a EqDto,
    pub config: &'a Config,
    /// Sizes of the library, playlists, ...
    pub counts: Vec<(String, usize)>,
    /// End of the log file / crash record (see [`read_tail`]); `None` when there is none.
    pub log: Option<String>,
    pub crash_log: Option<String>,
    pub known: KnownNames,
}

pub fn build_report(input: &ReportInput, include_private: bool, language: Language) -> String {
    let ja = language == Language::Ja;
    let t = |japanese: &'static str, english: &'static str| if ja { japanese } else { english };
    let redactor = Redactor::new(&input.known);
    let value = |text: &str| if include_private { text.replace(['\r', '\n'], " ") } else { redactor.value(text) };
    let mut out = String::new();
    let line = |out: &mut String, label: &str, text: &dyn Display| {
        let _ = writeln!(out, "{label}: {text}");
    };
    let section = |out: &mut String, title: &str| {
        let _ = write!(out, "\n[{title}]\n");
    };

    let _ = writeln!(out, "{}", t("LRC Player 診断レポート", "LRC Player diagnostic report"));
    let _ = writeln!(
        out,
        "{}",
        t(
            "このファイルはどこにも送信されません。人に渡す前に、中身を読んで確認できます。",
            "This file is not sent anywhere. You can read it before you share it.",
        )
    );
    let _ = writeln!(
        out,
        "{}",
        if include_private {
            t("曲名、ファイルの場所、ユーザー名などを含みます。", "It contains track names, file locations, the user name and so on.")
        } else {
            t(
                "曲名、ファイルの場所、ユーザー名などは <...> に置き換えてあります。",
                "Track names, file locations, the user name and so on are replaced with <...>.",
            )
        }
    );

    section(&mut out, t("環境", "System"));
    line(&mut out, t("バージョン", "Version"), &value(&input.app_version));
    line(&mut out, "OS", &value(&input.os));
    line(&mut out, "CPU", &value(&input.arch));
    line(&mut out, t("作成日時", "Created"), &value(&input.created));

    let items = |out: &mut String, items: &[ReportItem], none: &str| {
        if items.is_empty() {
            let _ = writeln!(out, "{none}");
        }
        for (label, text) in items {
            line(out, label, &value(text));
        }
    };
    section(&mut out, t("出力", "Output"));
    items(&mut out, &input.output, t("（出力デバイスは開かれていません）", "(no output device is open)"));
    if let Some(count) = input.underruns {
        line(&mut out, t("音切れの回数", "Underruns"), &count);
    }

    section(&mut out, t("信号経路", "Signal path"));
    items(&mut out, &input.signal_path, t("（再生していません）", "(nothing is playing)"));

    section(&mut out, t("音の設定", "Sound settings"));
    line(&mut out, "volume", &format_args!("{:.0} %", f64::from(input.volume) * 100.0));
    line(&mut out, "muted", &input.muted);
    let mut settings = Vec::new();
    flatten("equalizer", &serde_json::to_value(input.eq).unwrap_or_default(), &mut settings);
    settings.extend(sound_settings(input.config, include_private));
    for (name, text) in settings {
        line(&mut out, &value(&name), &value(&text));
    }

    section(&mut out, t("件数", "Counts"));
    for (label, count) in &input.counts {
        line(&mut out, label, count);
    }

    for (title, text, limit) in [
        (t("ログ（最後の部分）", "Log (last part)"), &input.log, LOG_TAIL_BYTES),
        (t("異常終了の記録（最後の部分）", "Crash record (last part)"), &input.crash_log, CRASH_TAIL_BYTES),
    ] {
        section(&mut out, title);
        let text = text.as_deref().map(|text| tail(text, limit)).filter(|text| !text.trim().is_empty());
        match text {
            None => out.push_str(t("（ありません）\n", "(none)\n")),
            Some(text) if include_private => {
                out.push_str(text);
                if !text.ends_with('\n') {
                    out.push('\n');
                }
            }
            Some(text) => out.push_str(&redactor.log(text)),
        }
    }
    out
}

/// Settings of the config file that concern the sound. Every other one has to be listed in the
/// test below, so that a new setting is not forgotten here.
const SOUND_SETTINGS: &[&str] = &[
    "log_level",
    "preferred_output_device",
    "resampler",
    "resampler_taps",
    "device_settings",
    "playback_speed",
    "crossfade_ms",
    "crossfade_skip_same_album",
    "normalization_mode",
    "normalization_preamp_db",
    "prevent_clipping",
    "auto_headroom",
    "crossfeed_enabled",
    "crossfeed_level",
    "channel_tools",
    "volume_compensation",
    "dither",
    "exclusive_mode",
    "match_device_rate",
    "raise_device_bit_depth",
    "bypass_system_effects",
    "parametric_eq",
    "auto_eq",
];

fn sound_settings(config: &Config, include_private: bool) -> Vec<ReportItem> {
    let config = serde_json::to_value(config).unwrap_or_default();
    let mut out = Vec::new();
    for name in SOUND_SETTINGS {
        flatten(name, &config[*name], &mut out);
    }
    if !include_private {
        for (_, text) in out.iter_mut().filter(|(name, text)| name.ends_with("_path") && text != "null") {
            *text = "<path>".to_string();
        }
    }
    out
}

/// `a.b[0].c: value` for every plain value; a filter or a list of numbers stays on one line.
fn flatten(name: &str, value: &Value, out: &mut Vec<ReportItem>) {
    let is_plain = |v: &Value| !v.is_array() && !v.is_object();
    match value {
        Value::Object(map) if name.ends_with(']') => {
            let fields: Vec<String> = map.iter().map(|(k, v)| format!("{k} {}", plain(v))).collect();
            out.push((name.to_string(), fields.join(", ")));
        }
        Value::Object(map) if !map.is_empty() => map.iter().for_each(|(k, v)| flatten(&format!("{name}.{k}"), v, out)),
        Value::Array(list) if !list.is_empty() && !list.iter().all(is_plain) => {
            list.iter().enumerate().for_each(|(i, v)| flatten(&format!("{name}[{i}]"), v, out));
        }
        Value::Array(list) => out.push((name.to_string(), format!("[{}]", list.iter().map(plain).collect::<Vec<_>>().join(", ")))),
        value => out.push((name.to_string(), plain(value))),
    }
}

fn plain(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        // Settings are `f32`: 0.7 would read 0.699999988079071.
        Value::Number(n) if n.is_f64() => (n.as_f64().unwrap_or_default() as f32).to_string(),
        value => value.to_string(),
    }
}

/// The last lines of `text`, at most `max_bytes` long, without the line that was cut.
fn tail(text: &str, max_bytes: usize) -> &str {
    let Some(mut start) = text.len().checked_sub(max_bytes).filter(|&start| start > 0) else { return text };
    while !text.is_char_boundary(start) {
        start += 1;
    }
    if text.as_bytes()[start - 1] == b'\n' {
        return &text[start..];
    }
    text[start..].split_once('\n').map_or("", |(_, rest)| rest)
}

/// The last whole lines of the file at `path`, reading about `max_bytes`; `None` when it does
/// not exist or cannot be read.
pub fn read_tail(path: &Path, max_bytes: usize) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    // One byte more shows whether the first line is whole.
    let start = len.saturating_sub(max_bytes as u64 + 1);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut bytes).ok()?;
    let whole = if start == 0 { 0 } else { bytes.iter().position(|&b| b == b'\n').map_or(bytes.len(), |i| i + 1) };
    Some(String::from_utf8_lossy(&bytes[whole..]).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::*;

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn items(list: &[(&str, &str)]) -> Vec<ReportItem> {
        list.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    fn config() -> Config {
        let mut config = Config {
            preferred_output_device: Some("USB DAC of taro".into()),
            align_command: r"C:\Users\taro\align.exe".into(),
            channel_tools: ChannelToolsSetting { swap: ChannelSwapSetting::AfterEq, balance: -0.7, ..Default::default() },
            volume_compensation: VolumeCompensationSetting { enabled: true, ..Default::default() },
            parametric_eq: ParametricEqSetting { enabled: true, filters: vec![PeqFilterSetting::default()], ..Default::default() },
            auto_eq: AutoEqSetting { target_path: Some("Secret Target.csv".into()), ..Default::default() },
            ..Config::default()
        };
        config.set_taps_for_device("USB DAC of taro".into(), 128);
        config
    }

    fn input(config: &Config) -> ReportInput<'_> {
        static EQ: EqDto = EqDto { enabled: true, preamp_db: -3.0, bands_db: [1.5; crate::dto::EQ_BAND_COUNT] };
        ReportInput {
            app_version: "0.1.0".into(),
            os: "Windows 11 (26100)".into(),
            arch: "x86_64".into(),
            created: "2026-12-22 10:00".into(),
            output: items(&[("Device", "USB DAC of taro"), ("Format", "48000 Hz, 2 ch, F32")]),
            signal_path: items(&[("Source", "flac 44.1 kHz/16"), ("Resampler", "Sinc"), ("Preset", "My Preset")]),
            underruns: Some(3),
            volume: 0.8,
            muted: false,
            eq: &EQ,
            config,
            counts: vec![("Tracks".into(), 1234), ("Playlists".into(), 5)],
            log: Some("2026-12-22T10:00:00.123456Z  WARN lrc_player::x: reading /home/taro/My Song.mp3: permission denied\nMy lyric line\n".into()),
            crash_log: Some("panic in thread 'main' at src/a.rs:1: /home/taro/x\n".into()),
            known: KnownNames { users: strings(&["taro"]), private: strings(&["My Preset"]), devices: strings(&["USB DAC of taro"]), ..Default::default() },
        }
    }

    #[test]
    fn a_report_has_everything_but_private_data() {
        let config = config();
        for language in [Language::Ja, Language::En] {
            let report = build_report(&input(&config), false, language);
            for expected in [
                "0.1.0", "Windows 11 (26100)", "x86_64", "USB DAC of <user>", "48000 Hz, 2 ch, F32", "flac 44.1 kHz/16", ": 3\n", "volume: 80 %",
                "equalizer.preamp_db: -3\n", "equalizer.bands_db: [1.5, 1.5", "channel_tools.swap: after_eq", "channel_tools.balance: -0.7\n",
                "volume_compensation.enabled: true", "parametric_eq.filters[0]: freq_hz 1000, gain_db 0, kind peak, q 0.70710677",
                "auto_eq.target_path: <path>", "auto_eq.source_path: null", "device_settings.USB DAC of <user>.resampler_taps: 128", "Tracks: 1234",
                "reading <path>: permission denied", "panic in thread 'main' at a.rs:1: <path>",
            ] {
                assert!(report.contains(expected), "{expected:?} is missing in\n{report}");
            }
            for private in ["taro", "My ", "Secret", "align.exe", "/home"] {
                assert!(!report.contains(private), "{private:?} is in\n{report}");
            }
        }
    }

    #[test]
    fn the_switch_includes_private_data() {
        let config = config();
        let report = build_report(&input(&config), true, Language::En);
        for expected in ["USB DAC of taro", "My Preset", "Secret Target.csv", "/home/taro/My Song.mp3", "My lyric line"] {
            assert!(report.contains(expected), "{expected:?} is missing in\n{report}");
        }
        assert!(report.contains("It contains track names"));
    }

    #[test]
    fn a_report_without_device_playback_or_logs() {
        let config = Config::default();
        let bare = ReportInput { output: vec![], signal_path: vec![], underruns: None, log: None, crash_log: Some(" \n".into()), ..input(&config) };
        let report = build_report(&bare, false, Language::Ja);
        assert!(report.contains("[出力]\n（出力デバイスは開かれていません）\n\n[信号経路]\n（再生していません）\n"));
        assert_eq!(report.matches("（ありません）").count(), 2);
    }

    #[test]
    fn every_setting_is_either_a_sound_setting_or_left_out_on_purpose() {
        const OTHERS: &[&str] = &[
            "accent",
            "align_command",
            "auto_sync_library",
            "desktop_lyrics",
            "ambient",
            "estimate_karaoke",
            "fetch_artwork_online",
            "fetch_lyrics_online",
            "karaoke",
            "language",
            "lyric_font_size",
            "show_spectrum",
            "theme",
        ];
        let config = serde_json::to_value(Config::default()).unwrap();
        for name in config.as_object().unwrap().keys() {
            assert!(SOUND_SETTINGS.contains(&&**name) != OTHERS.contains(&&**name), "{name}: add it to SOUND_SETTINGS or to OTHERS");
        }
        assert!(SOUND_SETTINGS.iter().chain(OTHERS).all(|name| config.get(name).is_some()));
    }

    #[test]
    fn logs_are_cut_at_whole_lines() {
        assert_eq!(tail("one\ntwo\nthree\n", 100), "one\ntwo\nthree\n");
        assert_eq!(tail("one\ntwo\nthree\n", 10), "two\nthree\n");
        assert_eq!(tail("one\ntwo\nthree\n", 9), "three\n");
        assert_eq!(tail("夜夜夜\nx", 4), "x");
        assert_eq!(tail("one long line", 5), "");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.log");
        assert_eq!(read_tail(&path, 10), None);
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        for (max, expected) in [(100, "one\ntwo\nthree\n"), (14, "one\ntwo\nthree\n"), (10, "two\nthree\n"), (9, "three\n"), (3, "")] {
            assert_eq!(read_tail(&path, max).as_deref(), Some(expected), "{max}");
        }

        let config = Config::default();
        let long = "2026-12-22T10:00:00.123456Z  INFO lrc_player::x: tick\n".repeat(10_000);
        let report = build_report(&ReportInput { log: Some(long.clone()), crash_log: Some(long), ..input(&config) }, true, Language::En);
        assert!(report.len() < LOG_TAIL_BYTES + CRASH_TAIL_BYTES + 8 * 1024);
    }
}
