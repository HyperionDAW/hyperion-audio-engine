//! Live playback against export for hosted plug-ins: every effect must come out in the export.
//!
//! Each case builds one engine session with our own fixture plug-ins, plays it through a live
//! [`Engine`] (real-time plan, `run_device_block` per device period), then exports it the way the
//! application does: the transport stops, the live engine gets a
//! silent plan, the plan that ran comes back with the lent processors, and the same instances
//! are compiled again in [`ProcessMode::Offline`] and rendered with [`render_offline`]. After the
//! export the session goes live again.
//!
//! Proven for VST3 and CLAP, in process and (feature `sandbox`) in the sandbox:
//! - the effect changes the sound, behind a built-in instrument, behind a hosted
//!   instrument (the Multi Out fixture) and on an audio track;
//! - the export equals the live output (shifted by the plan latency the live host reports);
//! - a parameter changed on the plug-in's controller right before the export (no live block in
//!   between, as an edit in the plug-in's own window) is in the export, and so is a state
//!   loaded right before it;
//! - the plug-in is told the process mode: real time live, offline in the export, real time
//!   again afterwards;
//! - plug-in latency is compensated in the export, also a latency the plug-in changes right
//!   before it (CLAP Gain's latency is applied on the next activation, the export's prepare);
//! - a hosted instrument keeps being processed after its last note to the end of the export
//!   range (the tail range).
//!
//! Not covered here: third-party plug-ins (see the `plugin_sweep --live-export` developer mode)
//! and an audible plug-in tail (no fixture rings after its input stops).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::too_many_lines,
    reason = "test code: exact expected values and small sizes"
)]

hyperion_testkit::install_rt_guard!();

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::EventBody;
use hyperion_core::{AudioBuffer, AudioView, BusLayout, ParamId, ProcessMode, TimeSignature};
use hyperion_engine::clip::AudioClipParams;
use hyperion_engine::midi_clip::{MidiClipDesc, MidiNoteDesc};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::protocol::{Command, Garbage};
use hyperion_engine::render::{RenderOptions, RenderProgress, render_offline};
use hyperion_engine::session::{
    AudioClipDesc, InsertDesc, InsertId, InsertInstance, MemoryClipSource, RouteDesc, SessionDesc,
    TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{
    Engine, EngineConfig, EngineHandle, LiveMidiEvent, SessionCompiler, SessionPlan, TempoMap,
};
use hyperion_plugin_host::{
    ClapFormat, HostEvent, InstantiateConfig, PluginController, PluginDescriptor, PluginFormat,
    PluginInstance, Vst3Format,
};

#[path = "common/examples.rs"]
#[allow(dead_code, reason = "shared helpers; each test crate uses a subset")]
mod examples;

const RATE: f64 = 48_000.0;
/// Device period of the live engine and largest export block.
const BLOCK: u32 = 512;
/// Compared range: one second.
const FRAMES: usize = 48_000;
const TRACK: TrackId = TrackId(1);
const SOURCE: InsertId = InsertId(1);
const EFFECT: InsertId = InsertId(2);
/// Gain parameter of both gain fixtures (linear, `0..=1`, default 1).
const GAIN: ParamId = ParamId(0);
/// CLAP Gain: latency in frames (`0..=8192`, normalized by 8192), applied on activation.
const CLAP_LATENCY: ParamId = ParamId(3);
const CLAP_MAX_LATENCY: f64 = 8192.0;
/// VST3 Latency fixture: its default latency.
const VST3_LATENCY: usize = 64;
/// VST3 Inspector: `ProcessData::processMode` (plain `ProcessModes`).
const VST3_PROCESS_MODE: ParamId = ParamId(1011);
/// VST3 Inspector: `projectTimeSamples` of each block.
const VST3_SAMPLES: ParamId = ParamId(1008);
/// CLAP Inspector: render mode (normalized `mode / 2^20`).
const CLAP_RENDER_MODE: ParamId = ParamId(1012);
const CLAP_CTX_SCALE: f64 = 1_048_576.0;
/// The gain set right before the export.
const EXPORT_GAIN: f64 = 0.25;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    Vst3,
    Clap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Host {
    InProcess,
    #[cfg(all(windows, feature = "sandbox"))]
    Sandbox,
}

impl Format {
    fn module(self) -> &'static str {
        match self {
            Self::Vst3 => "hyperion_test_vst3",
            Self::Clap => "hyperion_test_clap",
        }
    }

    fn name(self, plugin: &str) -> String {
        match self {
            Self::Vst3 => format!("HyperION Test {plugin}"),
            Self::Clap => format!("HyperION Test CLAP {plugin}"),
        }
    }

    fn format(self) -> Box<dyn PluginFormat> {
        match self {
            Self::Vst3 => Box::new(Vst3Format::new()),
            Self::Clap => Box::new(ClapFormat::new()),
        }
    }

    /// A fresh instance of the fixture plug-in `plugin` (e.g. "Gain"), hosted as `host` says.
    fn instantiate(self, plugin: &str, host: Host) -> PluginInstance {
        let name = self.name(plugin);
        let module = examples::library(self.module());
        let list = self.format().scan(&module).unwrap();
        let descriptor: PluginDescriptor = list
            .iter()
            .find(|d| d.name == name)
            .unwrap_or_else(|| panic!("{name} not in {list:?}"))
            .clone();
        let config = InstantiateConfig::new(RATE, BLOCK);
        match host {
            Host::InProcess => self.format().instantiate(&descriptor, &config).unwrap(),
            #[cfg(all(windows, feature = "sandbox"))]
            Host::Sandbox => {
                use hyperion_plugin_host::sandbox::{SandboxConfig, SandboxedFormat};
                let mut sandbox = SandboxConfig::new(examples::executable("sandbox_worker"));
                // Unpaced live blocks without a host clock: only the node's own budget bounds
                // the wait; give it room so that a loaded machine does not turn a slow answer
                // into a miss (misses are the deadline tests' subject, not this file's).
                sandbox.deadline_fraction = 50.0;
                let kind = match self {
                    Self::Vst3 => hyperion_plugin_host::PluginFormatKind::Vst3,
                    Self::Clap => hyperion_plugin_host::PluginFormatKind::Clap,
                };
                SandboxedFormat::new(kind, sandbox)
                    .instantiate(&descriptor, &config)
                    .unwrap()
            }
        }
    }
}

fn tempo() -> TempoMap {
    TempoMap::constant(RATE, 120.0, TimeSignature::COMMON)
}

/// Lends the instance's processor to the session (a stand-in stays in the instance).
fn lend(instance: &mut PluginInstance) -> InsertInstance {
    InsertInstance::new(std::mem::replace(
        &mut instance.processor,
        Box::new(Silence),
    ))
}

/// Stand-in left in an instance whose processor is in the session.
struct Silence;

impl hyperion_core::Processor for Silence {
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

/// The built-in instrument of these tests: a sine per key from its note-on to its note-off.
#[derive(Default)]
struct SineSynth {
    rate: f64,
    /// Sounding keys with their frames since the note-on.
    held: Vec<Option<u32>>,
}

impl hyperion_core::Processor for SineSynth {
    fn prepare(
        &mut self,
        info: &hyperion_core::PrepareInfo,
    ) -> Result<(), hyperion_core::ProcessorError> {
        self.rate = info.sample_rate;
        self.held = vec![None; 128];
        Ok(())
    }

    fn process(
        &mut self,
        ctx: &mut hyperion_core::ProcessContext<'_, '_>,
    ) -> hyperion_core::ProcessStatus {
        let mut events = ctx.events_in.iter().peekable();
        for frame in 0..ctx.frames {
            while let Some(event) = events.next_if(|e| e.frame <= frame) {
                match event.body {
                    EventBody::NoteOn { key, .. } => self.held[usize::from(key)] = Some(0),
                    EventBody::NoteOff { key, .. } => self.held[usize::from(key)] = None,
                    _ => {}
                }
            }
            let mut sum = 0.0;
            for (key, age) in self.held.iter_mut().enumerate() {
                if let Some(age) = age {
                    let hz = 440.0 * ((key as f64 - 69.0) / 12.0).exp2();
                    sum += (std::f64::consts::TAU * hz * f64::from(*age) / self.rate).sin();
                    *age += 1;
                }
            }
            for channel in 0..2 {
                ctx.main.channel_mut(channel)[frame as usize] = (0.5 * sum) as f32;
            }
        }
        hyperion_core::ProcessStatus::Continue
    }
}

/// What plays into the effect.
#[derive(Clone, Copy, Debug)]
enum Source {
    /// An audio track with a 220 Hz sine clip of 0.5.
    AudioClip,
    /// An instrument track with [`SineSynth`] playing one held note.
    BuiltInInstrument,
    /// An instrument track with the hosted Multi Out fixture (a constant 0.5 on its main
    /// output), same format and host as the effect.
    HostedInstrument,
}

/// The sine clip of [`Source::AudioClip`], longer than every render.
fn sine_clip() -> AudioClipDesc {
    let frames = 4 * FRAMES;
    let mut buffer = AudioBuffer::new(2, frames);
    for ch in 0..2 {
        for (i, s) in buffer.channel_mut(ch).iter_mut().enumerate() {
            *s = 0.5 * (2.0 * std::f32::consts::PI * 220.0 * i as f32 / RATE as f32).sin();
        }
    }
    AudioClipDesc {
        params: AudioClipParams {
            start_beat: 0.0,
            length_beats: tempo().samples_to_beats(frames as i64),
            ..AudioClipParams::default()
        },
        source: Arc::new(MemoryClipSource::new(Arc::new(buffer), RATE)),
    }
}

/// One held note from beat 0 for `beats` beats.
fn note_clip(beats: f64) -> MidiClipDesc {
    MidiClipDesc {
        id: 1,
        start_beats: 0.0,
        length_beats: 8.0,
        notes: vec![MidiNoteDesc {
            start_beats: 0.0,
            length_beats: beats,
            key: 57,
            velocity: 100,
            ..MidiNoteDesc::default()
        }],
        ..MidiClipDesc::default()
    }
}

/// The session: master ← track(source, inserts). Handles stay valid across compiles.
#[derive(Clone)]
struct Session {
    desc: SessionDesc,
}

impl Session {
    fn new(kind: TrackKind, inserts: Vec<InsertDesc>, clip: Option<AudioClipDesc>) -> Self {
        let mut desc = SessionDesc::with_master();
        let mut track = TrackDesc::new(TRACK, kind, "Track");
        if let Some(clip) = clip {
            track.audio_clips.push(clip);
        }
        if kind == TrackKind::Instrument {
            track.midi_clips.push(note_clip(8.0));
        }
        track.inserts = inserts;
        desc.tracks.push(track);
        desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
        Self { desc }
    }
}

/// The live engine of one case.
struct Live {
    engine: Engine,
    control: EngineHandle,
    compiler: SessionCompiler,
    position: u64,
}

impl Live {
    fn new() -> Self {
        let (engine, control) = Engine::new(EngineConfig {
            sample_rate: RATE,
            max_block_frames: BLOCK,
            ..EngineConfig::default()
        });
        Self {
            engine,
            control,
            compiler: SessionCompiler::new(),
            position: 0,
        }
    }

    fn block(&mut self, buffer: &mut AudioBuffer) {
        self.engine.run_device_block(
            BLOCK,
            AudioView::empty(),
            buffer.view_mut(),
            StreamTime {
                sample_position: self.position,
                // No host clock: no engine deadline (the sandbox's own budget still applies).
                host_time_ns: 0,
                discontinuity: false,
            },
        );
        self.position += u64::from(BLOCK);
    }

    /// Plays `session` from the start, `0..FRAMES` of the timeline, as a device would, pumping
    /// the controllers' idle after every period. Returns the stereo output from the frame the
    /// timeline's frame 0 leaves the engine (the plan latency the host reports skipped).
    fn play(&mut self, session: &Session, idle: &mut dyn FnMut()) -> [Vec<f32>; 2] {
        let config = PlanConfig::for_engine(self.engine.config());
        let plan = self
            .compiler
            .compile(&session.desc, &tempo(), &config)
            .expect("live compile");
        let latency = plan.latency_frames() as usize;
        self.control
            .send_session(&mut self.compiler, plan)
            .expect("send");
        self.control
            .transport(TransportCommand::Locate(0))
            .expect("locate");
        self.control
            .transport(TransportCommand::Play)
            .expect("play");
        let mut buffer = AudioBuffer::new(2, BLOCK as usize);
        let mut out = [Vec::new(), Vec::new()];
        while out[0].len() < FRAMES + latency {
            self.block(&mut buffer);
            for (ch, o) in out.iter_mut().enumerate() {
                o.extend_from_slice(buffer.channel(ch));
            }
            idle();
        }
        for o in &mut out {
            o.drain(..latency);
            o.truncate(FRAMES);
        }
        out
    }

    /// The freewheel's first step: the transport stops, the engine gets a silent plan and the
    /// plan that ran is dropped here, which sends the lent processors home.
    fn step_aside(&mut self) {
        let silent = SessionPlan::silent(&PlanConfig::for_engine(self.engine.config()), &tempo());
        let generation = silent.generation();
        self.control
            .transport(TransportCommand::Stop)
            .expect("stop");
        self.control
            .send(Command::SetSession(silent))
            .expect("silent");
        let mut buffer = AudioBuffer::new(2, BLOCK as usize);
        while self.control.shared().session_generation() != generation {
            self.block(&mut buffer);
        }
        while let Some(garbage) = self.control.take_garbage() {
            if let Garbage::Session(plan) = garbage {
                drop(plan);
            }
        }
        self.compiler.reset();
    }
}

/// The export of `session` with the instances it holds: compiled offline, rendered over
/// `0..FRAMES`. Call after [`Live::step_aside`].
fn export(session: &Session, idle: &mut dyn FnMut()) -> [Vec<f32>; 2] {
    let plan = SessionCompiler::new()
        .compile(
            &session.desc,
            &tempo(),
            &PlanConfig {
                sample_rate: RATE,
                max_block_frames: BLOCK,
                mode: ProcessMode::Offline,
            },
        )
        .expect("export compile");
    let options = RenderOptions {
        start: 0,
        end: FRAMES as i64,
        block_frames: BLOCK,
        ..RenderOptions::default()
    };
    let mut out = [Vec::with_capacity(FRAMES), Vec::with_capacity(FRAMES)];
    render_offline(plan, &options, &RenderProgress::new(), |view| {
        for (ch, o) in out.iter_mut().enumerate() {
            o.extend_from_slice(view.channel(ch));
        }
        idle();
        Ok::<(), ()>(())
    })
    .expect("render");
    idle();
    out
}

fn rms(x: &[f32]) -> f64 {
    (x.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / x.len().max(1) as f64).sqrt()
}

/// Largest sample difference.
fn max_diff(a: &[f32], b: &[f32]) -> f32 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .map(|(x, y)| (x - y).abs())
        .fold(0.0, f32::max)
}

/// Asserts `a ≈ b` sample by sample (both channels), naming the first frame that differs.
fn assert_same(what: &str, a: &[Vec<f32>; 2], b: &[Vec<f32>; 2], tolerance: f32) {
    for ch in 0..2 {
        assert_eq!(a[ch].len(), b[ch].len(), "{what}: length");
        if let Some(i) = a[ch]
            .iter()
            .zip(&b[ch])
            .position(|(x, y)| (x - y).abs() > tolerance)
        {
            panic!(
                "{what}: channel {ch} differs from frame {i}: {} vs {} (largest difference {})",
                a[ch][i],
                b[ch][i],
                max_diff(&a[ch], &b[ch])
            );
        }
    }
}

/// Asserts `a ≈ gain · b`.
fn assert_scaled(what: &str, a: &[Vec<f32>; 2], b: &[Vec<f32>; 2], gain: f32, tolerance: f32) {
    let scaled = [
        b[0].iter().map(|s| s * gain).collect::<Vec<_>>(),
        b[1].iter().map(|s| s * gain).collect::<Vec<_>>(),
    ];
    assert_same(what, a, &scaled, tolerance);
}

/// The source insert (instrument) and its handle back to the instance, when hosted.
struct SourceSlot {
    insert: Option<InsertDesc>,
    hosted: Option<(PluginInstance, InsertInstance)>,
    clip: Option<AudioClipDesc>,
    kind: TrackKind,
}

fn source_slot(source: Source, format: Format, host: Host) -> SourceSlot {
    match source {
        Source::AudioClip => SourceSlot {
            insert: None,
            hosted: None,
            clip: Some(sine_clip()),
            kind: TrackKind::Audio,
        },
        Source::BuiltInInstrument => {
            let processor: Box<dyn hyperion_core::Processor> = Box::new(SineSynth::default());
            SourceSlot {
                insert: Some(InsertDesc::with_instance(
                    SOURCE,
                    InsertInstance::new(processor),
                    BusLayout::stereo_instrument(),
                )),
                hosted: None,
                clip: None,
                kind: TrackKind::Instrument,
            }
        }
        Source::HostedInstrument => {
            let mut instance = format.instantiate("Multi Out", host);
            let layout: BusLayout = instance.controller.descriptor().layout.clone();
            let handle = lend(&mut instance);
            SourceSlot {
                insert: Some(InsertDesc::with_instance(SOURCE, handle.clone(), layout)),
                hosted: Some((instance, handle)),
                clip: None,
                kind: TrackKind::Instrument,
            }
        }
    }
}

/// The session of `source` with `effect` behind it (or without an effect).
fn session_with(slot: &SourceSlot, effect: Option<InsertDesc>) -> Session {
    let mut inserts = Vec::new();
    inserts.extend(slot.insert.clone());
    inserts.extend(effect);
    Session::new(slot.kind, inserts, slot.clip.clone())
}

/// Pumps the idle of the hosted source and of `effect` (the render sink's chore between
/// blocks).
fn pump(slot: &mut SourceSlot, effect: Option<&mut dyn PluginController>) {
    if let Some((instance, _)) = &mut slot.hosted {
        instance.controller.idle();
    }
    if let Some(effect) = effect {
        effect.idle();
    }
}

/// The main case: the gain fixture behind `source`.
///
/// 1. Reference: the source alone, live and exported (they must match, or the case cannot tell
///    the effect apart from its source).
/// 2. Live with the gain at 1: equal to the reference.
/// 3. The gain is set to [`EXPORT_GAIN`] on the controller, no live block after it, then the
///    export: the reference scaled by that gain.
/// 4. Live again: equal to the export.
/// 5. The gain goes back to 1 through a saved state loaded right before a second export: equal
///    to the reference.
fn gain_live_matches_export(format: Format, host: Host, source: Source) {
    let what = format!("{format:?} {host:?} gain behind {source:?}");
    let mut slot = source_slot(source, format, host);
    let mut live = Live::new();
    let tolerance = 1e-5;

    // 1. The source alone.
    let dry = session_with(&slot, None);
    let reference_live = live.play(&dry, &mut || pump(&mut slot, None));
    live.step_aside();
    let reference = export(&dry, &mut || pump(&mut slot, None));
    assert!(rms(&reference[0]) > 0.01, "{what}: the source sounds");
    assert_same(
        &format!("{what}: source alone, live vs export"),
        &reference_live,
        &reference,
        tolerance,
    );

    // 2. Live through the gain at its default 1.
    let mut effect = format.instantiate("Gain", host);
    assert_eq!(effect.controller.param_value(GAIN), 1.0);
    let unity = effect.controller.save_state().unwrap();
    let layout = effect.controller.descriptor().layout.clone();
    let handle = lend(&mut effect);
    let wet = session_with(
        &slot,
        Some(InsertDesc::with_instance(EFFECT, handle.clone(), layout)),
    );
    let live_unity = live.play(&wet, &mut || {
        pump(&mut slot, Some(effect.controller.as_mut()))
    });
    assert_same(
        &format!("{what}: live at gain 1 vs source"),
        &live_unity,
        &reference,
        tolerance,
    );

    // 3. Edit right before the export.
    live.step_aside();
    assert!(
        handle.is_home(),
        "{what}: the live plan gave the effect back"
    );
    effect
        .controller
        .set_param_value(GAIN, EXPORT_GAIN)
        .unwrap();
    let exported = export(&wet, &mut || {
        pump(&mut slot, Some(effect.controller.as_mut()))
    });
    assert!(
        max_diff(&exported[0], &reference[0]) > 0.01,
        "{what}: the effect is missing from the export (it equals the source)"
    );
    assert_scaled(
        &format!("{what}: export after the edit"),
        &exported,
        &reference,
        EXPORT_GAIN as f32,
        tolerance,
    );

    // 4. Live again.
    let live_after = live.play(&wet, &mut || {
        pump(&mut slot, Some(effect.controller.as_mut()))
    });
    assert_same(
        &format!("{what}: live after the export vs export"),
        &live_after,
        &exported,
        tolerance,
    );

    // 5. A state loaded right before the export.
    live.step_aside();
    effect.controller.load_state(&unity).unwrap();
    assert_eq!(effect.controller.param_value(GAIN), 1.0, "{what}");
    let restored = export(&wet, &mut || {
        pump(&mut slot, Some(effect.controller.as_mut()))
    });
    assert_same(
        &format!("{what}: export after a state load"),
        &restored,
        &reference,
        tolerance,
    );

    drop(live);
    let _ = handle.take();
    if let Some((_, h)) = &slot.hosted {
        let _ = h.take();
    }
}

/// The process mode the inspector instrument reports: live, export, live again. Also checks
/// that the inspector keeps being processed through the export range after its note ended
/// (a 1-beat note, 0.5 s; the export runs 1 s).
fn inspector_modes(format: Format, host: Host) {
    let what = format!("{format:?} {host:?} inspector");
    let mut instance = format.instantiate("Inspector", host);
    let events: Rc<RefCell<Vec<HostEvent>>> = Rc::default();
    let sink = Rc::clone(&events);
    instance
        .controller
        .set_host_event_handler(Box::new(move |e| sink.borrow_mut().push(e)));
    let layout = instance.controller.descriptor().layout.clone();
    let handle = lend(&mut instance);
    let mut session = Session::new(
        TrackKind::Instrument,
        vec![InsertDesc::with_instance(SOURCE, handle.clone(), layout)],
        None,
    );
    session.desc.tracks[0].midi_clips = vec![note_clip(1.0)];
    let (mode_id, realtime, offline) = match format {
        Format::Vst3 => (VST3_PROCESS_MODE, 0.0, 2.0),
        Format::Clap => (CLAP_RENDER_MODE, 0.0, 1.0 / CLAP_CTX_SCALE),
    };
    let modes = |events: &Rc<RefCell<Vec<HostEvent>>>| -> Vec<f64> {
        events
            .borrow_mut()
            .drain(..)
            .filter_map(|e| match e {
                HostEvent::ParamChanged(p, v) if p == mode_id => Some(v),
                _ => None,
            })
            .collect()
    };
    let mut live = Live::new();
    let _ = live.play(&session, &mut || instance.controller.idle());
    instance.controller.idle();
    let first = modes(&events);
    live.step_aside();
    let _ = export(&session, &mut || instance.controller.idle());
    let exported: Vec<HostEvent> = events.borrow().clone();
    let second = modes(&events);
    let _ = live.play(&session, &mut || instance.controller.idle());
    instance.controller.idle();
    let third = modes(&events);
    // An output parameter is reported when it changes: live starts at the default, so the
    // first live run may report nothing; the export must report offline, and the next live
    // run real time again.
    assert!(
        first.iter().all(|m| *m == realtime),
        "{what}: live mode {first:?}"
    );
    assert!(
        !second.is_empty() && second.iter().all(|m| *m == offline),
        "{what}: export mode {second:?}"
    );
    assert!(
        !third.is_empty() && third.iter().all(|m| *m == realtime),
        "{what}: live mode after the export {third:?}"
    );
    if format == Format::Vst3 {
        // projectTimeSamples of the export's blocks: up to the end of the range.
        let last = exported
            .iter()
            .filter_map(|e| match e {
                HostEvent::ParamChanged(p, v) if *p == VST3_SAMPLES => Some(*v),
                _ => None,
            })
            .fold(f64::MIN, f64::max);
        assert!(
            last >= (FRAMES - BLOCK as usize) as f64,
            "{what}: processed only up to frame {last} of {FRAMES} in the export"
        );
    }
    drop(live);
    let _ = handle.take();
}

/// Latency in the export: VST3 Latency (64 frames) and CLAP Gain with a latency set right
/// before the export, behind the sine clip. The plan compensates it, so the export equals the
/// clip (times the gain) frame by frame, as does the live output shifted by the latency the
/// live plan reports.
fn latency_is_compensated(format: Format, host: Host) {
    let what = format!("{format:?} {host:?} latency");
    let mut slot = source_slot(Source::AudioClip, format, host);
    let mut live = Live::new();
    let dry = session_with(&slot, None);
    live.step_aside();
    let reference = export(&dry, &mut || {});

    let (mut effect, gain) = match format {
        Format::Vst3 => (format.instantiate("Latency", host), 1.0),
        Format::Clap => (format.instantiate("Gain", host), 1.0),
    };
    let layout = effect.controller.descriptor().layout.clone();
    let handle = lend(&mut effect);
    let wet = session_with(
        &slot,
        Some(InsertDesc::with_instance(EFFECT, handle.clone(), layout)),
    );
    let live_out = live.play(&wet, &mut || {
        pump(&mut slot, Some(effect.controller.as_mut()))
    });
    live.step_aside();
    let expected_latency = match format {
        Format::Vst3 => VST3_LATENCY,
        Format::Clap => {
            // 100 frames, set right before the export; the plug-in applies it when the
            // export prepares it.
            effect
                .controller
                .set_param_value(CLAP_LATENCY, 100.0 / CLAP_MAX_LATENCY)
                .unwrap();
            100
        }
    };
    let exported = export(&wet, &mut || {
        pump(&mut slot, Some(effect.controller.as_mut()))
    });
    // The live run before the change: compensated by the latency its plan reported.
    if format == Format::Vst3 {
        assert_same(
            &format!("{what}: live vs source"),
            &live_out,
            &reference,
            1e-5,
        );
    }
    // The export: compensated, so equal to the source (not delayed by the latency).
    let delayed_by = (0..=expected_latency + 8)
        .min_by(|a, b| {
            let d = |k: usize| max_diff(&exported[0][k..], &reference[0][..FRAMES - k]);
            d(*a).total_cmp(&d(*b))
        })
        .unwrap();
    assert_eq!(
        delayed_by, 0,
        "{what}: the export is late by {delayed_by} frames (plug-in latency {expected_latency})"
    );
    assert_scaled(
        &format!("{what}: export vs source"),
        &exported,
        &reference,
        gain,
        1e-5,
    );
    // Live afterwards: the new latency is reported and compensated there too.
    let live_after = live.play(&wet, &mut || {
        pump(&mut slot, Some(effect.controller.as_mut()))
    });
    assert_same(
        &format!("{what}: live after the export vs export"),
        &live_after,
        &exported,
        1e-5,
    );
    drop(live);
    let _ = handle.take();
}

/// The instrument window's keyboard after an export. A hosted instrument (the Inspector,
/// which renders a note-on's velocity as an impulse) on a track without clips is played from
/// the live MIDI queue, as the window's keyboard does: before the export, and again after it.
fn keyboard_after_export(format: Format, host: Host) {
    let what = format!("{format:?} {host:?} keyboard after export");
    let mut instance = format.instantiate("Inspector", host);
    let layout = instance.controller.descriptor().layout.clone();
    let handle = lend(&mut instance);
    let mut session = Session::new(
        TrackKind::Instrument,
        vec![InsertDesc::with_instance(SOURCE, handle.clone(), layout)],
        None,
    );
    session.desc.tracks[0].midi_clips.clear();
    let mut live = Live::new();
    let mut keyboard = live.control.live_midi_sender();
    let strike = |keyboard: &mut hyperion_engine::LiveMidiSender| {
        assert!(keyboard.send(LiveMidiEvent {
            track: TRACK,
            body: EventBody::NoteOn {
                channel: 0,
                key: 60,
                velocity: 0.75,
                note_id: 1,
                tuning: 0.0,
            },
            host_time_ns: 0,
            port: 0,
        }));
    };
    let peak = |out: &[Vec<f32>; 2]| out[0].iter().fold(0.0_f32, |m, s| m.max(s.abs()));

    strike(&mut keyboard);
    let before = live.play(&session, &mut || instance.controller.idle());
    assert!(
        (peak(&before) - 0.75).abs() < 1e-3,
        "{what}: the key sounds before the export (peak {})",
        peak(&before)
    );
    live.step_aside();
    let _ = export(&session, &mut || instance.controller.idle());
    strike(&mut keyboard);
    let after = live.play(&session, &mut || instance.controller.idle());
    assert!(
        (peak(&after) - 0.75).abs() < 1e-3,
        "{what}: the key is silent after the export (peak {})",
        peak(&after)
    );
    drop(live);
    let _ = handle.take();
}

macro_rules! cases {
    ($host:expr, $($name:ident: $body:expr;)*) => {
        $(
            #[test]
            fn $name() {
                let host = $host;
                let f: &dyn Fn(Host) = &$body;
                f(host);
            }
        )*
    };
}

mod in_process {
    use super::*;

    cases! {
        Host::InProcess,
        vst3_gain_on_audio_track: |h| gain_live_matches_export(Format::Vst3, h, Source::AudioClip);
        clap_gain_on_audio_track: |h| gain_live_matches_export(Format::Clap, h, Source::AudioClip);
        vst3_gain_behind_built_in_instrument:
            |h| gain_live_matches_export(Format::Vst3, h, Source::BuiltInInstrument);
        clap_gain_behind_built_in_instrument:
            |h| gain_live_matches_export(Format::Clap, h, Source::BuiltInInstrument);
        vst3_gain_behind_hosted_instrument:
            |h| gain_live_matches_export(Format::Vst3, h, Source::HostedInstrument);
        clap_gain_behind_hosted_instrument:
            |h| gain_live_matches_export(Format::Clap, h, Source::HostedInstrument);
        vst3_process_mode_live_export_live: |h| inspector_modes(Format::Vst3, h);
        clap_render_mode_live_export_live: |h| inspector_modes(Format::Clap, h);
        vst3_latency_is_compensated_in_the_export: |h| latency_is_compensated(Format::Vst3, h);
        clap_latency_changed_before_the_export_is_compensated:
            |h| latency_is_compensated(Format::Clap, h);
        vst3_keyboard_sounds_after_the_export: |h| keyboard_after_export(Format::Vst3, h);
        clap_keyboard_sounds_after_the_export: |h| keyboard_after_export(Format::Clap, h);
    }
}

#[cfg(all(windows, feature = "sandbox"))]
mod sandboxed {
    use super::*;

    cases! {
        Host::Sandbox,
        vst3_gain_on_audio_track: |h| gain_live_matches_export(Format::Vst3, h, Source::AudioClip);
        clap_gain_on_audio_track: |h| gain_live_matches_export(Format::Clap, h, Source::AudioClip);
        vst3_gain_behind_built_in_instrument:
            |h| gain_live_matches_export(Format::Vst3, h, Source::BuiltInInstrument);
        clap_gain_behind_built_in_instrument:
            |h| gain_live_matches_export(Format::Clap, h, Source::BuiltInInstrument);
        vst3_gain_behind_hosted_instrument:
            |h| gain_live_matches_export(Format::Vst3, h, Source::HostedInstrument);
        clap_gain_behind_hosted_instrument:
            |h| gain_live_matches_export(Format::Clap, h, Source::HostedInstrument);
        vst3_process_mode_live_export_live: |h| inspector_modes(Format::Vst3, h);
        clap_render_mode_live_export_live: |h| inspector_modes(Format::Clap, h);
        vst3_latency_is_compensated_in_the_export: |h| latency_is_compensated(Format::Vst3, h);
        clap_latency_changed_before_the_export_is_compensated:
            |h| latency_is_compensated(Format::Clap, h);
        vst3_keyboard_sounds_after_the_export: |h| keyboard_after_export(Format::Vst3, h);
        clap_keyboard_sounds_after_the_export: |h| keyboard_after_export(Format::Clap, h);
    }
}
