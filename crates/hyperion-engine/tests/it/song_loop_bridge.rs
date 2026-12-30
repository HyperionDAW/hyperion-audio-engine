//! The song loop output bridge in the engine: at a loop wrap the master output starts from the
//! last frame before the wrap and the step decays over a millisecond; the audio after the wrap
//! is not faded.
#![allow(
    clippy::expect_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "test helpers; small positions"
)]

use crate::support;

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{
    AudioBuffer, AudioView, BusLayout, PrepareInfo, ProcessContext, ProcessStatus, Processor,
    ProcessorError,
};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::session::{
    InsertDesc, InsertId, InsertSource, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, SessionCompiler};
use support::{SR, clip, source, tempo};

const BLOCK: usize = 256;
/// Loop from beat 1 to beat 1.5 at 120 bpm.
const LOOP_START: usize = 24_000;
const LOOP_END: usize = 36_000;
/// A millisecond at 48 kHz.
const RAMP: usize = 48;

/// Replaces the signal with a function of the timeline position: the same frame of the
/// timeline always gives the same sample.
struct Timeline;

impl Processor for Timeline {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let position = ctx.transport.position.0;
        for ch in 0..ctx.main.num_channels() {
            for (i, s) in ctx.main.channel_mut(ch).iter_mut().enumerate() {
                let t = (position + i as i64) as f32;
                *s = (t * 0.000_37).sin() * 0.4 + 0.1 * (ch as f32 + 1.0);
            }
        }
        ProcessStatus::Continue
    }
}

fn session() -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "Timeline");
    track
        .audio_clips
        .push(clip(0.0, 8.0, source(200_000, SR, 1)));
    track.inserts.push(InsertDesc {
        id: InsertId(1),
        source: InsertSource::Factory(Arc::new(|| Box::new(Timeline))),
        layout: BusLayout::stereo_effect(),
        bypass: false,
        param_lanes: Vec::new(),
        mix: 1.0,
        midi_channel: 0,
        midi_out: false,
        idle: hyperion_engine::session::IdleSkip::NEVER,
    });
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    desc
}

/// Plays the session from the start for `frames` frames, looping when asked, and returns both
/// output channels.
fn play(looping: bool, frames: usize) -> [Vec<f32>; 2] {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: BLOCK as u32,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &session(),
            &tempo(),
            &PlanConfig::for_engine(engine.config()),
        )
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    if looping {
        handle
            .transport(TransportCommand::SetLoop {
                start_beats: 1.0,
                end_beats: 1.5,
            })
            .expect("loop");
        handle
            .transport(TransportCommand::SetLoopEnabled(true))
            .expect("loop on");
    }
    handle.transport(TransportCommand::Play).expect("play");
    let mut out = AudioBuffer::new(2, BLOCK);
    let mut channels = [Vec::new(), Vec::new()];
    while channels[0].len() < frames {
        engine.run_device_block(
            BLOCK as u32,
            AudioView::empty(),
            out.view_mut(),
            StreamTime::default(),
        );
        for (ch, samples) in channels.iter_mut().enumerate() {
            samples.extend_from_slice(out.channel(ch));
        }
    }
    channels
}

#[test]
fn a_loop_wrap_starts_from_the_last_frame_and_decays_onto_the_loop_start() {
    let straight = play(false, 48_000);
    let looped = play(true, 62_000);
    for ch in 0..2 {
        let (x, y) = (&straight[ch], &looped[ch]);
        // The signal moves and the wrap is a step.
        let step = x[LOOP_END - 1] - x[LOOP_START];
        assert!(step.abs() > 0.05, "channel {ch}: step {step}");
        // Up to the loop end the two runs are the same.
        for n in 1_000..LOOP_END {
            assert!((y[n] - x[n]).abs() < 1e-6, "channel {ch}, frame {n}");
        }
        // Two wraps: each starts at the frame before it and is back on the timeline's own
        // signal after the ramp.
        for wrap in [LOOP_END, LOOP_END + (LOOP_END - LOOP_START)] {
            assert!(
                (y[wrap] - y[wrap - 1]).abs() < 1e-6,
                "channel {ch}: {} then {}",
                y[wrap - 1],
                y[wrap]
            );
            for k in 0..2_000 {
                let left = RAMP.saturating_sub(k) as f32 / RAMP as f32;
                let want = x[LOOP_START + k] + step * left;
                assert!(
                    (y[wrap + k] - want).abs() < 1e-6,
                    "channel {ch}, {k} frames after the wrap at {wrap}: {} != {want}",
                    y[wrap + k]
                );
            }
        }
    }
}

#[test]
fn a_locate_is_not_bridged() {
    let straight = play(false, 48_000);
    // Play to somewhere in the timeline, jump back, and compare with the straight run.
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: BLOCK as u32,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &session(),
            &tempo(),
            &PlanConfig::for_engine(engine.config()),
        )
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    handle.transport(TransportCommand::Play).expect("play");
    let mut out = AudioBuffer::new(2, BLOCK);
    let mut block = |engine: &mut Engine| {
        engine.run_device_block(
            BLOCK as u32,
            AudioView::empty(),
            out.view_mut(),
            StreamTime::default(),
        );
        out.channel(0).to_vec()
    };
    for _ in 0..100 {
        block(&mut engine);
    }
    handle
        .transport(TransportCommand::Locate(LOOP_START as i64))
        .expect("locate");
    let after = block(&mut engine);
    // A locate is no loop wrap: the block is the timeline's own signal from its first frame.
    for (k, y) in after.iter().enumerate() {
        let x = straight[0][LOOP_START + k];
        assert!(
            (y - x).abs() < 1e-6,
            "{k} frames after the locate: {y} != {x}"
        );
    }
}
