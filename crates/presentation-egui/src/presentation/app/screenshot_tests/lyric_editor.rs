//! The lyric timing editor and its entry points and questions, in both languages and themes,
//! from the minimum window to a wide one.

use super::*;
use crate::presentation::app::lyric_editor_dialogs::{Leave, LyricEditorModal};
use crate::presentation::app::Modal;
use crate::presentation::ui::{views::lyric_editor::LyricEditorAction as A, UiAction};
use egui_kittest::kittest::Queryable;

/// Everything a save has to mention: an offset tag, a row with two times, word timing, untimed
/// lines, a comment.
const MIXED: &str = "[ti:夜の灯台]\n[offset:200]\n# memo\n\
[00:10.00]最終電車を見送ってから歩く\n\
[00:18.00]<00:18.00>「ただいま」<00:19.20>波に<00:19.80>言った\n\
[00:14.00]街灯の影が線路に伸びる夜\n\
[00:22.00][01:10.00]遠く灯台が夜空を照らした、とても長い歌詞の行が画面の幅に収まらないときは最後を省略して表示する\n\
窓に映るのは眠たげな海の色\n\
Don't look back, the harbour lights are burning low\n\
[00:34.00]\n\
改札を抜けた先に\n";

fn act(h: &mut H<'_>, action: A) {
    let ctx = h.ctx.clone();
    with_app(h, |a| {
        a.dispatch(&ctx, UiAction::LyricEditor(action));
        a.ui.toasts = Default::default();
    });
}

#[test]
#[ignore = "renders PNGs with wgpu; run manually"]
fn lyric_timing_editor() {
    let [min_w, min_h] = crate::presentation::ui::shell::MIN_WINDOW_SIZE;
    for (dark, lang, tag) in [(true, Language::Ja, "ja_dark"), (false, Language::Ja, "ja_light"), (true, Language::En, "en_dark"), (false, Language::En, "en_light")] {
        let fx = fixture();
        let mut h = start(&fx, dark, lang);
        let lrc = Path::new(&fx.paths[0]).with_extension("lrc");
        let shoot_sizes = |h: &mut H<'_>, name: &str| {
            for (w, ht, collapsed) in [(1280.0, 800.0, false), (min_w, min_h, false), (400.0, 640.0, true)] {
                h.set_size(Vec2::new(w, ht));
                with_app(h, |a| a.ui.sidebar.collapsed = collapsed);
                shoot(h, &format!("lyric_edit_{name}_{w}x{ht}_{tag}"));
            }
            with_app(h, |a| a.ui.sidebar.collapsed = false);
            h.set_size(SIZE);
            h.run_steps(3);
        };

        // Entry points: the lyrics menu, and tracks without (timed) lyrics.
        with_app(&mut h, |a| {
            a.ui.right_panel = None;
            a.navigate(Page::NowPlaying);
        });
        h.run_steps(3);
        let menu = {
            let c = h.state().as_ref().unwrap().ui.now.layout.unwrap().lyrics;
            // (the ⋮ button follows the offset group)
            egui::pos2(c.left() + 8.0 + 27.0 + 68.0 + 27.0 + 28.0 + 24.0, c.bottom() - 20.0)
        };
        click_at(&mut h, menu, egui::PointerButton::Primary);
        shoot(&mut h, &format!("lyric_edit_menu_{tag}"));
        h.key_press(egui::Key::Escape);
        h.remove_cursor();
        h.run_steps(2);
        for (name, text) in [("none", None), ("untimed", Some("one\ntwo"))] {
            with_app(&mut h, |a| {
                a.lyrics_candidates.clear();
                a.selected_lyrics_index = None;
                a.loaded_timeline = None;
                a.ui.tag_lyrics = text.map(|t| (a.play_path.clone(), t.into()));
                a.navigate(Page::NowPlaying);
            });
            shoot_sizes(&mut h, &format!("offer_{name}"));
            with_app(&mut h, |a| {
                a.navigate(Page::Library);
                a.ui.right_panel = Some(RightPanel::Lyrics);
            });
            shoot(&mut h, &format!("lyric_edit_offer_{name}_panel_{tag}"));
            with_app(&mut h, |a| a.ui.right_panel = None);
        }
        with_app(&mut h, |a| a.ui.tag_lyrics = None);
        act(&mut h, A::Open);
        shoot_sizes(&mut h, "paste");
        with_app(&mut h, |a| a.ui.modal = None);

        // The editor with a bit of everything.
        std::fs::write(&lrc, MIXED).unwrap();
        with_app(&mut h, |a| {
            a.set_lyrics_candidates(lrc_player_application::infrastructure::lyrics::Lyrics::rank_candidates([lrc.clone()]));
            a.set_lyrics_shift(1, 0);
            a.play_position_ms = 15_230;
        });
        act(&mut h, A::Open);
        act(&mut h, A::Select(1));
        act(&mut h, A::Nudge(10));
        shoot_sizes(&mut h, "mixed");
        with_app(&mut h, |a| a.ui.right_panel = Some(RightPanel::Lyrics));
        shoot_sizes(&mut h, "with_panel");
        with_app(&mut h, |a| a.ui.right_panel = None);
        act(&mut h, A::Select(3));
        act(&mut h, A::StartEdit);
        shoot_sizes(&mut h, "typing");
        act(&mut h, A::EndEdit);

        for (name, modal) in [
            ("check", LyricEditorModal::Check { leave: None }),
            ("unsaved", LyricEditorModal::Unsaved { leave: Leave::Close }),
            ("quit", LyricEditorModal::Unsaved { leave: Leave::Quit }),
            ("changed", LyricEditorModal::Overwrite { missing: false, leave: None }),
            ("missing", LyricEditorModal::Overwrite { missing: true, leave: None }),
        ] {
            with_app(&mut h, |a| a.ui.modal = Some(Modal::LyricEditor(modal)));
            shoot_sizes(&mut h, &format!("dialog_{name}"));
        }
        with_app(&mut h, |a| a.ui.modal = None);

        // Row menu.
        h.run_steps(3);
        let row = h.get_by_label_contains("海の色").rect().center();
        click_at(&mut h, row, egui::PointerButton::Secondary);
        shoot(&mut h, &format!("lyric_edit_row_menu_{tag}"));
        h.key_press(egui::Key::Escape);
        h.remove_cursor();

        // Another track was loaded.
        with_app(&mut h, |a| a.on_track_changed(Some(1), fx.paths[1].clone()));
        shoot_sizes(&mut h, "away");

        // A long lyric, near its end, paused.
        let ctx = h.ctx.clone();
        with_app(&mut h, |a| a.finish_leaving_lyric_editor(&ctx, Leave::Close));
        let long: String = (0..500).map(|i| format!("[{:02}:{:02}.00]歌詞の行 {i}\n", i / 60, i % 60)).collect();
        std::fs::write(&lrc, long).unwrap();
        with_app(&mut h, |a| {
            a.on_track_changed(Some(0), fx.paths[0].clone());
            a.playback_state = PlaybackState::Paused;
            a.set_lyrics_candidates(lrc_player_application::infrastructure::lyrics::Lyrics::rank_candidates([lrc.clone()]));
        });
        act(&mut h, A::Open);
        act(&mut h, A::Select(470));
        act(&mut h, A::MoveSelection(1));
        shoot_sizes(&mut h, "long_paused");
    }
}
