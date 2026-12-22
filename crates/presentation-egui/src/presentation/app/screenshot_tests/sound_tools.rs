//! Channel tools and low-volume compensation: the rows in Settings and the signal path.

use super::*;
use lrc_player_application::config::{ChannelSwapSetting, ChannelToolsSetting, VolumeCompensationSetting};
use lrc_player_application::infrastructure::audio::engine::{ChannelSwap, ChannelTools, LowVolumeBoost};

#[test]
#[ignore = "renders PNGs with wgpu; run manually"]
fn sound_tools() {
    let [min_w, min_h] = crate::presentation::ui::shell::MIN_WINDOW_SIZE;
    for (dark, lang, tag) in [(true, Language::Ja, "ja_dark"), (false, Language::Ja, "ja_light"), (true, Language::En, "en_dark"), (false, Language::En, "en_light")] {
        let fx = fixture();
        let mut h = start(&fx, dark, lang);
        let path = fx.paths[0].clone();
        with_app(&mut h, |a| {
            let tools = ChannelTools { swap: ChannelSwap::BeforeEq, balance: -0.2, invert_left: true, invert_right: false };
            let boost = LowVolumeBoost { low_db: 5.2, high_db: 2.6 };
            a.engine_snapshot = Some(snapshot(SignalPath { channel_tools: Some(tools), low_volume: Some(boost), ..processed_chain() }, &path));
            a.volume = 0.6;
            a.navigate(Page::Settings);
        });
        // The whole section, neutral and with everything on.
        for (name, on) in [("off", false), ("on", true)] {
            with_app(&mut h, |a| {
                if on {
                    a.set_channel_tools(ChannelToolsSetting { swap: ChannelSwapSetting::BeforeEq, balance: -0.2, invert_left: true, invert_right: false });
                    a.set_volume_compensation(VolumeCompensationSetting { enabled: true, ..Default::default() });
                }
            });
            for (w, collapsed) in [(1000.0, false), (min_w, false), (400.0, true)] {
                h.set_size(Vec2::new(w, 1900.0));
                with_app(&mut h, |a| {
                    a.ui.sidebar.collapsed = collapsed;
                    a.ui.settings_tabs.go_to(crate::presentation::app::pages::SettingsSection::Sound);
                });
                shoot(&mut h, &format!("tools_{name}_{w}_{tag}"));
            }
        }
        with_app(&mut h, |a| {
            a.navigate(Page::Library);
            a.ui.signal_open = true;
        });
        for (w, ht, collapsed) in [(1280.0, 800.0, false), (min_w, min_h, false), (400.0, 640.0, true)] {
            h.set_size(Vec2::new(w, ht));
            with_app(&mut h, |a| a.ui.sidebar.collapsed = collapsed);
            shoot(&mut h, &format!("tools_signal_{w}x{ht}_{tag}"));
        }
    }
}
