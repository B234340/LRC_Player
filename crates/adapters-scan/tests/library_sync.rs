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
