//! A keyed insert behind a latent insert of its own track, through the running engine: the
//! key waits as long as the main signal did, so both meet the keyed insert on the same
//! sample. Every block runs under the real-time guard.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    reason = "test code"
)]

use crate::support;

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{
    AudioBuffer, AudioView, BusLayout, PrepareInfo, ProcessContext, ProcessMode, ProcessStatus,
    Processor, ProcessorError,
};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::session::{
    InsertDesc, InsertId, RouteDesc, RouteKind, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;
use support::{SR, clip, source, tempo};

const BLOCK: u32 = 256;
const KEY: TrackId = TrackId(10);
const KEYED: TrackId = TrackId(11);
/// Latency of the insert in front of the keyed one: not a multiple of the block.
const LATENCY: usize = 300;

/// Plays its main input minus its key.
struct KeyMinus;

impl Processor for KeyMinus {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let Some(key) = ctx.aux_inputs.first() else {
            return ProcessStatus::Continue;
        };
        for ch in 0..key.num_channels().min(ctx.main.num_channels()) {
            let from = key.channel(ch);
            for (s, k) in ctx.main.channel_mut(ch).iter_mut().zip(from) {
                *s -= *k;
            }
        }
        ProcessStatus::Continue
    }
}

/// Delays its input by the ring's length and reports that as its latency.
struct Latent {
    ring: Vec<[f32; 2]>,
    write: usize,
}

impl Processor for Latent {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for i in 0..ctx.main.frames() {
            let mut held = self.ring[self.write];
            for (ch, h) in held.iter_mut().enumerate() {
                if ch < ctx.main.num_channels() {
                    core::mem::swap(h, &mut ctx.main.channel_mut(ch)[i]);
                }
            }
            self.ring[self.write] = held;
            self.write = (self.write + 1) % self.ring.len();
        }
        ProcessStatus::Continue
    }

    fn latency_frames(&self) -> u32 {
        self.ring.len() as u32
    }
}

/// The key track and the keyed track play the same clip; the keyed track runs a latent
/// insert, then `KeyMinus`. Only the keyed track reaches the master.
fn session(keyed: bool) -> SessionDesc {
    let audio = source(400_000, SR, 3);
    let mut desc = SessionDesc::with_master();
    let mut key = TrackDesc::new(KEY, TrackKind::Audio, "Key");
    key.audio_clips.push(clip(0.0, 16.0, Arc::clone(&audio)));
    desc.tracks.push(key);
    let mut track = TrackDesc::new(KEYED, TrackKind::Audio, "Keyed");
    track.audio_clips.push(clip(0.0, 16.0, audio));
    track.inserts.push(InsertDesc::new(
        InsertId(1),
        Arc::new(|| {
            Box::new(Latent {
                ring: vec![[0.0; 2]; LATENCY],
                write: 0,
            })
        }),
        BusLayout::stereo_effect(),
    ));
    track.inserts.push(InsertDesc::new(
        InsertId(2),
        Arc::new(|| Box::new(KeyMinus)),
        BusLayout::stereo_effect_with_sidechain(),
    ));
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(KEYED, TrackId(0)));
    if keyed {
        desc.routes.push(RouteDesc {
            kind: RouteKind::Sidechain,
            ..RouteDesc::audio(KEY, KEYED)
        });
    }
    desc
}

/// Plays `session(keyed)` live for `blocks` blocks; the largest output sample.
fn peak(keyed: bool, blocks: usize) -> f32 {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: BLOCK,
        mode: ProcessMode::Realtime,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &session(keyed),
            &tempo(),
            &PlanConfig::for_engine(engine.config()),
        )
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    handle.transport(TransportCommand::Play).unwrap();
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let mut peak = 0.0f32;
    for _ in 0..blocks {
        assert_rt_safe(|| {
            engine.run_device_block(
                BLOCK,
                AudioView::empty(),
                out.view_mut(),
                StreamTime::default(),
            );
        });
        for ch in 0..2 {
            for &s in out.channel(ch) {
                peak = peak.max(s.abs());
            }
        }
    }
    peak
}

#[test]
fn a_keyed_insert_behind_a_latent_one_hears_its_key_on_the_main_inputs_sample() {
    // Unkeyed, the track plays its clip (late by the latent insert).
    let open = peak(false, 120);
    assert!(open > 0.01, "{open}");
    // Keyed by the same clip, the key cancels the main input sample for sample: the key
    // waited the 300 frames the latent insert held the main signal back.
    let keyed = peak(true, 120);
    assert!(keyed < 1e-6, "{keyed} (open {open})");
}
