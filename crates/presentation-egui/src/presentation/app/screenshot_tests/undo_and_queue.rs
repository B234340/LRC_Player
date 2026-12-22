//! The queue in its shuffled order, and the toasts that offer to undo an edit.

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

/// The toasts that offer an undo, with short and long names, and the tooltips on the folders page.
#[test]
#[ignore = "renders PNGs with wgpu; run manually"]
fn undo_toasts() {
    use crate::presentation::ui::UiAction;
    let [min_w, min_h] = crate::presentation::ui::shell::MIN_WINDOW_SIZE;
    let fx = fixture();
    for (dark, lang, tag) in LOOKS {
        let mut h = start(&fx, dark, lang);
        let ctx = h.ctx.clone();
        with_app(&mut h, |a| {
            a.ui.right_panel = None;
            a.rename_playlist("p2", "雨の日にゆっくり聴く、少し長い名前のプレイリスト (late night edition)").unwrap();
            a.scan_excludes = vec!["*/Podcasts/*".into()];
        });
        for (w, ht) in [(1280.0, 800.0), (min_w, min_h)] {
            h.set_size(Vec2::new(w, ht));
            // One of each kind.
            with_app(&mut h, |a| {
                a.ui.toasts = Default::default();
                a.scan_targets = vec!["/home/me/Music".into(), "/mnt/nas/Hi-Res".into()];
                a.navigate(Page::Folders);
                a.dispatch(&ctx, UiAction::RemoveFolder { path: "/home/me/Music".into(), lyrics: false });
                a.remove_from_playlist("p2", vec![0]);
                a.dispatch(&ctx, UiAction::QueueRemove(5));
            });
            shoot(&mut h, &format!("undo_removed_{w}x{ht}_{tag}"));
            with_app(&mut h, |a| {
                a.ui.toasts = Default::default();
                a.open_playlist("p2".into());
                a.remove_from_playlist("p2", vec![0, 1]);
                a.dispatch(&ctx, UiAction::QueueClear);
            });
            shoot(&mut h, &format!("undo_cleared_{w}x{ht}_{tag}"));
            // Undone, then the queue is replaced; the playlist is edited again without an undo.
            with_app(&mut h, |a| {
                a.queue = fx.paths[..14].to_vec();
                a.queue_changed();
                a.current_queue_index = Some(0);
                a.dispatch(&ctx, UiAction::PlayTracks { paths: fx.paths[3..9].iter().map(Into::into).collect(), start: 2 });
                a.add_to_playlist("p2", vec![fx.paths[0].clone()]);
            });
            shoot(&mut h, &format!("undo_replaced_{w}x{ht}_{tag}"));
            with_app(&mut h, |a| {
                a.ui.toasts = Default::default();
                a.reorder_playlist("p2", &[0], 3);
            });
            shoot(&mut h, &format!("undo_moved_{w}x{ht}_{tag}"));
        }
        h.set_size(Vec2::new(min_w, 1100.0));
        with_app(&mut h, |a| {
            a.ui.toasts = Default::default();
            a.navigate(Page::Folders);
        });
        for (y, name) in [(477.0, "folder"), (757.0, "exclude")] {
            h.hover_at(egui::pos2(min_w - 71.0, y));
            shoot(&mut h, &format!("folders_tip_{name}_{tag}"));
        }
    }
}
