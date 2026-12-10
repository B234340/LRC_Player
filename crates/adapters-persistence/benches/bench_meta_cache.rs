//! MetaCache hot paths at library scale (optimization plan, Phase 0).
//!
//!     cargo bench -p lrc_player_adapters_persistence --bench bench_meta_cache
//!
//! - `scan_write`: what the scan's DB worker does per track (file, track, hash and location
//!   staging upserts, one autocommit each) with a checkpoint every 500 commands, on a fresh
//!   file-backed database (WAL, as in the app).
//! - `sync_after_scan`: a finished full scan that found every file (nothing to change) and
//!   one that misses 10 % of them (deletes and clean-up).
//! - `startup_queries`: the library queries the UI runs when it opens.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use criterion::{criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion, Throughput};
use lrc_player_adapters_persistence::persistence::{MetaCache, ScanSync};

const SIZES: [usize; 2] = [1_000, 5_000];
/// Same policy as the scan's DB worker (`io_worker.rs`).
const CHECKPOINT_N: usize = 500;
const ROOT: &str = "/music";
const ARTISTS: usize = 40;
const ALBUMS_PER_ARTIST: usize = 5;

/// One synthetic library track.
struct Track {
    content_id: String,
    path: String,
    title: String,
    artist: String,
    album: String,
    size: i64,
    mtime: i64,
}

fn tracks(n: usize) -> Vec<Track> {
    (0..n)
        .map(|i| {
            let a = i % ARTISTS;
            let b = (i / ARTISTS) % ALBUMS_PER_ARTIST;
            let artist = format!("Artist {a:03}");
            let album = format!("Album {a:03}-{b}");
            Track {
                content_id: format!("{:064x}", (i as u128).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
                path: format!("{ROOT}/{artist}/{album}/{i:05} Song.flac"),
                title: format!("Song {i:05}"),
                artist,
                album,
                size: 20_000_000 + i as i64,
                mtime: 1_700_000_000 + i as i64,
            }
        })
        .collect()
}

/// Writes `tracks` the way the scan's DB worker does.
fn scan_write(db: &MetaCache, tracks: &[Track]) {
    let mut staged = 0;
    let mut staged_one = |db: &MetaCache| {
        staged += 1;
        if staged >= CHECKPOINT_N {
            db.checkpoint().unwrap();
            staged = 0;
        }
    };
    for t in tracks {
        db.upsert_file_staging(&t.path, &t.path.to_lowercase(), t.size, t.mtime, None, None, None)
            .unwrap();
        staged_one(db);
        let (title, artist, album) = (Some(t.title.as_str()), Some(t.artist.as_str()), Some(t.album.as_str()));
        db.upsert_track_staging(&t.content_id, title, artist, artist, None, album, None, t.mtime)
            .unwrap();
        staged_one(db);
        db.upsert_hash_staging(&t.content_id, "blake3-partial", None, Some(&t.content_id), t.mtime)
            .unwrap();
        staged_one(db);
        db.upsert_location_staging(&t.content_id, &t.path, None, None, t.size, t.mtime, t.mtime, true, true)
            .unwrap();
        staged_one(db);
    }
    db.checkpoint().unwrap();
}

/// A temporary directory holding `library.db`; removed on drop.
struct TempDb {
    dir: tempfile::TempDir,
}

impl TempDb {
    fn new() -> Self {
        Self { dir: tempfile::tempdir().unwrap() }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("library.db")
    }

    fn open(&self) -> MetaCache {
        MetaCache::new(self.path()).unwrap()
    }

    /// A copy of the database at `template` (closed, so its WAL is checkpointed).
    fn copy_of(template: &Path) -> Self {
        let db = Self::new();
        std::fs::copy(template, db.path()).unwrap();
        db
    }
}

/// A closed database file holding `n` tracks.
fn populated(n: usize) -> TempDb {
    let db = TempDb::new();
    scan_write(&db.open(), &tracks(n));
    db
}

fn bench_scan_write(c: &mut Criterion) {
    let mut group = c.benchmark_group("scan_write");
    group.sample_size(10).measurement_time(Duration::from_secs(20));
    for n in SIZES {
        let data = tracks(n);
        group.throughput(Throughput::Elements(n as u64));
        group.bench_with_input(BenchmarkId::from_parameter(n), &data, |b, data| {
            b.iter_batched(
                || {
                    let tmp = TempDb::new();
                    let db = tmp.open();
                    (tmp, db)
                },
                |(tmp, db)| {
                    scan_write(&db, data);
                    (tmp, db)
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

fn bench_sync_after_scan(c: &mut Criterion) {
    let mut group = c.benchmark_group("sync_after_scan");
    group.sample_size(10);
    let roots = [PathBuf::from(ROOT)];
    for n in SIZES {
        let template = populated(n);
        let all: HashSet<String> = tracks(n).into_iter().map(|t| t.path).collect();

        // Nothing changed: the database stays the same, so one copy serves every iteration.
        let unchanged = TempDb::copy_of(&template.path());
        let db = unchanged.open();
        let sync = ScanSync { roots: &roots, unreachable: &[], seen: &all, prune_outside_roots: true };
        assert_eq!(db.sync_after_scan(&sync).unwrap().changed(), 0);
        group.bench_function(BenchmarkId::new("unchanged", n), |b| {
            b.iter(|| db.sync_after_scan(&sync).unwrap());
        });

        // Every tenth file is gone: deletes plus the orphan clean-up, on a fresh copy each time.
        let seen: HashSet<String> = tracks(n)
            .into_iter()
            .enumerate()
            .filter(|(i, _)| i % 10 != 0)
            .map(|(_, t)| t.path)
            .collect();
        let sync = ScanSync { roots: &roots, unreachable: &[], seen: &seen, prune_outside_roots: true };
        group.bench_function(BenchmarkId::new("10pct_removed", n), |b| {
            b.iter_batched(
                || {
                    let tmp = TempDb::copy_of(&template.path());
                    let db = tmp.open();
                    (tmp, db)
                },
                |(tmp, db)| {
                    let stats = db.sync_after_scan(&sync).unwrap();
                    assert_eq!(stats.removed, n / 10);
                    (tmp, db)
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

fn bench_startup_queries(c: &mut Criterion) {
    let mut group = c.benchmark_group("startup_queries");
    for n in SIZES {
        let tmp = populated(n);
        let db = tmp.open();
        let directory = format!("{ROOT}/Artist 007");
        group.bench_function(BenchmarkId::new("library_counts", n), |b| {
            b.iter(|| db.library_counts().unwrap());
        });
        group.bench_function(BenchmarkId::new("library_albums", n), |b| {
            b.iter(|| db.library_albums().unwrap());
        });
        group.bench_function(BenchmarkId::new("library_artists_by_kind", n), |b| {
            b.iter(|| db.library_artists_by_kind("album_artist").unwrap());
        });
        group.bench_function(BenchmarkId::new("library_tracks_by_directory", n), |b| {
            b.iter(|| {
                let paths = db.library_tracks_by_directory(&directory).unwrap();
                assert_eq!(paths.len(), n / ARTISTS);
                paths
            });
        });
    }
    group.finish();
}

criterion_group!(benches, bench_scan_write, bench_sync_after_scan, bench_startup_queries);
criterion_main!(benches);
