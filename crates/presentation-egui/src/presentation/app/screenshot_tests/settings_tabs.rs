//! The Settings page with its tabs.

use super::*;
use crate::presentation::app::pages::SettingsSection;

#[test]
#[ignore = "renders PNGs with wgpu; run manually"]
fn settings_tabs() {
    let [min_w, min_h] = crate::presentation::ui::shell::MIN_WINDOW_SIZE;
    let fx = fixture();
    for (dark, lang, tag) in [(true, Language::Ja, "ja_dark"), (false, Language::En, "en_light")] {
        let mut h = start(&fx, dark, lang);
        with_app(&mut h, |a| a.navigate(Page::Settings));
        for (w, ht, collapsed) in [(1280.0, 800.0, false), (min_w, min_h, false), (400.0, 640.0, true)] {
            h.set_size(Vec2::new(w, ht));
            for s in [SettingsSection::Appearance, SettingsSection::Playback, SettingsSection::Sound, SettingsSection::About] {
                with_app(&mut h, |a| {
                    a.ui.right_panel = None;
                    a.ui.sidebar.collapsed = collapsed;
                    a.ui.settings_tabs.go_to(s);
                });
                shoot(&mut h, &format!("tabs_{s:?}_{w}x{ht}_{tag}"));
            }
        }
    }
}
