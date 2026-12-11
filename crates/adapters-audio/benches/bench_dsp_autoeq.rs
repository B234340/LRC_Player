//! EQ response, AutoEQ fitting and realtime rendering (optimization plan, Phase 0).
//!
//!     cargo bench -p lrc_player_adapters_audio --features bench-internals --bench bench_dsp_autoeq
//!
//! - `auto_headroom_db` / `combined_response_db`: what an EQ edit costs on the engine thread
//!   and in the UI graph, with the 10-band graphic EQ and a 20-filter parametric EQ on.
//! - `auto_eq`: fitting 10 and 20 filters to a bumpy IEM-like measurement.
//! - `chain_block` / `render_block`: one 1024-frame 48 kHz stereo block through the filter
//!   chain alone and through the whole renderer (ring, ramps, limiter), bypassed and with
//!   every filter on.

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use lrc_player_adapters_audio::audio::engine::bench_support::{ChainBench, RenderBench};
use lrc_player_adapters_audio::audio::engine::{
    auto_eq, auto_headroom_preview_db, combined_response_db, AutoEqOptions, Crossfeed,
    CrossfeedLevel, EqSettings, FilterKind, FrequencyResponse, ParametricEq, PeqFilter, PeqSide,
    EQ_BANDS, PEQ_MAX_FILTERS,
};

const RATE: u32 = 48_000;
const BLOCK: usize = 1024;

/// All ten graphic-EQ bands moved (boosts and cuts).
fn graphic_eq() -> EqSettings {
    let mut bands_db = [0.0; EQ_BANDS];
    for (i, b) in bands_db.iter_mut().enumerate() {
        *b = [4.0, 3.0, 1.5, -1.0, -2.0, 0.5, 2.0, 3.5, -1.5, 2.5][i % 10];
    }
    EqSettings { enabled: true, preamp_db: -4.0, bands_db }
}

/// A full parametric EQ: shelves at both ends and peaks in between.
fn parametric_eq() -> ParametricEq {
    let filters = (0..PEQ_MAX_FILTERS)
        .map(|i| {
            let t = i as f32 / (PEQ_MAX_FILTERS - 1) as f32;
            let kind = match i {
                0 => FilterKind::LowShelf,
                i if i == PEQ_MAX_FILTERS - 1 => FilterKind::HighShelf,
                _ => FilterKind::Peak,
            };
            PeqFilter {
                kind,
                freq_hz: 30.0 * (16_000.0f32 / 30.0).powf(t),
                gain_db: if i % 2 == 0 { 3.0 } else { -2.5 },
                q: 0.7 + 2.5 * t,
            }
        })
        .collect();
    ParametricEq { enabled: true, preamp_db: -6.0, filters, ..Default::default() }
}

fn crossfeed() -> Crossfeed {
    Crossfeed { enabled: true, level: CrossfeedLevel::Medium }
}

/// 1/24-octave grid from 10 Hz to 24 kHz.
fn curve(f: impl Fn(f64) -> f64) -> FrequencyResponse {
    let mut freqs = Vec::new();
    let mut hz = 10.0f64;
    while hz <= 24_000.0 {
        freqs.push(hz as f32);
        hz *= 2f64.powf(1.0 / 24.0);
    }
    let db = freqs.iter().map(|&x| f(x as f64) as f32).collect();
    FrequencyResponse { freqs, db }
}

/// A smooth IEM-like target (bass shelf, pinna gain, treble roll-off).
fn target_db(f: f64) -> f64 {
    let bass = 6.0 / (1.0 + (f / 120.0).powi(2));
    let pinna = 9.0 * (-(f / 2800.0).log2().powi(2) / (2.0 * 0.7f64.powi(2))).exp();
    let rolloff = -8.0 / (1.0 + (9000.0 / f).powi(4));
    75.0 + bass + pinna + rolloff
}

/// A bumpy measurement: narrow features, a treble dip and a bass deficit.
fn measured_db(f: f64) -> f64 {
    target_db(f) - 10.0 / (1.0 + (f / 60.0).powi(2))
        + 4.0 * (f / 300.0).log2().sin()
        + 3.0 * ((f / 1000.0).log2() * 9.0).cos()
        - 10.0 * (-(f / 12_000.0).log2().powi(2) / 0.02).exp()
        - 14.0 * (-(f / 5_000.0).log2().powi(2) / 0.01).exp()
}

fn bench_response(c: &mut Criterion) {
    let (eq, peq) = (graphic_eq(), parametric_eq());
    let mut group = c.benchmark_group("eq_response");
    group.bench_function("auto_headroom_db", |b| {
        b.iter(|| auto_headroom_preview_db(black_box(&eq), black_box(&peq), RATE));
    });
    // The UI graph evaluates a few hundred log-spaced points per redraw of the curve.
    let freqs: Vec<f32> = (0..400).map(|i| 20.0 * 1000f32.powf(i as f32 / 399.0)).collect();
    group.bench_function("combined_response_db_400", |b| {
        b.iter(|| combined_response_db(black_box(&eq), black_box(&peq), PeqSide::Left, RATE, &freqs));
    });
    group.finish();
}

fn bench_auto_eq(c: &mut Criterion) {
    let (source, target) = (curve(measured_db), curve(target_db));
    let mut group = c.benchmark_group("auto_eq");
    group.sample_size(10);
    for max_filters in [10, PEQ_MAX_FILTERS] {
        let opts = AutoEqOptions { max_filters, ..Default::default() };
        group.bench_with_input(BenchmarkId::from_parameter(max_filters), &opts, |b, opts| {
            b.iter(|| auto_eq(&source, &target, opts));
        });
    }
    group.finish();
}

/// (label, graphic EQ, parametric EQ, crossfeed, auto headroom)
fn setups() -> Vec<(&'static str, EqSettings, ParametricEq, Crossfeed, bool)> {
    vec![
        ("bypass", EqSettings::default(), ParametricEq::default(), Crossfeed::default(), false),
        ("eq10_peq20_xfeed", graphic_eq(), parametric_eq(), crossfeed(), true),
    ]
}

fn bench_blocks(c: &mut Criterion) {
    let mut group = c.benchmark_group("chain_block");
    group.throughput(Throughput::Elements(BLOCK as u64));
    for (label, eq, peq, xfeed, headroom) in setups() {
        let mut chain = ChainBench::new(&eq, &peq, &xfeed, headroom, RATE);
        let input: Vec<f32> = (0..BLOCK * 2).map(|i| ((i % 200) as f32 / 200.0 - 0.5) * 0.6).collect();
        let mut buf = input.clone();
        group.bench_function(label, |b| {
            b.iter(|| {
                buf.copy_from_slice(&input);
                chain.process(black_box(&mut buf));
            });
        });
    }
    group.finish();

    let mut group = c.benchmark_group("render_block");
    group.throughput(Throughput::Elements(BLOCK as u64));
    for (label, eq, peq, xfeed, headroom) in setups() {
        let mut r = RenderBench::new(RATE, BLOCK, &eq, &peq, &xfeed, headroom);
        assert!(r.render_block().iter().any(|&s| s != 0.0), "{label}: renderer is not playing");
        group.bench_function(label, |b| {
            b.iter(|| black_box(r.render_block()[0]));
        });
    }
    group.finish();
}

criterion_group!(benches, bench_response, bench_auto_eq, bench_blocks);
criterion_main!(benches);
