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

/// Every page and the timing editor with the right panel open, at the minimum size and where
/// only the sidebar folds.
#[test]
#[ignore = "renders PNGs with wgpu; run manually"]
fn right_panel_in_small_windows() {
    use crate::presentation::ui::views::lyric_editor::LyricEditorAction as A;
    let [min_w, min_h] = crate::presentation::ui::shell::MIN_WINDOW_SIZE;
    let fx = fixture();
    for (dark, lang, tag) in LOOKS {
        let mut h = start(&fx, dark, lang);
        let ctx = h.ctx.clone();
        for (w, ht) in [(min_w, min_h), (860.0, 640.0)] {
            h.set_size(Vec2::new(w, ht));
            for (panel, name) in [(RightPanel::Queue, "queue"), (RightPanel::Lyrics, "lyrics")] {
                let pages = [(Page::Library, "library"), (Page::NowPlaying, "now"), (Page::Settings, "settings"), (Page::Albums, "albums")];
                for (page, page_name) in pages {
                    if panel == RightPanel::Lyrics && page != Page::Library {
                        continue;
                    }
                    with_app(&mut h, |a| {
                        a.ui.right_panel = Some(panel);
                        a.navigate(page);
                    });
                    shoot(&mut h, &format!("panel_{page_name}_{name}_{w}x{ht}_{tag}"));
                }
            }
            // Unfolded by hand.
            with_app(&mut h, |a| {
                a.navigate(Page::Library);
                a.ui.keep_sidebar = true;
            });
            shoot(&mut h, &format!("panel_unfolded_{w}x{ht}_{tag}"));
            with_app(&mut h, |a| a.ui.keep_sidebar = false);
            with_app(&mut h, |a| a.dispatch(&ctx, UiAction::LyricEditor(A::Open)));
            shoot(&mut h, &format!("panel_editor_waits_{w}x{ht}_{tag}"));
            with_app(&mut h, |a| {
                if a.shown_right_panel().is_none() {
                    a.dispatch(&ctx, UiAction::ToggleRightPanel(RightPanel::Lyrics));
                }
            });
            shoot(&mut h, &format!("panel_editor_asked_{w}x{ht}_{tag}"));
            with_app(&mut h, |a| a.dispatch(&ctx, UiAction::LyricEditor(A::Close)));
        }
    }
}
