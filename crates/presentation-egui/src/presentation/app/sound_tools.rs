//! Channel tools (left / right swap, balance, polarity) and the low-volume compensation:
//! settings, engine and their rows in Settings.
//!
//! The settings are in `config.json` ([`ChannelToolsSetting`], [`VolumeCompensationSetting`]);
//! `audio_quality::apply_to_engine` sends them to a new engine. The compensation needs nothing
//! on a volume change: the engine follows its own volume.

use eframe::egui::{self, Ui};
use lrc_player_application::config::{
    ChannelSwapSetting, ChannelToolsSetting, Config, VolumeCompensationSetting, COMPENSATION_REFERENCE_RANGE,
};
use lrc_player_application::dto::volume_to_linear;
use lrc_player_application::infrastructure::audio::engine::{ChannelSwap, ChannelTools, LowVolumeCompensation};

use super::GuiApp;
use crate::presentation::ui::{
    i18n::Tr,
    icons::{icon_button_ex, IconButtonStyle},
    theme,
    views::{
        settings::{combo_width, slider_width, with_max_width},
        settings_row,
        signal_path::{balance_text, boost_text},
    },
    widgets::{button, toggle_switch, ButtonKind},
    Icon,
};

/// The swap choices (label, hover text) in the order they are offered: the usual reason first.
const SWAPS: [(ChannelSwapSetting, &str, Option<&str>); 3] = [
    (ChannelSwapSetting::Off, "settings.swap_off", None),
    (ChannelSwapSetting::AfterEq, "settings.swap_after", Some("settings.swap_after_hint")),
    (ChannelSwapSetting::BeforeEq, "settings.swap_before", Some("settings.swap_before_hint")),
];

pub(crate) fn channel_tools_from_config(cfg: &Config) -> ChannelTools {
    let s = cfg.channel_tools.sanitized();
    ChannelTools {
        swap: match s.swap {
            ChannelSwapSetting::Off => ChannelSwap::Off,
            ChannelSwapSetting::AfterEq => ChannelSwap::AfterEq,
            ChannelSwapSetting::BeforeEq => ChannelSwap::BeforeEq,
        },
        balance: s.balance,
        invert_left: s.invert_left,
        invert_right: s.invert_right,
    }
}

/// (The engine wants the reference as a linear gain, the config has a slider position.)
pub(crate) fn low_volume_from_config(cfg: &Config) -> LowVolumeCompensation {
    let s = cfg.volume_compensation.sanitized();
    LowVolumeCompensation { enabled: s.enabled, reference: volume_to_linear(s.reference_volume), strength: s.strength }
}

/// A typed balance: a number (negative = left), or one with L / R or 左 / 右 at either end.
fn parse_balance(text: &str) -> Option<f64> {
    let text = text.trim().to_lowercase();
    let number: String = text.chars().filter(|c| c.is_ascii_digit() || matches!(c, '-' | '−' | '.')).collect();
    let word: String = text.chars().filter(|c| c.is_alphabetic()).collect();
    if number.is_empty() {
        return matches!(word.as_str(), "中央" | "c" | "center" | "centre").then_some(0.0);
    }
    let value: f64 = number.replace('−', "-").parse().ok()?;
    match word.as_str() {
        "" => Some(value),
        "l" | "left" | "左" => Some(-value.abs()),
        "r" | "right" | "右" => Some(value.abs()),
        _ => None,
    }
}

impl GuiApp {
    /// Applies the channel tools at once and saves them (debounced: the balance is dragged).
    pub fn set_channel_tools(&mut self, tools: ChannelToolsSetting) {
        let tools = tools.sanitized();
        if tools == self.config.channel_tools {
            return;
        }
        self.config.channel_tools = tools;
        if let Some(engine) = &self.engine {
            engine.set_channel_tools(channel_tools_from_config(&self.config));
        }
        self.save_config_soon();
    }

    /// Applies the low-volume compensation at once and saves it (debounced).
    pub fn set_volume_compensation(&mut self, setting: VolumeCompensationSetting) {
        let setting = setting.sanitized();
        if setting == self.config.volume_compensation {
            return;
        }
        self.config.volume_compensation = setting;
        if let Some(engine) = &self.engine {
            engine.set_low_volume_compensation(low_volume_from_config(&self.config));
        }
        self.rematch_eq_compare();
        self.save_config_soon();
    }

    /// Settings → 音質: swap, balance and polarity.
    pub(crate) fn channel_tools_rows(&mut self, ui: &mut Ui, tr: Tr) {
        let mut tools = self.config.channel_tools;
        settings_row(ui, false, tr.t("settings.swap"), Some(tr.t("settings.swap_hint")), |ui| {
            let label = |swap| SWAPS.iter().find(|s| s.0 == swap).map_or("", |s| tr.t(s.1));
            let w = combo_width(ui, 270.0);
            with_max_width(ui, w, |ui| {
                egui::ComboBox::from_id_salt("settings_swap").selected_text(label(tools.swap)).width(w).truncate().show_ui(ui, |ui| {
                    for (swap, _, hint) in SWAPS {
                        let item = ui.selectable_value(&mut tools.swap, swap, label(swap));
                        if let Some(hint) = hint {
                            item.on_hover_text(tr.t(hint));
                        }
                    }
                });
            });
        });
        settings_row(ui, false, tr.t("settings.balance"), Some(tr.t("settings.balance_hint")), |ui| {
            let rtl = ui.layout().prefer_right_to_left();
            let reset = |ui: &mut Ui, tools: &mut ChannelToolsSetting| {
                let style = IconButtonStyle { enabled: tools.balance != 0.0, ..Default::default() };
                if icon_button_ex(ui, Icon::Undo, 16.0, style, tr.t("settings.balance_reset")).clicked() {
                    tools.balance = 0.0;
                }
            };
            if rtl {
                reset(ui, &mut tools);
            }
            let mut percent = tools.balance * 100.0;
            // (the button, and a value like "Center" is wider than a number)
            ui.spacing_mut().slider_width = (slider_width(ui, 160.0 + 44.0) - 44.0).max(48.0);
            let slider = egui::Slider::new(&mut percent, -100.0..=100.0)
                .step_by(1.0)
                .custom_formatter(move |v, _| balance_text(v as f32 / 100.0, tr))
                .custom_parser(parse_balance);
            if ui.add(slider).changed() {
                tools.balance = percent.round() / 100.0;
            }
            if !rtl {
                reset(ui, &mut tools);
            }
        });
        settings_row(ui, false, tr.t("settings.polarity"), Some(tr.t("settings.polarity_hint")), |ui| {
            let rtl = ui.layout().prefer_right_to_left();
            let mut sides = [("channel.left", &mut tools.invert_left), ("channel.right", &mut tools.invert_right)];
            if rtl {
                sides.reverse();
            }
            for (i, (name, on)) in sides.into_iter().enumerate() {
                if i > 0 {
                    ui.add_space(12.0);
                }
                if rtl {
                    toggle_switch(ui, on);
                    ui.label(tr.t(name));
                } else {
                    ui.label(tr.t(name));
                    toggle_switch(ui, on);
                }
            }
        });
        self.set_channel_tools(tools);
    }

    /// Settings → 音質: 小音量の補正.
    pub(crate) fn volume_compensation_rows(&mut self, ui: &mut Ui, tr: Tr) {
        let mut s = self.config.volume_compensation;
        settings_row(ui, false, tr.t("settings.low_volume"), Some(tr.t("settings.low_volume_hint")), |ui| {
            toggle_switch(ui, &mut s.enabled);
        });
        if s.enabled {
            let percent_slider = |ui: &mut Ui, value: &mut f32, range: std::ops::RangeInclusive<f32>| {
                let mut percent = (*value * 100.0).round();
                let slider = egui::Slider::new(&mut percent, range.start() * 100.0..=range.end() * 100.0).step_by(1.0).fixed_decimals(0).suffix(" %");
                if ui.add(slider).changed() {
                    *value = percent / 100.0;
                }
            };
            let current = self.volume.clamp(*COMPENSATION_REFERENCE_RANGE.start(), *COMPENSATION_REFERENCE_RANGE.end());
            settings_row(ui, false, tr.t("settings.low_volume_reference"), Some(tr.t("settings.low_volume_reference_hint")), |ui| {
                ui.spacing_mut().slider_width = slider_width(ui, 160.0);
                percent_slider(ui, &mut s.reference_volume, COMPENSATION_REFERENCE_RANGE);
            });
            settings_row(ui, false, tr.t("settings.low_volume_use_current"), None, |ui| {
                let label = tr.f("settings.low_volume_use", &[&format!("{:.0}", current * 100.0)]);
                if button(ui, ButtonKind::Secondary, Some(Icon::Volume2), &label).clicked() {
                    s.reference_volume = current;
                }
            });
            settings_row(ui, false, tr.t("settings.low_volume_strength"), Some(tr.t("settings.low_volume_strength_hint")), |ui| {
                ui.spacing_mut().slider_width = slider_width(ui, 160.0);
                percent_slider(ui, &mut s.strength, 0.0..=1.0);
            });
            settings_row(ui, false, tr.t("settings.low_volume_now"), None, |ui| {
                let boost = low_volume_from_config(&self.config).boost(volume_to_linear(self.volume));
                let text = boost.map_or_else(|| tr.t("signal.none").to_owned(), |b| boost_text(b, tr));
                ui.add(egui::Label::new(theme::muted(ui, text)).wrap());
            });
        }
        self.set_volume_compensation(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::app::tests::test_app;
    use lrc_player_application::infrastructure::audio::engine::{AudioEngine, EngineConfig, OutputMode, SignalPath};
    use std::time::{Duration, Instant};

    #[test]
    fn typed_balances() {
        for (text, value) in [("-20", -20.0), ("右 20", 20.0), ("20L", -20.0), ("left 5", -5.0), ("中央", 0.0), ("Center", 0.0), ("−3.5", -3.5)] {
            assert_eq!(parse_balance(text), Some(value), "{text}");
        }
        for text in ["", "abc", "20 x", "1-2"] {
            assert_eq!(parse_balance(text), None, "{text}");
        }
        // What the slider shows can be typed back.
        for tr in [Tr::JA, Tr::EN] {
            for v in [-1.0f32, -0.2, 0.0, 0.35] {
                assert_eq!(parse_balance(&balance_text(v, tr)), Some((v as f64 * 100.0).round()), "{v}");
            }
        }
    }

    /// The settings reach the engine at start and on every change, and leave no trace when they
    /// are neutral again.
    #[test]
    fn the_engine_follows_the_settings() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx, dir.path(), false);
        let tools = ChannelToolsSetting { swap: ChannelSwapSetting::BeforeEq, balance: -0.25, invert_left: false, invert_right: true };
        app.set_channel_tools(tools);
        app.set_volume_compensation(VolumeCompensationSetting { enabled: true, reference_volume: 0.8, strength: 1.0 });
        assert!(app.config_save_due.is_some(), "saved a little later");

        // As at start: a new engine gets the settings from the config.
        let engine = AudioEngine::new(EngineConfig {
            output: OutputMode::Manual { sample_rate: 48_000, channels: 2 },
            volume: volume_to_linear(0.4),
            ..Default::default()
        })
        .unwrap();
        crate::presentation::app::audio_quality::apply_to_engine(&engine, &app.config);
        let wav = dir.path().join("a.wav");
        crate::presentation::app::tests::write_wav(&wav, 20.0);
        engine.load(wav, 0, true);
        app.engine = Some(engine);
        app.volume = 0.4;
        let expect = |app: &GuiApp, what: &str, ok: &dyn Fn(&SignalPath) -> bool| {
            let engine = app.engine.as_ref().unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                engine.render_manual(&mut [0.0; 480]);
                let signal = engine.snapshot().signal;
                if signal.as_ref().is_some_and(ok) {
                    return;
                }
                assert!(Instant::now() < deadline, "{what}: {signal:?}");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let expected = ChannelTools { swap: ChannelSwap::BeforeEq, balance: -0.25, invert_left: false, invert_right: true };
        // 40 % is 18 dB below 80 % on the slider's scale.
        expect(&app, "start", &|s| s.channel_tools == Some(expected) && s.low_volume.is_some_and(|b| (b.low_db - 7.2).abs() < 0.01) && !s.bit_perfect);

        app.set_volume(0.8);
        expect(&app, "at the reference", &|s| s.low_volume.is_none());
        app.set_volume(0.4);
        app.set_volume_compensation(VolumeCompensationSetting { strength: 0.5, ..app.config.volume_compensation });
        expect(&app, "half the strength", &|s| s.low_volume.is_some_and(|b| (b.low_db - 3.6).abs() < 0.01));
        app.set_volume_compensation(VolumeCompensationSetting { enabled: false, ..app.config.volume_compensation });
        app.set_channel_tools(ChannelToolsSetting::default());
        expect(&app, "neutral", &|s| s.channel_tools.is_none() && s.low_volume.is_none());
    }
}
