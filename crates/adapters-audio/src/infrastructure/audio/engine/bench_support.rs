//! Drivers for the realtime parts of the engine, for the benchmarks in `benches/` only
//! (feature `bench-internals`; not part of the API).
//!
//! The renderer and the filter chain are crate-private; these wrappers set them up the way the
//! engine thread does and expose one block of work per call.

use std::sync::Arc;

use super::crossfeed::{Crossfeed, CrossfeedCoeffs};
use super::dsp::{auto_headroom_db, db_to_linear, ChainCoeffs, ChainState, EqCoeffs, EqSettings};
use super::peq::{ParametricEq, PeqCoeffs};
use super::renderer::{new_pair, Feeder, Marker, RenderConfig, Renderer, RtCommand, RtShared};

/// Coefficients for one filter-chain setup, as the engine thread computes them.
fn chain(eq: &EqSettings, peq: &ParametricEq, xfeed: &Crossfeed, auto_headroom: bool, rate: u32) -> ChainCoeffs {
    ChainCoeffs {
        eq: EqCoeffs::from_settings(eq, rate),
        peq: PeqCoeffs::from_settings(peq, rate),
        xfeed: CrossfeedCoeffs::new(xfeed, rate, 2),
        headroom: if auto_headroom { db_to_linear(auto_headroom_db(eq, peq, rate)) } else { 1.0 },
    }
}

/// The filter chain alone (graphic EQ -> parametric EQ -> crossfeed -> headroom), stereo.
pub struct ChainBench {
    state: ChainState,
}

impl ChainBench {
    pub fn new(eq: &EqSettings, peq: &ParametricEq, xfeed: &Crossfeed, auto_headroom: bool, rate: u32) -> Self {
        let mut state = ChainState::new();
        state.set(chain(eq, peq, xfeed, auto_headroom, rate));
        Self { state }
    }

    /// Filters interleaved stereo frames in place, as the renderer does per frame.
    pub fn process(&mut self, interleaved: &mut [f32]) {
        if !self.state.active() {
            return;
        }
        for frame in interleaved.chunks_exact_mut(2) {
            self.state.process_frame(frame);
        }
    }
}

/// A feeder/renderer pair playing one endless stereo track: each call pushes one block of
/// input into the ring and renders one block, as the engine thread and the audio callback do
/// in steady-state playback.
pub struct RenderBench {
    feeder: Feeder,
    renderer: Renderer,
    input: Vec<f32>,
    out: Vec<f32>,
}

impl RenderBench {
    pub const CHANNELS: usize = 2;

    pub fn new(
        rate: u32,
        block_frames: usize,
        eq: &EqSettings,
        peq: &ParametricEq,
        xfeed: &Crossfeed,
        auto_headroom: bool,
    ) -> Self {
        let cfg = RenderConfig {
            rate,
            channels: Self::CHANNELS,
            ring_frames: block_frames * 8,
            prebuffer_frames: block_frames,
            fade_frames: rate as usize / 100,
        };
        let (mut feeder, mut renderer) = new_pair(cfg, Arc::new(RtShared::new(0.8)));
        renderer.set_realtime_clock(false);
        let c = chain(eq, peq, xfeed, auto_headroom, rate);
        for cmd in [
            RtCommand::SetEq(c.eq),
            RtCommand::SetPeq(c.peq),
            RtCommand::SetCrossfeed(c.xfeed),
            RtCommand::SetHeadroom(c.headroom),
        ] {
            assert!(feeder.command(cmd));
        }
        assert!(feeder.flush(1));
        let at = feeder.logical_written();
        assert!(feeder.marker(Marker::TrackStart { gen: 1, at, seq: 1, base_frames: 0 }));
        // A 440 Hz sine at -10 dBFS, a whole number of periods long so blocks join seamlessly.
        let input = (0..block_frames)
            .flat_map(|n| {
                let v = 0.3 * (2.0 * std::f32::consts::PI * 440.0 * n as f32 / rate as f32).sin();
                [v, -v]
            })
            .collect();
        let mut bench = Self { feeder, renderer, input, out: vec![0.0; block_frames * Self::CHANNELS] };
        // Past the prebuffer, the fade-in and any chain crossfade: steady state.
        bench.feeder.push(&bench.input.clone());
        for _ in 0..64 {
            bench.render_block();
        }
        bench
    }

    /// Pushes one block and renders one block. Returns the rendered block.
    pub fn render_block(&mut self) -> &[f32] {
        self.feeder.push(&self.input);
        self.feeder.drain_pending();
        self.renderer.render(&mut self.out, 0);
        &self.out
    }
}
