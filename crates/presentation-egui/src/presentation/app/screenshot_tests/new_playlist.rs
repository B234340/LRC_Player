//! "New playlist…" in the track menu, its dialog and toast, and the "+" in the sidebar.

use super::*;
use crate::presentation::ui::Tr;
use egui_kittest::kittest::Queryable;

#[test]
#[ignore = "renders PNGs with wgpu; run manually"]
fn new_playlist_from_tracks() {
    let [min_w, min_h] = crate::presentation::ui::shell::MIN_WINDOW_SIZE;
    let fx = fixture();
    for (dark, lang, tag) in [(true, Language::Ja, "ja_dark"), (false, Language::En, "en_light")] {
        let tr = if lang == Language::Ja { Tr::JA } else { Tr::EN };
        for (w, ht) in [(1280.0, 800.0), (min_w, min_h)] {
            let mut h = start(&fx, dark, lang);
            h.set_size(Vec2::new(w, ht));
            with_app(&mut h, |a| {
                a.ui.right_panel = None;
                a.ui.toasts = Default::default();
                a.navigate(Page::Library);
            });
            h.run_steps(3);
            let row = egui::pos2(440.0, 223.0);
            click_at(&mut h, row, egui::PointerButton::Secondary);
            h.run_steps(2);
            let sub = h.get_by_label_contains(tr.t("menu.add_to_playlist")).rect().center();
            click_at(&mut h, sub, egui::PointerButton::Primary);
            h.run_steps(4);
            shoot(&mut h, &format!("new_playlist_menu_{w}x{ht}_{tag}"));
            h.key_press(egui::Key::Escape);
            h.key_press(egui::Key::Escape);
            h.run_steps(2);
            let ctx = h.ctx.clone();
            let paths = fx.paths[..3].iter().map(Into::into).collect();
            with_app(&mut h, |a| a.dispatch(&ctx, crate::presentation::ui::UiAction::NewPlaylist(paths)));
            shoot(&mut h, &format!("new_playlist_dialog_{w}x{ht}_{tag}"));
            h.key_press(egui::Key::Enter);
            h.run_steps(3);
            // The tooltip of the "+".
            h.hover_at(egui::pos2(198.0, 359.0));
            shoot(&mut h, &format!("new_playlist_toast_{w}x{ht}_{tag}"));
            h.remove_cursor();
        }
    }
}
