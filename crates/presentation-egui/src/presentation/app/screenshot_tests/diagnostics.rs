//! The diagnostic report: its row in Settings and its dialog.

use super::*;
use crate::presentation::app::Modal;

#[test]
#[ignore = "renders PNGs with wgpu; run manually"]
fn diagnostic_report() {
    let [min_w, min_h] = crate::presentation::ui::shell::MIN_WINDOW_SIZE;
    for (dark, lang, tag) in [(true, Language::Ja, "ja_dark"), (false, Language::Ja, "ja_light"), (true, Language::En, "en_dark"), (false, Language::En, "en_light")] {
        let fx = fixture();
        let mut h = start(&fx, dark, lang);
        with_app(&mut h, |a| a.navigate(Page::Settings));
        h.set_size(Vec2::new(min_w, min_h));
        h.run_steps(3);
        // The row is at the end of the page.
        for _ in 0..40 {
            h.event(egui::Event::PointerMoved(egui::pos2(500.0, 300.0)));
            h.event(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(0.0, -600.0),
                phase: egui::TouchPhase::Move,
                modifiers: Default::default(),
            });
            h.run_steps(2);
        }
        shoot(&mut h, &format!("report_row_{tag}"));
        for include_private in [false, true] {
            with_app(&mut h, |a| a.ui.modal = Some(Modal::Report { include_private }));
            for (w, ht, collapsed) in [(1280.0, 800.0, false), (min_w, min_h, false), (400.0, 640.0, true)] {
                h.set_size(Vec2::new(w, ht));
                with_app(&mut h, |a| a.ui.sidebar.collapsed = collapsed);
                shoot(&mut h, &format!("report_dialog_{include_private}_{w}x{ht}_{tag}"));
            }
        }
    }
}
