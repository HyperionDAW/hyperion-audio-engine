//! Modulation through the running engine: a macro moves a track's fader and pan, on top of a
//! fader lane as well; an envelope follower hears another track's pre-fader level; a new plan
//! keeps the running sources (`hyperion_engine::modulation`, 1.x).
//! Insert parameters: a stepped parameter keeps its base under modulation, a user
//! move re-bases it once, a removed target gets its base back, a lane is the base.
//! Console numbers: a macro moves the trim over the stored value, which stays.
//! A random source moves an insert parameter, stepped or gliding, the same way every run.
//! Every block runs under the real-time guard.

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
use hyperion_engine::console::{ConsoleDesc, ConsoleParam};
use hyperion_engine::modulation::{
    AssignmentDesc, LfoShape, ModulationDesc, ModulationMonitor, ParameterBaseDesc, SourceDesc,
    SourceKind, TargetDesc, TargetKind,
};
use hyperion_engine::plan::{PlanConfig, TrackChange};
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
/// The modulated track.
const TRACK: TrackId = TrackId(10);
/// The track an envelope follower listens to.
const SOURCE: TrackId = TrackId(11);
/// Level of the clips.
const DC: f32 = 0.5;
/// Gain of 6 dB: a depth of 0.25 at a source value of 1.
const SIX_DB: f32 = 1.995_262_3;

fn dc_source() -> Arc<dyn ClipSource> {
    let mut buffer = AudioBuffer::new(2, 20 * 24_000);
    buffer.view_mut().fill(DC);
    Arc::new(MemoryClipSource::new(Arc::new(buffer), SR))
}

fn track(id: TrackId, volume: f32) -> TrackDesc {
    let mut track = TrackDesc::new(id, TrackKind::Audio, "Clip");
    track.audio_clips.push(clip(0.0, 64.0, dc_source()));
    track.volume = volume;
    track
}

fn assign(kind: TargetKind, depth: f32) -> AssignmentDesc {
    AssignmentDesc {
        source: 1,
        target: TargetDesc { track: 10, kind },
        depth,
        enabled: true,
    }
}

fn session(tracks: Vec<TrackDesc>, modulation: ModulationDesc) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    for track in tracks {
        desc.routes.push(RouteDesc::audio(track.id, TrackId(0)));
        desc.tracks.push(track);
    }
    desc.modulation = modulation;
    desc
}

struct Rig {
    engine: Engine,
    handle: EngineHandle,
    compiler: SessionCompiler,
    /// The monitor of the plan sent last.
    monitor: Option<Arc<ModulationMonitor>>,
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
            monitor: None,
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
        self.monitor = plan.modulation_monitor();
        self.handle
            .send_session(&mut self.compiler, plan)
            .expect("send");
    }

    /// A user move of the modulated parameter.
    fn move_parameter(&mut self, value: f32) {
        self.handle
            .send(Command::SetParameterBase {
                track: TRACK,
                slot: 0,
                parameter: PARAMETER,
                value,
            })
            .expect("command");
    }

    /// What the monitor shows for the modulated parameter: `(value, base)`.
    fn shown(&self) -> Option<(f32, f32)> {
        self.monitor
            .as_ref()
            .and_then(|m| m.display(PARAM_TARGET))
            .map(|d| (d.value, d.base))
    }

    /// Runs `blocks` blocks under the allocation guard; the last frame of both channels.
    fn run(&mut self, blocks: usize) -> (f32, f32) {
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
        let last = |ch: usize| out.channel(ch).last().copied().unwrap_or(0.0);
        (last(0), last(1))
    }
}

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 2.0e-3
}

fn knob(value: f32, assignments: Vec<AssignmentDesc>) -> ModulationDesc {
    ModulationDesc {
        sources: vec![SourceDesc {
            id: 1,
            kind: SourceKind::Macro { value },
        }],
        assignments,
        bases: Vec::new(),
        external: Default::default(),
    }
}

#[test]
fn a_macro_moves_the_fader_and_a_new_plan_moves_the_macro() {
    let desc = |value: f32| {
        session(
            vec![track(TRACK, 0.4)],
            knob(value, vec![assign(TargetKind::Volume, 0.25)]),
        )
    };
    let mut rig = Rig::new(&desc(1.0));
    let (left, right) = rig.run(40);
    assert!(near(left, 0.4 * SIX_DB * DC), "{left}");
    assert!(near(right, left));

    // The knob at 0: the fader plays as it is stored.
    rig.send(&desc(0.0));
    assert!(near(rig.run(40).0, 0.4 * DC));

    // Without modulation the fader is back as well.
    rig.send(&desc(1.0));
    rig.run(40);
    rig.send(&session(vec![track(TRACK, 0.4)], ModulationDesc::default()));
    assert!(near(rig.run(40).0, 0.4 * DC));
}

/// Six dB of the console trim's span, `-24..=18` dB.
const TRIM_SIX_DB: f32 = 6.0 / 42.0;

fn console_track() -> TrackDesc {
    let mut track = track(TRACK, 0.4);
    track.console = Some(ConsoleDesc::default());
    track
}

#[test]
fn a_macro_moves_a_console_number_and_the_stored_value_stays() {
    let kind = TargetKind::Console(ConsoleParam::TrimDb);
    let target = TargetDesc { track: 10, kind };
    let shown = |rig: &Rig| {
        let display = rig
            .monitor
            .as_ref()
            .and_then(|m| m.display(target))
            .unwrap();
        (display.value, display.base)
    };
    let mut rig = Rig::new(&session(
        vec![console_track()],
        knob(1.0, vec![assign(kind, TRIM_SIX_DB)]),
    ));
    let (left, right) = rig.run(40);
    assert!(near(left, 0.4 * SIX_DB * DC), "{left}");
    assert!(near(right, left));
    let (value, base) = shown(&rig);
    assert!(
        (value - 6.0).abs() < 1.0e-3 && base == 0.0,
        "{value} / {base}"
    );

    // A live move of the stored trim: the modulation rides on the new value.
    rig.handle
        .send(Command::SetTrack {
            track: TRACK,
            change: TrackChange::Console {
                param: ConsoleParam::TrimDb,
                value: -6.0,
            },
        })
        .expect("command");
    assert!(near(rig.run(40).0, 0.4 * DC));
    let (value, base) = shown(&rig);
    assert!(value.abs() < 1.0e-3 && base == -6.0, "{value} / {base}");

    // Without modulation the console plays its stored trim.
    rig.send(&session(vec![console_track()], ModulationDesc::default()));
    assert!(near(rig.run(40).0, 0.4 * DC));
}

#[test]
fn a_console_switch_is_no_modulation_target() {
    let kind = TargetKind::Console(ConsoleParam::InputOn);
    let mut rig = Rig::new(&session(
        vec![console_track()],
        knob(1.0, vec![assign(kind, 1.0)]),
    ));
    assert!(near(rig.run(40).0, 0.4 * DC));
    assert!(rig.monitor.as_ref().is_none_or(|m| m.plan().is_empty()));
}

#[test]
fn a_macro_moves_the_pan() {
    let centre = Rig::new(&session(vec![track(TRACK, 0.4)], ModulationDesc::default())).run(40);
    let mut rig = Rig::new(&session(
        vec![track(TRACK, 0.4)],
        knob(1.0, vec![assign(TargetKind::Pan, 1.0)]),
    ));
    let (left, right) = rig.run(40);
    assert!(left.abs() < 1.0e-3, "{left}");
    assert!(right >= centre.1 - 1.0e-3, "{right} / {}", centre.1);
}

/// As in 1.x: a macro at 0.25 with full depth on the pan sets the pan to 0.25,
/// the same image as the pan knob at 0.25 (linear, not only the full throw).
#[test]
fn a_macro_at_a_quarter_pans_like_the_knob_at_a_quarter() {
    for value in [0.25_f32, 0.5, 0.75] {
        let mut panned = track(TRACK, 0.4);
        panned.pan = value;
        let knob_image = Rig::new(&session(vec![panned], ModulationDesc::default())).run(40);
        let mut rig = Rig::new(&session(
            vec![track(TRACK, 0.4)],
            knob(value, vec![assign(TargetKind::Pan, 1.0)]),
        ));
        let (left, right) = rig.run(40);
        assert!(
            near(left, knob_image.0) && near(right, knob_image.1),
            "macro {value}: {left}/{right}, knob {:?}",
            knob_image
        );
        assert!(left < right, "macro {value} pans right");
    }
}

#[test]
fn modulation_sits_on_top_of_a_fader_lane() {
    let mut lane_track = track(TRACK, 0.4);
    lane_track.volume_lane = Some(AutomationLane::from_points([
        AutomationPoint::new(0.0, 0.25),
        AutomationPoint::new(64.0, 0.25),
    ]));
    let mut rig = Rig::new(&session(
        vec![lane_track],
        knob(1.0, vec![assign(TargetKind::Volume, 0.25)]),
    ));
    let (left, _) = rig.run(40);
    assert!(near(left, 0.25 * SIX_DB * DC), "{left}");
}

#[test]
fn a_follower_hears_another_track_and_a_new_plan_keeps_it() {
    // The source track is silent behind its fader; its pre-fader level is what counts.
    let desc = || {
        session(
            vec![track(TRACK, 1.0), track(SOURCE, 0.0)],
            ModulationDesc {
                sources: vec![SourceDesc {
                    id: 1,
                    kind: SourceKind::EnvelopeFollower {
                        track: 11,
                        attack_ms: 2000.0,
                        release_ms: 2000.0,
                        gain_db: 6.0,
                    },
                }],
                assignments: vec![assign(TargetKind::Volume, -1.0)],
                bases: Vec::new(),
                external: Default::default(),
            },
        )
    };
    let mut rig = Rig::new(&desc());
    // The follower starts at rest: the track plays at its fader.
    let (start, _) = rig.run(4);
    assert!(start > 0.45, "{start}");
    // The follower's value is published lock-free for the Modulation window.
    let shown = |rig: &Rig| {
        rig.monitor
            .as_ref()
            .and_then(|m| m.source_value(1))
            .unwrap()
    };
    assert!(shown(&rig) < 0.01, "{}", shown(&rig));
    // A little over three seconds: the level is most of the way up, the fader far down.
    let (ducked, _) = rig.run(600);
    assert!(ducked < 0.1, "{ducked}");
    // 6 dB on a 0.5 level is 1.0; three seconds of a 2 s attack is 1 - e^-1.6 of the way.
    let level = shown(&rig);
    assert!((level - (1.0 - (-1.6f32).exp())).abs() < 0.03, "{level}");

    // A plan compiled from the same session keeps the follower where it is.
    rig.send(&desc());
    let (kept, _) = rig.run(4);
    assert!(kept < ducked * 1.05 + 1.0e-3, "{kept} / {ducked}");
    // The new plan's monitor goes on from the value (it does not start again at rest).
    let after = shown(&rig);
    assert!(after >= level && after - level < 0.01, "{level} -> {after}");
}

/// Parameter index of the modulated insert parameter.
const PARAMETER: i32 = 3;
/// Its event id.
const PARAM: ParamId = ParamId(7);
/// Its base.
const BASE: f32 = 0.3;
const PARAM_TARGET: TargetDesc = TargetDesc {
    track: 10,
    kind: TargetKind::Parameter {
        slot: 0,
        parameter: PARAMETER,
    },
};

/// What the insert received for [`PARAM`].
#[derive(Clone, Default)]
struct Probe {
    /// The last value (f32 bits).
    last: Arc<AtomicU32>,
    /// Number of events.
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

/// A plug-in with a stepped parameter: it keeps [`PARAM`] in eight steps (what a host reading
/// it back would see) and plays the stepped value as its output level.
struct Stepped {
    probe: Probe,
    level: f32,
}

impl Processor for Stepped {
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
                self.probe.last.store(value.to_bits(), Ordering::Relaxed);
                self.probe.count.fetch_add(1, Ordering::Relaxed);
                self.level = (value * 8.0).round() / 8.0;
            }
        }
        for channel in ctx.main.channels_mut() {
            channel.fill(self.level);
        }
        ProcessStatus::Continue
    }
}

/// The modulated track with the stepped insert in slot 0, the macro (or `lfo`) on its
/// parameter with `depth`; `based`: the base entry is there.
fn param_session(
    probe: &Probe,
    source: SourceKind,
    depth: f32,
    based: bool,
    lane: Option<(f32, f32)>,
) -> SessionDesc {
    let mut modulated = track(TRACK, 1.0);
    let factory_probe = probe.clone();
    let mut insert = InsertDesc::new(
        InsertId(70),
        Arc::new(move || {
            Box::new(Stepped {
                probe: factory_probe.clone(),
                level: 0.0,
            })
        }),
        BusLayout::stereo_effect(),
    );
    if let Some((from, to)) = lane {
        insert.param_lanes.push(ParamLaneDesc {
            param: PARAM,
            lane: AutomationLane::from_points([
                AutomationPoint::new(0.0, from),
                AutomationPoint::new(64.0, to),
            ]),
        });
    }
    modulated.inserts.push(insert);
    let mut modulation = ModulationDesc {
        sources: vec![SourceDesc {
            id: 1,
            kind: source,
        }],
        assignments: vec![assign(PARAM_TARGET.kind, depth)],
        bases: Vec::new(),
        external: Default::default(),
    };
    if based {
        modulation.bases.push(ParameterBaseDesc {
            track: 10,
            slot: 0,
            parameter: PARAMETER,
            id: PARAM,
            value: BASE,
        });
    }
    session(vec![modulated], modulation)
}

fn macro_at(value: f32) -> SourceKind {
    SourceKind::Macro { value }
}

#[test]
fn a_stepped_parameter_under_modulation_keeps_its_base() {
    let probe = Probe::default();
    let lfo = SourceKind::Lfo {
        shape: LfoShape::Sine,
        sync: true,
        rate_hz: 1.0,
        cycle_beats: 1.0,
        phase: 0.0,
        unipolar: false,
    };
    let mut rig = Rig::new(&param_session(&probe, lfo, 0.25, true, None));
    // About five beats: the parameter swings around its base, which never moves.
    let mut low = f32::MAX;
    let mut high = f32::MIN;
    for _ in 0..500 {
        rig.run(1);
        let (value, base) = rig.shown().expect("shown");
        assert_eq!(base, BASE);
        assert_eq!(value, probe.last());
        low = low.min(value);
        high = high.max(value);
    }
    assert!(low < BASE - 0.2 && high > BASE + 0.2, "{low}..{high}");
    assert!(low >= BASE - 0.25 - 1.0e-6 && high <= BASE + 0.25 + 1.0e-6);

    // A constant source: one event, then nothing while the value stays.
    let probe = Probe::default();
    let mut rig = Rig::new(&param_session(&probe, macro_at(1.0), 0.25, true, None));
    rig.run(50);
    assert!(near(probe.last(), BASE + 0.25), "{}", probe.last());
    assert_eq!(probe.count(), 1);
    // A new plan moves the knob: the same base under the new modulation.
    rig.send(&param_session(&probe, macro_at(0.5), 0.25, true, None));
    rig.run(50);
    assert!(near(probe.last(), BASE + 0.125), "{}", probe.last());
    assert_eq!(rig.shown().map(|s| s.1), Some(BASE));
    assert_eq!(probe.count(), 2);

    // Without a base entry the target is not applied.
    let probe = Probe::default();
    let mut rig = Rig::new(&param_session(&probe, macro_at(1.0), 0.25, false, None));
    rig.run(10);
    assert_eq!(probe.count(), 0);
    assert_eq!(rig.shown(), None);
}

#[test]
fn a_user_move_rebases_the_parameter_once() {
    let probe = Probe::default();
    let mut rig = Rig::new(&param_session(&probe, macro_at(1.0), 0.1, true, None));
    rig.run(10);
    assert!(near(probe.last(), BASE + 0.1));
    let before = probe.count();

    // The user sets the parameter to exactly the modulated value: still a move.
    rig.move_parameter(BASE + 0.1);
    rig.run(1);
    assert!(near(probe.last(), BASE + 0.2), "{}", probe.last());
    assert_eq!(rig.shown().map(|s| s.1), Some(BASE + 0.1));
    rig.run(50);
    assert!(near(probe.last(), BASE + 0.2));
    assert_eq!(rig.shown().map(|s| s.1), Some(BASE + 0.1));
    assert_eq!(probe.count(), before + 1);

    // A parameter the track does not modulate is left alone.
    rig.handle
        .send(Command::SetParameterBase {
            track: TRACK,
            slot: 0,
            parameter: PARAMETER + 1,
            value: 0.9,
        })
        .unwrap();
    rig.run(5);
    assert!(near(probe.last(), BASE + 0.2));
    assert_eq!(probe.count(), before + 1);
}

#[test]
fn removing_the_modulation_writes_the_base_back() {
    let probe = Probe::default();
    let mut rig = Rig::new(&param_session(&probe, macro_at(1.0), 0.1, true, None));
    rig.run(20);
    assert!(near(probe.last(), BASE + 0.1));
    rig.move_parameter(0.6);
    rig.run(5);
    assert!(near(probe.last(), 0.7));

    // The assignment goes: the parameter gets the base the user left, once.
    let mut desc = param_session(&probe, macro_at(1.0), 0.1, false, None);
    desc.modulation.assignments.clear();
    rig.send(&desc);
    let before = probe.count();
    rig.run(10);
    assert!(near(probe.last(), 0.6), "{}", probe.last());
    assert_eq!(probe.count(), before + 1);
    assert_eq!(rig.shown(), None);
}

#[test]
fn a_parameter_lane_is_the_base_under_modulation() {
    let probe = Probe::default();
    // A ramp: without modulation the lane sends an event every 32 samples.
    let lane = Some((0.2, 0.6));
    let mut rig = Rig::new(&param_session(&probe, macro_at(1.0), 0.1, true, lane));
    rig.run(40);
    let (value, base) = rig.shown().expect("shown");
    // 39 blocks in: beat 0.416, the lane at 0.2026.
    assert!(near(base, 0.2026), "{base}");
    assert!(near(value, base + 0.1), "{value} / {base}");
    assert_eq!(probe.last(), value);
    // The lane sends nothing of its own: at most one event per cell of the 64-sample
    // modulation grid (four per 256-frame block), against one per 32 samples of the lane.
    assert!(probe.count() <= 40 * 4 + 1, "{}", probe.count());
}

/// The parameter value after each of `blocks` blocks of a random source on the insert.
fn random_run(smooth: bool, blocks: usize) -> Vec<f32> {
    let probe = Probe::default();
    let random = SourceKind::Random {
        sync: true,
        rate_hz: 1.0,
        cycle_beats: 1.0,
        smooth,
        unipolar: false,
    };
    let mut rig = Rig::new(&param_session(&probe, random, 0.25, true, None));
    (0..blocks)
        .map(|_| {
            rig.run(1);
            let (value, base) = rig.shown().expect("shown");
            assert_eq!(base, BASE);
            assert_eq!(value, probe.last());
            value
        })
        .collect()
}

#[test]
fn a_random_source_moves_an_insert_parameter_the_same_way_every_run() {
    // About five beats.
    let stepped = random_run(false, 500);
    for v in &stepped {
        assert!(
            (BASE - 0.25 - 1.0e-6..=BASE + 0.25 + 1.0e-6).contains(v),
            "{v}"
        );
    }
    // Stepped: one value per beat, so a handful of distinct values and few jumps.
    let jumps = stepped.windows(2).filter(|w| w[0] != w[1]).count();
    assert!((3..=7).contains(&jumps), "{jumps} jumps");
    // Seeded by position: a second run (an export) gives the same values.
    assert_eq!(random_run(false, 500), stepped);

    // Smooth: it glides, so every block moves a little and never jumps far.
    let smooth = random_run(true, 500);
    let moves = smooth.windows(2).filter(|w| w[0] != w[1]).count();
    assert!(moves > 400, "{moves} moves");
    let widest = smooth
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(widest < 0.05, "{widest}");
    assert_eq!(random_run(true, 500), smooth);
}
