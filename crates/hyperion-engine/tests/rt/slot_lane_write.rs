//! Automation writing of the host's own lanes through the running engine (legacy
//! lane ids -100..=-103): an insert slot's mix and switch, and the host volume and pitch of an
//! instrument (the track's and one further down the chain). A held control writes its lane and the lane is not played meanwhile, a lane that
//! is read takes the control over again, and the logged steps rebuild the written lanes on the
//! control side. Every block runs under the real-time guard.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    reason = "test code"
)]

use crate::support;

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{
    AudioBuffer, AudioView, BusLayout, PrepareInfo, ProcessContext, ProcessMode, ProcessStatus,
    Processor, ProcessorError,
};
use hyperion_engine::automation::{
    AutomationLane, AutomationPoint, PARAM_INSTRUMENT_PITCH, PARAM_INSTRUMENT_VOLUME,
    PARAM_SLOT_ENABLED, PARAM_SLOT_MIX,
};
use hyperion_engine::automation_modes::{AutomationMode, parameter_key};
use hyperion_engine::automation_write::{
    AUTOMATION_WRITE_CAPACITY, AutomationWrite, AutomationWriteReader, LaneReplay, LaneWriteOp,
    automation_write, touch_track,
};
use hyperion_engine::plan::{
    InstrumentHost, PlanConfig, TrackChange, lane_from_pitch, lane_from_volume,
};
use hyperion_engine::protocol::Command;
use hyperion_engine::session::{
    ClipSource, InsertDesc, InsertId, InsertInstrumentDesc, InsertSlotLanesDesc, MemoryClipSource,
    RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, EngineHandle, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;
use support::{SR, clip, tempo};

const BLOCK: u32 = 256;
const TRACK: TrackId = TrackId(10);
const INSERT: InsertId = InsertId(70);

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

/// Silences what it gets: the slot's output is its dry share alone.
struct Silence;

impl Processor for Silence {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        ctx.main.fill(0.0);
        ProcessStatus::Continue
    }
}

fn silence_insert() -> InsertDesc {
    InsertDesc::new(
        INSERT,
        Arc::new(|| Box::new(Silence)),
        BusLayout::stereo_effect(),
    )
}

/// One written lane as the control side keeps it.
struct Kept {
    key: i32,
    lane: AutomationLane,
    replay: LaneReplay,
    steps: usize,
    stops: usize,
}

struct Rig {
    engine: Engine,
    handle: EngineHandle,
    write: AutomationWrite,
    reader: AutomationWriteReader,
    kept: Vec<Kept>,
    out: AudioBuffer,
}

impl Rig {
    /// Runs `desc` (with the write log set) and keeps the lanes `kept` (key, the project's lane).
    fn new(mut desc: SessionDesc, kept: Vec<(i32, AutomationLane)>) -> Self {
        let (write, reader) = automation_write(AUTOMATION_WRITE_CAPACITY);
        desc.automation_write = Some(write.clone());
        let (engine, mut handle) = Engine::new(EngineConfig {
            sample_rate: SR,
            max_block_frames: BLOCK,
            mode: ProcessMode::Realtime,
            ..EngineConfig::default()
        });
        let mut compiler = SessionCompiler::new();
        let plan = compiler
            .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
            .expect("compile");
        handle.send_session(&mut compiler, plan).expect("send");
        Self {
            engine,
            handle,
            write,
            reader,
            kept: kept
                .into_iter()
                .map(|(key, mut lane)| {
                    lane.reserve_realtime();
                    Kept {
                        key,
                        lane,
                        replay: LaneReplay::new(),
                        steps: 0,
                        stops: 0,
                    }
                })
                .collect(),
            out: AudioBuffer::new(2, BLOCK as usize),
        }
    }

    fn change(&mut self, change: TrackChange) {
        self.handle
            .send(Command::SetTrack {
                track: TRACK,
                change,
            })
            .expect("send");
    }

    /// Runs `blocks` blocks; the left output of the last frame.
    fn run(&mut self, blocks: usize) -> f32 {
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
        }
        self.out.channel(0).last().copied().unwrap_or(0.0)
    }

    fn touch(&self, key: i32, held: bool) {
        if held {
            self.write.touches().begin(touch_track(TRACK), key);
        } else {
            self.write.touches().end(touch_track(TRACK), key);
        }
    }

    /// Replays what the engine logged on the kept lanes.
    fn drain(&mut self) {
        let Self { reader, kept, .. } = self;
        reader.drain(|w| {
            assert_eq!(w.track, TRACK);
            let Some(kept) = kept.iter_mut().find(|k| k.key == w.key) else {
                return;
            };
            match w.op {
                LaneWriteOp::Step { .. } => kept.steps += 1,
                LaneWriteOp::Stop => kept.stops += 1,
                LaneWriteOp::Unwritten => {}
            }
            kept.replay.apply(&w.op, &mut kept.lane);
        });
        assert_eq!(reader.dropped(), 0);
    }

    fn kept(&self, key: i32) -> &Kept {
        self.kept.iter().find(|k| k.key == key).unwrap()
    }
}

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 2.0e-3
}

#[test]
fn touch_mode_writes_the_slot_mix_and_switch_the_user_moves() {
    let mix_key = parameter_key(0, PARAM_SLOT_MIX);
    let switch_key = parameter_key(0, PARAM_SLOT_ENABLED);
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, TrackKind::Audio, "Clip");
    track.audio_clips.push(clip(0.0, 16.0, dc_source()));
    track.automation_mode = AutomationMode::Touch;
    track.inserts.push(silence_insert());
    track.insert_slot_lanes.push(InsertSlotLanesDesc {
        insert: INSERT,
        mix: Some(flat_lane(1.0)),
        enabled: Some(flat_lane(1.0)),
    });
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    let mut rig = Rig::new(
        desc,
        vec![(mix_key, flat_lane(1.0)), (switch_key, flat_lane(1.0))],
    );
    rig.handle.transport(TransportCommand::Play).unwrap();
    // Read: fully wet, the insert silences the track.
    assert!(rig.run(40).abs() < 1.0e-4);

    // The mix held and moved: a quarter wet, three quarters of the dry signal pass.
    rig.touch(mix_key, true);
    rig.change(TrackChange::InsertMix {
        insert: INSERT,
        mix: 0.25,
    });
    let quarter = rig.run(60);
    rig.touch(mix_key, false);
    // Released: after the hold and the glide the lane plays again.
    assert!(rig.run(200).abs() < 1.0e-4);

    // The switch held and turned off: the dry signal passes the insert.
    rig.touch(switch_key, true);
    rig.change(TrackChange::InsertBypass {
        insert: INSERT,
        bypass: true,
    });
    let dry = rig.run(60);
    rig.touch(switch_key, false);
    assert!(dry > 0.1, "{dry}");
    assert!(near(quarter, 0.75 * dry), "{quarter} {dry}");
    // Released: the lane switches the insert back on.
    assert!(rig.run(200).abs() < 1.0e-4);

    rig.handle.transport(TransportCommand::Stop).unwrap();
    rig.run(2);
    rig.drain();
    for key in [mix_key, switch_key] {
        let kept = rig.kept(key);
        assert_eq!(kept.stops, 1);
        assert!(kept.steps >= 559, "{}", kept.steps);
        assert!(!kept.replay.is_writing());
    }
    // 40 blocks of 256 frames at 120 bpm are 0.43 beats; the mix was held up to 1.07 beats,
    // the switch from 3.2 to 3.84.
    let mix = &rig.kept(mix_key).lane;
    assert!(near(mix.value_at(0.2).unwrap(), 1.0));
    assert!(near(mix.value_at(0.9).unwrap(), 0.25));
    assert!(near(mix.value_at(3.0).unwrap(), 1.0));
    let switch = &rig.kept(switch_key).lane;
    assert!(near(switch.value_at(2.5).unwrap(), 1.0));
    assert!(near(switch.value_at(3.6).unwrap(), 0.0));
    assert!(near(switch.value_at(6.0).unwrap(), 1.0));
}

#[test]
fn write_mode_records_the_instrument_host_volume_and_pitch() {
    let volume_key = parameter_key(0, PARAM_INSTRUMENT_VOLUME);
    let pitch_key = parameter_key(0, PARAM_INSTRUMENT_PITCH);
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, TrackKind::Instrument, "Synth");
    track.automation_mode = AutomationMode::Write;
    track.inserts.push(silence_insert());
    // A pitch lane without points is written too.
    track.instrument_volume_lane = Some(flat_lane(0.5));
    track.instrument_pitch_lane = Some(AutomationLane::default());
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    let mut rig = Rig::new(
        desc,
        vec![
            (volume_key, flat_lane(0.5)),
            (pitch_key, AutomationLane::default()),
        ],
    );
    rig.handle.transport(TransportCommand::Play).unwrap();
    // The host settings are written from the start (neutral: 0 dB, no shift).
    rig.run(40);
    rig.change(TrackChange::InstrumentHost(InstrumentHost {
        volume_db: -6.0,
        pitch: 7,
    }));
    rig.run(60);
    rig.handle.transport(TransportCommand::Stop).unwrap();
    rig.run(2);
    rig.drain();
    for key in [volume_key, pitch_key] {
        let kept = rig.kept(key);
        assert_eq!(kept.stops, 1);
        assert!(kept.steps >= 99, "{}", kept.steps);
    }
    let volume = &rig.kept(volume_key).lane;
    assert!(near(volume.value_at(0.2).unwrap(), lane_from_volume(0.0)));
    assert!(near(volume.value_at(0.9).unwrap(), lane_from_volume(-6.0)));
    assert!(near(volume.value_at(64.0).unwrap(), 0.5));
    let pitch = &rig.kept(pitch_key).lane;
    assert!(near(pitch.value_at(0.2).unwrap(), lane_from_pitch(0)));
    assert!(near(pitch.value_at(0.9).unwrap(), lane_from_pitch(7)));
}

/// Legacy: every slot prepared as an instrument has its own host volume and pitch, and its
/// lanes (keyed by the slot) are written like the first instrument's.
#[test]
fn write_mode_records_the_host_lanes_of_an_instrument_further_down_the_chain() {
    const LATER: InsertId = InsertId(71);
    let first_volume = parameter_key(0, PARAM_INSTRUMENT_VOLUME);
    let volume_key = parameter_key(1, PARAM_INSTRUMENT_VOLUME);
    let pitch_key = parameter_key(1, PARAM_INSTRUMENT_PITCH);
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, TrackKind::Instrument, "Layers");
    track.automation_mode = AutomationMode::Write;
    track.inserts.push(silence_insert());
    track.inserts.push(InsertDesc::new(
        LATER,
        Arc::new(|| Box::new(Silence)),
        BusLayout::stereo_effect(),
    ));
    track.instrument_volume_lane = Some(flat_lane(0.5));
    // The later instrument's pitch lane has no points yet: it is written too.
    track.insert_instruments.push(InsertInstrumentDesc {
        insert: LATER,
        mpe: None,
        host: None,
        volume_lane: Some(flat_lane(0.5)),
        pitch_lane: Some(AutomationLane::default()),
    });
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    let mut rig = Rig::new(
        desc,
        vec![
            (first_volume, flat_lane(0.5)),
            (volume_key, flat_lane(0.5)),
            (pitch_key, AutomationLane::default()),
        ],
    );
    rig.handle.transport(TransportCommand::Play).unwrap();
    rig.run(40);
    // The later instrument's controls move; the first instrument's stay.
    rig.change(TrackChange::InsertInstrumentHost {
        insert: LATER,
        host: InstrumentHost {
            volume_db: -6.0,
            pitch: -5,
        },
    });
    rig.run(60);
    rig.handle.transport(TransportCommand::Stop).unwrap();
    rig.run(2);
    rig.drain();
    for key in [first_volume, volume_key, pitch_key] {
        let kept = rig.kept(key);
        assert_eq!(kept.stops, 1, "{key}");
        assert!(kept.steps >= 99, "{key}: {}", kept.steps);
    }
    let volume = &rig.kept(volume_key).lane;
    assert!(near(volume.value_at(0.2).unwrap(), lane_from_volume(0.0)));
    assert!(near(volume.value_at(0.9).unwrap(), lane_from_volume(-6.0)));
    assert!(near(volume.value_at(64.0).unwrap(), 0.5));
    let pitch = &rig.kept(pitch_key).lane;
    assert!(near(pitch.value_at(0.2).unwrap(), lane_from_pitch(0)));
    assert!(near(pitch.value_at(0.9).unwrap(), lane_from_pitch(-5)));
    // The first instrument kept its neutral volume over the whole pass.
    let first = &rig.kept(first_volume).lane;
    assert!(near(first.value_at(0.9).unwrap(), lane_from_volume(0.0)));
}

/// The slot form of the host change reaches the track's instrument when the insert is the
/// chain's first one, and is refused for an insert that holds no instrument.
#[test]
fn the_slot_host_change_finds_its_instrument() {
    let volume_key = parameter_key(0, PARAM_INSTRUMENT_VOLUME);
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, TrackKind::Instrument, "Synth");
    track.automation_mode = AutomationMode::Write;
    track.inserts.push(silence_insert());
    track.instrument_volume_lane = Some(flat_lane(0.5));
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    let mut rig = Rig::new(desc, vec![(volume_key, flat_lane(0.5))]);
    rig.handle.transport(TransportCommand::Play).unwrap();
    rig.run(40);
    rig.change(TrackChange::InsertInstrumentHost {
        insert: INSERT,
        host: InstrumentHost {
            volume_db: -12.0,
            pitch: 0,
        },
    });
    // No instrument in an unknown insert: nothing changes.
    rig.change(TrackChange::InsertInstrumentHost {
        insert: InsertId(999),
        host: InstrumentHost {
            volume_db: 6.0,
            pitch: 0,
        },
    });
    rig.run(60);
    rig.handle.transport(TransportCommand::Stop).unwrap();
    rig.run(2);
    rig.drain();
    let volume = &rig.kept(volume_key).lane;
    assert!(near(volume.value_at(0.9).unwrap(), lane_from_volume(-12.0)));
}

#[test]
fn a_mix_change_needs_the_slots_dry_path() {
    // A fully wet slot without lanes has no dry path: the change is not applied, the slot
    // stays fully wet.
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, TrackKind::Audio, "Clip");
    track.audio_clips.push(clip(0.0, 16.0, dc_source()));
    track.inserts.push(silence_insert());
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    let mut rig = Rig::new(desc, Vec::new());
    rig.handle.transport(TransportCommand::Play).unwrap();
    rig.change(TrackChange::InsertMix {
        insert: INSERT,
        mix: 0.25,
    });
    assert!(rig.run(40).abs() < 1.0e-4);
}
