//! Console stages through the running engine (`hyperion_engine::console`): a track's trim and
//! polarity reach the master, a live change moves them without a new plan, a track without a
//! console refuses the change, a new plan keeps the stage's running state, and the EQ and
//! dynamics behind the chain move live and publish their gain reduction, and a console that
//! first appears on a playing track ramps in without a step. Every block runs under the
//! real-time guard.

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
use hyperion_engine::console::{ConsoleDesc, ConsoleParam};
use hyperion_engine::plan::{MeterBank, PlanConfig, TrackChange};
use hyperion_engine::protocol::Command;
use hyperion_engine::session::{
    ClipSource, MemoryClipSource, RouteDesc, RouteKind, SendPoint, SessionDesc, TrackDesc, TrackId,
    TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, EngineHandle, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;
use support::{SR, clip, tempo};

const BLOCK: u32 = 256;
const TRACK: TrackId = TrackId(10);
const DC: f32 = 0.5;

fn dc_source() -> Arc<dyn ClipSource> {
    let mut buffer = AudioBuffer::new(2, 20 * 24_000);
    buffer.view_mut().fill(DC);
    Arc::new(MemoryClipSource::new(Arc::new(buffer), SR))
}

fn session(console: Option<ConsoleDesc>) -> SessionDesc {
    let mut track = TrackDesc::new(TRACK, TrackKind::Audio, "Clip");
    track.audio_clips.push(clip(0.0, 64.0, dc_source()));
    track.console = console;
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
    meters: Option<Arc<MeterBank>>,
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
        self.handle
            .send_session(&mut self.compiler, plan)
            .expect("send");
    }

    fn change(&mut self, param: ConsoleParam, value: f32) {
        self.handle
            .send(Command::SetTrack {
                track: TRACK,
                change: TrackChange::Console { param, value },
            })
            .expect("command");
    }

    /// Runs `blocks` blocks; returns the largest jump between neighbouring left samples,
    /// counted from the last sample of the block before (so a step at a plan swap shows), and
    /// the last left sample.
    fn largest_step(&mut self, blocks: usize) -> (f32, f32) {
        let mut previous = self.out.channel(0)[BLOCK as usize - 1];
        let mut largest = 0.0f32;
        for _ in 0..blocks {
            self.run(1);
            for &s in &self.out.channel(0)[..BLOCK as usize] {
                largest = largest.max((s - previous).abs());
                previous = s;
            }
        }
        (largest, previous)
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

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-4
}

#[test]
fn trim_and_polarity_reach_the_master_and_move_live() {
    let mut desc = ConsoleDesc {
        trim_db: -6.0,
        ..ConsoleDesc::default()
    };
    desc.input.on = true;
    let mut rig = Rig::new(&session(Some(desc)));
    let unity = rig.run(8)[0] / 10f32.powf(-6.0 / 20.0);
    // Centre pan at unity fader: the master gets the clip times the pan law's gain.
    assert!(unity > 0.2 && unity <= DC, "{unity}");

    // Live: trim to 0 dB and the left channel inverted, without a new plan.
    rig.change(ConsoleParam::TrimDb, 0.0);
    rig.change(ConsoleParam::Phase, 1.0);
    let [left, right] = rig.run(4);
    assert!(close(left, -unity), "{left} {unity}");
    assert!(close(right, unity), "{right} {unity}");

    // A new plan with the same console keeps going where the stage was.
    let mut same = desc;
    same.trim_db = 0.0;
    same.input.phase = hyperion_engine::console::ConsolePhase::Left;
    rig.send(&session(Some(same)));
    let [left, right] = rig.run(4);
    assert!(close(left, -unity) && close(right, unity), "{left} {right}");
}

#[test]
fn a_track_without_a_console_is_left_alone() {
    let mut rig = Rig::new(&session(None));
    let before = rig.run(8);
    rig.change(ConsoleParam::TrimDb, -24.0);
    let after = rig.run(4);
    assert_eq!(before, after);
}

#[test]
fn every_input_stage_move_runs_without_allocating() {
    let mut desc = ConsoleDesc::default();
    desc.input.on = true;
    let mut rig = Rig::new(&session(Some(desc)));
    rig.run(2);
    for n in 0..24u8 {
        let v = f32::from(n);
        rig.change(ConsoleParam::HpfOn, f32::from(n % 2));
        rig.change(ConsoleParam::HpfHz, 40.0 + v * 20.0);
        rig.change(ConsoleParam::LpfOn, 1.0);
        rig.change(ConsoleParam::LpfSlope, if n % 3 == 0 { 24.0 } else { 12.0 });
        rig.change(ConsoleParam::Drive, v / 24.0);
        rig.change(ConsoleParam::Phase, f32::from(n % 4));
        rig.change(ConsoleParam::TrimDb, -v);
        let [left, right] = rig.run(1);
        assert!(left.is_finite() && right.is_finite());
    }
}

#[test]
fn eq_and_dynamics_move_live_and_publish_their_reduction() {
    // DC at 0.5 (about -6 dBFS before the pan law) into a compressor at -30 dB, ratio 4.
    let mut desc = ConsoleDesc::default();
    desc.dynamics.comp.on = true;
    desc.dynamics.comp.threshold_db = -30.0;
    desc.dynamics.comp.knee_db = 0.0;
    desc.dynamics.comp.attack_ms = 0.1;
    let mut rig = Rig::new(&session(Some(desc)));
    let level = rig.run(40)[0];
    let meters = rig.meters.clone().unwrap();
    let (gate, comp) = meters.take_console_reduction(TRACK).unwrap();
    assert_eq!(gate, 0.0);
    // 0.5 is -6.02 dB, 24 dB over: 18 dB of reduction.
    assert!((comp - 18.06).abs() < 0.2, "{comp}");
    // The take resets the hold.
    rig.change(ConsoleParam::CompOn, 0.0);
    rig.run(4);
    meters.take_console_reduction(TRACK).unwrap();
    let open = rig.run(1)[0];
    assert_eq!(meters.take_console_reduction(TRACK), Some((0.0, 0.0)));
    assert!(
        (open / level - 10f32.powf(18.06 / 20.0)).abs() < 0.1,
        "{open} {level}"
    );
    // A track that is not in the plan has no reading.
    assert_eq!(meters.take_console_reduction(TrackId(99)), None);
}

#[test]
fn the_console_input_meter_reads_after_trim_and_holds_until_taken() {
    let mut desc = ConsoleDesc {
        trim_db: -6.0,
        ..ConsoleDesc::default()
    };
    desc.input.on = true;
    desc.input.phase = hyperion_engine::console::ConsolePhase::Left;
    let mut rig = Rig::new(&session(Some(desc)));
    rig.run(8);
    let meters = rig.meters.clone().unwrap();
    // Past the clip's start fade, a steady block: DC 0.5 after -6 dB of trim, polarity
    // ignored, the same on both meters; the RMS of DC is its level.
    meters.console_input(TRACK).unwrap();
    rig.run(4);
    let expected = DC * 10f32.powf(-6.0 / 20.0);
    let (peak, rms) = meters.console_input(TRACK).unwrap();
    for v in peak.into_iter().chain(rms) {
        assert!((v - expected).abs() < 1e-4, "{peak:?} {rms:?} {expected}");
    }
    // The take resets the hold; the reading follows a live trim move.
    assert_eq!(meters.console_input(TRACK), Some(([0.0; 2], [0.0; 2])));
    rig.change(ConsoleParam::TrimDb, 0.0);
    rig.run(1);
    meters.console_input(TRACK).unwrap();
    rig.run(2);
    let (peak, _) = meters.console_input(TRACK).unwrap();
    assert!((peak[0] - DC).abs() < 1e-4, "{peak:?}");
    // A track that is not in the plan has no reading.
    assert_eq!(meters.console_input(TrackId(99)), None);
}

#[test]
fn a_track_without_a_console_reads_its_input_where_the_console_would() {
    let mut rig = Rig::new(&session(None));
    rig.run(8);
    let meters = rig.meters.clone().unwrap();
    // Past the clip's start fade: the DC level, untouched, on both meters.
    meters.console_input(TRACK).unwrap();
    rig.run(4);
    let (peak, rms) = meters.console_input(TRACK).unwrap();
    for v in peak.into_iter().chain(rms) {
        assert!((v - DC).abs() < 1e-4, "{peak:?} {rms:?}");
    }
    // The master is a bus: no input reading.
    assert_eq!(meters.console_input(TrackId(0)), Some(([0.0; 2], [0.0; 2])));
}

#[test]
fn every_eq_and_dynamics_move_runs_without_allocating() {
    let mut desc = ConsoleDesc::default();
    desc.eq.on = true;
    let mut rig = Rig::new(&session(Some(desc)));
    rig.run(2);
    for n in 0..32u8 {
        let v = f32::from(n);
        let band = n % 4;
        rig.change(ConsoleParam::EqOn, f32::from(u8::from(n % 7 != 3)));
        rig.change(ConsoleParam::BandOn(band), f32::from(n % 2));
        rig.change(ConsoleParam::BandKind(band), f32::from(n % 3));
        rig.change(ConsoleParam::BandHz(band), 50.0 + v * 300.0);
        rig.change(ConsoleParam::BandGainDb(band), v - 16.0);
        rig.change(ConsoleParam::BandQ(band), 0.3 + v / 8.0);
        rig.change(ConsoleParam::GateOn, f32::from(u8::from(n % 5 < 3)));
        rig.change(ConsoleParam::GateThresholdDb, -v * 2.0);
        rig.change(ConsoleParam::GateRangeDb, -v);
        rig.change(ConsoleParam::GateAttackMs, 0.1 + v);
        rig.change(ConsoleParam::GateReleaseMs, 5.0 + v * 10.0);
        rig.change(ConsoleParam::CompOn, f32::from(u8::from(n % 4 != 0)));
        rig.change(ConsoleParam::CompThresholdDb, -v);
        rig.change(ConsoleParam::CompRatio, 1.0 + v / 2.0);
        rig.change(ConsoleParam::CompAttackMs, 0.05 + v);
        rig.change(ConsoleParam::CompReleaseMs, 10.0 + v * 20.0);
        rig.change(ConsoleParam::CompKneeDb, v / 2.0);
        rig.change(ConsoleParam::CompMakeupDb, v / 4.0);
        rig.change(ConsoleParam::Order, f32::from(n % 2));
        rig.change(ConsoleParam::TrimDb, -v / 2.0);
        let [left, right] = rig.run(1);
        assert!(left.is_finite() && right.is_finite());
        if n % 8 == 7 {
            // A new plan in the middle of it all keeps running without allocating.
            let mut next = desc;
            next.dynamics.comp.on = n % 16 == 7;
            next.order = hyperion_engine::console::ConsoleOrder::DynThenEq;
            rig.send(&session(Some(next)));
        }
    }
}

fn with_chain_input_gain(console: Option<ConsoleDesc>, gain: f32) -> SessionDesc {
    let mut desc = session(console);
    let track = desc.tracks.iter_mut().find(|t| t.id == TRACK).unwrap();
    track.chain_levels.input_gain = gain;
    desc
}

#[test]
fn a_first_console_block_that_takes_over_the_chain_input_gain_keeps_the_level() {
    // A 1.x audio track with chainInputGain 1.5; the first console block carries it as a
    // +3.52 dB trim and the chain gain drops to 1.0 (the adapter's mapping). Same level, no
    // step. (1.5 keeps the DC under full scale, where the output's safety stage would act.)
    let mut rig = Rig::new(&with_chain_input_gain(None, 1.5));
    rig.run(40);
    let (settled, before) = rig.largest_step(4);
    assert!(settled < 1e-6, "{settled}");
    let console = ConsoleDesc {
        trim_db: 20.0 * 1.5f32.log10(),
        ..ConsoleDesc::default()
    };
    rig.send(&with_chain_input_gain(Some(console), 1.0));
    let (step, after) = rig.largest_step(12);
    assert!(before < 0.99, "{before}");
    assert!(step < 1e-4, "{step}");
    assert!((after - before).abs() < 1e-4, "{before} {after}");
}

#[test]
fn a_first_console_block_with_a_new_trim_ramps_in() {
    // No chain gain to take over: the trim moves the level, over the start ramp rather than
    // at the plan swap (a one-block snap would jump by about the whole DC level).
    let mut rig = Rig::new(&session(None));
    rig.run(40);
    let (settled, before) = rig.largest_step(4);
    assert!(settled < 1e-6, "{settled}");
    let console = ConsoleDesc {
        trim_db: 6.0,
        ..ConsoleDesc::default()
    };
    rig.send(&session(Some(console)));
    let (step, after) = rig.largest_step(12);
    let target = before * 10f32.powf(6.0 / 20.0);
    // 20 ms at 48 kHz is 960 samples: each one moves by under a 900th of the change.
    assert!(step < (target - before) / 900.0, "{step}");
    assert!((after - target).abs() < 1e-4, "{after} {target}");
}

#[test]
fn a_keyed_compressor_hears_the_sidechain_route_into_its_track() {
    // The track plays DC 0.5; a second track (not routed to the master) plays the same DC
    // into the first one's sidechain through a post-fader route, so the key has the level
    // the track has at the master. Keyed at -30 dB, ratio 4, the track drops by three
    // quarters of the key's excess. Without the route the key is silence and nothing moves.
    const KEY: TrackId = TrackId(11);
    let mut comp = ConsoleDesc::default();
    comp.dynamics.comp.on = true;
    comp.dynamics.comp.keyed = true;
    comp.dynamics.comp.threshold_db = -30.0;
    comp.dynamics.comp.knee_db = 0.0;
    comp.dynamics.comp.attack_ms = 0.1;
    let with_key = |routed: bool| {
        let mut desc = session(Some(comp));
        let mut key = TrackDesc::new(KEY, TrackKind::Audio, "Key");
        key.audio_clips.push(clip(0.0, 64.0, dc_source()));
        desc.tracks.push(key);
        if routed {
            desc.routes.push(RouteDesc {
                kind: RouteKind::Sidechain,
                ..RouteDesc::audio(KEY, TRACK)
            });
        }
        desc
    };
    let mut rig = Rig::new(&with_key(false));
    let open = rig.run(40)[0];
    assert!(open > 0.2, "{open}");
    assert_eq!(
        rig.meters.clone().unwrap().take_console_reduction(TRACK),
        Some((0.0, 0.0))
    );

    let mut rig = Rig::new(&with_key(true));
    let keyed = rig.run(40)[0];
    let drop = 20.0 * (open / keyed).log10();
    let expected = (20.0 * open.log10() + 30.0) * 0.75;
    assert!((drop - expected).abs() < 0.3, "{drop} {expected}");
}

#[test]
fn a_key_route_keeps_keying_while_its_source_is_muted_soloed_out_or_pulled_down() {
    // As above, but the key track is also routed to the master. Taken at the key point, the
    // key survives the key track's mute, a solo elsewhere and a fader at zero, and the muted
    // key track is still not heard. A post-fader key goes silent with the mute (legacy).
    const KEY: TrackId = TrackId(11);
    let mut comp = ConsoleDesc::default();
    comp.dynamics.comp.on = true;
    comp.dynamics.comp.keyed = true;
    comp.dynamics.comp.threshold_db = -30.0;
    comp.dynamics.comp.knee_db = 0.0;
    comp.dynamics.comp.attack_ms = 0.1;
    let build = |point: SendPoint, edit: &dyn Fn(&mut SessionDesc)| {
        let mut desc = session(Some(comp));
        let mut key = TrackDesc::new(KEY, TrackKind::Audio, "Key");
        key.audio_clips.push(clip(0.0, 64.0, dc_source()));
        desc.tracks.push(key);
        desc.routes.push(RouteDesc {
            kind: RouteKind::Sidechain,
            point,
            ..RouteDesc::audio(KEY, TRACK)
        });
        desc.routes.push(RouteDesc::audio(KEY, TrackId(0)));
        edit(&mut desc);
        Rig::new(&desc).run(40)[0]
    };
    let mute = |desc: &mut SessionDesc| {
        if let Some(t) = desc.tracks.iter_mut().find(|t| t.id == KEY) {
            t.mute = true;
        }
    };
    let solo_other = |desc: &mut SessionDesc| {
        if let Some(t) = desc.tracks.iter_mut().find(|t| t.id == TRACK) {
            t.solo = true;
        }
    };
    let pulled_down = |desc: &mut SessionDesc| {
        if let Some(t) = desc.tracks.iter_mut().find(|t| t.id == KEY) {
            t.volume = 0.0;
        }
    };
    // The keyed track alone at the master: muting the key track leaves just that.
    let keyed_alone = build(SendPoint::Key, &mute);
    let open = build(SendPoint::Post, &mute);
    assert!(open > 0.2, "{open}");
    let drop = 20.0 * (open / keyed_alone).log10();
    let expected = (20.0 * open.log10() + 30.0) * 0.75;
    assert!((drop - expected).abs() < 0.3, "{drop} {expected}");
    // Soloing the keyed track mutes the key track; pulling its fader down silences it.
    for edit in [&solo_other as &dyn Fn(&mut SessionDesc), &pulled_down] {
        let out = build(SendPoint::Key, edit);
        assert!((out - keyed_alone).abs() < 1e-3, "{out} {keyed_alone}");
    }
}
