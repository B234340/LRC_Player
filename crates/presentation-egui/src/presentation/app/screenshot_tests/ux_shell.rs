//! States of the window frame: the volume in numbers after a step, a list with the right panel
//! in small windows, the offset tooltips.

use super::*;
use crate::presentation::ui::UiAction;

const LOOKS: [(bool, Language, &str); 4] =
    [(true, Language::Ja, "ja_dark"), (false, Language::Ja, "ja_light"), (true, Language::En, "en_dark"), (false, Language::En, "en_light")];

#[test]
#[ignore = "renders PNGs with wgpu; run manually"]
fn volume_steps() {
    let [min_w, min_h] = crate::presentation::ui::shell::MIN_WINDOW_SIZE;
    let fx = fixture();
    for (dark, lang, tag) in LOOKS {
        let mut h = start(&fx, dark, lang);
        let ctx = h.ctx.clone();
        with_app(&mut h, |a| {
            a.ui.right_panel = None;
            a.navigate(Page::Library);
        });
        for (w, ht) in [(1280.0, 800.0), (min_w, min_h)] {
            h.set_size(Vec2::new(w, ht));
            for muted in [false, true] {
                with_app(&mut h, |a| {
                    a.set_volume(0.6);
                    a.set_muted(muted);
                    a.dispatch(&ctx, UiAction::StepVolume(-1.0));
                    // (longer than taking the picture)
                    a.ui.show_volume_until = Some(Instant::now() + Duration::from_secs(60));
                });
                shoot(&mut h, &format!("volume_{}_{w}x{ht}_{tag}", if muted { "muted" } else { "step" }));
            }
        }
    }
}
