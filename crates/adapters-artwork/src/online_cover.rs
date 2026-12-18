//! Larger album covers from online catalogues, for albums whose own artwork is small.
//!
//! Lookup, by album title + album artist only (no file names, paths or anything else):
//! 1. the iTunes Search API (<https://itunes.apple.com/search>, no key; album artwork is
//!    served at any requested size up to the original, typically 1400–3000 px), in the given
//!    store countries in turn;
//! 2. otherwise MusicBrainz (release-group search) + the Cover Art Archive (`front-1200`).
//!
//! A cover is only taken when both the album title and the artist match after
//! [`normalize_name`] (case, full-width forms, punctuation, edition suffixes such as
//! "(Deluxe Edition)" or " - EP" ignored): a wrong cover is worse than a small one.
//!
//! Blocking; call from a worker thread. The caller checks that the image decodes and is
//! really larger than what the track already has.

use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;

const ITUNES_SEARCH: &str = "https://itunes.apple.com/search";
const MUSICBRAINZ_RELEASE_GROUP: &str = "https://musicbrainz.org/ws/2/release-group/";
const COVER_ART_ARCHIVE: &str = "https://coverartarchive.org/release-group";
/// MusicBrainz asks clients to identify themselves (and rejects anonymous agents).
const USER_AGENT: &str = concat!("LRC Player/", env!("CARGO_PKG_VERSION"), " (https://github.com/B234340/LRC_Player)");
const TIMEOUT: Duration = Duration::from_secs(15);
/// Largest image accepted (a 3000 px JPEG is 1–4 MiB).
const MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
/// Largest JSON response accepted.
const MAX_JSON_BYTES: u64 = 2 * 1024 * 1024;
/// MusicBrainz search scores (0–100) below this are not the same release group.
const MIN_MB_SCORE: i64 = 90;
/// Cover Art Archive candidates tried (a release group may have no front cover).
const MAX_CAA_TRIES: usize = 3;

/// What to look for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoverQuery {
    pub artist: String,
    pub album: String,
}

/// Where a cover came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverSource {
    ITunes,
    CoverArtArchive,
}

/// Encoded image bytes (JPEG / PNG / WebP) of a found cover.
#[derive(Debug, Clone)]
pub struct FoundCover {
    pub bytes: Vec<u8>,
    pub source: CoverSource,
}

impl CoverQuery {
    /// Both the album and the artist are needed: a title alone matches too many albums.
    pub fn is_searchable(&self) -> bool {
        !normalize_name(&self.album).is_empty() && !normalize_name(&self.artist).is_empty()
    }
}

/// Looks the album up and downloads its cover at about `side` px (blocking).
///
/// `countries` are iTunes store codes tried in turn (e.g. `["JP", "US"]`). `Ok(None)` when no
/// catalogue has a matching album with artwork; `Err` only when every lookup failed (offline).
pub fn fetch(query: &CoverQuery, countries: &[&str], side: u32) -> Result<Option<FoundCover>> {
    fetch_with(query, countries, side, false)
}

/// [`fetch`] for bulk runs: `Ok(None)` only when every catalogue answered. When any lookup
/// failed (offline, rate limited, server error) and no cover was found, the error is returned,
/// so the caller does not remember the album as "not found" because of a transient failure.
pub fn fetch_strict(query: &CoverQuery, countries: &[&str], side: u32) -> Result<Option<FoundCover>> {
    fetch_with(query, countries, side, true)
}

fn fetch_with(query: &CoverQuery, countries: &[&str], side: u32, strict: bool) -> Result<Option<FoundCover>> {
    if !query.is_searchable() {
        return Ok(None);
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .user_agent(USER_AGENT)
        .build()
        .into();
    let mut last_err = None;
    let mut answered = false;

    for country in countries {
        match itunes_lookup(&agent, query, country) {
            Ok(Some(url)) => match get_image(&agent, &artwork_url(&url, side)) {
                Ok(Some(bytes)) => return Ok(Some(FoundCover { bytes, source: CoverSource::ITunes })),
                Ok(None) => answered = true,
                Err(e) => last_err = Some(e),
            },
            Ok(None) => answered = true,
            Err(e) => last_err = Some(e),
        }
    }

    match musicbrainz_lookup(&agent, query) {
        Ok(ids) => {
            answered = true;
            for id in ids.iter().take(MAX_CAA_TRIES) {
                match get_image(&agent, &format!("{COVER_ART_ARCHIVE}/{id}/front-1200")) {
                    Ok(Some(bytes)) => return Ok(Some(FoundCover { bytes, source: CoverSource::CoverArtArchive })),
                    Ok(None) => {}
                    Err(e) => last_err = Some(e),
                }
            }
        }
        Err(e) => last_err = Some(e),
    }

    match last_err {
        Some(e) if strict || !answered => Err(e),
        _ => Ok(None),
    }
}

// ----------------------------------------------------------------------------------------
// Matching
// ----------------------------------------------------------------------------------------

/// Comparable form of an album or artist name: full-width ASCII folded, iTunes' " - EP" /
/// " - Single" suffix and bracketed parts ("(Deluxe Edition)", "[Remastered]", "【初回盤】")
/// removed, then only letters and digits, lowercased. If removing brackets leaves nothing
/// (an album called "[Untitled]"), they are kept.
pub fn normalize_name(s: &str) -> String {
    let folded: String = s.chars().map(fold_width).collect();
    let mut t = folded.trim();
    for suffix in [" - ep", " - single"] {
        if t.len() > suffix.len() && t.is_char_boundary(t.len() - suffix.len()) && t[t.len() - suffix.len()..].eq_ignore_ascii_case(suffix) {
            t = &t[..t.len() - suffix.len()];
        }
    }
    let alnum = |s: &str| -> String { s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect() };
    let core = alnum(&strip_brackets(t));
    if core.is_empty() {
        alnum(t)
    } else {
        core
    }
}

fn fold_width(c: char) -> char {
    match c {
        '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
        '\u{3000}' => ' ',
        _ => c,
    }
}

/// Removes `(...)`, `[...]`, `【...】` and `〔...〕` (nesting counted, unbalanced closers ignored).
fn strip_brackets(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0usize;
    for c in s.chars() {
        match c {
            '(' | '[' | '【' | '〔' => depth += 1,
            ')' | ']' | '】' | '〕' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// Same album title.
pub fn album_matches(ours: &str, theirs: &str) -> bool {
    let (a, b) = (normalize_name(ours), normalize_name(theirs));
    !a.is_empty() && a == b
}

/// Same artist: equal names, or one contains the other ("Artist feat. Guest" / "Artist"),
/// also for any single artist of ours when we list several ("A, B", "A & B", "A / B", "A×B").
pub fn artist_matches(ours: &str, theirs: &str) -> bool {
    let b = normalize_name(theirs);
    if b.is_empty() {
        return false;
    }
    let close = |a: &str| {
        if a.is_empty() {
            return false;
        }
        let (short, long) = if a.chars().count() <= b.chars().count() { (a, b.as_str()) } else { (b.as_str(), a) };
        short == long || (short.chars().count() >= 3 && long.contains(short))
    };
    close(&normalize_name(ours))
        || ours
            .split([',', '&', '/', ';', '、', '×', '，', '＆', '／'])
            .map(normalize_name)
            .any(|a| close(&a))
}

// ----------------------------------------------------------------------------------------
// iTunes Search API
// ----------------------------------------------------------------------------------------

fn itunes_lookup(agent: &ureq::Agent, query: &CoverQuery, country: &str) -> Result<Option<String>> {
    let term = format!("{} {}", query.artist.trim(), query.album.trim());
    let params = [
        ("term", term.as_str()),
        ("media", "music"),
        ("entity", "album"),
        ("limit", "50"),
        ("country", country),
    ];
    let Some(json) = get_json(agent, ITUNES_SEARCH, &params, "iTunes search")? else {
        return Ok(None);
    };
    let results = json.get("results").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    Ok(pick_itunes(results, query).map(str::to_owned))
}

/// `artworkUrl100` of the best matching album: an exact (case-insensitive) title first, then
/// any title that matches after normalization (another edition, usually the same cover).
pub(crate) fn pick_itunes<'a>(results: &'a [Value], query: &CoverQuery) -> Option<&'a str> {
    let s = |e: &'a Value, k: &str| e.get(k).and_then(Value::as_str).unwrap_or_default();
    let candidates = results
        .iter()
        .filter(|e| s(e, "wrapperType") == "collection" || s(e, "collectionType") == "Album")
        .filter(|e| album_matches(&query.album, s(e, "collectionName")) && artist_matches(&query.artist, s(e, "artistName")))
        .filter(|e| s(e, "artworkUrl100").starts_with("https://"));
    let mut fallback = None;
    for e in candidates {
        if s(e, "collectionName").trim().to_lowercase() == query.album.trim().to_lowercase() {
            return Some(s(e, "artworkUrl100"));
        }
        fallback.get_or_insert(s(e, "artworkUrl100"));
    }
    fallback
}

/// The iTunes artwork URL for a `side` x `side` JPEG (the last path segment is the size, e.g.
/// `.../100x100bb.jpg`; the original is returned when it is smaller).
pub(crate) fn artwork_url(url100: &str, side: u32) -> String {
    match url100.rsplit_once('/') {
        Some((base, last)) if last.contains('x') => format!("{base}/{side}x{side}bb.jpg"),
        _ => url100.to_string(),
    }
}

// ----------------------------------------------------------------------------------------
// MusicBrainz + Cover Art Archive
// ----------------------------------------------------------------------------------------

fn musicbrainz_lookup(agent: &ureq::Agent, query: &CoverQuery) -> Result<Vec<String>> {
    let lucene = format!(
        "releasegroup:\"{}\" AND artist:\"{}\"",
        lucene_phrase(query.album.trim()),
        lucene_phrase(query.artist.trim())
    );
    let params = [("query", lucene.as_str()), ("fmt", "json"), ("limit", "10")];
    let Some(json) = get_json(agent, MUSICBRAINZ_RELEASE_GROUP, &params, "MusicBrainz search")? else {
        return Ok(Vec::new());
    };
    let groups = json.get("release-groups").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    Ok(pick_musicbrainz(groups, query))
}

/// Text inside a quoted Lucene phrase.
pub(crate) fn lucene_phrase(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Ids of matching release groups, best score first.
pub(crate) fn pick_musicbrainz(groups: &[Value], query: &CoverQuery) -> Vec<String> {
    let mut found: Vec<(i64, String)> = groups
        .iter()
        .filter_map(|g| {
            let score = g.get("score").and_then(Value::as_i64).unwrap_or(0);
            let title = g.get("title").and_then(Value::as_str)?;
            let id = g.get("id").and_then(Value::as_str).filter(|id| is_mbid(id))?;
            let credit: String = g
                .get("artist-credit")
                .and_then(Value::as_array)?
                .iter()
                .map(|c| {
                    let name = c.get("name").and_then(Value::as_str).unwrap_or_default();
                    format!("{name}{}", c.get("joinphrase").and_then(Value::as_str).unwrap_or_default())
                })
                .collect();
            (score >= MIN_MB_SCORE && album_matches(&query.album, title) && artist_matches(&query.artist, &credit))
                .then(|| (score, id.to_string()))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.into_iter().map(|(_, id)| id).collect()
}

/// A MusicBrainz id (UUID), so it can be put into a URL as is.
fn is_mbid(s: &str) -> bool {
    s.len() == 36 && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

// ----------------------------------------------------------------------------------------
// HTTP
// ----------------------------------------------------------------------------------------

/// GET with query parameters; `None` on 404.
fn get_json(agent: &ureq::Agent, url: &str, params: &[(&str, &str)], what: &str) -> Result<Option<Value>> {
    let mut req = agent.get(url).header("Accept", "application/json");
    for (k, v) in params {
        req = req.query(*k, *v);
    }
    let mut resp = req.call().with_context(|| what.to_string())?;
    let status = resp.status().as_u16();
    if status == 404 {
        return Ok(None);
    }
    if !(200..300).contains(&status) {
        anyhow::bail!("{what}: HTTP {status}");
    }
    let body = resp
        .body_mut()
        .with_config()
        .limit(MAX_JSON_BYTES)
        .read_to_string()
        .with_context(|| format!("{what}: reading the response"))?;
    Ok(Some(serde_json::from_str(&body).with_context(|| format!("{what}: invalid JSON"))?))
}

/// Downloads an image; `None` on 404 or when the body is not a JPEG / PNG / WebP.
fn get_image(agent: &ureq::Agent, url: &str) -> Result<Option<Vec<u8>>> {
    let mut resp = agent.get(url).call().context("cover download")?;
    let status = resp.status().as_u16();
    if status == 404 {
        return Ok(None);
    }
    if !(200..300).contains(&status) {
        anyhow::bail!("cover download: HTTP {status}");
    }
    let bytes = resp.body_mut().with_config().limit(MAX_IMAGE_BYTES).read_to_vec().context("cover download: reading")?;
    Ok(looks_like_image(&bytes).then_some(bytes))
}

pub(crate) fn looks_like_image(b: &[u8]) -> bool {
    b.starts_with(&[0xFF, 0xD8, 0xFF])
        || b.starts_with(b"\x89PNG\r\n\x1a\n")
        || (b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn q(artist: &str, album: &str) -> CoverQuery {
        CoverQuery { artist: artist.into(), album: album.into() }
    }

    #[test]
    fn names_are_compared_loosely_but_not_too_loosely() {
        assert_eq!(normalize_name("ＢＬＵＥ　ＨＯＵＲ"), "bluehour");
        assert_eq!(normalize_name("Blue Hour (Deluxe Edition)"), "bluehour");
        assert_eq!(normalize_name("Blue Hour - EP"), "bluehour");
        assert_eq!(normalize_name("夜の灯台【初回限定盤】"), "夜の灯台");
        assert_eq!(normalize_name("[Untitled]"), "untitled", "only brackets: kept");
        assert_eq!(normalize_name("  "), "");
        assert!(album_matches("Blue Hour", "BLUE HOUR - Single"));
        assert!(!album_matches("Blue Hour", "Blue Hour II"));
        assert!(!album_matches("", ""));
    }

    #[test]
    fn artists_match_with_guests_and_lists() {
        assert!(artist_matches("SORAMICHI", "soramichi"));
        assert!(artist_matches("SORAMICHI feat. Guest", "SORAMICHI"));
        assert!(artist_matches("SORAMICHI", "SORAMICHI & Friends"));
        assert!(artist_matches("Alpha, Beta", "Beta"));
        assert!(artist_matches("Alpha×Beta", "Alpha"));
        assert!(!artist_matches("AB", "ABBA"), "short names must be equal");
        assert!(!artist_matches("Queen", "Various Artists"));
        assert!(!artist_matches("Queen", ""));
    }

    #[test]
    fn itunes_pick_prefers_the_exact_title() {
        let e = |name: &str, artist: &str, url: &str| {
            json!({"wrapperType": "collection", "collectionType": "Album", "collectionName": name, "artistName": artist, "artworkUrl100": url})
        };
        let results = vec![
            e("Blue Hour II", "Soramichi", "https://a/1/100x100bb.jpg"),
            e("Blue Hour (Deluxe)", "Soramichi", "https://a/2/100x100bb.jpg"),
            e("Blue Hour", "Someone Else", "https://a/3/100x100bb.jpg"),
            e("Blue Hour", "Soramichi", "https://a/4/100x100bb.jpg"),
        ];
        assert_eq!(pick_itunes(&results, &q("SORAMICHI", "Blue Hour")), Some("https://a/4/100x100bb.jpg"));
        assert_eq!(pick_itunes(&results[..3], &q("SORAMICHI", "Blue Hour")), Some("https://a/2/100x100bb.jpg"), "other edition");
        assert_eq!(pick_itunes(&results[..1], &q("SORAMICHI", "Blue Hour")), None);
        let insecure = vec![e("Blue Hour", "Soramichi", "http://a/100x100bb.jpg")];
        assert_eq!(pick_itunes(&insecure, &q("Soramichi", "Blue Hour")), None);
    }

    #[test]
    fn itunes_artwork_size_is_rewritten() {
        assert_eq!(
            artwork_url("https://is1-ssl.mzstatic.com/image/thumb/Music/ab/cd/source/100x100bb.jpg", 2048),
            "https://is1-ssl.mzstatic.com/image/thumb/Music/ab/cd/source/2048x2048bb.jpg"
        );
        assert_eq!(artwork_url("https://x/plain", 2048), "https://x/plain");
    }

    #[test]
    fn musicbrainz_pick_needs_score_title_and_artist() {
        let g = |id: &str, score: i64, title: &str, artist: &str| {
            json!({"id": id, "score": score, "title": title, "artist-credit": [{"name": artist, "joinphrase": ""}]})
        };
        let id = |n: u8| format!("{n}{n}{n}{n}{n}{n}{n}{n}-0000-0000-0000-000000000000");
        let groups = vec![
            g(&id(1), 95, "Blue Hour", "Soramichi"),
            g(&id(2), 100, "Blue Hour", "Soramichi"),
            g(&id(3), 80, "Blue Hour", "Soramichi"),
            g(&id(4), 100, "Red Hour", "Soramichi"),
            g(&id(5), 100, "Blue Hour", "Other"),
            g("not-a-uuid", 100, "Blue Hour", "Soramichi"),
        ];
        assert_eq!(pick_musicbrainz(&groups, &q("Soramichi", "Blue Hour")), vec![id(2), id(1)]);
        assert_eq!(lucene_phrase(r#"say "hi" \o/"#), r#"say \"hi\" \\o/"#);
    }

    #[test]
    fn unsearchable_queries_send_nothing() {
        assert!(!q("", "Album").is_searchable());
        assert!(!q("Artist", " ").is_searchable());
        assert!(fetch(&q("", "Album"), &["JP"], 1200).unwrap().is_none());
    }

    #[test]
    fn image_sniffing() {
        assert!(looks_like_image(&[0xFF, 0xD8, 0xFF, 0xE0]));
        assert!(looks_like_image(b"\x89PNG\r\n\x1a\n...."));
        assert!(looks_like_image(b"RIFF\0\0\0\0WEBPVP8 "));
        assert!(!looks_like_image(b"<html>"));
    }

    /// Talks to the real services.
    #[test]
    #[ignore = "network"]
    fn live_lookup() {
        let found = fetch(&q("The Weeknd", "After Hours"), &["US"], 1200).unwrap().expect("a cover");
        assert_eq!(found.source, CoverSource::ITunes);
        assert!(found.bytes.len() > 50_000);
        // No iTunes store: MusicBrainz + Cover Art Archive.
        let found = fetch(&q("Radiohead", "OK Computer"), &[], 1200).unwrap().expect("a cover");
        assert_eq!(found.source, CoverSource::CoverArtArchive);
        assert!(found.bytes.len() > 50_000);
    }
}
