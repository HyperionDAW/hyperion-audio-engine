//! Automation writing through the running engine: a track in Touch, Latch or Write records its
//! fader into the volume lane while the transport rolls, the fader follows a lane that is read,
//! and the logged steps rebuild the written lane on the control side
//! (`hyperion_engine::automation_write`). Every block runs under the real-time guard.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    reason = "test code"
)]

use crate::support;

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView, ProcessMode};
use hyperion_engine::automation::{AutomationLane, AutomationPoint};
use hyperion_engine::automation_modes::{AutomationMode, VOLUME_KEY};
use hyperion_engine::automation_write::{
    AUTOMATION_WRITE_CAPACITY, AutomationWrite, AutomationWriteReader, LaneReplay, LaneWriteOp,
    automation_write, touch_track,
};
use hyperion_engine::plan::{PlanConfig, TrackChange};
use hyperion_engine::protocol::Command;
use hyperion_engine::session::{
    ClipSource, MemoryClipSource, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, EngineHandle, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;
use support::{SR, clip, tempo};

const BLOCK: u32 = 256;
const TRACK: TrackId = TrackId(10);
/// Level of the clip the track plays.
const DC: f32 = 0.5;

fn dc_source() -> Arc<dyn ClipSource> {
    let mut buffer = AudioBuffer::new(2, 20 * 24_000);
    buffer.view_mut().fill(DC);
    Arc::new(MemoryClipSource::new(Arc::new(buffer), SR))
}

fn flat_lane(value: f32) -> AutomationLane {
    AutomationLane::from_points([
        AutomationPoint::new(0.0, value),
        AutomationPoint::new(64.0, value),
    ])
}

fn session(
    mode: AutomationMode,
    lane: Option<AutomationLane>,
    write: &AutomationWrite,
) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, TrackKind::Audio, "Clip");
    track.audio_clips.push(clip(0.0, 16.0, dc_source()));
    track.volume = 0.3;
    track.automation_mode = mode;
    track.volume_lane = lane;
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    desc.automation_write = Some(write.clone());
    desc
}

struct Rig {
    engine: Engine,
    handle: EngineHandle,
    compiler: SessionCompiler,
    write: AutomationWrite,
    reader: AutomationWriteReader,
    /// The project's lane and its replay.
    project: AutomationLane,
    replay: LaneReplay,
    steps: usize,
    stops: usize,
}

impl Rig {
    fn new(mode: AutomationMode, lane: Option<AutomationLane>, process: ProcessMode) -> Self {
        let (write, reader) = automation_write(AUTOMATION_WRITE_CAPACITY);
        let (engine, handle) = Engine::new(EngineConfig {
            sample_rate: SR,
            max_block_frames: BLOCK,
            mode: process,
            ..EngineConfig::default()
        });
        let mut project = lane.clone().unwrap_or_default();
        project.reserve_realtime();
        let mut rig = Self {
            engine,
            handle,
            compiler: SessionCompiler::new(),
            write,
            reader,
            project,
            replay: LaneReplay::new(),
            steps: 0,
            stops: 0,
        };
        rig.send(mode, lane);
        rig
    }

    fn send(&mut self, mode: AutomationMode, lane: Option<AutomationLane>) {
        let desc = session(mode, lane, &self.write);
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

    fn fader(&mut self, volume: f32) {
        self.handle
            .send(Command::SetTrack {
                track: TRACK,
                change: TrackChange::Volume(volume),
            })
            .expect("send");
    }

    /// Runs `blocks` blocks under the allocation guard; the last frame of the left channel.
    fn run(&mut self, blocks: usize) -> f32 {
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
        out.channel(0).last().copied().unwrap_or(0.0)
    }

    /// Replays what the engine logged on the project's lane.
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
            // A writing track logs its pan lane as well; the rig keeps the volume lane.
            if w.key != VOLUME_KEY {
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
fn write_mode_records_the_fader_from_play_to_stop() {
    let mut rig = Rig::new(
        AutomationMode::Write,
        Some(flat_lane(0.9)),
        ProcessMode::Realtime,
    );
    // Stopped: nothing is written, the lane is not played either way.
    rig.run(4);
    rig.drain();
    assert_eq!((rig.steps, rig.stops), (0, 0));

    rig.handle.transport(TransportCommand::Play).unwrap();
    // The fader plays (0.3), not the lane (0.9).
    assert!(near(rig.run(40), 0.3 * DC));
    rig.fader(0.7);
    assert!(near(rig.run(60), 0.7 * DC));
    rig.handle.transport(TransportCommand::Stop).unwrap();
    rig.run(2);
    rig.drain();
    assert_eq!(rig.stops, 1);
    assert!(rig.steps >= 99, "{}", rig.steps);
    assert_eq!(rig.reader.dropped(), 0);
    assert!(!rig.replay.is_writing());

    // 100 blocks are a little over one beat: the pass replaced the lane up to there and left
    // the points after it alone (the lane ramps from the last written point to the old one).
    let lane = &rig.project;
    assert!(near(lane.value_at(0.2).unwrap(), 0.3));
    assert!(near(lane.value_at(0.9).unwrap(), 0.7));
    assert!(near(lane.value_at(64.0).unwrap(), 0.9));
}

#[test]
fn touch_mode_reads_the_lane_until_the_fader_is_held() {
    let mut rig = Rig::new(
        AutomationMode::Touch,
        Some(flat_lane(0.8)),
        ProcessMode::Realtime,
    );
    rig.handle.transport(TransportCommand::Play).unwrap();
    // Read: the lane plays although the fader was at 0.3.
    assert!(near(rig.run(40), 0.8 * DC));

    rig.write.touches().begin(touch_track(TRACK), VOLUME_KEY);
    rig.fader(0.2);
    assert!(near(rig.run(60), 0.2 * DC));
    rig.write.touches().end(touch_track(TRACK), VOLUME_KEY);
    // Released: after the hold and the glide the lane plays again.
    assert!(near(rig.run(200), 0.8 * DC));
    rig.handle.transport(TransportCommand::Stop).unwrap();
    rig.run(2);
    rig.drain();
    assert_eq!(rig.reader.dropped(), 0);

    let lane = &rig.project;
    // 40 blocks of 256 frames at 120 bpm are 0.43 beats, the next 60 end at 1.07.
    assert!(near(lane.value_at(0.3).unwrap(), 0.8));
    assert!(near(lane.value_at(0.9).unwrap(), 0.2));
    assert!(near(lane.value_at(3.0).unwrap(), 0.8));
}

/// A locate forwards in the middle of a pass ends it where it was: the lane between the two
/// places keeps its points, in what plays as in the replay on the control side.
#[test]
fn a_locate_forwards_in_a_pass_keeps_what_lies_between() {
    let ramp =
        || AutomationLane::from_points((0..64).map(|i| AutomationPoint::new(f64::from(i), 0.9)));
    for mode in [
        AutomationMode::Write,
        AutomationMode::Latch,
        AutomationMode::Touch,
    ] {
        let mut rig = Rig::new(mode, Some(ramp()), ProcessMode::Realtime);
        rig.write.touches().begin(touch_track(TRACK), VOLUME_KEY);
        rig.handle.transport(TransportCommand::Play).unwrap();
        rig.run(60);
        rig.handle
            .transport(TransportCommand::LocateBeats(8.5))
            .unwrap();
        rig.run(60);
        rig.handle.transport(TransportCommand::Stop).unwrap();
        rig.run(2);
        rig.drain();
        assert_eq!(rig.reader.dropped(), 0);
        let kept: Vec<f64> = rig
            .project
            .points()
            .iter()
            .map(|p| p.beat)
            .filter(|b| *b > 0.7 && *b < 8.4)
            .collect();
        let expected: Vec<f64> = (1..9).map(f64::from).collect();
        assert_eq!(kept, expected, "{mode:?}");
        // Both stretches are written, the lane between them plays as before.
        let lane = &rig.project;
        assert!(near(lane.value_at(0.4).unwrap(), 0.3), "{mode:?}");
        assert!(near(lane.value_at(4.5).unwrap(), 0.9), "{mode:?}");
        assert!(near(lane.value_at(8.8).unwrap(), 0.3), "{mode:?}");
    }
}

#[test]
fn a_new_plan_in_the_middle_of_a_pass_keeps_the_pass() {
    let record = |swap: bool| {
        let mut rig = Rig::new(AutomationMode::Write, None, ProcessMode::Realtime);
        rig.handle.transport(TransportCommand::Play).unwrap();
        rig.run(30);
        rig.fader(0.6);
        rig.run(30);
        if swap {
            // The control side compiles from the project's lane as it is now.
            rig.drain();
            let lane = rig.project.clone();
            rig.send(AutomationMode::Write, Some(lane));
            rig.fader(0.6);
        }
        rig.run(30);
        rig.handle.transport(TransportCommand::Stop).unwrap();
        rig.run(2);
        rig.drain();
        assert_eq!(rig.stops, 1);
        rig.project.points().to_vec()
    };
    let plain = record(false);
    assert!(plain.len() >= 3, "{plain:?}");
    assert_eq!(record(true), plain);
}

#[test]
fn a_render_plays_the_lanes_of_a_writing_track() {
    let mut rig = Rig::new(
        AutomationMode::Write,
        Some(flat_lane(0.8)),
        ProcessMode::Offline,
    );
    rig.handle.transport(TransportCommand::Play).unwrap();
    assert!(near(rig.run(40), 0.8 * DC));
    rig.drain();
    assert_eq!(rig.steps, 0);
}

#[test]
fn off_plays_no_lane() {
    let mut rig = Rig::new(
        AutomationMode::Off,
        Some(flat_lane(0.8)),
        ProcessMode::Realtime,
    );
    rig.handle.transport(TransportCommand::Play).unwrap();
    assert!(near(rig.run(40), 0.3 * DC));
    rig.drain();
    assert_eq!(rig.steps, 0);
}
