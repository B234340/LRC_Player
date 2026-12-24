//! The always-on display: with lyrics, without, nothing playing, just opened, small windows,
//! and its settings.

use super::*;
use crate::presentation::ui::UiAction;

#[test]
#[ignore = "renders PNGs with wgpu; run manually"]
fn ambient_display() {
    let fx = fixture();
    for (lang, tag) in [(Language::Ja, "ja"), (Language::En, "en")] {
        let mut h = start(&fx, true, lang);
        let ctx = h.ctx.clone();
        // (English: only the long date matters)
        let sizes = [(1280.0, 800.0), (800.0, 1280.0), (1920.0, 1080.0), (1080.0, 1920.0), (3440.0, 1440.0)];
        for (w, ht) in sizes.into_iter().take(if lang == Language::Ja { 5 } else { 2 }) {
            h.set_size(Vec2::new(w, ht));
            with_app(&mut h, |a| {
                stage(a, &fx);
                a.dispatch(&ctx, UiAction::ToggleAmbient);
            });
            pump(&mut h, 5.0, |a| a.play_artwork_handle.is_some() && a.loaded_timeline.is_some());
            with_app(&mut h, |a| {
                a.play_duration_ms = Some(SONGS[0].3);
                a.play_position_ms = 24_100;
            });
            shoot(&mut h, &format!("ambient_lyrics_{w}x{ht}_{tag}"));
            // The other arrangement, shown at once.
            with_app(&mut h, |a| {
                a.ui.ambient.view = Default::default();
                a.ui.ambient.set_track_no(1);
            });
            shoot(&mut h, &format!("ambient_exchanged_{w}x{ht}_{tag}"));
            with_app(&mut h, |a| {
                a.ui.ambient.view = Default::default();
                a.ui.ambient.set_track_no(0);
            });
            for scale in [0.6, 2.0] {
                with_app(&mut h, |a| a.config.ambient.lyrics_scale = scale);
                shoot(&mut h, &format!("ambient_size{scale}_{w}x{ht}_{tag}"));
            }
            with_app(&mut h, |a| a.config.ambient.lyrics_scale = 1.0);
            with_app(&mut h, |a| a.config.ambient.show_backdrop = false);
            shoot(&mut h, &format!("ambient_black_{w}x{ht}_{tag}"));
            with_app(&mut h, |a| a.config.ambient.show_backdrop = true);
            with_app(&mut h, |a| {
                a.ui.ambient.view.hold_controls();
                a.ui.show_volume_until = Some(std::time::Instant::now() + std::time::Duration::from_secs(2));
            });
            shoot(&mut h, &format!("ambient_controls_{w}x{ht}_{tag}"));
            with_app(&mut h, |a| a.config.ambient.show_lyrics = false);
            shoot(&mut h, &format!("ambient_track_{w}x{ht}_{tag}"));
            with_app(&mut h, |a| {
                a.config.ambient.show_lyrics = true;
                a.play_path.clear();
            });
            shoot(&mut h, &format!("ambient_clock_{w}x{ht}_{tag}"));
            with_app(&mut h, |a| a.dispatch(&ctx, UiAction::ToggleAmbient));
        }
    }
    for (dark, lang, tag) in [(true, Language::Ja, "ja_dark"), (false, Language::En, "en_light")] {
        let mut h = start(&fx, dark, lang);
        with_app(&mut h, |a| {
            a.ui.right_panel = None;
            a.navigate(Page::Settings);
            // (the rows for the screen saver, which exist only where there is one)
            a.saver_feed.saver = Some("LRCPlayer.scr".into());
        });
        for (w, ht) in [(1280.0, 1800.0), (741.0, 1800.0)] {
            h.set_size(Vec2::new(w, ht));
            shoot(&mut h, &format!("ambient_settings_{w}_{tag}"));
        }
    }
}
