//! A new playlist from the tracks picked in a list, and from the "+" in the sidebar.

use eframe::egui::{pos2, Event, Key, Modifiers, PointerButton};

use super::super::Modal;
use super::shell_input::T;
use crate::presentation::ui::{Page, UiAction};

fn enter(t: &mut T) {
    let key = |pressed| Event::Key { key: Key::Enter, physical_key: None, pressed, repeat: false, modifiers: Modifiers::NONE };
    t.frame(vec![key(true)]);
    t.frame(vec![key(false)]);
}

#[test]
fn picked_tracks_go_into_a_new_playlist_and_the_page_stays() {
    let mut t = T::new();
    t.app.navigate(Page::Library);
    let picked = ["/m/a.flac", "/m/b.flac"];
    t.app.dispatch(&t.ctx, UiAction::NewPlaylist(picked.map(Into::into).to_vec()));
    t.frame(vec![]);
    let Some(Modal::CreatePlaylist { name, .. }) = t.app.ui.modal.clone() else { panic!("the name is asked for") };
    enter(&mut t);
    assert!(t.app.ui.modal.is_none());
    let made = t.app.playlists.last().unwrap().clone();
    assert_eq!((made.name, made.tracks), (name, picked.map(str::to_owned).to_vec()));
    assert_eq!((t.app.ui.page, &t.app.ui.playlist_detail), (Page::Library, &None));
    let open = UiAction::OpenPlaylist(made.id.clone());
    assert!(t.app.ui.toasts.offers(&open));
    t.app.dispatch(&t.ctx, open);
    assert_eq!(t.app.ui.playlist_detail, Some(made.id));
}

#[test]
fn the_plus_in_the_sidebar_makes_an_empty_playlist() {
    let mut t = T::new();
    t.app.navigate(Page::Library);
    t.frame(vec![]);
    let count = t.app.playlists.len();
    t.mouse(pos2(198.0, 359.0), PointerButton::Primary);
    assert!(matches!(&t.app.ui.modal, Some(Modal::CreatePlaylist { tracks, .. }) if tracks.is_empty()), "{:?}", t.app.ui.modal);
    t.frame(vec![]);
    enter(&mut t);
    assert_eq!(t.app.playlists.len(), count + 1);
    assert_eq!(t.app.ui.playlist_detail, t.app.playlists.last().map(|p| p.id.clone()), "the empty playlist opens");
}
