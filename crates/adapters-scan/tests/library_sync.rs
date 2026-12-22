//! Rescans keep the library in step with the disk: deleted files and removed folders
//! disappear, unchanged files are not rewritten, unreadable folders are only hidden.

use std::path::{Path, PathBuf};
use std::time::Duration;

use lrc_player_adapters_persistence::persistence::MetaCache;
use lrc_player_adapters_scan::infrastructure::scan::{Progress, ScanOptions, ScanWorker};
use tokio::sync::broadcast::error::RecvError;

async fn scan(roots: &[&Path], db: &Path, full_library: bool) -> Progress {
    let worker = ScanWorker::new_with_db_path(Some(db.to_path_buf()));
    let opts = ScanOptions { prune_outside_roots: full_library, ..Default::default() };
    let handle = worker.start_scan(roots.iter().map(|p| p.to_path_buf()).collect(), opts).await.unwrap();
    let mut rx = worker.subscribe_progress(&handle);
    let mut last = Progress::default();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match rx.recv().await {
                Ok(p) => last = p,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    })
    .await
    .expect("scan never finished");
    last
}

fn library(db: &Path) -> Vec<PathBuf> {
    let cache = MetaCache::new(db).unwrap();
    let mut stmt = cache.connection().prepare("SELECT path FROM locations WHERE available = 1 ORDER BY path").unwrap();
    stmt.query_map([], |r| r.get::<_, String>(0)).unwrap().map(|p| PathBuf::from(p.unwrap())).collect()
}

fn lyrics_rows(db: &Path) -> usize {
    let cache = MetaCache::new(db).unwrap();
    cache.connection().query_row("SELECT count(*) FROM lyrics", [], |r| r.get::<_, i64>(0)).unwrap() as usize
}

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleted_and_moved_files_leave_the_library_and_unchanged_files_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let music = dir.path().join("music");
    let db = dir.path().join("meta.db");
    let (a, b) = (music.join("x/a.mp3"), music.join("x/b.mp3"));
    write(&a, "track a");
    write(&b, "track b");
    write(&music.join("x/b.lrc"), "[00:01.00]line\n");

    let first = scan(&[&music], &db, true).await;
    assert!(first.changed >= 3);
    assert_eq!(library(&db), [a.clone(), b.clone()]);

    let again = scan(&[&music], &db, true).await;
    assert_eq!(again.changed, 0, "nothing on disk changed, nothing rewritten");
    assert_eq!(again.registered, 3);

    // b is moved (with its lyrics) to another folder, a is deleted.
    std::fs::remove_file(&a).unwrap();
    let moved = music.join("y/b.mp3");
    write(&moved, "track b");
    std::fs::remove_file(&b).unwrap();
    std::fs::rename(music.join("x/b.lrc"), music.join("y/b.lrc")).unwrap();

    let after = scan(&[&music], &db, true).await;
    assert!(after.changed > 0);
    assert_eq!(library(&db), [moved.clone()]);
    assert_eq!(lyrics_rows(&db), 1);
    let cache = MetaCache::new(&db).unwrap();
    assert_eq!(cache.lyrics_for_track_path(&moved).unwrap().len(), 1, "lyrics follow the moved track");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_folder_is_dropped_by_a_full_library_scan_only() {
    let dir = tempfile::tempdir().unwrap();
    let (one, two) = (dir.path().join("one"), dir.path().join("two"));
    let db = dir.path().join("meta.db");
    write(&one.join("a.mp3"), "a");
    write(&two.join("b.mp3"), "b");
    scan(&[&one, &two], &db, true).await;
    assert_eq!(library(&db).len(), 2);

    // A partial scan (command line) of `one` leaves `two` alone.
    scan(&[&one], &db, false).await;
    assert_eq!(library(&db).len(), 2);

    // `two` was removed from the library's folders.
    let last = scan(&[&one], &db, true).await;
    assert_eq!(last.changed, 1);
    assert_eq!(library(&db), [one.join("a.mp3")]);

    // Put back (the removal was undone): its tracks return.
    scan(&[&one, &two], &db, true).await;
    assert_eq!(library(&db).len(), 2);

    // No folders left at all.
    scan(&[], &db, true).await;
    assert!(library(&db).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn newly_excluded_folders_are_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let music = dir.path().join("music");
    let db = dir.path().join("meta.db");
    write(&music.join("keep/a.mp3"), "a");
    write(&music.join("skip/b.mp3"), "b");
    scan(&[&music], &db, true).await;
    assert_eq!(library(&db).len(), 2);

    let worker = ScanWorker::new_with_db_path(Some(db.clone()));
    let opts = ScanOptions { excludes: vec![music.join("skip")], prune_outside_roots: true, ..Default::default() };
    let handle = worker.start_scan(vec![music.clone()], opts).await.unwrap();
    let mut rx = worker.subscribe_progress(&handle);
    while !matches!(rx.recv().await, Err(RecvError::Closed)) {}
    assert_eq!(library(&db), [music.join("keep/a.mp3")]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_root_hides_its_tracks_until_it_returns() {
    let dir = tempfile::tempdir().unwrap();
    let usb = dir.path().join("usb");
    let db = dir.path().join("meta.db");
    write(&usb.join("a.mp3"), "a");
    scan(&[&usb], &db, true).await;

    // The drive is unplugged: hidden, not deleted (tags stay in the database).
    let parked = dir.path().join("parked");
    std::fs::rename(&usb, &parked).unwrap();
    scan(&[&usb], &db, true).await;
    assert!(library(&db).is_empty());
    let tracks: i64 = MetaCache::new(&db).unwrap().connection().query_row("SELECT count(*) FROM tracks", [], |r| r.get(0)).unwrap();
    assert_eq!(tracks, 1);

    // Plugged in again.
    std::fs::rename(&parked, &usb).unwrap();
    scan(&[&usb], &db, true).await;
    assert_eq!(library(&db), [usb.join("a.mp3")]);
}

/// A minimal MP3: an ID3v2.4 tag (UTF-8 text) followed by silent MPEG-1 Layer III frames.
fn tagged_mp3(title: &str, artist: &str, album: &str) -> Vec<u8> {
    fn frame(id: &str, text: &str) -> Vec<u8> {
        let mut body = vec![3u8]; // UTF-8
        body.extend_from_slice(text.as_bytes());
        let mut f = id.as_bytes().to_vec();
        // ID3v2.4 frame sizes are synchsafe.
        let n = body.len();
        f.extend_from_slice(&[(n >> 21) as u8 & 0x7f, (n >> 14) as u8 & 0x7f, (n >> 7) as u8 & 0x7f, n as u8 & 0x7f]);
        f.extend_from_slice(&[0, 0]);
        f.extend(body);
        f
    }
    let frames: Vec<u8> = [frame("TIT2", title), frame("TPE1", artist), frame("TALB", album)].concat();
    let n = frames.len();
    let mut out = b"ID3\x04\x00\x00".to_vec();
    out.extend_from_slice(&[(n >> 21) as u8 & 0x7f, (n >> 14) as u8 & 0x7f, (n >> 7) as u8 & 0x7f, n as u8 & 0x7f]);
    out.extend(frames);
    for _ in 0..8 {
        // 128 kbps, 44.1 kHz, no padding: 417 bytes per frame.
        let mut f = vec![0xFF, 0xFB, 0x90, 0x00];
        f.resize(417, 0);
        out.extend(f);
    }
    out
}

fn tags_of(db: &Path, path: &Path) -> (Option<String>, Option<String>, Option<String>) {
    let cache = MetaCache::new(db).unwrap();
    cache
        .connection()
        .query_row(
            "SELECT t.title, t.artist, t.album FROM tracks t JOIN locations l ON l.content_id = t.content_id WHERE l.path = ?1",
            [path.to_string_lossy().as_ref()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mp3_id3_tags_are_stored() {
    let dir = tempfile::tempdir().unwrap();
    let music = dir.path().join("music");
    let db = dir.path().join("meta.db");
    let song = music.join("song.mp3");
    std::fs::create_dir_all(&music).unwrap();
    std::fs::write(&song, tagged_mp3("夜の駅", "Some Artist", "First Album")).unwrap();

    scan(&[&music], &db, true).await;
    assert_eq!(
        tags_of(&db, &song),
        (Some("夜の駅".into()), Some("Some Artist".into()), Some("First Album".into()))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn databases_from_before_the_tag_fix_are_re_read_once() {
    let dir = tempfile::tempdir().unwrap();
    let music = dir.path().join("music");
    let db = dir.path().join("meta.db");
    let song = music.join("song.mp3");
    std::fs::create_dir_all(&music).unwrap();
    std::fs::write(&song, tagged_mp3("Title", "Artist", "Album")).unwrap();
    scan(&[&music], &db, true).await;

    // Simulate an old database: tags missing, schema version 2, stamps up to date.
    {
        let cache = MetaCache::new(&db).unwrap();
        let c = cache.connection();
        c.execute("UPDATE tracks SET title = NULL, artist = NULL, album = NULL", []).unwrap();
        c.pragma_update(None, "user_version", 2).unwrap();
    }
    assert_eq!(tags_of(&db, &song), (None, None, None));

    // Opening migrates (forgets the stamps); the scan then reads the file again.
    let again = scan(&[&music], &db, true).await;
    assert!(again.changed >= 1);
    assert_eq!(tags_of(&db, &song).0.as_deref(), Some("Title"));

    // And only once: the next scan finds nothing to do.
    assert_eq!(scan(&[&music], &db, true).await.changed, 0);
}

/// A WAV whose header claims 0 Hz: symphonia panics while probing it.
fn zero_rate_wav() -> Vec<u8> {
    let mut fmt = Vec::new();
    fmt.extend_from_slice(&1u16.to_le_bytes());
    fmt.extend_from_slice(&1u16.to_le_bytes());
    fmt.extend_from_slice(&0u32.to_le_bytes());
    fmt.extend_from_slice(&0u32.to_le_bytes());
    fmt.extend_from_slice(&2u16.to_le_bytes());
    fmt.extend_from_slice(&16u16.to_le_bytes());
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&((4 + 8 + fmt.len() + 8 + 200) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
    out.extend(fmt);
    out.extend_from_slice(b"data");
    out.extend_from_slice(&200u32.to_le_bytes());
    out.extend(vec![0u8; 200]);
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_crashes_the_tag_reader_does_not_stop_the_scan() {
    let dir = tempfile::tempdir().unwrap();
    let music = dir.path().join("music");
    let db = dir.path().join("meta.db");
    std::fs::create_dir_all(&music).unwrap();
    std::fs::write(music.join("bad.wav"), zero_rate_wav()).unwrap();
    std::fs::write(music.join("good.mp3"), tagged_mp3("Good", "Artist", "Album")).unwrap();

    // `scan` panics (timeout) if the progress channel never closes.
    let last = scan(&[&music], &db, true).await;
    assert_eq!(last.registered, 2);
    assert_eq!(tags_of(&db, &music.join("good.mp3")).0.as_deref(), Some("Good"));
    assert_eq!(tags_of(&db, &music.join("bad.wav")), (None, None, None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shift_jis_and_utf16_lyrics_files_are_registered() {
    let dir = tempfile::tempdir().unwrap();
    let music = dir.path().join("music/album");
    let db = dir.path().join("meta.db");
    std::fs::create_dir_all(&music).unwrap();
    for name in ["a", "b"] {
        std::fs::write(music.join(format!("{name}.mp3")), tagged_mp3(name, "Artist", "Album")).unwrap();
    }
    let text = "[00:01.00]あいう\n[00:02.00]夜の駅\n";
    let (sjis, _, bad) = encoding_rs::SHIFT_JIS.encode(text);
    assert!(!bad);
    std::fs::write(music.join("a.lrc"), &sjis).unwrap();
    let utf16: Vec<u8> = [0xFF, 0xFE].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect();
    std::fs::write(music.join("b.lrc"), utf16).unwrap();

    scan(&[dir.path().join("music").as_path()], &db, true).await;
    assert_eq!(lyrics_rows(&db), 2, "both files are recognised as lyrics");
    let cache = MetaCache::new(&db).unwrap();
    assert_eq!(cache.lyrics_for_track_path(&music.join("a.mp3")).unwrap().len(), 1);
    assert_eq!(cache.lyrics_for_track_path(&music.join("b.mp3")).unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lyrics_go_to_the_track_in_the_same_folder_not_to_a_same_named_one_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("music");
    let db = dir.path().join("meta.db");
    // The remaster sorts (and is registered) first; the lyrics belong to the original.
    let remaster = root.join("Album (Remaster)/CD1/01 - Song.mp3");
    let original = root.join("Album/CD1/01 - Song.mp3");
    for p in [&remaster, &original] {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, tagged_mp3("Song", "Artist", "Album")).unwrap();
    }
    std::fs::write(original.with_extension("lrc"), "[00:01.00]original\n").unwrap();

    scan(&[&root], &db, true).await;
    let cache = MetaCache::new(&db).unwrap();
    assert_eq!(cache.lyrics_for_track_path(&original).unwrap().len(), 1);
    assert!(cache.lyrics_for_track_path(&remaster).unwrap().is_empty(), "not attached to the remaster");
}
