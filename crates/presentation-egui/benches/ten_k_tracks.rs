//! A 10,000-track library (optimization plan, Phase 0).
//!
//!     cargo bench -p lrc_player --features bench-internals --bench ten_k_tracks
//!
//! - `file_enumeration`: walking the music folders. Generated files by default; set
//!   `LRC_BENCH_MUSIC_DIR` to walk a real library instead.
//! - `library_index`: preparing a loaded library on the worker (row conversion and search
//!   keys), and the UI-thread work for a fresh load (`LibraryIndex::reindex`, rows in database
//!   order) and for a batch of 400 tracks' details.
//! - `track_table_view`: `TrackTableState::view_with_keys` with the index's keys (as the
//!   library page calls it) when the rows change, when the search text changes and when the
//!   sort column changes.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use criterion::{criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion};
use lrc_player::infrastructure::library_tracks::LibraryTrackRow;
use lrc_player::infrastructure::scan::file_scanner::FileScanner;
use lrc_player::presentation::app::library_bench::{prepare, LibraryBench};
use lrc_player::presentation::ui::actions::{SortColumn, SortSpec};
use lrc_player::presentation::ui::views::{TrackRow, TrackTableState};

const TRACKS: usize = 10_000;

fn scan_benchmark(c: &mut Criterion) {
    // The temporary directory must outlive the benchmark: dropping it deletes the files.
    let mut _tmp = None;
    let (root, expected_count) = match std::env::var_os("LRC_BENCH_MUSIC_DIR") {
        Some(dir) => {
            println!("Using LRC_BENCH_MUSIC_DIR: {}", PathBuf::from(&dir).display());
            (PathBuf::from(dir), None)
        }
        None => {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("tracks");
            FileScanner::generate_dummy_track_files(&root, TRACKS);
            _tmp = Some(tmp);
            (root, Some(TRACKS))
        }
    };

    let scanner = FileScanner::new();
    c.bench_with_input(
        BenchmarkId::new("file_enumeration", expected_count.unwrap_or(0)),
        &root,
        |b, root| {
            b.iter(|| {
                let paths = scanner.enumerate_paths(root, &[]);
                assert!(!paths.is_empty());
                if let Some(expected) = expected_count {
                    assert_eq!(paths.len(), expected);
                }
            });
        },
    );
}

/// A mixed-script library in database (path) order. Folder names do not follow the artist
/// names, so the default library order (artist, album, disc/track, title) differs from it.
fn library_rows(n: usize) -> Vec<LibraryTrackRow> {
    const ARTISTS: [&str; 12] = [
        "The Weeknd", "YOASOBI", "米津玄師", "あいみょん", "Dua Lipa", "King Gnu",
        "宇多田ヒカル", "Official髭男dism", "Ado", "The Beatles", "Mrs. GREEN APPLE", "藤井 風",
    ];
    let mut rows: Vec<LibraryTrackRow> = (0..n)
        .map(|i| {
            let a = i % 97;
            let artist = format!("{} {}", ARTISTS[a % ARTISTS.len()], a / ARTISTS.len());
            let album = format!("Album {}", (i / 97) % 8);
            LibraryTrackRow {
                path: format!("/music/{:02}/{album}/{i:05}.flac", (a * 37) % 97),
                title: format!("曲 {} Song {}", i % 50, i),
                album_artist: if i % 5 == 0 { artist.clone() } else { String::new() },
                artist,
                album,
                composer: String::new(),
            }
        })
        .collect();
    rows.sort_by(|a, b| a.path.cmp(&b.path));
    rows
}

/// Times only the UI-thread re-index, after loading freshly prepared rows each iteration.
fn time_reindex(lib: &mut LibraryBench, rows: &[LibraryTrackRow], iters: u64) -> Duration {
    let mut total = Duration::ZERO;
    for _ in 0..iters {
        lib.set_loaded(prepare(rows.to_vec()));
        let t = Instant::now();
        lib.reindex();
        total += t.elapsed();
    }
    total
}

fn library_benchmark(c: &mut Criterion) {
    let rows = library_rows(TRACKS);
    let mut lib = LibraryBench::default();
    lib.set_loaded(prepare(rows.clone()));
    lib.reindex();
    assert!(lib.album_count() > 0 && lib.artist_count() > 0);

    let mut group = c.benchmark_group("library_index");
    group.sample_size(20);
    group.bench_function(BenchmarkId::new("prepare_on_worker", TRACKS), |b| {
        b.iter_batched(|| rows.clone(), prepare, BatchSize::LargeInput);
    });
    group.bench_function(BenchmarkId::new("reindex_fresh_load", TRACKS), |b| {
        b.iter_custom(|iters| time_reindex(&mut lib, &rows, iters));
    });
    // One worker batch (400 tracks' durations, years and genres) arriving.
    let batch: Vec<String> = lib.rows().iter().step_by(TRACKS / 400).map(|r| r.path.to_string_lossy().into_owned()).collect();
    let mut seed = 0u64;
    group.bench_function(BenchmarkId::new("reindex_details_batch", TRACKS), |b| {
        b.iter(|| {
            seed += 1;
            lib.apply_details(&batch, seed);
        });
    });
    group.finish();

    lib.set_loaded(prepare(rows));
    lib.reindex();
    let table_rows: Vec<TrackRow> = lib.rows().as_ref().clone();
    let keys = lib.keys().clone();
    let keys = Some(keys.as_slice());
    let mut group = c.benchmark_group("track_table_view");
    let mut state = TrackTableState::default();
    let mut revision = 1u64;
    group.bench_function(BenchmarkId::new("rows_changed", TRACKS), |b| {
        b.iter(|| {
            revision += 1;
            state.view_with_keys(&table_rows, keys, revision, "").len()
        });
    });
    let queries = ["song 12", "米津", "album 3", ""];
    let mut q = 0;
    group.bench_function(BenchmarkId::new("query_changed", TRACKS), |b| {
        b.iter(|| {
            q = (q + 1) % queries.len();
            state.view_with_keys(&table_rows, keys, revision, queries[q]).len()
        });
    });
    let sorts = [SortColumn::Title, SortColumn::Artist, SortColumn::Album, SortColumn::Index];
    let mut s = 0;
    group.bench_function(BenchmarkId::new("sort_changed", TRACKS), |b| {
        b.iter(|| {
            s = (s + 1) % sorts.len();
            state.sort = SortSpec { column: sorts[s], descending: false };
            state.view_with_keys(&table_rows, keys, revision, "").len()
        });
    });
    group.bench_function(BenchmarkId::new("cached", TRACKS), |b| {
        b.iter(|| state.view_with_keys(&table_rows, keys, revision, "").len());
    });
    group.finish();
}

criterion_group!(benches, scan_benchmark, library_benchmark);
criterion_main!(benches);
