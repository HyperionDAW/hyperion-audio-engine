//! Per-slot wet/dry mix of a track insert: the dry signal is delayed by the insert's latency,
//! so a partial mix of a latent insert is the plain blend, sample for sample, with no comb
//! filter and no doubled transient.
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
    InsertDesc, InsertId, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use support::{SR, clip, source, tempo};

const FRAMES: i64 = 24_000;
const TRACK: TrackId = TrackId(10);
const LATENCY: usize = 333;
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
                let input = *sample * WET_GAIN;
                if self.ring.is_empty() {
                    *sample = input;
                } else {
                    *sample = core::mem::replace(&mut self.ring[self.write][ch], input);
                }
            }
            if !self.ring.is_empty() {
                self.write = (self.write + 1) % self.ring.len();
            }
        }
        ProcessStatus::Continue
    }

    fn latency_frames(&self) -> u32 {
        self.ring.len() as u32
    }
}

/// One audio track with a clip into the master; `insert`: the insert's latency and slot mix.
fn session(insert: Option<(usize, f32)>) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, TrackKind::Audio, "A");
    track
        .audio_clips
        .push(clip(0.0, 1.0, source(60_000, SR, 1)));
    if let Some((latency, mix)) = insert {
        let mut slot = InsertDesc::new(
            InsertId(1),
            Arc::new(move || {
                Box::new(LatentGain {
                    ring: vec![[0.0; 2]; latency],
                    write: 0,
                })
            }),
            BusLayout::stereo_effect(),
        );
        slot.mix = mix;
        track.inserts.push(slot);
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

/// Largest difference between `got` and `dry` scaled by `gain`.
fn error(got: &[f32], dry: &[f32], gain: f32) -> f32 {
    got.iter()
        .zip(dry)
        .fold(0.0f32, |acc, (g, d)| acc.max((g - d * gain).abs()))
}

#[test]
fn a_latent_insert_blends_with_its_delayed_dry_signal() {
    let dry = render(&session(None), 256);
    assert!(dry.iter().any(|s| s.abs() > 0.05));

    for latency in [LATENCY, 0] {
        // Fully wet (the default): the insert alone.
        let wet = render(&session(Some((latency, 1.0))), 256);
        assert!(error(&wet, &dry, WET_GAIN) < 1e-6, "wet, latency {latency}");
        // Half: wet and dry meet at the same sample, so the blend is 2 * 0.5 + 1 * 0.5 of
        // the dry signal everywhere. An undelayed dry copy would comb against the wet one.
        for block in [256u32, 100] {
            let half = render(&session(Some((latency, 0.5))), block);
            assert!(
                error(&half, &dry, 1.5) < 1e-6,
                "half, latency {latency}, block {block}"
            );
        }
        // Quarter and fully dry.
        let quarter = render(&session(Some((latency, 0.25))), 256);
        assert!(
            error(&quarter, &dry, 1.25) < 1e-6,
            "quarter, latency {latency}"
        );
        let none = render(&session(Some((latency, 0.0))), 256);
        assert!(error(&none, &dry, 1.0) < 1e-6, "dry, latency {latency}");
    }
    // A mix that is not a number is fully wet; out of range is limited.
    let nan = render(&session(Some((LATENCY, f32::NAN))), 256);
    assert!(error(&nan, &dry, WET_GAIN) < 1e-6);
    let low = render(&session(Some((LATENCY, -3.0))), 256);
    assert!(error(&low, &dry, 1.0) < 1e-6);
}
