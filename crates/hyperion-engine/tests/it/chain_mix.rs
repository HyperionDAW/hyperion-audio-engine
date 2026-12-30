//! Chain-level wet/dry mix of a clip effect chain: the dry signal is delayed by the chain's
//! latency, so a partial mix of a latent chain is the plain blend, late by that latency, with
//! no comb filter (as in 1.x). The pattern
//! mixer chain and the input strip chain have their own tests next to their code.
#![allow(
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "test helpers; small positions"
)]

use crate::support;

use std::sync::Arc;

use hyperion_core::{
    BusLayout, PrepareInfo, ProcessContext, ProcessMode, ProcessStatus, Processor, ProcessorError,
};
use hyperion_engine::SessionCompiler;
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::render::{RenderOptions, RenderProgress, render_offline};
use hyperion_engine::session::{
    ClipChainDesc, InsertDesc, InsertId, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use support::{SR, clip, source, tempo};

const FRAMES: i64 = 20_000;
const TRACK: TrackId = TrackId(10);
const LATENCY: usize = 211;
/// Gain of the test insert: its output is told apart from the dry signal.
const WET_GAIN: f32 = 2.0;

/// Delays its input by a fixed number of frames (reported as latency) and doubles it.
struct LatentGain {
    ring: Vec<[f32; 2]>,
    write: usize,
}

impl Processor for LatentGain {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for i in 0..ctx.main.frames() {
            for ch in 0..ctx.main.num_channels().min(2) {
                let sample = &mut ctx.main.channel_mut(ch)[i];
                *sample = core::mem::replace(&mut self.ring[self.write][ch], *sample * WET_GAIN);
            }
            self.write = (self.write + 1) % self.ring.len();
        }
        ProcessStatus::Continue
    }

    fn latency_frames(&self) -> u32 {
        self.ring.len() as u32
    }
}

/// One audio track with a one-beat clip into the master; `mix`: a latent chain on the clip.
fn session(mix: Option<f32>) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, TrackKind::Audio, "A");
    track
        .audio_clips
        .push(clip(0.0, 1.0, source(60_000, SR, 1)));
    if let Some(mix) = mix {
        track.clip_chains.push(ClipChainDesc {
            clip: 0,
            inserts: vec![InsertDesc::new(
                InsertId(1),
                Arc::new(|| {
                    Box::new(LatentGain {
                        ring: vec![[0.0; 2]; LATENCY],
                        write: 0,
                    })
                }),
                BusLayout::stereo_effect(),
            )],
            bypassed: false,
            mix,
            input_gain: 1.0,
            output_gain: 1.0,
            slot_lanes: Vec::new(),
        });
    }
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    desc
}

fn render(desc: &SessionDesc, block: u32) -> Vec<f32> {
    let plan = SessionCompiler::new()
        .compile(
            desc,
            &tempo(),
            &PlanConfig {
                sample_rate: SR,
                max_block_frames: 256,
                mode: ProcessMode::Offline,
            },
        )
        .expect("compile");
    let options = RenderOptions {
        start: 0,
        end: FRAMES,
        block_frames: block,
        ..RenderOptions::default()
    };
    let mut out = Vec::new();
    render_offline(plan, &options, &RenderProgress::new(), |b| {
        out.extend_from_slice(b.channel(0));
        Ok::<(), ()>(())
    })
    .expect("render");
    assert_eq!(out.len(), FRAMES as usize);
    out
}

/// Largest difference between `got`, read `LATENCY` frames late, and `dry` scaled by `gain`.
fn late_error(got: &[f32], dry: &[f32], gain: f32) -> f32 {
    got[LATENCY..]
        .iter()
        .zip(dry)
        .fold(0.0f32, |acc, (g, d)| acc.max((g - d * gain).abs()))
}

#[test]
fn a_latent_clip_chain_blends_with_its_delayed_dry_signal() {
    let dry = render(&session(None), 256);
    assert!(dry.iter().any(|s| s.abs() > 0.05));

    // Fully wet: the chain's output alone, late by its latency (clip chains are not
    // compensated).
    let wet = render(&session(Some(1.0)), 256);
    assert!(late_error(&wet, &dry, WET_GAIN) < 1e-6, "wet");
    // Half: wet and dry meet at the same sample. An undelayed dry copy would comb against
    // the wet one and leave signal in the first `LATENCY` frames.
    for block in [256u32, 100] {
        let half = render(&session(Some(0.5)), block);
        assert!(late_error(&half, &dry, 1.5) < 1e-6, "half, block {block}");
        assert!(
            half[..LATENCY].iter().all(|s| s.abs() < 1e-6),
            "dry signal ahead of the wet one, block {block}"
        );
    }
    // Fully dry: the clip itself, late by the chain's latency like every other mix.
    let none = render(&session(Some(0.0)), 256);
    assert!(late_error(&none, &dry, 1.0) < 1e-6, "dry");
}
