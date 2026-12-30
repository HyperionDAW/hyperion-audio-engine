//! End-to-end tests: our own VST3 and CLAP fixture plugins as inserts of an engine session,
//! rendered offline by `hyperion-engine`.
//!
//! Checks that engine automation reaches the plugin on the engine's 32-frame grid, sample
//! accurately; that offline renders do not depend on the block size; and that the plugin sees
//! the offline process mode. No third-party plugin is ever loaded.
//!
//! The plugin instance is created on the test thread, which acts as the plugin main thread. Its
//! processor is lent to the engine (`InsertInstance`): the compiler prepares it, the render sink
//! pumps `controller.idle()` between blocks, and the end of the render puts the processor back in
//! the handle unreleased; the test takes it, releases it on this thread and can lend it again.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "test code: exact expected values and small sizes"
)]

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use hyperion_core::{AudioBuffer, ParamId, ProcessMode, Processor, TimeSignature};
use hyperion_engine::automation::{AutomationLane, AutomationPoint};
use hyperion_engine::clip::AudioClipParams;
use hyperion_engine::plan::{CompileError, PlanConfig};
use hyperion_engine::render::{RenderOptions, RenderProgress, render_offline};
use hyperion_engine::session::{
    AudioClipDesc, InsertDesc, InsertId, InsertInstance, MemoryClipSource, ParamLaneDesc,
    RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::{SessionCompiler, TempoMap};
use hyperion_plugin_host::{
    ClapFormat, HostEvent, InstantiateConfig, PluginController, PluginDescriptor, PluginFormat,
    PluginInstance, Vst3Format,
};

const RATE: f64 = 48_000.0;
/// Largest render block; plugins are prepared for it.
const MAX_BLOCK: u32 = 4096;
/// Render length: the automation ramp (2 beats at 120 bpm) plus a held stretch.
const FRAMES: i64 = 60_000;
/// The engine's parameter event grid (absolute timeline frames).
const GRID: i64 = 32;
const TRACK: TrackId = TrackId(1);
const INSERT: InsertId = InsertId(1);

/// Gain parameter of both gain fixtures.
const GAIN: ParamId = ParamId(0);
/// CLAP inspector: render mode context parameter (normalized `mode / 2^20`).
const CLAP_RENDER_MODE: ParamId = ParamId(1012);
/// Range of the CLAP inspector's context parameters.
const CLAP_CTX_SCALE: f64 = 1_048_576.0;
/// VST3 inspector: process mode output (plain `ProcessModes` value).
const VST3_PROCESS_MODE: ParamId = ParamId(1011);
/// `Steinberg::Vst::ProcessModes::kOffline`.
const VST3_OFFLINE: f64 = 2.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fixture {
    Vst3,
    Clap,
}

impl Fixture {
    fn module(self) -> &'static str {
        match self {
            Self::Vst3 => "hyperion_test_vst3",
            Self::Clap => "hyperion_test_clap",
        }
    }

    fn gain(self) -> &'static str {
        match self {
            Self::Vst3 => "HyperION Test Gain",
            Self::Clap => "HyperION Test CLAP Gain",
        }
    }

    fn inspector(self) -> &'static str {
        match self {
            Self::Vst3 => "HyperION Test Inspector",
            Self::Clap => "HyperION Test CLAP Inspector",
        }
    }

    fn format(self) -> Box<dyn PluginFormat> {
        match self {
            Self::Vst3 => Box::new(Vst3Format::new()),
            Self::Clap => Box::new(ClapFormat::new()),
        }
    }

    /// A fresh instance of the fixture plugin `name`.
    fn instantiate(self, name: &str) -> PluginInstance {
        let format = self.format();
        let list = format.scan(&fixture(self.module())).unwrap();
        let descriptor: PluginDescriptor = list
            .iter()
            .find(|d| d.name == name)
            .unwrap_or_else(|| panic!("{name} not in {list:?}"))
            .clone();
        format
            .instantiate(
                &descriptor,
                &InstantiateConfig {
                    sample_rate: RATE,
                    max_block_frames: MAX_BLOCK,
                    layout: None,
                    all_output_buses: false,
                },
            )
            .unwrap()
    }
}

/// The built fixture library.
fn fixture(name: &str) -> PathBuf {
    crate::rig::examples::library(name)
}

fn tempo() -> TempoMap {
    TempoMap::constant(RATE, 120.0, TimeSignature::COMMON)
}

/// Linear ramp of the normalized gain from 0 at beat 0 to 1 at beat 2 (48 000 frames).
fn ramp() -> AutomationLane {
    AutomationLane::from_points([
        AutomationPoint::new(0.0, 0.0),
        AutomationPoint::new(2.0, 1.0),
    ])
}

/// Lends the instance's processor to the engine (a stand-in stays in the instance).
fn lend(instance: &mut PluginInstance) -> InsertInstance {
    InsertInstance::new(std::mem::replace(
        &mut instance.processor,
        Box::new(Silence),
    ))
}

/// Takes the processor back after a render and releases it on this (the plugin main) thread.
fn take_back(instance: &mut PluginInstance, handle: &InsertInstance) {
    let mut processor = handle
        .take()
        .expect("the end of the render gave the processor back");
    processor.release();
    instance.processor = processor;
}

/// The insert running the lent processor.
fn insert(handle: &InsertInstance, controller: &dyn PluginController) -> InsertDesc {
    InsertDesc::with_instance(
        INSERT,
        handle.clone(),
        controller.descriptor().layout.clone(),
    )
}

fn plan_config() -> PlanConfig {
    PlanConfig {
        sample_rate: RATE,
        max_block_frames: MAX_BLOCK,
        mode: ProcessMode::Offline,
    }
}

/// master ← track(kind, `insert`, optional DC clip of 1.0). The clip runs past the render
/// range so that only its fade-in falls inside.
fn session(kind: TrackKind, insert: InsertDesc, with_clip: bool) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, kind, "Plugin");
    if with_clip {
        let mut dc = AudioBuffer::new(2, 2 * FRAMES as usize);
        for ch in 0..2 {
            dc.channel_mut(ch).fill(1.0);
        }
        let beats = tempo().samples_to_beats(2 * FRAMES);
        track.audio_clips.push(AudioClipDesc {
            params: AudioClipParams {
                start_beat: 0.0,
                length_beats: beats,
                ..AudioClipParams::default()
            },
            source: Arc::new(MemoryClipSource::new(Arc::new(dc), RATE)),
        });
    }
    track.inserts.push(insert);
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    desc
}

/// Compiles `desc` for offline rendering and renders `0..FRAMES` in `block` frame blocks,
/// pumping `controller.idle()` after every block. Returns the left channel.
fn render(desc: &SessionDesc, block: u32, controller: &mut dyn PluginController) -> Vec<f32> {
    let plan = SessionCompiler::new()
        .compile(desc, &tempo(), &plan_config())
        .expect("compile");
    let options = RenderOptions {
        start: 0,
        end: FRAMES,
        block_frames: block,
        ..RenderOptions::default()
    };
    let mut left = Vec::with_capacity(FRAMES as usize);
    render_offline(plan, &options, &RenderProgress::new(), |view| {
        left.extend_from_slice(view.channel(0));
        controller.idle();
        Ok::<(), ()>(())
    })
    .expect("render");
    controller.idle();
    left
}

/// Renders the DC clip through a fresh gain instance, with the ramp on its gain parameter or
/// without automation (the plugin's default gain of 1).
fn render_gain(fixture: Fixture, block: u32, automated: bool) -> (Vec<f32>, PluginInstance) {
    let mut instance = fixture.instantiate(fixture.gain());
    let out = render_gain_with(&mut instance, block, automated);
    (out, instance)
}

/// Lends `instance` to one render of the DC clip and takes it back.
fn render_gain_with(instance: &mut PluginInstance, block: u32, automated: bool) -> Vec<f32> {
    let handle = lend(instance);
    let mut slot = insert(&handle, instance.controller.as_ref());
    if automated {
        slot.param_lanes.push(ParamLaneDesc {
            param: GAIN,
            lane: ramp(),
        });
    }
    let desc = session(TrackKind::Audio, slot, true);
    let out = render(&desc, block, instance.controller.as_mut());
    take_back(instance, &handle);
    out
}

/// Stand-in left in the instance after its processor moved into the engine.
struct Silence;

impl Processor for Silence {
    fn prepare(
        &mut self,
        _info: &hyperion_core::PrepareInfo,
    ) -> Result<(), hyperion_core::ProcessorError> {
        Ok(())
    }

    fn process(
        &mut self,
        _ctx: &mut hyperion_core::ProcessContext<'_, '_>,
    ) -> hyperion_core::ProcessStatus {
        hyperion_core::ProcessStatus::Continue
    }
}

/// The gain the plugin must apply at timeline frame `frame`: the lane value at the last grid
/// position at or before it (the engine sends the value at frame 0, then on every grid position
/// where it changed).
fn expected_gain(lane: &AutomationLane, map: &TempoMap, frame: i64) -> f32 {
    let grid = frame - frame.rem_euclid(GRID);
    lane.value_at(map.samples_to_beats(grid)).unwrap()
}

fn automation_is_sample_accurate(fixture: Fixture) {
    let (reference, _) = render_gain(fixture, 512, false);
    assert!(
        reference.iter().any(|s| *s != 0.0),
        "{fixture:?}: the DC clip reaches the master"
    );
    let (out, instance) = render_gain(fixture, 512, true);
    let lane = ramp();
    let map = tempo();
    for (frame, (o, r)) in out.iter().zip(&reference).enumerate() {
        let gain = expected_gain(&lane, &map, frame as i64);
        let expected = r * gain;
        assert!(
            (o - expected).abs() <= 1e-6 * expected.abs().max(1e-3),
            "{fixture:?}: frame {frame}: got {o}, expected {expected} (gain {gain})"
        );
    }
    // The steps are on the grid: inside a grid cell the output moves only with the input (the
    // clip's fade-in).
    for (frame, pair) in out.windows(2).enumerate() {
        let next = frame as i64 + 1;
        if next % GRID != 0 && reference[frame] == reference[frame + 1] {
            assert_eq!(
                pair[0].to_bits(),
                pair[1].to_bits(),
                "{fixture:?}: the gain moved off the grid at frame {next}"
            );
        }
    }
    // The ramp ends at 1 and holds; the controller half follows the automation.
    assert_eq!(*out.last().unwrap(), *reference.last().unwrap());
    assert_eq!(instance.controller.param_value(GAIN), 1.0, "{fixture:?}");
}

/// One instance, lent to four renders in a row (released and prepared again in between).
fn offline_render_is_block_size_independent(fixture: Fixture) {
    let mut instance = fixture.instantiate(fixture.gain());
    let first = render_gain_with(&mut instance, 64, true);
    for block in [300, 512, 4096] {
        let other = render_gain_with(&mut instance, block, true);
        assert_eq!(first.len(), other.len());
        let differ = first
            .iter()
            .zip(&other)
            .position(|(a, b)| a.to_bits() != b.to_bits());
        assert_eq!(
            differ, None,
            "{fixture:?}: block {block} differs from block 64"
        );
    }
}

/// Renders an instrument track with the inspector and returns what its controller reported for
/// the mode parameter `id` during the render.
fn reported_mode(fixture: Fixture, id: ParamId) -> Vec<f64> {
    let mut instance = fixture.instantiate(fixture.inspector());
    let events: Rc<RefCell<Vec<HostEvent>>> = Rc::default();
    let sink = Rc::clone(&events);
    instance
        .controller
        .set_host_event_handler(Box::new(move |e| sink.borrow_mut().push(e)));
    let handle = lend(&mut instance);
    let desc = session(
        TrackKind::Instrument,
        insert(&handle, instance.controller.as_ref()),
        false,
    );
    let _ = render(&desc, 512, instance.controller.as_mut());
    take_back(&mut instance, &handle);
    let events = events.borrow();
    events
        .iter()
        .filter_map(|e| match e {
            HostEvent::ParamChanged(p, value) if *p == id => Some(*value),
            _ => None,
        })
        .collect()
}

#[test]
fn vst3_automation_is_sample_accurate_on_the_engine_grid() {
    automation_is_sample_accurate(Fixture::Vst3);
}

#[test]
fn clap_automation_is_sample_accurate_on_the_engine_grid() {
    automation_is_sample_accurate(Fixture::Clap);
}

#[test]
fn vst3_offline_render_is_block_size_independent() {
    offline_render_is_block_size_independent(Fixture::Vst3);
}

#[test]
fn clap_offline_render_is_block_size_independent() {
    offline_render_is_block_size_independent(Fixture::Clap);
}

#[test]
fn vst3_plugin_sees_the_offline_process_mode() {
    let modes = reported_mode(Fixture::Vst3, VST3_PROCESS_MODE);
    assert!(!modes.is_empty(), "the inspector reported its process mode");
    assert!(modes.iter().all(|m| *m == VST3_OFFLINE), "{modes:?}");
}

#[test]
fn clap_plugin_sees_the_offline_render_mode() {
    let modes = reported_mode(Fixture::Clap, CLAP_RENDER_MODE);
    assert!(!modes.is_empty(), "the inspector reported its render mode");
    // `CLAP_RENDER_OFFLINE` (1), normalized by the context range.
    assert!(
        modes.iter().all(|m| *m == 1.0 / CLAP_CTX_SCALE),
        "{modes:?}"
    );
}

/// The handle's round trip: the compiler takes the processor out, a plan that is dropped without
/// rendering gives it back, and compiling while it is out is an error.
fn lent_instance_round_trip(fixture: Fixture) {
    let mut instance = fixture.instantiate(fixture.gain());
    let handle = lend(&mut instance);
    let desc = session(
        TrackKind::Audio,
        insert(&handle, instance.controller.as_ref()),
        true,
    );
    let compiler = SessionCompiler::new();
    let plan = compiler.compile(&desc, &tempo(), &plan_config()).unwrap();
    assert!(
        !handle.is_home(),
        "{fixture:?}: the plan holds the processor"
    );
    let second = compiler.compile(&desc, &tempo(), &plan_config());
    assert!(
        matches!(second, Err(CompileError::InstanceMissing(INSERT))),
        "{fixture:?}: {:?}",
        second.err()
    );
    drop(plan);
    assert!(
        handle.is_home(),
        "{fixture:?}: dropping the plan gave it back"
    );
    take_back(&mut instance, &handle);
    // Back in the instance, released: it renders again and the controller still works.
    let out = render_gain_with(&mut instance, 512, false);
    assert!(out.iter().any(|s| *s != 0.0), "{fixture:?}");
    assert!(!instance.controller.is_crashed());
    instance.controller.save_state().unwrap();
}

#[test]
fn vst3_lent_instance_round_trip() {
    lent_instance_round_trip(Fixture::Vst3);
}

#[test]
fn clap_lent_instance_round_trip() {
    lent_instance_round_trip(Fixture::Clap);
}

/// A DC clip of `level` on both channels, running past the render range.
fn dc_clip(level: f32) -> AudioClipDesc {
    let mut dc = AudioBuffer::new(2, 2 * FRAMES as usize);
    for ch in 0..2 {
        dc.channel_mut(ch).fill(level);
    }
    AudioClipDesc {
        params: AudioClipParams {
            start_beat: 0.0,
            length_beats: tempo().samples_to_beats(2 * FRAMES),
            ..AudioClipParams::default()
        },
        source: Arc::new(MemoryClipSource::new(Arc::new(dc), RATE)),
    }
}

/// The sidechain fixture (`main + sidechain`) as an insert keyed by another track through a
/// sidechain route: the key reaches the plugin's auxiliary input inside the engine.
fn sidechain_key_reaches_the_insert(sidechain_route: bool) -> f32 {
    use hyperion_engine::session::RouteKind;
    const KEY: TrackId = TrackId(2);
    let mut instance = Fixture::Vst3.instantiate("HyperION Test Sidechain");
    assert_eq!(
        instance.controller.descriptor().layout.aux_inputs().len(),
        1
    );
    let handle = lend(&mut instance);
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, TrackKind::Audio, "Plugin");
    track.audio_clips.push(dc_clip(1.0));
    track
        .inserts
        .push(insert(&handle, instance.controller.as_ref()));
    let mut key = TrackDesc::new(KEY, TrackKind::Audio, "Key");
    key.audio_clips.push(dc_clip(0.5));
    desc.tracks.push(track);
    desc.tracks.push(key);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    if sidechain_route {
        desc.routes.push(RouteDesc {
            kind: RouteKind::Sidechain,
            ..RouteDesc::audio(KEY, TRACK)
        });
    }
    let out = render(&desc, 512, instance.controller.as_mut());
    take_back(&mut instance, &handle);
    *out.last().unwrap()
}

#[test]
fn vst3_sidechain_key_reaches_the_insert() {
    let keyed = sidechain_key_reaches_the_insert(true);
    let plain = sidechain_key_reaches_the_insert(false);
    assert!((plain - 1.0).abs() < 1e-6, "no key: main only ({plain})");
    assert!((keyed - 1.5).abs() < 1e-6, "main + key ({keyed})");
}
