//! Spare writable lanes: a track in Touch, Latch or Write records the
//! first pass of a plug-in parameter that has no lane yet. The plan reserves a few spare lanes
//! per writing track; the first touch of such a parameter binds one, the pass is logged under
//! the parameter's key like any lane, and the control side creates the project lane from it.
//! Every block runs under the real-time guard (binding allocates nothing).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    reason = "test code"
)]

use crate::support;

use std::collections::HashMap;
use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{
    AudioBuffer, AudioView, BusLayout, PrepareInfo, ProcessContext, ProcessMode, ProcessStatus,
    Processor, ProcessorError,
};
use hyperion_engine::automation::AutomationLane;
use hyperion_engine::automation_modes::{AutomationMode, parameter_key};
use hyperion_engine::automation_write::{
    AUTOMATION_WRITE_CAPACITY, AutomationWrite, AutomationWriteReader, LaneReplay, LaneWriteOp,
    automation_write, touch_track,
};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::protocol::Command;
use hyperion_engine::session::{
    ClipSource, InsertDesc, InsertId, MemoryClipSource, RouteDesc, SessionDesc, TrackDesc, TrackId,
    TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, EngineHandle, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;
use support::{SR, clip, tempo};

const BLOCK: u32 = 256;
const TRACK: TrackId = TrackId(12);
/// The engine's spare lanes per writing track.
const SPARES: i32 = 4;

/// Touch key of parameter `parameter` of the insert at position 0.
fn key(parameter: i32) -> i32 {
    parameter_key(0, parameter)
}

fn dc_source() -> Arc<dyn ClipSource> {
    let mut buffer = AudioBuffer::new(2, 20 * 24_000);
    buffer.view_mut().fill(0.5);
    Arc::new(MemoryClipSource::new(Arc::new(buffer), SR))
}

/// Passes the audio; the plan has no lane of any of its parameters.
struct Effect;

impl Processor for Effect {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, _ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        ProcessStatus::Continue
    }
}

fn session(mode: AutomationMode, write: &AutomationWrite) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, TrackKind::Audio, "Clip");
    track.audio_clips.push(clip(0.0, 16.0, dc_source()));
    track.automation_mode = mode;
    track.inserts.push(InsertDesc::new(
        InsertId(80),
        Arc::new(|| Box::new(Effect)),
        BusLayout::stereo_effect(),
    ));
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    desc.automation_write = Some(write.clone());
    desc
}

/// What the log said about one key, replayed on a project lane that starts empty.
struct Kept {
    replay: LaneReplay,
    lane: AutomationLane,
    steps: usize,
    stops: usize,
    unwritten: usize,
}

impl Kept {
    fn new() -> Self {
        Self {
            replay: LaneReplay::new(),
            lane: AutomationLane::with_realtime_capacity(),
            steps: 0,
            stops: 0,
            unwritten: 0,
        }
    }
}

struct Rig {
    engine: Engine,
    handle: EngineHandle,
    compiler: SessionCompiler,
    mode: AutomationMode,
    write: AutomationWrite,
    reader: AutomationWriteReader,
    kept: HashMap<i32, Kept>,
}

impl Rig {
    fn new(mode: AutomationMode) -> Self {
        let (write, reader) = automation_write(AUTOMATION_WRITE_CAPACITY);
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
            mode,
            write,
            reader,
            kept: HashMap::new(),
        };
        rig.rebuild();
        rig
    }

    /// A new plan of the same session: the project changed elsewhere, or a pass was undone
    /// (the parameter has no lane again).
    fn rebuild(&mut self) {
        let desc = session(self.mode, &self.write);
        let plan = self
            .compiler
            .compile(
                &desc,
                &tempo(),
                &PlanConfig::for_engine(self.engine.config()),
            )
            .expect("compile");
        self.handle
            .send_session(&mut self.compiler, plan)
            .expect("send");
    }

    fn touch(&self, parameter: i32, held: bool) {
        let touches = self.write.touches();
        if held {
            touches.begin(touch_track(TRACK), key(parameter));
        } else {
            touches.end(touch_track(TRACK), key(parameter));
        }
    }

    /// The user moves the parameter in the plug-in.
    fn move_parameter(&mut self, parameter: i32, value: f32) {
        self.handle
            .send(Command::SetParameterBase {
                track: TRACK,
                slot: 0,
                parameter,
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

    /// Replays the logged parameter steps per key (the fader and pan lanes are left out).
    fn drain(&mut self) {
        let kept = &mut self.kept;
        self.reader.drain(|w| {
            assert_eq!(w.track, TRACK);
            if w.key < 1_000_000 {
                return;
            }
            let k = kept.entry(w.key).or_insert_with(Kept::new);
            match w.op {
                LaneWriteOp::Step { .. } => k.steps += 1,
                LaneWriteOp::Stop => k.stops += 1,
                LaneWriteOp::Unwritten => k.unwritten += 1,
            }
            k.replay.apply(&w.op, &mut k.lane);
        });
        assert_eq!(self.reader.dropped(), 0);
    }

    fn kept(&self, parameter: i32) -> Option<&Kept> {
        self.kept.get(&key(parameter))
    }

    fn steps(&self, parameter: i32) -> usize {
        self.kept(parameter).map_or(0, |k| k.steps)
    }
}

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 2.0e-3
}

#[test]
fn a_first_pass_on_a_never_automated_parameter_records_its_points() {
    let mut rig = Rig::new(AutomationMode::Touch);
    rig.handle.transport(TransportCommand::Play).unwrap();
    rig.run(20);
    // A move before any touch binds nothing.
    rig.move_parameter(3, 0.9);
    rig.run(5);
    // Held and moved: 25 blocks of 256 frames at 120 bpm are 0.27 beats, the pass runs to
    // 1.55 (120 blocks).
    rig.touch(3, true);
    rig.move_parameter(3, 0.2);
    rig.run(60);
    rig.move_parameter(3, 0.6);
    rig.run(60);
    rig.touch(3, false);
    rig.run(20);
    rig.handle.transport(TransportCommand::Stop).unwrap();
    rig.run(2);
    rig.drain();

    let kept = rig.kept(3).expect("the parameter's pass is logged");
    assert!(kept.steps >= 140, "{}", kept.steps);
    assert_eq!((kept.stops, kept.unwritten), (1, 0));
    assert!(!kept.replay.is_writing());
    // The pass took the moves; the base came from the touch, not from a lane.
    assert!(!kept.lane.is_empty());
    assert!(near(kept.lane.value_at(0.5).unwrap(), 0.2));
    assert!(near(kept.lane.value_at(1.3).unwrap(), 0.6));
}

#[test]
fn a_touch_past_the_spares_is_not_written_and_logged_once() {
    let mut rig = Rig::new(AutomationMode::Latch);
    rig.handle.transport(TransportCommand::Play).unwrap();
    rig.run(4);
    for parameter in 0..=SPARES {
        rig.touch(parameter, true);
        rig.move_parameter(parameter, 0.5);
        rig.run(4);
    }
    // The refused parameter moves again: still one refusal.
    rig.move_parameter(SPARES, 0.7);
    rig.run(10);
    rig.handle.transport(TransportCommand::Stop).unwrap();
    rig.run(2);
    rig.drain();
    for parameter in 0..SPARES {
        let kept = rig.kept(parameter).expect("bound");
        assert!(kept.steps > 0 && kept.stops == 1 && kept.unwritten == 0);
    }
    let refused = rig.kept(SPARES).expect("the refusal carries the key");
    assert_eq!((refused.steps, refused.stops, refused.unwritten), (0, 0, 1));

    // The next plan has its spares free again.
    for parameter in 0..=SPARES {
        rig.touch(parameter, false);
    }
    rig.rebuild();
    rig.handle.transport(TransportCommand::Play).unwrap();
    rig.run(2);
    rig.touch(SPARES, true);
    rig.move_parameter(SPARES, 0.4);
    rig.run(10);
    rig.drain();
    let kept = rig.kept(SPARES).unwrap();
    assert!(kept.steps > 0, "{}", kept.steps);
    assert_eq!(kept.unwritten, 1);
}

#[test]
fn a_new_project_frees_a_bound_spare_without_a_word() {
    let mut rig = Rig::new(AutomationMode::Latch);
    rig.handle.transport(TransportCommand::Play).unwrap();
    rig.run(2);
    rig.touch(5, true);
    rig.move_parameter(5, 0.3);
    rig.run(10);
    rig.drain();
    let before = rig.steps(5);
    assert!(before > 0);

    // The project closes while the pass runs; the new one reuses the track id.
    let _ = rig.handle.shared().begin_project();
    rig.run(10);
    rig.handle.transport(TransportCommand::Stop).unwrap();
    rig.run(2);
    rig.drain();
    let kept = rig.kept(5).unwrap();
    assert_eq!(kept.steps, before, "no step after the project ended");
    assert_eq!(kept.stops, 0, "nothing is stored into the new project");

    // The new project's tracks get spares again (the touch is still held).
    rig.handle.transport(TransportCommand::Play).unwrap();
    rig.move_parameter(5, 0.8);
    rig.run(4);
    rig.drain();
    assert!(rig.steps(5) > before);
}

#[test]
fn a_new_plan_inside_a_pass_carries_it_and_an_undone_pass_frees_its_spares() {
    let mut rig = Rig::new(AutomationMode::Latch);
    rig.handle.transport(TransportCommand::Play).unwrap();
    rig.run(2);
    for parameter in 0..SPARES {
        rig.touch(parameter, true);
        rig.move_parameter(parameter, 0.25);
    }
    rig.run(20);
    // A new plan inside the pass: it goes on without a break.
    rig.rebuild();
    rig.move_parameter(0, 0.75);
    rig.run(40);
    rig.handle.transport(TransportCommand::Stop).unwrap();
    rig.run(2);
    rig.drain();
    let kept = rig.kept(0).unwrap();
    assert!(kept.steps >= 60, "{}", kept.steps);
    assert_eq!(kept.stops, 1);
    // 22 blocks are 0.23 beats, 62 are 0.66.
    assert!(near(kept.lane.value_at(0.1).unwrap(), 0.25));
    assert!(near(kept.lane.value_at(0.5).unwrap(), 0.75));

    // The pass is undone: the parameters have no lane again, and the plan built for the
    // undo has every spare free, so a fifth parameter is written.
    for parameter in 0..SPARES {
        rig.touch(parameter, false);
    }
    rig.rebuild();
    rig.handle.transport(TransportCommand::Play).unwrap();
    rig.run(2);
    rig.touch(SPARES + 1, true);
    rig.move_parameter(SPARES + 1, 0.6);
    rig.run(10);
    rig.drain();
    let fifth = rig.kept(SPARES + 1).unwrap();
    assert!(fifth.steps > 0);
    assert_eq!(fifth.unwritten, 0);
}

#[test]
fn a_track_that_only_reads_has_no_spares() {
    let mut rig = Rig::new(AutomationMode::Read);
    rig.handle.transport(TransportCommand::Play).unwrap();
    rig.run(2);
    rig.touch(2, true);
    rig.move_parameter(2, 0.4);
    rig.run(10);
    rig.handle.transport(TransportCommand::Stop).unwrap();
    rig.run(2);
    rig.drain();
    assert!(rig.kept(2).is_none());
}
