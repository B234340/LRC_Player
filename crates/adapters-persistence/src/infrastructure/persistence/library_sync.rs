//! Keeping the library database in step with the folders on disk.
//!
//! A scan only adds and updates rows. Without the clean-up here, tracks whose files were
//! deleted, moved or renamed — and every track under a folder that was removed from the
//! library or newly excluded — stayed in the library forever. After a scan has walked its
//! roots completely, [`MetaCache::sync_after_scan`] decides for every stored track and
//! lyrics location:
//!
//! - under a folder that could not be read (unplugged drive, offline network share, a
//!   permission error): keep it but mark it unavailable, so it is hidden until a later scan
//!   finds it again;
//! - under a scanned folder but not found by the scan: delete it;
//! - outside every scanned folder: delete it when the scan covered the whole library
//!   ([`ScanSync::prune_outside_roots`]), otherwise leave it alone (a partial scan, e.g. from
//!   the command line).
//!
//! Tracks, file records and hashes that no location refers to any more are removed with
//! them, and lyrics that pointed at a removed track are detached so a later scan can
//! associate them again.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Context;
use rusqlite::params;

use super::meta_cache::MetaCache;

/// Size (bytes) and modification time (Unix seconds) recorded for a file.
pub type FileStamp = (i64, i64);

/// What one finished scan saw, for [`MetaCache::sync_after_scan`].
#[derive(Debug, Clone, Copy)]
pub struct ScanSync<'a> {
    /// Every root the scan was asked to walk.
    pub roots: &'a [PathBuf],
    /// Roots and sub-folders that could not be read; locations under them are kept but
    /// hidden instead of being deleted.
    pub unreachable: &'a [PathBuf],
    /// Audio and lyrics paths the scan found (as stored in the database).
    pub seen: &'a HashSet<String>,
    /// The roots are the complete library: delete locations outside all of them.
    pub prune_outside_roots: bool,
}

/// Rows changed by [`MetaCache::sync_after_scan`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SyncStats {
    /// Track and lyrics locations deleted.
    pub removed: usize,
    /// Track and lyrics locations newly marked unavailable.
    pub hidden: usize,
}

impl SyncStats {
    pub fn changed(&self) -> usize {
        self.removed + self.hidden
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    Keep,
    Hide,
    Remove,
}

fn under_any(path: &Path, dirs: &[PathBuf]) -> bool {
    dirs.iter().any(|d| path.starts_with(d))
}

fn fate(path: &str, available: bool, sync: &ScanSync<'_>) -> Fate {
    let p = Path::new(path);
    if under_any(p, sync.unreachable) {
        return if available { Fate::Hide } else { Fate::Keep };
    }
    if under_any(p, sync.roots) {
        return if sync.seen.contains(path) { Fate::Keep } else { Fate::Remove };
    }
    if sync.prune_outside_roots {
        Fate::Remove
    } else {
        Fate::Keep
    }
}

impl MetaCache {
    /// Stamps of the available track locations that have a track row: a scan can skip
    /// re-reading a file whose size and mtime still match.
    pub fn known_audio_stamps(&self) -> anyhow::Result<HashMap<String, FileStamp>> {
        let mut stmt = self.connection().prepare(
            "SELECT l.path, COALESCE(l.size, -1), COALESCE(l.mtime, -1)
             FROM locations l JOIN tracks t ON t.content_id = l.content_id
             WHERE l.available = 1",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?))))?;
        rows.collect::<Result<_, _>>().context("reading known track stamps")
    }

    /// Stamps of the available lyrics files, and whether each is associated with a track
    /// (an unassociated one is worth matching again when tracks were added).
    pub fn known_lyrics_stamps(&self) -> anyhow::Result<HashMap<String, (FileStamp, bool)>> {
        let mut stmt = self.connection().prepare(
            "SELECT path, COALESCE(size, -1), COALESCE(mtime, -1), content_id IS NOT NULL FROM lyrics
             WHERE available = 1",
        )?;
        let rows =
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, ((r.get(1)?, r.get(2)?), r.get::<_, bool>(3)?))))?;
        rows.collect::<Result<_, _>>().context("reading known lyrics stamps")
    }

    /// Brings the library in line with what a completed scan saw (see the module docs).
    /// Call it only after the scan finished without being cancelled and its rows were
    /// committed.
    pub fn sync_after_scan(&self, sync: &ScanSync<'_>) -> anyhow::Result<SyncStats> {
        let conn = self.connection();
        let decide = |table: &str| -> anyhow::Result<(Vec<String>, Vec<String>)> {
            let mut stmt = conn.prepare_cached(&format!("SELECT path, COALESCE(available, 1) FROM {table}"))?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))?;
            let (mut remove, mut hide) = (Vec::new(), Vec::new());
            for row in rows {
                let (path, available) = row?;
                match fate(&path, available, sync) {
                    Fate::Keep => {}
                    Fate::Hide => hide.push(path),
                    Fate::Remove => remove.push(path),
                }
            }
            Ok((remove, hide))
        };
        let (loc_remove, loc_hide) = decide("locations")?;
        let (lrc_remove, lrc_hide) = decide("lyrics")?;
        let stats = SyncStats {
            removed: loc_remove.len() + lrc_remove.len(),
            hidden: loc_hide.len() + lrc_hide.len(),
        };
        // Nothing removed or hidden: no orphans can have appeared either (they come only from
        // removed locations), so skip the write transaction. A commit would also bump
        // `PRAGMA data_version` and make every reader reload the library for nothing.
        if stats.changed() == 0 {
            return Ok(stats);
        }

        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> anyhow::Result<()> {
            for (table, paths, sql) in [
                ("locations", &loc_remove, "DELETE FROM locations WHERE path = ?1"),
                ("locations", &loc_hide, "UPDATE locations SET available = 0 WHERE path = ?1"),
                ("lyrics", &lrc_remove, "DELETE FROM lyrics WHERE path = ?1"),
                ("lyrics", &lrc_hide, "UPDATE lyrics SET available = 0 WHERE path = ?1"),
            ] {
                let mut stmt = conn.prepare_cached(sql).with_context(|| format!("syncing {table}"))?;
                for p in paths {
                    stmt.execute(params![p])?;
                }
            }
            // Everything that hung off the removed locations, children before the tracks they
            // reference (foreign keys are enforced). `NOT IN` over a column that may hold
            // NULL matches nothing, hence the IS NOT NULL filters.
            conn.execute_batch(
                "CREATE TEMP TABLE IF NOT EXISTS sync_live (content_id TEXT PRIMARY KEY);
                 DELETE FROM sync_live;
                 INSERT OR IGNORE INTO sync_live
                     SELECT content_id FROM locations WHERE content_id IS NOT NULL;
                 UPDATE lyrics SET content_id = NULL WHERE content_id IS NOT NULL
                     AND content_id NOT IN (SELECT content_id FROM sync_live);
                 DELETE FROM hashes WHERE content_id IS NULL
                     OR content_id NOT IN (SELECT content_id FROM sync_live);
                 DELETE FROM tracks WHERE content_id NOT IN (SELECT content_id FROM sync_live);
                 DELETE FROM files WHERE path NOT IN (SELECT path FROM locations);
                 DELETE FROM sync_live;",
            )?;
            Ok(())
        })();
        match result {
            Ok(()) => conn.execute_batch("COMMIT")?,
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(err);
            }
        }
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add_track(db: &MetaCache, path: &str) {
        let c = db.connection();
        c.execute("INSERT INTO tracks (content_id, title) VALUES (?1, 't')", params![path]).unwrap();
        c.execute(
            "INSERT INTO locations (content_id, path, size, mtime, last_seen, available) VALUES (?1, ?1, 10, 20, 0, 1)",
            params![path],
        )
        .unwrap();
        c.execute("INSERT INTO files (path, norm_path, size, mtime) VALUES (?1, ?1, 10, 20)", params![path]).unwrap();
        c.execute("INSERT INTO hashes (content_id, algo, partial_hash) VALUES (?1, 'p', 'h')", params![path]).unwrap();
    }

    fn add_lyrics(db: &MetaCache, path: &str, track: Option<&str>) {
        db.upsert_lyrics_location(track, path, 5, 6, 0).unwrap();
    }

    fn count(db: &MetaCache, sql: &str) -> i64 {
        db.connection().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn library_paths(db: &MetaCache) -> Vec<String> {
        let mut stmt = db.connection().prepare("SELECT path FROM locations WHERE available = 1 ORDER BY path").unwrap();
        stmt.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    }

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn removes_missing_files_and_everything_hanging_off_them() {
        let db = MetaCache::new(":memory:").unwrap();
        add_track(&db, "/m/a.flac");
        add_track(&db, "/m/b.flac");
        add_lyrics(&db, "/m/a.lrc", Some("/m/a.flac"));
        add_lyrics(&db, "/m/b.lrc", Some("/m/b.flac"));
        let seen: HashSet<String> = ["/m/a.flac", "/m/b.lrc"].into_iter().map(String::from).collect();
        let roots = [p("/m")];
        let stats = db
            .sync_after_scan(&ScanSync { roots: &roots, unreachable: &[], seen: &seen, prune_outside_roots: false })
            .unwrap();
        assert_eq!(stats, SyncStats { removed: 2, hidden: 0 });
        assert_eq!(library_paths(&db), ["/m/a.flac"]);
        assert_eq!(count(&db, "SELECT count(*) FROM tracks"), 1);
        assert_eq!(count(&db, "SELECT count(*) FROM files"), 1);
        // Hashes of the removed track are gone.
        assert_eq!(count(&db, "SELECT count(*) FROM hashes"), 1);
        // The surviving lyrics lost their (deleted) track and can be re-associated.
        assert_eq!(count(&db, "SELECT count(*) FROM lyrics WHERE content_id IS NULL"), 1);
        assert_eq!(count(&db, "SELECT count(*) FROM lyrics"), 1);
    }

    #[test]
    fn outside_roots_are_removed_only_for_a_full_library_scan() {
        let db = MetaCache::new(":memory:").unwrap();
        add_track(&db, "/m/a.flac");
        add_track(&db, "/old/x.flac");
        let seen: HashSet<String> = ["/m/a.flac".to_string()].into();
        let roots = [p("/m")];
        let partial = ScanSync { roots: &roots, unreachable: &[], seen: &seen, prune_outside_roots: false };
        assert_eq!(db.sync_after_scan(&partial).unwrap().changed(), 0);
        assert_eq!(library_paths(&db), ["/m/a.flac", "/old/x.flac"]);

        let full = ScanSync { prune_outside_roots: true, ..partial };
        assert_eq!(db.sync_after_scan(&full).unwrap().removed, 1);
        assert_eq!(library_paths(&db), ["/m/a.flac"]);
    }

    #[test]
    fn an_empty_full_library_scan_removes_everything() {
        let db = MetaCache::new(":memory:").unwrap();
        add_track(&db, "/m/a.flac");
        add_lyrics(&db, "/l/a.lrc", None);
        let seen = HashSet::new();
        let sync = ScanSync { roots: &[], unreachable: &[], seen: &seen, prune_outside_roots: true };
        assert_eq!(db.sync_after_scan(&sync).unwrap().removed, 2);
        assert_eq!(count(&db, "SELECT count(*) FROM locations"), 0);
        assert_eq!(count(&db, "SELECT count(*) FROM lyrics"), 0);
        assert_eq!(count(&db, "SELECT count(*) FROM tracks"), 0);
    }

    #[test]
    fn unreachable_folders_are_hidden_not_deleted() {
        let db = MetaCache::new(":memory:").unwrap();
        add_track(&db, "/m/a.flac");
        add_track(&db, "/m/locked/b.flac");
        add_track(&db, "/usb/c.flac");
        let seen: HashSet<String> = ["/m/a.flac".to_string()].into();
        let roots = [p("/m"), p("/usb")];
        let unreachable = [p("/m/locked"), p("/usb")];
        let sync = ScanSync { roots: &roots, unreachable: &unreachable, seen: &seen, prune_outside_roots: true };
        assert_eq!(db.sync_after_scan(&sync).unwrap(), SyncStats { removed: 0, hidden: 2 });
        assert_eq!(library_paths(&db), ["/m/a.flac"]);
        assert_eq!(count(&db, "SELECT count(*) FROM tracks"), 3, "hidden tracks keep their tags");
        // Already hidden rows are not counted again.
        assert_eq!(db.sync_after_scan(&sync).unwrap().changed(), 0);
    }

    #[test]
    fn a_scan_that_changes_nothing_does_not_write() {
        let path = tempfile::tempdir().unwrap();
        let db = MetaCache::new(path.path().join("library.db")).unwrap();
        add_track(&db, "/m/a.flac");
        let reader = MetaCache::new(path.path().join("library.db")).unwrap();
        let before = reader.data_version().unwrap();
        let seen: HashSet<String> = ["/m/a.flac".to_string()].into();
        let roots = [p("/m")];
        let sync = ScanSync { roots: &roots, unreachable: &[], seen: &seen, prune_outside_roots: true };
        assert_eq!(db.sync_after_scan(&sync).unwrap().changed(), 0);
        assert_eq!(reader.data_version().unwrap(), before, "no commit, so readers need not reload");
    }

    #[test]
    fn root_matching_is_per_path_component() {
        let db = MetaCache::new(":memory:").unwrap();
        add_track(&db, "/music2/a.flac");
        let seen = HashSet::new();
        let roots = [p("/music")];
        let sync = ScanSync { roots: &roots, unreachable: &[], seen: &seen, prune_outside_roots: false };
        assert_eq!(db.sync_after_scan(&sync).unwrap().changed(), 0, "/music2 is not under /music");
    }

    #[test]
    fn known_stamps_skip_unavailable_rows_and_flag_unassociated_lyrics() {
        let db = MetaCache::new(":memory:").unwrap();
        add_track(&db, "/m/a.flac");
        add_track(&db, "/m/b.flac");
        db.connection().execute("UPDATE locations SET available = 0 WHERE path = '/m/b.flac'", []).unwrap();
        add_lyrics(&db, "/m/a.lrc", Some("/m/a.flac"));
        add_lyrics(&db, "/m/x.lrc", None);
        let audio = db.known_audio_stamps().unwrap();
        assert_eq!(audio.len(), 1);
        assert_eq!(audio["/m/a.flac"], (10, 20));
        let lyrics = db.known_lyrics_stamps().unwrap();
        assert_eq!(lyrics.len(), 2);
        assert_eq!(lyrics["/m/a.lrc"], ((5, 6), true));
        assert_eq!(lyrics["/m/x.lrc"], ((5, 6), false));
    }
}
