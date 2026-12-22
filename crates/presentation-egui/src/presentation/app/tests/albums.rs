//! Search and order of the album page in the app (matching itself: `app/pages/album_filter.rs`).

use eframe::egui::{Event, Key, Modifiers};

use super::shell_input::T;
use super::super::AlbumSort;
use crate::presentation::ui::views::TrackRow;
use crate::presentation::ui::{Page, UiAction};
use lrc_player_application::dto::StateDto;

fn with_albums(state: StateDto) -> T {
    let mut t = T::with_state(state);
    let rows = [("Alpha", "Zoe", 2001), ("Beta", "Yuki", 2015), ("Gamma", "Zoe", 2020)]
        .map(|(album, artist, year)| TrackRow {
            path: format!("/m/{artist}/{album}/1.flac").into(),
            title: "Song".into(),
            artist: artist.into(),
            album: album.into(),
            year: Some(year),
            ..Default::default()
        })
        .to_vec();
    // (the empty test database has to be read first)
    let start = std::time::Instant::now();
    while !t.app.library.loaded {
        assert!(start.elapsed().as_secs() < 20);
        std::thread::sleep(std::time::Duration::from_millis(5));
        t.frame(vec![]);
    }
    t.app.library.rows = std::sync::Arc::new(rows);
    t.app.library.rebuild();
    // (the artists of the albums come from the database)
    for (album, artist) in t.app.library.albums.iter_mut().zip(["Zoe", "Yuki", "Zoe"]) {
        album.artist = artist.into();
    }
    t.app.library.revision += 1;
    t
}

fn shown(t: &mut T) -> Vec<String> {
    t.frame(vec![]);
    t.frame(vec![]);
    let a = &t.app;
    a.ui.album_filter.visible().iter().map(|&i| a.library.albums[i].title.clone()).collect()
}

fn ctrl_f(t: &mut T) {
    let key = |pressed| Event::Key { key: Key::F, physical_key: None, pressed, repeat: false, modifiers: Modifiers::COMMAND };
    t.frame(vec![key(true), key(false)]);
    t.frame(vec![]);
}

/// Ctrl+F goes to the search of the album page, not to the library.
#[test]
fn ctrl_f_searches_the_albums() {
    let mut t = with_albums(StateDto::default());
    t.app.navigate(Page::Albums);
    assert_eq!(shown(&mut t), ["Alpha", "Beta", "Gamma"]);
    ctrl_f(&mut t);
    assert_eq!(t.app.ui.page, Page::Albums);
    t.frame(vec![Event::Text("ＺＯＥ".into())]);
    assert_eq!(t.app.ui.album_query, "ＺＯＥ");
    assert_eq!(shown(&mut t), ["Alpha", "Gamma"]);

    // An album and back: the search is still there.
    let key = t.app.library.albums[2].key.clone();
    let ctx = t.ctx.clone();
    t.app.dispatch(&ctx, UiAction::OpenAlbum(key));
    t.frame(vec![]);
    t.app.dispatch(&ctx, UiAction::Back);
    assert_eq!(shown(&mut t), ["Alpha", "Gamma"]);

    // The page of one album has no search: the library's, as before.
    let key = t.app.library.albums[0].key.clone();
    t.app.dispatch(&ctx, UiAction::OpenAlbum(key));
    t.frame(vec![]);
    ctrl_f(&mut t);
    assert_eq!(t.app.ui.page, Page::Library);
}

/// The order is kept over a restart; a state file of an earlier version has none.
#[test]
fn the_order_is_saved() {
    let mut t = with_albums(StateDto::default());
    assert_eq!(t.app.ui.album_sort, AlbumSort::Title);
    t.app.navigate(Page::Albums);
    t.app.ui.album_sort = AlbumSort::Year;
    assert_eq!(shown(&mut t), ["Gamma", "Beta", "Alpha"]);

    let mut saved = serde_json::to_value(t.app.build_state_dto()).unwrap();
    let mut t = with_albums(serde_json::from_value(saved.clone()).unwrap());
    t.app.navigate(Page::Albums);
    assert_eq!(shown(&mut t), ["Gamma", "Beta", "Alpha"]);

    saved.as_object_mut().unwrap().remove("album_sort").unwrap();
    assert_eq!(serde_json::from_value::<StateDto>(saved).unwrap().album_sort, AlbumSort::Title);
}
