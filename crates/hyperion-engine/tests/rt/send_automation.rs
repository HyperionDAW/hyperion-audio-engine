//! Send level automation through the running engine ([`SessionDesc::send_lanes`]): the lane
//! replaces the send's stored gain sample by sample while the timeline rolls, holds its value
//! at the playhead while stopped, publishes the level it plays, and leaves a send without a
//! lane exactly as it was. A live send level ([`TrackChange::SendGain`]) moves the send over
//! one block without a new plan. Every block runs under the real-time guard.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]

use crate::support;

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView, ProcessMode};
use hyperion_engine::automation::{AutomationLane, AutomationPoint};
use hyperion_engine::automation_modes::AutomationMode;
use hyperion_engine::plan::{MeterBank, PlanConfig, TrackChange};
use hyperion_engine::protocol::Command;
use hyperion_engine::session::{
    ClipSource, MemoryClipSource, RouteDesc, SendLaneDesc, SessionDesc, TrackDesc, TrackId,
    TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, EngineHandle, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;
use support::{SR, clip, tempo};

const BLOCK: u32 = 256;
const SOURCE: TrackId = TrackId(10);
const BUS: TrackId = TrackId(20);
const DC: f32 = 0.5;

fn dc_source() -> Arc<dyn ClipSource> {
    let mut buffer = AudioBuffer::new(2, 20 * 24_000);
    buffer.view_mut().fill(DC);
    Arc::new(MemoryClipSource::new(Arc::new(buffer), SR))
}

/// A DC track that is heard only through a send to a bus (gain `gain`), the bus routed to
/// the master; with `lane`, the send's level follows it.
fn session(gain: f32, pan: f32, lane: Option<AutomationLane>) -> SessionDesc {
    let mut source = TrackDesc::new(SOURCE, TrackKind::Audio, "Source");
    source.audio_clips.push(clip(0.0, 64.0, dc_source()));
    let bus = TrackDesc::new(BUS, TrackKind::Bus, "Bus");
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(source);
    desc.tracks.push(bus);
    desc.routes.push(RouteDesc {
        gain,
        pan,
        ..RouteDesc::audio(SOURCE, BUS)
    });
    desc.routes.push(RouteDesc::audio(BUS, TrackId(0)));
    if let Some(lane) = lane {
        desc.send_lanes.push(SendLaneDesc {
            source: SOURCE,
            destination: BUS,
            lane,
        });
    }
    desc
}

/// From 0 at beat 0 to 1 at beat 4 (two seconds at 120 bpm), then held.
fn rising() -> AutomationLane {
    AutomationLane::from_points([
        AutomationPoint {
            beat: 0.0,
            value: 0.0,
            ..AutomationPoint::default()
        },
        AutomationPoint {
            beat: 4.0,
            value: 1.0,
            ..AutomationPoint::default()
        },
    ])
}

struct Rig {
    engine: Engine,
    handle: EngineHandle,
    out: AudioBuffer,
    meters: Arc<MeterBank>,
}

impl Rig {
    fn new(desc: &SessionDesc, play: bool) -> Self {
        let (engine, mut handle) = Engine::new(EngineConfig {
            sample_rate: SR,
            max_block_frames: BLOCK,
            mode: ProcessMode::Realtime,
            ..EngineConfig::default()
        });
        let mut compiler = SessionCompiler::new();
        let plan = compiler
            .compile(desc, &tempo(), &PlanConfig::for_engine(engine.config()))
            .expect("compile");
        let meters = plan.meters();
        handle.send_session(&mut compiler, plan).expect("send");
        if play {
            handle.transport(TransportCommand::Play).unwrap();
        }
        Self {
            engine,
            handle,
            out: AudioBuffer::new(2, BLOCK as usize),
            meters,
        }
    }

    /// Runs `blocks` blocks; returns every left sample.
    fn run(&mut self, blocks: usize) -> Vec<f32> {
        let Self { engine, out, .. } = self;
        let mut left = Vec::with_capacity(blocks * BLOCK as usize);
        for _ in 0..blocks {
            assert_rt_safe(|| {
                engine.run_device_block(
                    BLOCK,
                    AudioView::empty(),
                    out.view_mut(),
                    StreamTime::default(),
                );
            });
            left.extend_from_slice(&out.channel(0)[..BLOCK as usize]);
        }
        left
    }
}

#[test]
fn a_send_lane_sets_the_level_sample_by_sample_while_rolling() {
    // The reference: the same send at unity, no lane.
    let unity = *Rig::new(&session(1.0, 0.0, None), true)
        .run(40)
        .last()
        .unwrap();
    assert!(unity > 0.2, "{unity}");

    // The stored gain (0.25) is replaced by the lane.
    let mut rig = Rig::new(&session(0.25, 0.0, Some(rising())), true);
    let left = rig.run(375); // 96 000 frames: the two-second rise.
    // Linear in time: at frame n the level is n / 96 000 (one frame of slack for where
    // playback starts).
    for &n in &[24_000usize, 48_000, 72_000] {
        let expected = unity * n as f32 / 96_000.0;
        assert!(
            (left[n] - expected).abs() < unity * 2.0 / 96_000.0 + 1e-6,
            "{n}: {} {expected}",
            left[n]
        );
    }
    // Sample by sample: neighbouring frames differ by one frame's share of the rise.
    let largest = left[1..]
        .windows(2)
        .fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()));
    assert!(largest < unity * 2.0 / 96_000.0 + 1e-6, "{largest}");
    // The level it played last is published for the mixer.
    let level = rig.meters.send_level(SOURCE, BUS).unwrap();
    assert!((level - 1.0).abs() < 1e-3, "{level}");
    assert_eq!(rig.meters.send_level(BUS, TrackId(0)), None);
    // Past the last point the lane holds 1.
    let held = *rig.run(4).last().unwrap();
    assert!((held - unity).abs() < 1e-5, "{held} {unity}");
}

#[test]
fn a_panned_automated_send_keeps_its_pan() {
    // Pan fully right: the left channel gets nothing, whatever the level.
    let mut rig = Rig::new(&session(1.0, 1.0, Some(rising())), true);
    let left = rig.run(200);
    assert!(left.iter().all(|s| s.abs() < 1e-6));
}

#[test]
fn stopped_the_send_holds_the_lane_value_at_the_playhead() {
    // At the playhead (beat 0) the lane is 0: the bus hears nothing, though the stored gain
    // is 1. (Stopped, the clip does not play either, so this checks the published level.)
    let mut rig = Rig::new(&session(1.0, 0.0, Some(rising())), false);
    rig.run(8);
    let level = rig.meters.send_level(SOURCE, BUS).unwrap();
    assert!(level.abs() < 1e-6, "{level}");
    rig.handle.transport(TransportCommand::Play).unwrap();
    rig.run(1);
}

#[test]
fn a_send_without_a_lane_or_with_an_empty_one_plays_its_stored_gain() {
    let plain = Rig::new(&session(0.5, 0.0, None), true).run(40);
    let empty = Rig::new(&session(0.5, 0.0, Some(AutomationLane::default())), true).run(40);
    assert_eq!(plain, empty);
    let mut rig = Rig::new(&session(0.5, 0.0, Some(AutomationLane::default())), true);
    rig.run(4);
    assert_eq!(rig.meters.send_level(SOURCE, BUS), None);
}

#[test]
fn a_source_track_with_automation_off_keeps_its_stored_send_gain() {
    let plain = Rig::new(&session(0.5, 0.0, None), true).run(40);
    let mut off = session(0.5, 0.0, Some(rising()));
    for track in off.tracks.iter_mut().filter(|t| t.id == SOURCE) {
        track.automation_mode = AutomationMode::Off;
    }
    let mut rig = Rig::new(&off, true);
    assert_eq!(rig.run(40), plain);
    assert_eq!(rig.meters.send_level(SOURCE, BUS), None);
}

impl Rig {
    fn send_gain(&mut self, source: TrackId, destination: TrackId, gain: f32) {
        self.handle
            .send(Command::SetTrack {
                track: source,
                change: TrackChange::SendGain { destination, gain },
            })
            .expect("command");
    }

    fn resend(&mut self, desc: &SessionDesc) {
        let mut compiler = SessionCompiler::new();
        let plan = compiler
            .compile(
                desc,
                &tempo(),
                &PlanConfig::for_engine(self.engine.config()),
            )
            .expect("compile");
        self.handle.send_session(&mut compiler, plan).expect("send");
    }
}

/// A send knob drag ([`TrackChange::SendGain`]) reaches the bus without a new plan: the
/// level moves over one block (no step), then holds; a new plan plays its stored gain again.
#[test]
fn a_live_send_level_reaches_the_bus_over_one_block_without_a_new_plan() {
    let mut rig = Rig::new(&session(1.0, 0.0, None), true);
    let unity = *rig.run(40).last().unwrap();
    assert!(unity > 0.2, "{unity}");

    rig.send_gain(SOURCE, BUS, 0.25);
    let ramp = rig.run(1);
    // Linear from unity to a quarter across the block: no jump larger than one frame's share.
    let step = unity * 0.75 / BLOCK as f32;
    let mut previous = unity;
    for &s in &ramp {
        assert!(s <= previous + 1e-6, "falls only: {s} after {previous}");
        assert!(
            (previous - s) <= step + 1e-5,
            "one frame's share: {previous} -> {s}"
        );
        previous = s;
    }
    let held = rig.run(4);
    let quarter = unity * 0.25;
    assert!(
        held.iter().all(|s| (s - quarter).abs() < 1e-5),
        "{:?}",
        &held[..4]
    );

    // A send to the master is not live (the master hears every track); nothing changes.
    rig.send_gain(BUS, TrackId(0), 0.0);
    let still = *rig.run(4).last().unwrap();
    assert!((still - quarter).abs() < 1e-5, "{still}");

    // The next plan plays its stored gain (the app commits the level into it).
    rig.resend(&session(0.5, 0.0, None));
    let after = *rig.run(8).last().unwrap();
    assert!((after - unity * 0.5).abs() < 1e-5, "{after}");
}

/// A level lane that plays decides the send's level; a live change does not fight it.
#[test]
fn a_playing_send_lane_overrides_a_live_send_level() {
    let lane = AutomationLane::from_points([AutomationPoint {
        beat: 0.0,
        value: 0.5,
        ..AutomationPoint::default()
    }]);
    let reference = *Rig::new(&session(1.0, 0.0, Some(lane.clone())), true)
        .run(40)
        .last()
        .unwrap();
    let mut rig = Rig::new(&session(1.0, 0.0, Some(lane)), true);
    rig.run(20);
    rig.send_gain(SOURCE, BUS, 0.0);
    let after = *rig.run(20).last().unwrap();
    assert!((after - reference).abs() < 1e-6, "{after} {reference}");
}

/// Send level recording (Touch / Latch / Write): the source track's lane writer records the
/// send knob ([`TrackChange::SendGain`]) under [`send_key`] of the destination, and the
/// logged steps rebuild the lane on the control side.
mod recording {
    use super::*;

    use hyperion_engine::automation_modes::{send_destination, send_key};
    use hyperion_engine::automation_write::{
        AUTOMATION_WRITE_CAPACITY, AutomationWrite, AutomationWriteReader, LaneReplay, LaneWriteOp,
        automation_write, touch_track,
    };

    fn flat(value: f32) -> AutomationLane {
        AutomationLane::from_points([
            AutomationPoint {
                beat: 0.0,
                value,
                ..AutomationPoint::default()
            },
            AutomationPoint {
                beat: 64.0,
                value,
                ..AutomationPoint::default()
            },
        ])
    }

    struct Recorder {
        rig: Rig,
        write: AutomationWrite,
        reader: AutomationWriteReader,
        project: AutomationLane,
        replay: LaneReplay,
        steps: usize,
        stops: usize,
        /// The level the send plays at unity (left channel).
        unity: f32,
    }

    impl Recorder {
        fn new(mode: AutomationMode, lane: Option<AutomationLane>) -> Self {
            let unity = *Rig::new(&session(1.0, 0.0, None), true)
                .run(40)
                .last()
                .unwrap();
            assert!(unity > 0.2, "{unity}");
            let (write, reader) = automation_write(AUTOMATION_WRITE_CAPACITY);
            let mut desc = session(0.3, 0.0, lane.clone());
            for track in desc.tracks.iter_mut().filter(|t| t.id == SOURCE) {
                track.automation_mode = mode;
            }
            desc.automation_write = Some(write.clone());
            let mut project = lane.unwrap_or_default();
            project.reserve_realtime();
            Self {
                rig: Rig::new(&desc, false),
                write,
                reader,
                project,
                replay: LaneReplay::new(),
                steps: 0,
                stops: 0,
                unity,
            }
        }

        fn key() -> i32 {
            send_key(BUS.0).unwrap()
        }

        /// The send's level as the bus hears it, from the last frame of `blocks` blocks.
        fn level(&mut self, blocks: usize) -> f32 {
            *self.rig.run(blocks).last().unwrap() / self.unity
        }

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
                if w.key != Self::key() {
                    return;
                }
                assert_eq!(w.track, SOURCE);
                assert_eq!(w.send_destination(), Some(BUS));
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
    fn send_keys_are_clear_of_the_other_lane_keys_and_name_their_destination() {
        use hyperion_engine::automation_modes::{PAN_KEY, VOLUME_KEY, parameter_key};
        for destination in [0u64, 1, 20, 999_999, 2_146_483_648] {
            let key = send_key(destination).unwrap();
            // Below the fader and pan keys, and every parameter key is positive.
            assert!(key < PAN_KEY.min(VOLUME_KEY), "{key}");
            assert!(parameter_key(0, -103) > 0);
            assert_eq!(send_destination(key), Some(destination));
        }
        assert_eq!(send_key(2_146_483_649), None);
        assert_eq!(send_destination(VOLUME_KEY), None);
        assert_eq!(send_destination(parameter_key(3, 7)), None);
    }

    #[test]
    fn touch_writes_the_send_knob_while_it_is_held_and_the_lane_plays_again_after() {
        let mut r = Recorder::new(AutomationMode::Touch, Some(flat(0.8)));
        r.rig.handle.transport(TransportCommand::Play).unwrap();
        // Read: the lane plays, not the stored level (0.3).
        assert!(near(r.level(40), 0.8), "{}", r.level(1));

        r.write
            .touches()
            .begin(touch_track(SOURCE), Recorder::key());
        r.rig.send_gain(SOURCE, BUS, 0.2);
        assert!(near(r.level(60), 0.2));
        r.write.touches().end(touch_track(SOURCE), Recorder::key());
        // Released: after the hold and the glide the lane plays again.
        assert!(near(r.level(200), 0.8));
        r.rig.handle.transport(TransportCommand::Stop).unwrap();
        r.rig.run(2);
        r.drain();
        assert_eq!(r.reader.dropped(), 0);
        assert_eq!(r.stops, 1);
        assert!(r.steps >= 300, "{}", r.steps);
        assert!(!r.replay.is_writing());

        // 40 blocks of 256 frames at 120 bpm are 0.43 beats, the next 60 end at 1.07.
        let lane = &r.project;
        assert!(near(lane.value_at(0.3).unwrap(), 0.8));
        assert!(near(lane.value_at(0.9).unwrap(), 0.2));
        assert!(near(lane.value_at(3.0).unwrap(), 0.8));
    }

    #[test]
    fn write_overwrites_the_send_lane_with_the_knob_from_play_to_stop() {
        let mut r = Recorder::new(AutomationMode::Write, Some(flat(0.9)));
        // Stopped: nothing is written.
        r.rig.run(4);
        r.drain();
        assert_eq!((r.steps, r.stops), (0, 0));

        r.rig.handle.transport(TransportCommand::Play).unwrap();
        // The knob plays (its stored 0.3), not the lane (0.9).
        assert!(near(r.level(40), 0.3));
        r.rig.send_gain(SOURCE, BUS, 0.7);
        assert!(near(r.level(60), 0.7));
        r.rig.handle.transport(TransportCommand::Stop).unwrap();
        r.rig.run(2);
        r.drain();
        assert_eq!(r.stops, 1);
        assert!(r.steps >= 99, "{}", r.steps);

        // The pass replaced the lane up to where it stopped and left the rest.
        let lane = &r.project;
        assert!(near(lane.value_at(0.2).unwrap(), 0.3));
        assert!(near(lane.value_at(0.9).unwrap(), 0.7));
        assert!(near(lane.value_at(64.0).unwrap(), 0.9));
    }

    #[test]
    fn latch_keeps_writing_after_release_and_a_send_without_a_lane_gets_one() {
        let mut r = Recorder::new(AutomationMode::Latch, None);
        r.rig.handle.transport(TransportCommand::Play).unwrap();
        // No lane: the stored level plays and nothing is written yet.
        assert!(near(r.level(40), 0.3));
        r.write
            .touches()
            .begin(touch_track(SOURCE), Recorder::key());
        r.rig.send_gain(SOURCE, BUS, 0.6);
        r.rig.run(20);
        r.write.touches().end(touch_track(SOURCE), Recorder::key());
        // Latched: the knob's level is held and written until Stop.
        assert!(near(r.level(200), 0.6));
        r.rig.handle.transport(TransportCommand::Stop).unwrap();
        r.rig.run(2);
        r.drain();
        assert_eq!(r.stops, 1);
        let lane = &r.project;
        assert!(!lane.is_empty());
        assert!(near(lane.value_at(2.0).unwrap(), 0.6));
    }

    /// A send moved while stopped (live level plus the project edit, so the
    /// next plan stores the new level) starts a later Touch pass at that level, not at the
    /// level of the plan that was running when the send was created.
    #[test]
    fn a_level_set_while_stopped_is_where_a_later_pass_starts_after_a_new_plan() {
        let mut r = Recorder::new(AutomationMode::Touch, None);
        // Stopped: the knob goes from the stored 0.3 to 0.65, the app commits it into the
        // project and sends the next plan (same mode) with that stored level.
        r.rig.send_gain(SOURCE, BUS, 0.65);
        r.rig.run(2);
        let mut desc = session(0.65, 0.0, None);
        for track in desc.tracks.iter_mut().filter(|t| t.id == SOURCE) {
            track.automation_mode = AutomationMode::Touch;
        }
        desc.automation_write = Some(r.write.clone());
        r.rig.resend(&desc);
        r.rig.run(2);

        r.rig.handle.transport(TransportCommand::Play).unwrap();
        assert!(near(r.level(40), 0.65), "{}", r.level(1));
        // A touch that does not move the knob: the pass writes the knob's level.
        r.write
            .touches()
            .begin(touch_track(SOURCE), Recorder::key());
        r.rig.run(40);
        r.write.touches().end(touch_track(SOURCE), Recorder::key());
        r.rig.handle.transport(TransportCommand::Stop).unwrap();
        r.rig.run(2);
        r.drain();
        assert_eq!(r.stops, 1);
        let lane = &r.project;
        assert!(!lane.is_empty());
        let start = lane.value_at(0.0).unwrap();
        assert!(
            near(start, 0.65),
            "the pass starts at the level set while stopped: {start}"
        );
        assert!(near(lane.value_at(0.6).unwrap(), 0.65));
    }
}
