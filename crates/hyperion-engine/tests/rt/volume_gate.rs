//! The strip's volume gate through the running engine (`hyperion_engine::volume_gate`): the
//! drawn curve repeats on the beat at the master, a session without a gate and one with a gate
//! that is off play the same bits, a new plan goes on without a step, a removed gate glides
//! out, and a locate starts at the curve's own value. Every block runs under the real-time
//! guard.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]

use crate::support;

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView, ProcessMode};
use hyperion_engine::automation::AutomationPoint;
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::session::{
    ClipSource, MemoryClipSource, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::volume_gate::VolumeGateDesc;
use hyperion_engine::{Engine, EngineConfig, EngineHandle, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;
use support::{SR, clip, tempo};

const BLOCK: u32 = 256;
const TRACK: TrackId = TrackId(10);
/// The support tempo is 120 bpm at 48 kHz.
const BEAT: usize = 24_000;

/// Up from silence to full over the cycle, then the vertical drop.
fn ramp() -> VolumeGateDesc {
    VolumeGateDesc {
        on: true,
        cycle_beats: 1.0,
        depth: 1.0,
        smooth_ms: 0.0,
        points: vec![
            AutomationPoint::new(0.0, 0.0),
            AutomationPoint::new(1.0, 1.0),
        ],
    }
}

fn session(gate: Option<VolumeGateDesc>) -> SessionDesc {
    let mut buffer = AudioBuffer::new(2, 20 * BEAT);
    buffer.view_mut().fill(0.5);
    let source: Arc<dyn ClipSource> = Arc::new(MemoryClipSource::new(Arc::new(buffer), SR));
    let mut track = TrackDesc::new(TRACK, TrackKind::Audio, "Clip");
    track.audio_clips.push(clip(0.0, 64.0, source));
    track.volume_gate = gate;
    let mut desc = SessionDesc::with_master();
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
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
    fn new(desc: &SessionDesc) -> Self {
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
        rig.handle.transport(TransportCommand::Play).unwrap();
        rig
    }

    fn send(&mut self, desc: &SessionDesc) {
        let config = PlanConfig::for_engine(self.engine.config());
        let plan = self
            .compiler
            .compile(desc, &tempo(), &config)
            .expect("compile");
        self.handle
            .send_session(&mut self.compiler, plan)
            .expect("send");
    }

    /// The left samples of the next `blocks` blocks.
    fn run(&mut self, blocks: usize) -> Vec<f32> {
        let mut heard = Vec::with_capacity(blocks * BLOCK as usize);
        let Self { engine, out, .. } = self;
        for _ in 0..blocks {
            assert_rt_safe(|| {
                engine.run_device_block(
                    BLOCK,
                    AudioView::empty(),
                    out.view_mut(),
                    StreamTime::default(),
                );
            });
            heard.extend_from_slice(&out.channel(0)[..BLOCK as usize]);
        }
        heard
    }
}

fn largest_step(samples: &[f32]) -> f32 {
    samples
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max)
}

#[test]
fn the_curve_repeats_on_the_beat_at_the_master() {
    let plain = Rig::new(&session(None)).run(200);
    let gated = Rig::new(&session(Some(ramp()))).run(200);
    // Both start with the engine's own start fade; the gate is a gain on top of it.
    let mut worst = 0.0f32;
    for (i, (p, g)) in plain.iter().zip(&gated).enumerate() {
        #[allow(clippy::cast_precision_loss, reason = "test positions are small")]
        let want = p * ((i % BEAT) as f32 / BEAT as f32);
        worst = worst.max((g - want).abs());
    }
    assert!(worst < 1e-5, "{worst}");
    assert!(gated[BEAT - 1] > 0.3 && gated[BEAT].abs() < 1e-6);
}

#[test]
fn a_gate_that_is_off_or_has_no_depth_plays_the_same_bits() {
    let plain = Rig::new(&session(None)).run(120);
    let off = VolumeGateDesc {
        on: false,
        ..ramp()
    };
    let flat = VolumeGateDesc {
        depth: 0.0,
        ..ramp()
    };
    for gate in [off, flat] {
        let heard = Rig::new(&session(Some(gate))).run(120);
        assert!(
            plain
                .iter()
                .zip(&heard)
                .all(|(a, b)| a.to_bits() == b.to_bits())
        );
    }
}

#[test]
fn switching_editing_and_removing_a_gate_while_it_plays_makes_no_step() {
    let gate = VolumeGateDesc {
        smooth_ms: 2.0,
        ..ramp()
    };
    let mut rig = Rig::new(&session(None));
    let level = *rig.run(20).last().unwrap();
    let mut heard = vec![level];
    // The first gate (deep in its cycle's quiet part), an edit, off, and gone, each a new plan.
    let mut edited = gate.clone();
    edited.points[0].value = 0.7;
    let off = VolumeGateDesc {
        on: false,
        ..gate.clone()
    };
    for next in [
        Some(gate.clone()),
        Some(edited),
        Some(off),
        Some(gate),
        None,
    ] {
        rig.send(&session(next));
        heard.extend(rig.run(10));
    }
    // 2 ms at 48 kHz: at most 1/96 of the level per sample.
    let step = largest_step(&heard);
    assert!(step < level / 90.0, "{step} of {level}");
    let last = *heard.last().unwrap();
    assert!((last - level).abs() < 1e-6, "{last} {level}");
}

#[test]
fn a_locate_starts_at_the_value_the_curve_has_there() {
    let mut hold = ramp();
    hold.smooth_ms = 50.0;
    let mut rig = Rig::new(&session(Some(hold)));
    rig.run(40);
    let at = i64::try_from(2 * BEAT + BEAT * 9 / 10).unwrap();
    rig.handle
        .transport(TransportCommand::Locate(at))
        .expect("locate");
    let full = {
        let mut plain = Rig::new(&session(None));
        *plain.run(40).last().unwrap()
    };
    let heard = rig.run(6);
    let ratio = heard[heard.len() - 1] / full;
    // 0.9 of the way up, and the 6 blocks on: no 50 ms glide up from where it was before.
    assert!((0.88..0.97).contains(&ratio), "{ratio}");
}
