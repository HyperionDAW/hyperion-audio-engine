//! Automation writing of an insert parameter lane through the running engine:
//! the plan cannot read the plug-in back, so the control side names the parameter
//! (`ModulationDesc::bases`) and reports user moves (`Command::SetParameterBase`); a held or
//! moved parameter writes its lane and the lane plays nothing meanwhile, a lane that is read
//! plays, and the logged steps rebuild the written lane on the control side. Every block runs
//! under the real-time guard.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    reason = "test code"
)]

use crate::support;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use hyperion_audio_io::StreamTime;
use hyperion_core::{
    AudioBuffer, AudioView, BusLayout, EventBody, ParamId, PrepareInfo, ProcessContext,
    ProcessMode, ProcessStatus, Processor, ProcessorError,
};
use hyperion_engine::automation::{AutomationLane, AutomationPoint};
use hyperion_engine::automation_modes::{AutomationMode, parameter_key};
use hyperion_engine::automation_write::{
    AUTOMATION_WRITE_CAPACITY, AutomationWrite, AutomationWriteReader, LaneReplay, LaneWriteOp,
    automation_write, touch_track,
};
use hyperion_engine::modulation::ParameterBaseDesc;
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::protocol::Command;
use hyperion_engine::session::{
    ClipSource, InsertDesc, InsertId, MemoryClipSource, ParamLaneDesc, RouteDesc, SessionDesc,
    TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, EngineHandle, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;
use support::{SR, clip, tempo};

const BLOCK: u32 = 256;
const TRACK: TrackId = TrackId(10);
/// The written parameter: index 3 of the insert in slot 0, event id 7.
const PARAMETER: i32 = 3;
const PARAM: ParamId = ParamId(7);
/// The parameter's value when the session is built.
const START: f32 = 0.3;

fn key() -> i32 {
    parameter_key(0, PARAMETER)
}

fn flat_lane(value: f32) -> AutomationLane {
    AutomationLane::from_points([
        AutomationPoint::new(0.0, value),
        AutomationPoint::new(64.0, value),
    ])
}

fn dc_source() -> Arc<dyn ClipSource> {
    let mut buffer = AudioBuffer::new(2, 20 * 24_000);
    buffer.view_mut().fill(0.5);
    Arc::new(MemoryClipSource::new(Arc::new(buffer), SR))
}

/// What the insert received for [`PARAM`].
#[derive(Clone, Default)]
struct Probe {
    last: Arc<AtomicU32>,
    count: Arc<AtomicU32>,
}

impl Probe {
    fn last(&self) -> f32 {
        f32::from_bits(self.last.load(Ordering::Relaxed))
    }

    fn count(&self) -> u32 {
        self.count.load(Ordering::Relaxed)
    }
}

/// Notes the parameter events it gets and passes the audio.
struct Listener(Probe);

impl Processor for Listener {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for event in ctx.events_in {
            if let EventBody::Param { id, value } = event.body
                && id == PARAM
            {
                #[allow(clippy::cast_possible_truncation, reason = "test value")]
                let value = value as f32;
                self.0.last.store(value.to_bits(), Ordering::Relaxed);
                self.0.count.fetch_add(1, Ordering::Relaxed);
            }
        }
        ProcessStatus::Continue
    }
}

fn session(
    mode: AutomationMode,
    lane: AutomationLane,
    named: bool,
    probe: &Probe,
    write: &AutomationWrite,
) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, TrackKind::Audio, "Clip");
    track.audio_clips.push(clip(0.0, 16.0, dc_source()));
    track.automation_mode = mode;
    let factory_probe = probe.clone();
    let mut insert = InsertDesc::new(
        InsertId(70),
        Arc::new(move || Box::new(Listener(factory_probe.clone()))),
        BusLayout::stereo_effect(),
    );
    insert
        .param_lanes
        .push(ParamLaneDesc { param: PARAM, lane });
    track.inserts.push(insert);
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    if named {
        desc.modulation.bases.push(ParameterBaseDesc {
            track: 10,
            slot: 0,
            parameter: PARAMETER,
            id: PARAM,
            value: START,
        });
    }
    desc.automation_write = Some(write.clone());
    desc
}

struct Rig {
    engine: Engine,
    handle: EngineHandle,
    write: AutomationWrite,
    reader: AutomationWriteReader,
    probe: Probe,
    /// The project's lane and its replay.
    project: AutomationLane,
    replay: LaneReplay,
    steps: usize,
    stops: usize,
}

impl Rig {
    fn new(mode: AutomationMode, lane: AutomationLane, named: bool) -> Self {
        let (write, reader) = automation_write(AUTOMATION_WRITE_CAPACITY);
        let (engine, mut handle) = Engine::new(EngineConfig {
            sample_rate: SR,
            max_block_frames: BLOCK,
            mode: ProcessMode::Realtime,
            ..EngineConfig::default()
        });
        let probe = Probe::default();
        let desc = session(mode, lane.clone(), named, &probe, &write);
        let mut compiler = SessionCompiler::new();
        let plan = compiler
            .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
            .expect("compile");
        handle.send_session(&mut compiler, plan).expect("send");
        let mut project = lane;
        project.reserve_realtime();
        Self {
            engine,
            handle,
            write,
            reader,
            probe,
            project,
            replay: LaneReplay::new(),
            steps: 0,
            stops: 0,
        }
    }

    /// The user moves the parameter in the plug-in.
    fn move_parameter(&mut self, value: f32) {
        self.handle
            .send(Command::SetParameterBase {
                track: TRACK,
                slot: 0,
                parameter: PARAMETER,
                value,
            })
            .expect("send");
    }

    fn run(&mut self, blocks: usize) {
        let mut out = AudioBuffer::new(2, BLOCK as usize);
        for _ in 0..blocks {
            assert_rt_safe(|| {
                self.engine.run_device_block(
                    BLOCK,
                    AudioView::empty(),
                    out.view_mut(),
                    StreamTime::default(),
                );
            });
        }
    }

    /// Replays what the engine logged for the parameter lane on the project's lane.
    fn drain(&mut self) {
        let Self {
            reader,
            project,
            replay,
            steps,
            stops,
            ..
        } = self;
        reader.drain(|w| {
            assert_eq!(w.track, TRACK);
            if w.key != key() {
                return;
            }
            match w.op {
                LaneWriteOp::Step { .. } => *steps += 1,
                LaneWriteOp::Stop => *stops += 1,
                LaneWriteOp::Unwritten => {}
            }
            replay.apply(&w.op, project);
        });
    }
}

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 2.0e-3
}

#[test]
fn touch_mode_reads_the_parameter_lane_until_the_parameter_is_held() {
    let mut rig = Rig::new(AutomationMode::Touch, flat_lane(0.8), true);
    rig.handle.transport(TransportCommand::Play).unwrap();
    // Read: the lane plays.
    rig.run(40);
    assert!(near(rig.probe.last(), 0.8), "{}", rig.probe.last());

    // Held and moved in the plug-in: the lane takes the move and plays nothing (the plug-in
    // holds the value the user gave it).
    rig.write.touches().begin(touch_track(TRACK), key());
    rig.move_parameter(0.2);
    let before = rig.probe.count();
    rig.run(60);
    assert_eq!(rig.probe.count(), before);
    rig.write.touches().end(touch_track(TRACK), key());
    // Released: after the hold and the glide the lane plays again.
    rig.run(200);
    assert!(near(rig.probe.last(), 0.8), "{}", rig.probe.last());
    assert!(rig.probe.count() > before);
    rig.handle.transport(TransportCommand::Stop).unwrap();
    rig.run(2);
    rig.drain();
    assert_eq!(rig.reader.dropped(), 0);
    assert_eq!(rig.stops, 1);
    assert!(rig.steps >= 299, "{}", rig.steps);

    let lane = &rig.project;
    // 40 blocks of 256 frames at 120 bpm are 0.43 beats, the next 60 end at 1.07.
    assert!(near(lane.value_at(0.3).unwrap(), 0.8));
    assert!(near(lane.value_at(0.9).unwrap(), 0.2));
    assert!(near(lane.value_at(3.0).unwrap(), 0.8));
}

#[test]
fn write_mode_records_the_parameter_from_play_to_stop() {
    let mut rig = Rig::new(AutomationMode::Write, flat_lane(0.9), true);
    rig.handle.transport(TransportCommand::Play).unwrap();
    // The parameter's value is written from the start, the lane plays nothing.
    rig.run(40);
    rig.move_parameter(0.7);
    rig.run(60);
    assert_eq!(rig.probe.count(), 0);
    rig.handle.transport(TransportCommand::Stop).unwrap();
    rig.run(2);
    rig.drain();
    assert_eq!(rig.stops, 1);
    assert!(rig.steps >= 99, "{}", rig.steps);
    assert!(!rig.replay.is_writing());

    let lane = &rig.project;
    assert!(near(lane.value_at(0.2).unwrap(), START));
    assert!(near(lane.value_at(0.9).unwrap(), 0.7));
    assert!(near(lane.value_at(64.0).unwrap(), 0.9));
}

/// A switch clicked in the editor sends its gesture begin, value and end within one UI turn:
/// the touch is over before the audio thread sees it. The move alone opens the pass, as in 1.x (a
/// move counts as a touch held for 0.6 s), and Latch keeps it to the stop.
#[test]
fn latch_writes_a_move_whose_touch_ended_before_the_engine_saw_it() {
    let mut rig = Rig::new(AutomationMode::Latch, flat_lane(0.0), true);
    rig.handle.transport(TransportCommand::Play).unwrap();
    rig.run(40);
    rig.write.touches().begin(touch_track(TRACK), key());
    rig.write.touches().end(touch_track(TRACK), key());
    rig.move_parameter(1.0);
    rig.run(60);
    rig.handle.transport(TransportCommand::Stop).unwrap();
    rig.run(2);
    rig.drain();
    assert_eq!(rig.stops, 1);
    let lane = &rig.project;
    // 40 blocks are 0.43 beats; the pass runs from there to the stop at 1.07.
    assert!(near(lane.value_at(0.3).unwrap(), 0.0));
    assert!(near(lane.value_at(0.9).unwrap(), 1.0));
}

#[test]
fn a_parameter_the_control_side_did_not_name_is_only_played() {
    let mut rig = Rig::new(AutomationMode::Write, flat_lane(0.9), false);
    rig.handle.transport(TransportCommand::Play).unwrap();
    rig.run(40);
    assert!(near(rig.probe.last(), 0.9), "{}", rig.probe.last());
    rig.handle.transport(TransportCommand::Stop).unwrap();
    rig.run(2);
    rig.drain();
    assert_eq!((rig.steps, rig.stops), (0, 0));
}
