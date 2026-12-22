//! The Library page without tracks: no folder, the first scan, nothing found.

use super::*;

#[test]
#[ignore = "renders PNGs with wgpu; run manually"]
fn library_without_tracks() {
    let [min_w, min_h] = crate::presentation::ui::shell::MIN_WINDOW_SIZE;
    for (dark, language, tag) in
        [(true, Language::Ja, "ja_dark"), (false, Language::Ja, "ja_light"), (true, Language::En, "en_dark"), (false, Language::En, "en_light")]
    {
        let dir = tempfile::tempdir().unwrap();
        let mut h = harness(dark);
        let ctx = h.ctx.clone();
        let theme = if dark { Theme::Dark } else { Theme::Light };
        *h.state_mut() = Some(GuiApp::with_options(
            &ctx,
            AppOptions {
                persist: false,
                engine: false,
                meta_path: Some(dir.path().join("meta_cache.db")),
                config: Some(Config { theme, language, ..Config::default() }),
                load_fonts: true,
                media_controls: false,
                ..Default::default()
            },
        ));
        pump(&mut h, 20.0, |a| a.ui.fonts_rx.is_none() && a.library.loaded);
        with_app(&mut h, |a| a.navigate(Page::Library));
        for (w, ht) in [(1280.0, 800.0), (min_w, min_h)] {
            h.set_size(Vec2::new(w, ht));
            let states: [(&str, bool, bool, &str); 4] = [
                ("none", false, false, ""),
                ("listing", true, true, "Scan started"),
                ("reading", true, true, "Scan progress: x"),
                ("nothing", true, false, "Scan completed: changed=0"),
            ];
            for (name, folder, scanning, status) in states {
                with_app(&mut h, |a| {
                    a.scan_targets = if folder { vec!["/home/me/Music".into()] } else { Vec::new() };
                    a.scanning = scanning;
                    a.scan_counts = if name == "reading" { (Some(5_678), Some(1_234), Some(1_200)) } else { (Some(0), Some(0), Some(0)) };
                    a.last_scan_status = Some(status.into());
                });
                shoot(&mut h, &format!("library_{name}_{w}x{ht}_{tag}"));
            }
        }
    }
}
