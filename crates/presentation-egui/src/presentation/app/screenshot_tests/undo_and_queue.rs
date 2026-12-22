//! The queue in its shuffled order.

use super::*;
use crate::presentation::app::RepeatMode;

const LOOKS: [(bool, Language, &str); 4] =
    [(true, Language::Ja, "ja_dark"), (false, Language::Ja, "ja_light"), (true, Language::En, "en_dark"), (false, Language::En, "en_light")];

#[test]
#[ignore = "renders PNGs with wgpu; run manually"]
fn shuffled_queue() {
    let [min_w, min_h] = crate::presentation::ui::shell::MIN_WINDOW_SIZE;
    let fx = fixture();
    for (dark, lang, tag) in LOOKS {
        let mut h = start(&fx, dark, lang);
        with_app(&mut h, |a| {
            // In the middle of the cycle.
            a.set_shuffle(true);
            let current = a.navigator.order()[3];
            a.on_track_changed(Some(current), a.queue[current].clone());
        });
        for (w, ht) in [(1280.0, 800.0), (min_w, min_h)] {
            h.set_size(Vec2::new(w, ht));
            for (repeat, name) in [(RepeatMode::Off, "off"), (RepeatMode::All, "all"), (RepeatMode::One, "one")] {
                with_app(&mut h, |a| {
                    a.set_repeat(repeat);
                    a.navigate(Page::Queue);
                    a.ui.right_panel = None;
                });
                shoot(&mut h, &format!("shuffled_page_{name}_{w}x{ht}_{tag}"));
                with_app(&mut h, |a| {
                    a.navigate(Page::Library);
                    a.ui.right_panel = Some(RightPanel::Queue);
                });
                shoot(&mut h, &format!("shuffled_panel_{name}_{w}x{ht}_{tag}"));
            }
        }
    }
}
