//! The album page: search, order, no match.

use super::*;

#[test]
#[ignore = "renders PNGs with wgpu; run manually"]
fn album_search_and_order() {
    let [min_w, min_h] = crate::presentation::ui::shell::MIN_WINDOW_SIZE;
    let fx = fixture();
    for (dark, lang, tag) in [(true, Language::Ja, "ja_dark"), (false, Language::En, "en_light")] {
        for (w, ht) in [(1280.0, 800.0), (min_w, min_h)] {
            let mut h = start(&fx, dark, lang);
            h.set_size(Vec2::new(w, ht));
            with_app(&mut h, |a| {
                a.ui.right_panel = None;
                a.navigate(Page::Albums);
            });
            shoot(&mut h, &format!("albums_all_{w}x{ht}_{tag}"));
            with_app(&mut h, |a| {
                a.ui.album_sort = crate::presentation::app::AlbumSort::Year;
                a.ui.album_query = "a".into();
            });
            shoot(&mut h, &format!("albums_found_{w}x{ht}_{tag}"));
            with_app(&mut h, |a| {
                a.ui.album_query = "zzz".into();
                a.ui.right_panel = Some(RightPanel::Lyrics);
            });
            shoot(&mut h, &format!("albums_no_match_{w}x{ht}_{tag}"));
        }
    }
}
