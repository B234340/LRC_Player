//! Search and order of the album grid.

use std::cmp::Reverse;

use lrc_player_application::dto::AlbumSort;

use crate::presentation::ui::{
    collate::SortKey,
    views::{album_grid::AlbumItem, normalize},
};

/// The albums to show, in order: indices into `LibraryIndex::albums`, kept until the library,
/// the order or the search changes (a frame with thousands of albums only reads them).
#[derive(Default)]
pub(crate) struct AlbumFilter {
    revision: Option<u64>,
    /// Normalized "title, artist" per album. The artist is the one on the card: the album
    /// artist, or the track artist of an album without one.
    text: Vec<String>,
    sort: Option<AlbumSort>,
    /// All albums in the chosen order.
    order: Vec<usize>,
    query: Option<String>,
    visible: Vec<usize>,
}

impl AlbumFilter {
    /// Brings the view up to date. Returns whether another search or order was asked for (the
    /// grid then starts at the top again), not merely the library changed.
    pub(super) fn update(&mut self, albums: &[AlbumItem], revision: u64, sort: AlbumSort, query: &str) -> bool {
        let library_changed = self.revision != Some(revision) || self.text.len() != albums.len();
        if library_changed {
            self.text = albums.iter().map(|a| normalize(&format!("{}\n{}", a.title, a.artist))).collect();
            self.revision = Some(revision);
        }
        let sort_changed = self.sort != Some(sort);
        if library_changed || sort_changed {
            // The library lists the albums by title; stable sorting keeps that among equals.
            self.order = (0..albums.len()).collect();
            match sort {
                AlbumSort::Title => {}
                AlbumSort::Artist => self.order.sort_by_cached_key(|&i| {
                    let artist = &albums[i].artist;
                    (artist.is_empty(), SortKey::new(artist), artist.as_str())
                }),
                // Newest first, albums without a year last.
                AlbumSort::Year => self.order.sort_by_key(|&i| (albums[i].year.is_none(), Reverse(albums[i].year))),
            }
        }
        let q = normalize(query.trim());
        let query_changed = self.query.as_deref() != Some(q.as_str());
        if library_changed || sort_changed || query_changed {
            let terms: Vec<&str> = q.split_whitespace().collect();
            let text = &self.text;
            self.visible = self.order.iter().copied().filter(|&i| terms.iter().all(|t| text[i].contains(t))).collect();
        }
        let first = self.query.is_none();
        self.sort = Some(sort);
        self.query = Some(q);
        !first && (sort_changed || query_changed)
    }

    pub(crate) fn visible(&self) -> &[usize] {
        &self.visible
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(title: &str, artist: &str, year: Option<i32>) -> AlbumItem {
        AlbumItem { key: format!("{title}/{artist}"), title: title.into(), artist: artist.into(), year, ..Default::default() }
    }

    #[test]
    fn finds_titles_and_artists_in_any_spelling() {
        // (title order, as the library gives them)
        let albums = [album("Best", "ナイトスカイ", Some(2010)), album("Ｂｌｕｅ", "Sora", None), album("夜空", "ｿﾗ", Some(2020))];
        let mut f = AlbumFilter::default();
        let mut find = |q: &str| {
            f.update(&albums, 1, AlbumSort::Title, q);
            f.visible().to_vec()
        };
        assert_eq!(find("  "), [0, 1, 2]);
        assert_eq!(find("BLUE"), [1], "full-width, upper case");
        assert_eq!(find("ないと"), [0], "the artist, kana folded");
        assert_eq!(find("そら"), [2], "half-width kana");
        assert_eq!(find("sora blue"), [1], "words of both, in any order");
        assert_eq!(find("best sora"), Vec::<usize>::new());
    }

    #[test]
    fn sorts_and_follows_the_library() {
        let mut albums = vec![album("A", "", None), album("B", "ゆき", Some(1999)), album("C", "abe", Some(2021)), album("D", "ゆき", Some(2021))];
        let mut f = AlbumFilter::default();
        assert!(!f.update(&albums, 1, AlbumSort::Artist, ""), "the first view keeps the scroll position");
        assert_eq!(f.visible(), [2, 1, 3, 0], "no artist last, title order within an artist");
        assert!(f.update(&albums, 1, AlbumSort::Year, ""));
        assert_eq!(f.visible(), [2, 3, 1, 0], "newest first, no year last");
        assert!(!f.update(&albums, 1, AlbumSort::Year, ""));
        // Years read later (the same albums, a new revision).
        albums[0].year = Some(2024);
        assert!(!f.update(&albums, 2, AlbumSort::Year, ""), "not asked for: no jump to the top");
        assert_eq!(f.visible(), [0, 2, 3, 1]);
        assert!(f.update(&albums, 2, AlbumSort::Year, "ゆき"));
        assert_eq!(f.visible(), [3, 1]);
        albums.truncate(2);
        assert!(!f.update(&albums, 3, AlbumSort::Year, "ゆき"));
        assert_eq!(f.visible(), [1]);
    }

    /// `cargo test -p lrc_player --release --lib album_filter -- --ignored --nocapture`
    #[test]
    #[ignore = "timing of 10,000 albums; run manually"]
    fn ten_thousand_albums() {
        let albums: Vec<_> = (0..10_000).map(|i| album(&format!("アルバム {i}"), &format!("Artist {}", i * 7 % 900), Some(1970 + i % 50))).collect();
        let mut f = AlbumFilter::default();
        let mut time = |what: &str, revision, sort, q: &str| {
            let t = std::time::Instant::now();
            f.update(&albums, revision, sort, q);
            println!("{what}: {:?} ({} shown)", t.elapsed(), f.visible().len());
        };
        time("library changed, by title", 1, AlbumSort::Title, "");
        time("library changed, by artist", 2, AlbumSort::Artist, "");
        time("same", 2, AlbumSort::Artist, "");
        time("query", 2, AlbumSort::Artist, "artist 12");
        time("by year", 2, AlbumSort::Year, "artist 12");
    }
}
