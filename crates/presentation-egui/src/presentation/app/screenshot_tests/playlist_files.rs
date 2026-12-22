//! Playlist import and export: buttons, progress, results, and the drop hint.

use super::*;
use crate::presentation::app::{playlist_files::PlaylistImportJob, Modal};
use crate::presentation::ui::{actions::PlaylistImportSummary, widgets::ToastKind, UiAction};
use std::sync::Arc;

#[test]
#[ignore = "renders PNGs with wgpu; run manually"]
fn playlist_files() {
    let [min_w, min_h] = crate::presentation::ui::shell::MIN_WINDOW_SIZE;
    for (dark, lang, tag) in [(true, Language::Ja, "ja_dark"), (false, Language::Ja, "ja_light"), (true, Language::En, "en_dark"), (false, Language::En, "en_light")] {
        let fx = fixture();
        let mut h = start(&fx, dark, lang);
        let summary = Arc::new(PlaylistImportSummary {
            name: "夜のドライブ — Night Drive Selection (2)".into(),
            playlist_id: Some("p2".into()),
            added: 128,
            missing: (1..=40).map(|i| format!("D:\\Music\\Various Artists\\とても長いアルバムの名前 {i}\\Disc 1\\{i:02} - 曲のタイトル.flac")).collect(),
            streams: 2,
            unsupported: 1,
            duplicates: 3,
        });
        for (w, ht, collapsed) in [(1280.0, 800.0, false), (min_w, min_h, false), (400.0, 640.0, true)] {
            h.set_size(Vec2::new(w, ht));
            let shot = |h: &mut H<'_>, name: &str| shoot(h, &format!("plfiles_{name}_{w}_{tag}"));
            with_app(&mut h, |a| {
                a.ui.sidebar.collapsed = collapsed;
                a.navigate(Page::Playlists);
            });
            shot(&mut h, "list");
            let (_tx, rx) = crossbeam_channel::bounded(1);
            with_app(&mut h, |a| a.ui.playlist_import = Some(PlaylistImportJob::Reading { rx, cancel: Default::default() }));
            shot(&mut h, "busy");
            with_app(&mut h, |a| {
                a.cancel_playlist_import();
                let tr = a.tr();
                let text = tr.f("toast.playlist_imported_part", &[&summary.name, &"128", &"46"]);
                a.toast_with_action(ToastKind::Warning, text, tr.t("playlist.import_details"), UiAction::ShowPlaylistImport(summary.clone()));
                a.open_playlist("p2".into());
            });
            shot(&mut h, "detail");
            with_app(&mut h, |a| a.ui.modal = Some(Modal::PlaylistImport(summary.clone())));
            shot(&mut h, "result");
            with_app(&mut h, |a| a.ui.modal = None);
            h.input_mut().hovered_files = vec![egui::HoveredFile { path: Some("x.m3u8".into()), ..Default::default() }];
            shot(&mut h, "drop");
            h.input_mut().hovered_files.clear();
        }
    }
}
