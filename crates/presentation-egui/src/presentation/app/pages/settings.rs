//! Settings: appearance, library, playback, sound, lyrics, keyboard shortcuts and about
//! (tabs: `settings_tabs.rs`).

use eframe::egui::{self, vec2, Align, Layout, Sense, Ui, Vec2};
use lrc_player_application::config::{Language, LogLevel, ResamplerSetting};
use lrc_player_application::infrastructure::audio::engine::{Crossfeed, CrossfeedLevel, DitherMode, Normalization, NormalizationMode};

use super::settings_tabs::SettingsSection;
use crate::presentation::app::{GuiApp, Modal};
use crate::presentation::ui::{speed_label, SPEED_CHOICES};
use crate::presentation::ui::{
    format::format_count,
    i18n::Tr,
    icons::paint_icon,
    shortcuts::SHORTCUT_LIST,
    theme,
    views::{
        settings::{combo_truncates, combo_width, fit_segmented, page_column, slider_width, with_max_width, SECTION_MAX_WIDTH},
        settings_row, settings_section, signal_path_view,
    },
    widgets::{badge, button, section_header, toggle_switch, ButtonKind},
    Accent, Icon, ThemeMode, UiAction,
};

const THEMES: [ThemeMode; 3] = [ThemeMode::Light, ThemeMode::Dark, ThemeMode::System];

fn data_dir() -> Option<std::path::PathBuf> {
    std::env::current_exe().ok()?.parent().map(|p| p.join("data"))
}

pub(super) fn show(app: &mut GuiApp, ui: &mut Ui, tr: Tr) -> Vec<UiAction> {
    let mut actions = Vec::new();
    section_header(ui, tr.t("nav.settings"), None, |_| {});
    ui.add_space(8.0);
    app.ui.settings_tabs.show(ui, &tr);
    let out = egui::ScrollArea::vertical().id_salt("settings_page").auto_shrink([false, false]).show(ui, |ui| {
        ui.add_space(16.0);
        page_column(ui, SECTION_MAX_WIDTH, |ui| {
        let pal = theme::palette(ui);
        let restart = tr.t("settings.restart_required");

        // ---------------- appearance ----------------
        app.ui.settings_tabs.section_starts(ui, SettingsSection::Appearance);
        settings_section(ui, tr.t("settings.appearance"), None, |ui| {
            settings_row(ui, true, tr.t("settings.theme"), None, |ui| {
                let labels = [tr.t("settings.theme_light"), tr.t("settings.theme_dark"), tr.t("settings.theme_system")];
                let current = THEMES.iter().position(|m| *m == app.ui.theme).unwrap_or(2);
                if let Some(i) = fit_segmented(ui, egui::Id::new("settings_theme"), &labels, current) {
                    actions.push(UiAction::SetTheme(THEMES[i]));
                }
            });
            settings_row(ui, false, tr.t("settings.accent"), None, |ui| {
                // Swatches left to right in their own wrapping row (right-aligned when inline).
                let (cell, gap) = (26.0, 8.0);
                let n = Accent::ALL.len() as f32;
                let w = ui.available_width().min(n * cell + (n - 1.0) * gap);
                ui.allocate_ui_with_layout(vec2(w, cell), Layout::left_to_right(Align::Center).with_main_wrap(true), |ui| {
                    ui.set_max_width(w);
                    ui.spacing_mut().item_spacing = vec2(gap, gap);
                    for a in Accent::ALL {
                        let (r, resp) = ui.allocate_exact_size(Vec2::splat(cell), Sense::click());
                        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(tr.t(accent_key(a)));
                        let scale = if resp.hovered() { 1.08 } else { 1.0 };
                        ui.painter().circle_filled(r.center(), 10.0 * scale, a.color(pal.dark));
                        if a == app.ui.accent {
                            ui.painter().circle_stroke(r.center(), 12.5, egui::Stroke::new(2.0, pal.text));
                        }
                        if resp.clicked() {
                            actions.push(UiAction::SetAccent(a));
                        }
                    }
                });
            });
            settings_row(ui, false, tr.t("settings.language"), None, |ui| {
                let current = usize::from(app.config.language != Language::Ja);
                if let Some(i) = fit_segmented(ui, egui::Id::new("settings_lang"), &["日本語", "English"], current) {
                    app.config.language = if i == 0 { Language::Ja } else { Language::En };
                    app.save_config();
                }
            });
            settings_row(ui, false, tr.t("settings.spectrum"), Some(tr.t("settings.spectrum_hint")), |ui| {
                if toggle_switch(ui, &mut app.config.show_spectrum).changed() {
                    app.save_config();
                    app.save_state();
                }
            });
            settings_row(ui, false, tr.t("settings.fetch_artwork"), Some(tr.t("settings.fetch_artwork_hint")), |ui| {
                if toggle_switch(ui, &mut app.config.fetch_artwork_online).changed() {
                    app.save_config();
                    // Thumbnails use downloaded covers only while it is on: rebuild them.
                    app.artwork.clear();
                }
            });
            crate::presentation::app::cover_batch::cover_batch_row(app, ui, tr);
            settings_row(ui, false, tr.t("settings.lyric_size"), Some(tr.t("settings.lyric_size_hint")), |ui| {
                let mut size = app.config.lyric_font_size;
                ui.spacing_mut().slider_width = slider_width(ui, 160.0);
                let resp = ui.add(egui::Slider::new(&mut size, 14.0..=56.0).step_by(1.0).fixed_decimals(0).suffix(" pt"));
                if resp.changed() {
                    app.config.lyric_font_size = size;
                }
                if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                    app.save_config();
                }
            });
            ambient_rows(app, ui, tr, &mut actions);
        });

        // ---------------- library ----------------
        let scanning = app.scanning;
        let mut rescan = None;
        app.ui.settings_tabs.section_starts(ui, SettingsSection::Library);
        settings_section(ui, tr.t("settings.library"), None, |ui| {
            let tracks = format!("{} {}", format_count(app.library.rows.len()), tr.t("table.tracks_count"));
            settings_row(ui, true, tr.t("settings.rescan"), Some(tr.t("settings.rescan_hint")), |ui| {
                rescan = super::rescan_button(ui, &tr, ButtonKind::Secondary, scanning);
                ui.label(theme::muted(ui, &tracks));
            });
        });
        super::apply_rescan_click(app, rescan, &mut actions);

        // ---------------- playback ----------------
        app.ui.settings_tabs.section_starts(ui, SettingsSection::Playback);
        settings_section(ui, tr.t("settings.playback"), Some(tr.t("settings.playback_hint")), |ui| {
            let active = app.active_output_device.clone();
            settings_row(ui, true, tr.t("settings.output_device"), active.as_deref(), |ui| {
                let default_label = tr.t("settings.device_default");
                let current = app.preferred_output_device.clone().unwrap_or_else(|| default_label.to_string());
                let mut choice: Option<Option<String>> = None;
                // Long device names are cut with "…" (full name in the tooltip).
                let w = combo_width(ui, 260.0);
                let truncated = combo_truncates(ui, &current, w);
                let combo = with_max_width(ui, w, |ui| {
                    egui::ComboBox::from_id_salt("settings_device").selected_text(current.as_str()).width(w).truncate().show_ui(ui, |ui| {
                        ui.set_max_width(ui.ctx().content_rect().width() * 0.6);
                        if ui.selectable_label(app.preferred_output_device.is_none(), default_label).clicked() {
                            choice = Some(None);
                        }
                        for name in &app.device_names {
                            let selected = app.preferred_output_device.as_deref() == Some(name.as_str());
                            let item = egui::Button::selectable(selected, name.as_str()).truncate();
                            if ui.add(item).on_hover_text(name.as_str()).clicked() {
                                choice = Some(Some(name.clone()));
                            }
                        }
                    })
                });
                let combo_resp = if truncated { combo.response.on_hover_text(current.as_str()) } else { combo.response };
                // Enumerate devices only when the list is opened (not every frame).
                if combo_resp.clicked() {
                    app.refresh_output_devices();
                }
                if let Some(device) = choice {
                    app.set_output_device(device);
                }
            });
            if app.no_output_device {
                // Quiet note under the device row (the transport and a toast say it louder).
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (r, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                    paint_icon(ui.painter(), r, Icon::Warning, pal.warning);
                    ui.add(egui::Label::new(theme::muted(ui, tr.t("settings.no_output_device"))).wrap());
                });
                ui.add_space(12.0);
            }
            actions.extend(app.device_eq_rows(ui, tr));
            settings_row(ui, false, tr.t("settings.speed"), Some(tr.t("settings.speed_hint")), |ui| {
                let mut speed = app.config.playback_speed;
                let w = combo_width(ui, 140.0);
                with_max_width(ui, w, |ui| {
                    egui::ComboBox::from_id_salt("settings_speed").selected_text(speed_label(speed)).width(w).truncate().show_ui(ui, |ui| {
                        for v in SPEED_CHOICES {
                            ui.selectable_value(&mut speed, v, speed_label(v));
                        }
                    });
                });
                if speed != app.config.playback_speed {
                    app.set_playback_speed(speed);
                }
            });
            settings_row(ui, false, tr.t("settings.crossfade"), Some(tr.t("settings.crossfade_hint")), |ui| {
                let mut ms = app.config.crossfade_ms;
                let label = |ms: u32| if ms == 0 { tr.t("settings.crossfade_off").to_owned() } else { tr.f("settings.crossfade_secs", &[&(ms / 1000)]) };
                let w = combo_width(ui, 140.0);
                with_max_width(ui, w, |ui| {
                    egui::ComboBox::from_id_salt("settings_crossfade").selected_text(label(ms)).width(w).truncate().show_ui(ui, |ui| {
                        for v in CROSSFADE_CHOICES_MS {
                            ui.selectable_value(&mut ms, v, label(v));
                        }
                    });
                });
                if ms != app.config.crossfade_ms {
                    app.config.crossfade_ms = ms;
                    app.save_config();
                    app.update_gapless_next();
                }
            });
            if app.config.crossfade_ms > 0 {
                settings_row(ui, false, tr.t("settings.crossfade_album"), Some(tr.t("settings.crossfade_album_hint")), |ui| {
                    if toggle_switch(ui, &mut app.config.crossfade_skip_same_album).changed() {
                        app.save_config();
                        app.update_gapless_next();
                    }
                });
            }
            settings_row(ui, false, tr.t("settings.resampler"), Some(restart), |ui| {
                let current = usize::from(app.config.resampler == ResamplerSetting::Sinc);
                let labels = [tr.t("settings.resampler_fft"), tr.t("settings.resampler_sinc")];
                if let Some(i) = fit_segmented(ui, egui::Id::new("settings_resampler"), &labels, current) {
                    app.config.resampler = if i == 0 { ResamplerSetting::Fft } else { ResamplerSetting::Sinc };
                    app.save_config();
                    app.toast_info(restart.to_string());
                }
            });
            if app.config.resampler == ResamplerSetting::Sinc {
                settings_row(ui, false, tr.t("settings.resampler_taps"), Some(restart), |ui| {
                    let device = app.preferred_output_device.clone();
                    let current = usize::from(app.config.taps_for_device(device.as_ref()) >= SINC_TAPS[1]);
                    let labels = [tr.t("settings.taps_standard"), tr.t("settings.taps_high")];
                    if let Some(i) = fit_segmented(ui, egui::Id::new("settings_taps"), &labels, current) {
                        let taps = SINC_TAPS[i];
                        match device {
                            Some(name) => app.config.set_taps_for_device(name, taps),
                            None => app.config.resampler_taps = taps,
                        }
                        app.save_config();
                        app.toast_info(restart.to_string());
                    }
                });
            }
        });

        // ---------------- sound quality ----------------
        app.ui.settings_tabs.section_starts(ui, SettingsSection::Sound);
        settings_section(ui, tr.t("settings.sound"), Some(tr.t("settings.sound_hint")), |ui| {
            sound_quality_rows(app, ui, tr);
        });

        // ---------------- lyrics ----------------
        app.ui.settings_tabs.section_starts(ui, SettingsSection::Lyrics);
        settings_section(ui, tr.t("settings.lyrics"), None, |ui| {
            settings_row(ui, true, tr.t("settings.karaoke"), Some(tr.t("settings.karaoke_hint")), |ui| {
                if toggle_switch(ui, &mut app.config.karaoke).changed() {
                    app.save_config();
                    app.reload_lyrics_display();
                }
            });
            settings_row(ui, false, tr.t("settings.estimate_karaoke"), Some(tr.t("settings.estimate_karaoke_hint")), |ui| {
                ui.add_enabled_ui(app.config.karaoke, |ui| {
                    if toggle_switch(ui, &mut app.config.estimate_karaoke).changed() {
                        app.save_config();
                        app.reload_lyrics_display();
                    }
                });
            });
            settings_row(ui, false, tr.t("settings.fetch_lyrics"), Some(tr.t("settings.fetch_lyrics_hint")), |ui| {
                if toggle_switch(ui, &mut app.config.fetch_lyrics_online).changed() {
                    app.save_config();
                }
            });
            crate::presentation::app::lyric_batch::lyrics_batch_row(app, ui, tr);
            settings_row(ui, false, tr.t("settings.align_command"), Some(tr.t("settings.align_command_hint")), |ui| {
                ui.horizontal(|ui| {
                    let checking = app.align_check_running();
                    let label = if checking { tr.t("settings.align_checking") } else { tr.t("settings.align_check") };
                    let button_w = 72.0;
                    let edit = egui::TextEdit::singleline(&mut app.config.align_command)
                        .hint_text("lrc-align")
                        .desired_width((ui.available_width() - button_w - 8.0).clamp(80.0, 220.0));
                    if ui.add(edit).lost_focus() {
                        app.save_config();
                    }
                    let check = ui.add_enabled(!checking, egui::Button::new(label).min_size(vec2(button_w, 0.0)));
                    if check.on_hover_text(tr.t("settings.align_check_hint")).clicked() {
                        app.save_config();
                        let ctx = ui.ctx().clone();
                        app.start_align_check(&ctx);
                    }
                });
            });
            settings_row(ui, false, tr.t("settings.offsets"), Some(tr.t("settings.offsets_hint")), |ui| {
                ui.label(theme::muted(ui, format!("{}", app.lyrics_offsets.len())));
            });
            desktop_lyrics_rows(app, ui, tr);
        });

        // ---------------- shortcuts ----------------
        app.ui.settings_tabs.section_starts(ui, SettingsSection::Shortcuts);
        settings_section(ui, tr.t("settings.shortcuts"), None, |ui| {
            for (i, (keys, desc)) in SHORTCUT_LIST.iter().enumerate() {
                settings_row(ui, i == 0, tr.t(desc), None, |ui| {
                    let keys = crate::presentation::ui::shortcuts::platform_keys(keys);
                    badge(ui, &keys, pal.hover, pal.text);
                });
            }
            settings_row(ui, false, tr.t("shortcut.table"), None, |ui| {
                badge(ui, &crate::presentation::ui::shortcuts::platform_keys("Enter / Delete / Ctrl + A"), pal.hover, pal.text);
            });
            settings_row(ui, false, tr.t("shortcut.media_keys"), None, |ui| {
                badge(ui, tr.t("shortcut.media_keys_badge"), pal.hover, pal.text);
            });
        });

        // ---------------- about ----------------
        app.ui.settings_tabs.section_starts(ui, SettingsSection::About);
        settings_section(ui, tr.t("settings.about"), None, |ui| {
            settings_row(ui, true, tr.t("app.name"), Some(tr.t("settings.about_hint")), |ui| {
                ui.label(theme::muted(ui, format!("v{}", env!("CARGO_PKG_VERSION"))));
            });
            settings_row(ui, false, tr.t("report.title"), Some(tr.t("report.hint")), |ui| {
                let idle = !app.report_running();
                if ui.add_enabled_ui(idle, |ui| button(ui, ButtonKind::Secondary, Some(Icon::Export), tr.t("report.make"))).inner.clicked() {
                    app.ui.modal = Some(Modal::Report { include_private: false });
                }
            });
            settings_row(ui, false, tr.t("settings.log_level"), Some(restart), |ui| {
                let levels = [LogLevel::Error, LogLevel::Warn, LogLevel::Info, LogLevel::Debug, LogLevel::Trace];
                let mut level = app.config.log_level;
                let w = combo_width(ui, 140.0);
                with_max_width(ui, w, |ui| {
                    egui::ComboBox::from_id_salt("settings_log").selected_text(level.as_filter_str()).width(w).truncate().show_ui(ui, |ui| {
                        for l in levels {
                            ui.selectable_value(&mut level, l, l.as_filter_str());
                        }
                    });
                });
                if level != app.config.log_level {
                    app.config.log_level = level;
                    app.save_config();
                }
            });
            if let Some(dir) = data_dir() {
                settings_row(ui, false, tr.t("settings.data_dir"), Some(&dir.to_string_lossy()), |ui| {
                    if button(ui, ButtonKind::Secondary, Some(Icon::Folder), tr.t("settings.open")).clicked() {
                        actions.push(UiAction::OpenContainingFolder(dir.join("config.json")));
                    }
                });
            }
        });
        ui.add_space(8.0);
        ui.allocate_space(vec2(1.0, 8.0));
        });
    });
    app.ui.settings_tabs.finish(ui, &out);
    actions
}

fn accent_key(a: Accent) -> &'static str {
    match a {
        Accent::Teal => "accent.teal",
        Accent::Blue => "accent.blue",
        Accent::Violet => "accent.violet",
        Accent::Rose => "accent.rose",
        Accent::Amber => "accent.amber",
        Accent::Green => "accent.green",
    }
}

/// Sinc resampler lengths offered in Settings: Standard and High. Stored smaller values (old
/// configs) show as Standard; the converter raises them to its own floor.
const SINC_TAPS: [usize; 2] = [256, 512];
/// Crossfade lengths offered in Settings (0 = off, gapless).
const CROSSFADE_CHOICES_MS: [u32; 7] = [0, 2_000, 4_000, 6_000, 8_000, 10_000, 12_000];

const NORM_MODES: [NormalizationMode; 3] = [NormalizationMode::Off, NormalizationMode::Track, NormalizationMode::Album];
const XFEED_LEVELS: [CrossfeedLevel; 3] = [CrossfeedLevel::Weak, CrossfeedLevel::Medium, CrossfeedLevel::Strong];

/// Settings → 音質: normalization (+ library analysis), crossfeed, channel tools, low-volume
/// compensation (`app/sound_tools.rs`), auto headroom, dither, exclusive mode (Windows), the device options (macOS) and the live signal path.
fn sound_quality_rows(app: &mut GuiApp, ui: &mut Ui, tr: Tr) {
    let pal = theme::palette(ui);
    let norm = app.normalization();

    // ---- normalization ----
    settings_row(ui, true, tr.t("settings.normalization"), Some(tr.t("settings.normalization_hint")), |ui| {
        let labels = [tr.t("settings.norm_off"), tr.t("settings.norm_track"), tr.t("settings.norm_album")];
        let current = NORM_MODES.iter().position(|m| *m == norm.mode).unwrap_or(1);
        if let Some(i) = fit_segmented(ui, egui::Id::new("settings_norm_mode"), &labels, current) {
            app.set_normalization(Normalization { mode: NORM_MODES[i], ..norm });
        }
    });
    let norm_on = norm.mode != NormalizationMode::Off;
    settings_row(ui, false, tr.t("settings.norm_preamp"), Some(tr.t("settings.norm_preamp_hint")), |ui| {
        ui.add_enabled_ui(norm_on, |ui| {
            let mut pre = norm.preamp_db;
            ui.spacing_mut().slider_width = slider_width(ui, 160.0);
            let resp = ui.add(egui::Slider::new(&mut pre, -15.0..=15.0).step_by(0.5).fixed_decimals(1).suffix(" dB"));
            if resp.changed() {
                app.set_normalization(Normalization { preamp_db: pre, ..norm });
            }
        });
    });
    settings_row(ui, false, tr.t("settings.prevent_clipping"), Some(tr.t("settings.prevent_clipping_hint")), |ui| {
        ui.add_enabled_ui(norm_on, |ui| {
            let mut on = norm.prevent_clipping;
            if toggle_switch(ui, &mut on).changed() {
                app.set_normalization(Normalization { prevent_clipping: on, ..norm });
            }
        });
    });
    settings_row(ui, false, tr.t("settings.analyze"), Some(tr.t("settings.analyze_hint")), |ui| {
        match app.loudness_analysis_progress() {
            Some((done, total)) => {
                let rtl = ui.layout().prefer_right_to_left();
                let cancel = |ui: &mut Ui, app: &mut GuiApp| {
                    if button(ui, ButtonKind::Ghost, Some(Icon::Close), tr.t("settings.analyze_cancel")).clicked() {
                        app.cancel_loudness_analysis();
                    }
                };
                let progress = |ui: &mut Ui| {
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.label(egui::RichText::new(format!("{done} / {total}")).color(pal.text_muted).monospace());
                };
                if rtl {
                    cancel(ui, app);
                    progress(ui);
                } else {
                    progress(ui);
                    cancel(ui, app);
                }
            }
            None => {
                let has_tracks = !app.library.rows.is_empty();
                let r = ui.add_enabled_ui(has_tracks, |ui| button(ui, ButtonKind::Secondary, Some(Icon::Refresh), tr.t("settings.analyze_button"))).inner;
                if r.clicked() {
                    app.analyze_library_loudness();
                }
            }
        }
    });

    // ---- crossfeed ----
    let xf = app.crossfeed();
    settings_row(ui, false, tr.t("settings.crossfeed"), Some(tr.t("settings.crossfeed_hint")), |ui| {
        let rtl = ui.layout().prefer_right_to_left();
        let levels = |ui: &mut Ui| -> Option<CrossfeedLevel> {
            ui.add_enabled_ui(xf.enabled, |ui| {
                let labels = [tr.t("crossfeed.weak"), tr.t("crossfeed.medium"), tr.t("crossfeed.strong")];
                let current = XFEED_LEVELS.iter().position(|l| *l == xf.level).unwrap_or(1);
                fit_segmented(ui, egui::Id::new("settings_xfeed"), &labels, current).map(|i| XFEED_LEVELS[i])
            })
            .inner
        };
        let switch = |ui: &mut Ui| -> Option<bool> {
            let mut on = xf.enabled;
            toggle_switch(ui, &mut on).changed().then_some(on)
        };
        let (level, on) = if rtl {
            let l = levels(ui);
            ui.add_space(8.0);
            (l, switch(ui))
        } else {
            let o = switch(ui);
            ui.add_space(8.0);
            (levels(ui), o)
        };
        let next = Crossfeed { enabled: on.unwrap_or(xf.enabled), level: level.unwrap_or(xf.level) };
        app.set_crossfeed(next);
    });

    app.channel_tools_rows(ui, tr);
    app.volume_compensation_rows(ui, tr);

    // ---- auto headroom ----
    settings_row(ui, false, tr.t("settings.auto_headroom"), Some(tr.t("settings.auto_headroom_hint")), |ui| {
        let mut on = app.auto_headroom();
        if toggle_switch(ui, &mut on).changed() {
            app.set_auto_headroom(on);
        }
    });

    // ---- dither ----
    settings_row(ui, false, tr.t("settings.dither"), Some(tr.t("settings.dither_hint")), |ui| {
        let labels = [tr.t("settings.dither_auto"), tr.t("settings.dither_off")];
        let current = usize::from(app.dither() == DitherMode::Off);
        if let Some(i) = fit_segmented(ui, egui::Id::new("settings_dither"), &labels, current) {
            app.set_dither(if i == 0 { DitherMode::Auto } else { DitherMode::Off });
        }
    });

    // ---- exclusive mode ----
    let supported = crate::presentation::app::EXCLUSIVE_SUPPORTED;
    let hint = if supported { tr.t("settings.exclusive_hint") } else { tr.t("settings.exclusive_unsupported") };
    settings_row(ui, false, tr.t("settings.exclusive"), Some(hint), |ui| {
        ui.add_enabled_ui(supported, |ui| {
            let mut on = app.exclusive_switch_state();
            if toggle_switch(ui, &mut on).changed() {
                app.set_exclusive(on);
            }
        });
    });
    if let Some(reason) = app.exclusive_unavailable_reason().map(str::to_owned).filter(|_| supported) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let (r, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
            paint_icon(ui.painter(), r, Icon::Warning, pal.warning);
            ui.add(egui::Label::new(theme::muted(ui, tr.f("settings.exclusive_failed", &[&reason]))).wrap());
        });
        ui.add_space(12.0);
    }

    // ---- Windows audio enhancements (WASAPI Raw shared stream) ----
    if cfg!(windows) {
        settings_row(ui, false, tr.t("settings.bypass_system_effects"), Some(tr.t("settings.bypass_system_effects_hint")), |ui| {
            let mut on = app.bypass_system_effects();
            if toggle_switch(ui, &mut on).changed() {
                app.set_bypass_system_effects(on);
            }
        });
    }

    // ---- macOS device options (change Audio MIDI Setup for every app) ----
    if cfg!(target_os = "macos") {
        settings_row(ui, false, tr.t("settings.match_device_rate"), Some(tr.t("settings.match_device_rate_hint")), |ui| {
            let mut on = app.match_device_rate();
            if toggle_switch(ui, &mut on).changed() {
                app.set_match_device_rate(on);
            }
        });
        settings_row(ui, false, tr.t("settings.raise_bit_depth"), Some(tr.t("settings.raise_bit_depth_hint")), |ui| {
            let mut on = app.raise_device_bit_depth();
            if toggle_switch(ui, &mut on).changed() {
                app.set_raise_device_bit_depth(on);
            }
        });
    }

    // ---- signal path ----
    let r = ui.available_rect_before_wrap();
    ui.painter().hline(r.x_range(), r.top(), egui::Stroke::new(1.0, pal.border));
    ui.add_space(12.0);
    ui.label(egui::RichText::new(tr.t("settings.signal_path")).color(pal.text));
    ui.add_space(2.0);
    ui.add(egui::Label::new(theme::caption(ui, tr.t("settings.signal_path_hint"))).wrap());
    ui.add_space(10.0);
    let signal = app.signal_path().cloned();
    if app.eq_compare_blind() {
        ui.add(egui::Label::new(theme::muted(ui, tr.t("signal.hidden_blind"))).wrap());
    } else {
        signal_path_view(ui, signal.as_ref(), tr);
    }
    ui.add_space(14.0);
}

/// Settings → 外観 → 「常時表示」 (the display itself: `app/ambient.rs`).
fn ambient_rows(app: &mut GuiApp, ui: &mut Ui, tr: Tr, actions: &mut Vec<UiAction>) {
    use lrc_player_application::config::{AMBIENT_BRIGHTNESS_RANGE, AMBIENT_LYRICS_RANGE};
    let pal = theme::palette(ui);
    let r = ui.available_rect_before_wrap();
    ui.painter().hline(r.x_range(), r.top(), egui::Stroke::new(1.0, pal.border));
    ui.add_space(12.0);
    ui.label(egui::RichText::new(tr.t("settings.ambient")).color(pal.text).strong());
    ui.add_space(2.0);
    ui.add(egui::Label::new(theme::caption(ui, tr.t("settings.ambient_hint"))).wrap());
    ui.add_space(4.0);
    settings_row(ui, true, tr.t("settings.ambient_start_title"), Some(&crate::presentation::ui::shortcuts::platform_keys(tr.t("settings.ambient_start_hint"))), |ui| {
        if button(ui, ButtonKind::Secondary, Some(Icon::OpenWindow), tr.t("settings.ambient_start")).clicked() {
            actions.push(UiAction::ToggleAmbient);
        }
    });
    let (mut save, mut save_soon) = (false, false);
    let a = &mut app.config.ambient;
    settings_row(ui, false, tr.t("settings.ambient_clock"), None, |ui| save |= toggle_switch(ui, &mut a.show_clock).changed());
    settings_row(ui, false, tr.t("settings.ambient_lyrics"), None, |ui| save |= toggle_switch(ui, &mut a.show_lyrics).changed());
    if a.show_lyrics {
        settings_row(ui, false, tr.t("settings.ambient_lyrics_size"), Some(tr.t("settings.ambient_lyrics_size_hint")), |ui| {
            let mut pct = (a.lyrics_scale * 100.0).round();
            ui.spacing_mut().slider_width = slider_width(ui, 160.0);
            let range = *AMBIENT_LYRICS_RANGE.start() * 100.0..=*AMBIENT_LYRICS_RANGE.end() * 100.0;
            if ui.add(egui::Slider::new(&mut pct, range).step_by(5.0).fixed_decimals(0).suffix(" %")).changed() {
                a.lyrics_scale = pct / 100.0;
                save_soon = true;
            }
        });
    }
    settings_row(ui, false, tr.t("settings.ambient_backdrop"), Some(tr.t("settings.ambient_backdrop_hint")), |ui| {
        save |= toggle_switch(ui, &mut a.show_backdrop).changed();
    });
    settings_row(ui, false, tr.t("settings.ambient_brightness"), Some(tr.t("settings.ambient_brightness_hint")), |ui| {
        let (lo, hi) = (*AMBIENT_BRIGHTNESS_RANGE.start() * 100.0, *AMBIENT_BRIGHTNESS_RANGE.end() * 100.0);
        let mut pct = (a.brightness * 100.0).round();
        ui.spacing_mut().slider_width = slider_width(ui, 160.0);
        let resp = ui.add(egui::Slider::new(&mut pct, lo..=hi).step_by(5.0).fixed_decimals(0).suffix(" %"));
        if resp.changed() {
            a.brightness = pct / 100.0;
            save_soon = true;
        }
    });
    settings_row(ui, false, tr.t("settings.ambient_keep_on"), Some(tr.t("settings.ambient_keep_on_hint")), |ui| {
        save |= toggle_switch(ui, &mut a.keep_display_on).changed();
    });
    let mut set_up = false;
    if app.saver_feed.saver.is_some() {
        let (hint, open, keep_on) = if cfg!(target_os = "macos") {
            ("settings.saver_hint_mac", "settings.saver_open_mac", "settings.saver_keep_on_hint_mac")
        } else {
            ("settings.saver_hint", "settings.saver_open", "settings.saver_keep_on_hint")
        };
        settings_row(ui, false, tr.t("settings.saver"), Some(tr.t(hint)), |ui| {
            set_up = button(ui, ButtonKind::Secondary, Some(Icon::OpenWindow), tr.t(open)).clicked();
        });
        settings_row(ui, false, tr.t("settings.saver_keep_on"), Some(tr.t(keep_on)), |ui| {
            save |= toggle_switch(ui, &mut a.saver_keeps_display_on).changed();
        });
        settings_row(ui, false, tr.t("settings.saver_black"), Some(tr.t("settings.saver_black_hint")), |ui| {
            let label = |m: u32| if m == 0 { tr.t("settings.saver_black_never").to_owned() } else { tr.f("settings.saver_black_min", &[&m]) };
            let w = combo_width(ui, 140.0);
            with_max_width(ui, w, |ui| {
                egui::ComboBox::from_id_salt("settings_saver_black").selected_text(label(a.saver_black_after_min)).width(w).truncate().show_ui(ui, |ui| {
                    for m in [0, 1, 5, 10, 30, 60] {
                        save |= ui.selectable_value(&mut a.saver_black_after_min, m, label(m)).changed();
                    }
                })
            });
        });
    }
    if set_up {
        app.set_up_saver();
    }
    if save {
        app.save_config();
    } else if save_soon {
        app.save_config_soon();
    }
}

/// Settings → 歌詞 → 「デスクトップ歌詞」 (the window itself: `app/desktop_lyrics.rs`).
fn desktop_lyrics_rows(app: &mut GuiApp, ui: &mut Ui, tr: Tr) {
    use lrc_player_application::config::DESKTOP_LYRICS_FONT_RANGE;
    let pal = theme::palette(ui);
    let r = ui.available_rect_before_wrap();
    ui.painter().hline(r.x_range(), r.top(), egui::Stroke::new(1.0, pal.border));
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let (r, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
        paint_icon(ui.painter(), r, Icon::DesktopLyrics, pal.text_muted);
        ui.label(egui::RichText::new(tr.t("settings.desktop_lyrics")).color(pal.text).strong());
    });
    ui.add_space(2.0);
    ui.add(egui::Label::new(theme::caption(ui, tr.t("settings.desktop_lyrics_hint"))).wrap());
    ui.add_space(4.0);

    let ctx = ui.ctx().clone();
    let enabled = app.config.desktop_lyrics.enabled;
    settings_row(ui, true, tr.t("desktop_lyrics.toggle"), None, |ui| {
        let mut on = enabled;
        if toggle_switch(ui, &mut on).changed() {
            app.toggle_desktop_lyrics(&ctx);
        }
    });
    let mut changed = false;
    let mut save_now = false;
    let dl = &mut app.config.desktop_lyrics;
    settings_row(ui, false, tr.t("settings.desktop_lyrics_font"), None, |ui| {
        ui.spacing_mut().slider_width = slider_width(ui, 160.0);
        let resp = ui.add(egui::Slider::new(&mut dl.font_size, DESKTOP_LYRICS_FONT_RANGE).step_by(1.0).fixed_decimals(0).suffix(" pt"));
        changed |= resp.changed();
        save_now |= resp.drag_stopped() || (resp.changed() && !resp.dragged());
    });
    settings_row(ui, false, tr.t("settings.desktop_lyrics_opacity"), None, |ui| {
        let mut pct = (dl.opacity * 100.0).round();
        ui.spacing_mut().slider_width = slider_width(ui, 160.0);
        let resp = ui.add(egui::Slider::new(&mut pct, 0.0..=100.0).step_by(5.0).fixed_decimals(0).suffix(" %"));
        if resp.changed() {
            dl.opacity = pct / 100.0;
            changed = true;
        }
        save_now |= resp.drag_stopped() || (resp.changed() && !resp.dragged());
    });
    settings_row(ui, false, tr.t("settings.desktop_lyrics_next_line"), None, |ui| {
        save_now |= toggle_switch(ui, &mut dl.show_next_line).changed();
    });
    settings_row(ui, false, tr.t("settings.desktop_lyrics_title"), None, |ui| {
        save_now |= toggle_switch(ui, &mut dl.show_title).changed();
    });
    settings_row(ui, false, tr.t("settings.desktop_lyrics_artwork"), Some(tr.t("settings.desktop_lyrics_artwork_hint")), |ui| {
        save_now |= toggle_switch(ui, &mut dl.show_artwork).changed();
    });
    let mut lock = dl.locked;
    settings_row(ui, false, tr.t("settings.desktop_lyrics_lock"), Some(tr.t("settings.desktop_lyrics_lock_hint")), |ui| {
        if toggle_switch(ui, &mut lock).changed() {
            app.set_desktop_lyrics_locked(&ctx, lock);
        }
    });
    settings_row(ui, false, tr.t("settings.desktop_lyrics_reset"), Some(tr.t("settings.desktop_lyrics_reset_hint")), |ui| {
        if button(ui, ButtonKind::Secondary, Some(Icon::Undo), tr.t("settings.desktop_lyrics_reset")).clicked() {
            app.reset_desktop_lyrics_position(&ctx);
        }
    });
    if save_now {
        app.save_config();
    } else if changed {
        app.save_config_soon();
    }
}
