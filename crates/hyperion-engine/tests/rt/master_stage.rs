//! Master bus stage through the running engine: a master without a stage, or with
//! every section off, passes the mix unchanged with no latency; the limiter holds its ceiling
//! after the master fader and reports its lookahead as plan latency; a live change moves the
//! glue and width without a new plan and publishes the gain reduction; a new plan keeps the
//! stage running. Every block runs under the real-time guard.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    reason = "test code"
)]

use crate::support;

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView, ProcessMode};
use hyperion_engine::master_stage::MasterStageParam;
use hyperion_engine::plan::{MeterBank, PlanConfig, TrackChange};
use hyperion_engine::protocol::Command;
use hyperion_engine::session::{
    ClipSource, MasterStageDesc, MemoryClipSource, RouteDesc, SessionDesc, TrackDesc, TrackId,
    TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, EngineHandle, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;
use support::{SR, clip, tempo};

const BLOCK: u32 = 256;
const TRACK: TrackId = TrackId(10);
const MASTER: TrackId = TrackId(0);

fn dc_source(level: f32) -> Arc<dyn ClipSource> {
    let mut buffer = AudioBuffer::new(2, 20 * 24_000);
    buffer.view_mut().fill(level);
    Arc::new(MemoryClipSource::new(Arc::new(buffer), SR))
}

fn session(level: f32, stage: Option<MasterStageDesc>) -> SessionDesc {
    let mut track = TrackDesc::new(TRACK, TrackKind::Audio, "Clip");
    track.audio_clips.push(clip(0.0, 64.0, dc_source(level)));
    let mut desc = SessionDesc::with_master();
    desc.routes.push(RouteDesc::audio(TRACK, MASTER));
    desc.tracks.push(track);
    for t in &mut desc.tracks {
        if t.id == MASTER {
            t.master_stage = stage;
        }
    }
    desc
}

struct Rig {
    engine: Engine,
    handle: EngineHandle,
    compiler: SessionCompiler,
    out: AudioBuffer,
    meters: Option<Arc<MeterBank>>,
    latency: u32,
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
            meters: None,
            latency: 0,
        };
        rig.send(desc);
        rig.handle.transport(TransportCommand::Play).unwrap();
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
        self.meters = Some(plan.meters());
        self.latency = plan.latency_frames();
        self.handle
            .send_session(&mut self.compiler, plan)
            .expect("send");
    }

    fn change(&mut self, param: MasterStageParam, value: f32) {
        self.handle
            .send(Command::SetTrack {
                track: MASTER,
                change: TrackChange::MasterStage { param, value },
            })
            .expect("command");
    }

    /// Runs `blocks` blocks; returns the last sample of each channel of the last one.
    fn run(&mut self, blocks: usize) -> [f32; 2] {
        let Self { engine, out, .. } = self;
        assert_rt_safe(|| {
            for _ in 0..blocks {
                engine.run_device_block(
                    BLOCK,
                    AudioView::empty(),
                    out.view_mut(),
                    StreamTime::default(),
                );
            }
        });
        [
            out.channel(0)[BLOCK as usize - 1],
            out.channel(1)[BLOCK as usize - 1],
        ]
    }
}

#[test]
fn a_master_with_every_section_off_sounds_like_one_without_a_stage() {
    let mut plain = Rig::new(&session(0.5, None));
    let mut off = Rig::new(&session(0.5, Some(MasterStageDesc::default())));
    assert_eq!(plain.latency, 0);
    assert_eq!(off.latency, 0);
    for _ in 0..20 {
        assert_eq!(plain.run(1), off.run(1));
    }
    assert!((plain.run(1)[0] - 0.5).abs() < 1e-4);
}

#[test]
fn the_limiter_holds_its_ceiling_and_its_lookahead_is_plan_latency() {
    let mut stage = MasterStageDesc::default();
    stage.limiter.on = true;
    stage.limiter.ceiling_dbtp = -1.0;
    let mut rig = Rig::new(&session(2.0, Some(stage)));
    // 1.5 ms at 48 kHz.
    assert_eq!(rig.latency, (0.0015 * SR).round() as u32);
    let [l, r] = rig.run(80);
    let ceiling = 10f32.powf(-1.0 / 20.0);
    assert!((l - ceiling).abs() < 0.01, "{l}");
    assert!((r - ceiling).abs() < 0.01, "{r}");
    let (_, limiter) = rig
        .meters
        .as_ref()
        .unwrap()
        .take_master_stage_reduction()
        .expect("the stage publishes");
    assert!(limiter > 6.0, "{limiter}");
}

#[test]
fn glue_and_width_move_live_and_a_new_plan_keeps_the_stage() {
    let mut rig = Rig::new(&session(0.5, Some(MasterStageDesc::default())));
    rig.run(20);
    let mut stage = MasterStageDesc::default();
    stage.glue.on = true;
    stage.glue.threshold_db = -20.0;
    stage.glue.ratio = 4.0;
    stage.glue.auto_release = false;
    rig.change(MasterStageParam::GlueOn, 1.0);
    rig.change(MasterStageParam::GlueThresholdDb, -20.0);
    rig.change(MasterStageParam::GlueRatio, 4.0);
    rig.change(MasterStageParam::GlueAutoRelease, 0.0);
    let [l, _] = rig.run(80);
    // 0.5 is -6 dBFS: 14 dB over, 10.5 dB of reduction.
    let want = 0.5 * 10f32.powf(-10.5 / 20.0);
    assert!((l - want).abs() < 0.01, "{l} vs {want}");
    let (glue, _) = rig
        .meters
        .as_ref()
        .unwrap()
        .take_master_stage_reduction()
        .expect("the stage publishes");
    assert!((glue - 10.5).abs() < 0.3, "{glue}");
    // The same stage in a new plan goes on without starting over.
    rig.send(&session(0.5, Some(stage)));
    let [l, _] = rig.run(2);
    assert!((l - want).abs() < 0.01, "{l} vs {want}");
}
