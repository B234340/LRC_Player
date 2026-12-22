//! The choice of lyrics in the ⋮ menu, and the toasts of a change.

use super::*;
use crate::presentation::ui::{Tr, UiAction};
use egui_kittest::kittest::Queryable;
use lrc_player_application::infrastructure::lyrics::Lyrics;

const LOOKS: [(bool, Language, &str); 4] =
    [(true, Language::Ja, "ja_dark"), (false, Language::Ja, "ja_light"), (true, Language::En, "en_dark"), (false, Language::En, "en_light")];

#[test]
#[ignore = "renders PNGs with wgpu; run manually"]
fn lyric_files_menu() {
    let [min_w, min_h] = crate::presentation::ui::shell::MIN_WINDOW_SIZE;
    for (dark, lang, tag) in LOOKS {
        let fx = fixture();
        let tr = if lang == Language::Ja { Tr::JA } else { Tr::EN };
        let track = PathBuf::from(&fx.paths[0]);
        let dir = track.parent().unwrap().join("歌詞フォルダー");
        std::fs::create_dir_all(&dir).unwrap();
        let long = dir.join("夜の灯台 - 宮沢ひかり (Remastered 2024, とても長いファイル名の別バージョン).lrc");
        std::fs::write(&long, "[00:10.00]別の歌詞\n[00:20.00]二行目\n").unwrap();
        std::fs::write(dir.join("untimed.lrc"), "one\ntwo\n").unwrap();
        let mut h = start(&fx, dark, lang);
        let ctx = h.ctx.clone();
        let open_menu = |h: &mut H<'_>, size: (f32, f32), panel: bool| {
            h.run_steps(3);
            // (the ⋮ button follows the offset group)
            let bar = if panel {
                egui::pos2((size.0 - 344.0).max(82.0), size.1 - 92.0)
            } else {
                h.state().as_ref().unwrap().ui.now.layout.unwrap().lyrics.left_bottom()
            };
            click_at(h, bar + Vec2::new(182.0, -20.0), egui::PointerButton::Primary);
            h.run_steps(2);
        };
        for (w, ht) in [(1280.0, 800.0), (min_w, min_h), (400.0, 640.0)] {
            h.set_size(Vec2::new(w, ht));
            for (panel, place) in [(None, "page"), (Some(RightPanel::Lyrics), "panel")] {
                with_app(&mut h, |a| {
                    a.ui.sidebar.collapsed = w < 500.0;
                    a.ui.right_panel = panel;
                    a.navigate(if panel.is_some() { Page::Library } else { Page::NowPlaying });
                    a.ui.toasts = Default::default();
                    let lrc = track.with_extension("lrc");
                    a.set_lyrics_candidates(Lyrics::rank_candidates([lrc.clone()]));
                });
                open_menu(&mut h, (w, ht), panel.is_some());
                shoot(&mut h, &format!("lyric_files_one_{place}_{w}x{ht}_{tag}"));
                h.key_press(egui::Key::Escape);
                h.remove_cursor();
                with_app(&mut h, |a| {
                    let mut found = Lyrics::rank_candidates([track.with_extension("lrc"), dir.join("untimed.lrc")]);
                    found.extend(Lyrics::embedded_candidate(&track, "[00:01.00]tags\n[00:02.00]two\n"));
                    a.set_lyrics_candidates(found);
                    a.attach_lrc(&long);
                    a.ui.toasts = Default::default();
                });
                open_menu(&mut h, (w, ht), panel.is_some());
                shoot(&mut h, &format!("lyric_files_many_{place}_{w}x{ht}_{tag}"));
                // The row of the lyrics in the tags works with the mouse.
                if w > 1000.0 {
                    let row = h.get_by_label_contains(tr.t("lyrics.from_tags")).rect().center();
                    with_app(&mut h, |a| a.set_lyrics_offset(300));
                    click_at(&mut h, row, egui::PointerButton::Primary);
                    h.run_steps(2);
                    with_app(&mut h, |a| assert_eq!(a.lyrics_path_in_use().as_deref(), track.to_str()));
                }
                h.key_press(egui::Key::Escape);
                h.remove_cursor();
                with_app(&mut h, |a| {
                    a.ui.toasts = Default::default();
                    a.dispatch(&ctx, UiAction::ChooseLyrics { track: a.play_path.clone(), path: track.clone() });
                    a.set_lyrics_offset(500);
                    a.dispatch(&ctx, UiAction::ChooseLyrics { track: a.play_path.clone(), path: long.clone() });
                    let (path, in_use) = (long.clone(), a.lyrics_path_in_use().unwrap());
                    a.offer_fetched_lyrics(&a.play_path.clone(), &path, false, in_use);
                });
                h.run_steps(2);
                shoot(&mut h, &format!("lyric_files_toasts_{place}_{w}x{ht}_{tag}"));
                with_app(&mut h, |a| {
                    a.ui.toasts = Default::default();
                    a.dispatch(&ctx, UiAction::UnassignLyrics(long.clone()));
                });
                shoot(&mut h, &format!("lyric_files_unassigned_{place}_{w}x{ht}_{tag}"));
            }
        }
    }
}
