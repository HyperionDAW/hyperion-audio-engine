//! Track pitch lanes (legacy reserved slot -2) through the running engine: neutral lanes and
//! a track whose automation mode is Off sound bit for bit like a track without lanes; a bend
//! lane shifts the track's pitch while the transport rolls; a new plan keeps the stage going.
//! Every block runs under the real-time guard.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "test code"
)]

use crate::support;

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView, ProcessMode};
use hyperion_engine::automation::AutomationLane;
use hyperion_engine::automation_modes::AutomationMode;
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::session::{
    ClipSource, MemoryClipSource, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::track_pitch::{NEUTRAL, TrackPitchLanes};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, EngineHandle, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;
use support::{SR, clip, tempo};

const BLOCK: u32 = 256;
const TRACK: TrackId = TrackId(10);
const MASTER: TrackId = TrackId(0);
const HZ: f64 = 440.0;

fn sine_source() -> Arc<dyn ClipSource> {
    let frames = 20 * SR as usize;
    let mut buffer = AudioBuffer::new(2, frames);
    for ch in 0..2 {
        for (i, v) in buffer.channel_mut(ch).iter_mut().enumerate() {
            *v = (0.5 * (core::f64::consts::TAU * HZ * i as f64 / SR).sin()) as f32;
        }
    }
    Arc::new(MemoryClipSource::new(Arc::new(buffer), SR))
}

fn constant(value: f32) -> Option<AutomationLane> {
    let mut lane = AutomationLane::default();
    assert!(lane.add_point(0.0, value, 0.0));
    Some(lane)
}

fn session(pitch: TrackPitchLanes, mode: AutomationMode) -> SessionDesc {
    let mut track = TrackDesc::new(TRACK, TrackKind::Audio, "Sine");
    track.audio_clips.push(clip(0.0, 32.0, sine_source()));
    track.track_pitch = pitch;
    track.automation_mode = mode;
    let mut desc = SessionDesc::with_master();
    desc.routes.push(RouteDesc::audio(TRACK, MASTER));
    desc.tracks.push(track);
    desc
}

struct Rig {
    engine: Engine,
    handle: EngineHandle,
    compiler: SessionCompiler,
    out: AudioBuffer,
}

impl Rig {
    fn new(desc: &SessionDesc, play: bool) -> Self {
        let (engine, handle) = Engine::new(EngineConfig {
            sample_rate: SR,
            max_block_frames: BLOCK,
            mode: ProcessMode::Realtime,
            ..EngineConfig::default()
        });
        let mut rig = Self {
            engine,
            handle,
            compiler: SessionCompiler::new(),
            out: AudioBuffer::new(2, BLOCK as usize),
        };
        rig.send(desc);
        if play {
            rig.handle.transport(TransportCommand::Play).unwrap();
        }
        rig
    }

    fn send(&mut self, desc: &SessionDesc) {
        let plan = self
            .compiler
            .compile(
                desc,
                &tempo(),
                &PlanConfig::for_engine(self.engine.config()),
            )
            .expect("compile");
        self.handle
            .send_session(&mut self.compiler, plan)
            .expect("send");
    }

    /// Runs `blocks` blocks; returns the left channel.
    fn run(&mut self, blocks: usize) -> Vec<f32> {
        let mut left = Vec::with_capacity(blocks * BLOCK as usize);
        for _ in 0..blocks {
            let Self { engine, out, .. } = self;
            assert_rt_safe(|| {
                engine.run_device_block(
                    BLOCK,
                    AudioView::empty(),
                    out.view_mut(),
                    StreamTime::default(),
                );
            });
            left.extend_from_slice(self.out.channel(0));
        }
        left
    }
}

/// Mean frequency from rising zero crossings.
fn frequency(signal: &[f32]) -> f64 {
    let crossings: Vec<usize> = signal
        .windows(2)
        .enumerate()
        .filter(|(_, w)| w[0] <= 0.0 && w[1] > 0.0)
        .map(|(i, _)| i)
        .collect();
    assert!(crossings.len() > 2, "no signal");
    let span = (crossings[crossings.len() - 1] - crossings[0]) as f64;
    (crossings.len() - 1) as f64 * SR / span
}

#[test]
fn neutral_lanes_and_mode_off_sound_like_no_lanes() {
    let neutral = TrackPitchLanes {
        bend: constant(NEUTRAL[0]),
        depth: constant(NEUTRAL[1]),
        rate: constant(NEUTRAL[2]),
    };
    let bent = TrackPitchLanes {
        bend: constant(1.0),
        depth: constant(1.0),
        rate: None,
    };
    let mut plain = Rig::new(
        &session(TrackPitchLanes::default(), AutomationMode::Read),
        true,
    );
    let mut flat = Rig::new(&session(neutral, AutomationMode::Read), true);
    let mut off = Rig::new(&session(bent, AutomationMode::Off), true);
    let reference = plain.run(100);
    assert!(reference.iter().any(|v| v.abs() > 0.4));
    assert_eq!(flat.run(100), reference);
    assert_eq!(off.run(100), reference);
}

#[test]
fn a_bend_lane_shifts_the_track_and_only_while_rolling() {
    let up = || TrackPitchLanes {
        bend: constant(1.0),
        depth: None,
        rate: None,
    };
    let mut rig = Rig::new(&session(up(), AutomationMode::Read), true);
    let out = rig.run(200);
    // Settled from 0.2 s on: an octave up.
    let got = frequency(&out[(0.2 * SR) as usize..]);
    assert!((got / (2.0 * HZ) - 1.0).abs() < 0.02, "{got} Hz");
    // A new plan with the same lanes goes on without a fresh fade-in.
    rig.send(&session(up(), AutomationMode::Read));
    let next = rig.run(40);
    let got = frequency(&next);
    assert!(
        (got / (2.0 * HZ) - 1.0).abs() < 0.03,
        "{got} Hz after a new plan"
    );

    // Stopped, the stage stays neutral: nothing plays here, and it stays silent and finite.
    let mut stopped = Rig::new(&session(up(), AutomationMode::Read), false);
    assert!(stopped.run(20).iter().all(|v| *v == 0.0));
}
