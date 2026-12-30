#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    reason = "test positions and exact expected samples"
)]

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{
    AudioBuffer, AudioView, AudioViewMut, BusInfo, BusLayout, ChannelLayout, EventBody,
    PrepareInfo, ProcessContext, ProcessMode, ProcessStatus, Processor, ProcessorError,
    TimeSignature,
};

use super::*;
use crate::automation::AutomationPoint;
use crate::clip::AudioClipParams;
use crate::engine::{Engine, EngineHandle};
use crate::midi_clip::{MidiClipDesc, MidiNoteDesc};
use crate::protocol::Command;
use crate::render::{RenderOptions, RenderProgress, render_offline};
use crate::session::{
    AudioClipDesc, ClipSource, InsertDesc, MemoryClipSource, RouteDesc, TrackDesc,
};
use crate::transport::TransportCommand;

mod cross;

const SR: f64 = 48_000.0;
/// Samples per beat at 120 bpm.
const SPB: i64 = 24_000;

fn tempo() -> TempoMap {
    TempoMap::constant(SR, 120.0, TimeSignature::COMMON)
}

fn plan_config(max_block: u32, mode: ProcessMode) -> PlanConfig {
    PlanConfig {
        sample_rate: SR,
        max_block_frames: max_block,
        mode,
    }
}

fn dc_source(value: f32, frames: usize) -> Arc<dyn ClipSource> {
    let mut buffer = AudioBuffer::new(2, frames);
    buffer.view_mut().fill(value);
    Arc::new(MemoryClipSource::new(Arc::new(buffer), SR))
}

/// Deterministic noise-like stereo source at `rate` Hz.
fn wiggle_source(frames: usize, rate: f64) -> Arc<dyn ClipSource> {
    let mut buffer = AudioBuffer::new(2, frames);
    for ch in 0..2 {
        for (i, s) in buffer.channel_mut(ch).iter_mut().enumerate() {
            #[allow(clippy::cast_precision_loss, reason = "test signal")]
            let x = (i * (ch + 3)) as f32;
            *s = (x * 0.013).sin() * 0.4 + (x * 0.0007).cos() * 0.2;
        }
    }
    Arc::new(MemoryClipSource::new(Arc::new(buffer), rate))
}

fn audio_clip(start_beat: f64, length_beats: f64, source: Arc<dyn ClipSource>) -> AudioClipDesc {
    AudioClipDesc {
        params: AudioClipParams {
            start_beat,
            length_beats,
            ..AudioClipParams::default()
        },
        source,
    }
}

fn audio_track(id: u64, value: f32) -> TrackDesc {
    let mut t = TrackDesc::new(TrackId(id), TrackKind::Audio, format!("A{id}"));
    t.audio_clips
        .push(audio_clip(0.0, 8.0, dc_source(value, 10 * SPB as usize)));
    t
}

fn to_master(id: u64) -> RouteDesc {
    RouteDesc::audio(TrackId(id), TrackId(0))
}

fn compile(desc: &SessionDesc, max_block: u32) -> Box<SessionPlan> {
    SessionCompiler::new()
        .compile(
            desc,
            &tempo(),
            &plan_config(max_block, ProcessMode::Offline),
        )
        .unwrap()
}

/// Renders `0..end` offline and returns the two output channels.
fn render(plan: Box<SessionPlan>, end: i64, block: u32) -> [Vec<f32>; 2] {
    let mut out = [Vec::new(), Vec::new()];
    render_offline::<()>(
        plan,
        &RenderOptions {
            end,
            block_frames: block,
            ..RenderOptions::default()
        },
        &RenderProgress::new(),
        |view| {
            out[0].extend_from_slice(view.channel(0));
            out[1].extend_from_slice(view.channel(1));
            Ok(())
        },
    )
    .unwrap();
    out
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-6
}

// ---------------------------------------------------------------------------------------------
// Test processors.

/// Adds `offset` to every sample and counts frames, instances and releases.
struct Offset {
    offset: f32,
    frames: Arc<AtomicU64>,
    releases: Arc<AtomicU32>,
}

impl Processor for Offset {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for ch in 0..ctx.main.num_channels() {
            for s in ctx.main.channel_mut(ch).iter_mut() {
                *s += self.offset;
            }
        }
        self.frames
            .fetch_add(u64::from(ctx.frames), Ordering::Relaxed);
        ProcessStatus::Continue
    }

    fn release(&mut self) {
        self.releases.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct OffsetProbe {
    instances: AtomicU32,
    frames: Arc<AtomicU64>,
    releases: Arc<AtomicU32>,
}

fn offset_insert(id: u64, offset: f32, probe: &Arc<OffsetProbe>) -> InsertDesc {
    let probe = Arc::clone(probe);
    InsertDesc {
        id: InsertId(id),
        source: InsertSource::Factory(Arc::new(move || {
            probe.instances.fetch_add(1, Ordering::Relaxed);
            Box::new(Offset {
                offset,
                frames: Arc::clone(&probe.frames),
                releases: Arc::clone(&probe.releases),
            })
        })),
        layout: BusLayout::stereo_effect(),
        bypass: false,
        param_lanes: Vec::new(),
        mix: 1.0,
        midi_channel: 0,
        midi_out: false,
        idle: crate::session::IdleSkip::NEVER,
    }
}

/// A gate synth: outputs `0.1 * velocity` while a note is held, sample accurate.
#[derive(Default)]
struct GateSynth {
    level: f32,
    note_ons: Arc<AtomicU32>,
    note_offs: Arc<AtomicU32>,
}

impl Processor for GateSynth {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let frames = ctx.frames as usize;
        let mut start = 0usize;
        let mut events = ctx.events_in.iter().peekable();
        while start < frames {
            let end = events
                .peek()
                .map_or(frames, |e| (e.frame as usize).min(frames));
            for ch in 0..ctx.main.num_channels() {
                for s in ctx.main.channel_mut(ch)[start..end].iter_mut() {
                    *s += self.level;
                }
            }
            start = end;
            while let Some(e) = events.next_if(|e| e.frame as usize <= start) {
                match e.body {
                    EventBody::NoteOn { velocity, .. } => {
                        self.level = 0.1 * velocity;
                        self.note_ons.fetch_add(1, Ordering::Relaxed);
                    }
                    EventBody::NoteOff { .. } => {
                        self.level = 0.0;
                        self.note_offs.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {}
                }
            }
            if events.peek().is_none() && start >= frames {
                break;
            }
        }
        ProcessStatus::Continue
    }
}

/// Counts note-ons per key.
struct KeySynth {
    ons: Arc<[AtomicU32; 128]>,
}

impl Processor for KeySynth {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for e in ctx.events_in.iter() {
            if let EventBody::NoteOn { key, .. } = e.body {
                self.ons[usize::from(key & 0x7f)].fetch_add(1, Ordering::Relaxed);
            }
        }
        ProcessStatus::Continue
    }
}

fn synth_insert(id: u64, ons: &Arc<AtomicU32>, offs: &Arc<AtomicU32>) -> InsertDesc {
    let (ons, offs) = (Arc::clone(ons), Arc::clone(offs));
    InsertDesc {
        id: InsertId(id),
        source: InsertSource::Factory(Arc::new(move || {
            Box::new(GateSynth {
                level: 0.0,
                note_ons: Arc::clone(&ons),
                note_offs: Arc::clone(&offs),
            })
        })),
        layout: BusLayout::stereo_instrument(),
        bypass: false,
        param_lanes: Vec::new(),
        mix: 1.0,
        midi_channel: 0,
        midi_out: false,
        idle: crate::session::IdleSkip::NEVER,
    }
}

fn instrument_track(id: u64, insert: InsertDesc, notes: &[(f64, f64, u8)]) -> TrackDesc {
    let mut t = TrackDesc::new(TrackId(id), TrackKind::Instrument, format!("I{id}"));
    t.inserts.push(insert);
    t.midi_clips.push(MidiClipDesc {
        id,
        start_beats: 0.0,
        length_beats: 16.0,
        notes: notes
            .iter()
            .map(|&(start_beats, length_beats, velocity)| MidiNoteDesc {
                start_beats,
                length_beats,
                key: 60,
                velocity,
                ..MidiNoteDesc::default()
            })
            .collect(),
        ..MidiClipDesc::default()
    });
    t
}

/// Writes NaN into everything.
struct NanMaker;

impl Processor for NanMaker {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        ctx.main.fill(f32::NAN);
        ProcessStatus::Continue
    }
}

// ---------------------------------------------------------------------------------------------
// Compilation.

#[test]
fn compile_rejects_invalid_sessions() {
    let compiler = SessionCompiler::new();
    let config = plan_config(512, ProcessMode::Offline);
    let check = |desc: &SessionDesc| compiler.compile(desc, &tempo(), &config).err();

    assert!(matches!(
        check(&SessionDesc::default()),
        Some(CompileError::NoMaster)
    ));
    let mut two = SessionDesc::with_master();
    two.tracks
        .push(TrackDesc::new(TrackId(9), TrackKind::Master, "M2"));
    assert!(matches!(check(&two), Some(CompileError::MultipleMasters)));

    let mut dup = SessionDesc::with_master();
    dup.tracks.push(audio_track(1, 0.1));
    dup.tracks.push(audio_track(1, 0.1));
    assert!(matches!(
        check(&dup),
        Some(CompileError::DuplicateTrack(TrackId(1)))
    ));

    let probe = Arc::new(OffsetProbe::default());
    let mut dup_insert = SessionDesc::with_master();
    let mut a = audio_track(1, 0.1);
    a.inserts.push(offset_insert(5, 0.0, &probe));
    let mut b = audio_track(2, 0.1);
    b.inserts.push(offset_insert(5, 0.0, &probe));
    dup_insert.tracks.extend([a, b]);
    assert!(matches!(
        check(&dup_insert),
        Some(CompileError::DuplicateInsert(InsertId(5)))
    ));

    let mut unknown = SessionDesc::with_master();
    unknown.routes.push(to_master(3));
    assert!(matches!(
        check(&unknown),
        Some(CompileError::UnknownTrack(TrackId(3)))
    ));

    let mut self_route = SessionDesc::with_master();
    self_route.tracks.push(audio_track(1, 0.1));
    self_route
        .routes
        .push(RouteDesc::audio(TrackId(1), TrackId(1)));
    assert!(matches!(
        check(&self_route),
        Some(CompileError::SelfRoute(TrackId(1)))
    ));

    let mut from_master = SessionDesc::with_master();
    from_master.tracks.push(audio_track(1, 0.1));
    from_master
        .routes
        .push(RouteDesc::audio(TrackId(0), TrackId(1)));
    assert!(matches!(
        check(&from_master),
        Some(CompileError::RouteFromMaster(TrackId(0)))
    ));

    let mut cycle = SessionDesc::with_master();
    cycle
        .tracks
        .push(TrackDesc::new(TrackId(1), TrackKind::Bus, "B1"));
    cycle
        .tracks
        .push(TrackDesc::new(TrackId(2), TrackKind::Bus, "B2"));
    cycle.routes.push(RouteDesc::audio(TrackId(1), TrackId(2)));
    cycle.routes.push(RouteDesc::audio(TrackId(2), TrackId(1)));
    match check(&cycle) {
        Some(CompileError::Cycle(ids)) => assert_eq!(ids, vec![TrackId(1), TrackId(2)]),
        other => panic!("{other:?}"),
    }

    let wrong_rate = TempoMap::constant(44_100.0, 120.0, TimeSignature::COMMON);
    assert!(matches!(
        compiler.compile(&SessionDesc::with_master(), &wrong_rate, &config),
        Err(CompileError::SampleRateMismatch { .. })
    ));
}

#[test]
fn processing_order_is_topological_and_stable() {
    let mut desc = SessionDesc::with_master();
    desc.tracks
        .push(TrackDesc::new(TrackId(1), TrackKind::Bus, "Bus"));
    desc.tracks.push(audio_track(2, 0.1));
    desc.tracks.push(audio_track(3, 0.1));
    desc.routes.push(RouteDesc::audio(TrackId(2), TrackId(1)));
    desc.routes.push(RouteDesc::audio(TrackId(3), TrackId(1)));
    desc.routes.push(to_master(1));
    let plan = compile(&desc, 512);
    assert_eq!(
        plan.processing_order(),
        vec![TrackId(2), TrackId(3), TrackId(1), TrackId(0)]
    );
}

// ---------------------------------------------------------------------------------------------
// Mixing.

#[test]
fn clip_reaches_master_through_fader_and_pan() {
    let mut desc = SessionDesc::with_master();
    let mut a = audio_track(1, 0.5);
    a.volume = 0.5;
    a.pan = 0.5;
    desc.tracks.push(a);
    desc.routes.push(to_master(1));
    let out = render(compile(&desc, 512), 2 * SPB, 512);
    let mid = SPB as usize;
    assert!(close(out[0][mid], 0.5 * 0.5 * 0.5), "{}", out[0][mid]);
    assert!(close(out[1][mid], 0.5 * 0.5), "{}", out[1][mid]);
}

#[test]
fn unrouted_tracks_are_not_heard() {
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(audio_track(1, 0.5));
    let out = render(compile(&desc, 512), SPB, 512);
    assert!(out[0].iter().chain(&out[1]).all(|s| *s == 0.0));
}

/// Track 1 (0.5) sends at half level to the FX channel 2; `detached` takes its own output away.
/// Track 4 (0.25) plays beside it.
fn detachable(detached: bool) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut a = audio_track(1, 0.5);
    a.no_output = detached;
    desc.tracks.push(a);
    desc.tracks
        .push(TrackDesc::new(TrackId(2), TrackKind::Aux, "Aux"));
    desc.tracks.push(audio_track(4, 0.25));
    if !detached {
        desc.routes.push(to_master(1));
    }
    desc.routes.push(RouteDesc {
        gain: 0.5,
        ..RouteDesc::audio(TrackId(1), TrackId(2))
    });
    desc.routes.push(to_master(2));
    desc.routes.push(to_master(4));
    desc
}

/// No output (owner's decision of 29 December): the track is gone from the master, its send
/// plays on, solo and mute work as ever.
#[test]
fn a_detached_track_is_heard_through_its_sends_alone() {
    let mid = SPB as usize;
    let level = |desc: &SessionDesc| render(compile(desc, 512), 2 * SPB, 512)[0][mid];
    assert!(close(level(&detachable(false)), 0.5 + 0.25 + 0.25));
    let detached = detachable(true);
    assert!(close(level(&detached), 0.25 + 0.25));
    let with = |id: u64, change: &dyn Fn(&mut TrackDesc)| {
        let mut desc = detached.clone();
        change(desc.tracks.iter_mut().find(|t| t.id.0 == id).unwrap());
        level(&desc)
    };
    assert!(close(with(1, &|t| t.solo = true), 0.25), "its send alone");
    assert!(close(with(4, &|t| t.solo = true), 0.25), "the other alone");
    assert!(close(with(1, &|t| t.mute = true), 0.25), "no send either");
    assert!(
        close(with(1, &|t| t.volume = 0.0), 0.25),
        "a send post fader"
    );
}

/// Its key still ducks (here: is heard through) the keyed insert of another track.
#[test]
fn a_detached_track_still_keys_another_track() {
    let level = |detached: bool| {
        let mut desc = SessionDesc::with_master();
        let mut a = audio_track(1, 0.5);
        a.no_output = detached;
        desc.tracks.push(a);
        let mut b = audio_track(2, 0.25);
        b.inserts.push(InsertDesc::new(
            InsertId(20),
            Arc::new(|| Box::new(KeyOut)),
            BusLayout::stereo_effect_with_sidechain(),
        ));
        desc.tracks.push(b);
        if !detached {
            desc.routes.push(to_master(1));
        }
        desc.routes.push(RouteDesc {
            kind: crate::session::RouteKind::Sidechain,
            ..RouteDesc::audio(TrackId(1), TrackId(2))
        });
        desc.routes.push(to_master(2));
        render(compile(&desc, 512), 2 * SPB, 512)[0][SPB as usize]
    };
    assert!(close(level(false), 0.5 + 0.5));
    assert!(close(level(true), 0.5), "the key alone");
}

/// Stems of detached channels: a track's holds what its sends bring, a bus's is silent, and
/// the stems still add up to the mix. A freeze holds the track's own signal as ever.
#[test]
fn stems_of_detached_channels_add_up_to_the_mix() {
    // Track 5 (0.125) feeds the detached bus 3, which sends to the FX channel.
    let mut desc = detachable(true);
    desc.tracks.push(audio_track(5, 0.125));
    let mut bus = TrackDesc::new(TrackId(3), TrackKind::Bus, "Bus");
    bus.no_output = true;
    desc.tracks.push(bus);
    desc.routes.push(RouteDesc::audio(TrackId(5), TrackId(3)));
    desc.routes.push(RouteDesc::audio(TrackId(3), TrackId(2)));
    let of = |target: RenderTarget| {
        let mut plan = compile(&desc, 512);
        plan.set_render_target(target).unwrap();
        render(plan, 2 * SPB, 512)[0][SPB as usize]
    };
    let stem = |id: u64| of(RenderTarget::Stem(TrackId(id)));
    assert!(close(stem(1), 0.25), "its send alone: {}", stem(1));
    assert!(close(stem(4), 0.25));
    assert!(close(stem(5), 0.125), "through the bus's send");
    assert!(close(stem(3), 0.0), "a bus without an output: {}", stem(3));
    let mix = of(RenderTarget::Master);
    assert!(close(mix, stem(1) + stem(4) + stem(5)), "{mix}");
    assert!(close(of(RenderTarget::Freeze(TrackId(1))), 0.5));
    assert!(close(of(RenderTarget::Freeze(TrackId(3))), 0.125));
}

/// A bus that plays into a bus without an output is not in the mix, so its stem is silent too;
/// with a second way to the master it is heard and its stem holds its signal.
#[test]
fn the_stem_of_a_bus_into_a_detached_bus_is_silent() {
    let stems = |second_way: bool| {
        let mut desc = SessionDesc::with_master();
        desc.tracks.push(audio_track(1, 0.5));
        for id in [2, 3, 4] {
            let mut bus = TrackDesc::new(TrackId(id), TrackKind::Bus, "Bus");
            bus.no_output = id == 4;
            desc.tracks.push(bus);
        }
        desc.routes.push(RouteDesc::audio(TrackId(1), TrackId(2)));
        desc.routes.push(RouteDesc::audio(TrackId(2), TrackId(3)));
        desc.routes.push(RouteDesc::audio(TrackId(3), TrackId(4)));
        if second_way {
            desc.routes.push(to_master(2));
        }
        let of = |target: RenderTarget| {
            let mut plan = compile(&desc, 512);
            plan.set_render_target(target).unwrap();
            render(plan, 2 * SPB, 512)[0][SPB as usize]
        };
        let stem = |id: u64| of(RenderTarget::Stem(TrackId(id)));
        assert!(close(of(RenderTarget::Freeze(TrackId(2))), 0.5));
        [of(RenderTarget::Master), stem(2), stem(3), stem(4)]
    };
    let alone = stems(false);
    assert!(alone.iter().all(|v| close(*v, 0.0)), "{alone:?}");
    let [mix, first, second, last] = stems(true);
    assert!(close(mix, 0.5) && close(first, 0.5), "{mix} {first}");
    assert!(close(second, 0.0) && close(last, 0.0), "{second} {last}");
}

/// A frozen or deactivated track keeps the state (the stems ask for it).
#[test]
fn a_replaced_track_stays_detached() {
    let mut track = audio_track(1, 0.5);
    track.no_output = true;
    track.deactivated = true;
    assert!(track.played_deactivated().unwrap().no_output);
    track.deactivated = false;
    track.frozen = Some(crate::session::FrozenTrack {
        source: dc_source(0.5, 512),
    });
    assert!(track.played_frozen(&tempo()).unwrap().no_output);
}

/// The plug-in latency of a detached track is still evened out: its send arrives with the
/// other tracks, and nothing else moves.
#[test]
fn a_detached_latent_track_leaves_the_mix_in_time() {
    let onset = |latency: usize| {
        let mut desc = detachable(true);
        if latency > 0 {
            desc.tracks[1].inserts.push(InsertDesc::new(
                InsertId(30),
                Arc::new(move || {
                    Box::new(LatencyDelay {
                        lines: [vec![0.0; latency], vec![0.0; latency]],
                        position: 0,
                    })
                }),
                BusLayout::stereo_effect(),
            ));
        }
        assert_eq!(desc.tracks[1].id, TrackId(1));
        render(compile(&desc, 256), SPB, 256)
    };
    let (plain, late) = (onset(0), onset(100));
    for k in 0..4_000 {
        assert!(close(plain[0][k], late[0][k]), "{k}");
    }
}

/// Playing: the change is taken over like a re-route, the meters of the track run on, and the
/// live output is the offline render's.
#[test]
fn a_track_is_detached_while_it_plays_like_a_re_route() {
    // The re-route goes to a bus whose fader is down, so both take the same signal away.
    let mut routed = detachable(false);
    let mut bus = TrackDesc::new(TrackId(3), TrackKind::Bus, "Bus");
    bus.volume = 0.0;
    routed.tracks.push(bus.clone());
    routed.routes.push(to_master(3));
    let mut moved = routed.clone();
    moved.routes[0] = RouteDesc::audio(TrackId(1), TrackId(3));
    let mut detached = detachable(true);
    detached.tracks.push(bus);
    detached.routes.push(to_master(3));
    let play = |second: &SessionDesc| {
        let (mut engine, mut handle) = live_engine(512);
        let mut compiler = SessionCompiler::new();
        let plan = live_plan(&compiler, &routed, &engine);
        handle.send_session(&mut compiler, plan).unwrap();
        handle.transport(TransportCommand::Locate(SPB)).unwrap();
        handle.transport(TransportCommand::Play).unwrap();
        for _ in 0..8 {
            run(&mut engine, 512);
        }
        let plan = live_plan(&compiler, second, &engine);
        let meters = plan.meters();
        handle.send_session(&mut compiler, plan).unwrap();
        let mut out: Vec<f32> = Vec::new();
        for _ in 0..8 {
            out.extend_from_slice(run(&mut engine, 512).channel(0));
        }
        (out, meters.level(TrackId(1)).unwrap()[0])
    };
    let (off, meter) = play(&detached);
    let (bus_down, _) = play(&moved);
    assert!(meter > 0.4, "the meter reads {meter}");
    let step = |out: &[f32]| {
        out.windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold((out[0] - 1.0).abs(), f32::max)
    };
    assert!(
        step(&off) <= step(&bus_down) + 1e-6,
        "a step of {} against {} for a re-route",
        step(&off),
        step(&bus_down)
    );
    let offline = render(compile(&detached, 512), 2 * SPB, 512)[0][SPB as usize];
    assert!(close(*off.last().unwrap(), offline), "{offline}");
}

#[test]
fn a_tracks_chain_levels_scale_and_blend_its_signal() {
    // Input gain, inserts, output gain, then the chain mix
    // against the signal that entered the chain (here an empty chain: wet = dry * gains).
    let build = |levels: crate::session::ChainLevels| {
        let mut desc = SessionDesc::with_master();
        let mut a = audio_track(1, 0.5);
        a.chain_levels = levels;
        desc.tracks.push(a);
        desc.routes.push(to_master(1));
        desc
    };
    let mid = SPB as usize;
    let unity = render(compile(&build(Default::default()), 512), 2 * SPB, 512);
    let shaped = render(
        compile(
            &build(crate::session::ChainLevels {
                input_gain: 2.0,
                output_gain: 1.5,
                mix: 0.5,
            }),
            512,
        ),
        2 * SPB,
        512,
    );
    // In 2x, then wet 2 * 1.5 * 0.5 + dry 2 * 0.5 = 2.5 times the track's signal.
    for ch in 0..2 {
        assert!(
            close(shaped[ch][mid], unity[ch][mid] * 2.5),
            "{} vs {}",
            shaped[ch][mid],
            unity[ch][mid]
        );
    }
}

/// Doubles the signal, late by (and reporting) `ring.len()` frames.
struct LatentDouble {
    ring: Vec<[f32; 2]>,
    write: usize,
}

impl Processor for LatentDouble {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for i in 0..ctx.main.frames() {
            for ch in 0..ctx.main.num_channels().min(2) {
                let sample = &mut ctx.main.channel_mut(ch)[i];
                *sample = core::mem::replace(&mut self.ring[self.write][ch], *sample * 2.0);
            }
            self.write = (self.write + 1) % self.ring.len();
        }
        ProcessStatus::Continue
    }

    fn latency_frames(&self) -> u32 {
        u32::try_from(self.ring.len()).unwrap_or(u32::MAX)
    }
}

/// 1.x: a track chain's mix holds the dry
/// copy back by the chain's latency, so a latent chain at half mix plays one peak, not a
/// comb of two.
#[test]
fn a_latent_track_chain_at_half_mix_plays_one_peak() {
    const LATENCY: usize = 40;
    let mut impulse = AudioBuffer::new(2, 4096);
    for ch in 0..2 {
        impulse.channel_mut(ch)[100] = 1.0;
    }
    let mut desc = SessionDesc::with_master();
    let mut a = TrackDesc::new(TrackId(1), TrackKind::Audio, "A");
    a.audio_clips.push(audio_clip(
        0.0,
        1.0,
        Arc::new(MemoryClipSource::new(Arc::new(impulse), SR)),
    ));
    a.inserts.push(InsertDesc::new(
        InsertId(90),
        Arc::new(|| {
            Box::new(LatentDouble {
                ring: vec![[0.0; 2]; LATENCY],
                write: 0,
            })
        }),
        BusLayout::stereo_effect(),
    ));
    a.chain_levels = crate::session::ChainLevels {
        input_gain: 1.0,
        output_gain: 1.0,
        mix: 0.5,
    };
    let mut plain = desc.clone();
    plain.tracks.push(TrackDesc {
        inserts: Vec::new(),
        chain_levels: crate::session::ChainLevels::default(),
        ..a.clone()
    });
    plain.routes.push(to_master(1));
    desc.tracks.push(a);
    desc.routes.push(to_master(1));
    let peaks = |out: &[Vec<f32>; 2]| -> Vec<(usize, f32)> {
        out[0]
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, s)| s.abs() > 1e-6)
            .collect()
    };
    // The impulse as the track plays it without a chain (its fader and pan law).
    let reference = peaks(&render(compile(&plain, 512), SPB / 4, 512));
    assert_eq!(reference.len(), 1, "{reference:?}");
    for block in [512u32, 37] {
        let out = render(compile(&desc, 512), SPB / 4, block);
        let found = peaks(&out);
        // Wet (2.0) and dry (1.0) meet, where the delay compensation puts the track: one
        // peak of 2 * 0.5 + 1 * 0.5 times the plain impulse.
        assert_eq!(found.len(), 1, "block {block}: {found:?}");
        assert_eq!(found[0].0, reference[0].0, "block {block}");
        assert!(
            (found[0].1 - 1.5 * reference[0].1).abs() < 1e-5,
            "block {block}: {found:?} against {reference:?}"
        );
        assert_eq!(out[0], out[1]);
    }
}

#[test]
fn pre_and_post_fader_sends() {
    let build = |point: SendPoint| {
        let mut desc = SessionDesc::with_master();
        let mut a = audio_track(1, 0.5);
        a.volume = 0.25;
        desc.tracks.push(a);
        desc.tracks
            .push(TrackDesc::new(TrackId(2), TrackKind::Aux, "Aux"));
        desc.routes.push(to_master(1));
        desc.routes.push(RouteDesc {
            point,
            ..RouteDesc::audio(TrackId(1), TrackId(2))
        });
        desc.routes.push(to_master(2));
        desc
    };
    let mid = SPB as usize;
    let pre = render(compile(&build(SendPoint::Pre), 512), 2 * SPB, 512);
    assert!(close(pre[0][mid], 0.5 * 0.25 + 0.5), "{}", pre[0][mid]);
    let post = render(compile(&build(SendPoint::Post), 512), 2 * SPB, 512);
    assert!(close(post[1][mid], 0.5 * 0.25 * 2.0), "{}", post[1][mid]);
}

#[test]
fn mute_and_solo_follow_legacy_rules() {
    let build = |solo_a: bool, solo_b: bool, mute_b: bool| {
        let mut desc = SessionDesc::with_master();
        let mut a = audio_track(1, 0.5);
        a.solo = solo_a;
        let mut b = audio_track(2, 0.25);
        b.solo = solo_b;
        b.mute = mute_b;
        desc.tracks.push(a);
        desc.tracks.push(b);
        // A goes through a bus: buses are solo-safe.
        let mut bus = TrackDesc::new(TrackId(3), TrackKind::Bus, "Bus");
        bus.solo = true; // ignored: buses cannot solo
        desc.tracks.push(bus);
        desc.routes.push(RouteDesc::audio(TrackId(1), TrackId(3)));
        desc.routes.push(to_master(3));
        desc.routes.push(to_master(2));
        desc
    };
    let mid = SPB as usize;
    let level = |desc: &SessionDesc| render(compile(desc, 256), 2 * SPB, 256)[0][mid];
    assert!(close(level(&build(false, false, false)), 0.75));
    assert!(close(level(&build(false, true, false)), 0.25));
    assert!(close(level(&build(true, false, false)), 0.5));
    assert!(close(level(&build(false, true, true)), 0.0));
    assert!(close(level(&build(false, false, true)), 0.5));
}

/// Dim-solo (new in 2.0): with a dim gain another track's solo turns a source track down
/// instead of off, behind its key output and in front of its fader and sends; its own mute
/// still silences it, a solo-safe track is not touched, and without a solo the gain does
/// nothing at all.
#[test]
fn dim_solo_turns_the_others_down_instead_of_off() {
    let build = |solo: bool, dim: f32, mute: bool, safe: bool| {
        let mut desc = SessionDesc::with_master();
        let mut vocal = audio_track(1, 0.5);
        vocal.solo = solo;
        vocal.solo_dim = dim;
        let mut band = audio_track(2, 0.25);
        band.solo_dim = dim;
        band.mute = mute;
        band.solo_safe = safe;
        desc.tracks.push(vocal);
        desc.tracks.push(band);
        desc.routes.push(to_master(1));
        desc.routes.push(to_master(2));
        desc
    };
    let out = |desc: &SessionDesc| render(compile(desc, 256), 2 * SPB, 256)[0].clone();
    let mid = SPB as usize;
    assert!(close(out(&build(true, 0.0, false, false))[mid], 0.5), "off");
    // From the first sample on: a render does not fade into the dim.
    let dimmed = out(&build(true, 0.25, false, false));
    assert!(close(dimmed[mid], 0.5 + 0.25 * 0.25), "{}", dimmed[mid]);
    assert!(
        close(out(&build(true, 0.25, true, false))[mid], 0.5),
        "mute"
    );
    assert!(
        close(out(&build(true, 0.25, false, true))[mid], 0.75),
        "safe"
    );
    // Nothing soloed: bit for bit the session without a dim gain.
    let bits = |v: Vec<f32>| v.into_iter().map(f32::to_bits).collect::<Vec<_>>();
    assert_eq!(
        bits(out(&build(false, 0.25, false, false))),
        bits(out(&build(false, 0.0, false, false)))
    );

    // Live: the solo switch glides to the dim and back, with no step in the signal.
    let (mut engine, mut handle) = live_engine(512);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &build(false, 0.25, false, false), &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Locate(SPB)).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    assert!(close(run(&mut engine, 512).channel(0)[300], 0.75));
    for (solo, goal) in [(true, 0.5625_f32), (false, 0.75)] {
        handle
            .send(Command::SetTrack {
                track: TrackId(1),
                change: TrackChange::Solo(solo),
            })
            .unwrap();
        let mut last = 1.3125 - goal;
        let mut settled = 0.0;
        for _ in 0..8 {
            let block = run(&mut engine, 512);
            for &s in block.channel(0) {
                assert!((s - last).abs() < 0.01, "a step from {last} to {s}");
                last = s;
            }
            settled = last;
        }
        assert!(close(settled, goal), "{settled}");
    }
}

/// A solo-safe source track is never silenced by another track's
/// solo; its own mute still silences it; the flag also switches live.
#[test]
fn solo_safe_track_is_not_muted_by_another_solo() {
    let build = |safe: bool, mute_safe: bool| {
        let mut desc = SessionDesc::with_master();
        let mut vocal = audio_track(1, 0.5);
        vocal.solo = true;
        let mut click = audio_track(2, 0.25);
        click.solo_safe = safe;
        click.mute = mute_safe;
        desc.tracks.push(vocal);
        desc.tracks.push(click);
        desc.routes.push(to_master(1));
        desc.routes.push(to_master(2));
        desc
    };
    let mid = SPB as usize;
    let level = |desc: &SessionDesc| render(compile(desc, 256), 2 * SPB, 256)[0][mid];
    assert!(close(level(&build(false, false)), 0.5), "implied mute");
    assert!(
        close(level(&build(true, false)), 0.75),
        "solo safe plays on"
    );
    assert!(
        close(level(&build(true, true)), 0.5),
        "its own mute still mutes"
    );

    // Live: the switch reaches a running plan.
    let (mut engine, mut handle) = live_engine(512);
    let mut compiler = SessionCompiler::new();
    let desc = build(false, false);
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Locate(SPB)).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let out = run(&mut engine, 512);
    assert!(close(out.channel(0)[300], 0.5), "{}", out.channel(0)[300]);
    handle
        .send(Command::SetTrack {
            track: TrackId(2),
            change: TrackChange::SoloSafe(true),
        })
        .unwrap();
    let out = run(&mut engine, 512);
    assert!(close(out.channel(0)[300], 0.75), "{}", out.channel(0)[300]);
}

/// A track's MIDI offset moves its clip notes; -20 ms at 44.1 kHz is
/// 882 frames earlier, +20 ms 882 later, the range ends at 100 ms; it also changes live.
#[test]
fn minus_20_ms_offset_moves_note_on_by_882_samples_at_44_1k() {
    const RATE: f64 = 44_100.0;
    let note_ons = |offset_ms: f32| {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&log);
        let insert = InsertDesc::new(
            InsertId(1),
            Arc::new(move || Box::new(NoteLog(Arc::clone(&seen))) as Box<dyn Processor>),
            BusLayout::stereo_instrument(),
        );
        // A note at beat 1 (frame 22 050 at 120 bpm).
        let mut track = instrument_track(1, insert, &[(1.0, 0.25, 100)]);
        track.midi_offset_ms = offset_ms;
        let mut desc = SessionDesc::with_master();
        desc.tracks.push(track);
        desc.routes.push(to_master(1));
        let plan = SessionCompiler::new()
            .compile(
                &desc,
                &TempoMap::constant(RATE, 120.0, TimeSignature::COMMON),
                &PlanConfig {
                    sample_rate: RATE,
                    max_block_frames: 256,
                    mode: ProcessMode::Offline,
                },
            )
            .unwrap();
        let _ = render(plan, 44_100, 256);
        let ons: Vec<i64> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, on, _)| *on)
            .map(|(at, _, _)| *at)
            .collect();
        ons
    };
    assert_eq!(note_ons(0.0), vec![22_050]);
    assert_eq!(note_ons(-20.0), vec![22_050 - 882]);
    assert_eq!(note_ons(20.0), vec![22_050 + 882]);
    assert_eq!(note_ons(300.0), vec![22_050 + 4_410], "clamped to +100 ms");
    assert_eq!(note_ons(f32::NAN), vec![22_050], "non-finite reads 0");
    assert_eq!(midi_offset_frames(-20.0, RATE), -882);

    // Live (48 kHz): -20 ms is 960 frames earlier.
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&log);
    let insert = InsertDesc::new(
        InsertId(1),
        Arc::new(move || Box::new(NoteLog(Arc::clone(&seen))) as Box<dyn Processor>),
        BusLayout::stereo_instrument(),
    );
    let mut desc = SessionDesc::with_master();
    desc.tracks
        .push(instrument_track(1, insert, &[(1.0, 0.25, 100)]));
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let _ = run(&mut engine, 256);
    handle
        .send(Command::SetTrack {
            track: TrackId(1),
            change: TrackChange::MidiOffset(-20.0),
        })
        .unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    for _ in 0..(2 * SPB / 256) {
        let _ = run(&mut engine, 256);
    }
    let ons: Vec<i64> = log
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, on, _)| *on)
        .map(|(at, _, _)| *at)
        .collect();
    assert_eq!(ons, vec![SPB - 960]);
}

#[test]
fn a_bus_is_a_sub_master_with_compensated_latency_and_no_direct_master_path() {
    // A -> bus 3 (100 frames of plug-in latency, fader 0.5) -> master; C -> master directly.
    let build_with = |bus_volume: f32, solo_a: bool, latency: usize| {
        let mut desc = SessionDesc::with_master();
        let mut a = audio_track(1, 0.5);
        a.solo = solo_a;
        desc.tracks.push(a);
        desc.tracks.push(audio_track(2, 0.25));
        let mut bus = TrackDesc::new(TrackId(3), TrackKind::Bus, "Sub");
        bus.volume = bus_volume;
        if latency > 0 {
            bus.inserts.push(InsertDesc::new(
                InsertId(30),
                Arc::new(move || {
                    Box::new(LatencyDelay {
                        lines: [vec![0.0; latency], vec![0.0; latency]],
                        position: 0,
                    })
                }),
                BusLayout::stereo_effect(),
            ));
        }
        desc.tracks.push(bus);
        desc.routes.push(RouteDesc::audio(TrackId(1), TrackId(3)));
        desc.routes.push(to_master(3));
        desc.routes.push(to_master(2));
        desc
    };
    let build = |bus_volume: f32, solo_a: bool| build_with(bus_volume, solo_a, 100);
    let mid = SPB as usize;
    let out = render(compile(&build(0.5, false), 256), 2 * SPB, 256);
    // Through the sub-master's fader, summed with the direct track.
    assert!(close(out[0][mid], 0.5 * 0.5 + 0.25), "{}", out[0][mid]);
    // Compensated: the direct track waits for the bus's latency, so the two arrive together
    // and the render (which removes the session's latency) equals one without the plug-in.
    let plain = render(compile(&build_with(0.5, false, 0), 256), 2 * SPB, 256);
    for k in 0..4_000 {
        assert!(
            close(out[0][k], plain[0][k]),
            "{k}: {} {}",
            out[0][k],
            plain[0][k]
        );
    }
    // No direct master edge from A: the bus fader at 0 leaves only C.
    let out = render(compile(&build(0.0, false), 256), 2 * SPB, 256);
    assert!(close(out[0][mid], 0.25), "{}", out[0][mid]);
    // Soloing A keeps its bus (buses are solo-safe) and mutes C.
    let out = render(compile(&build(0.5, true), 256), 2 * SPB, 256);
    assert!(close(out[0][mid], 0.25), "{}", out[0][mid]);
}

#[test]
fn mono_switch_sums_before_the_fader() {
    let mut desc = SessionDesc::with_master();
    let mut a = TrackDesc::new(TrackId(1), TrackKind::Audio, "A");
    let mut buffer = AudioBuffer::new(2, 4 * SPB as usize);
    buffer.channel_mut(0).fill(0.6);
    buffer.channel_mut(1).fill(0.2);
    a.audio_clips.push(audio_clip(
        0.0,
        2.0,
        Arc::new(MemoryClipSource::new(Arc::new(buffer), SR)),
    ));
    a.mono = true;
    desc.tracks.push(a);
    desc.routes.push(to_master(1));
    let out = render(compile(&desc, 512), SPB, 512);
    let mid = (SPB / 2) as usize;
    assert!(close(out[0][mid], 0.4) && close(out[1][mid], 0.4));
}

#[test]
fn volume_automation_is_sample_accurate() {
    let mut desc = SessionDesc::with_master();
    let mut a = audio_track(1, 0.5);
    a.volume_lane = Some(AutomationLane::from_points([
        AutomationPoint::new(0.0, 0.0),
        AutomationPoint::new(1.0, 1.0),
    ]));
    desc.tracks.push(a);
    desc.routes.push(to_master(1));
    let out = render(compile(&desc, 512), 2 * SPB, 333);
    for k in [1_000usize, 6_000, 12_000, 18_000, 23_000] {
        #[allow(clippy::cast_precision_loss, reason = "test positions")]
        let expected = 0.5 * k as f32 / SPB as f32;
        assert!((out[0][k] - expected).abs() < 1e-4, "{k}: {}", out[0][k]);
    }
    assert!(close(out[0][SPB as usize + 100], 0.5));
}

#[test]
fn automated_vcas_scale_their_members_per_frame_behind_the_static_vca_gain() {
    // Two automated VCAs up the chain and one that holds still (folded into `vca_gain`).
    let mut desc = SessionDesc::with_master();
    let mut a = audio_track(1, 0.5);
    a.vca_gain = 0.5;
    a.vca_lanes = vec![
        AutomationLane::from_points([
            AutomationPoint::new(0.0, 0.0),
            AutomationPoint::new(1.0, 1.0),
        ]),
        AutomationLane::from_points([AutomationPoint::new(0.0, 2.0)]),
        AutomationLane::new(),
    ];
    desc.tracks.push(a);
    desc.routes.push(to_master(1));
    let out = render(compile(&desc, 512), 2 * SPB, 333);
    for k in [1_000usize, 6_000, 12_000, 18_000, 23_000] {
        #[allow(clippy::cast_precision_loss, reason = "test positions")]
        let ramp = k as f32 / SPB as f32;
        let expected = 0.5 * 0.5 * ramp * 2.0;
        assert!((out[0][k] - expected).abs() < 1e-4, "{k}: {}", out[0][k]);
        assert_eq!(out[0][k].to_bits(), out[1][k].to_bits());
    }
    assert!(close(out[0][SPB as usize + 100], 0.5));

    // No VCA lanes (every 1.x project): bit-identical to the static path.
    let mut plain = SessionDesc::with_master();
    let mut b = audio_track(1, 0.5);
    b.vca_gain = 0.5;
    plain.tracks.push(b.clone());
    plain.routes.push(to_master(1));
    let mut empty = plain.clone();
    empty.tracks[1].vca_lanes = vec![AutomationLane::new()];
    let x = render(compile(&plain, 512), SPB, 333);
    let y = render(compile(&empty, 512), SPB, 333);
    assert!(
        x[0].iter()
            .zip(&y[0])
            .all(|(p, q)| p.to_bits() == q.to_bits())
    );
}

#[test]
fn insert_output_is_contained() {
    let mut desc = SessionDesc::with_master();
    let mut a = audio_track(1, 0.5);
    a.inserts.push(InsertDesc {
        id: InsertId(1),
        source: InsertSource::Factory(Arc::new(|| Box::new(NanMaker))),
        layout: BusLayout::stereo_effect(),
        bypass: false,
        param_lanes: Vec::new(),
        mix: 1.0,
        midi_channel: 0,
        midi_out: false,
        idle: crate::session::IdleSkip::NEVER,
    });
    desc.tracks.push(a);
    desc.routes.push(to_master(1));
    let out = render(compile(&desc, 512), SPB, 512);
    assert!(out[0].iter().chain(&out[1]).all(|s| *s == 0.0));
}

#[test]
fn midi_clips_drive_the_first_insert() {
    let ons = Arc::new(AtomicU32::new(0));
    let offs = Arc::new(AtomicU32::new(0));
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(instrument_track(
        1,
        synth_insert(1, &ons, &offs),
        &[(1.0, 1.0, 127), (3.0, 0.5, 64)],
    ));
    desc.routes.push(to_master(1));
    let out = render(compile(&desc, 512), 4 * SPB, 100);
    let spb = SPB as usize;
    assert_eq!(out[0][spb - 1], 0.0);
    assert!(close(out[0][spb], 0.1));
    assert!(close(out[0][2 * spb - 1], 0.1));
    assert_eq!(out[0][2 * spb], 0.0);
    assert!(close(out[0][3 * spb], 0.1 * 64.0 / 127.0));
    assert_eq!(out[0][3 * spb + spb / 2], 0.0);
    assert_eq!(ons.load(Ordering::Relaxed), 2);
    assert_eq!(offs.load(Ordering::Relaxed), 2);
}

/// Records `(timeline sample, value)` of every parameter event.
struct ParamRecorder {
    seen: Arc<std::sync::Mutex<Vec<(i64, f64)>>>,
}

impl Processor for ParamRecorder {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let mut seen = self.seen.lock().unwrap();
        for e in ctx.events_in {
            if let EventBody::Param { value, .. } = e.body {
                seen.push((ctx.transport.position.0 + i64::from(e.frame), value));
            }
        }
        ProcessStatus::Continue
    }
}

fn param_events_for(block: u32) -> Vec<(i64, f64)> {
    stepped_param_events_for(block, 0)
}

/// [`param_events_for`] with the lane on a parameter of `steps` steps.
fn stepped_param_events_for(block: u32, steps: u32) -> Vec<(i64, f64)> {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = Arc::clone(&seen);
    let mut desc = SessionDesc::with_master();
    let mut a = audio_track(1, 0.0);
    let mut insert = InsertDesc::new(
        InsertId(1),
        Arc::new(move || {
            Box::new(ParamRecorder {
                seen: Arc::clone(&recorder),
            })
        }),
        BusLayout::stereo_effect(),
    );
    insert.param_lanes.push(crate::session::ParamLaneDesc {
        param: hyperion_core::ParamId(3),
        lane: AutomationLane::from_points([
            AutomationPoint::new(0.0, 0.0),
            AutomationPoint::new(1.0, 1.0),
        ])
        .with_steps(steps),
    });
    a.inserts.push(insert);
    desc.tracks.push(a);
    desc.routes.push(to_master(1));
    render(compile(&desc, 4096), SPB + 1_000, block);
    seen.lock().unwrap().clone()
}

/// A ramp on a stepped parameter reaches the plug-in only on
/// its steps (`n / steps`), each step once, at the grid point where the ramp rounds to it, the
/// same for every block size.
#[test]
fn a_stepped_parameter_gets_its_lane_on_the_steps() {
    let reference = stepped_param_events_for(4096, 4);
    let values: Vec<f64> = reference.iter().map(|&(_, v)| v).collect();
    assert_eq!(values, [0.0, 0.25, 0.5, 0.75, 1.0]);
    assert!(reference.iter().all(|(pos, _)| pos % PARAM_EVENT_GRID == 0));
    // The step changes where the ramp first rounds to it (x.5 of a step), within one grid.
    for (n, &(pos, _)) in (1i64..).zip(reference.iter().skip(1)) {
        let half = (2 * n - 1) * SPB / 8;
        assert!(
            (pos - half).abs() <= PARAM_EVENT_GRID,
            "step {n} at {pos}, ramp crosses at {half}"
        );
    }
    for block in [1u32, 31, 64, 1000] {
        assert_eq!(
            stepped_param_events_for(block, 4),
            reference,
            "block {block}"
        );
    }
    // A continuous parameter is untouched.
    assert_eq!(stepped_param_events_for(4096, 0), param_events_for(4096));
}

#[test]
fn parameter_automation_uses_an_absolute_grid() {
    let reference = param_events_for(4096);
    // One event per changing grid point in the first beat, plus the final value at beat 1.
    assert_eq!(reference.len(), (SPB / PARAM_EVENT_GRID) as usize + 1);
    assert_eq!(reference[0], (0, 0.0));
    assert!(reference.iter().all(|(pos, _)| pos % PARAM_EVENT_GRID == 0));
    assert_eq!(*reference.last().unwrap(), (SPB, 1.0));
    for block in [1u32, 31, 64, 1000] {
        assert_eq!(param_events_for(block), reference, "block {block}");
    }
}

/// [`param_events_for`] with the lane on an insert of the clip's own chain.
fn clip_chain_param_events_for(block: u32) -> Vec<(i64, f64)> {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = Arc::clone(&seen);
    let mut desc = SessionDesc::with_master();
    let mut a = audio_track(1, 0.25);
    let mut insert = InsertDesc::new(
        InsertId(1),
        Arc::new(move || {
            Box::new(ParamRecorder {
                seen: Arc::clone(&recorder),
            })
        }),
        BusLayout::stereo_effect(),
    );
    insert.param_lanes.push(crate::session::ParamLaneDesc {
        param: hyperion_core::ParamId(3),
        lane: AutomationLane::from_points([
            AutomationPoint::new(0.0, 0.0),
            AutomationPoint::new(1.0, 1.0),
        ]),
    });
    a.clip_chains.push(crate::session::ClipChainDesc {
        clip: 0,
        inserts: vec![insert],
        bypassed: false,
        mix: 1.0,
        input_gain: 1.0,
        output_gain: 1.0,
        slot_lanes: Vec::new(),
    });
    desc.tracks.push(a);
    desc.routes.push(to_master(1));
    render(compile(&desc, 4096), SPB + 1_000, block);
    seen.lock().unwrap().clone()
}

#[test]
fn a_clip_chain_slot_plays_its_automation_like_a_track_insert() {
    // Legacy clip automation: the lane is read at the timeline beat on the same grid.
    let reference = param_events_for(4096);
    for block in [1u32, 31, 64, 1000, 4096] {
        assert_eq!(
            clip_chain_param_events_for(block),
            reference,
            "block {block}"
        );
    }
}

/// A session touching every feature: interpolated clips, a pre-fader send, automation, pan,
/// mono, an insert and a MIDI instrument.
fn rich_session() -> SessionDesc {
    let probe = Arc::new(OffsetProbe::default());
    let ons = Arc::new(AtomicU32::new(0));
    let offs = Arc::new(AtomicU32::new(0));
    let mut desc = SessionDesc::with_master();
    let mut a = TrackDesc::new(TrackId(1), TrackKind::Audio, "A");
    a.audio_clips
        .push(audio_clip(0.25, 3.0, wiggle_source(200_000, 44_100.0)));
    let mut fast = audio_clip(1.5, 2.0, wiggle_source(200_000, 48_000.0));
    fast.params.pitch_semitones = 5.0;
    fast.params.fade.enabled = true;
    fast.params.fade.fade_in_beats = 0.5;
    fast.params.fade.fade_out_beats = 0.25;
    a.audio_clips.push(fast);
    a.pan = -0.3;
    a.volume = 0.8;
    a.pan_lane = Some(AutomationLane::from_points([
        AutomationPoint::new(0.5, -1.0),
        AutomationPoint::new(3.0, 1.0),
    ]));
    a.inserts.push(offset_insert(10, 0.01, &probe));
    let mut b = TrackDesc::new(TrackId(2), TrackKind::Audio, "B");
    b.audio_clips
        .push(audio_clip(0.0, 4.0, wiggle_source(100_000, 96_000.0)));
    b.mono = true;
    b.volume_lane = Some(AutomationLane::from_points([
        AutomationPoint::new(0.0, 1.0),
        AutomationPoint {
            curve: 0.6,
            ..AutomationPoint::new(2.0, 0.1)
        },
        AutomationPoint::new(3.5, 0.9),
    ]));
    let aux = TrackDesc::new(TrackId(3), TrackKind::Aux, "Aux");
    let synth = instrument_track(
        4,
        synth_insert(11, &ons, &offs),
        &[(0.1, 0.7, 100), (1.0, 2.0, 50), (2.5, 0.01, 127)],
    );
    desc.tracks.extend([a, b, aux, synth]);
    desc.routes.extend([
        to_master(1),
        to_master(2),
        to_master(3),
        to_master(4),
        RouteDesc {
            point: SendPoint::Pre,
            gain: 0.7,
            pan: 0.4,
            ..RouteDesc::audio(TrackId(1), TrackId(3))
        },
        RouteDesc {
            gain: 0.3,
            ..RouteDesc::audio(TrackId(4), TrackId(3))
        },
    ]);
    desc
}

#[test]
fn render_is_block_size_independent_and_repeatable() {
    let desc = rich_session();
    let end = 4 * SPB + 123;
    let reference = render(compile(&desc, 4096), end, 4096);
    assert!(reference[0].iter().any(|s| *s != 0.0));
    assert!(reference[1].iter().any(|s| *s != 0.0));
    for block in [1u32, 32, 37, 64, 512, 1000] {
        let out = render(compile(&desc, 4096), end, block);
        for ch in 0..2 {
            let mismatch = reference[ch]
                .iter()
                .zip(&out[ch])
                .position(|(a, b)| a.to_bits() != b.to_bits());
            assert_eq!(mismatch, None, "block {block}, channel {ch}");
        }
    }
    let again = render(compile(&desc, 4096), end, 4096);
    assert_eq!(again, reference);
}

/// One pattern: a synth lane (audio) and a plug-in lane (MIDI) with four quarter notes each.
fn pattern_set() -> Arc<crate::pattern::PatternSetSnapshot> {
    pattern_set_with(4)
}

/// [`pattern_set`] with only the first `plugin_notes` notes on the plug-in lane.
fn pattern_set_with(plugin_notes: usize) -> Arc<crate::pattern::PatternSetSnapshot> {
    use crate::pattern::{
        BuildOptions, LaneDesc, LaneSourceDesc, NoteDesc, PatternDesc, PatternSetDesc,
        PatternSetSnapshot,
    };
    let notes = |midi: i32| -> Vec<NoteDesc> {
        (0..4u32)
            .map(|i| NoteDesc {
                id: i + 1,
                beat: f64::from(i),
                length: 0.5,
                midi,
                ..NoteDesc::default()
            })
            .collect()
    };
    let synth = LaneDesc {
        source: LaneSourceDesc::Synth,
        notes: notes(60),
        ..LaneDesc::default()
    };
    let plugin = LaneDesc {
        source: LaneSourceDesc::Plugin { generator: 1 },
        notes: notes(48).into_iter().take(plugin_notes).collect(),
        ..LaneDesc::default()
    };
    let desc = PatternSetDesc {
        patterns: vec![PatternDesc {
            length_steps: 16,
            lanes: vec![synth, plugin],
            ..PatternDesc::default()
        }],
    };
    Arc::new(PatternSetSnapshot::build(&desc, &BuildOptions::default()).0)
}

fn pattern_session(ons: &Arc<AtomicU32>, offs: &Arc<AtomicU32>) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    desc.patterns = Some(pattern_set());
    let mut t = TrackDesc::new(TrackId(1), TrackKind::Audio, "Pattern");
    t.inserts.push(synth_insert(1, ons, offs));
    t.pattern_clips.push(crate::pattern::PatternClipRef {
        clip_id: 1,
        pattern: 0,
        start_beats: 0.0,
        length_beats: 8.0,
        source_offset_beats: 0.0,
        gain: 1.0,
        muted: false,
    });
    desc.tracks.push(t);
    desc.routes.push(to_master(1));
    desc
}

#[test]
fn pattern_clips_play_through_the_track() {
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let desc = pattern_session(&ons, &offs);
    let end = 9 * SPB;
    let reference = render(compile(&desc, 4096), end, 4096);
    assert!(
        reference[0].iter().any(|s| *s != 0.0),
        "pattern audio missing"
    );
    // Plug-in lane notes reach the first insert: 4 notes per pattern pass, two passes.
    assert_eq!(ons.load(Ordering::Relaxed), 8);
    assert_eq!(offs.load(Ordering::Relaxed), 8);
    for block in [1u32, 37, 64, 1000] {
        let out = render(compile(&desc, 4096), end, block);
        assert_eq!(out, reference, "block {block}");
    }
    // Without the pattern set the clips are ignored.
    let mut plain = desc.clone();
    plain.patterns = None;
    let silent = render(compile(&plain, 4096), end, 512);
    assert!(silent[0].iter().all(|s| *s == 0.0));
}

#[test]
fn a_pattern_set_is_replaced_without_a_new_plan() {
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let desc = pattern_session(&ons, &offs);
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let blocks_per_pass = u32::try_from(4 * SPB / 256).unwrap();
    // One pass of the pattern (4 beats): the plug-in lane's four notes reach the insert.
    for _ in 0..blocks_per_pass {
        run(&mut engine, 256);
    }
    assert_eq!(ons.load(Ordering::Relaxed), 4);
    handle.collect_garbage();

    // The edited set (one note left on the plug-in lane) plays from the next block on: the
    // second pass adds one note. The plan stays, the old set comes back to be freed here.
    handle.send_patterns(pattern_set_with(1)).unwrap();
    for _ in 0..blocks_per_pass {
        run(&mut engine, 256);
    }
    assert_eq!(ons.load(Ordering::Relaxed), 5);
    assert_eq!(offs.load(Ordering::Relaxed), 5);
    assert_eq!(handle.collect_garbage(), 1);
}

#[test]
fn render_reports_progress_and_cancels() {
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(audio_track(1, 0.5));
    desc.routes.push(to_master(1));
    let progress = RenderProgress::new();
    let mut blocks = 0;
    let result = render_offline::<()>(
        compile(&desc, 512),
        &RenderOptions {
            end: 10 * 512,
            ..RenderOptions::default()
        },
        &progress,
        |_| {
            blocks += 1;
            if blocks == 3 {
                progress.cancel();
            }
            Ok(())
        },
    );
    assert!(matches!(
        result,
        Err(crate::render::RenderError::Cancelled { frames_done: 1536 })
    ));
    assert_eq!(progress.total_frames(), 5120);
    assert!((progress.fraction() - 0.3).abs() < 1e-9);

    let progress = RenderProgress::new();
    let stats = render_offline::<()>(
        compile(&desc, 512),
        &RenderOptions {
            start: 100,
            end: 1100,
            ..RenderOptions::default()
        },
        &progress,
        |_| Ok(()),
    )
    .unwrap();
    assert_eq!(stats.frames, 1000);
    assert!((progress.fraction() - 1.0).abs() < 1e-12);
    assert!(matches!(
        render_offline::<()>(
            compile(&desc, 512),
            &RenderOptions::default(),
            &progress,
            |_| Ok(())
        ),
        Err(crate::render::RenderError::InvalidRange)
    ));
}

// ---------------------------------------------------------------------------------------------
// Live engine.

fn live_engine(max_block: u32) -> (Engine, EngineHandle) {
    Engine::new(crate::engine::EngineConfig {
        max_block_frames: max_block,
        ..crate::engine::EngineConfig::default()
    })
}

fn run(engine: &mut Engine, frames: u32) -> AudioBuffer {
    let mut out = AudioBuffer::new(2, frames as usize);
    engine.run_device_block(
        frames,
        AudioView::empty(),
        out.view_mut(),
        StreamTime::default(),
    );
    out
}

fn live_plan(compiler: &SessionCompiler, desc: &SessionDesc, engine: &Engine) -> Box<SessionPlan> {
    compiler
        .compile(desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .unwrap()
}

/// A source whose readers report their serial number (1, 2, ...) when they read.
#[derive(Debug, Default)]
struct CountingSource {
    opened: AtomicU32,
    last_reader: Arc<AtomicU32>,
}

struct CountingReader {
    serial: u32,
    last_reader: Arc<AtomicU32>,
}

impl crate::clip::ClipReader for CountingReader {
    fn info(&self) -> crate::clip::SourceInfo {
        crate::clip::SourceInfo {
            sample_rate: SR,
            channels: 2,
            frames: 1 << 20,
        }
    }

    fn read(&mut self, _position: i64, out: &mut AudioViewMut<'_>) -> crate::clip::ReadStatus {
        self.last_reader.store(self.serial, Ordering::Relaxed);
        out.fill(0.1);
        crate::clip::ReadStatus {
            valid_frames: out.frames(),
            underrun: false,
        }
    }
}

impl ClipSource for CountingSource {
    fn info(&self) -> crate::clip::SourceInfo {
        crate::clip::SourceInfo {
            sample_rate: SR,
            channels: 2,
            frames: 1 << 20,
        }
    }

    fn open(&self) -> Box<dyn crate::clip::ClipReader> {
        let serial = self.opened.fetch_add(1, Ordering::Relaxed) + 1;
        Box::new(CountingReader {
            serial,
            last_reader: Arc::clone(&self.last_reader),
        })
    }
}

#[test]
fn running_clip_readers_move_to_the_new_plan() {
    let source = Arc::new(CountingSource::default());
    let last = Arc::clone(&source.last_reader);
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let mut desc = SessionDesc::with_master();
    let mut a = TrackDesc::new(TrackId(1), TrackKind::Audio, "A");
    let shared: Arc<dyn ClipSource> = source.clone();
    a.audio_clips
        .push(audio_clip(0.0, 16.0, Arc::clone(&shared)));
    desc.tracks.push(a);
    desc.routes.push(to_master(1));

    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    run(&mut engine, 256);
    assert_eq!(last.load(Ordering::Relaxed), 1);

    // Edited clip (shorter), same source: the new plan opened reader 2 but keeps playing
    // reader 1.
    if let Some(clip) = desc
        .tracks
        .get_mut(1)
        .and_then(|t| t.audio_clips.first_mut())
    {
        clip.params.length_beats = 12.0;
    }
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    run(&mut engine, 256);
    assert_eq!(source.opened.load(Ordering::Relaxed), 2);
    assert_eq!(last.load(Ordering::Relaxed), 1);
    assert_eq!(handle.collect_garbage(), 1);

    // A different source gets its own reader.
    let other = Arc::new(CountingSource::default());
    let other_last = Arc::clone(&other.last_reader);
    if let Some(clip) = desc
        .tracks
        .get_mut(1)
        .and_then(|t| t.audio_clips.first_mut())
    {
        clip.source = other as Arc<dyn ClipSource>;
    }
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    last.store(0, Ordering::Relaxed);
    run(&mut engine, 256);
    assert_eq!(other_last.load(Ordering::Relaxed), 1);
    assert_eq!(last.load(Ordering::Relaxed), 0);
}

#[test]
fn inserts_and_track_state_survive_session_updates() {
    let probe = Arc::new(OffsetProbe::default());
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let mut desc = SessionDesc::with_master();
    let mut a = audio_track(1, 0.0);
    a.inserts.push(offset_insert(7, 0.25, &probe));
    desc.tracks.push(a);
    desc.routes.push(to_master(1));

    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    run(&mut engine, 256);
    assert_eq!(probe.instances.load(Ordering::Relaxed), 1);
    assert_eq!(probe.frames.load(Ordering::Relaxed), 256);

    // Same insert id: no new instance, the running one keeps counting.
    if let Some(t) = desc.tracks.get_mut(1) {
        t.volume = 0.5;
    }
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let out = run(&mut engine, 256);
    assert_eq!(probe.instances.load(Ordering::Relaxed), 1);
    assert_eq!(probe.frames.load(Ordering::Relaxed), 512);
    // The fader ramps from 1.0 towards 0.5 (state carried over, not reset).
    assert!(out.channel(0)[0] > 0.25 * 0.5 + 1e-3);
    assert_eq!(handle.collect_garbage(), 1);
    assert_eq!(probe.releases.load(Ordering::Relaxed), 0);

    // New insert id: a fresh instance; the old one is released with the old plan.
    if let Some(t) = desc.tracks.get_mut(1) {
        t.inserts = vec![offset_insert(8, 0.25, &probe)];
    }
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    run(&mut engine, 64);
    assert_eq!(probe.instances.load(Ordering::Relaxed), 2);
    assert_eq!(handle.collect_garbage(), 1);
    assert_eq!(probe.releases.load(Ordering::Relaxed), 1);
}

#[test]
fn the_track_rms_integrates_post_fader_and_reads_without_consuming() {
    let (mut engine, mut handle) = live_engine(512);
    let mut compiler = SessionCompiler::new();
    let mut desc = SessionDesc::with_master();
    let mut track = audio_track(1, 0.5);
    track.volume = 0.5;
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    let plan = live_plan(&compiler, &desc, &engine);
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Locate(SPB)).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    // About 50 ms in: the 300 ms integration is still rising.
    for _ in 0..5 {
        run(&mut engine, 512);
    }
    let early = meters.rms(TrackId(1)).unwrap();
    assert!(early[0] > 0.0 && early[0] < 0.2, "{early:?}");
    // The VU reading at the same point rises faster.
    let early_vu = meters.vu(TrackId(1)).unwrap();
    assert!(early_vu[0] > early[0], "{early_vu:?} {early:?}");
    // 2 s in: a 0.25 DC level (0.5 behind a 0.5 fader) reads its own RMS.
    for _ in 0..186 {
        run(&mut engine, 512);
    }
    let rms = meters.rms(TrackId(1)).unwrap();
    assert!(
        (rms[0] - 0.25).abs() < 0.01 && (rms[1] - 0.25).abs() < 0.01,
        "{rms:?}"
    );
    assert_eq!(meters.rms(TrackId(1)), Some(rms));
    assert_eq!(meters.rms(TrackId(99)), None);
    let vu = meters.vu(TrackId(1)).unwrap();
    assert!((vu[0] - 0.25).abs() < 1e-3, "{vu:?}");
    assert_eq!(meters.vu(TrackId(99)), None);
}

#[test]
fn the_track_short_term_loudness_is_measured_while_read_and_stops_after_the_reads() {
    let (mut engine, mut handle) = live_engine(512);
    let mut compiler = SessionCompiler::new();
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(1), TrackKind::Audio, "A1".to_owned());
    track
        .audio_clips
        .push(audio_clip(0.0, 24.0, wiggle_source(24 * SPB as usize, SR)));
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    let plan = live_plan(&compiler, &desc, &engine);
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    // Nobody read it: nothing measured; the first read asks for it and finds nothing.
    for _ in 0..10 {
        run(&mut engine, 512);
    }
    assert_eq!(meters.short_term_lufs(TrackId(1)), None);
    assert_eq!(meters.short_term_lufs(TrackId(99)), None);
    // Read every block: after 3 s of audio the window is full.
    let mut first = None;
    for block in 0..300 {
        run(&mut engine, 512);
        if let Some(lufs) = meters.short_term_lufs(TrackId(1)) {
            first.get_or_insert(block);
            assert!(lufs.is_finite() && lufs > -60.0 && lufs < 6.0, "{lufs}");
        }
    }
    let first = first.unwrap_or(usize::MAX);
    assert!(
        (280..=282).contains(&first),
        "first reading at block {first}"
    );
    // No more reads: about 5 s later the meter stops and reads nothing again.
    for _ in 0..480 {
        run(&mut engine, 512);
    }
    assert_eq!(meters.short_term_lufs(TrackId(1)), None);
    // A device stop clears the reading at once.
    meters.clear_levels();
    assert_eq!(meters.short_term_lufs(TrackId(1)), None);
}

#[test]
fn the_track_spectrum_shows_a_tone_at_its_bin_and_level_while_read() {
    let (mut engine, mut handle) = live_engine(512);
    let mut compiler = SessionCompiler::new();
    let mut desc = SessionDesc::with_master();
    let frames = 12 * SPB as usize;
    let mut buffer = AudioBuffer::new(2, frames);
    // A 0.5 sine on bin 40 of a 2048-point transform.
    let hz = 40.0 * SR / 2048.0;
    for ch in 0..2 {
        for (i, s) in buffer.channel_mut(ch).iter_mut().enumerate() {
            #[allow(clippy::cast_precision_loss, reason = "test signal")]
            let phase = core::f64::consts::TAU * hz * i as f64 / SR;
            #[allow(clippy::cast_possible_truncation, reason = "test signal")]
            let v = (0.5 * phase.sin()) as f32;
            *s = v;
        }
    }
    let source: Arc<dyn ClipSource> = Arc::new(MemoryClipSource::new(Arc::new(buffer), SR));
    let mut track = TrackDesc::new(TrackId(1), TrackKind::Audio, "A1".to_owned());
    track.audio_clips.push(audio_clip(0.0, 24.0, source));
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    let plan = live_plan(&compiler, &desc, &engine);
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut reader = SpectrumReader::new(2048).unwrap();
    for _ in 0..10 {
        run(&mut engine, 512);
    }
    // Nobody read it yet: nothing tapped.
    assert!(reader.read(&meters, TrackId(1)).is_none());
    assert!(reader.read(&meters, TrackId(99)).is_none());
    for _ in 0..8 {
        run(&mut engine, 512);
    }
    let levels = reader
        .read(&meters, TrackId(1))
        .map(<[f32]>::to_vec)
        .unwrap();
    assert_eq!(levels.len(), 1025);
    let (peak, level) =
        levels.iter().enumerate().fold(
            (0, f32::MIN),
            |best, (i, v)| if *v > best.1 { (i, *v) } else { best },
        );
    assert_eq!(peak, 40);
    let expect = 20.0 * 0.5f32.log10();
    assert!((level - expect).abs() < 0.5, "{level} vs {expect}");
    assert!(levels[200] < level - 60.0, "{}", levels[200]);
}

/// A track routed into a muted bus is silent at the master but its own meter
/// still reads (1.x meters the source track whatever happens downstream).
#[test]
fn a_track_into_a_muted_bus_still_meters_its_own_signal() {
    let (mut engine, mut handle) = live_engine(512);
    let mut compiler = SessionCompiler::new();
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(audio_track(1, 0.5));
    desc.tracks
        .push(TrackDesc::new(TrackId(2), TrackKind::Bus, "Bus 1"));
    desc.routes.push(RouteDesc::audio(TrackId(1), TrackId(2)));
    desc.routes.push(to_master(2));
    let plan = live_plan(&compiler, &desc, &engine);
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Locate(SPB)).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let out = run(&mut engine, 512);
    assert!(close(out.channel(0)[10], 0.5));
    handle
        .send(Command::SetTrack {
            track: TrackId(2),
            change: TrackChange::Mute(true),
        })
        .unwrap();
    for _ in 0..20 {
        run(&mut engine, 512);
    }
    let out = run(&mut engine, 512);
    assert_eq!(
        out.channel(0)[300],
        0.0,
        "the muted bus silences the master"
    );
    let source = meters.level(TrackId(1)).unwrap();
    assert!(source[0] > 0.4, "the source meter reads {source:?}");
}

#[test]
fn the_vca_gain_scales_the_track_behind_its_fader_and_moves_smoothed() {
    let (mut engine, mut handle) = live_engine(512);
    let mut compiler = SessionCompiler::new();
    let mut desc = SessionDesc::with_master();
    let mut track = audio_track(1, 0.5);
    track.vca_gain = 0.5;
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    let plan = live_plan(&compiler, &desc, &engine);
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Locate(SPB)).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let out = run(&mut engine, 512);
    assert!(close(out.channel(0)[10], 0.25));
    // The track meter reads behind the VCA, as the listener hears it.
    let level = meters.level(TrackId(1)).unwrap();
    assert!(level[0] < 0.3);

    handle
        .send(Command::SetTrack {
            track: TrackId(1),
            change: TrackChange::VcaGain(1.0),
        })
        .unwrap();
    let out = run(&mut engine, 512);
    // 5 ms ramp = 240 frames at 48 kHz, both channels alike.
    assert!(out.channel(0)[100] > 0.25 && out.channel(0)[100] < 0.5);
    assert_eq!(out.channel(0)[100].to_bits(), out.channel(1)[100].to_bits());
    assert!(close(out.channel(0)[300], 0.5));

    // A muted VCA (gain 0) silences the member; NaN is no VCA.
    handle
        .send(Command::SetTrack {
            track: TrackId(1),
            change: TrackChange::VcaGain(0.0),
        })
        .unwrap();
    let out = run(&mut engine, 512);
    assert_eq!(out.channel(0)[300], 0.0);
    handle
        .send(Command::SetTrack {
            track: TrackId(1),
            change: TrackChange::VcaGain(f32::NAN),
        })
        .unwrap();
    let out = run(&mut engine, 512);
    assert!(close(out.channel(1)[500], 0.5));
}

#[test]
fn live_track_changes_are_smoothed_and_applied() {
    let (mut engine, mut handle) = live_engine(512);
    let mut compiler = SessionCompiler::new();
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(audio_track(1, 0.5));
    desc.routes.push(to_master(1));
    let plan = live_plan(&compiler, &desc, &engine);
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Locate(SPB)).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let out = run(&mut engine, 512);
    assert!(close(out.channel(0)[10], 0.5));
    let level = meters.level(TrackId(1)).unwrap();
    assert!(level[0] > 0.4 && level[1] > 0.4);

    handle
        .send(Command::SetTrack {
            track: TrackId(1),
            change: TrackChange::Volume(0.0),
        })
        .unwrap();
    let out = run(&mut engine, 512);
    // 5 ms ramp = 240 frames at 48 kHz.
    assert!(out.channel(0)[0] > 0.4);
    assert!(out.channel(0)[100] > 0.0 && out.channel(0)[100] < 0.5);
    assert_eq!(out.channel(0)[300], 0.0);

    handle
        .send(Command::SetTrack {
            track: TrackId(1),
            change: TrackChange::Volume(1.0),
        })
        .unwrap();
    handle
        .send(Command::SetTrack {
            track: TrackId(1),
            change: TrackChange::Mute(true),
        })
        .unwrap();
    let out = run(&mut engine, 512);
    assert!(out.channel(0).iter().all(|s| *s == 0.0));
    handle
        .send(Command::SetTrack {
            track: TrackId(1),
            change: TrackChange::Mute(false),
        })
        .unwrap();
    let out = run(&mut engine, 512);
    assert!(close(out.channel(1)[500], 0.5));
}

#[test]
fn stopping_releases_held_notes() {
    let ons = Arc::new(AtomicU32::new(0));
    let offs = Arc::new(AtomicU32::new(0));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(instrument_track(
        1,
        synth_insert(1, &ons, &offs),
        &[(0.0, 8.0, 100)],
    ));
    desc.routes.push(to_master(1));
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let out = run(&mut engine, 256);
    assert!(out.channel(0)[10] > 0.0);
    handle.transport(TransportCommand::Stop).unwrap();
    let out = run(&mut engine, 256);
    assert_eq!(ons.load(Ordering::Relaxed), 1);
    assert_eq!(offs.load(Ordering::Relaxed), 1);
    assert_eq!(out.channel(0)[0], 0.0);
}

#[test]
fn an_edit_of_one_track_leaves_the_notes_of_the_others_playing() {
    let counters = || (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let ((ons_a, offs_a), (ons_b, offs_b)) = (counters(), counters());
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let mut desc = SessionDesc::with_master();
    for (id, ons, offs) in [(1, &ons_a, &offs_a), (2, &ons_b, &offs_b)] {
        desc.tracks.push(instrument_track(
            id,
            synth_insert(10 + id, ons, offs),
            &[(0.0, 8.0, 100)],
        ));
        desc.routes.push(to_master(id));
    }
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    run(&mut engine, 256);
    let notes = |ons: &AtomicU32, offs: &AtomicU32| {
        (ons.load(Ordering::Relaxed), offs.load(Ordering::Relaxed))
    };
    assert_eq!(notes(&ons_a, &offs_a), (1, 0));
    assert_eq!(notes(&ons_b, &offs_b), (1, 0));

    // A note added later on track 1: track 2's sounding note goes on untouched.
    desc.tracks[1].midi_clips[0].notes.push(MidiNoteDesc {
        start_beats: 12.0,
        length_beats: 1.0,
        key: 64,
        velocity: 100,
        ..MidiNoteDesc::default()
    });
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    run(&mut engine, 256);
    assert_eq!(notes(&ons_b, &offs_b), (1, 0));

    // The same session again (an edit elsewhere in the project): nothing is restruck.
    let before = notes(&ons_a, &offs_a);
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    run(&mut engine, 256);
    assert_eq!(notes(&ons_a, &offs_a), before);
    assert_eq!(notes(&ons_b, &offs_b), (1, 0));
}

#[test]
fn a_note_sounding_through_an_edit_of_its_clip_plays_again_in_the_next_loop_pass() {
    const GS3: usize = 68;
    let ons: Arc<[AtomicU32; 128]> = Arc::new(std::array::from_fn(|_| AtomicU32::new(0)));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let mut desc = SessionDesc::with_master();
    let factory_ons = Arc::clone(&ons);
    let mut insert = synth_insert(11, &Arc::default(), &Arc::default());
    insert.source = InsertSource::Factory(Arc::new(move || {
        Box::new(KeySynth {
            ons: Arc::clone(&factory_ons),
        })
    }));
    let mut track = instrument_track(1, insert, &[]);
    let note = |start_beats, length_beats, key, velocity| MidiNoteDesc {
        start_beats,
        length_beats,
        key,
        velocity,
        ..MidiNoteDesc::default()
    };
    // The EDITORS-PR capture: E4 at 0 (half a beat), G#3 (key 68) at 1.5 (one beat).
    track.midi_clips[0].notes = vec![note(0.0, 0.5, 64, 100), note(1.5, 1.0, 68, 127)];
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle
        .transport(TransportCommand::SetLoop {
            start_beats: 0.0,
            end_beats: 4.0,
        })
        .unwrap();
    handle
        .transport(TransportCommand::SetLoopEnabled(true))
        .unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut played = 0u32;
    let run_to = |engine: &mut Engine, played: &mut u32, beats: f64| {
        let target = (beats * 24_000.0) as u32;
        while *played < target {
            let n = (target - *played).min(256);
            run(engine, n);
            *played += n;
        }
    };
    let gs = || ons[GS3].load(Ordering::Relaxed);

    // G#3 sounds; E4 is moved to F4.
    run_to(&mut engine, &mut played, 2.0);
    assert_eq!(gs(), 1);
    desc.tracks[1].midi_clips[0].notes[0].key = 65;
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    run_to(&mut engine, &mut played, 4.0 + 1.4);
    let before = gs();

    // The next loop pass plays G#3 again.
    run_to(&mut engine, &mut played, 4.0 + 1.6);
    assert_eq!(gs(), before + 1, "G#3 did not start in the next loop pass");
    assert!(ons[65].load(Ordering::Relaxed) >= 1);

    // F4 moved back to E4 while G#3 sounds: the pass after plays it too.
    run_to(&mut engine, &mut played, 4.0 + 2.0);
    desc.tracks[1].midi_clips[0].notes[0].key = 64;
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    run_to(&mut engine, &mut played, 8.0 + 1.4);
    let before = gs();
    run_to(&mut engine, &mut played, 8.0 + 1.6);
    assert_eq!(gs(), before + 1, "G#3 did not start after the move back");

    // Stop, home, play: G#4 plays again.
    handle.transport(TransportCommand::Stop).unwrap();
    handle.transport(TransportCommand::Locate(0)).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let before = gs();
    played = 0;
    run_to(&mut engine, &mut played, 1.6);
    assert_eq!(gs(), before + 1, "G#3 did not start after stop and play");
}

#[test]
fn incompatible_plans_are_rejected() {
    let (mut engine, mut handle) = live_engine(256);
    let compiler = SessionCompiler::new();
    let desc = SessionDesc::with_master();
    let small = compiler
        .compile(&desc, &tempo(), &plan_config(64, ProcessMode::Realtime))
        .unwrap();
    let generation = engine.session().generation();
    handle.send(Command::SetSession(small)).unwrap();
    run(&mut engine, 16);
    assert_eq!(engine.session().generation(), generation);
    assert_eq!(handle.collect_garbage(), 1);
}

#[test]
fn session_swap_moves_the_playhead_with_the_tempo_map() {
    let (mut engine, mut handle) = live_engine(256);
    let compiler = SessionCompiler::new();
    handle
        .transport(TransportCommand::LocateBeats(8.0))
        .unwrap();
    run(&mut engine, 1);
    let beats = engine
        .tempo_map()
        .samples_to_beats(engine.transport().position());
    let slow = TempoMap::constant(SR, 60.0, TimeSignature::COMMON);
    let plan = compiler
        .compile(
            &SessionDesc::with_master(),
            &slow,
            &PlanConfig::for_engine(engine.config()),
        )
        .unwrap();
    handle.send(Command::SetSession(plan)).unwrap();
    run(&mut engine, 1);
    assert_eq!(engine.transport().position(), slow.beats_to_samples(beats));
    assert!((engine.tempo_map().base_bpm() - 60.0).abs() < 1e-12);
}

/// A project tempo change with "Keep positions" on: the playhead keeps
/// its sample and the loop and punch
/// range scale by `new / previous` tempo, in the block the new plan arrives; the default plan
/// (an undo of the tempo step, "Keep positions" off) keeps the beats.
#[test]
fn a_tempo_change_that_keeps_time_keeps_the_playhead_and_scales_the_loop() {
    let (mut engine, mut handle) = live_engine(256);
    let compiler = SessionCompiler::new();
    let previous = engine.tempo_map().base_bpm();
    for command in [
        TransportCommand::LocateBeats(8.0),
        TransportCommand::SetLoop {
            start_beats: 4.0,
            end_beats: 12.0,
        },
        TransportCommand::SetLoopEnabled(true),
        TransportCommand::SetPunch {
            in_beats: 2.0,
            out_beats: 6.0,
        },
        TransportCommand::Play,
    ] {
        handle.transport(command).unwrap();
    }
    run(&mut engine, 1);
    let revision = engine.transport().discontinuity_revision();
    let at = engine.transport().position();
    let next = previous * 0.75;
    let config = PlanConfig::for_engine(engine.config());
    let compile = |bpm: f64| {
        compiler
            .compile(
                &SessionDesc::with_master(),
                &TempoMap::constant(SR, bpm, TimeSignature::COMMON),
                &config,
            )
            .unwrap()
    };
    let mut plan = compile(next);
    plan.set_tempo_follow(TempoFollow::Time);
    handle.send(Command::SetSession(plan)).unwrap();
    // The block the plan arrives in: no frame is rendered yet, so nothing moves on its own.
    let mut out = AudioBuffer::new(2, 0);
    engine.run_device_block(0, AudioView::empty(), out.view_mut(), StreamTime::default());
    let state = engine.transport().state();
    assert_eq!(state.position, at, "the playhead keeps its time");
    let ratio = next / previous;
    // Beats go through whole samples: one sample is under 1e-4 beat here.
    assert!((state.loop_start_beats - 4.0 * ratio).abs() < 1e-4);
    assert!((state.loop_end_beats - 12.0 * ratio).abs() < 1e-4);
    assert!(engine.transport().discontinuity_revision() > revision);
    let map = engine.tempo_map().clone();
    assert_eq!(
        engine.transport().loop_range(&map).map(|(s, _)| s),
        Some(TempoMap::constant(SR, previous, TimeSignature::COMMON).beats_to_samples(4.0)),
        "the loop starts at the same sample"
    );

    // Undo: the previous tempo back with the default plan; the loop keeps its beats.
    let at = engine.transport().position();
    let beats = engine.tempo_map().samples_to_beats(at);
    handle.send(Command::SetSession(compile(previous))).unwrap();
    engine.run_device_block(0, AudioView::empty(), out.view_mut(), StreamTime::default());
    let state = engine.transport().state();
    assert!((state.loop_start_beats - 4.0 * ratio).abs() < 1e-4);
    assert!((state.loop_end_beats - 12.0 * ratio).abs() < 1e-4);
    let back = engine.tempo_map().samples_to_beats(state.position);
    assert!((back - beats).abs() < 1e-3, "the playhead keeps its beat");
}

#[test]
fn metronome_and_count_in_click() {
    let (mut engine, mut handle) = live_engine(4096);
    handle
        .send(Command::SetMetronome {
            enabled: true,
            gain: 1.0,
        })
        .unwrap();
    handle.transport(TransportCommand::SetCountIn(1.0)).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    // Count-in: one beat at 124 bpm (engine default) = trunc(48000*60/124) samples.
    let count_in = (SR * 60.0 / crate::engine::DEFAULT_BPM).trunc() as usize;
    let mut left = Vec::new();
    while left.len() < count_in + 2_000 {
        left.extend_from_slice(run(&mut engine, 4096).channel(0));
    }
    assert!(
        left[1..1_000].iter().any(|s| s.abs() > 0.05),
        "count-in click"
    );
    assert!(left[2_000..count_in].iter().all(|s| *s == 0.0));
    assert!(
        left[count_in + 1..count_in + 1_000]
            .iter()
            .any(|s| s.abs() > 0.05),
        "downbeat click after the count-in"
    );
}

/// The click level follows `Command::SetMetronome::gain` (linear) on the live engine: the
/// first downbeat's peak, in dB against gain 1, equals `20 log10(gain)`; gain 0 is silent.
/// (1.x has no metronome volume; the engine's gain is the hook
/// the app uses, today at 1.0.)
#[test]
fn the_metronome_gain_sets_the_click_level_in_db() {
    let peak_at = |gain: f32| {
        let (mut engine, mut handle) = live_engine(256);
        handle
            .send(Command::SetMetronome {
                enabled: true,
                gain,
            })
            .unwrap();
        handle.transport(TransportCommand::Play).unwrap();
        let mut left = Vec::new();
        while left.len() < 2_048 {
            left.extend_from_slice(run(&mut engine, 256).channel(0));
        }
        left.iter().fold(0.0f32, |m, s| m.max(s.abs()))
    };
    let unity = peak_at(1.0);
    assert!(unity > 0.3, "the downbeat click sounds: {unity}");
    for gain in [0.5f32, 0.25, 0.1, 0.01, 2.0] {
        let measured = 20.0 * f64::from(peak_at(gain) / unity).log10();
        let expected = 20.0 * f64::from(gain).log10();
        eprintln!("metronome gain {gain}: {measured:.4} dB (expected {expected:.4} dB)");
        assert!(
            (measured - expected).abs() < 0.001,
            "gain {gain}: {measured} dB"
        );
    }
    assert!(peak_at(0.0) == 0.0, "gain 0 is silent");
    assert!(peak_at(-1.0) == 0.0, "a negative gain is clamped to 0");
}

/// Free time: with `Command::SetMetronomeAccent(false)` the live
/// engine's downbeat, count-in included, is the plain beat click (0.22 peak, not 0.35); turning
/// the accent back on restores the 1.x downbeat.
#[test]
fn free_time_turns_off_the_downbeat_accent_on_the_live_engine() {
    let first_peaks = |accent: Option<bool>, count_in: bool| {
        let (mut engine, mut handle) = live_engine(256);
        handle
            .send(Command::SetMetronome {
                enabled: true,
                gain: 1.0,
            })
            .unwrap();
        if let Some(accent) = accent {
            handle.send(Command::SetMetronomeAccent(accent)).unwrap();
        }
        if count_in {
            handle.transport(TransportCommand::SetCountIn(1.0)).unwrap();
        }
        handle.transport(TransportCommand::Play).unwrap();
        let count = if count_in {
            (SR * 60.0 / crate::engine::DEFAULT_BPM).trunc() as usize
        } else {
            0
        };
        let mut left = Vec::new();
        while left.len() < count + 2_048 {
            left.extend_from_slice(run(&mut engine, 256).channel(0));
        }
        let peak = |s: &[f32]| s.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        (peak(&left[..1_200]), peak(&left[count..count + 1_200]))
    };
    let (accented, _) = first_peaks(None, false);
    assert!(
        (f64::from(accented) / 0.35 - 1.0).abs() < 0.015,
        "{accented}"
    );
    let (free, _) = first_peaks(Some(false), false);
    assert!((f64::from(free) / 0.22 - 1.0).abs() < 0.015, "{free}");
    let (count_click, song_click) = first_peaks(Some(false), true);
    assert!(
        (f64::from(count_click) / 0.22 - 1.0).abs() < 0.015,
        "{count_click}"
    );
    assert!(
        (f64::from(song_click) / 0.22 - 1.0).abs() < 0.015,
        "{song_click}"
    );
    let (back, _) = first_peaks(Some(true), false);
    assert!(back == accented, "accent on again is the 1.x downbeat");
}

/// Free time in an export: `RenderOptions::metronome_accent_bars` off renders every click
/// of a 4/4 song as the plain beat click (0.22 peak), so the export clicks like playback; the
/// default keeps the 1.x accent on beats 0 and 4.
#[test]
fn a_free_time_export_has_no_accented_click() {
    let map = tempo();
    let beat = |k: f64| usize::try_from(map.beats_to_samples(k)).unwrap();
    let peaks = |accent_bars: bool| {
        let mut left = Vec::new();
        render_offline::<()>(
            compile(&SessionDesc::with_master(), 512),
            &RenderOptions {
                end: map.beats_to_samples(8.0),
                metronome: true,
                metronome_accent_bars: accent_bars,
                ..RenderOptions::default()
            },
            &RenderProgress::new(),
            |view| {
                left.extend_from_slice(view.channel(0));
                Ok(())
            },
        )
        .unwrap();
        (0..8)
            .map(|k| {
                let at = beat(f64::from(k));
                left[at..at + 1_200]
                    .iter()
                    .fold(0.0f32, |m, s| m.max(s.abs()))
            })
            .collect::<Vec<f32>>()
    };
    let near = |peak: f32, level: f64| (f64::from(peak) / level - 1.0).abs() < 0.015;
    let accented = peaks(true);
    assert!(RenderOptions::default().metronome_accent_bars);
    for (k, peak) in accented.iter().enumerate() {
        let level = if k % 4 == 0 { 0.35 } else { 0.22 };
        assert!(near(*peak, level), "accented beat {k}: {peak}");
    }
    let free = peaks(false);
    for (k, peak) in free.iter().enumerate() {
        assert!(near(*peak, 0.22), "free-time beat {k}: {peak}");
    }
}

// ---------------------------------------------------------------------------------------------
// Hosted lane instruments.

/// The lane instrument of the plug-in lane of [`pattern_set`] (generator 1): a gate synth
/// whose note counters are `ons` / `offs`; `created` counts the instances the engine made.
fn lane_instrument(
    ons: &Arc<AtomicU32>,
    offs: &Arc<AtomicU32>,
    created: &Arc<AtomicU32>,
    gain: f32,
) -> crate::session::LaneInstrumentDesc {
    let InsertSource::Factory(inner) = synth_insert(0, ons, offs).source else {
        unreachable!("synth_insert builds a factory");
    };
    let created = Arc::clone(created);
    crate::session::LaneInstrumentDesc {
        id: InsertId(900),
        generator: 1,
        factory: Arc::new(move || {
            created.fetch_add(1, Ordering::Relaxed);
            inner()
        }),
        instance: None,
        layout: BusLayout::stereo_instrument(),
        gain,
        wake: None,
        mpe: None,
    }
}

/// [`pattern_session`] without the track insert and with the lane instrument hosted.
fn hosted_session(
    ons: &Arc<AtomicU32>,
    offs: &Arc<AtomicU32>,
    created: &Arc<AtomicU32>,
    gain: f32,
) -> SessionDesc {
    let unused = Arc::new(AtomicU32::new(0));
    let mut desc = pattern_session(&unused, &unused);
    desc.tracks[1].inserts.clear();
    desc.tracks[1]
        .lane_instruments
        .push(lane_instrument(ons, offs, created, gain));
    desc
}

#[test]
fn a_hosted_lane_instrument_plays_inside_the_pattern_player() {
    let counter = || Arc::new(AtomicU32::new(0));
    let (ons, offs, created) = (counter(), counter(), counter());
    let end = 9 * SPB;

    // The lane's notes reach the hosted instrument: 4 notes per pattern pass, two passes.
    let desc = hosted_session(&ons, &offs, &created, 1.0);
    let reference = render(compile(&desc, 4096), end, 4096);
    assert_eq!(created.load(Ordering::Relaxed), 1);
    assert_eq!(ons.load(Ordering::Relaxed), 8);
    assert_eq!(offs.load(Ordering::Relaxed), 8);
    for block in [1u32, 37, 64, 1000] {
        let out = render(compile(&desc, 4096), end, block);
        assert_eq!(out, reference, "block {block}");
    }

    // Its sound is in the mix, scaled by the host gain: the part it adds on top of the synth
    // lane halves with the gain.
    let part = |gain: f32| {
        let with = render(
            compile(&hosted_session(&ons, &offs, &created, gain), 4096),
            end,
            512,
        );
        let without = render(
            compile(&hosted_session(&ons, &offs, &created, 0.0), 4096),
            end,
            512,
        );
        with[0]
            .iter()
            .zip(&without[0])
            .map(|(a, b)| a - b)
            .collect::<Vec<f32>>()
    };
    let (full, half) = (part(1.0), part(0.5));
    assert!(
        full.iter().any(|s| s.abs() > 0.01),
        "the instrument is silent"
    );
    for (a, b) in full.iter().zip(&half) {
        // The mix is not exactly linear; the last digits also depend on the processor.
        assert!((a * 0.5 - b).abs() < 2e-5, "{a} {b}");
    }

    // The hosted lane's MIDI does not reach the track's inserts any more.
    let (insert_ons, insert_offs) = (counter(), counter());
    let mut both = pattern_session(&insert_ons, &insert_offs);
    both.tracks[1]
        .lane_instruments
        .push(lane_instrument(&ons, &offs, &created, 1.0));
    ons.store(0, Ordering::Relaxed);
    let _ = render(compile(&both, 4096), end, 512);
    assert_eq!(ons.load(Ordering::Relaxed), 8);
    assert_eq!(insert_ons.load(Ordering::Relaxed), 0);

    // A lane instrument shares the id space of the inserts.
    let mut clash = both.clone();
    clash.tracks[1].lane_instruments[0].id = InsertId(1);
    let error = SessionCompiler::new()
        .compile(&clash, &tempo(), &plan_config(512, ProcessMode::Offline))
        .err();
    assert!(matches!(
        error,
        Some(CompileError::DuplicateInsert(InsertId(1)))
    ));
}

#[test]
fn a_hosted_lane_instrument_survives_a_plan_swap() {
    let counter = || Arc::new(AtomicU32::new(0));
    let (ons, offs, created) = (counter(), counter(), counter());
    let desc = hosted_session(&ons, &offs, &created, 1.0);
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    run(&mut engine, 256);
    assert_eq!(
        (created.load(Ordering::Relaxed), ons.load(Ordering::Relaxed)),
        (1, 1)
    );

    // A new plan while the first note sounds: the running instrument moves over, no second
    // instance is made and the note is neither cut nor started again.
    let mut edited = desc.clone();
    edited.tracks[1].volume = 0.5;
    let plan = live_plan(&compiler, &edited, &engine);
    assert_eq!(created.load(Ordering::Relaxed), 1);
    handle.send_session(&mut compiler, plan).unwrap();
    let out = run(&mut engine, 256);
    assert!(out.channel(0).iter().any(|s| s.abs() > 0.01));
    assert_eq!(
        (ons.load(Ordering::Relaxed), offs.load(Ordering::Relaxed)),
        (1, 0)
    );
    // The rest of the note and its end arrive at the same instance.
    for _ in 0..60 {
        run(&mut engine, 256);
    }
    assert_eq!(offs.load(Ordering::Relaxed), 1);
    handle.collect_garbage();
    assert_eq!(created.load(Ordering::Relaxed), 1);
}

// ---------------------------------------------------------------------------------------------
// Clip effect chains.

fn chained_session(probe: &Arc<OffsetProbe>, bypassed: bool) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut t = audio_track(1, 0.25);
    // A second clip without a chain, two beats after the first one ends.
    t.audio_clips
        .push(audio_clip(10.0, 2.0, dc_source(0.25, 4 * SPB as usize)));
    t.clip_chains.push(crate::session::ClipChainDesc {
        clip: 0,
        inserts: vec![offset_insert(50, 0.5, probe)],
        bypassed,
        mix: 1.0,
        input_gain: 1.0,
        output_gain: 1.0,
        slot_lanes: Vec::new(),
    });
    desc.tracks.push(t);
    desc.routes.push(to_master(1));
    desc
}

#[test]
fn a_clip_chain_processes_its_clip_and_its_tail() {
    let probe = Arc::new(OffsetProbe::default());
    let end = 12 * SPB;
    let out = render(compile(&chained_session(&probe, false), 4096), end, 512);
    let plain = render(compile(&chained_session(&probe, true), 4096), end, 512);
    // One instance for the chained render; the bypassed chain creates nothing.
    assert_eq!(probe.instances.load(Ordering::Relaxed), 1);
    // Inside the first clip the chain's offset is on top of the clip. Behind the clip the
    // chain keeps processing silence for six seconds (twelve beats here, past the end of
    // this render): its offset alone is on top of the gap and of the second clip.
    let at = |beats: i64| usize::try_from(beats * SPB + 100).unwrap();
    assert!((out[0][at(2)] - plain[0][at(2)]).abs() > 0.1);
    assert_eq!(plain[0][at(9)], 0.0);
    assert!(plain[0][at(11)] != 0.0);
    let tail = out[0][at(9)];
    assert!(tail.abs() > 0.1);
    assert!(close(out[0][at(11)] - plain[0][at(11)], tail));
    // The chain ran from the clip's start to the end of the render, clip and tail.
    let frames = probe.frames.load(Ordering::Relaxed);
    assert!(
        (end..=end + 512).contains(&i64::try_from(frames).unwrap()),
        "{frames}"
    );
    for block in [1u32, 37, 1000] {
        let other = render(compile(&chained_session(&probe, false), 4096), end, block);
        assert_eq!(other, out, "block {block}");
    }

    // A chain insert shares the id space of the track inserts.
    let mut clash = chained_session(&probe, false);
    clash.tracks[1].inserts.push(offset_insert(50, 0.1, &probe));
    let error = SessionCompiler::new()
        .compile(&clash, &tempo(), &plan_config(512, ProcessMode::Offline))
        .err();
    assert!(matches!(
        error,
        Some(CompileError::DuplicateInsert(InsertId(50)))
    ));
}

#[test]
fn a_clip_chain_processor_survives_a_plan_swap() {
    let probe = Arc::new(OffsetProbe::default());
    let desc = chained_session(&probe, false);
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    run(&mut engine, 256);
    assert_eq!(probe.instances.load(Ordering::Relaxed), 1);
    assert_eq!(probe.frames.load(Ordering::Relaxed), 256);

    let mut edited = desc.clone();
    edited.tracks[1].volume = 0.5;
    let plan = live_plan(&compiler, &edited, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    run(&mut engine, 256);
    // The same instance keeps running in the new plan and nothing was released.
    assert_eq!(probe.instances.load(Ordering::Relaxed), 1);
    assert_eq!(probe.frames.load(Ordering::Relaxed), 512);
    handle.collect_garbage();
    assert_eq!(probe.releases.load(Ordering::Relaxed), 0);
}

/// Swaps `before` for `after` on a live engine and checks that the instances of `probes` go on:
/// nothing is made anew or released, and each still processes.
fn chains_go_on(before: &SessionDesc, after: &SessionDesc, playing: bool, probes: &[&OffsetProbe]) {
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, before, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    if playing {
        handle.transport(TransportCommand::Play).unwrap();
    }
    run(&mut engine, 256);
    let plan = live_plan(&compiler, after, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    run(&mut engine, 256);
    if !playing {
        handle.transport(TransportCommand::Play).unwrap();
    }
    let frames: Vec<u64> = probes
        .iter()
        .map(|p| p.frames.load(Ordering::Relaxed))
        .collect();
    run(&mut engine, 256);
    for (k, probe) in probes.iter().enumerate() {
        assert_eq!(
            probe.frames.load(Ordering::Relaxed),
            frames[k] + 256,
            "chain {k} does not run (playing: {playing})"
        );
        assert_eq!(probe.instances.load(Ordering::Relaxed), 1, "chain {k}");
    }
    handle.collect_garbage();
    for (k, probe) in probes.iter().enumerate() {
        assert_eq!(probe.releases.load(Ordering::Relaxed), 0, "chain {k}");
    }
}

/// An audio clip on track `track` with an effect of its own.
fn clip_with_effect(track: &mut TrackDesc, insert: InsertDesc) {
    track
        .audio_clips
        .push(audio_clip(0.0, 8.0, dc_source(0.25, 20 * 24_000)));
    track.clip_chains.push(crate::session::ClipChainDesc {
        clip: track.audio_clips.len() - 1,
        inserts: vec![insert],
        bypassed: false,
        mix: 1.0,
        input_gain: 1.0,
        output_gain: 1.0,
        slot_lanes: Vec::new(),
    });
}

/// A clip moved to another track keeps its running effect: also when its old track goes, and
/// when two clips change places.
#[test]
fn a_clip_chain_goes_on_when_its_clip_moves_to_another_track() {
    let tracks = |on_first: &[InsertDesc], on_second: &[InsertDesc], first: bool| {
        let mut desc = SessionDesc::with_master();
        for (id, inserts) in [(1, on_first), (2, on_second)] {
            if id == 1 && !first {
                continue;
            }
            let mut track = TrackDesc::new(TrackId(id), TrackKind::Audio, "Track");
            for insert in inserts {
                clip_with_effect(&mut track, insert.clone());
            }
            desc.tracks.push(track);
            desc.routes.push(to_master(id));
        }
        desc
    };
    for playing in [true, false] {
        // Moved, with the old track still there and with it deleted.
        for keep in [true, false] {
            let probe = Arc::new(OffsetProbe::default());
            let effect = [offset_insert(50, 0.5, &probe)];
            chains_go_on(
                &tracks(&effect, &[], true),
                &tracks(&[], &effect, keep),
                playing,
                &[&probe],
            );
        }
        let (a, b) = (
            Arc::new(OffsetProbe::default()),
            Arc::new(OffsetProbe::default()),
        );
        let (one, two) = ([offset_insert(50, 0.5, &a)], [offset_insert(51, 0.25, &b)]);
        chains_go_on(
            &tracks(&one, &two, true),
            &tracks(&two, &one, true),
            playing,
            &[&a, &b],
        );
    }
}

/// The effect of a moved clip is heard from the first block of the new plan on.
#[test]
fn a_moved_clips_effect_is_heard() {
    let probe = Arc::new(OffsetProbe::default());
    let session = |home: u64| {
        let mut desc = SessionDesc::with_master();
        for id in [1, 2] {
            let mut track = TrackDesc::new(TrackId(id), TrackKind::Audio, "Track");
            if id == home {
                clip_with_effect(&mut track, offset_insert(50, 0.5, &probe));
            }
            desc.tracks.push(track);
            desc.routes.push(to_master(id));
        }
        desc
    };
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &session(1), &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut level = 0.0;
    for _ in 0..20 {
        level = run(&mut engine, 256).channel(0)[255];
    }
    let plan = live_plan(&compiler, &session(2), &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let mut moved = 0.0;
    for _ in 0..20 {
        moved = run(&mut engine, 256).channel(0)[255];
    }
    assert!(level > 0.4);
    assert!(
        close(moved, level),
        "{moved} after the move, {level} before"
    );
}

/// The same for the effects of MIDI clips and of a pattern's mixer channel, and for a lane
/// instrument inside the pattern.
#[test]
fn midi_and_pattern_chains_go_on_when_they_move_to_another_track() {
    let swapped = |desc: &SessionDesc, keep: bool| {
        let mut moved = desc.clone();
        let track = moved.tracks[1].clone();
        let old = TrackDesc::new(track.id, track.kind, "Old");
        let mut new = track;
        new.id = TrackId(77);
        moved.tracks[1] = new;
        moved.routes.push(to_master(77));
        if keep {
            moved.tracks.push(old);
        } else {
            moved.routes.retain(|r| r.source != old.id);
        }
        moved
    };
    for playing in [true, false] {
        for keep in [true, false] {
            let (a, b) = (
                Arc::new(OffsetProbe::default()),
                Arc::new(OffsetProbe::default()),
            );
            let mut desc = midi_chained_session(&a, &b);
            desc.tracks[1].midi_clips[0].start_beats = 0.0;
            chains_go_on(&desc, &swapped(&desc, keep), playing, &[&a]);
            // (Its clip does not play here; the engine that released it at its end is gone.)
            assert_eq!(b.instances.load(Ordering::Relaxed), 1);

            let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
            let probe = Arc::new(OffsetProbe::default());
            let mut desc = pattern_session(&ons, &offs);
            desc.tracks[1]
                .pattern_chains
                .push(crate::session::PatternChainDesc {
                    pattern: 0,
                    channel: 0,
                    inserts: vec![offset_insert(70, 0.5, &probe)],
                    bypassed: false,
                    mix: 1.0,
                    input_gain: 1.0,
                    output_gain: 1.0,
                    slot_lanes: Vec::new(),
                    keys: Vec::new(),
                });
            chains_go_on(&desc, &swapped(&desc, keep), playing, &[&probe]);
        }
    }
}

/// A lane instrument whose pattern clip moved to another track plays there with the same
/// instance, and the note that sounded on the old track does not hang.
#[test]
fn a_lane_instrument_goes_on_when_its_pattern_moves_to_another_track() {
    let counter = || Arc::new(AtomicU32::new(0));
    let (ons, offs, created) = (counter(), counter(), counter());
    let desc = hosted_session(&ons, &offs, &created, 1.0);
    let mut moved = desc.clone();
    let from = moved.tracks[1].id;
    moved.tracks[1].id = TrackId(77);
    for route in moved.routes.iter_mut().filter(|r| r.source == from) {
        route.source = TrackId(77);
    }
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    run(&mut engine, 256);
    let before = ons.load(Ordering::Relaxed);
    assert!(before > 0);
    let plan = live_plan(&compiler, &moved, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    // On to the pattern's next notes.
    for _ in 0..u32::try_from(3 * SPB / 256).unwrap() {
        run(&mut engine, 256);
    }
    assert_eq!(created.load(Ordering::Relaxed), 1);
    assert!(ons.load(Ordering::Relaxed) > before, "the lane is silent");
}

/// A plan swap does not cut the delayed dry signal of a blending clip chain whose plug-in
/// reports latency: neither the dry copy of a slot that blends by its own amount nor the dry
/// copy of the chain. (Legacy has no plan swap: its delay lines live as long as the chain.)
#[test]
fn a_plan_swap_keeps_the_delayed_dry_signal_of_a_clip_chain() {
    const LATENCY: usize = 100;
    // (slot mix, chain mix): the slot blends, then the chain blends.
    for (slot_mix, chain_mix) in [(0.5f32, 1.0f32), (1.0, 0.5)] {
        let mut desc = SessionDesc::with_master();
        let mut t = audio_track(1, 0.25);
        t.clip_chains.push(crate::session::ClipChainDesc {
            clip: 0,
            inserts: vec![InsertDesc {
                id: InsertId(50),
                source: InsertSource::Factory(Arc::new(|| {
                    Box::new(LatencyDelay {
                        lines: [vec![0.0; LATENCY], vec![0.0; LATENCY]],
                        position: 0,
                    })
                })),
                layout: BusLayout::stereo_effect(),
                bypass: false,
                param_lanes: Vec::new(),
                mix: slot_mix,
                midi_channel: 0,
                midi_out: false,
                idle: crate::session::IdleSkip::NEVER,
            }],
            bypassed: false,
            mix: chain_mix,
            input_gain: 1.0,
            output_gain: 1.0,
            slot_lanes: Vec::new(),
        });
        desc.tracks.push(t);
        desc.routes.push(to_master(1));

        let (mut engine, mut handle) = live_engine(256);
        let mut compiler = SessionCompiler::new();
        let plan = live_plan(&compiler, &desc, &engine);
        handle.send_session(&mut compiler, plan).unwrap();
        handle.transport(TransportCommand::Play).unwrap();
        let mut heard = Vec::new();
        for _ in 0..4 {
            heard.extend_from_slice(run(&mut engine, 256).channel(0));
        }
        // The same session again: a new plan takes over between two blocks.
        let plan = live_plan(&compiler, &desc, &engine);
        handle.send_session(&mut compiler, plan).unwrap();
        for _ in 0..4 {
            heard.extend_from_slice(run(&mut engine, 256).channel(0));
        }
        // Once the plug-in's delay has filled, wet and dry are the same constant signal.
        let steady = heard[512];
        assert!(steady > 0.01, "{steady}");
        let lowest = heard[512..].iter().fold(f32::MAX, |acc, s| acc.min(*s));
        let short = heard[512..]
            .iter()
            .filter(|s| (**s - steady).abs() > 1e-6)
            .count();
        assert!(
            short == 0,
            "slot mix {slot_mix}, chain mix {chain_mix}: {short} frames off the steady {steady}, \
             lowest {lowest} ({:.2} dB)",
            20.0 * (lowest / steady).log10()
        );
    }
}

// ---------------------------------------------------------------------------------------------
// MIDI clip effect chains.

fn midi_chain(
    clip: usize,
    id: u64,
    offset: f32,
    gain: f32,
    probe: &Arc<OffsetProbe>,
) -> crate::session::ClipChainDesc {
    crate::session::ClipChainDesc {
        clip,
        inserts: vec![offset_insert(id, offset, probe)],
        bypassed: false,
        mix: 1.0,
        input_gain: 1.0,
        output_gain: gain,
        slot_lanes: Vec::new(),
    }
}

/// An instrument track with a chained clip at beats 2..4 (one full-velocity note in its first
/// beat) and a second chained clip at beats 5..6.
fn midi_chained_session(first: &Arc<OffsetProbe>, second: &Arc<OffsetProbe>) -> SessionDesc {
    let counter = || Arc::new(AtomicU32::new(0));
    let mut desc = SessionDesc::with_master();
    let mut t = TrackDesc::new(TrackId(1), TrackKind::Instrument, "I1".to_owned());
    t.inserts.push(synth_insert(1, &counter(), &counter()));
    t.midi_clips.push(MidiClipDesc {
        id: 1,
        start_beats: 2.0,
        length_beats: 2.0,
        notes: vec![MidiNoteDesc {
            start_beats: 0.0,
            length_beats: 1.0,
            key: 60,
            velocity: 127,
            ..MidiNoteDesc::default()
        }],
        ..MidiClipDesc::default()
    });
    t.midi_clips.push(MidiClipDesc {
        id: 2,
        start_beats: 5.0,
        length_beats: 1.0,
        ..MidiClipDesc::default()
    });
    t.midi_clip_chains.push(midi_chain(0, 60, 0.5, 0.5, first));
    t.midi_clip_chains
        .push(midi_chain(1, 61, 0.125, 1.0, second));
    desc.tracks.push(t);
    desc.routes.push(to_master(1));
    desc
}

#[test]
fn a_midi_clip_chain_processes_the_instrument_while_its_clip_plays() {
    let (first, second) = (
        Arc::new(OffsetProbe::default()),
        Arc::new(OffsetProbe::default()),
    );
    // The tail is six seconds: twelve beats at 120 bpm.
    let end = 20 * SPB;
    let out = render(
        compile(&midi_chained_session(&first, &second), 4096),
        end,
        512,
    );
    let at = |beats: i64| out[0][usize::try_from(beats * SPB + 100).unwrap()];
    assert_eq!(at(1), 0.0);
    // Behind the instrument: (note + offset) * output gain, not offset * gain + note.
    assert!(close(at(2), (0.1 + 0.5) * 0.5), "{}", at(2));
    assert!(close(at(3), 0.25), "{}", at(3));
    // No chained clip plays at beat 4: the chain of the clip that ended last keeps running.
    assert!(close(at(4), 0.25), "{}", at(4));
    // The second clip plays: its chain alone.
    assert!(close(at(5), 0.125), "{}", at(5));
    // Afterwards the second clip ended last; its tail lasts six seconds and then stops.
    assert!(close(at(6), 0.125), "{}", at(6));
    assert!(close(at(17), 0.125), "{}", at(17));
    assert_eq!(at(18), 0.0);
    assert_eq!(first.instances.load(Ordering::Relaxed), 1);
    let frames =
        |probe: &Arc<OffsetProbe>| i64::try_from(probe.frames.load(Ordering::Relaxed)).unwrap();
    assert_eq!(frames(&first), 3 * SPB);
    assert_eq!(frames(&second), 13 * SPB);

    for block in [37u32, 1000] {
        let other = render(
            compile(&midi_chained_session(&first, &second), 4096),
            end,
            block,
        );
        assert_eq!(other, out, "block {block}");
    }

    // A bypassed chain and the chain of a muted clip create nothing and do nothing.
    let quiet = Arc::new(OffsetProbe::default());
    let mut off = midi_chained_session(&quiet, &quiet);
    off.tracks[1].midi_clip_chains[0].bypassed = true;
    off.tracks[1].midi_clips[1].muted = true;
    let plain = render(compile(&off, 4096), end, 512);
    assert_eq!(quiet.instances.load(Ordering::Relaxed), 0);
    assert!(close(
        plain[0][usize::try_from(2 * SPB + 100).unwrap()],
        0.1
    ));
    assert_eq!(plain[0][usize::try_from(5 * SPB + 100).unwrap()], 0.0);

    // A chain insert shares the id space of the track inserts.
    let mut clash = midi_chained_session(&first, &second);
    clash.tracks[1].midi_clip_chains[1].inserts[0].id = InsertId(1);
    let error = SessionCompiler::new()
        .compile(&clash, &tempo(), &plan_config(512, ProcessMode::Offline))
        .err();
    assert!(matches!(
        error,
        Some(CompileError::DuplicateInsert(InsertId(1)))
    ));
}

#[test]
fn a_midi_clip_chain_processor_survives_a_plan_swap() {
    let (first, second) = (
        Arc::new(OffsetProbe::default()),
        Arc::new(OffsetProbe::default()),
    );
    let mut desc = midi_chained_session(&first, &second);
    desc.tracks[1].midi_clips[0].start_beats = 0.0;
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    run(&mut engine, 256);
    assert_eq!(first.frames.load(Ordering::Relaxed), 256);

    let mut edited = desc.clone();
    edited.tracks[1].volume = 0.5;
    let plan = live_plan(&compiler, &edited, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    run(&mut engine, 256);
    assert_eq!(first.instances.load(Ordering::Relaxed), 1);
    assert_eq!(second.instances.load(Ordering::Relaxed), 1);
    assert_eq!(first.frames.load(Ordering::Relaxed), 512);
    handle.collect_garbage();
    assert_eq!(first.releases.load(Ordering::Relaxed), 0);
}

#[test]
fn a_lent_lane_instrument_goes_home_after_the_render() {
    let counter = || Arc::new(AtomicU32::new(0));
    let (ons, offs, created) = (counter(), counter(), counter());
    let mut desc = hosted_session(&ons, &offs, &created, 1.0);
    let InsertSource::Factory(make) = synth_insert(0, &ons, &offs).source else {
        unreachable!("synth_insert builds a factory");
    };
    let instance = InsertInstance::new(make());
    desc.tracks[1].lane_instruments[0].instance = Some(instance.clone());
    let out = render(compile(&desc, 4096), 2 * SPB, 512);
    assert!(out[0].iter().any(|s| s.abs() > 0.01));
    // The lent instrument played (the factory was not used) and came back.
    assert_eq!(created.load(Ordering::Relaxed), 0);
    assert!(ons.load(Ordering::Relaxed) > 0);
    assert!(instance.is_home());

    // An instance that is not there cannot be compiled in.
    let _held = instance.take();
    let error = SessionCompiler::new()
        .compile(&desc, &tempo(), &plan_config(512, ProcessMode::Offline))
        .err();
    assert!(matches!(
        error,
        Some(CompileError::InstanceMissing(InsertId(900)))
    ));
}

/// A hosted (lent) lane instrument runs every block, also long after its last note; a stock
/// lane instrument sleeps after two seconds of silence.
#[test]
fn a_hosted_lane_instrument_never_sleeps_and_a_stock_one_does() {
    /// Silent, counting its process calls.
    struct Calls(Arc<AtomicU32>);
    impl Processor for Calls {
        fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
            Ok(())
        }
        fn process(&mut self, _: &mut ProcessContext<'_, '_>) -> ProcessStatus {
            self.0.fetch_add(1, Ordering::Relaxed);
            ProcessStatus::Continue
        }
    }
    let counter = || Arc::new(AtomicU32::new(0));
    let (ons, offs, created) = (counter(), counter(), counter());
    // Far past the two pattern passes: more than two seconds of silence at the end.
    let (end, block) = (20 * SPB, 512u32);
    let blocks = u32::try_from((end + i64::from(block) - 1) / i64::from(block)).unwrap();

    let stock_calls = counter();
    let mut stock = hosted_session(&ons, &offs, &created, 1.0);
    let calls = Arc::clone(&stock_calls);
    stock.tracks[1].lane_instruments[0].factory =
        Arc::new(move || Box::new(Calls(Arc::clone(&calls))));
    let _ = render(compile(&stock, 4096), end, block);
    let stock_calls = stock_calls.load(Ordering::Relaxed);
    assert!(
        stock_calls > 0 && stock_calls < blocks,
        "{stock_calls} of {blocks}"
    );

    let hosted_calls = counter();
    let mut hosted = hosted_session(&ons, &offs, &created, 1.0);
    hosted.tracks[1].lane_instruments[0].instance = Some(InsertInstance::new(Box::new(Calls(
        Arc::clone(&hosted_calls),
    ))));
    let _ = render(compile(&hosted, 4096), end, block);
    // At least once per block (the player may split a block at pattern boundaries).
    let hosted_calls = hosted_calls.load(Ordering::Relaxed);
    assert!(hosted_calls >= blocks, "{hosted_calls} of {blocks}");
}

// ---------------------------------------------------------------------------------------------
// MIDI FX chain.

#[test]
fn the_midi_fx_chain_rewrites_the_instruments_midi() {
    use hyperion_midi::midifx::{MidiFxChain, UnitType};
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(instrument_track(
        1,
        synth_insert(1, &ons, &offs),
        &[(1.0, 1.0, 127)],
    ));
    desc.routes.push(to_master(1));
    let plain = render(compile(&desc, 512), 3 * SPB, 100);
    let at = |out: &[Vec<f32>; 2], beats: i64| out[0][usize::try_from(beats * SPB + 100).unwrap()];
    assert!(close(at(&plain, 1), 0.1));

    // A velocity unit with a fixed value of 64 in front of the instrument.
    let (mut chain, processor) = MidiFxChain::new();
    chain.set_type(0, UnitType::Velocity);
    chain.set_param(0, 5, 64.0);
    let fx = crate::session::MidiFxInstance::new(processor);
    desc.tracks[1].midi_fx = Some(fx.clone());
    let out = render(compile(&desc, 512), 3 * SPB, 100);
    assert_eq!(at(&out, 0), 0.0);
    assert!(close(at(&out, 1), 0.1 * 64.0 / 127.0), "{}", at(&out, 1));
    assert_eq!(at(&out, 2), 0.0);
    // The render gave the processor back; it can be lent again.
    assert!(fx.is_home());
    for block in [37u32, 512] {
        let other = render(compile(&desc, 512), 3 * SPB, block);
        assert_eq!(other, out, "block {block}");
    }

    // Live: the running processor moves to the next plan of the same chain.
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    run(&mut engine, 256);
    assert!(!fx.is_home());
    let before = ons.load(Ordering::Relaxed);
    let mut edited = desc.clone();
    edited.tracks[1].volume = 0.5;
    let plan = live_plan(&compiler, &edited, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    for _ in 0..(SPB / 256 + 4) {
        run(&mut engine, 256);
    }
    handle.collect_garbage();
    assert!(!fx.is_home());
    // The note of beat 1 went through the chain in the second plan.
    assert_eq!(ons.load(Ordering::Relaxed), before + 1);
    // Without the chain in the session the processor comes home.
    edited.tracks[1].midi_fx = None;
    let plan = live_plan(&compiler, &edited, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    run(&mut engine, 256);
    handle.collect_garbage();
    assert!(fx.is_home());
}

// ---------------------------------------------------------------------------------------------
// Auxiliary output taps (multi-output instruments).

/// An instrument with two auxiliary outputs: stereo (0.25, or a ramp of the timeline position)
/// and mono (0.5). Its main output is 0.1.
struct AuxSynth {
    ramp: bool,
}

fn aux_synth_layout() -> BusLayout {
    BusLayout {
        inputs: Vec::new(),
        outputs: vec![
            BusInfo::main("Output", ChannelLayout::Stereo),
            BusInfo::aux("Out 2", ChannelLayout::Stereo),
            BusInfo::aux("Out 3", ChannelLayout::Mono),
        ],
    }
}

impl Processor for AuxSynth {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        ctx.main.fill(0.1);
        let start = ctx.transport.position.0;
        let ramp = self.ramp;
        if let Some(stereo) = ctx.aux_outputs.get_mut(0) {
            for ch in 0..stereo.num_channels() {
                for (i, s) in stereo.channel_mut(ch).iter_mut().enumerate() {
                    *s = if ramp {
                        ((start + i as i64).rem_euclid(1000)) as f32 / 1000.0
                    } else {
                        0.25
                    };
                }
            }
        }
        if let Some(mono) = ctx.aux_outputs.get_mut(1) {
            mono.fill(0.5);
        }
        ProcessStatus::Continue
    }
}

/// Delays its input by `frames` and reports that as latency.
struct LatencyDelay {
    lines: [Vec<f32>; 2],
    position: usize,
}

impl Processor for LatencyDelay {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let length = self.lines[0].len();
        let frames = ctx.main.frames();
        for (ch, line) in self.lines.iter_mut().enumerate() {
            let mut position = self.position;
            for s in ctx.main.channel_mut(ch).iter_mut() {
                core::mem::swap(s, &mut line[position]);
                position = (position + 1) % length;
            }
        }
        self.position = (self.position + frames) % length;
        ProcessStatus::Continue
    }

    fn latency_frames(&self) -> u32 {
        self.lines[0].len() as u32
    }
}

/// Reports an absurd latency.
struct Endless;

impl Processor for Endless {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, _ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        ProcessStatus::Continue
    }

    fn latency_frames(&self) -> u32 {
        u32::MAX
    }
}

/// A plug-in that reports nonsense costs a bounded delay line, not all the memory: as a track
/// insert, in a clip's chain and when it announces the change while it runs.
#[test]
fn an_absurd_latency_is_bounded() {
    let endless = |id| InsertDesc {
        id: InsertId(id),
        source: InsertSource::Factory(Arc::new(|| Box::new(Endless))),
        layout: BusLayout::stereo_effect(),
        bypass: false,
        param_lanes: Vec::new(),
        mix: 1.0,
        midi_channel: 0,
        midi_out: false,
        idle: crate::session::IdleSkip::NEVER,
    };
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(1), TrackKind::Audio, "Track");
    track.inserts.push(endless(1));
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    let mut compiler = SessionCompiler::new();
    let config = plan_config(512, ProcessMode::Offline);
    let plan = compiler.compile(&desc, &tempo(), &config).unwrap();
    assert_eq!(plan.latency_frames(), MAX_INSERT_LATENCY);
    assert!(!compiler.set_insert_latency(InsertId(1), u32::MAX - 1));
}

/// master ← bus 2 (taps the stereo output of the instrument on track 1) and bus 3 (taps `bus`).
fn aux_session(ramp: bool, bus: u16) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut synth = TrackDesc::new(TrackId(1), TrackKind::Instrument, "Synth");
    synth.inserts.push(InsertDesc {
        id: InsertId(1),
        source: InsertSource::Factory(Arc::new(move || Box::new(AuxSynth { ramp }))),
        layout: aux_synth_layout(),
        bypass: false,
        param_lanes: Vec::new(),
        mix: 1.0,
        midi_channel: 0,
        midi_out: false,
        idle: crate::session::IdleSkip::NEVER,
    });
    desc.tracks.push(synth);
    for (id, bus) in [(2u64, 1u16), (3, bus)] {
        let mut channel = TrackDesc::new(TrackId(id), TrackKind::Bus, format!("Out {bus}"));
        channel.aux_output_tap = Some(crate::session::AuxOutputTap {
            source: TrackId(1),
            bus,
        });
        desc.tracks.push(channel);
        desc.routes.push(to_master(id));
    }
    desc
}

#[test]
fn a_track_taps_an_auxiliary_output_of_an_instrument() {
    // Stereo bus 0.25 and mono bus 0.5 (on both sides) arrive at the master; the instrument's
    // own track is not routed anywhere, so its main output is not heard.
    let desc = aux_session(false, 2);
    let out = render(compile(&desc, 512), 4_000, 512);
    assert!(close(out[0][2_000], 0.75) && close(out[1][2_000], 0.75));

    // The tapping channel's fader applies; the instrument's mute does not.
    let mut edited = desc.clone();
    edited.tracks[2].volume = 0.5;
    edited.tracks[1].mute = true;
    let out = render(compile(&edited, 512), 4_000, 512);
    assert!(close(out[0][2_000], 0.125 + 0.5), "{}", out[0][2_000]);

    // With the instrument's track routed to the master its main output joins.
    let mut routed = desc.clone();
    routed.routes.push(to_master(1));
    let out = render(compile(&routed, 512), 4_000, 512);
    assert!(close(out[0][2_000], 0.85), "{}", out[0][2_000]);

    // A bus the instrument does not have is silent.
    let out = render(compile(&aux_session(false, 7), 512), 4_000, 512);
    assert!(close(out[0][2_000], 0.25), "{}", out[0][2_000]);

    // A tap is a dependency: the instrument's track cannot be fed by its own tap.
    let mut cycle = desc.clone();
    cycle.routes.push(RouteDesc::audio(TrackId(2), TrackId(1)));
    let error = SessionCompiler::new()
        .compile(&cycle, &tempo(), &plan_config(512, ProcessMode::Offline))
        .err();
    assert!(matches!(error, Some(CompileError::Cycle(_))), "{error:?}");
}

#[test]
fn a_tapped_output_stays_aligned_behind_a_latent_insert() {
    let end = 6_000;
    let reference = render(compile(&aux_session(true, 2), 512), end, 512);
    // The ramp of the timeline position, plus the mono bus.
    assert!(
        close(reference[0][2_345], 0.345 + 0.5),
        "{}",
        reference[0][2_345]
    );

    // An insert with 64 frames of latency behind the instrument: the tapped bus leaves the
    // instrument in front of it, and still lines up with the timeline.
    let mut latent = aux_session(true, 2);
    latent.tracks[1].inserts.push(InsertDesc {
        id: InsertId(2),
        source: InsertSource::Factory(Arc::new(|| {
            Box::new(LatencyDelay {
                lines: [vec![0.0; 64], vec![0.0; 64]],
                position: 0,
            })
        })),
        layout: BusLayout::stereo_effect(),
        bypass: false,
        param_lanes: Vec::new(),
        mix: 1.0,
        midi_channel: 0,
        midi_out: false,
        idle: crate::session::IdleSkip::NEVER,
    });
    latent.routes.push(to_master(1));
    let mut routed = aux_session(true, 2);
    routed.routes.push(to_master(1));
    let reference = render(compile(&routed, 512), end, 512);
    for block in [512u32, 37] {
        let out = render(compile(&latent, 512), end, block);
        for frame in [100usize, 2_345, 5_000] {
            assert!(
                close(out[0][frame], reference[0][frame]),
                "block {block}, frame {frame}: {} against {}",
                out[0][frame],
                reference[0][frame]
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Live MIDI input.

fn live_note(track: u64, on: bool, host_time_ns: u64) -> crate::engine::LiveMidiEvent {
    crate::engine::LiveMidiEvent {
        track: TrackId(track),
        body: if on {
            EventBody::NoteOn {
                channel: 0,
                key: 60,
                velocity: 1.0,
                note_id: -1,
                tuning: 0.0,
            }
        } else {
            EventBody::NoteOff {
                channel: 0,
                key: 60,
                velocity: 0.0,
                note_id: -1,
            }
        },
        host_time_ns,
        port: 0,
    }
}

#[test]
fn live_midi_plays_the_tracks_instrument() {
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut desc = SessionDesc::with_master();
    desc.tracks
        .push(instrument_track(1, synth_insert(1, &ons, &offs), &[]));
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let mut sender = handle.take_live_midi_sender().unwrap();
    // Every call hands out another sender into the same queue (typing keys, preview, ports).
    let mut second = handle.live_midi_sender();
    assert!(handle.take_live_midi_sender().is_some());

    // The transport is stopped: the instrument still plays what arrives.
    assert!(run(&mut engine, 256).channel(0).iter().all(|s| *s == 0.0));
    assert!(sender.send(live_note(1, true, 0)));
    // An event for a track that is not there is dropped.
    assert!(sender.send(live_note(9, true, 0)));
    let out = run(&mut engine, 256);
    assert!(close(out.channel(0)[0], 0.1) && close(out.channel(0)[255], 0.1));
    assert_eq!(ons.load(Ordering::Relaxed), 1);
    let out = run(&mut engine, 256);
    assert!(close(out.channel(0)[128], 0.1));
    // The second sender ends the note the first one started.
    assert!(second.send(live_note(1, false, 0)));
    let out = run(&mut engine, 256);
    assert_eq!(out.channel(0)[0], 0.0);
    assert_eq!(offs.load(Ordering::Relaxed), 1);
}

/// Which keys are held now (note-on sets, note-off or choke clears), in event order.
struct HeldSynth {
    held: Arc<[AtomicBool; 128]>,
    ons: Arc<[AtomicU32; 128]>,
}

impl Processor for HeldSynth {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for e in ctx.events_in.iter() {
            match e.body {
                EventBody::NoteOn { key, velocity, .. } if velocity > 0.0 => {
                    self.held[usize::from(key & 0x7f)].store(true, Ordering::Relaxed);
                    self.ons[usize::from(key & 0x7f)].fetch_add(1, Ordering::Relaxed);
                }
                EventBody::NoteOn { key, .. }
                | EventBody::NoteOff { key, .. }
                | EventBody::NoteChoke { key, .. } => {
                    self.held[usize::from(key & 0x7f)].store(false, Ordering::Relaxed);
                }
                _ => {}
            }
        }
        ProcessStatus::Continue
    }
}

/// 1.x: at a loop wrap the clip's notes
/// are released, but neither the clip's new onset on the same frame nor a key the player holds
/// live on the same track is cut.
#[test]
fn a_loop_wrap_keeps_a_same_frame_clip_onset_and_a_held_live_key() {
    loop_wrap_keeps_the_onset_and_the_live_key(None);
}

/// 1.x (a clip-FX instrument render): the same with an effect
/// chain on the looping MIDI clip. 2.0 renders the track's instrument once and the clip's
/// chain processes its output, so the wrap's release still spares the same-frame onset and
/// the live key, and the chain keeps running across the wrap.
#[test]
fn a_loop_wrap_with_a_midi_clip_chain_keeps_the_clip_onset_and_the_live_key() {
    let probe = Arc::new(OffsetProbe::default());
    loop_wrap_keeps_the_onset_and_the_live_key(Some(&probe));
    assert_eq!(probe.instances.load(Ordering::Relaxed), 1);
    // The chain processed every frame up to 4.5 beats.
    assert_eq!(
        probe.frames.load(Ordering::Relaxed),
        u64::try_from(SPB * 9 / 2).unwrap()
    );
}

/// [`a_loop_wrap_keeps_a_same_frame_clip_onset_and_a_held_live_key`], with an effect chain
/// (`chain`) on the clip when given.
fn loop_wrap_keeps_the_onset_and_the_live_key(chain: Option<&Arc<OffsetProbe>>) {
    let held: Arc<[AtomicBool; 128]> = Arc::new(std::array::from_fn(|_| AtomicBool::new(false)));
    let ons: Arc<[AtomicU32; 128]> = Arc::new(std::array::from_fn(|_| AtomicU32::new(0)));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let mut desc = SessionDesc::with_master();
    let (h, o) = (Arc::clone(&held), Arc::clone(&ons));
    let mut insert = synth_insert(11, &Arc::default(), &Arc::default());
    insert.source = InsertSource::Factory(Arc::new(move || {
        Box::new(HeldSynth {
            held: Arc::clone(&h),
            ons: Arc::clone(&o),
        })
    }));
    let mut track = instrument_track(1, insert, &[]);
    // C4 fills the whole loop: it ends and starts again on the wrap frame.
    track.midi_clips[0].notes = vec![MidiNoteDesc {
        start_beats: 0.0,
        length_beats: 4.0,
        key: 60,
        velocity: 100,
        ..MidiNoteDesc::default()
    }];
    if let Some(probe) = chain {
        track
            .midi_clip_chains
            .push(midi_chain(0, 12, 0.25, 1.0, probe));
    }
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle
        .transport(TransportCommand::SetLoop {
            start_beats: 0.0,
            end_beats: 4.0,
        })
        .unwrap();
    handle
        .transport(TransportCommand::SetLoopEnabled(true))
        .unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut sender = handle.take_live_midi_sender().unwrap();
    let mut played = 0u32;
    let mut run_to = |engine: &mut Engine, beats: f64| {
        let target = (beats * 24_000.0) as u32;
        while played < target {
            let n = (target - played).min(256);
            run(engine, n);
            played += n;
        }
    };
    run_to(&mut engine, 2.0);
    assert!(held[60].load(Ordering::Relaxed), "the clip note sounds");
    // C5 held live from the middle of the pass.
    let mut key = live_note(1, true, 0);
    if let EventBody::NoteOn { key: k, .. } = &mut key.body {
        *k = 72;
    }
    assert!(sender.send(key));
    run_to(&mut engine, 3.0);
    assert!(held[72].load(Ordering::Relaxed), "the live key sounds");
    // Past the wrap.
    run_to(&mut engine, 4.5);
    assert_eq!(
        ons[60].load(Ordering::Relaxed),
        2,
        "the clip note started again"
    );
    assert!(
        held[60].load(Ordering::Relaxed),
        "the wrap's release did not cut the clip's onset on the same frame"
    );
    assert!(
        held[72].load(Ordering::Relaxed),
        "the wrap's release did not cut the key held live"
    );
}

/// A delayed live note (Chord Pads strum, arpeggio step) sounds on its frame across blocks; a
/// cancel drops a tag's pending note-ons and ends its notes.
#[test]
fn delayed_live_midi_plays_on_its_frame_and_a_cancel_ends_the_tag() {
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut desc = SessionDesc::with_master();
    desc.tracks
        .push(instrument_track(1, synth_insert(1, &ons, &offs), &[]));
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let mut sender = handle.take_live_midi_sender().unwrap();

    // Queued together before block 0: on 300 frames later, off 700 frames later.
    assert!(sender.send_delayed(live_note(1, true, 0), 300, 1));
    assert!(sender.send_delayed(live_note(1, false, 0), 700, 1));
    let mut left = Vec::new();
    for _ in 0..4 {
        left.extend_from_slice(run(&mut engine, 256).channel(0));
    }
    let sounding: Vec<usize> = (0..left.len()).filter(|&i| left[i] != 0.0).collect();
    assert_eq!(sounding.first(), Some(&300));
    assert_eq!(sounding.last(), Some(&699));
    assert_eq!(sounding.len(), 400);
    assert!(close(left[300], 0.1));

    // A strum released before its second note: that note never starts, the first one ends at
    // the start of the next block.
    assert!(sender.send_delayed(live_note(1, true, 0), 10, 2));
    assert!(sender.send_delayed(live_note(1, false, 0), 5_000, 2));
    let late_on = crate::engine::LiveMidiEvent {
        body: EventBody::NoteOn {
            channel: 0,
            key: 64,
            velocity: 1.0,
            note_id: -1,
            tuning: 0.0,
        },
        ..live_note(1, true, 0)
    };
    assert!(sender.send_delayed(late_on, 600, 2));
    assert!(close(run(&mut engine, 256).channel(0)[100], 0.1));
    assert!(sender.cancel_delayed(TrackId(1), 2));
    let out = run(&mut engine, 256);
    assert!(out.channel(0).iter().all(|s| *s == 0.0));
    for _ in 0..30 {
        assert!(run(&mut engine, 256).channel(0).iter().all(|s| *s == 0.0));
    }
    assert_eq!(ons.load(Ordering::Relaxed), 2);
    assert_eq!(offs.load(Ordering::Relaxed), 2);
}

/// 1.x: an input cancel drops the stale pending performance events.
/// Several delayed live notes wait for their frames; none queued before the cancel sounds. A
/// cancel of their tag drops them (another tag's pending note still plays on its frame); a new
/// project drops every pending delayed note, checked or not, and the checked notes of the old
/// project still in the queue, while a note of the new project plays.
#[test]
fn a_cancel_drops_every_pending_live_note_queued_before_it() {
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut desc = SessionDesc::with_master();
    desc.tracks
        .push(instrument_track(1, synth_insert(1, &ons, &offs), &[]));
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let shared = Arc::clone(handle.shared());
    let mut sender = handle.take_live_midi_sender().unwrap();
    let key_on = |key: u8| crate::engine::LiveMidiEvent {
        body: EventBody::NoteOn {
            channel: 0,
            key,
            velocity: 1.0,
            note_id: -1,
            tuning: 0.0,
        },
        ..live_note(1, true, 0)
    };
    let play = |engine: &mut Engine, blocks: usize| {
        let mut left = Vec::new();
        for _ in 0..blocks {
            left.extend_from_slice(run(engine, 256).channel(0));
        }
        left
    };

    // A strum of three notes on tag 5 and one note on tag 6, all after block 0.
    assert!(sender.send_delayed(key_on(60), 300, 5));
    assert!(sender.send_delayed(key_on(64), 600, 5));
    assert!(sender.send_delayed(key_on(67), 900, 5));
    assert!(sender.send_delayed(key_on(72), 1_000, 6));
    assert!(play(&mut engine, 1).iter().all(|s| *s == 0.0));
    assert!(sender.cancel_delayed(TrackId(1), 5));
    // Frames 256..1280: only tag 6 sounds, from frame 1000.
    let left = play(&mut engine, 4);
    let sounding: Vec<usize> = (0..left.len()).filter(|&i| left[i] != 0.0).collect();
    assert_eq!(sounding.first(), Some(&(1_000 - 256)));
    assert_eq!(sounding.len(), 1_280 - 1_000);
    assert_eq!(
        ons.load(Ordering::Relaxed),
        1,
        "a cancelled strum note sounded"
    );
    assert!(sender.send(live_note(1, false, 0)));
    assert!(play(&mut engine, 1).iter().all(|s| *s == 0.0));
    assert_eq!(offs.load(Ordering::Relaxed), 1);

    // Pending in the engine when the project changes: an unchecked and a checked note.
    let epoch = shared.project_epoch();
    assert!(sender.send_delayed(key_on(60), 300, 7));
    assert!(sender.send_delayed_checked(key_on(64), 400, 8, epoch));
    assert!(play(&mut engine, 1).iter().all(|s| *s == 0.0));
    // Still in the queue when it changes: checked notes of the old project, delayed and now.
    assert!(sender.send_delayed_checked(key_on(67), 10, 9, epoch));
    assert!(sender.send_checked(key_on(69), epoch));
    let fresh = shared.begin_project();
    assert!(
        play(&mut engine, 8).iter().all(|s| *s == 0.0),
        "a note of the closed project sounded"
    );
    assert_eq!(ons.load(Ordering::Relaxed), 1);

    // The track itself still plays a note of the new project.
    assert!(sender.send_checked(key_on(60), fresh));
    assert!(close(play(&mut engine, 1)[0], 0.1));
    assert_eq!(ons.load(Ordering::Relaxed), 2);
}

/// 1.x: "All notes off" sends a note-off for every note the chain
/// holds, so an instrument that ignores CC 123 stops too; the ledger survives a plan swap and
/// is empty afterwards.
#[test]
fn all_notes_off_ends_the_held_notes_of_an_instrument_that_ignores_cc_123() {
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut desc = SessionDesc::with_master();
    desc.tracks
        .push(instrument_track(1, synth_insert(1, &ons, &offs), &[]));
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let mut sender = handle.take_live_midi_sender().unwrap();
    let all_notes_off = |handle: &mut EngineHandle| {
        handle
            .send(Command::SetTrack {
                track: TrackId(1),
                change: TrackChange::AllNotesOff,
            })
            .unwrap();
    };

    assert!(sender.send(live_note(1, true, 0)));
    let out = run(&mut engine, 256);
    assert!(close(out.channel(0)[255], 0.1));
    // A session update in between: the held note is still known.
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let out = run(&mut engine, 256);
    handle.collect_garbage();
    assert!(close(out.channel(0)[255], 0.1));
    assert_eq!(offs.load(Ordering::Relaxed), 0);

    all_notes_off(&mut handle);
    let out = run(&mut engine, 256);
    assert!(out.channel(0).iter().all(|s| *s == 0.0));
    assert_eq!(offs.load(Ordering::Relaxed), 1);

    // Nothing is held any more: the next one sends controllers only.
    all_notes_off(&mut handle);
    run(&mut engine, 256);
    assert_eq!(offs.load(Ordering::Relaxed), 1);
    assert_eq!(ons.load(Ordering::Relaxed), 1);
}

#[test]
fn live_events_that_do_not_fit_are_dropped_and_counted() {
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut desc = SessionDesc::with_master();
    desc.tracks
        .push(instrument_track(1, synth_insert(1, &ons, &offs), &[]));
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let mut sender = handle.take_live_midi_sender().unwrap();
    let dropped = |handle: &EngineHandle| handle.shared().dropped_live_midi.load(Ordering::Relaxed);

    // 300 events for one track in one block: its inbox takes 256 of them.
    for _ in 0..300 {
        assert!(sender.send(live_note(1, true, 0)));
    }
    // Events for a track that is not there are no loss.
    assert!(sender.send(live_note(9, true, 0)));
    run(&mut engine, 256);
    assert_eq!(dropped(&handle), 44);
    assert_eq!(ons.load(Ordering::Relaxed), 256);

    // The input queue is full: the sender says so and the event is counted.
    let mut refused = 0u64;
    for _ in 0..crate::engine::LIVE_MIDI_CAPACITY + 10 {
        refused += u64::from(!sender.send(live_note(9, true, 0)));
    }
    assert!(refused >= 10, "{refused}");
    assert_eq!(dropped(&handle), 44 + refused);
}

#[test]
fn a_time_stamped_live_event_keeps_its_place_in_the_block() {
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut desc = SessionDesc::with_master();
    desc.tracks
        .push(instrument_track(1, synth_insert(1, &ons, &offs), &[]));
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let mut sender = handle.take_live_midi_sender().unwrap();
    // Periods of 256 frames at 48 kHz, stamped with a host clock.
    let period_ns = 256 * 1_000_000_000 / 48_000;
    let block = |engine: &mut Engine, index: u64| {
        let mut out = AudioBuffer::new(2, 256);
        engine.run_device_block(
            256,
            AudioView::empty(),
            out.view_mut(),
            StreamTime {
                sample_position: index * 256,
                host_time_ns: 1_000_000 + index * period_ns,
                discontinuity: false,
            },
        );
        out
    };
    block(&mut engine, 0);
    // A key pressed 100 frames into the first period sounds 100 frames into the second.
    let pressed = 1_000_000 + 100 * 1_000_000_000 / 48_000 + 1_000;
    assert!(sender.send(live_note(1, true, pressed)));
    let out = block(&mut engine, 1);
    assert_eq!(out.channel(0)[99], 0.0);
    assert!(close(out.channel(0)[100], 0.1), "{}", out.channel(0)[100]);
}

/// Logs the notes that reach the instrument: (timeline frame, on, key).
struct NoteLog(Arc<std::sync::Mutex<Vec<(i64, bool, u8)>>>);

impl Processor for NoteLog {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let position = ctx.transport.position.0;
        for e in ctx.events_in {
            let at = position + i64::from(e.frame);
            match e.body {
                EventBody::NoteOn { key, .. } => self.0.lock().unwrap().push((at, true, key)),
                EventBody::NoteOff { key, .. } => self.0.lock().unwrap().push((at, false, key)),
                _ => {}
            }
        }
        ProcessStatus::Continue
    }
}

/// 1.x: the block's MIDI is the playback releases, then the
/// scheduled clip notes, then the live events, each at its frame; a live event joins behind
/// the clip events of its frame.
#[test]
fn live_events_join_behind_the_clip_events_of_their_frame() {
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&log);
    let insert = InsertDesc::new(
        InsertId(1),
        Arc::new(move || Box::new(NoteLog(Arc::clone(&seen))) as Box<dyn Processor>),
        BusLayout::stereo_instrument(),
    );
    // Key 60 for half a beat, then key 62: at frame 12 000 one note ends and the next starts.
    let mut track = instrument_track(1, insert, &[(0.0, 0.5, 100), (0.5, 0.5, 100)]);
    track.midi_clips[0].notes[1].key = 62;
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let mut sender = handle.take_live_midi_sender().unwrap();
    handle.transport(TransportCommand::Play).unwrap();

    // Periods of 256 frames at 48 kHz, stamped with a host clock. Frame 12 000 is frame 224
    // of period 46; a key pressed at frame `f` of a period sounds at frame `f` of the next.
    let period_ns = 256 * 1_000_000_000 / 48_000;
    let stamp = |period: u64, frame: u64| {
        1_000_000 + period * period_ns + frame * 1_000_000_000 / 48_000 + 1_000
    };
    let live = |key: u8, host_time_ns: u64| crate::engine::LiveMidiEvent {
        track: TrackId(1),
        body: EventBody::NoteOn {
            channel: 0,
            key,
            velocity: 1.0,
            note_id: -1,
            tuning: 0.0,
        },
        host_time_ns,
        port: 0,
    };
    let mut out = AudioBuffer::new(2, 256);
    for period in 0..48u64 {
        if period == 46 {
            // Played during period 45: one frame before the clip's events, on their frame
            // and one frame behind them. Sent out of order: the frame decides, not the queue.
            assert!(sender.send(live(72, stamp(45, 224))));
            assert!(sender.send(live(71, stamp(45, 223))));
            assert!(sender.send(live(73, stamp(45, 225))));
        }
        engine.run_device_block(
            256,
            AudioView::empty(),
            out.view_mut(),
            StreamTime {
                sample_position: period * 256,
                host_time_ns: 1_000_000 + period * period_ns,
                discontinuity: false,
            },
        );
    }
    let log = log.lock().unwrap().clone();
    assert_eq!(
        log,
        vec![
            (0, true, 60),
            (11_999, true, 71),
            (12_000, false, 60),
            (12_000, true, 62),
            (12_000, true, 72),
            (12_001, true, 73),
        ]
    );
}

// ---------------------------------------------------------------------------------------------
// Input mixer and input monitoring.

#[test]
fn a_monitoring_track_hears_the_input_through_the_input_mixer() {
    use crate::input::{InputStripChange, InputStripDesc, input_mixer};
    let probe = Arc::new(OffsetProbe::default());
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(1), TrackKind::Audio, "Mic");
    track.input_monitor = Some(crate::session::InputMonitor {
        left: 1,
        right: None,
    });
    // The input passes the track's inserts like any other signal of the track.
    track.inserts.push(offset_insert(5, 0.0, &probe));
    track.volume = 0.5;
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();

    let mut input = AudioBuffer::new(2, 256);
    input.channel_mut(0).fill(0.9);
    input.channel_mut(1).fill(0.2);
    let block = |engine: &mut Engine| {
        let mut out = AudioBuffer::new(2, 256);
        engine.run_device_block(256, input.view(), out.view_mut(), StreamTime::default());
        out
    };
    // Without an input mixer the raw input channel 1 is heard on both sides, through the fader
    // (which is still gliding to its level in the first blocks).
    for _ in 0..40 {
        block(&mut engine);
    }
    let out = block(&mut engine);
    assert!(close(out.channel(0)[255], 0.1) && close(out.channel(1)[255], 0.1));
    assert!(probe.frames.load(Ordering::Relaxed) > 0);

    // With a strip of gain 2 on that channel the monitored level doubles.
    let strips = [InputStripDesc {
        gain: 2.0,
        ..InputStripDesc::mono(7, 1)
    }];
    let (mixer, meters) = input_mixer(&strips, 2, SR, 256);
    handle.send(Command::SetInputMixer(Some(mixer))).unwrap();
    let out = block(&mut engine);
    assert!(close(out.channel(0)[255], 0.2), "{}", out.channel(0)[255]);
    let level = meters.level(7).unwrap();
    assert!(close(level[0], 0.2) && close(level[1], 0.4), "{level:?}");

    // A live mute of the strip silences the monitor.
    handle
        .send(Command::SetInputStrip {
            strip: 7,
            change: InputStripChange::Mute(true),
        })
        .unwrap();
    block(&mut engine);
    let out = block(&mut engine);
    assert_eq!(out.channel(0)[255], 0.0);

    // Monitor off silences what the track hears, also in a mixer built again.
    for change in [
        InputStripChange::Mute(false),
        InputStripChange::Monitor(false),
    ] {
        handle
            .send(Command::SetInputStrip { strip: 7, change })
            .unwrap();
    }
    block(&mut engine);
    let out = block(&mut engine);
    assert_eq!(out.channel(0)[255], 0.0);
    let (rebuilt, _) = input_mixer(&strips, 2, SR, 256);
    handle.send(Command::SetInputMixer(Some(rebuilt))).unwrap();
    let out = block(&mut engine);
    assert_eq!(out.channel(0)[255], 0.0);
    handle
        .send(Command::SetInputStrip {
            strip: 7,
            change: InputStripChange::Monitor(true),
        })
        .unwrap();
    block(&mut engine);
    let out = block(&mut engine);
    assert!(close(out.channel(0)[255], 0.2), "{}", out.channel(0)[255]);
    handle.collect_garbage();

    // Detaching the mixer returns it for disposal off the audio thread.
    handle.send(Command::SetInputMixer(None)).unwrap();
    let out = block(&mut engine);
    assert!(close(out.channel(0)[255], 0.1));
    handle.collect_garbage();
}

#[test]
fn offline_renders_do_not_monitor() {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(1), TrackKind::Audio, "Mic");
    track.input_monitor = Some(crate::session::InputMonitor {
        left: 0,
        right: Some(1),
    });
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    let out = render(compile(&desc, 512), 2_000, 512);
    assert!(out[0].iter().all(|s| *s == 0.0));
}

// ---------------------------------------------------------------------------------------------
// Cue mixes.

#[test]
fn cue_sends_reach_the_outputs_of_their_mix() {
    use crate::session::{CueMixDesc, CueSendDesc};
    let mut desc = SessionDesc::with_master();
    let mut track = audio_track(1, 0.25);
    track.volume = 0.5;
    track.cue_sends = vec![
        // Behind the fader into mix 0, before it into mix 1.
        CueSendDesc {
            mix: 0,
            level: 1.0,
            pan: 0.0,
            pre_fader: false,
        },
        CueSendDesc {
            mix: 1,
            level: 1.0,
            pan: 0.0,
            pre_fader: true,
        },
    ];
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    desc.cue_mixes = vec![
        CueMixDesc {
            enabled: true,
            out_left: Some(2),
            out_right: Some(3),
            ..CueMixDesc::default()
        },
        CueMixDesc {
            enabled: true,
            gain: 0.5,
            out_left: Some(4),
            out_right: Some(4),
            ..CueMixDesc::default()
        },
    ];
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let block = |engine: &mut Engine| {
        let mut out = AudioBuffer::new(6, 256);
        engine.run_device_block(
            256,
            AudioView::empty(),
            out.view_mut(),
            StreamTime::default(),
        );
        out
    };
    for _ in 0..8 {
        block(&mut engine);
    }
    let out = block(&mut engine);
    let main = out.channel(0)[255];
    assert!(main > 0.01, "{main}");
    // The post-fader send at unity equals what the track gives the master.
    assert!(close(out.channel(2)[255], main) && close(out.channel(3)[255], main));
    // The pre-fader send ignores the fader (0.5), the mix gain halves it; one output channel
    // for both sides carries the left side.
    assert!(close(out.channel(4)[255], main), "{}", out.channel(4)[255]);
    assert_eq!(out.channel(5)[255], 0.0);
    assert!(close(meters.cue_level(0).unwrap()[0], main));
    assert!(meters.cue_level(4).is_none());

    // A live mute silences the mix; the main mix is untouched.
    handle
        .send(Command::SetCueMix {
            mix: 0,
            change: CueMixChange::Muted(true),
        })
        .unwrap();
    block(&mut engine);
    let out = block(&mut engine);
    assert_eq!(out.channel(2)[255], 0.0);
    assert!(close(out.channel(0)[255], main));

    // Offline plans have no cue mixes.
    let offline = compile(&desc, 512);
    assert_eq!(offline.meters().cue_level(0), Some([0.0, 0.0]));
}

// ---------------------------------------------------------------------------------------------
// MPE adaptation for the instrument.

/// Records pitch bends `(channel, value)`, parameter events `(id, value)` and the keys of
/// note-ons.
#[derive(Default)]
struct MpeProbe {
    bends: std::sync::Mutex<Vec<(u8, u32)>>,
    params: std::sync::Mutex<Vec<(u32, f64)>>,
    keys: std::sync::Mutex<Vec<u8>>,
    /// Every event in arrival order: `(process call, frame, body)`.
    order: std::sync::Mutex<Vec<(u32, u32, EventBody)>>,
    calls: AtomicU32,
}

/// A bend `(process call, frame, 14-bit value)`.
type ProbeBend = (u32, u32, u16);

impl MpeProbe {
    /// For each note-on: the last channel 1 bend before it, if any, and the note-on's call and
    /// frame.
    fn onset_bends(&self) -> Vec<(Option<ProbeBend>, (u32, u32))> {
        let mut bend = None;
        let mut onsets = Vec::new();
        for &(call, frame, body) in self.order.lock().unwrap().iter() {
            match body {
                EventBody::PitchBend { channel: 0, value } => {
                    bend = Some((call, frame, hyperion_core::event::scale::down14(value)));
                }
                EventBody::NoteOn { .. } => onsets.push((bend, (call, frame))),
                _ => {}
            }
        }
        onsets
    }
}

/// Records into the probe; `.1` is the port its events come on (0 on a track, the lane's
/// generator id in a pattern lane).
struct MpeRecorder(Arc<MpeProbe>, u16);

impl Processor for MpeRecorder {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let call = self.0.calls.fetch_add(1, Ordering::Relaxed);
        for e in ctx.events_in {
            assert_eq!(e.port, self.1);
            self.0.order.lock().unwrap().push((call, e.frame, e.body));
            match e.body {
                EventBody::PitchBend { channel, value } => {
                    self.0.bends.lock().unwrap().push((channel, value));
                }
                EventBody::Param { id, value } => {
                    self.0.params.lock().unwrap().push((id.0, value));
                }
                EventBody::NoteOn { key, .. } => self.0.keys.lock().unwrap().push(key),
                _ => {}
            }
        }
        ProcessStatus::Continue
    }
}

/// One expressive note on member channel 2 (0-based 1) bent up by four semitones.
fn mpe_session(probe: &Arc<MpeProbe>, mpe: Option<crate::session::MpeSlotDesc>) -> SessionDesc {
    let probe = Arc::clone(probe);
    let mut desc = SessionDesc::with_master();
    let mut t = TrackDesc::new(TrackId(1), TrackKind::Instrument, "I1");
    t.inserts.push(InsertDesc {
        id: InsertId(1),
        source: InsertSource::Factory(Arc::new(move || {
            Box::new(MpeRecorder(Arc::clone(&probe), 0))
        })),
        layout: BusLayout::stereo_instrument(),
        bypass: false,
        param_lanes: Vec::new(),
        mix: 1.0,
        midi_channel: 0,
        midi_out: false,
        idle: crate::session::IdleSkip::NEVER,
    });
    let mut clip = MidiClipDesc {
        id: 1,
        start_beats: 0.0,
        length_beats: 4.0,
        notes: vec![MidiNoteDesc {
            start_beats: 1.0,
            length_beats: 1.0,
            channel: 2,
            expressive: true,
            ..MidiNoteDesc::default()
        }],
        ..MidiClipDesc::default()
    };
    clip.expressions.push(crate::midi_clip::NoteExpressionDesc {
        note: 0,
        pitch_bend: 1.0,
        ..crate::midi_clip::NoteExpressionDesc::default()
    });
    t.midi_clips.push(clip);
    t.mpe = mpe;
    desc.tracks.push(t);
    desc.routes.push(to_master(1));
    desc
}

#[test]
fn mpe_is_adapted_to_what_the_instrument_understands() {
    use crate::session::MpeSlotDesc;
    let bends = |mpe: Option<MpeSlotDesc>| {
        let probe = Arc::new(MpeProbe::default());
        let _ = render(compile(&mpe_session(&probe, mpe), 512), 3 * SPB, 512);
        let bends = probe.bends.lock().unwrap().clone();
        let params = probe.params.lock().unwrap().clone();
        (bends, params)
    };
    // Unchanged: the member channel's bend, four of 48 semitones above the centre.
    let (plain, _) = bends(None);
    assert_eq!(plain.len(), 1, "{plain:?}");
    let (channel, member_value) = plain[0];
    assert_eq!(channel, 1);
    assert!(
        member_value > 0x8000_0000 && member_value < 0x9800_0000,
        "{member_value:#x}"
    );
    let hears = MpeSlotDesc {
        hears_rpn: true,
        per_note: false,
        bend_range_semitones: 2.0,
        mpe_switch: None,
        native_tuning: false,
    };
    assert_eq!(bends(Some(hears)).0, plain);

    // A single-channel instrument with a two semitone wheel: the bend moves to channel 1
    // (index 0) and four semitones are the top of its range.
    let single = MpeSlotDesc {
        hears_rpn: false,
        ..hears
    };
    let (folded, params) = bends(Some(single));
    assert_eq!(folded.len(), 1, "{folded:?}");
    assert_eq!(folded[0].0, 0);
    assert!(folded[0].1 > 0xFF00_0000, "{:#x}", folded[0].1);
    assert!(params.is_empty());

    // An instrument with an MPE switch: it is turned on once, and the bend then stays on its
    // member channel with the 48 semitone meaning.
    let switched = MpeSlotDesc {
        mpe_switch: Some(ParamId(7)),
        ..single
    };
    let (kept, params) = bends(Some(switched));
    assert_eq!(params, vec![(7, 1.0)]);
    assert_eq!(kept, plain);
}

/// An instrument that takes per-note tuning natively (VST3 / CLAP tuning note expression)
/// hears the member channel's bend as a tuning expression on the note, with the note's id, and
/// no member-channel bend; the semitones are the ones the bend meant in its 48-semitone range.
#[test]
fn native_tuning_turns_member_bends_into_note_tuning() {
    use crate::session::MpeSlotDesc;
    use hyperion_core::NoteExpression;
    let run = |mpe: Option<MpeSlotDesc>| {
        let probe = Arc::new(MpeProbe::default());
        let _ = render(compile(&mpe_session(&probe, mpe), 512), 3 * SPB, 512);
        probe.order.lock().unwrap().clone()
    };
    let plain = run(None);
    let member = plain
        .iter()
        .find_map(|&(_, _, body)| match body {
            EventBody::PitchBend { channel: 1, value } => Some(value),
            _ => None,
        })
        .expect("the clip bends its member channel");
    let meant = (f64::from(hyperion_core::event::scale::down14(member)) - 8192.0) / 8191.0 * 48.0;

    let native = MpeSlotDesc {
        hears_rpn: false,
        per_note: false,
        bend_range_semitones: 2.0,
        mpe_switch: None,
        native_tuning: true,
    };
    let heard = run(Some(native));
    assert!(
        !heard
            .iter()
            .any(|(_, _, b)| matches!(b, EventBody::PitchBend { channel: 1.., .. })),
        "no member bend: {heard:?}"
    );
    let on = heard
        .iter()
        .position(|(_, _, b)| matches!(b, EventBody::NoteOn { channel: 1, .. }))
        .expect("the note");
    let EventBody::NoteOn { key, note_id, .. } = heard[on].2 else {
        unreachable!()
    };
    assert!(note_id >= 0, "the note got an id");
    let tunings: Vec<_> = heard
        .iter()
        .filter_map(|&(call, frame, body)| match body {
            EventBody::NoteExpression {
                channel: 1,
                key: k,
                note_id: id,
                kind: NoteExpression::Tuning,
                value,
            } if k == key && id == note_id => Some((call, frame, value)),
            _ => None,
        })
        .collect();
    assert!(!tunings.is_empty(), "the tuning arrives: {heard:?}");
    let last = tunings.last().unwrap().2;
    assert!((last - meant).abs() < 1e-6, "{last} vs {meant}");
    assert!(meant.abs() > 1.0, "a real bend: {meant}");
}

/// 1.x: every slot prepared as an instrument adapts MPE its
/// own way and hears its own host pitch, not only the chain's first one.
#[test]
fn an_instrument_behind_the_first_insert_adapts_mpe_and_pitch_its_own_way() {
    use crate::session::{InsertInstrumentDesc, MpeSlotDesc};
    let single = MpeSlotDesc {
        hears_rpn: false,
        per_note: false,
        bend_range_semitones: 2.0,
        mpe_switch: Some(ParamId(7)),
        native_tuning: false,
    };
    let run = |later: Option<InsertInstrumentDesc>| {
        let (first, second) = (Arc::new(MpeProbe::default()), Arc::new(MpeProbe::default()));
        let mut desc = mpe_session(&first, None);
        let probe = Arc::clone(&second);
        let track = desc
            .tracks
            .iter_mut()
            .find(|t| t.id == TrackId(1))
            .expect("instrument track");
        track.inserts.push(InsertDesc {
            id: InsertId(2),
            source: InsertSource::Factory(Arc::new(move || {
                Box::new(MpeRecorder(Arc::clone(&probe), 0))
            })),
            ..track.inserts[0].clone()
        });
        track.insert_instruments.extend(later);
        // An entry for the first insert is not one of a later instrument.
        track.insert_instruments.push(InsertInstrumentDesc {
            insert: InsertId(1),
            mpe: Some(single),
            host: Some(InstrumentHost {
                volume_db: 0.0,
                pitch: 5,
            }),
            volume_lane: None,
            pitch_lane: None,
        });
        let _ = render(compile(&desc, 512), 3 * SPB, 512);
        let take = |p: &MpeProbe| {
            (
                p.bends.lock().unwrap().clone(),
                p.params.lock().unwrap().clone(),
                p.keys.lock().unwrap().clone(),
            )
        };
        (take(&first), take(&second))
    };

    // Without an entry the second insert hears the stream as the first one does.
    let (first, plain) = run(None);
    assert_eq!(first, plain);
    assert_eq!(plain.0.len(), 1, "{plain:?}");
    assert_eq!(plain.0[0].0, 1);
    assert_eq!(plain.2, vec![60]);

    // A single-channel instrument an octave up: its switch goes on, it hears the member
    // channel's bend as it was (switched on it bends per channel) and the note 12 keys up;
    // the first insert is untouched.
    let (first, later) = run(Some(InsertInstrumentDesc {
        insert: InsertId(2),
        mpe: Some(single),
        host: Some(InstrumentHost {
            volume_db: 0.0,
            pitch: 12,
        }),
        volume_lane: None,
        pitch_lane: None,
    }));
    assert_eq!(first, plain);
    assert_eq!(later.1, vec![(7, 1.0)]);
    assert_eq!(later.0, plain.0);
    assert_eq!(later.2, vec![72]);

    // Without a switch the bend folds onto channel 1 at the instrument's own range.
    let (_, folded) = run(Some(InsertInstrumentDesc {
        insert: InsertId(2),
        mpe: Some(MpeSlotDesc {
            mpe_switch: None,
            ..single
        }),
        host: None,
        volume_lane: None,
        pitch_lane: None,
    }));
    assert_eq!(folded.0.len(), 1, "{folded:?}");
    assert_eq!(folded.0[0].0, 0);
    assert!(folded.0[0].1 > 0xFF00_0000, "{:#x}", folded.0[0].1);
    assert_eq!(folded.2, vec![60]);

    // Its own pitch automation transposes it while the first insert stays as it is (legacy:
    // every instrument slot has its own host pitch lane).
    let (first, laned) = run(Some(InsertInstrumentDesc {
        insert: InsertId(2),
        mpe: None,
        host: None,
        volume_lane: None,
        pitch_lane: Some(AutomationLane::from_points([AutomationPoint::new(
            0.0,
            lane_from_pitch(7),
        )])),
    }));
    assert_eq!(first, plain);
    assert_eq!(laned.2, vec![67]);
}

/// 19 equal steps in an octave.
fn nineteen_tone() -> Arc<hyperion_midi::scale::TuningTable> {
    let notes: String = (1..=19)
        .map(|i| format!("{:.6}\n", 1200.0 * f64::from(i) / 19.0))
        .collect();
    let scl = format!("19\n19\n{notes}");
    Arc::new(hyperion_midi::scale::TuningTable::from_texts(&scl, None).unwrap())
}

/// What the probe heard, without the tunings a scale adds.
fn heard_without_scale(probe: &MpeProbe) -> Vec<(u32, u32, EventBody)> {
    let mut heard = probe.order.lock().unwrap().clone();
    for (_, _, body) in &mut heard {
        if let EventBody::NoteOn { tuning, .. } = body {
            *tuning = 0.0;
        }
    }
    heard
}

/// The tuning of the first note-on, in cents.
fn onset_tuning(probe: &MpeProbe) -> (u8, f32) {
    probe
        .order
        .lock()
        .unwrap()
        .iter()
        .find_map(|(_, _, body)| match body {
            EventBody::NoteOn { key, tuning, .. } => Some((*key, *tuning)),
            _ => None,
        })
        .expect("a note")
}

/// Microtuning: the instrument named in `tunings` gets its scale with the note-on, at the key
/// it hears (behind its host pitch), and every other event, the bends among them, stays.
#[test]
fn a_scale_reaches_the_instrument_with_the_note_on_and_leaves_the_bends() {
    use crate::session::InstrumentTuning;
    let table = nineteen_tone();
    let run = |insert: u64, pitch: i32| {
        let probe = Arc::new(MpeProbe::default());
        let mut desc = mpe_session(&probe, None);
        let track = desc.tracks.iter_mut().find(|t| t.id == TrackId(1)).unwrap();
        track.instrument_host = Some(InstrumentHost {
            volume_db: 0.0,
            pitch,
        });
        track.tunings.push(InstrumentTuning {
            insert: InsertId(insert),
            table: Arc::clone(&table),
            delivery: hyperion_midi::retune::Delivery::NoteStart,
        });
        let _ = render(compile(&desc, 512), 3 * SPB, 512);
        probe
    };
    // A scale for another insert touches nothing.
    let plain = run(77, 0);
    assert_eq!(onset_tuning(&plain), (60, 0.0));
    let up = run(77, 5);
    for (pitch, reference) in [(0, &plain), (5, &up)] {
        let tuned = run(1, pitch);
        let (key, cents) = onset_tuning(&tuned);
        assert_eq!(i32::from(key), 60 + pitch);
        let meant = f64::from(pitch) * (1200.0 / 19.0 - 100.0);
        assert!(
            (f64::from(cents) - meant).abs() < 0.01,
            "{cents} vs {meant}"
        );
        assert_eq!(heard_without_scale(&tuned), heard_without_scale(reference));
    }
}

/// A plug-in that takes tuning expressions gets the scale and the note's bend in one value.
#[test]
fn a_native_tuning_instrument_gets_the_scale_and_the_bend_together() {
    use crate::session::{InstrumentTuning, MpeSlotDesc};
    use hyperion_core::NoteExpression;
    let last = |scale: bool| {
        let probe = Arc::new(MpeProbe::default());
        let mut desc = mpe_session(
            &probe,
            Some(MpeSlotDesc {
                hears_rpn: true,
                per_note: false,
                bend_range_semitones: 2.0,
                mpe_switch: None,
                native_tuning: true,
            }),
        );
        let track = desc.tracks.iter_mut().find(|t| t.id == TrackId(1)).unwrap();
        track.instrument_host = Some(InstrumentHost {
            volume_db: 0.0,
            pitch: 7,
        });
        if scale {
            track.tunings.push(InstrumentTuning {
                insert: InsertId(1),
                table: nineteen_tone(),
                delivery: hyperion_midi::retune::Delivery::Expression,
            });
        }
        let _ = render(compile(&desc, 512), 3 * SPB, 512);
        assert_eq!(onset_tuning(&probe).1, 0.0, "not twice");
        probe
            .order
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(_, _, body)| match body {
                EventBody::NoteExpression {
                    kind: NoteExpression::Tuning,
                    value,
                    ..
                } => Some(*value),
                _ => None,
            })
            .next_back()
            .expect("a tuning")
    };
    let moved = last(true) - last(false);
    let meant = 7.0 * (12.0 / 19.0 - 1.0);
    assert!((moved - meant).abs() < 1e-3, "{moved} vs {meant}");
}

/// An effect that plays the notes it hears gets them in its scale; the instrument in front of
/// it and the effect behind it hear them as they are.
#[test]
fn a_scale_reaches_an_effect_and_not_its_neighbours() {
    use crate::session::InstrumentTuning;
    let run = |scale: bool| {
        let probes: [Arc<MpeProbe>; 3] = std::array::from_fn(|_| Arc::default());
        let mut desc = mpe_session(&probes[0], None);
        let track = desc.tracks.iter_mut().find(|t| t.id == TrackId(1)).unwrap();
        for (id, probe) in [(2, &probes[1]), (3, &probes[2])] {
            let probe = Arc::clone(probe);
            track.inserts.push(InsertDesc {
                id: InsertId(id),
                source: InsertSource::Factory(Arc::new(move || {
                    Box::new(MpeRecorder(Arc::clone(&probe), 0))
                })),
                ..track.inserts[0].clone()
            });
        }
        if scale {
            // Middle C moved down to 250 Hz.
            let table = hyperion_midi::scale::TuningTable::from_texts(
                "e\n2\n600.\n2/1\n",
                Some("0\n0\n127\n60\n60\n250.\n0\n"),
            )
            .unwrap();
            track.tunings.push(InstrumentTuning {
                insert: InsertId(2),
                table: Arc::new(table),
                delivery: hyperion_midi::retune::Delivery::NoteStart,
            });
        }
        let _ = render(compile(&desc, 512), 3 * SPB, 512);
        probes
    };
    let (plain, tuned) = (run(false), run(true));
    let meant = 1200.0 * (250.0_f64 / 261.625_565_3).log2();
    for (i, cents) in [(0, 0.0), (1, meant), (2, 0.0)] {
        let (key, heard) = onset_tuning(&tuned[i]);
        assert_eq!(key, 60);
        assert!((f64::from(heard) - cents).abs() < 0.01, "{i}: {heard}");
        assert_eq!(onset_tuning(&plain[i]), (60, 0.0));
        assert_eq!(
            heard_without_scale(&tuned[i]),
            heard_without_scale(&plain[i])
        );
    }
}

/// A hosted pattern lane instrument gets the scale of its own entry.
#[test]
fn a_scale_reaches_a_lane_instrument() {
    use crate::session::InstrumentTuning;
    // Middle C moved down to 250 Hz.
    let table = hyperion_midi::scale::TuningTable::from_texts(
        "e\n12\n100.\n200.\n300.\n400.\n500.\n600.\n700.\n800.\n900.\n1000.\n1100.\n2/1\n",
        Some("0\n0\n127\n60\n60\n250.\n0\n"),
    )
    .unwrap();
    let probe = Arc::new(MpeProbe::default());
    let mut desc = lane_mpe_session(&probe, None);
    let track = desc.tracks.iter_mut().find(|t| t.id == TrackId(1)).unwrap();
    track.tunings.push(InstrumentTuning {
        insert: InsertId(900),
        table: Arc::new(table),
        delivery: hyperion_midi::retune::Delivery::NoteStart,
    });
    let _ = render(compile(&desc, 512), 3 * SPB, 512);
    let plain = Arc::new(MpeProbe::default());
    let _ = render(compile(&lane_mpe_session(&plain, None), 512), 3 * SPB, 512);
    let meant = 1200.0 * (250.0_f64 / 261.625_565_3).log2();
    let (key, cents) = onset_tuning(&probe);
    assert_eq!(key, 60);
    assert!(
        (f64::from(cents) - meant).abs() < 0.01,
        "{cents} vs {meant}"
    );
    assert_eq!(heard_without_scale(&probe), heard_without_scale(&plain));
}

/// A pattern whose plug-in lane (generator 1) holds one note bent up by a pitch curve, played
/// by a hosted lane instrument that records what it hears and takes MPE as `mpe` says.
fn lane_mpe_session(
    probe: &Arc<MpeProbe>,
    mpe: Option<crate::session::MpeSlotDesc>,
) -> SessionDesc {
    lane_mpe_session_with(probe, mpe, [0.0, 0.5])
}

/// As [`lane_mpe_session`], the curve going from `values[0]` at the onset to `values[1]` at
/// the end.
fn lane_mpe_session_with(
    probe: &Arc<MpeProbe>,
    mpe: Option<crate::session::MpeSlotDesc>,
    values: [f32; 2],
) -> SessionDesc {
    use crate::pattern::expr::{ExprMode, ExprPoint, ExprTarget};
    use crate::pattern::{
        BuildOptions, ExpressionDesc, LaneDesc, LaneSourceDesc, NoteDesc, PatternDesc,
        PatternSetDesc, PatternSetSnapshot,
    };
    let note = NoteDesc {
        id: 1,
        beat: 1.0,
        length: 1.0,
        midi: 60,
        expression: ExpressionDesc {
            mode: ExprMode::ManualPoints,
            target: ExprTarget::Pitch,
            points: vec![
                ExprPoint {
                    time: 0.0,
                    value: values[0],
                    ..ExprPoint::default()
                },
                ExprPoint {
                    time: 1.0,
                    value: values[1],
                    ..ExprPoint::default()
                },
            ],
            ..ExpressionDesc::default()
        },
        ..NoteDesc::default()
    };
    let lane = LaneDesc {
        source: LaneSourceDesc::Plugin { generator: 1 },
        notes: vec![note],
        ..LaneDesc::default()
    };
    let set = PatternSetDesc {
        patterns: vec![PatternDesc {
            length_steps: 16,
            lanes: vec![lane],
            ..PatternDesc::default()
        }],
    };
    let mut desc = SessionDesc::with_master();
    desc.patterns = Some(Arc::new(
        PatternSetSnapshot::build(&set, &BuildOptions::default()).0,
    ));
    let mut t = TrackDesc::new(TrackId(1), TrackKind::Audio, "Pattern");
    t.pattern_clips.push(crate::pattern::PatternClipRef {
        clip_id: 1,
        pattern: 0,
        start_beats: 0.0,
        length_beats: 4.0,
        source_offset_beats: 0.0,
        gain: 1.0,
        muted: false,
    });
    let probe = Arc::clone(probe);
    t.lane_instruments.push(crate::session::LaneInstrumentDesc {
        id: InsertId(900),
        generator: 1,
        factory: Arc::new(move || Box::new(MpeRecorder(Arc::clone(&probe), 1))),
        instance: None,
        layout: BusLayout::stereo_instrument(),
        gain: 1.0,
        wake: None,
        mpe,
    });
    desc.tracks.push(t);
    desc.routes.push(to_master(1));
    desc
}

/// A hosted pattern-lane instrument gets the lane's MPE adapted as a track's instrument does:
/// unchanged for one that hears RPN, folded to channel 1 at its own range for a
/// single-channel one, kept per channel once its "MPE" switch is on.
#[test]
fn lane_mpe_is_adapted_to_what_the_lane_instrument_understands() {
    use crate::session::MpeSlotDesc;
    let bends = |mpe: Option<MpeSlotDesc>| {
        let probe = Arc::new(MpeProbe::default());
        let _ = render(compile(&lane_mpe_session(&probe, mpe), 512), 3 * SPB, 512);
        let bends = probe.bends.lock().unwrap().clone();
        let params = probe.params.lock().unwrap().clone();
        (bends, params)
    };
    // Unchanged: the curve bends the note's member channel upwards within 48 semitones.
    let (plain, _) = bends(None);
    assert!(!plain.is_empty());
    let member = plain[0].0;
    assert!(member >= 1, "{plain:?}");
    let top = plain
        .iter()
        .filter(|(channel, _)| *channel == member)
        .map(|(_, value)| *value)
        .max()
        .unwrap();
    assert!(top > 0x8000_0000, "{top:#x}");
    let hears = MpeSlotDesc {
        hears_rpn: true,
        per_note: false,
        bend_range_semitones: 2.0,
        mpe_switch: None,
        native_tuning: false,
    };
    assert_eq!(bends(Some(hears)).0, plain);

    // A single-channel instrument: every bend of the note arrives on channel 1 (index 0),
    // rescaled to its two-semitone wheel (larger than the 48-semitone value).
    let single = MpeSlotDesc {
        hears_rpn: false,
        ..hears
    };
    let (folded, params) = bends(Some(single));
    assert!(params.is_empty());
    assert!(
        folded.iter().all(|(channel, _)| *channel == 0),
        "{folded:?}"
    );
    let folded_top = folded.iter().map(|(_, value)| *value).max().unwrap();
    assert!(folded_top > top, "{folded_top:#x} against {top:#x}");

    // With an MPE switch: turned on once, and the bends stay as the lane sent them.
    let switched = MpeSlotDesc {
        mpe_switch: Some(ParamId(7)),
        ..single
    };
    let (kept, params) = bends(Some(switched));
    assert_eq!(params, vec![(7, 1.0)]);
    assert_eq!(kept, plain);
}

/// +1 semitone on a member channel (48 semitones) rescaled to the two semitone wheel of a
/// single-channel instrument (`8192 + round(8191 / 48) * 24`).
const PLUS_ONE_COMPAT: u16 = 8192 + 171 * 24;

/// As in 1.x: a pattern-lane note painted flat at +1 semitone
/// from its onset reaches a plug-in without MPE mode with its onset bend rescaled (within 1 of
/// +1 semitone on its wheel), on the note-on's own sample and before it.
#[test]
fn a_flat_painted_lane_curve_reaches_a_single_channel_instrument_before_its_note_on() {
    let single = crate::session::MpeSlotDesc {
        hears_rpn: false,
        per_note: false,
        bend_range_semitones: 2.0,
        mpe_switch: None,
        native_tuning: false,
    };
    let probe = Arc::new(MpeProbe::default());
    let desc = lane_mpe_session_with(&probe, Some(single), [0.25, 0.25]);
    let _ = render(compile(&desc, 512), 3 * SPB, 512);
    let onsets = probe.onset_bends();
    assert_eq!(onsets.len(), 1, "{onsets:?}");
    let (bend, on) = onsets[0];
    let (call, frame, value) = bend.expect("no bend before the note-on");
    assert_eq!(
        (call, frame),
        on,
        "the onset bend is not on the note-on's sample"
    );
    assert!(value.abs_diff(PLUS_ONE_COMPAT) <= 1, "{value}");
}

/// As in 1.x: a track clip whose two notes hold a painted
/// +1 semitone from their onsets; a single-channel instrument holds each note's onset bend,
/// rescaled to its wheel, when the note-on arrives.
#[test]
fn a_painted_clip_curve_reaches_a_single_channel_instrument_before_both_notes() {
    use crate::midi_clip::{NoteExpressionDesc, NoteExpressionPoint};
    use crate::session::MpeSlotDesc;
    let probe = Arc::new(MpeProbe::default());
    let mut desc = mpe_session(&probe, None);
    let track = desc
        .tracks
        .iter_mut()
        .find(|t| t.id == TrackId(1))
        .expect("instrument track");
    track.mpe = Some(MpeSlotDesc {
        hears_rpn: false,
        per_note: false,
        bend_range_semitones: 2.0,
        mpe_switch: None,
        native_tuning: false,
    });
    let clip = &mut track.midi_clips[0];
    clip.notes = [(0.0, 2u8), (0.5, 3)]
        .iter()
        .map(|&(start_beats, channel)| MidiNoteDesc {
            start_beats,
            length_beats: 0.25,
            key: 64,
            channel,
            expressive: true,
            ..MidiNoteDesc::default()
        })
        .collect();
    let point = |time: f64| NoteExpressionPoint {
        time,
        value: 0.25,
        target: 0,
        shape: crate::pattern::expr::ExprShape::Straight,
        segment: None,
    };
    clip.expressions = (0..2)
        .map(|note| NoteExpressionDesc {
            note,
            curves_enabled: true,
            curve_target: 0,
            points: vec![point(0.0), point(0.5), point(1.0)],
            ..NoteExpressionDesc::default()
        })
        .collect();
    let _ = render(compile(&desc, 512), 2 * SPB, 512);
    let onsets = probe.onset_bends();
    assert_eq!(onsets.len(), 2, "{onsets:?}");
    // The bend channel 1 holds at each note-on (the second note's equal bend is not sent
    // again: the wheel is already there).
    for (bend, _) in onsets {
        let (_, _, value) = bend.expect("no bend before the note-on");
        assert!(value.abs_diff(PLUS_ONE_COMPAT) <= 1, "{value}");
    }
}

// ---------------------------------------------------------------------------------------------
// Host levels around an insert, and the instrument's host volume and pitch.

#[test]
fn host_levels_and_the_instrument_host_shape_a_slot() {
    use crate::session::InsertLevelsDesc;
    // An audio track whose insert adds 0.25: input trim acts on the clip, output trim on both.
    let probe = Arc::new(OffsetProbe::default());
    let mut desc = SessionDesc::with_master();
    let mut track = audio_track(1, 0.5);
    track.inserts.push(offset_insert(5, 0.25, &probe));
    track.insert_levels.push(InsertLevelsDesc {
        insert: InsertId(5),
        levels: HostLevels {
            input_db: -6.0,
            output_db: 6.0,
            ..HostLevels::default()
        },
    });
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    let out = render(compile(&desc, 512), 2 * SPB, 512);
    let (down, up) = (10f32.powf(-0.3), 10f32.powf(0.3));
    let expected = (0.5 * down + 0.25) * up;
    assert!(
        (out[0][SPB as usize] - expected).abs() < 1e-5,
        "{} against {expected}",
        out[0][SPB as usize]
    );
    // Settled trims do not depend on the block size.
    assert_eq!(render(compile(&desc, 512), 2 * SPB, 37), out);

    // An instrument: pitch moves the key the synth hears, volume scales its output.
    let keys = Arc::new(std::sync::Mutex::new(Vec::new()));
    struct KeySynth(Arc<std::sync::Mutex<Vec<u8>>>, f32);
    impl Processor for KeySynth {
        fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
            Ok(())
        }
        fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
            for e in ctx.events_in {
                match e.body {
                    EventBody::NoteOn { key, .. } => {
                        self.0.lock().unwrap().push(key);
                        self.1 = 0.5;
                    }
                    EventBody::NoteOff { key, .. } => {
                        self.0.lock().unwrap().push(key | 0x80);
                        self.1 = 0.0;
                    }
                    _ => {}
                }
            }
            ctx.main.fill(self.1);
            ProcessStatus::Continue
        }
    }
    let seen = Arc::clone(&keys);
    let mut desc = SessionDesc::with_master();
    let mut track = instrument_track(
        1,
        InsertDesc {
            id: InsertId(1),
            source: InsertSource::Factory(Arc::new(move || {
                Box::new(KeySynth(Arc::clone(&seen), 0.0))
            })),
            layout: BusLayout::stereo_instrument(),
            bypass: false,
            param_lanes: Vec::new(),
            mix: 1.0,
            midi_channel: 0,
            midi_out: false,
            idle: crate::session::IdleSkip::NEVER,
        },
        &[(0.0, 1.0, 100)],
    );
    track.instrument_host = Some(InstrumentHost {
        volume_db: -6.0,
        pitch: 7,
    });
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    let out = render(compile(&desc, 512), 2 * SPB, 512);
    assert_eq!(*keys.lock().unwrap(), vec![67, 67 | 0x80]);
    assert!(
        (out[0][1_000] - 0.5 * down).abs() < 1e-5,
        "{}",
        out[0][1_000]
    );
}

#[test]
fn the_instrument_host_follows_its_automation_lanes() {
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut desc = SessionDesc::with_master();
    let mut track = instrument_track(1, synth_insert(1, &ons, &offs), &[(0.0, 3.0, 127)]);
    // -6 dB in the lane encoding: (-6 + 60) / 72.
    track.instrument_volume_lane = Some(AutomationLane::from_points([AutomationPoint::new(
        0.0, 0.75,
    )]));
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    let out = render(compile(&desc, 512), 2 * SPB, 512);
    let expected = 0.1 * 10f32.powf(-0.3);
    assert!(
        (out[0][SPB as usize] - expected).abs() < 1e-5,
        "{} against {expected}",
        out[0][SPB as usize]
    );
}

// ---------------------------------------------------------------------------------------------
// Pattern mixer meters.

#[test]
fn pattern_mixer_channels_are_metered() {
    use crate::pattern::{
        BuildOptions, LaneDesc, LaneSourceDesc, NoteDesc, PatternDesc, PatternSetDesc,
        PatternSetSnapshot,
    };
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    // One synth lane on mixer channel 3: a half-beat note at beat 0.
    let set = PatternSetDesc {
        patterns: vec![PatternDesc {
            length_steps: 16,
            lanes: vec![LaneDesc {
                source: LaneSourceDesc::Synth,
                mixer_channel: 3,
                notes: vec![NoteDesc {
                    id: 1,
                    beat: 0.0,
                    length: 0.5,
                    midi: 60,
                    ..NoteDesc::default()
                }],
                ..LaneDesc::default()
            }],
            ..PatternDesc::default()
        }],
    };
    let set = Arc::new(PatternSetSnapshot::build(&set, &BuildOptions::default()).0);
    let run = |end: i64, block: u32| {
        let mut desc = pattern_session(&ons, &offs);
        desc.patterns = Some(Arc::clone(&set));
        let plan = compile(&desc, 4096);
        let meters = plan.meters();
        let out = render(plan, end, block);
        (meters, out)
    };

    // While the note sounds: the lane's channel and the master show it, the others nothing.
    let (meters, out) = run(SPB / 4, 256);
    let peak = out[0].iter().fold(0.0f32, |acc, s| acc.max(s.abs()));
    assert!(peak > 0.01, "the lane sounds: {peak}");
    let channel = meters.pattern_mixer_level(3).unwrap();
    let master = meters.pattern_mixer_level(0).unwrap();
    for level in [channel, master] {
        assert!(level[0] > 0.01 && level[1] > 0.01, "{level:?}");
        // A peak with release never reads above the highest sample.
        assert!(level[0] <= peak + 1e-6, "{level:?} against {peak}");
    }
    assert_eq!(meters.pattern_mixer_level(4), Some([0.0, 0.0]));
    assert_eq!(meters.pattern_mixer_level(64), None);
    // RMS and VU at the same point: above zero, below the peak, nothing on other channels.
    for c in [3, 0] {
        for reading in [
            meters.pattern_mixer_rms(c).unwrap(),
            meters.pattern_mixer_vu(c).unwrap(),
        ] {
            assert!(reading[0] > 0.001 && reading[1] > 0.001, "{c}: {reading:?}");
            assert!(reading[0] <= peak + 1e-6, "{c}: {reading:?} against {peak}");
        }
    }
    assert_eq!(meters.pattern_mixer_rms(4), Some([0.0, 0.0]));
    assert_eq!(meters.pattern_mixer_vu(4), Some([0.0, 0.0]));
    assert_eq!(meters.pattern_mixer_rms(64), None);

    // Half a beat after the note ended the level has fallen (70 ms time constant).
    let (later, _) = run(SPB, 256);
    let later = later.pattern_mixer_level(3).unwrap();
    assert!(later[0] < 0.2 * channel[0], "{later:?} after {channel:?}");
}

// ---------------------------------------------------------------------------------------------
// Insert chains of pattern mixer channels.

#[test]
fn a_pattern_mixer_chain_processes_its_channel() {
    use crate::session::PatternChainDesc;
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let probe = Arc::new(OffsetProbe::default());
    let end = 4 * SPB;
    let plain = render(compile(&pattern_session(&ons, &offs), 4096), end, 512);

    // A chain on the pattern's master channel: its offset rides on everything the pattern
    // plays, at half the level because of the chain's output gain.
    let chained = |bypassed: bool| {
        let mut desc = pattern_session(&ons, &offs);
        desc.tracks[1].pattern_chains.push(PatternChainDesc {
            pattern: 0,
            channel: 0,
            inserts: vec![offset_insert(70, 0.5, &probe)],
            bypassed,
            mix: 1.0,
            input_gain: 1.0,
            output_gain: 0.5,
            slot_lanes: Vec::new(),
            keys: Vec::new(),
        });
        desc
    };
    let out = render(compile(&chained(false), 4096), end, 512);
    assert_eq!(probe.instances.load(Ordering::Relaxed), 1);
    let frame = usize::try_from(SPB / 2).unwrap();
    // (The channel's EQ sits behind the chain, so the match is close, not exact.)
    let expected = (plain[0][frame] + 0.5) * 0.5;
    assert!(
        (out[0][frame] - expected).abs() < 1e-3,
        "{} against {expected}",
        out[0][frame]
    );
    for block in [37u32, 1000] {
        assert_eq!(
            render(compile(&chained(false), 4096), end, block),
            out,
            "block {block}"
        );
    }
    // A bypassed chain creates nothing and changes nothing.
    let before = probe.instances.load(Ordering::Relaxed);
    assert_eq!(render(compile(&chained(true), 4096), end, 512), plain);
    assert_eq!(probe.instances.load(Ordering::Relaxed), before);

    // The chain's inserts share the id space of all inserts.
    let mut clash = chained(false);
    clash.tracks[1].pattern_chains[0].inserts[0].id = InsertId(1);
    let error = SessionCompiler::new()
        .compile(&clash, &tempo(), &plan_config(512, ProcessMode::Offline))
        .err();
    assert!(matches!(
        error,
        Some(CompileError::DuplicateInsert(InsertId(1)))
    ));
}

/// Doubles its input and adds `level` (an instrument: plays `level`) until it has processed
/// `ok_frames` frames; from then on every call fails: it returns `Error` and leaves `leftover`
/// in its output (a misbehaving plug-in; the contract asks for silence).
struct FailsLater {
    ok_frames: u64,
    seen: u64,
    level: f32,
    leftover: f32,
}

impl FailsLater {
    fn factory(ok_frames: u64, level: f32, leftover: f32) -> crate::session::ProcessorFactory {
        Arc::new(move || {
            Box::new(FailsLater {
                ok_frames,
                seen: 0,
                level,
                leftover,
            })
        })
    }
}

impl Processor for FailsLater {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        if self.seen >= self.ok_frames {
            ctx.main.fill(self.leftover);
            return ProcessStatus::Error;
        }
        self.seen += u64::from(ctx.frames);
        for ch in 0..ctx.main.num_channels() {
            for s in ctx.main.channel_mut(ch).iter_mut() {
                *s = *s * 2.0 + self.level;
            }
        }
        ProcessStatus::Continue
    }
}

/// 1.x on the chains a track has besides its insert
/// chain (the track chain is `legacy_sweeps_a.rs`): a slot that starts failing after its first
/// half beat keeps being counted and its slot plays the dry signal (an effect: within 1e-6 of
/// the same session without it) or nothing (an instrument), on a pattern mixer channel chain, a
/// MIDI clip's chain and a plug-in lane's hosted instrument. The failing processors leave
/// garbage in their buffers, which must not be heard. (A lane instrument has no error counter.)
#[test]
fn a_failing_slot_falls_back_to_dry_or_silence_on_pattern_midi_clip_and_lane_chains() {
    use crate::session::PatternChainDesc;
    let half_beat = u64::try_from(SPB / 2).unwrap();
    let end = 4 * SPB;
    let (from, to) = (
        usize::try_from(2 * SPB).unwrap(),
        usize::try_from(3 * SPB).unwrap(),
    );
    let early = usize::try_from(SPB / 4).unwrap();
    let after_failure = |label: &str, out: &[Vec<f32>; 2], reference: &[Vec<f32>; 2]| {
        assert!(
            reference[0][from..to].iter().any(|s| s.abs() > 0.01),
            "{label}: nothing to compare"
        );
        for ch in 0..2 {
            for f in from..to {
                assert!(
                    (out[ch][f] - reference[ch][f]).abs() < 1e-6,
                    "{label}: frame {f} side {ch}: {} instead of {}",
                    out[ch][f],
                    reference[ch][f]
                );
            }
        }
    };

    // A pattern mixer chain on the pattern's master channel (the synth lane's sound; the
    // track has no insert of its own here).
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut desc = pattern_session(&ons, &offs);
    desc.tracks[1].inserts.clear();
    let plain = render(compile(&desc, 4096), end, 512);
    desc.tracks[1].pattern_chains.push(PatternChainDesc {
        pattern: 0,
        channel: 0,
        inserts: vec![InsertDesc::new(
            InsertId(70),
            FailsLater::factory(half_beat, 0.0, 0.7),
            BusLayout::stereo_effect(),
        )],
        bypassed: false,
        mix: 1.0,
        input_gain: 1.0,
        output_gain: 1.0,
        slot_lanes: Vec::new(),
        keys: Vec::new(),
    });
    let plan = compile(&desc, 4096);
    let meters = plan.meters();
    let out = render(plan, end, 512);
    assert!(
        (out[0][early] - 2.0 * plain[0][early]).abs() < 1e-3 && plain[0][early].abs() > 0.01,
        "pattern chain: the working slot played {} on {}",
        out[0][early],
        plain[0][early]
    );
    after_failure("pattern chain", &out, &plain);
    assert!(meters.insert_errors(InsertId(70)).unwrap() > 0);

    // A MIDI clip's chain behind the track's instrument (0.1 while the clip's note holds).
    let midi_chained = |bypassed: bool| {
        let counter = || Arc::new(AtomicU32::new(0));
        let mut desc = SessionDesc::with_master();
        let mut t = TrackDesc::new(TrackId(1), TrackKind::Instrument, "I1".to_owned());
        t.inserts.push(synth_insert(1, &counter(), &counter()));
        t.midi_clips.push(MidiClipDesc {
            id: 1,
            start_beats: 0.0,
            length_beats: 4.0,
            notes: vec![MidiNoteDesc {
                start_beats: 0.0,
                length_beats: 4.0,
                key: 60,
                velocity: 127,
                ..MidiNoteDesc::default()
            }],
            ..MidiClipDesc::default()
        });
        t.midi_clip_chains.push(crate::session::ClipChainDesc {
            clip: 0,
            inserts: vec![InsertDesc::new(
                InsertId(61),
                FailsLater::factory(half_beat, 0.0, 0.7),
                BusLayout::stereo_effect(),
            )],
            bypassed,
            mix: 1.0,
            input_gain: 1.0,
            output_gain: 1.0,
            slot_lanes: Vec::new(),
        });
        desc.tracks.push(t);
        desc.routes.push(to_master(1));
        desc
    };
    let plain = render(compile(&midi_chained(true), 4096), end, 512);
    let plan = compile(&midi_chained(false), 4096);
    let meters = plan.meters();
    let out = render(plan, end, 512);
    assert!(close(plain[0][early], 0.1), "{}", plain[0][early]);
    assert!(
        close(out[0][early], 0.2),
        "MIDI clip chain: {}",
        out[0][early]
    );
    after_failure("MIDI clip chain", &out, &plain);
    assert!(meters.insert_errors(InsertId(61)).unwrap() > 0);

    // The hosted instrument of the plug-in lane (0.3 while it works).
    let counter = || Arc::new(AtomicU32::new(0));
    let hosted = |gain: f32| {
        let mut desc = hosted_session(&counter(), &counter(), &counter(), gain);
        desc.tracks[1].lane_instruments[0].factory = FailsLater::factory(half_beat, 0.3, 0.7);
        desc
    };
    let silent = render(compile(&hosted(0.0), 4096), end, 512);
    let out = render(compile(&hosted(1.0), 4096), end, 512);
    assert!(
        (out[0][early] - silent[0][early]).abs() > 0.01,
        "lane instrument: the working instrument is not heard"
    );
    after_failure("lane instrument", &out, &silent);
}

/// Plays only its sidechain key: the main signal is replaced by the key input (silence
/// without one).
struct KeyOut;

impl Processor for KeyOut {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for ch in 0..ctx.main.num_channels() {
            let out = ctx.main.channel_mut(ch);
            match ctx.aux_inputs.first() {
                Some(key) => out.copy_from_slice(key.channel(ch.min(key.num_channels() - 1))),
                None => out.fill(0.0),
            }
        }
        ProcessStatus::Continue
    }
}

/// A pattern chain slot hears the average of its
/// source channels' outputs as its key, an inactive source counting as silence; without
/// sources (or without a key bus) it has no key.
#[test]
fn a_pattern_chain_slot_hears_its_sidechain_sources() {
    use crate::pattern::{
        BuildOptions, LaneDesc, LaneSourceDesc, MixerChannelDesc, NoteDesc, PatternDesc,
        PatternSetDesc, PatternSetSnapshot,
    };
    use crate::session::PatternChainDesc;
    // Two synth lanes, each on its own channel, a fifth apart.
    let set = |mute_b: bool, channel_2_muted: bool| {
        let lane = |channel: i32, midi: i32, mute: bool| LaneDesc {
            source: LaneSourceDesc::Synth,
            mixer_channel: channel,
            mute,
            notes: (0..4u32)
                .map(|i| NoteDesc {
                    id: i + 1,
                    beat: f64::from(i),
                    length: 0.75,
                    midi,
                    ..NoteDesc::default()
                })
                .collect(),
            ..LaneDesc::default()
        };
        let mut mixer = vec![MixerChannelDesc::default(); 3];
        mixer[2].mute = channel_2_muted;
        let desc = PatternSetDesc {
            patterns: vec![PatternDesc {
                length_steps: 16,
                lanes: vec![lane(1, 60, false), lane(2, 67, mute_b)],
                mixer,
                ..PatternDesc::default()
            }],
        };
        Arc::new(PatternSetSnapshot::build(&desc, &BuildOptions::default()).0)
    };
    let session = |patterns: Arc<PatternSetSnapshot>, keyed: Option<(BusLayout, Vec<u8>)>| {
        let mut desc = SessionDesc::with_master();
        desc.patterns = Some(patterns);
        let mut t = TrackDesc::new(TrackId(1), TrackKind::Audio, "Pattern");
        t.pattern_clips.push(crate::pattern::PatternClipRef {
            clip_id: 1,
            pattern: 0,
            start_beats: 0.0,
            length_beats: 4.0,
            source_offset_beats: 0.0,
            gain: 1.0,
            muted: false,
        });
        if let Some((layout, sources)) = keyed {
            let mut insert = InsertDesc::new(InsertId(80), Arc::new(|| Box::new(KeyOut)), layout);
            insert.idle = crate::session::IdleSkip::NEVER;
            t.pattern_chains.push(PatternChainDesc {
                pattern: 0,
                channel: 0,
                inserts: vec![insert],
                bypassed: false,
                mix: 1.0,
                input_gain: 1.0,
                output_gain: 1.0,
                slot_lanes: Vec::new(),
                keys: vec![(InsertId(80), sources)],
            });
        }
        desc.tracks.push(t);
        desc.routes.push(to_master(1));
        desc
    };
    let end = 4 * SPB;
    let keyed = BusLayout::stereo_effect_with_sidechain();
    let level = |out: &[Vec<f32>; 2]| out[0].iter().fold(0.0f32, |a, s| a.max(s.abs()));
    let assert_same = |out: &[Vec<f32>; 2], expected: &[Vec<f32>; 2], scale: f32, what: &str| {
        for ch in 0..2 {
            for (i, (a, b)) in out[ch].iter().zip(&expected[ch]).enumerate() {
                assert!(
                    (a - b * scale).abs() < 1e-5,
                    "{what}: ch {ch} frame {i}: {a} vs {}",
                    b * scale
                );
            }
        }
    };

    // References without a chain: lane A alone, and both lanes.
    let only_a = render(compile(&session(set(true, false), None), 4096), end, 512);
    let both = render(compile(&session(set(false, false), None), 4096), end, 512);
    assert!(level(&only_a) > 0.01 && level(&both) > level(&only_a));

    for block in [512u32, 37] {
        // Keyed from channel 1: the master's chain plays channel 1, which is lane A.
        let out = render(
            compile(
                &session(set(false, false), Some((keyed.clone(), vec![1]))),
                4096,
            ),
            end,
            block,
        );
        assert_same(&out, &only_a, 1.0, "key from 1");
        // Keyed from 1 and 2: their average, half of everything.
        let out = render(
            compile(
                &session(set(false, false), Some((keyed.clone(), vec![1, 2]))),
                4096,
            ),
            end,
            block,
        );
        assert_same(&out, &both, 0.5, "key from 1 and 2");
        // Channel 2 muted: it still counts, as silence, so lane A comes at half level.
        let out = render(
            compile(
                &session(set(false, true), Some((keyed.clone(), vec![1, 2]))),
                4096,
            ),
            end,
            block,
        );
        assert_same(&out, &only_a, 0.5, "channel 2 muted");
        // The master itself, 0 and channels past the last slot are no sources: no key, silence.
        let out = render(
            compile(
                &session(set(false, false), Some((keyed.clone(), vec![0, 64]))),
                4096,
            ),
            end,
            block,
        );
        assert!(level(&out) == 0.0, "no source: {}", level(&out));
        // A plug-in without a key bus ignores its sources.
        let out = render(
            compile(
                &session(
                    set(false, false),
                    Some((BusLayout::stereo_effect(), vec![1])),
                ),
                4096,
            ),
            end,
            block,
        );
        assert!(level(&out) == 0.0, "no key bus: {}", level(&out));
    }
}

#[test]
fn a_pattern_mixer_chain_slot_follows_its_switch_lane() {
    use crate::automation::{AutomationLane, CurveShape};
    use crate::session::{InsertSlotLanesDesc, PatternChainDesc};
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let probe = Arc::new(OffsetProbe::default());
    let end = 4 * SPB;
    let plain = render(compile(&pattern_session(&ons, &offs), 4096), end, 512);
    let step = |beat: f64, value: f32| AutomationPoint {
        beat,
        value,
        curve: 0.0,
        shape: CurveShape::Step,
    };
    let mut desc = pattern_session(&ons, &offs);
    desc.tracks[1].pattern_chains.push(PatternChainDesc {
        pattern: 0,
        channel: 0,
        inserts: vec![offset_insert(70, 0.5, &probe)],
        bypassed: false,
        mix: 1.0,
        input_gain: 1.0,
        output_gain: 1.0,
        slot_lanes: vec![InsertSlotLanesDesc {
            insert: InsertId(70),
            mix: None,
            enabled: Some(AutomationLane::from_points([
                step(0.0, 1.0),
                step(2.0, 0.0),
            ])),
        }],
        keys: Vec::new(),
    });
    let beat = usize::try_from(SPB).unwrap();
    for block in [512u32, 37] {
        let out = render(compile(&desc, 4096), end, block);
        // On for two beats: the slot's offset rides on the pattern (the channel's EQ sits
        // behind the chain, so the match is close, not exact).
        for frame in [beat / 2, beat * 3 / 2] {
            let gap = out[0][frame] - plain[0][frame];
            assert!(
                (gap - 0.5).abs() < 1e-3,
                "on at {frame}: {gap}, block {block}"
            );
        }
        // Switched off by its lane from beat 2.
        for frame in [beat * 5 / 2, beat * 7 / 2] {
            let gap = out[0][frame] - plain[0][frame];
            assert!(gap.abs() < 1e-3, "off at {frame}: {gap}, block {block}");
        }
    }
}

/// A value change of a pattern channel's console reaches the running plan as a live
/// `TrackChange::PatternConsole` (no new plan) and plays what a build with the new value plays; a
/// change for a channel without a console is refused (`false`: build the session instead).
#[test]
fn a_live_pattern_console_trim_reaches_the_running_plan() {
    use crate::console::{ConsoleDesc, ConsoleParam};
    use crate::session::PatternConsoleDesc;
    let session = |trim_db: f32| {
        let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
        let mut desc = pattern_session(&ons, &offs);
        desc.tracks[1].pattern_consoles.push(PatternConsoleDesc {
            pattern: 0,
            channel: 0,
            console: ConsoleDesc {
                trim_db,
                ..ConsoleDesc::default()
            },
            volume_gate: None,
        });
        desc
    };
    let change = |channel: u8| TrackChange::PatternConsole {
        pattern: 0,
        channel,
        param: ConsoleParam::TrimDb,
        value: -10.5,
    };
    // A plan takes the change on a channel with a console only.
    let mut plan = compile(&session(0.0), 256);
    assert!(plan.apply_change(TrackId(1), change(0)));
    assert!(
        !plan.apply_change(TrackId(1), change(5)),
        "no console there"
    );

    // Three engines in step: `moved` starts at 0 dB and gets the live trim through the
    // command queue, `built` was built at -10.5 dB, `kept` stays at 0 dB.
    let start = |desc: &SessionDesc| {
        let (engine, mut handle) = live_engine(256);
        let mut compiler = SessionCompiler::new();
        let plan = live_plan(&compiler, desc, &engine);
        handle.send_session(&mut compiler, plan).unwrap();
        handle.transport(TransportCommand::Play).unwrap();
        (engine, handle)
    };
    let (mut moved, mut moved_handle) = start(&session(0.0));
    let (mut built, _built_handle) = start(&session(-10.5));
    let (mut kept, _kept_handle) = start(&session(0.0));
    let mut step = || {
        [
            run(&mut moved, 256),
            run(&mut built, 256),
            run(&mut kept, 256),
        ]
    };
    for _ in 0..8 {
        step();
    }
    moved_handle
        .send(Command::SetTrack {
            track: TrackId(1),
            change: change(0),
        })
        .unwrap();
    // The 20 ms ramp (960 frames) settles within 4 blocks; then the live move plays what a
    // build with the new trim plays, and that is not what the old trim played.
    for _ in 0..4 {
        step();
    }
    let energy = |b: &AudioBuffer| -> f64 {
        (0..2)
            .map(|ch| {
                b.channel(ch)
                    .iter()
                    .map(|s| f64::from(*s).powi(2))
                    .sum::<f64>()
            })
            .sum()
    };
    let (mut worst, mut e_moved, mut e_kept) = (0.0f32, 0.0f64, 0.0f64);
    for _ in 0..64 {
        let [a, b, c] = step();
        for ch in 0..2 {
            for (x, y) in a.channel(ch).iter().zip(b.channel(ch)) {
                worst = worst.max((x - y).abs());
            }
        }
        e_moved += energy(&a);
        e_kept += energy(&c);
    }
    assert!(e_kept > 0.0, "the pattern sounds");
    assert!(worst < 1e-4, "live move against a build: {worst}");
    let db = 10.0 * (e_moved / e_kept).log10();
    assert!(db < -1.0, "the trim lowered the sound: {db} dB");
}

/// The first gate on a pattern channel that has no console yet glides in from the plain signal
/// while the pattern plays, like the first gate of a track.
#[test]
fn the_first_gate_of_a_playing_pattern_channel_glides_in() {
    use crate::session::PatternConsoleDesc;
    use crate::volume_gate::VolumeGateDesc;
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut plain = pattern_session(&ons, &offs);
    // Only the pattern's own synth on channel 0: the insert plays the other channel, ungated.
    plain.tracks[1].inserts.clear();
    let mut gated = plain.clone();
    gated.tracks[1].pattern_consoles.push(PatternConsoleDesc {
        pattern: 0,
        channel: 0,
        console: crate::console::ConsoleDesc::default(),
        // Shut from the first beat to the last.
        volume_gate: Some(VolumeGateDesc {
            on: true,
            cycle_beats: 1.0,
            depth: 1.0,
            smooth_ms: 20.0,
            points: vec![
                AutomationPoint::new(0.0, 0.0),
                AutomationPoint::new(1.0, 0.0),
            ],
        }),
    });
    let start = || {
        let (engine, mut handle) = live_engine(256);
        let mut compiler = SessionCompiler::new();
        let plan = live_plan(&compiler, &plain, &engine);
        handle.send_session(&mut compiler, plan).unwrap();
        handle.transport(TransportCommand::Play).unwrap();
        (engine, handle, compiler)
    };
    let level = |b: &AudioBuffer, frames: core::ops::Range<usize>| -> f32 {
        b.channel(0)[frames].iter().map(|s| s.abs()).sum()
    };
    let (mut kept, mut kept_handle, mut kept_compiler) = start();
    let (mut moved, mut moved_handle, mut moved_compiler) = start();
    // Up to a block in which the pattern sounds.
    let mut sounds = false;
    for _ in 0..64 {
        let a = run(&mut kept, 256);
        run(&mut moved, 256);
        sounds = level(&a, 0..256) > 0.1;
        if sounds {
            break;
        }
    }
    assert!(sounds, "the pattern never sounded");
    let plan = live_plan(&kept_compiler, &plain, &kept);
    kept_handle.send_session(&mut kept_compiler, plan).unwrap();
    let plan = live_plan(&moved_compiler, &gated, &moved);
    moved_handle
        .send_session(&mut moved_compiler, plan)
        .unwrap();
    let (a, b) = (run(&mut kept, 256), run(&mut moved, 256));
    let (a, b) = (level(&a, 0..48), level(&b, 0..48));
    assert!(a > 0.01, "the pattern sounds at the change: {a}");
    // 48 of the 960 frames of the glide: still close to the plain signal, not shut at once.
    assert!(b > 0.85 * a && b < a, "a step at the change: {b} of {a}");
    // `smooth_ms` is the glide's time constant (960 frames): after 12 of them it has arrived.
    for _ in 0..48 {
        run(&mut kept, 256);
        run(&mut moved, 256);
    }
    // The next beat with its note: heard without the gate, silent with it.
    let (mut open, mut shut) = (0.0, 0.0);
    for _ in 0..94 {
        open += level(&run(&mut kept, 256), 0..256);
        shut += level(&run(&mut moved, 256), 0..256);
    }
    assert!(open > 1.0, "the pattern plays on: {open}");
    assert!(shut < 1e-4, "the gate shuts the channel: {shut}");
}

// ---------------------------------------------------------------------------------------------
// Clip pitch envelope.

#[test]
fn a_clip_pitch_envelope_moves_the_read_position() {
    // The source is a ramp, so a sample tells which source frame it came from.
    let ramp_source = || -> Arc<dyn ClipSource> {
        let mut buffer = AudioBuffer::new(2, 10 * SPB as usize);
        for ch in 0..2 {
            for (i, s) in buffer.channel_mut(ch).iter_mut().enumerate() {
                *s = i as f32 * 1.0e-6;
            }
        }
        Arc::new(MemoryClipSource::new(Arc::new(buffer), SR))
    };
    let session = |pitch: Vec<(f64, f32)>| {
        let mut desc = SessionDesc::with_master();
        let mut track = TrackDesc::new(TrackId(1), TrackKind::Audio, "A1");
        track.audio_clips.push(audio_clip(0.0, 4.0, ramp_source()));
        track.clip_envelopes.push(crate::clip::ClipEnvelopeDesc {
            clip: 0,
            pitch,
            ..crate::clip::ClipEnvelopeDesc::default()
        });
        desc.tracks.push(track);
        desc.routes.push(to_master(1));
        desc
    };
    let end = 4 * SPB;
    let source_frame = |out: &[Vec<f32>; 2], frame: usize| f64::from(out[0][frame]) * 1.0e6;

    // Without points the clip plays as it is.
    let plain = render(compile(&session(Vec::new()), 512), end, 512);
    assert!((source_frame(&plain, 30_000) - 30_000.0).abs() < 1.0);

    // An octave up: the clip is at twice the source frame.
    let octave = render(compile(&session(vec![(0.0, 12.0)]), 512), end, 512);
    assert!((source_frame(&octave, 30_000) - 60_000.0).abs() < 2.0);

    // A rise from 0 to +12 over the first beat: the position is the integral of the speed.
    let rising = session(vec![(0.0, 0.0), (1.0, 12.0)]);
    let out = render(compile(&rising, 512), end, 512);
    let beat = SPB as f64;
    let at_beat = beat / core::f64::consts::LN_2;
    assert!((source_frame(&out, SPB as usize) - at_beat).abs() < 2.0);
    assert!((source_frame(&out, SPB as usize + 1_000) - (at_beat + 2_000.0)).abs() < 2.0);
    // The result does not depend on the block size.
    for block in [37u32, 1000] {
        assert_eq!(
            render(compile(&rising, 512), end, block),
            out,
            "block {block}"
        );
    }
}

// Remote control of parameters by MIDI controllers.

fn live_cc(track: u64, channel: u8, controller: u8, value: u8) -> crate::engine::LiveMidiEvent {
    crate::engine::LiveMidiEvent {
        track: TrackId(track),
        body: EventBody::ControlChange {
            channel,
            controller,
            value: hyperion_core::event::scale::up7(value),
        },
        host_time_ns: 0,
        port: 0,
    }
}

/// An instrument track whose second insert records its parameter events; a remote mapping moves
/// that insert's parameter 3.
fn remote_session(
    seen: &Arc<std::sync::Mutex<Vec<(i64, f64)>>>,
    controller: Option<u8>,
    smoothing_ms: f32,
) -> (SessionDesc, crate::session::RemoteLearn) {
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut desc = SessionDesc::with_master();
    let mut track = instrument_track(1, synth_insert(1, &ons, &offs), &[]);
    let recorder = Arc::clone(seen);
    track.inserts.push(InsertDesc::new(
        InsertId(2),
        Arc::new(move || {
            Box::new(ParamRecorder {
                seen: Arc::clone(&recorder),
            })
        }),
        BusLayout::stereo_effect(),
    ));
    let learn = crate::session::RemoteLearn::default();
    track
        .remote_mappings
        .push(crate::session::RemoteMappingDesc {
            insert: InsertId(2),
            param: hyperion_core::ParamId(3),
            channel: 0,
            controller,
            curve: crate::session::RemoteCurve::Linear,
            smoothing_ms,
            learn: learn.clone(),
        });
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    (desc, learn)
}

#[test]
fn a_live_controller_moves_the_mapped_parameter() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let taken = |seen: &Arc<std::sync::Mutex<Vec<(i64, f64)>>>| -> Vec<f64> {
        seen.lock().unwrap().drain(..).map(|(_, v)| v).collect()
    };
    let (desc, learn) = remote_session(&seen, None, 0.0);
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let mut sender = handle.take_live_midi_sender().unwrap();

    // Nothing arrived: the parameter is left alone (the transport is stopped throughout).
    run(&mut engine, 256);
    assert!(taken(&seen).is_empty());
    assert_eq!(learn.learned(), None);

    // The first controller is adopted; its value reaches the insert once.
    assert!(sender.send(live_cc(1, 4, 20, 64)));
    run(&mut engine, 256);
    assert_eq!(taken(&seen), [f64::from(64.0f32 / 127.0)]);
    assert_eq!(learn.learned(), Some(20));
    run(&mut engine, 256);
    assert!(taken(&seen).is_empty());

    // A session update that still describes a learning mapping keeps the adopted controller
    // and the value.
    let (desc, learn) = remote_session(&seen, None, 0.0);
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    run(&mut engine, 256);
    assert_eq!(learn.learned(), Some(20));
    assert!(taken(&seen).is_empty());
    assert!(sender.send(live_cc(1, 4, 21, 0)));
    assert!(sender.send(live_cc(1, 9, 20, 127)));
    run(&mut engine, 256);
    assert_eq!(taken(&seen), [1.0]);
}

#[test]
fn a_live_controller_moves_an_audio_tracks_effect_parameter() {
    // An audio track's chain hears live MIDI too, so
    // its remote mappings work (an effect knob on a controller).
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut desc = SessionDesc::with_master();
    let mut track = audio_track(1, 0.0);
    let recorder = Arc::clone(&seen);
    track.inserts.push(InsertDesc::new(
        InsertId(2),
        Arc::new(move || {
            Box::new(ParamRecorder {
                seen: Arc::clone(&recorder),
            })
        }),
        BusLayout::stereo_effect(),
    ));
    track
        .remote_mappings
        .push(crate::session::RemoteMappingDesc {
            insert: InsertId(2),
            param: hyperion_core::ParamId(3),
            channel: 0,
            controller: Some(11),
            curve: crate::session::RemoteCurve::Linear,
            smoothing_ms: 0.0,
            learn: crate::session::RemoteLearn::default(),
        });
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let mut sender = handle.take_live_midi_sender().unwrap();
    assert!(sender.send(live_cc(1, 0, 11, 127)));
    run(&mut engine, 256);
    let values: Vec<f64> = seen.lock().unwrap().iter().map(|(_, v)| *v).collect();
    assert_eq!(values, [1.0]);
}

#[test]
fn a_smoothed_remote_value_arrives_over_several_blocks() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    // 256 frames at 48 kHz are 5.33 ms: a quarter of the smoothing time per block.
    let block_ms = 256.0 * 1000.0 / 48_000.0;
    let (desc, _learn) = remote_session(&seen, Some(7), 4.0 * block_ms);
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let mut sender = handle.take_live_midi_sender().unwrap();
    assert!(sender.send(live_cc(1, 0, 7, 0)));
    run(&mut engine, 256);
    assert!(sender.send(live_cc(1, 0, 7, 127)));
    for _ in 0..3 {
        run(&mut engine, 256);
    }
    let values: Vec<f64> = seen.lock().unwrap().iter().map(|(_, v)| *v).collect();
    assert_eq!(values.len(), 4, "{values:?}");
    assert_eq!(values[0], 0.0);
    for (value, expected) in values[1..].iter().zip([0.25, 0.4375, 0.578_125]) {
        assert!((value - expected).abs() < 1e-5, "{values:?}");
    }
}

#[test]
fn clip_stage_slots_play_through_their_tracks() {
    use crate::audition::AuditionSource;
    use crate::stage::{
        FollowAction, LaunchMode, StageContentDesc, StageMaterial, StageNote, StageRequest,
        StageRt, StageSlotDesc, StageSync, StageView,
    };
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut desc = SessionDesc::with_master();
    desc.tracks
        .push(TrackDesc::new(TrackId(1), TrackKind::Audio, "A"));
    desc.tracks
        .push(instrument_track(2, synth_insert(1, &ons, &offs), &[]));
    desc.routes.push(to_master(1));
    desc.routes.push(to_master(2));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();

    let slot = |uid, track, material| StageSlotDesc {
        uid,
        scene: 0,
        track: TrackId(track),
        loop_beats: 4.0,
        recorded_bpm: 120.0,
        follow: FollowAction::default(),
        launch_mode: LaunchMode::Trigger,
        quantize_beats: Some(0.0),
        material,
    };
    let source = Arc::new(AuditionSource::new(vec![vec![0.5; 5 * SPB as usize]], SR).unwrap());
    let content = StageContentDesc {
        slots: vec![
            slot(
                1,
                1,
                StageMaterial::Audio {
                    source,
                    offset_seconds: 0.0,
                    material_beats: 4.0,
                    gain: 1.0,
                },
            ),
            slot(
                2,
                2,
                StageMaterial::Midi {
                    notes: vec![StageNote {
                        start: 0.0,
                        length: 1.0,
                        key: 60,
                        velocity: 1.0,
                        channel: 0,
                    }],
                },
            ),
        ],
        ..StageContentDesc::default()
    };
    let view = StageView::new();
    handle
        .set_stage(StageRt::new(&content, &view, SR, 256))
        .unwrap();
    for uid in [1, 2] {
        handle
            .stage_request(StageRequest::Launch {
                uid,
                sync: StageSync::Quantize,
            })
            .unwrap();
    }

    // The transport stands still: the launches wait.
    let out = run(&mut engine, 256);
    assert!(out.channel(0).iter().all(|s| *s == 0.0));
    assert_eq!(view.column(TrackId(1)).pending, 1);
    assert_eq!(ons.load(Ordering::Relaxed), 0);

    // Rolling: both slots start with the block.
    handle.transport(TransportCommand::Play).unwrap();
    run(&mut engine, 256);
    let out = run(&mut engine, 256);
    assert_eq!(view.column(TrackId(1)).playing, 1);
    assert_eq!(view.column(TrackId(2)).playing, 2);
    let level = out.channel(0)[255];
    assert!(level > 0.1, "{level}");
    assert!(out.channel(0).iter().all(|s| (*s - level).abs() < 1e-6));
    assert!((out.channel(1)[255] - level).abs() < 1e-6);
    assert_eq!(ons.load(Ordering::Relaxed), 1);
    assert_eq!(offs.load(Ordering::Relaxed), 0);

    // An empty stage takes over: the audio stops, the note ends.
    handle
        .set_stage(StageRt::new(&StageContentDesc::default(), &view, SR, 256))
        .unwrap();
    run(&mut engine, 256);
    assert_eq!(offs.load(Ordering::Relaxed), 1);
    assert_eq!(view.column(TrackId(1)).playing, 0);
    assert!(!view.any_playing());
    assert!(handle.collect_garbage() >= 1);
}

/// Adds a constant to its output; counts its blocks and resets and records the controllers
/// it receives as `(channel, controller)`.
struct ResetProbe {
    calls: Arc<AtomicU32>,
    resets: Arc<AtomicU32>,
    controllers: Arc<std::sync::Mutex<Vec<(u8, u8)>>>,
}

impl Processor for ResetProbe {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        self.calls.fetch_add(1, Ordering::Relaxed);
        for event in ctx.events_in {
            if let EventBody::ControlChange {
                channel,
                controller,
                ..
            } = event.body
            {
                self.controllers.lock().unwrap().push((channel, controller));
            }
        }
        for ch in 0..ctx.main.num_channels() {
            for s in ctx.main.channel_mut(ch).iter_mut() {
                *s += 0.5;
            }
        }
        ProcessStatus::Continue
    }

    fn reset(&mut self) {
        self.resets.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn an_insert_is_reset_suspended_and_silenced_on_request() {
    let (calls, resets) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let controllers = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(1), TrackKind::Instrument, "I");
    let probe = (
        Arc::clone(&calls),
        Arc::clone(&resets),
        Arc::clone(&controllers),
    );
    track.inserts.push(InsertDesc::new(
        InsertId(1),
        Arc::new(move || {
            Box::new(ResetProbe {
                calls: Arc::clone(&probe.0),
                resets: Arc::clone(&probe.1),
                controllers: Arc::clone(&probe.2),
            })
        }),
        BusLayout::stereo_instrument(),
    ));
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).unwrap();
    let change = |handle: &mut EngineHandle, change: TrackChange| {
        handle
            .send(Command::SetTrack {
                track: TrackId(1),
                change,
            })
            .unwrap();
    };
    let insert = InsertId(1);

    let out = run(&mut engine, 256);
    let level = out.channel(0)[255];
    assert!(level > 0.1, "{level}");
    assert_eq!(resets.load(Ordering::Relaxed), 0);

    // Reset: once, in front of the next block, which fades in.
    change(&mut handle, TrackChange::InsertReset { insert });
    let out = run(&mut engine, 256);
    assert_eq!(resets.load(Ordering::Relaxed), 1);
    assert_eq!(out.channel(0)[0], 0.0);
    assert!(out.channel(0)[40] > 0.0 && out.channel(0)[40] < level);
    assert!((out.channel(0)[255] - level).abs() < 1e-6);
    run(&mut engine, 256);
    assert_eq!(resets.load(Ordering::Relaxed), 1);

    // Suspended: the processor is not called any more, and the control side is told.
    assert_eq!(meters.insert_suspended(insert), Some(false));
    change(
        &mut handle,
        TrackChange::InsertSuspend {
            insert,
            suspended: true,
        },
    );
    let before = calls.load(Ordering::Relaxed);
    let out = run(&mut engine, 256);
    assert_eq!(calls.load(Ordering::Relaxed), before);
    assert_eq!(meters.insert_suspended(insert), Some(true));
    // Its last output fades out instead of stopping dead.
    assert!(out.channel(0)[0] > 0.9 * level && out.channel(0)[0] < level);
    assert!(out.channel(0)[..96].windows(2).all(|w| w[1] < w[0]));
    assert!(out.channel(0)[96..].iter().all(|s| *s == 0.0));
    let out = run(&mut engine, 256);
    assert!(out.channel(0).iter().all(|s| *s == 0.0));

    // A session update in between leaves it suspended.
    let plan = live_plan(&compiler, &desc, &engine);
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).unwrap();
    run(&mut engine, 256);
    assert_eq!(calls.load(Ordering::Relaxed), before);
    assert_eq!(meters.insert_suspended(insert), Some(true));

    // Resumed: back in the path with a fade-in.
    change(
        &mut handle,
        TrackChange::InsertSuspend {
            insert,
            suspended: false,
        },
    );
    let out = run(&mut engine, 256);
    assert_eq!(calls.load(Ordering::Relaxed), before + 1);
    assert_eq!(meters.insert_suspended(insert), Some(false));
    assert_eq!(out.channel(0)[0], 0.0);
    assert!((out.channel(0)[255] - level).abs() < 1e-6);
    assert_eq!(meters.insert_suspended(InsertId(99)), None);

    // All notes off: sustain off, all sound off and all notes off on every channel, once.
    assert!(controllers.lock().unwrap().is_empty());
    change(&mut handle, TrackChange::AllNotesOff);
    run(&mut engine, 256);
    run(&mut engine, 256);
    let seen = controllers.lock().unwrap().clone();
    let expected: Vec<(u8, u8)> = (0..16u8)
        .flat_map(|channel| [64u8, 120, 123].map(|controller| (channel, controller)))
        .collect();
    assert_eq!(seen, expected);
}

/// For adding and removing an ARA clip while playing: a slot of a clip's own effect chain is
/// suspended and resumed during playback with `ClipInsertSuspend` and its mix moved with
/// `ClipInsertMix`, addressed by track, clip and slot. No output sample steps by more than
/// 0.01; while suspended the output is exactly the session without that slot; the other
/// clip's chain on the same track and the other track's clip chain play on untouched; a
/// session update keeps the slot suspended; a wrong clip address changes nothing.
#[test]
fn a_clip_chain_slot_is_suspended_and_mixed_during_playback_without_a_step() {
    const BLOCK: u32 = 256;
    // Track 1: clip 0 through slot 50 (+0.3), clip 1 through slot 51 (+0.2, mix 0.5); track
    // 2: its clip through slot 52 (+0.15). `without` leaves slot 50 out.
    let session = |probes: &[Arc<OffsetProbe>; 3], without: bool| {
        let mut desc = SessionDesc::with_master();
        let mut one = audio_track(1, 0.25);
        one.audio_clips
            .push(audio_clip(0.0, 8.0, dc_source(0.1, 10 * SPB as usize)));
        let mut fifty = offset_insert(50, 0.3, &probes[0]);
        fifty.bypass = without;
        let chain = |clip: usize, insert: InsertDesc| crate::session::ClipChainDesc {
            clip,
            inserts: vec![insert],
            bypassed: false,
            mix: 1.0,
            input_gain: 1.0,
            output_gain: 1.0,
            slot_lanes: Vec::new(),
        };
        // Slot 51 blends at its own mix, so it has its dry path.
        let mut fifty_one = offset_insert(51, 0.2, &probes[1]);
        fifty_one.mix = 0.5;
        one.clip_chains.push(chain(0, fifty));
        one.clip_chains.push(chain(1, fifty_one));
        let mut two = audio_track(2, 0.05);
        two.clip_chains
            .push(chain(0, offset_insert(52, 0.15, &probes[2])));
        desc.tracks.push(one);
        desc.tracks.push(two);
        desc.routes.push(to_master(1));
        desc.routes.push(to_master(2));
        desc
    };
    struct Rig {
        engine: Engine,
        handle: EngineHandle,
        compiler: SessionCompiler,
        probes: [Arc<OffsetProbe>; 3],
        meters: Arc<MeterBank>,
        desc: SessionDesc,
    }
    let rig = |without: bool| {
        let probes: [Arc<OffsetProbe>; 3] = Default::default();
        let desc = session(&probes, without);
        let (engine, mut handle) = live_engine(BLOCK);
        let mut compiler = SessionCompiler::new();
        let plan = live_plan(&compiler, &desc, &engine);
        let meters = plan.meters();
        handle.send_session(&mut compiler, plan).unwrap();
        handle.transport(TransportCommand::Play).unwrap();
        Rig {
            engine,
            handle,
            compiler,
            probes,
            meters,
            desc,
        }
    };
    let (mut reference, mut without, mut subject) = (rig(false), rig(true), rig(false));
    let change = |rig: &mut Rig, change: TrackChange| {
        rig.handle
            .send(Command::SetTrack {
                track: TrackId(1),
                change,
            })
            .unwrap();
    };
    // One block of every rig; the subject's samples are kept for the step check.
    let mut heard: Vec<f32> = Vec::new();
    let mut block = |reference: &mut Rig, without: &mut Rig, subject: &mut Rig| {
        let out = [&mut *reference, &mut *without, &mut *subject]
            .map(|r| run(&mut r.engine, BLOCK).channel(0).to_vec());
        heard.extend_from_slice(&out[2]);
        out
    };
    let same = |a: &[f32], b: &[f32]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-6);
    let frames = |rig: &Rig, slot: usize| rig.probes[slot].frames.load(Ordering::Relaxed);
    for _ in 0..4 {
        let [r, _, s] = block(&mut reference, &mut without, &mut subject);
        assert!(same(&s, &r));
    }
    // The step check starts at the last sample of the warm-up.
    let settled = 4 * BLOCK as usize - 1;
    let [r, w, _] = block(&mut reference, &mut without, &mut subject);
    assert!(!same(&r, &w), "slot 50 is heard");

    // A wrong clip address (slot 50 is in clip 0's chain) changes nothing.
    let wrong = TrackChange::ClipInsertSuspend {
        midi: false,
        clip: 1,
        insert: InsertId(50),
        suspended: true,
    };
    change(&mut subject, wrong);
    let [r, _, s] = block(&mut reference, &mut without, &mut subject);
    assert!(same(&s, &r));
    assert_eq!(subject.meters.insert_suspended(InsertId(50)), Some(false));

    // Suspended: slot 50 is not called any more and fades out; then the output is the
    // session without it, and slots 51 and 52 run on.
    let suspend = |suspended: bool| TrackChange::ClipInsertSuspend {
        midi: false,
        clip: 0,
        insert: InsertId(50),
        suspended,
    };
    change(&mut subject, suspend(true));
    let called = frames(&subject, 0);
    let others = (frames(&subject, 1), frames(&subject, 2));
    let [_, w, s] = block(&mut reference, &mut without, &mut subject);
    assert_eq!(subject.meters.insert_suspended(InsertId(50)), Some(true));
    assert!(!same(&s[..96], &w[..96]), "the slot fades out");
    assert!(same(&s[96..], &w[96..]));
    for _ in 0..3 {
        let [_, w, s] = block(&mut reference, &mut without, &mut subject);
        assert!(same(&s, &w));
    }
    assert_eq!(frames(&subject, 0), called);
    assert_eq!(
        (frames(&subject, 1), frames(&subject, 2)),
        (
            others.0 + u64::from(4 * BLOCK),
            others.1 + u64::from(4 * BLOCK)
        )
    );

    // A session update keeps it suspended.
    let plan = live_plan(&subject.compiler, &subject.desc, &subject.engine);
    let meters = plan.meters();
    subject
        .handle
        .send_session(&mut subject.compiler, plan)
        .unwrap();
    subject.meters = meters;
    let [_, w, s] = block(&mut reference, &mut without, &mut subject);
    assert!(same(&s, &w));
    assert_eq!(frames(&subject, 0), called);
    assert_eq!(subject.meters.insert_suspended(InsertId(50)), Some(true));

    // Resumed: it cross-fades back in, then the output is the whole session again.
    change(&mut subject, suspend(false));
    let [r, _, s] = block(&mut reference, &mut without, &mut subject);
    assert_eq!(subject.meters.insert_suspended(InsertId(50)), Some(false));
    assert_eq!(frames(&subject, 0), called + u64::from(BLOCK));
    assert!(!same(&s[..96], &r[..96]), "the slot fades in");
    assert!(same(&s[96..], &r[96..]));

    // The mix of slot 51 (it has its dry path): fully dry, then back to its own mix.
    let mix = |mix: f32| TrackChange::ClipInsertMix {
        midi: false,
        clip: 1,
        insert: InsertId(51),
        mix,
    };
    change(&mut subject, mix(0.0));
    block(&mut reference, &mut without, &mut subject);
    let [r, _, s] = block(&mut reference, &mut without, &mut subject);
    assert!(!same(&s, &r), "slot 51 went dry");
    change(&mut subject, mix(0.5));
    block(&mut reference, &mut without, &mut subject);
    let [r, _, s] = block(&mut reference, &mut without, &mut subject);
    assert!(same(&s, &r));

    // No step above 0.01 anywhere once the clips play.
    let step = heard[settled..]
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0f32, f32::max);
    assert!(step <= 0.01, "largest step {step}");
}

/// A track effect insert resumed during playback (`InsertSuspend`) cross-fades from the signal
/// that passed it by into its output instead of fading in from silence: no output sample
/// steps by more than 0.01, also when a session update comes between the resume and the
/// next block. The insert is not called while suspended and plays at its old level after.
#[test]
fn a_resumed_track_effect_insert_cross_fades_without_a_step() {
    const BLOCK: u32 = 256;
    let probe = Arc::new(OffsetProbe::default());
    let mut desc = SessionDesc::with_master();
    let mut track = audio_track(1, 0.25);
    track.inserts.push(offset_insert(5, 0.3, &probe));
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(BLOCK);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let suspend = |handle: &mut EngineHandle, suspended: bool| {
        handle
            .send(Command::SetTrack {
                track: TrackId(1),
                change: TrackChange::InsertSuspend {
                    insert: InsertId(5),
                    suspended,
                },
            })
            .unwrap();
    };
    let mut heard: Vec<f32> = Vec::new();
    let mut block = |engine: &mut Engine| {
        let out = run(engine, BLOCK).channel(0).to_vec();
        heard.extend_from_slice(&out);
        out
    };
    let mut wet = 0.0;
    for _ in 0..4 {
        wet = block(&mut engine)[BLOCK as usize - 1];
    }
    let frames = || probe.frames.load(Ordering::Relaxed);

    // Twice: suspended for three blocks, then resumed; the second time a session update
    // comes between the resume and the next block.
    for update in [false, true] {
        suspend(&mut handle, true);
        let called = frames();
        let mut passing = 0.0;
        for _ in 0..3 {
            passing = block(&mut engine)[BLOCK as usize - 1];
        }
        assert_eq!(frames(), called);
        assert_eq!(meters.insert_suspended(InsertId(5)), Some(true));
        assert!(wet - passing > 0.1, "the insert is out: {wet} -> {passing}");

        suspend(&mut handle, false);
        if update {
            let plan = live_plan(&compiler, &desc, &engine);
            handle.send_session(&mut compiler, plan).unwrap();
        }
        let out = block(&mut engine);
        assert_eq!(frames(), called + u64::from(BLOCK));
        // The first sample sits next to the signal that passed the insert by, not at 0.
        assert!((out[0] - passing).abs() < 0.01, "{} vs {passing}", out[0]);
        assert!((out[BLOCK as usize - 1] - wet).abs() < 1e-6);
        block(&mut engine);
    }

    // No step above 0.01 once the clip plays (from the end of the first block).
    let step = heard[BLOCK as usize - 1..]
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0f32, f32::max);
    assert!(step <= 0.01, "largest step {step}");
}

/// The resume cross-fade keeps [`process::RESUME_CHANNELS`] channels: every insert signal
/// path (a track's, a clip chain's) is at most that wide, and every one of those channels
/// cross-fades from what entered the insert to its output.
#[test]
fn insert_signal_paths_fit_the_resume_cross_fade() {
    let layout = graph::track_layout(2);
    for bus in layout.inputs.iter().chain(&layout.outputs) {
        assert!(bus.channels() <= process::RESUME_CHANNELS);
    }
    let chain = ClipChainRt::new(Vec::new(), 1.0, 1.0, 1.0, 64);
    assert!(chain.wet.num_channels() <= process::RESUME_CHANNELS);

    // What enters: 0.2, 0.4; what the insert gives: 0.5 more.
    let mut buffer = AudioBuffer::new(process::RESUME_CHANNELS, 128);
    let mut view = buffer.view_mut();
    for (ch, samples) in view.channels_mut().enumerate() {
        #[allow(clippy::cast_precision_loss, reason = "two channels")]
        samples.fill(0.2 * (ch + 1) as f32);
    }
    let mut kept = [[0.0f32; INSERT_FADE_FRAMES]; process::RESUME_CHANNELS];
    process::keep_entering(&view, &mut kept);
    for samples in view.channels_mut() {
        for s in samples.iter_mut() {
            *s += 0.5;
        }
    }
    process::resume_from(&kept, &mut view);
    for ch in 0..process::RESUME_CHANNELS {
        let samples = view.channel(ch);
        #[allow(clippy::cast_precision_loss, reason = "two channels")]
        let entered = 0.2 * (ch + 1) as f32;
        assert!((samples[0] - entered).abs() < 0.01, "channel {ch}");
        assert!(samples.windows(2).all(|w| (w[1] - w[0]).abs() <= 0.01));
        assert!(
            samples[INSERT_FADE_FRAMES..]
                .iter()
                .all(|s| (s - entered - 0.5).abs() < 1e-6)
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Clip read ratio.

/// 1.x: a clip whose file runs at another sample rate, with pitch and
/// fine tune, is read at `sourceSR / outputSR * 2^((pitch + fine / 100) / 12)` from its file
/// offset.
#[test]
fn a_pitched_clip_on_another_sample_rate_is_read_at_the_legacy_ratio() {
    // The source is a ramp at 44.1 kHz, so a sample tells which source frame it came from.
    let session = |pitch: f32, fine: f32, offset_seconds: f64| {
        let mut buffer = AudioBuffer::new(2, 220_500);
        for ch in 0..2 {
            for (i, s) in buffer.channel_mut(ch).iter_mut().enumerate() {
                *s = i as f32 * 1.0e-6;
            }
        }
        let source: Arc<dyn ClipSource> =
            Arc::new(MemoryClipSource::new(Arc::new(buffer), 44_100.0));
        let mut clip = audio_clip(0.0, 4.0, source);
        clip.params.pitch_semitones = pitch;
        clip.params.fine_tune_cents = fine;
        clip.params.file_offset_seconds = offset_seconds;
        let mut desc = SessionDesc::with_master();
        let mut track = TrackDesc::new(TrackId(1), TrackKind::Audio, "A1");
        track.audio_clips.push(clip);
        desc.tracks.push(track);
        desc.routes.push(to_master(1));
        desc
    };
    let end = 2 * SPB;
    let source_frame = |out: &[Vec<f32>; 2], frame: usize| f64::from(out[0][frame]) * 1.0e6;
    let native = 44_100.0 / SR;

    // Only the rate differs.
    let plain = render(compile(&session(0.0, 0.0, 0.0), 512), end, 512);
    assert!((source_frame(&plain, 30_000) - 30_000.0 * native).abs() < 1.0);

    // Seven semitones and fifty cents up, from half a second into the file.
    let ratio = native * 2f64.powf(7.5 / 12.0);
    let pitched = session(7.0, 50.0, 0.5);
    let out = render(compile(&pitched, 512), end, 512);
    for frame in [10_000usize, 20_000, 40_000] {
        let want = 22_050.0 + frame as f64 * ratio;
        let got = source_frame(&out, frame);
        assert!((got - want).abs() < 1.0, "frame {frame}: {got} != {want}");
    }
    // The result does not depend on the block size.
    for block in [37u32, 1000] {
        assert_eq!(
            render(compile(&pitched, 512), end, block),
            out,
            "block {block}"
        );
    }
}

#[test]
fn the_first_insert_hears_only_its_midi_input_channel() {
    // Two notes: beat 1 on channel 1, beat 3 on channel 2.
    let session = |midi_channel: u8, ons: &Arc<AtomicU32>, offs: &Arc<AtomicU32>| {
        let mut insert = synth_insert(1, ons, offs);
        insert.midi_channel = midi_channel;
        let mut track = instrument_track(1, insert, &[(1.0, 1.0, 127), (3.0, 0.5, 64)]);
        track.midi_clips[0].notes[0].channel = 1;
        track.midi_clips[0].notes[1].channel = 2;
        let mut desc = SessionDesc::with_master();
        desc.tracks.push(track);
        desc.routes.push(to_master(1));
        desc
    };
    let spb = SPB as usize;
    let counters = || (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));

    // Channel 2: the first note is not heard, its release still arrives.
    let (ons, offs) = counters();
    let out = render(compile(&session(2, &ons, &offs), 512), 4 * SPB, 100);
    assert_eq!(out[0][spb], 0.0);
    assert!(close(out[0][3 * spb], 0.1 * 64.0 / 127.0));
    assert_eq!(ons.load(Ordering::Relaxed), 1);
    assert_eq!(offs.load(Ordering::Relaxed), 2);

    // Channel 1 hears the other note; no MPE zone was announced, so channel 2 stays out.
    let (ons, offs) = counters();
    let out = render(compile(&session(1, &ons, &offs), 512), 4 * SPB, 100);
    assert!(close(out[0][spb], 0.1));
    assert_eq!(out[0][3 * spb], 0.0);
    assert_eq!(ons.load(Ordering::Relaxed), 1);

    // 0 and values that are no channel hear everything.
    for all in [0, 17] {
        let (ons, offs) = counters();
        render(compile(&session(all, &ons, &offs), 512), 4 * SPB, 100);
        assert_eq!(ons.load(Ordering::Relaxed), 2);
        assert_eq!(offs.load(Ordering::Relaxed), 2);
    }
}

/// 1.x: every slot of the chain gets the track's MIDI, each
/// through its own input channel.
#[test]
fn every_insert_hears_the_track_midi_through_its_own_channel() {
    let counters = || (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let (first_ons, first_offs) = counters();
    let (second_ons, second_offs) = counters();
    let (third_ons, third_offs) = counters();
    // The first insert hears channel 1, the second channel 2, the third all of them.
    let mut first = synth_insert(1, &first_ons, &first_offs);
    first.midi_channel = 1;
    let mut track = instrument_track(1, first, &[(1.0, 1.0, 127), (3.0, 0.5, 64)]);
    track.midi_clips[0].notes[0].channel = 1;
    track.midi_clips[0].notes[1].channel = 2;
    let mut second = synth_insert(2, &second_ons, &second_offs);
    second.midi_channel = 2;
    track.inserts.push(second);
    track.inserts.push(synth_insert(3, &third_ons, &third_offs));
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    render(compile(&desc, 512), 4 * SPB, 100);
    let count = |c: &Arc<AtomicU32>| c.load(Ordering::Relaxed);
    // Each filtered insert gets its note; every release reaches every insert.
    assert_eq!((count(&first_ons), count(&first_offs)), (1, 2));
    assert_eq!((count(&second_ons), count(&second_offs)), (1, 2));
    assert_eq!((count(&third_ons), count(&third_offs)), (2, 2));
}

/// As in 1.x: an insert on channel 1, the master channel of the
/// MPE lower zone, plays an expressive member-channel note of a clip (the clip announces the
/// zone) and live input on another member channel once a zone is announced; without the zone
/// both stay out.
#[test]
fn an_insert_on_channel_1_plays_member_channel_notes_inside_the_mpe_zone() {
    let spb = SPB as usize;
    // Offline: an expressive note on channel 3 at beat 1 sounds; a plain one does not.
    let session = |expressive: bool, ons: &Arc<AtomicU32>, offs: &Arc<AtomicU32>| {
        let mut insert = synth_insert(1, ons, offs);
        insert.midi_channel = 1;
        let mut track = instrument_track(1, insert, &[(1.0, 1.0, 127)]);
        track.midi_clips[0].notes[0].channel = 3;
        track.midi_clips[0].notes[0].expressive = expressive;
        let mut desc = SessionDesc::with_master();
        desc.tracks.push(track);
        desc.routes.push(to_master(1));
        desc
    };
    let peak = |out: &[Vec<f32>; 2]| {
        out[0][spb..2 * spb]
            .iter()
            .fold(0.0f32, |a, s| a.max(s.abs()))
    };
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let out = render(compile(&session(true, &ons, &offs), 512), 3 * SPB, 512);
    assert!(peak(&out) > 1.0e-4, "the member-channel note was silent");
    assert!(close(out[0][spb + 10], 0.1));
    assert_eq!(ons.load(Ordering::Relaxed), 1);
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let out = render(compile(&session(false, &ons, &offs), 512), 3 * SPB, 512);
    assert_eq!(peak(&out), 0.0, "no zone, yet channel 3 passed");
    assert_eq!(ons.load(Ordering::Relaxed), 0);

    // Live: a note on channel 5 passes once the zone is announced on channel 1.
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut insert = synth_insert(1, &ons, &offs);
    insert.midi_channel = 1;
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(instrument_track(1, insert, &[]));
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let mut sender = handle.take_live_midi_sender().unwrap();
    let live = |body: EventBody| crate::engine::LiveMidiEvent {
        track: TrackId(1),
        body,
        host_time_ns: 0,
        port: 0,
    };
    let member_note = |key: u8| {
        live(EventBody::NoteOn {
            channel: 4,
            key,
            velocity: 1.0,
            note_id: -1,
            tuning: 0.0,
        })
    };
    run(&mut engine, 256);
    assert!(sender.send(member_note(70)));
    let out = run(&mut engine, 256);
    assert_eq!(out.channel(0)[128], 0.0, "no zone, yet channel 5 passed");
    assert_eq!(ons.load(Ordering::Relaxed), 0);
    for (controller, value) in [(101u8, 0u8), (100, 6), (6, 15), (101, 127), (100, 127)] {
        assert!(sender.send(live(EventBody::ControlChange {
            channel: 0,
            controller,
            value: hyperion_core::event::scale::up7(value),
        })));
    }
    assert!(sender.send(member_note(71)));
    let out = run(&mut engine, 256);
    assert!(close(out.channel(0)[128], 0.1));
    assert_eq!(ons.load(Ordering::Relaxed), 1);
}

/// A MIDI effect: every event it hears leaves it, a note-on at half velocity; it also reports
/// a parameter change (which is not MIDI).
struct MidiHalver;

impl Processor for MidiHalver {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for event in ctx.events_in {
            let mut out = *event;
            if let EventBody::NoteOn { velocity, .. } = &mut out.body {
                *velocity *= 0.5;
            }
            let _ = ctx.events_out.push(out);
        }
        let _ = ctx.events_out.push(hyperion_core::Event::new(
            0,
            EventBody::Param {
                id: ParamId(1),
                value: 0.5,
            },
        ));
        ProcessStatus::Continue
    }
}

/// 1.x: a slot that hears every channel and sends MIDI processes
/// the chain's MIDI in place, so the inserts behind it hear what it sent.
#[test]
fn a_midi_effect_insert_feeds_the_inserts_behind_it() {
    let session = |midi_out: bool, midi_channel: u8, host: bool, ons: &Arc<AtomicU32>| {
        let mut halver = InsertDesc::new(
            InsertId(1),
            Arc::new(|| -> Box<dyn Processor> { Box::new(MidiHalver) }),
            BusLayout::stereo_effect(),
        );
        halver.midi_out = midi_out;
        halver.midi_channel = midi_channel;
        let offs = Arc::new(AtomicU32::new(0));
        let mut track = instrument_track(1, halver, &[(1.0, 1.0, 127)]);
        track.inserts.push(synth_insert(2, ons, &offs));
        if host {
            track.instrument_host = Some(InstrumentHost::default());
        }
        let mut desc = SessionDesc::with_master();
        desc.tracks.push(track);
        desc.routes.push(to_master(1));
        desc
    };
    let spb = SPB as usize;
    let level = |midi_out, midi_channel, host| {
        let ons = Arc::new(AtomicU32::new(0));
        let out = render(
            compile(&session(midi_out, midi_channel, host, &ons), 512),
            3 * SPB,
            100,
        );
        assert_eq!(ons.load(Ordering::Relaxed), 1);
        out[0][spb + 10]
    };
    // The synth behind plays what the effect sent: the note at half velocity.
    assert!(close(level(true, 0, false), 0.05));
    // Without a MIDI output, on one input channel, or adapted (the first insert of an
    // instrument track with a host): the synth hears the track's own MIDI.
    assert!(close(level(false, 0, false), 0.1));
    assert!(close(level(true, 1, false), 0.1));
    assert!(close(level(true, 0, true), 0.1));
}

/// 1.x: in Pattern mode the arrangement's clips are silent; the
/// mode is the engine's, so a new session keeps it.
#[test]
fn pattern_mode_silences_the_arrangement_clips_and_outlives_a_new_session() {
    use crate::transport::PlayMode;
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut desc = pattern_session(&ons, &offs);
    desc.tracks.push(audio_track(9, 0.5));
    desc.routes.push(to_master(9));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle
        .send(Command::SetPlayMode(PlayMode::Pattern))
        .unwrap();
    // An empty pattern plays (into the master), so only the arrangement could be heard.
    handle.send(Command::SetActivePattern(1)).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let blocks_per_pass = u32::try_from(4 * SPB / 256).unwrap();
    let mut loudest = 0.0f32;
    for _ in 0..blocks_per_pass {
        let out = run(&mut engine, 256);
        loudest = out.channel(0).iter().fold(loudest, |m, s| m.max(s.abs()));
    }
    assert_eq!(ons.load(Ordering::Relaxed), 0, "pattern clips");
    assert_eq!(loudest, 0.0, "audio clips");

    // A new session plays in Pattern mode too.
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    for _ in 0..4 {
        run(&mut engine, 256);
    }
    assert_eq!(ons.load(Ordering::Relaxed), 0);

    // Song mode: the clips sound again.
    handle.send(Command::SetPlayMode(PlayMode::Song)).unwrap();
    let mut loudest = 0.0f32;
    for _ in 0..blocks_per_pass {
        let out = run(&mut engine, 256);
        loudest = out.channel(0).iter().fold(loudest, |m, s| m.max(s.abs()));
    }
    assert!(ons.load(Ordering::Relaxed) > 0);
    assert!(loudest > 0.1, "{loudest}");
}

/// Pattern mode as in 1.x: the active pattern
/// plays from a cursor of its own into the pattern target while the song playhead holds; the
/// cursor wraps at the pattern end and Stop puts it back at the start.
#[test]
fn pattern_mode_plays_the_active_pattern_into_its_target() {
    use crate::transport::PlayMode;
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut desc = pattern_session(&ons, &offs);
    // No pattern clip: only Pattern mode plays the pattern on this track.
    desc.tracks[1].pattern_clips.clear();
    desc.pattern_target = Some(TrackId(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Locate(1_000)).unwrap();
    handle
        .send(Command::SetPlayMode(PlayMode::Pattern))
        .unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let shared = Arc::clone(handle.shared());
    let blocks_per_pass = u32::try_from(4 * SPB / 256).unwrap();
    let mut loudest = 0.0f32;
    for _ in 0..2 * blocks_per_pass {
        let out = run(&mut engine, 256);
        loudest = out.channel(0).iter().fold(loudest, |m, s| m.max(s.abs()));
    }
    // Two passes: the plug-in lane's four notes twice reach the track's insert, the synth
    // lane is heard.
    assert_eq!(ons.load(Ordering::Relaxed), 8);
    assert!(loudest > 0.0);
    assert_eq!(
        shared.playhead.load(Ordering::Relaxed),
        1_000,
        "song playhead"
    );
    assert_eq!(
        shared.pattern_playhead.load(Ordering::Relaxed),
        0,
        "wrapped"
    );
    run(&mut engine, 256);
    assert_eq!(shared.pattern_playhead.load(Ordering::Relaxed), 256);

    // A song locate does not move the pattern cursor; Stop puts it back at the start.
    handle.transport(TransportCommand::Locate(0)).unwrap();
    run(&mut engine, 256);
    assert_eq!(shared.pattern_playhead.load(Ordering::Relaxed), 512);
    handle.transport(TransportCommand::Stop).unwrap();
    run(&mut engine, 256);
    assert_eq!(shared.pattern_playhead.load(Ordering::Relaxed), 0);

    // An empty active pattern sends the insert nothing.
    handle.send(Command::SetActivePattern(1)).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let before = ons.load(Ordering::Relaxed);
    for _ in 0..blocks_per_pass {
        run(&mut engine, 256);
    }
    assert_eq!(ons.load(Ordering::Relaxed), before);
}

/// After `LocatePattern` (the step ruler) while stopped, Play in Pattern mode plays the steps
/// after the cursor in the first pass, not only after the wrap (playback resumes where the cursor
/// is).
#[test]
fn pattern_mode_plays_from_a_located_cursor_in_the_first_pass() {
    use crate::transport::PlayMode;
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut desc = pattern_session(&ons, &offs);
    desc.tracks[1].pattern_clips.clear();
    desc.pattern_target = Some(TrackId(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle
        .send(Command::SetPlayMode(PlayMode::Pattern))
        .unwrap();
    for _ in 0..3 {
        run(&mut engine, 256);
    }
    // Step 8 of 16: beat 2 of the 4-beat pattern; the plug-in lane has notes on beats 0..=3.
    handle.send(Command::LocatePattern(2.0)).unwrap();
    for _ in 0..3 {
        run(&mut engine, 256);
    }
    let shared = Arc::clone(handle.shared());
    let at = shared.pattern_playhead.load(Ordering::Relaxed);
    assert_eq!(at, 2 * SPB, "the stopped cursor stays where it was put");
    handle.transport(TransportCommand::Play).unwrap();
    // Up to just before the wrap: the notes on beats 2 and 3.
    let blocks = (2 * SPB - 300) / 256;
    for _ in 0..blocks {
        run(&mut engine, 256);
    }
    assert_eq!(
        ons.load(Ordering::Relaxed),
        2,
        "first pass after the cursor"
    );
    // Past the wrap the pattern starts again from its first step.
    for _ in 0..(SPB / 256 + 2) {
        run(&mut engine, 256);
    }
    assert_eq!(ons.load(Ordering::Relaxed), 3);
}

/// The app's order for a step-ruler click in Song mode followed by Play: the mode switch
/// starts a session build, the cursor moves, the Play waits for the plan, and the plan comes
/// with the active pattern and the mode again. The first pass still plays the steps after the
/// cursor.
#[test]
fn pattern_mode_plays_from_a_located_cursor_after_the_mode_build() {
    use crate::transport::PlayMode;
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    // The Song mode plan: the pattern only as a clip, no pattern target.
    let song = pattern_session(&ons, &offs);
    let mut pattern = song.clone();
    pattern.pattern_target = Some(TrackId(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &song, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    for _ in 0..3 {
        run(&mut engine, 256);
    }
    handle
        .send(Command::SetPlayMode(PlayMode::Pattern))
        .unwrap();
    handle.send(Command::LocatePattern(2.0)).unwrap();
    for _ in 0..3 {
        run(&mut engine, 256);
    }
    // The mode build lands, then the held Play.
    let plan = live_plan(&compiler, &pattern, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.send(Command::SetActivePattern(0)).unwrap();
    handle
        .send(Command::SetPlayMode(PlayMode::Pattern))
        .unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let blocks = (2 * SPB - 300) / 256;
    for _ in 0..blocks {
        run(&mut engine, 256);
    }
    assert_eq!(
        ons.load(Ordering::Relaxed),
        2,
        "first pass after the cursor"
    );
}

/// The control side tells the engine's built-in plan (its default tempo) from one it sent:
/// a 124 bpm on the bar before the first plan is the engine's, not the project's.
#[test]
fn telemetry_tells_the_built_in_plan_from_a_sent_one() {
    let (mut engine, mut handle) = live_engine(256);
    run(&mut engine, 256);
    let frame = handle.poll().unwrap();
    assert!(!frame.session_loaded);
    assert!(!handle.shared().session_loaded());
    assert!((frame.tempo_bpm - crate::engine::DEFAULT_BPM).abs() < 1e-9);

    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &SessionDesc::with_master(), &engine);
    let generation = plan.generation();
    handle.send_session(&mut compiler, plan).unwrap();
    run(&mut engine, 256);
    let frame = handle.poll().unwrap();
    assert!(frame.session_loaded);
    assert_eq!(frame.session_generation, generation);
    assert!(handle.shared().session_loaded());
    assert_eq!(handle.shared().session_generation(), generation);
    assert!((frame.tempo_bpm - crate::engine::DEFAULT_BPM).abs() > 1.0);
}

/// 1.x: a project that is off is silent; it fades out
/// when it goes off and in when it comes back.
#[test]
fn a_project_that_is_off_is_silent_and_fades_in_and_out() {
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(audio_track(1, 0.5));
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    run(&mut engine, 256);
    let level = run(&mut engine, 256).channel(0)[255];
    assert!(level > 0.1, "{level}");

    handle.send(Command::SetProjectActive(false)).unwrap();
    let off = run(&mut engine, 256);
    let first = off.channel(0)[0];
    assert!(first > 0.0 && first < level, "fades from {level}: {first}");
    assert_eq!(off.channel(0)[255], 0.0);
    for _ in 0..3 {
        assert!(run(&mut engine, 256).channel(0).iter().all(|s| *s == 0.0));
    }

    handle.send(Command::SetProjectActive(true)).unwrap();
    let on = run(&mut engine, 256);
    assert_eq!(on.channel(0)[0], 0.0, "fades in");
    assert!(close(on.channel(0)[255], level));
}

/// A key held when the project goes off and let go while it is off ends when the project comes
/// back; a key pressed meanwhile does not sound.
#[test]
fn a_key_let_go_while_the_project_is_off_does_not_hang() {
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&log);
    let insert = InsertDesc::new(
        InsertId(1),
        Arc::new(move || Box::new(NoteLog(Arc::clone(&seen))) as Box<dyn Processor>),
        BusLayout::stereo_instrument(),
    );
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(instrument_track(1, insert, &[]));
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let mut sender = handle.take_live_midi_sender().unwrap();
    let key = |key: u8, on: bool| {
        let mut event = live_note(1, on, 0);
        match &mut event.body {
            EventBody::NoteOn { key: k, .. } | EventBody::NoteOff { key: k, .. } => *k = key,
            _ => {}
        }
        event
    };
    // Held by hand, and a chord pad note whose end is already queued for later.
    assert!(sender.send(key(60, true)));
    assert!(sender.send(key(64, true)));
    assert!(sender.send_delayed(key(64, false), 5_000, 3));
    run(&mut engine, 256);
    handle.send(Command::SetProjectActive(false)).unwrap();
    run(&mut engine, 256);
    assert!(sender.send(key(60, false)));
    assert!(sender.send(key(67, true)));
    for _ in 0..4 {
        run(&mut engine, 256);
    }
    assert_eq!(
        *log.lock().unwrap(),
        [(0, true, 60), (0, true, 64)],
        "nothing is processed while it is off"
    );
    handle.send(Command::SetProjectActive(true)).unwrap();
    for _ in 0..4 {
        run(&mut engine, 256);
    }
    assert_eq!(
        log.lock().unwrap()[2..],
        [(0, false, 64), (0, false, 60)],
        "both keys end, once, and the one pressed meanwhile stays silent"
    );
}

/// A key let go while the project is off and pressed again as it comes back sounds: its old
/// note-off plays first.
#[test]
fn a_key_pressed_again_as_the_project_comes_back_is_not_ended_by_its_old_release() {
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&log);
    let insert = InsertDesc::new(
        InsertId(1),
        Arc::new(move || Box::new(NoteLog(Arc::clone(&seen))) as Box<dyn Processor>),
        BusLayout::stereo_instrument(),
    );
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(instrument_track(1, insert, &[]));
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let mut sender = handle.take_live_midi_sender().unwrap();
    assert!(sender.send(live_note(1, true, 0)));
    run(&mut engine, 256);
    handle.send(Command::SetProjectActive(false)).unwrap();
    run(&mut engine, 256);
    assert!(sender.send(live_note(1, false, 0)));
    run(&mut engine, 256);
    handle.send(Command::SetProjectActive(true)).unwrap();
    assert!(sender.send(live_note(1, true, 0)));
    for _ in 0..4 {
        run(&mut engine, 256);
    }
    let on: Vec<bool> = log.lock().unwrap().iter().map(|(_, on, _)| *on).collect();
    assert_eq!(on, [true, false, true]);
}

/// Refuses every configuration, like a plug-in that cannot activate.
struct Refuses;

impl Processor for Refuses {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Err(ProcessorError::Other("cannot activate".into()))
    }

    fn process(&mut self, _ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        ProcessStatus::Continue
    }
}

fn refusing_insert(id: u64) -> InsertDesc {
    InsertDesc {
        id: InsertId(id),
        source: InsertSource::Factory(Arc::new(|| Box::new(Refuses))),
        layout: BusLayout::stereo_effect(),
        bypass: false,
        param_lanes: Vec::new(),
        mix: 1.0,
        midi_channel: 0,
        midi_out: false,
        idle: crate::session::IdleSkip::NEVER,
    }
}

/// A track insert and a clip chain slot that refuse their configuration are skipped and named;
/// their slots pass the signal, the rest of the track plays, and the next compile creates them
/// again (they are not reported as running).
#[test]
fn inserts_that_fail_to_prepare_are_skipped_and_named() {
    let probe = Arc::new(OffsetProbe::default());
    let mut desc = SessionDesc::with_master();
    let mut t = audio_track(1, 0.25);
    t.inserts.push(refusing_insert(10));
    t.inserts.push(offset_insert(11, 0.5, &probe));
    t.clip_chains.push(crate::session::ClipChainDesc {
        clip: 0,
        inserts: vec![refusing_insert(12)],
        bypassed: false,
        mix: 1.0,
        input_gain: 1.0,
        output_gain: 1.0,
        slot_lanes: Vec::new(),
    });
    desc.tracks.push(t);
    desc.routes.push(to_master(1));
    let plan = compile(&desc, 512);
    let skipped: Vec<(u64, u64)> = plan
        .skipped_inserts()
        .iter()
        .map(|s| (s.track.0, s.insert.0))
        .collect();
    assert_eq!(skipped, [(1, 10), (1, 12)]);
    assert!(
        plan.skipped_inserts()
            .iter()
            .all(|s| s.reason.contains("cannot activate")),
        "{:?}",
        plan.skipped_inserts()
    );
    let ids = plan.insert_ids();
    assert!(ids.contains(&InsertId(11)));
    assert!(!ids.contains(&InsertId(10)) && !ids.contains(&InsertId(12)));
    // Clip 0.25 through the switched-off slots, plus the working insert's 0.5.
    let out = render(plan, SPB, 512);
    let mid = (SPB / 2) as usize;
    assert!(close(out[0][mid], 0.75), "{}", out[0][mid]);
}

/// A lane instrument that refuses its configuration is skipped and named; the plan still
/// compiles and plays the rest of the pattern.
#[test]
fn a_lane_instrument_that_fails_to_prepare_is_skipped() {
    let counter = Arc::new(AtomicU32::new(0));
    let mut desc = hosted_session(&counter, &counter, &counter, 1.0);
    desc.tracks[1].lane_instruments[0].factory = Arc::new(|| Box::new(Refuses));
    let plan = compile(&desc, 512);
    let skipped: Vec<(TrackId, InsertId)> = plan
        .skipped_inserts()
        .iter()
        .map(|s| (s.track, s.insert))
        .collect();
    assert_eq!(skipped, [(desc.tracks[1].id, InsertId(900))]);
    // It plays as if the lane had no instrument.
    let out = render(plan, SPB, 512);
    let mut without = desc.clone();
    without.tracks[1].lane_instruments.clear();
    assert!(out == render(compile(&without, 512), SPB, 512));
}

// ---------------------------------------------------------------------------------------------
// Smart idle.

/// 1.x: the skip limit is `max(64, tail blocks)`, the tail in
/// blocks of the current size plus 2, computed without narrowing; an infinite tail never
/// sleeps; without "process inactive inputs" a slot sleeps after 2 quiet blocks.
#[test]
fn the_idle_limit_follows_the_legacy_rule() {
    use crate::session::IdleSkip;
    let legacy = IdleSkip::LEGACY;
    assert!(!legacy.leaves_out(64, Tail::None, 256));
    assert!(legacy.leaves_out(65, Tail::None, 256));
    // Ten seconds at 48 kHz in 256-frame blocks: 1875 + 2.
    let reverb = Tail::Frames(480_000);
    assert!(!legacy.leaves_out(1877, reverb, 256));
    assert!(legacy.leaves_out(1878, reverb, 256));
    // The same tail in smaller blocks takes more of them.
    assert!(!legacy.leaves_out(1878, reverb, 128));
    // A tail that would wrap a 32-bit count stays long.
    assert!(!legacy.leaves_out(IdleSkip::MAX_QUIET_BLOCKS, Tail::Frames(u32::MAX), 1));
    assert!(!legacy.leaves_out(IdleSkip::MAX_QUIET_BLOCKS, Tail::Infinite, 256));
    let inactive = IdleSkip {
        smart_idle: false,
        process_inactive_inputs: false,
    };
    assert!(!inactive.leaves_out(2, Tail::Infinite, 256));
    assert!(inactive.leaves_out(3, Tail::Infinite, 256));
    assert!(!IdleSkip::NEVER.skips());
    assert!(!IdleSkip::NEVER.leaves_out(IdleSkip::MAX_QUIET_BLOCKS, Tail::None, 256));
}

/// An effect behind quiet input stops being called after 64 quiet blocks (its tail is
/// none); the count survives a plan swap; input wakes it in the same block; the instrument of
/// an instrument track is always called.
#[test]
fn a_quiet_effect_sleeps_and_wakes_with_its_input() {
    use crate::session::IdleSkip;
    let effect = Arc::new(OffsetProbe::default());
    let instrument = Arc::new(OffsetProbe::default());
    let mut desc = SessionDesc::with_master();
    let mut audio = TrackDesc::new(TrackId(1), TrackKind::Audio, "A1");
    // Input from beat 4 (block 375 of 256 frames) on.
    audio
        .audio_clips
        .push(audio_clip(4.0, 4.0, dc_source(0.25, 5 * SPB as usize)));
    let mut insert = offset_insert(1, 0.0, &effect);
    insert.idle = IdleSkip::LEGACY;
    audio.inserts.push(insert);
    desc.tracks.push(audio);
    desc.routes.push(to_master(1));
    let mut synth = TrackDesc::new(TrackId(2), TrackKind::Instrument, "I");
    let mut first = offset_insert(2, 0.0, &instrument);
    first.idle = IdleSkip::LEGACY;
    synth.inserts.push(first);
    desc.tracks.push(synth);
    desc.routes.push(to_master(2));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let called = |probe: &OffsetProbe| probe.frames.load(Ordering::Relaxed) / 256;

    for _ in 0..40 {
        run(&mut engine, 256);
    }
    assert_eq!(called(&effect), 40);
    // A session update in between: the quiet count goes on.
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    for _ in 0..30 {
        run(&mut engine, 256);
    }
    handle.collect_garbage();
    assert_eq!(called(&effect), 64);
    assert_eq!(called(&instrument), 70);
    // A shorter block (its tail limit is more blocks) does not wake it.
    run(&mut engine, 100);
    assert_eq!(effect.frames.load(Ordering::Relaxed), 64 * 256);

    // Asleep until the clip starts; the clip's first block is processed and passes.
    let mut woke = None;
    for block in 70..400 {
        let out = run(&mut engine, 256);
        if called(&effect) > 64 {
            woke = Some((block, out));
            break;
        }
    }
    let (block, out) = woke.expect("the effect wakes");
    assert!((374..=376).contains(&block), "{block}");
    assert!(out.channel(0)[255] > 0.0);
    assert_eq!(called(&effect), 65);
    assert_eq!(called(&instrument), block as u64 + 1);
    let out = run(&mut engine, 256);
    assert!(close(out.channel(0)[255], 0.25));
    assert_eq!(called(&effect), 66);
}

/// A free-running modulator (a rotary speaker's rotor): the output is the input times a sine
/// whose phase moves every frame, input or not.
struct Rotor {
    phase: f64,
}

impl Processor for Rotor {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let frames = ctx.frames as usize;
        let start = self.phase;
        for ch in 0..ctx.main.num_channels() {
            let mut phase = start;
            for s in ctx.main.channel_mut(ch).iter_mut().take(frames) {
                #[allow(clippy::cast_possible_truncation, reason = "a gain in -1..=1")]
                let gain = phase.sin() as f32;
                *s *= gain;
                phase += 0.013;
            }
        }
        #[allow(clippy::cast_precision_loss, reason = "block lengths are small")]
        let advanced = frames as f64 * 0.013;
        self.phase = start + advanced;
        ProcessStatus::Continue
    }
}

/// An offline render does not depend on its block size with smart idle on: a slot is never left out
/// offline, so a free-running modulator
/// keeps its phase through the quiet stretch, as with smart idle off.
#[test]
fn an_offline_render_with_smart_idle_is_the_same_at_every_block_size() {
    use crate::session::IdleSkip;
    let mut desc = SessionDesc::with_master();
    let mut audio = TrackDesc::new(TrackId(1), TrackKind::Audio, "A1");
    // Quiet for 40 beats (far more than 64 blocks of 512), then input.
    audio
        .audio_clips
        .push(audio_clip(40.0, 4.0, dc_source(0.25, 5 * SPB as usize)));
    let rotor = |idle: IdleSkip| InsertDesc {
        id: InsertId(1),
        source: InsertSource::Factory(Arc::new(|| Box::new(Rotor { phase: 0.0 }))),
        layout: BusLayout::stereo_effect(),
        bypass: false,
        param_lanes: Vec::new(),
        mix: 1.0,
        midi_channel: 0,
        midi_out: false,
        idle,
    };
    audio.inserts.push(rotor(IdleSkip::LEGACY));
    desc.tracks.push(audio);
    desc.routes.push(to_master(1));
    let end = 45 * SPB;
    let small = render(compile(&desc, 512), end, 64);
    let large = render(compile(&desc, 512), end, 512);
    let track = desc.tracks.iter_mut().find(|t| t.id == TrackId(1)).unwrap();
    track.inserts[0] = rotor(IdleSkip::NEVER);
    let awake = render(compile(&desc, 512), end, 512);
    let heard = |out: &[Vec<f32>; 2]| out[0].iter().map(|s| s.abs()).sum::<f32>();
    assert!(heard(&large) > 1.0, "the clip is heard");
    assert_eq!(
        (small[0].len(), large[0].len()),
        (awake[0].len(), awake[0].len())
    );
    for ((a, b), c) in small[0].iter().zip(&large[0]).zip(&awake[0]) {
        assert!(
            (a - b).abs() <= 1e-6 && (b - c).abs() <= 1e-6,
            "{a} {b} {c}"
        );
    }
}

/// A plug-in that rings on after its input stops and declares no tail (as measured on hosted
/// delays and reverbs): `level` added for `ring` frames after the last input above 1e-7
/// (forever when `ring` is `u64::MAX`); counts the frames it is called for.
struct Ringer {
    level: f32,
    ring: u64,
    left: u64,
    frames: Arc<AtomicU64>,
}

impl Processor for Ringer {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let frames = ctx.frames as usize;
        let start = self.left;
        let mut left = start;
        for ch in 0..ctx.main.num_channels() {
            left = start;
            for s in ctx.main.channel_mut(ch).iter_mut().take(frames) {
                if s.abs() > 1.0e-7 {
                    left = self.ring;
                }
                if left > 0 {
                    *s += self.level;
                    if self.ring != u64::MAX {
                        left -= 1;
                    }
                }
            }
        }
        self.left = left;
        self.frames.fetch_add(frames as u64, Ordering::Relaxed);
        ProcessStatus::Continue
    }
}

fn ringer_insert(
    level: f32,
    ring: u64,
    idle: crate::session::IdleSkip,
) -> (InsertDesc, Arc<AtomicU64>) {
    let frames = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&frames);
    let mut insert = InsertDesc::new(
        InsertId(1),
        Arc::new(move || {
            Box::new(Ringer {
                level,
                ring,
                left: 0,
                frames: Arc::clone(&counter),
            })
        }),
        BusLayout::stereo_effect(),
    );
    insert.idle = idle;
    (insert, frames)
}

/// An audio track with a 0.25 DC clip over `beats` from beat 0 and `insert` on it.
fn ringer_session(insert: InsertDesc, beats: f64) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut audio = TrackDesc::new(TrackId(1), TrackKind::Audio, "A1");
    if beats > 0.0 {
        audio.audio_clips.push(audio_clip(
            0.0,
            beats,
            dc_source(0.25, (beats * SPB as f64) as usize),
        ));
    }
    audio.inserts.push(insert);
    desc.tracks.push(audio);
    desc.routes.push(to_master(1));
    desc
}

/// A plug-in that declares no tail but rings for 3 s after its
/// clip is heard in full live (before, smart idle cut it 64 quiet blocks after the clip); it
/// sleeps once its own output stayed quiet for the hold time, and wakes with new input.
#[test]
fn a_ringing_effect_without_a_declared_tail_is_heard_in_full_live() {
    use crate::session::IdleSkip;
    let ring = 3 * SR as u64;
    let (insert, frames) = ringer_insert(0.1, ring, IdleSkip::LEGACY);
    // The clip ends at frame 24 000 (block 93.75 of 256); the ring at frame 168 000.
    let desc = ringer_session(insert, 1.0);
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut last_heard = 0;
    for block in 0..1500u64 {
        let out = run(&mut engine, 256);
        if out.channel(0).iter().any(|s| s.abs() > 0.05) {
            last_heard = block;
        }
    }
    handle.collect_garbage();
    // Heard up to the end of the ring (frame 168 000 is in block 656).
    assert_eq!(last_heard, 656);
    // Then 4 s of quiet output (750 blocks) and asleep: called up to block ~1407, no longer.
    let called = frames.load(Ordering::Relaxed) / 256;
    assert!((1400..=1410).contains(&called), "{called}");
    for _ in 0..100 {
        run(&mut engine, 256);
    }
    assert_eq!(frames.load(Ordering::Relaxed) / 256, called, "asleep");
}

/// An effect whose output never settles (a self-noise floor, a drone) sleeps after 30 s of
/// quiet input, fading its last output out instead of stepping to silence.
#[test]
fn an_effect_that_never_settles_sleeps_after_the_cap_with_a_fade() {
    use crate::session::IdleSkip;
    let (insert, frames) = ringer_insert(0.01, u64::MAX, IdleSkip::LEGACY);
    let mut desc = ringer_session(insert, 0.0);
    // Make it hum from the start: one tiny input sample is enough for the ringer.
    desc.tracks[1]
        .audio_clips
        .push(audio_clip(0.0, 0.01, dc_source(0.25, 240)));
    let (mut engine, mut handle) = live_engine(1024);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut slept = None;
    for block in 0..1500u64 {
        let before = frames.load(Ordering::Relaxed);
        let out = run(&mut engine, 1024);
        if frames.load(Ordering::Relaxed) == before {
            slept = Some((block, out));
            break;
        }
        assert!(close(out.channel(0)[1023], 0.01), "hums until the cap");
    }
    let (block, out) = slept.expect("it sleeps at the cap");
    // 30 s of quiet input is 1406.25 blocks of 1024.
    assert!((1405..=1408).contains(&block), "{block}");
    // The first sleeping block fades from the hum to the (silent) input.
    let o = out.channel(0);
    assert!(o[0] > 0.009 && o[0] <= 0.01, "{}", o[0]);
    assert!(o[48] > 0.0 && o[48] < 0.009, "{}", o[48]);
    assert!(o[95..].iter().all(|s| *s == 0.0));
    handle.collect_garbage();
}

/// The output rule does not reach an offline render (nothing sleeps there): a ringing effect
/// renders the same with smart idle on and off.
#[test]
fn an_offline_render_of_a_ringing_effect_is_the_same_with_smart_idle() {
    use crate::session::IdleSkip;
    let ring = 2 * SR as u64;
    let on = ringer_session(ringer_insert(0.1, ring, IdleSkip::LEGACY).0, 1.0);
    let off = ringer_session(ringer_insert(0.1, ring, IdleSkip::NEVER).0, 1.0);
    let end = 20 * SPB;
    let a = render(compile(&on, 512), end, 512);
    let b = render(compile(&off, 512), end, 512);
    assert!(a[0].iter().any(|s| s.abs() > 0.05));
    assert!(a == b);
}

/// The output rule: quiet output keeps the legacy limit, a slot that rang waits for the hold
/// time or the cap; "process inactive inputs" off keeps its 2-block rule.
#[test]
fn the_output_rule_holds_a_slot_that_rang() {
    use crate::session::{IdleRing, IdleSkip};
    let legacy = IdleSkip::LEGACY;
    let mut ring = IdleRing::default();
    ring.input(true, 512);
    ring.output(true, 512);
    assert!(legacy.output_rests(ring, SR));
    ring.output(false, 512);
    assert!(!legacy.output_rests(ring, SR));
    // 4 s of quiet output after the last loud block.
    for _ in 0..374 {
        ring.input(true, 512);
        ring.output(true, 512);
    }
    assert!(!legacy.output_rests(ring, SR));
    ring.input(true, 512);
    ring.output(true, 512);
    assert!(legacy.output_rests(ring, SR));
    // Input wakes it: everything starts over.
    ring.input(false, 512);
    assert_eq!(ring, IdleRing::default());
    // The cap: 30 s of quiet input with the output never settling.
    let mut hum = IdleRing::default();
    for _ in 0..2812 {
        hum.input(true, 512);
        hum.output(false, 512);
    }
    assert!(!legacy.output_rests(hum, SR));
    hum.input(true, 512);
    hum.output(false, 512);
    assert!(legacy.output_rests(hum, SR));
    let inactive = IdleSkip {
        smart_idle: true,
        process_inactive_inputs: false,
    };
    let mut rang = IdleRing::default();
    rang.output(false, 512);
    assert!(inactive.output_rests(rang, SR));
}

/// An effect that loads its content on its own: silent while loading, adds 0.5 once its
/// shared state says ready (0 loading, 1 ready, 2 failed).
struct Bank {
    state: Arc<AtomicU32>,
}

impl Processor for Bank {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let level = if self.state.load(Ordering::Acquire) == 1 {
            0.5
        } else {
            0.0
        };
        for ch in 0..ctx.main.num_channels() {
            for s in ctx.main.channel_mut(ch).iter_mut() {
                *s += level;
            }
        }
        ProcessStatus::Continue
    }

    fn content_state(&self) -> hyperion_core::ContentState {
        match self.state.load(Ordering::Acquire) {
            0 => hyperion_core::ContentState::Loading,
            1 => hyperion_core::ContentState::Ready,
            _ => hyperion_core::ContentState::Failed,
        }
    }
}

fn bank_session(state: &Arc<AtomicU32>) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut audio = TrackDesc::new(TrackId(1), TrackKind::Audio, "A1");
    let state = Arc::clone(state);
    audio.inserts.push(InsertDesc {
        id: InsertId(7),
        source: InsertSource::Factory(Arc::new(move || {
            Box::new(Bank {
                state: Arc::clone(&state),
            })
        })),
        layout: BusLayout::stereo_effect(),
        bypass: false,
        param_lanes: Vec::new(),
        mix: 1.0,
        midi_channel: 0,
        midi_out: false,
        idle: crate::session::IdleSkip::NEVER,
    });
    desc.tracks.push(audio);
    desc.routes.push(to_master(1));
    desc
}

/// An offline render waits for every
/// processor's own content before its first block, so a render started while the bank still
/// loads equals one started after; a failed load fails the render naming the insert, with
/// nothing written and the plan given back.
#[test]
fn an_offline_render_waits_for_content_and_fails_on_a_failed_load() {
    use crate::render::RenderError;
    use std::time::Duration;
    let state = Arc::new(AtomicU32::new(1));
    let loaded = render(compile(&bank_session(&state), 512), SPB, 512);
    let last = usize::try_from(SPB).unwrap() - 1;
    assert!(close(loaded[0][0], 0.5) && close(loaded[0][last], 0.5));

    // Still loading at the start; ready 50 ms later on another thread.
    state.store(0, Ordering::Release);
    let plan = compile(&bank_session(&state), 512);
    let later = Arc::clone(&state);
    let loader = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        later.store(1, Ordering::Release);
    });
    let waited = render(plan, SPB, 512);
    loader.join().unwrap();
    assert_eq!(waited, loaded);

    // A failed load: an error naming track 1 / insert 7, the sink never called.
    state.store(2, Ordering::Release);
    let mut written = 0usize;
    let (result, plan) = crate::render::render_offline_returning::<()>(
        compile(&bank_session(&state), 512),
        &RenderOptions {
            end: SPB,
            ..RenderOptions::default()
        },
        &RenderProgress::new(),
        |view| {
            written += view.frames();
            Ok(())
        },
    );
    assert!(matches!(
        result,
        Err(RenderError::ContentNotReady {
            track: TrackId(1),
            insert: InsertId(7),
            failed: true,
        })
    ));
    assert_eq!(written, 0);
    assert!(plan.is_some(), "the plan is given back");

    // Still loading and the render is cancelled: cancelled, not an error about the content,
    // and no silent file.
    state.store(0, Ordering::Release);
    let progress = RenderProgress::new();
    progress.cancel();
    let (result, _) = crate::render::render_offline_returning::<()>(
        compile(&bank_session(&state), 512),
        &RenderOptions {
            end: SPB,
            ..RenderOptions::default()
        },
        &progress,
        |_| panic!("nothing is written"),
    );
    assert!(matches!(
        result,
        Err(RenderError::Cancelled { frames_done: 0 })
    ));
}

/// A preview render waits only
/// [`ContentWait::PREVIEW`](crate::render::ContentWait::PREVIEW) and then renders what is
/// there, silent where the content is missing, reporting the processor; an export keeps the
/// long wait (the default).
#[test]
fn a_preview_render_waits_briefly_then_renders_what_is_there() {
    use crate::render::{ContentWait, PREVIEW_CONTENT_WAIT, render_offline_returning};
    use hyperion_core::ContentState;
    use std::time::{Duration, Instant};
    assert!(PREVIEW_CONTENT_WAIT <= Duration::from_secs(1));
    assert_eq!(
        compile(&bank_session(&Arc::new(AtomicU32::new(1))), 512).content_wait(),
        ContentWait::EXPORT
    );
    for (value, state) in [(0, ContentState::Loading), (2, ContentState::Failed)] {
        let bank = Arc::new(AtomicU32::new(value));
        let mut plan = compile(&bank_session(&bank), 512);
        plan.set_content_wait(ContentWait::PREVIEW);
        let mut written = 0usize;
        let mut loudest = 0.0f32;
        let started = Instant::now();
        let (result, _) = render_offline_returning::<()>(
            plan,
            &RenderOptions {
                end: SPB,
                ..RenderOptions::default()
            },
            &RenderProgress::new(),
            |view| {
                written += view.frames();
                for ch in 0..view.num_channels() {
                    loudest = view.channel(ch).iter().fold(loudest, |m, s| m.max(s.abs()));
                }
                Ok(())
            },
        );
        let took = started.elapsed();
        let stats = result.unwrap();
        assert_eq!(written, usize::try_from(SPB).unwrap(), "{state:?}");
        assert!(loudest == 0.0, "{state:?}: the missing content is silent");
        assert_eq!(
            stats.unready_content,
            Some((TrackId(1), InsertId(7), state))
        );
        // A failed load does not wait at all; a loading one waits the preview time only.
        let bound = if state == ContentState::Failed {
            Duration::from_millis(500)
        } else {
            PREVIEW_CONTENT_WAIT + Duration::from_millis(900)
        };
        assert!(took < bound, "{state:?} took {took:?}");
    }
    // Ready content: nothing reported.
    let mut plan = compile(&bank_session(&Arc::new(AtomicU32::new(1))), 512);
    plan.set_content_wait(ContentWait::PREVIEW);
    let (result, _) = render_offline_returning::<()>(
        plan,
        &RenderOptions {
            end: SPB,
            ..RenderOptions::default()
        },
        &RenderProgress::new(),
        |_| Ok(()),
    );
    assert_eq!(result.unwrap().unready_content, None);
}

/// Without "process inactive inputs" the effect sleeps after 2 quiet blocks.
#[test]
fn an_effect_that_skips_inactive_input_sleeps_after_two_quiet_blocks() {
    use crate::session::IdleSkip;
    let effect = Arc::new(OffsetProbe::default());
    let mut desc = SessionDesc::with_master();
    let mut audio = TrackDesc::new(TrackId(1), TrackKind::Audio, "A1");
    let mut insert = offset_insert(1, 0.0, &effect);
    insert.idle = IdleSkip {
        smart_idle: true,
        process_inactive_inputs: false,
    };
    audio.inserts.push(insert);
    desc.tracks.push(audio);
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    for _ in 0..10 {
        run(&mut engine, 256);
    }
    assert_eq!(effect.frames.load(Ordering::Relaxed), 2 * 256);
}

/// Export noise floor: with no processor that makes its own sound, the silence between
/// clips of an offline render is exact digital zero, for any block size: the engine adds no
/// dither, denormal guard or other floor (a WAV writer without dither keeps it at 0).
#[test]
fn silence_between_clips_renders_as_exact_zeros_offline() {
    let effect = Arc::new(OffsetProbe::default());
    let mut desc = SessionDesc::with_master();
    let mut audio = TrackDesc::new(TrackId(1), TrackKind::Audio, "A1");
    audio
        .audio_clips
        .push(audio_clip(0.0, 1.0, dc_source(0.25, SPB as usize)));
    audio
        .audio_clips
        .push(audio_clip(3.0, 1.0, dc_source(0.25, SPB as usize)));
    audio.inserts.push(offset_insert(1, 0.0, &effect));
    desc.tracks.push(audio);
    desc.routes.push(to_master(1));
    for block in [64, 512, 1000] {
        let out = render(compile(&desc, 1024), 5 * SPB, block);
        for side in &out {
            assert!(
                side[SPB as usize / 2].abs() > 0.1,
                "{block}: the clip sounds"
            );
            // Between the clips and after the last one (a little room for clip fades).
            let gaps = side[SPB as usize + 2_000..3 * SPB as usize]
                .iter()
                .chain(&side[4 * SPB as usize + 2_000..]);
            for (i, s) in gaps.enumerate() {
                assert!(*s == 0.0, "{block}: sample {i} is {s:e}");
            }
        }
    }
}

/// An effect whose tail can change after prepare (a hosted plug-in's atomic, as CLAP
/// `tail.changed` or a VST3 restart sets it); counts the frames it is called for.
struct MovingTail {
    tail: Arc<AtomicU32>,
    frames: Arc<AtomicU64>,
}

impl Processor for MovingTail {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        self.frames
            .fetch_add(ctx.main.frames() as u64, Ordering::Relaxed);
        ProcessStatus::Continue
    }

    fn tail(&self) -> Tail {
        match self.tail.load(Ordering::Relaxed) {
            0 => Tail::None,
            n => Tail::Frames(n),
        }
    }
}

/// The idle rule hears a tail the plug-in lengthened after the plan was built: it keeps the
/// effect running for the new tail instead of the 64-block minimum, without a new plan.
#[test]
fn a_tail_lengthened_after_the_build_keeps_the_effect_awake() {
    use crate::session::IdleSkip;
    let run_quiet = |grow_at: Option<u32>| {
        let (tail, frames) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU64::new(0)));
        let mut desc = SessionDesc::with_master();
        let mut audio = TrackDesc::new(TrackId(1), TrackKind::Audio, "A1");
        let (t, f) = (Arc::clone(&tail), Arc::clone(&frames));
        audio.inserts.push(InsertDesc {
            id: InsertId(1),
            source: InsertSource::Factory(Arc::new(move || {
                Box::new(MovingTail {
                    tail: Arc::clone(&t),
                    frames: Arc::clone(&f),
                })
            })),
            layout: BusLayout::stereo_effect(),
            bypass: false,
            param_lanes: Vec::new(),
            mix: 1.0,
            midi_channel: 0,
            midi_out: false,
            idle: IdleSkip {
                smart_idle: true,
                process_inactive_inputs: true,
            },
        });
        desc.tracks.push(audio);
        desc.routes.push(to_master(1));
        let (mut engine, mut handle) = live_engine(256);
        let mut compiler = SessionCompiler::new();
        let plan = live_plan(&compiler, &desc, &engine);
        handle.send_session(&mut compiler, plan).unwrap();
        for block in 0..400 {
            if Some(block) == grow_at {
                // 200 blocks of tail: the rule waits 200 + 2 quiet blocks.
                tail.store(200 * 256, Ordering::Relaxed);
            }
            run(&mut engine, 256);
        }
        frames.load(Ordering::Relaxed)
    };
    // Unchanged: the 64-block minimum.
    assert_eq!(run_quiet(None), 64 * 256);
    // Lengthened at block 10, before the minimum ran out.
    assert_eq!(run_quiet(Some(10)), 202 * 256);
}

/// A hosted-style gain: the editor's edits wait in a queue the plug-in drains only inside
/// `process` (as `hyperion-plugin-host`'s parameter queue does); engine parameter events set
/// the gain too. Records, per call, the gain it used and whether a parameter event came in.
struct QueuedGain {
    gain: f32,
    queue: Arc<std::sync::Mutex<Vec<f32>>>,
    calls: Arc<std::sync::Mutex<Vec<(f32, bool)>>>,
}

impl Processor for QueuedGain {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        if let Some(&last) = self.queue.lock().unwrap().last() {
            self.gain = last;
        }
        self.queue.lock().unwrap().clear();
        let mut param = false;
        for event in ctx.events_in {
            if let EventBody::Param { value, .. } = event.body {
                self.gain = value as f32;
                param = true;
            }
        }
        for ch in 0..ctx.main.num_channels() {
            for s in ctx.main.channel_mut(ch).iter_mut() {
                *s *= self.gain;
            }
        }
        self.calls.lock().unwrap().push((self.gain, param));
        ProcessStatus::Continue
    }
}

type GainCalls = Arc<std::sync::Mutex<Vec<(f32, bool)>>>;

/// A [`QueuedGain`] insert (smart idle on, legacy rule) and its editor queue and call record.
fn queued_gain_insert(id: u64) -> (InsertDesc, Arc<std::sync::Mutex<Vec<f32>>>, GainCalls) {
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (q, c) = (Arc::clone(&queue), Arc::clone(&calls));
    let mut insert = InsertDesc::new(
        InsertId(id),
        Arc::new(move || {
            Box::new(QueuedGain {
                gain: 1.0,
                queue: Arc::clone(&q),
                calls: Arc::clone(&c),
            })
        }),
        BusLayout::stereo_effect(),
    );
    insert.idle = crate::session::IdleSkip::LEGACY;
    (insert, queue, calls)
}

/// An editor edit while the slot sleeps does not wake it and is not lost: it waits in the
/// plug-in's queue and the first block processed after the input returns uses it.
#[test]
fn a_parameter_edited_while_a_slot_sleeps_reaches_its_first_processed_block() {
    let (insert, queue, calls) = queued_gain_insert(1);
    let mut desc = SessionDesc::with_master();
    let mut audio = TrackDesc::new(TrackId(1), TrackKind::Audio, "A1");
    // Input from beat 4 (block 375 of 256 frames) on.
    audio
        .audio_clips
        .push(audio_clip(4.0, 4.0, dc_source(0.25, 5 * SPB as usize)));
    audio.inserts.push(insert);
    desc.tracks.push(audio);
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    for _ in 0..100 {
        run(&mut engine, 256);
    }
    assert_eq!(calls.lock().unwrap().len(), 64);

    // The editor turns the knob while the slot sleeps: no call, the edit waits.
    queue.lock().unwrap().extend([0.8, 0.5]);
    for _ in 100..300 {
        run(&mut engine, 256);
    }
    assert_eq!(calls.lock().unwrap().len(), 64);
    assert_eq!(queue.lock().unwrap().len(), 2);

    let mut block = 300;
    while calls.lock().unwrap().len() == 64 {
        assert!(block < 400, "the slot wakes with its input");
        run(&mut engine, 256);
        block += 1;
    }
    assert_eq!(calls.lock().unwrap()[64], (0.5, false));
    assert!(queue.lock().unwrap().is_empty());
    let out = run(&mut engine, 256);
    assert!(close(out.channel(0)[255], 0.125));
}

/// An automation point is an engine event: a lane that starts moving while the slot sleeps
/// wakes it in that block, which gets the new value.
#[test]
fn automation_that_moves_while_a_slot_sleeps_wakes_it() {
    let (mut insert, _queue, calls) = queued_gain_insert(1);
    // Flat at 1 until beat 2 (sample 48 000, block 187.5), then down to 0.5 at beat 3.
    insert.param_lanes.push(crate::session::ParamLaneDesc {
        param: hyperion_core::ParamId(3),
        lane: AutomationLane::from_points([
            AutomationPoint::new(0.0, 1.0),
            AutomationPoint::new(2.0, 1.0),
            AutomationPoint::new(3.0, 0.5),
        ]),
    });
    let mut desc = SessionDesc::with_master();
    let mut audio = TrackDesc::new(TrackId(1), TrackKind::Audio, "A1");
    audio.inserts.push(insert);
    desc.tracks.push(audio);
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    for _ in 0..150 {
        run(&mut engine, 256);
    }
    // The first block carries the lane's start value; 64 quiet blocks later it sleeps.
    assert_eq!(calls.lock().unwrap().len(), 65);
    for _ in 150..200 {
        run(&mut engine, 256);
    }
    let calls = calls.lock().unwrap();
    assert!(calls.len() > 65, "the moving lane wakes the slot");
    let (gain, param) = calls[65];
    assert!(param);
    assert!(gain < 1.0 && gain > 0.5, "{gain}");
}

/// A tempo-synced stretched clip over 8 beats from beat 0, built the way the session build
/// makes it under `map` (plan resolved at the tempo of the clip start, length from the map).
/// `follow` false clears the plan's tempo following (the clip as it played before).
fn tempo_synced_session(
    map: &TempoMap,
    buffer: &Arc<AudioBuffer>,
    stretch: &crate::clip_stretch::ClipStretchParams,
    follow: bool,
) -> SessionDesc {
    use crate::clip::SourceInfo;
    use crate::clip_stretch::{StretchPlan, StretchedClipSource};

    let params = AudioClipParams {
        start_beat: 0.0,
        length_beats: 8.0,
        ..AudioClipParams::default()
    };
    let info = SourceInfo {
        sample_rate: SR,
        channels: buffer.num_channels(),
        frames: buffer.frames() as u64,
    };
    let mut plan = StretchPlan::resolve(&params, stretch, &info, map.bpm_at_beats(0.0), SR, true);
    assert!(plan.tempo_follow.is_some() && !plan.is_plain());
    if !follow {
        plan.tempo_follow = None;
    }
    let length = map.beat_span_to_samples(0.0, 8.0) as u64;
    let source = StretchedClipSource::new(Arc::clone(buffer), Arc::from([]), plan, length, SR);
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(1), TrackKind::Audio, "A1");
    track.audio_clips.push(AudioClipDesc {
        params: StretchedClipSource::playback_params(&params),
        source: Arc::new(source),
    });
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    desc
}

fn compile_under(desc: &SessionDesc, map: &TempoMap, max_block: u32) -> Box<SessionPlan> {
    SessionCompiler::new()
        .compile(desc, map, &plan_config(max_block, ProcessMode::Offline))
        .unwrap()
}

fn step_map(points: &[(f64, f64, crate::tempo::TempoShape)]) -> TempoMap {
    let points: Vec<crate::tempo::TempoPoint> = points
        .iter()
        .map(|&(beat, bpm, shape)| crate::tempo::TempoPoint { beat, bpm, shape })
        .collect();
    TempoMap::build(SR, 120.0, TimeSignature::COMMON, &points, &[])
}

/// Without a tempo change a clip that follows the tempo plays exactly what it played before
/// tempo following: under a constant map (the follow is never asked for) and under a map
/// whose points all hold one tempo (the follow re-times to the same plan, shift 0).
#[test]
fn a_stretched_clip_without_tempo_changes_plays_bit_identically() {
    use crate::clip_stretch::ClipStretchParams;
    use crate::tempo::TempoShape::Step;

    let mut buffer = AudioBuffer::new(2, 200_000);
    for ch in 0..2 {
        for (i, s) in buffer.channel_mut(ch).iter_mut().enumerate() {
            let x = (i * (ch + 3)) as f32;
            *s = (x * 0.013).sin() * 0.4 + (x * 0.0007).cos() * 0.2;
        }
    }
    let buffer = Arc::new(buffer);
    // Pitch-locked (grain stretch with alignment): material at 100 bpm played at 120.
    let stretch = ClipStretchParams {
        use_time_stretch: true,
        tempo_sync: true,
        source_bpm: 100.0,
        ..ClipStretchParams::default()
    };
    let end = 8 * SPB;
    let constant = tempo();
    let flat = step_map(&[(0.0, 120.0, Step), (3.0, 120.0, Step), (6.0, 120.0, Step)]);
    assert!(!constant.has_tempo_changes() && flat.has_tempo_changes());

    let before = render(
        compile_under(
            &tempo_synced_session(&constant, &buffer, &stretch, false),
            &constant,
            512,
        ),
        end,
        512,
    );
    assert!(before[0].iter().any(|s| s.abs() > 0.05));
    for map in [&constant, &flat] {
        let following = render(
            compile_under(
                &tempo_synced_session(map, &buffer, &stretch, true),
                map,
                512,
            ),
            end,
            512,
        );
        let fixed = render(
            compile_under(
                &tempo_synced_session(map, &buffer, &stretch, false),
                map,
                512,
            ),
            end,
            512,
        );
        for ch in 0..2 {
            assert!(
                following[ch]
                    .iter()
                    .zip(&before[ch])
                    .all(|(a, b)| a.to_bits() == b.to_bits()),
                "following, channel {ch}"
            );
            assert!(
                fixed[ch]
                    .iter()
                    .zip(&before[ch])
                    .all(|(a, b)| a.to_bits() == b.to_bits()),
                "fixed, channel {ch}"
            );
        }
    }
}

/// Under a tempo step and a ramp a synced clip stays on its beat: every block starts at the
/// source frame of its musical position, and the block runs at the ratio of the tempo where it
/// starts (the ratio is held for the block, as in 1.x).
#[test]
fn a_stretched_clip_follows_tempo_steps_and_ramps_on_its_beat() {
    use crate::clip_stretch::{ClipStretchParams, StretchMode};
    use crate::tempo::TempoShape::{Ramp, Step};

    // Sample `n` is `n` (scaled): what the clip plays is the source frame it reads.
    const SCALE: f32 = 1.0e-6;
    let mut buffer = AudioBuffer::new(1, 200_000);
    for (i, s) in buffer.channel_mut(0).iter_mut().enumerate() {
        *s = i as f32 * SCALE;
    }
    let buffer = Arc::new(buffer);
    // Tape (a plain read, no grains); material at 120 bpm.
    let stretch = ClipStretchParams {
        use_time_stretch: true,
        tempo_sync: true,
        source_bpm: 120.0,
        preserve_pitch: false,
        mode: StretchMode::ResampleTape,
        ..ClipStretchParams::default()
    };
    let block = 512u32;
    let maps = [
        step_map(&[(0.0, 120.0, Step), (4.0, 240.0, Step)]),
        step_map(&[(0.0, 120.0, Step), (2.0, 120.0, Ramp), (6.0, 180.0, Step)]),
    ];
    for map in &maps {
        let length = map.beat_span_to_samples(0.0, 8.0);
        let out = render(
            compile_under(
                &tempo_synced_session(map, &buffer, &stretch, true),
                map,
                block,
            ),
            length,
            block,
        );
        let expected = |frame: i64| {
            let start = frame - frame % i64::from(block);
            let beats = map.samples_to_beats(start);
            beats * 24_000.0 + (frame - start) as f64 * map.bpm_at_beats(beats) / 120.0
        };
        // Gain and pan scale the clip by one factor; the clip's edges are faded.
        let gain = f64::from(out[0][4_096]) / (expected(4_096) * f64::from(SCALE));
        assert!(gain > 0.1, "{gain}");
        for frame in 2_048..length - 4_096 {
            let heard = f64::from(out[0][frame as usize]) / (gain * f64::from(SCALE));
            assert!(
                (heard - expected(frame)).abs() < 1.5,
                "frame {frame}: {heard} vs {}",
                expected(frame)
            );
        }
        // It got through all 8 beats of material.
        let last = length - 4_097;
        assert!((expected(last) - 8.0 * 24_000.0).abs() < 4_200.0 * 2.0);
    }
}

/// A session clip that is stretched pitch-locked and has a pitch envelope: its reader applies
/// the envelope, so the pitch moves an octave and the clip keeps its length (legacy clip loop),
/// rather than the engine reading the stretched output twice as fast.
#[test]
fn a_pitch_locked_session_clip_bends_its_pitch_and_keeps_its_length() {
    use crate::clip::SourceInfo;
    use crate::clip_stretch::{ClipStretchParams, StretchPlan, StretchedClipSource};

    // One second of 440 Hz stretched over four beats (two seconds).
    let mut buffer = AudioBuffer::new(1, 48_000);
    for (i, s) in buffer.channel_mut(0).iter_mut().enumerate() {
        *s = (core::f64::consts::TAU * 440.0 * i as f64 / SR).sin() as f32 * 0.5;
    }
    let buffer = Arc::new(buffer);
    let params = AudioClipParams {
        start_beat: 0.0,
        length_beats: 4.0,
        ..AudioClipParams::default()
    };
    let stretch = ClipStretchParams {
        use_time_stretch: true,
        ..ClipStretchParams::default()
    };
    let info = SourceInfo {
        sample_rate: SR,
        channels: 1,
        frames: 48_000,
    };
    let plan = StretchPlan::resolve(&params, &stretch, &info, 120.0, SR, true);
    assert!(plan.pitch_locked);
    let session = |pitch: Vec<(f64, f32)>| {
        let source = StretchedClipSource::new(Arc::clone(&buffer), Arc::from([]), plan, 96_000, SR);
        let mut desc = SessionDesc::with_master();
        let mut track = TrackDesc::new(TrackId(1), TrackKind::Audio, "A1");
        track.audio_clips.push(AudioClipDesc {
            params: StretchedClipSource::playback_params(&params),
            source: Arc::new(source),
        });
        track.clip_envelopes.push(crate::clip::ClipEnvelopeDesc {
            clip: 0,
            pitch,
            ..crate::clip::ClipEnvelopeDesc::default()
        });
        desc.tracks.push(track);
        desc.routes.push(to_master(1));
        desc
    };
    let crossings = |s: &[f32]| s.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
    let level = |s: &[f32]| s.iter().fold(0.0f32, |acc, v| acc.max(v.abs()));

    let plain = render(compile(&session(Vec::new()), 512), 4 * SPB, 512);
    let octave = render(compile(&session(vec![(0.0, 12.0)]), 512), 4 * SPB, 512);
    let ratio = crossings(&octave[0][..94_000]) as f64 / crossings(&plain[0][..94_000]) as f64;
    assert!((1.9..=2.1).contains(&ratio), "{ratio}");
    // Still sounding in its second second (the stretched output is not read up early).
    assert!(
        level(&octave[0][80_000..92_000]) > 0.1,
        "{}",
        level(&octave[0][80_000..92_000])
    );
    assert!(level(&plain[0][80_000..92_000]) > 0.1);
}

/// The editor's "SC <dB>" readout: an insert with a key input reports the peak of the key
/// signal it received since the last take; an insert without one reports nothing.
#[test]
fn an_insert_reports_the_peak_of_its_key_signal() {
    let offset = |id: u64, layout: BusLayout| {
        InsertDesc::new(
            InsertId(id),
            Arc::new(|| -> Box<dyn Processor> {
                Box::new(Offset {
                    offset: 0.0,
                    frames: Arc::new(AtomicU64::new(0)),
                    releases: Arc::new(AtomicU32::new(0)),
                })
            }),
            layout,
        )
    };
    let mut desc = SessionDesc::with_master();
    // The key track goes first with a clip effect: its slot sits in front of the keyed
    // inserts in the meter bank.
    let mut key = audio_track(1, 0.25);
    key.clip_chains.push(crate::session::ClipChainDesc {
        clip: 0,
        inserts: vec![offset(3, BusLayout::stereo_effect())],
        bypassed: false,
        mix: 1.0,
        input_gain: 1.0,
        output_gain: 1.0,
        slot_lanes: Vec::new(),
    });
    desc.tracks.push(key);
    let mut keyed = audio_track(2, 0.0);
    keyed
        .inserts
        .push(offset(1, BusLayout::stereo_effect_with_sidechain()));
    keyed.inserts.push(offset(2, BusLayout::stereo_effect()));
    desc.tracks.push(keyed);
    desc.routes.push(RouteDesc {
        kind: crate::session::RouteKind::Sidechain,
        ..RouteDesc::audio(TrackId(1), TrackId(2))
    });
    desc.routes.push(to_master(2));
    let plan = compile(&desc, 512);
    let meters = plan.meters();
    assert_eq!(meters.take_insert_key_peak(InsertId(1)), Some(0.0));
    assert_eq!(meters.insert_key_channels(InsertId(1)), Some(2));
    assert_eq!(meters.take_insert_key_peak(InsertId(2)), None);
    assert_eq!(meters.insert_key_channels(InsertId(2)), None);
    assert_eq!(meters.insert_key_channels(InsertId(3)), None);
    let _ = render(plan, SPB, 512);
    let peak = meters.take_insert_key_peak(InsertId(1)).unwrap();
    assert!((peak - 0.25).abs() < 0.02, "{peak}");
    // The take resets it.
    assert_eq!(meters.take_insert_key_peak(InsertId(1)), Some(0.0));
}

/// Copies its key input into the main bus (left from the key's first channel, right from its
/// last) and records how many key channels it was handed.
struct KeyCopy {
    channels: Arc<AtomicU32>,
}

impl Processor for KeyCopy {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let Some(key) = ctx.aux_inputs.first() else {
            return ProcessStatus::Continue;
        };
        let count = key.num_channels();
        self.channels
            .store(u32::try_from(count).unwrap_or(u32::MAX), Ordering::Relaxed);
        if count == 0 {
            return ProcessStatus::Continue;
        }
        for (out, source) in [(0, 0), (1, count - 1)] {
            let from = key.channel(source);
            for (s, k) in ctx.main.channel_mut(out).iter_mut().zip(from) {
                *s = *k;
            }
        }
        ProcessStatus::Continue
    }
}

/// A keyed insert on a mono key bus whose key track plays `left` / `right`: the key channels
/// the insert saw, the plan's reported key width and what the keyed track plays (`KeyCopy`
/// copies the key's first and last channel onto its output).
fn mono_key_render(left: f32, right: f32) -> (u32, Option<u32>, [f32; 2]) {
    let channels = Arc::new(AtomicU32::new(u32::MAX));
    let mut layout = BusLayout::stereo_effect();
    layout.inputs.push(BusInfo::aux("Key", ChannelLayout::Mono));
    let seen = Arc::clone(&channels);
    let keyed_insert = InsertDesc::new(
        InsertId(1),
        Arc::new(move || -> Box<dyn Processor> {
            Box::new(KeyCopy {
                channels: Arc::clone(&seen),
            })
        }),
        layout,
    );
    let mut desc = SessionDesc::with_master();
    let frames = 10 * SPB as usize;
    let mut source = AudioBuffer::new(2, frames);
    source.channel_mut(0).fill(left);
    source.channel_mut(1).fill(right);
    let mut key_track = TrackDesc::new(TrackId(1), TrackKind::Audio, "A1".to_owned());
    key_track.audio_clips.push(audio_clip(
        0.0,
        8.0,
        Arc::new(MemoryClipSource::new(Arc::new(source), SR)),
    ));
    desc.tracks.push(key_track);
    let mut keyed = audio_track(2, 0.0);
    keyed.inserts.push(keyed_insert);
    desc.tracks.push(keyed);
    desc.routes.push(RouteDesc {
        kind: crate::session::RouteKind::Sidechain,
        ..RouteDesc::audio(TrackId(1), TrackId(2))
    });
    desc.routes.push(to_master(2));
    let plan = compile(&desc, 512);
    let reported = plan.meters().insert_key_channels(InsertId(1));
    let out = render(plan, SPB, 512);
    // The key track is not routed to the master: what plays is the keyed track's copy of it.
    let mid = (SPB / 2) as usize;
    (
        channels.load(Ordering::Relaxed),
        reported,
        [out[0][mid], out[1][mid]],
    )
}

/// End to end with a plug-in whose key bus is mono: the engine folds the
/// track-wide sidechain to the one channel the bus has and reports the slot's own key width.
#[test]
fn a_mono_keyed_insert_gets_the_key_at_track_width_and_reports_one_key_channel() {
    let (channels, reported, out) = mono_key_render(0.25, 0.25);
    assert_eq!(reported, Some(1));
    assert_eq!(channels, 1);
    assert!(close(out[0], 0.25) && close(out[1], 0.25), "{out:?}");
}

/// 1.x: a stereo key that plays only on the right (0.4) reaches a
/// mono key bus as the average of its channels, 0.2, in one channel (main 2 + key 1). Before
/// this fold the hosts copied the key's left channel only, so the plug-in heard silence.
#[test]
fn a_right_only_stereo_key_reaches_a_mono_key_bus_as_its_average() {
    let (channels, reported, out) = mono_key_render(0.0, 0.4);
    assert_eq!(reported, Some(1));
    assert_eq!(channels, 1);
    assert!(
        (out[0] - 0.2).abs() < 1e-6 && (out[1] - 0.2).abs() < 1e-6,
        "{out:?}"
    );
}

/// Inserts with a key of their own ([`TrackDesc::insert_keys`]) hear the average of their own
/// sources and nothing of the sidechain routes into the track, which key the other insert.
#[test]
fn an_insert_with_its_own_key_hears_its_sources_and_not_the_track_key() {
    use crate::session::InsertKeyDesc;
    // Tracks 1 (0.25), 3 (0.5) and 4 (0.125) only key; track 4 through a route into track 2.
    let level = |own: Option<&[u64]>, layout: BusLayout, routed: bool| {
        let mut desc = SessionDesc::with_master();
        desc.tracks.push(audio_track(1, 0.25));
        let mut keyed = audio_track(2, 0.0625);
        keyed.inserts.push(InsertDesc::new(
            InsertId(1),
            Arc::new(|| -> Box<dyn Processor> {
                Box::new(KeyCopy {
                    channels: Arc::new(AtomicU32::new(0)),
                })
            }),
            layout,
        ));
        if let Some(sources) = own {
            keyed.insert_keys.push(InsertKeyDesc {
                insert: InsertId(1),
                sources: sources.iter().copied().map(TrackId).collect(),
            });
        }
        desc.tracks.push(keyed);
        desc.tracks.push(audio_track(3, 0.5));
        desc.tracks.push(audio_track(4, 0.125));
        if routed {
            desc.routes.push(RouteDesc {
                kind: crate::session::RouteKind::Sidechain,
                ..RouteDesc::audio(TrackId(4), TrackId(2))
            });
        }
        desc.routes.push(to_master(2));
        render(compile(&desc, 512), SPB, 512)[0][(SPB / 2) as usize]
    };
    let key = BusLayout::stereo_effect_with_sidechain;
    assert!(close(level(None, key(), true), 0.125));
    for routed in [false, true] {
        assert!(close(level(Some(&[1]), key(), routed), 0.25));
        assert!(close(level(Some(&[1, 3]), key(), routed), 0.375));
        assert!(close(level(Some(&[]), key(), routed), 0.0));
        // Without a key input the sources change nothing.
        assert!(close(
            level(Some(&[1]), BusLayout::stereo_effect(), routed),
            0.0625
        ));
    }
    // A key from the track itself is refused.
    let mut desc = SessionDesc::with_master();
    let mut own = audio_track(2, 0.1);
    own.inserts.push(InsertDesc::new(
        InsertId(1),
        Arc::new(|| {
            Box::new(Offset {
                offset: 0.0,
                frames: Arc::default(),
                releases: Arc::default(),
            })
        }),
        key(),
    ));
    own.insert_keys.push(InsertKeyDesc {
        insert: InsertId(1),
        sources: vec![TrackId(2)],
    });
    desc.tracks.push(own);
    let refused = SessionCompiler::new()
        .compile(&desc, &tempo(), &plan_config(512, ProcessMode::Offline))
        .err();
    assert!(matches!(refused, Some(CompileError::SelfRoute(TrackId(2)))));
}

/// 1.x: a keyed insert that plays its key (0.4) instead of its main
/// input (0.2) is, when bypassed, never called although its key is hot, and its track plays the
/// dry main input (0.2, within 1e-6).
#[test]
fn a_bypassed_keyed_insert_is_not_called_and_keeps_the_dry_main_input() {
    let session = |bypass: bool, channels: &Arc<AtomicU32>| {
        let seen = Arc::clone(channels);
        let mut keyed_insert = InsertDesc::new(
            InsertId(1),
            Arc::new(move || -> Box<dyn Processor> {
                Box::new(KeyCopy {
                    channels: Arc::clone(&seen),
                })
            }),
            BusLayout::stereo_effect_with_sidechain(),
        );
        keyed_insert.bypass = bypass;
        let mut desc = SessionDesc::with_master();
        desc.tracks.push(audio_track(1, 0.4));
        let mut keyed = audio_track(2, 0.2);
        keyed.inserts.push(keyed_insert);
        desc.tracks.push(keyed);
        // The key track reaches the keyed insert only.
        desc.routes.push(RouteDesc {
            kind: crate::session::RouteKind::Sidechain,
            ..RouteDesc::audio(TrackId(1), TrackId(2))
        });
        desc.routes.push(to_master(2));
        desc
    };
    let mid = (SPB / 2) as usize;
    let channels = Arc::new(AtomicU32::new(u32::MAX));
    let working = render(compile(&session(false, &channels), 512), SPB, 512);
    assert_eq!(channels.load(Ordering::Relaxed), 2);
    assert!(
        close(working[0][mid], 0.4),
        "the key did not reach the insert"
    );

    let channels = Arc::new(AtomicU32::new(u32::MAX));
    let bypassed = render(compile(&session(true, &channels), 512), SPB, 512);
    assert_eq!(
        channels.load(Ordering::Relaxed),
        u32::MAX,
        "a bypassed keyed insert was called"
    );
    for (side, samples) in bypassed.iter().enumerate() {
        assert!(
            samples[mid..].iter().all(|s| close(*s, 0.2)),
            "side {side}: the dry main input did not pass"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Host levels on pattern mixer chain slots.

/// RMS level of `out` over `range` against `reference`, in dB.
fn level_db(out: &[Vec<f32>; 2], reference: &[Vec<f32>; 2], range: std::ops::Range<usize>) -> f32 {
    let rms = |x: &[Vec<f32>; 2]| {
        let sum: f64 = x
            .iter()
            .flat_map(|ch| ch[range.clone()].iter())
            .map(|s| f64::from(*s) * f64::from(*s))
            .sum();
        sum.sqrt()
    };
    #[allow(clippy::cast_possible_truncation, reason = "a level in dB")]
    let db = (20.0 * (rms(out) / rms(reference)).log10()) as f32;
    db
}

/// As in 1.x, on a pattern mixer chain, whose slots load their input trim, output trim and level
/// match: the input
/// trim in front of the slot, the output trim behind it, and level matching that brings the
/// slot's output back to the level it hears, each measured in dB on an offline render.
#[test]
fn pattern_chain_slots_play_their_host_trims_and_level_match() {
    use crate::session::{InsertLevelsDesc, PatternChainDesc};
    /// Scales its input by a fixed gain.
    struct Scale(f32);
    impl Processor for Scale {
        fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
            Ok(())
        }
        fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
            for ch in 0..ctx.main.num_channels() {
                for s in ctx.main.channel_mut(ch).iter_mut() {
                    *s *= self.0;
                }
            }
            ProcessStatus::Continue
        }
    }
    let end = 4 * SPB;
    let window = usize::try_from(2 * SPB).unwrap()..usize::try_from(4 * SPB).unwrap();
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut base = pattern_session(&ons, &offs);
    base.tracks[1].inserts.clear();
    let chained = |gain: f32, levels: Option<HostLevels>| {
        let mut desc = base.clone();
        desc.tracks[1].pattern_chains.push(PatternChainDesc {
            pattern: 0,
            channel: 0,
            inserts: vec![InsertDesc::new(
                InsertId(70),
                Arc::new(move || Box::new(Scale(gain))),
                BusLayout::stereo_effect(),
            )],
            bypassed: false,
            mix: 1.0,
            input_gain: 1.0,
            output_gain: 1.0,
            slot_lanes: Vec::new(),
            keys: Vec::new(),
        });
        if let Some(levels) = levels {
            desc.tracks[1].insert_levels.push(InsertLevelsDesc {
                insert: InsertId(70),
                levels,
            });
        }
        desc
    };
    let plain = render(compile(&chained(1.0, None), 4096), end, 512);
    assert!(plain[0][window.clone()].iter().any(|s| s.abs() > 0.01));

    // Input trim +6 dB and output trim -4.5 dB, each alone: the channel moves by the knob.
    for (input_db, output_db) in [(6.0f32, 0.0f32), (0.0, -4.5), (-3.0, 0.0)] {
        let levels = HostLevels {
            input_db,
            output_db,
            ..HostLevels::default()
        };
        let out = render(compile(&chained(1.0, Some(levels)), 4096), end, 512);
        let db = level_db(&out, &plain, window.clone());
        let knob = input_db + output_db;
        assert!(
            (db - knob).abs() < 0.05,
            "input {input_db} dB, output {output_db} dB: measured {db} dB"
        );
    }
    // The input trim is in front of the slot, the output trim behind it: a slot that adds
    // 0.25 after a -6 dB input trim against the same slot before a -6 dB output trim.
    let probe = Arc::new(OffsetProbe::default());
    let offset_chain = |levels: HostLevels| {
        let mut desc = chained(1.0, Some(levels));
        desc.tracks[1].pattern_chains[0].inserts = vec![offset_insert(70, 0.25, &probe)];
        desc
    };
    let f = usize::try_from(3 * SPB).unwrap();
    let down = 10f32.powf(-0.3);
    let input = render(
        compile(
            &offset_chain(HostLevels {
                input_db: -6.0,
                ..HostLevels::default()
            }),
            4096,
        ),
        end,
        512,
    );
    let output = render(
        compile(
            &offset_chain(HostLevels {
                output_db: -6.0,
                ..HostLevels::default()
            }),
            4096,
        ),
        end,
        512,
    );
    assert!(
        (input[0][f] - (plain[0][f] * down + 0.25)).abs() < 1e-4,
        "input trim: {} against {}",
        input[0][f],
        plain[0][f] * down + 0.25
    );
    assert!(
        (output[0][f] - (plain[0][f] + 0.25) * down).abs() < 1e-4,
        "output trim: {} against {}",
        output[0][f],
        (plain[0][f] + 0.25) * down
    );

    // Level matching: a slot that adds 6 dB comes back to the level it hears; without the
    // switch it stays 6 dB up. The learned match is what the meters show.
    let louder = render(compile(&chained(2.0, None), 4096), end, 512);
    let up = level_db(&louder, &plain, window.clone());
    assert!((up - 6.02).abs() < 0.05, "unmatched: {up} dB");
    let matched = HostLevels {
        match_output: true,
        ..HostLevels::default()
    };
    let plan = compile(&chained(2.0, Some(matched)), 4096);
    let meters = plan.meters();
    let out = render(plan, end, 512);
    let db = level_db(&out, &plain, window.clone());
    assert!(db.abs() < 0.05, "matched: {db} dB");
    let learned = meters.insert_matched_db(InsertId(70)).unwrap();
    assert!((learned + 6.02).abs() < 0.05, "learned {learned} dB");
    // Matching and an output trim: the trim stays an offset on top of the match.
    let both = HostLevels {
        match_output: true,
        output_db: 3.0,
        ..HostLevels::default()
    };
    let out = render(compile(&chained(2.0, Some(both)), 4096), end, 512);
    let db = level_db(&out, &plain, window);
    assert!(
        (db - 3.0).abs() < 0.05,
        "matched with +3 dB output: {db} dB"
    );
}

/// Burns a fixed amount of arithmetic per frame (the heavy plug-in of the CPU tests).
struct Burn {
    rounds: u32,
}

impl Processor for Burn {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for s in ctx.main.channel_mut(0).iter_mut() {
            let mut x = *s;
            for _ in 0..self.rounds {
                x = std::hint::black_box(x.mul_add(0.999_9, 1.0e-7));
            }
            *s += std::hint::black_box(x) * 0.0;
        }
        ProcessStatus::Continue
    }
}

/// Each insert's process time is published per block through the meter
/// bank as a 1 s average and a peak in percent of the audio processed; the ranking puts the
/// heavy insert first; an insert not in the plan reads `None`.
#[test]
fn per_node_cpu_is_published_and_ranks_the_heavy_node_first() {
    let mut desc = SessionDesc::with_master();
    for (id, rounds) in [(1u64, 0u32), (2, 400), (3, 1)] {
        let mut track = audio_track(id, 0.25);
        track.inserts.push(InsertDesc::new(
            InsertId(id * 10),
            Arc::new(move || Box::new(Burn { rounds })),
            BusLayout::stereo_effect(),
        ));
        desc.tracks.push(track);
        desc.routes.push(to_master(id));
    }
    let plan = compile(&desc, 512);
    let meters = plan.meters();
    assert_eq!(
        meters.insert_cpu(InsertId(20)),
        Some(crate::plan::InsertCpu::default()),
        "zero before the first block"
    );
    let _ = render(plan, 4 * SPB, 512);

    let ranking = meters.insert_cpu_ranking();
    assert_eq!(ranking.len(), 3, "{ranking:?}");
    assert_eq!(
        ranking[0].0,
        InsertId(20),
        "the heavy insert first: {ranking:?}"
    );
    let heavy = meters.insert_cpu(InsertId(20)).unwrap();
    let light = meters.insert_cpu(InsertId(10)).unwrap();
    assert!(heavy.average_percent > 0.0 && heavy.peak_percent >= heavy.average_percent * 0.5);
    assert!(
        heavy.average_percent > 4.0 * light.average_percent.max(1.0e-6),
        "heavy {heavy:?} light {light:?}"
    );
    assert!(meters.insert_cpu(InsertId(99)).is_none());
}

// ---------------------------------------------------------------------------------------------
// 1.x parity.

/// 1.x: the default Pattern output is the Master, not
/// the first audio or bus channel; a bus or an unknown track is no Pattern output either; and
/// without a Master nothing else is picked (the session does not compile).
#[test]
fn the_default_pattern_output_is_the_master_and_never_another_channel() {
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut desc = pattern_session(&ons, &offs);
    // A bus in front of the audio track: legacy once picked the first such channel.
    desc.tracks
        .insert(1, TrackDesc::new(TrackId(3), TrackKind::Bus, "Bus"));
    desc.routes.push(to_master(3));
    let target = |desc: &SessionDesc| -> Vec<TrackId> {
        let plan = compile(desc, 256);
        plan.units
            .iter()
            .filter_map(|cell| {
                cell.try_borrow()
                    .filter(|unit| unit.node.plays_pattern)
                    .map(|unit| unit.node.id)
            })
            .collect()
    };
    assert_eq!(target(&desc), vec![TrackId(0)], "default");
    for other in [TrackId(3), TrackId(42)] {
        desc.pattern_target = Some(other);
        assert_eq!(target(&desc), vec![TrackId(0)], "{other:?}");
    }
    desc.pattern_target = Some(TrackId(1));
    assert_eq!(target(&desc), vec![TrackId(1)], "a source track");

    desc.pattern_target = None;
    desc.tracks.retain(|t| t.kind != TrackKind::Master);
    desc.routes.retain(|r| r.destination != TrackId(0));
    let error = SessionCompiler::new()
        .compile(&desc, &tempo(), &plan_config(256, ProcessMode::Offline))
        .err();
    assert!(matches!(error, Some(CompileError::NoMaster)), "{error:?}");
}

/// 1.x: a bus fed while muted plays nothing of that
/// input once it is unmuted (its source has gone quiet).
#[test]
fn unmuting_a_bus_does_not_replay_stale_input() {
    let build = |muted: bool| {
        let mut desc = SessionDesc::with_master();
        let mut source = TrackDesc::new(TrackId(1), TrackKind::Audio, "Source");
        // One block (256 frames) of 0.8, then silence.
        source
            .audio_clips
            .push(audio_clip(0.0, 256.0 / 24_000.0, dc_source(0.8, 256)));
        desc.tracks.push(source);
        let mut bus = TrackDesc::new(TrackId(2), TrackKind::Bus, "Bus");
        bus.mute = muted;
        desc.tracks.push(bus);
        desc.routes.push(RouteDesc::audio(TrackId(1), TrackId(2)));
        desc.routes.push(to_master(2));
        desc
    };
    let start = |desc: &SessionDesc| {
        let (mut engine, mut handle) = live_engine(256);
        let mut compiler = SessionCompiler::new();
        let plan = live_plan(&compiler, desc, &engine);
        handle.send_session(&mut compiler, plan).unwrap();
        handle.transport(TransportCommand::Play).unwrap();
        let first = run(&mut engine, 256);
        (engine, handle, first)
    };
    // Unmuted the block is heard (inside the clip's edge fades): the bus carries the source.
    let (_, _, heard) = start(&build(false));
    let peak = heard.channel(0).iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(peak > 0.4, "{peak}");

    let (mut engine, mut handle, _) = start(&build(true));
    handle
        .send(Command::SetTrack {
            track: TrackId(2),
            change: TrackChange::Mute(false),
        })
        .unwrap();
    for block in 0..4 {
        let out = run(&mut engine, 256);
        assert!(
            out.channel(0)
                .iter()
                .chain(out.channel(1))
                .all(|s| *s == 0.0),
            "block {block} replayed the muted input"
        );
    }
}

/// 1.x: the Master meter keeps above-unity headroom.
#[test]
fn the_master_meter_keeps_headroom_above_unity() {
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(audio_track(1, 1.25));
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    for _ in 0..4 {
        run(&mut engine, 256);
    }
    let peak = handle.shared().master_peak[0].load(Ordering::Relaxed);
    assert!(peak > 1.0, "{peak}");
    assert!(close(peak, 1.25), "{peak}");
}

/// 1.x: an offline render moves the cursor every block and
/// still starts a held note once, whatever the block size; a pattern lane alike.
#[test]
fn an_offline_render_does_not_retrigger_a_held_note_each_block() {
    for block in [64u32, 256, 4096] {
        let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
        let mut desc = SessionDesc::with_master();
        desc.tracks.push(instrument_track(
            1,
            synth_insert(1, &ons, &offs),
            &[(0.5, 2.0, 100)],
        ));
        desc.routes.push(to_master(1));
        let _ = render(compile(&desc, block), 4 * SPB, block);
        assert_eq!(ons.load(Ordering::Relaxed), 1, "block {block}");
        assert_eq!(offs.load(Ordering::Relaxed), 1, "block {block}");

        // One pass of the pattern: its plug-in lane's four notes, once each.
        let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
        let pattern = pattern_session(&ons, &offs);
        let _ = render(compile(&pattern, block), 4 * SPB, block);
        assert_eq!(ons.load(Ordering::Relaxed), 4, "pattern, block {block}");
    }
}

/// As in 1.x: a cue mix lines an early source (no plug-in delay)
/// up with a late one (100 frames): both impulses at frame 10 land together at frame 110.
#[test]
fn a_cue_mix_lines_an_early_source_up_with_a_late_one() {
    use crate::session::{CueMixDesc, CueSendDesc};
    let impulse = |value: f32| -> Arc<dyn ClipSource> {
        let mut buffer = AudioBuffer::new(2, 24_000);
        buffer.channel_mut(0)[10] = value;
        buffer.channel_mut(1)[10] = value;
        Arc::new(MemoryClipSource::new(Arc::new(buffer), SR))
    };
    let hits = |late_level: f32| -> Vec<(usize, f32)> {
        let mut desc = SessionDesc::with_master();
        let mut late = TrackDesc::new(TrackId(1), TrackKind::Audio, "Late");
        late.audio_clips.push(audio_clip(0.0, 1.0, impulse(1.0)));
        late.inserts.push(InsertDesc::new(
            InsertId(10),
            Arc::new(|| {
                Box::new(LatencyDelay {
                    lines: [vec![0.0; 100], vec![0.0; 100]],
                    position: 0,
                })
            }),
            BusLayout::stereo_effect(),
        ));
        late.cue_sends = vec![CueSendDesc {
            mix: 0,
            level: late_level,
            pan: 0.0,
            pre_fader: true,
        }];
        let mut early = TrackDesc::new(TrackId(2), TrackKind::Audio, "Early");
        early.audio_clips.push(audio_clip(0.0, 1.0, impulse(0.5)));
        early.cue_sends = vec![CueSendDesc {
            mix: 0,
            level: 1.0,
            pan: 0.0,
            pre_fader: true,
        }];
        desc.tracks.push(late);
        desc.tracks.push(early);
        desc.routes.push(to_master(1));
        desc.routes.push(to_master(2));
        desc.cue_mixes = vec![CueMixDesc {
            enabled: true,
            out_left: Some(2),
            out_right: Some(3),
            ..CueMixDesc::default()
        }];
        let (mut engine, mut handle) = live_engine(256);
        let mut compiler = SessionCompiler::new();
        let plan = live_plan(&compiler, &desc, &engine);
        handle.send_session(&mut compiler, plan).unwrap();
        handle.transport(TransportCommand::Play).unwrap();
        let mut out = AudioBuffer::new(4, 256);
        engine.run_device_block(
            256,
            AudioView::empty(),
            out.view_mut(),
            StreamTime::default(),
        );
        out.channel(2)
            .iter()
            .enumerate()
            .filter(|(_, s)| s.abs() > 1.0e-6)
            .map(|(i, s)| (i, *s))
            .collect()
    };
    // The early source alone (the late send at zero) is held back by the late one's delay.
    let early = hits(0.0);
    assert_eq!(early.len(), 1, "{early:?}");
    assert_eq!(early[0].0, 110, "{early:?}");
    // Both: one impulse of both levels (1.0 + 0.5) at frame 110.
    let both = hits(1.0);
    assert_eq!(both.len(), 1, "{both:?}");
    assert_eq!(both[0].0, 110, "{both:?}");
    assert!(close(both[0].1, 3.0 * early[0].1), "{both:?} {early:?}");
}

/// A track's hardware latency counts in the cue mixes like a plug-in delay. With
/// 1 ms (48 frames) of outboard on one track, the other track's cue send is held back by 48
/// frames and the outboard track's own send is not; without it both play at once.
#[test]
fn a_cue_mix_lines_the_other_tracks_up_with_a_tracks_hardware_latency() {
    use crate::session::{CueMixDesc, CueSendDesc};
    let impulse = || -> Arc<dyn ClipSource> {
        let mut buffer = AudioBuffer::new(2, 24_000);
        buffer.channel_mut(0)[10] = 1.0;
        buffer.channel_mut(1)[10] = 1.0;
        Arc::new(MemoryClipSource::new(Arc::new(buffer), SR))
    };
    let send = |level: f32| CueSendDesc {
        mix: 0,
        level,
        pan: 0.0,
        pre_fader: true,
    };
    let hits = |hardware_ms: f32, outboard_level: f32, other_level: f32| -> Vec<usize> {
        let mut desc = SessionDesc::with_master();
        let mut outboard = TrackDesc::new(TrackId(1), TrackKind::Audio, "Outboard");
        outboard.audio_clips.push(audio_clip(0.0, 1.0, impulse()));
        outboard.hardware_latency_ms = hardware_ms;
        outboard.cue_sends = vec![send(outboard_level)];
        let mut other = TrackDesc::new(TrackId(2), TrackKind::Audio, "Other");
        other.audio_clips.push(audio_clip(0.0, 1.0, impulse()));
        other.cue_sends = vec![send(other_level)];
        desc.tracks.push(outboard);
        desc.tracks.push(other);
        desc.routes.push(to_master(1));
        desc.routes.push(to_master(2));
        desc.cue_mixes = vec![CueMixDesc {
            enabled: true,
            out_left: Some(2),
            out_right: Some(3),
            ..CueMixDesc::default()
        }];
        let (mut engine, mut handle) = live_engine(256);
        let mut compiler = SessionCompiler::new();
        let plan = live_plan(&compiler, &desc, &engine);
        handle.send_session(&mut compiler, plan).unwrap();
        handle.transport(TransportCommand::Play).unwrap();
        let mut out = AudioBuffer::new(4, 256);
        engine.run_device_block(
            256,
            AudioView::empty(),
            out.view_mut(),
            StreamTime::default(),
        );
        out.channel(2)
            .iter()
            .enumerate()
            .filter(|(_, s)| s.abs() > 1.0e-6)
            .map(|(i, _)| i)
            .collect()
    };
    assert_eq!(hits(0.0, 0.0, 1.0), vec![10]);
    assert_eq!(hits(1.0, 0.0, 1.0), vec![58]);
    assert_eq!(hits(1.0, 1.0, 0.0), vec![10]);
}

/// As in 1.x ("Cue taps ignore non-device threads (offline renders)"): an export
/// never feeds the cue mixes. The cue mix meter stays at zero and the rendered mix is the same
/// with or without the cue send.
#[test]
fn an_offline_render_never_feeds_the_cue_mixes() {
    use crate::session::{CueMixDesc, CueSendDesc};
    let build = |cue: bool| {
        let mut desc = SessionDesc::with_master();
        let mut track = audio_track(1, 0.5);
        if cue {
            track.cue_sends = vec![CueSendDesc {
                mix: 0,
                level: 1.0,
                pan: 0.0,
                pre_fader: true,
            }];
        }
        desc.tracks.push(track);
        desc.routes.push(to_master(1));
        desc.cue_mixes = vec![CueMixDesc {
            enabled: true,
            out_left: Some(2),
            out_right: Some(3),
            ..CueMixDesc::default()
        }];
        desc
    };
    let plan = compile(&build(true), 256);
    let meters = plan.meters();
    let with_cue = render(plan, 2 * SPB, 256);
    assert_eq!(meters.cue_level(0), Some([0.0, 0.0]));
    let without = render(compile(&build(false), 256), 2 * SPB, 256);
    assert_eq!(with_cue, without);
    assert!(close(with_cue[0][SPB as usize], 0.5));
}

// ---------------------------------------------------------------------------------------------
// The pre-fader peak, read without consuming it.

#[test]
fn the_pre_fader_peak_reads_before_the_fader_and_reading_does_not_consume_it() {
    let mut desc = SessionDesc::with_master();
    let mut track = audio_track(1, 0.8);
    track.volume = 0.25;
    desc.tracks.push(track);
    desc.routes.push(to_master(1));
    let (mut engine, mut handle) = live_engine(256);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    for _ in 0..8 {
        run(&mut engine, 256);
    }
    let pre = meters.pre_fader_level(TrackId(1)).unwrap();
    let post = meters.level(TrackId(1)).unwrap();
    for ch in 0..2 {
        assert!((pre[ch] - 0.8).abs() < 1e-3, "pre {pre:?}");
        assert!((post[ch] - 0.2).abs() < 1e-3, "post {post:?}");
    }
    // A second and a third reader see the same value.
    assert_eq!(meters.pre_fader_level(TrackId(1)), Some(pre));
    assert_eq!(meters.pre_fader_level(TrackId(1)), Some(pre));
    assert_eq!(meters.pre_fader_level(TrackId(42)), None);
    meters.clear_levels();
    assert_eq!(meters.pre_fader_level(TrackId(1)), Some([0.0, 0.0]));
}

// ---------------------------------------------------------------------------------------------
// Deactivate track.

/// Scales by a gain it was tuned to (a plug-in state the factory does not have) and counts
/// its process calls.
struct Tuned {
    gain: f32,
    calls: Arc<AtomicU32>,
}

impl Processor for Tuned {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for ch in 0..ctx.main.num_channels() {
            for s in ctx.main.channel_mut(ch).iter_mut() {
                *s *= self.gain;
            }
        }
        self.calls.fetch_add(1, Ordering::Relaxed);
        ProcessStatus::Continue
    }
}

#[test]
fn a_deactivated_track_uses_no_cpu_and_reactivates_with_the_same_plugin_state() {
    let calls = Arc::new(AtomicU32::new(0));
    let created = Arc::new(AtomicU32::new(0));
    let factory_calls = Arc::clone(&calls);
    let factory_created = Arc::clone(&created);
    // The factory would build the untuned plug-in: it must never be used.
    let mut insert = InsertDesc::new(
        InsertId(5),
        Arc::new(move || {
            factory_created.fetch_add(1, Ordering::Relaxed);
            Box::new(Tuned {
                gain: 1.0,
                calls: Arc::clone(&factory_calls),
            })
        }),
        BusLayout::stereo_effect(),
    );
    let instance = InsertInstance::new(Box::new(Tuned {
        gain: 0.37,
        calls: Arc::clone(&calls),
    }));
    insert.source = InsertSource::Instance(instance.clone());
    let mut desc = SessionDesc::with_master();
    let mut heavy = TrackDesc::new(TrackId(1), TrackKind::Audio, "Heavy");
    heavy
        .audio_clips
        .push(audio_clip(0.0, 8.0, wiggle_source(10 * SPB as usize, SR)));
    heavy.inserts.push(insert);
    desc.tracks.push(heavy);
    desc.tracks.push(audio_track(2, 0.1));
    desc.routes.push(to_master(1));
    desc.routes.push(to_master(2));
    let end = 4 * SPB;

    let before = render(compile(&desc, 512), end, 512);
    let played = calls.load(Ordering::Relaxed);
    assert!(played > 0);
    assert!(instance.is_home());

    // Deactivated: the plug-in stays with the application (never lent, never called), the
    // plan has no such insert, and the rest of the session plays as if the track were gone.
    assert!(desc.set_deactivated(TrackId(1), true));
    assert!(!desc.set_deactivated(TrackId(0), true), "the master stays");
    assert!(!desc.set_deactivated(TrackId(9), true));
    let plan = compile(&desc, 512);
    assert!(
        instance.is_home(),
        "a deactivated track's plug-in is not loaded"
    );
    assert!(plan.meters().insert_cpu(InsertId(5)).is_none());
    let off = render(plan, end, 512);
    assert_eq!(calls.load(Ordering::Relaxed), played, "no process call");
    let mut alone = desc.clone();
    alone.tracks.retain(|t| t.id != TrackId(1));
    alone.routes.retain(|r| r.source != TrackId(1));
    assert_eq!(off, render(compile(&alone, 512), end, 512));
    assert!(desc.tracks[1].deactivated && desc.tracks[1].inserts.len() == 1);

    // Reactivated: the same instance with the same state, the same render bit for bit.
    assert!(desc.set_deactivated(TrackId(1), false));
    let after = render(compile(&desc, 512), end, 512);
    assert_eq!(after, before);
    assert_eq!(
        created.load(Ordering::Relaxed),
        0,
        "the factory was not used"
    );
    assert!(instance.is_home());
}

/// A deactivated track or bus is silent whatever mute or solo change arrives, and
/// the solo of a deactivated source silences nobody.
#[test]
fn a_deactivated_bus_stays_silent_through_mute_and_solo_changes() {
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(audio_track(1, 0.25));
    desc.tracks.push(audio_track(2, 0.5));
    desc.tracks
        .push(TrackDesc::new(TrackId(3), TrackKind::Bus, "Bus"));
    desc.tracks.push(audio_track(4, 0.125));
    desc.routes.push(RouteDesc::audio(TrackId(1), TrackId(3)));
    desc.routes.push(to_master(2));
    desc.routes.push(to_master(3));
    desc.routes.push(to_master(4));
    assert!(desc.set_deactivated(TrackId(3), true));
    assert!(desc.set_deactivated(TrackId(4), true));

    let (mut engine, mut handle) = live_engine(512);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Locate(SPB)).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let _ = run(&mut engine, 512);
    let out = run(&mut engine, 512);
    assert!(close(out.channel(0)[300], 0.5), "{}", out.channel(0)[300]);

    let changes = [
        (TrackId(3), TrackChange::Mute(false)),
        (TrackId(3), TrackChange::Solo(true)),
        (TrackId(4), TrackChange::Mute(false)),
        (TrackId(4), TrackChange::Solo(true)),
    ];
    for (track, change) in changes {
        handle.send(Command::SetTrack { track, change }).unwrap();
        let _ = run(&mut engine, 512);
        let out = run(&mut engine, 512);
        // Only the active track 2 plays: the bus (fed 0.25 by track 1) and the deactivated
        // source stay silent, and the deactivated source's solo does not mute track 2.
        assert!(
            close(out.channel(0)[300], 0.5),
            "{change:?} on {track:?}: {}",
            out.channel(0)[300]
        );
    }

    // Reactivated, the bus plays its input again (the stand-in's mute is gone with it).
    assert!(desc.set_deactivated(TrackId(3), false));
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let _ = run(&mut engine, 512);
    let _ = run(&mut engine, 512);
    let out = run(&mut engine, 512);
    assert!(close(out.channel(0)[300], 0.75), "{}", out.channel(0)[300]);
    handle.collect_garbage();
}

/// A built-in processor that takes a new gain from the control side once (state the factory
/// does not have), and counts its releases.
struct Learner {
    gain: f32,
    tune: Arc<AtomicU32>,
    releases: Arc<AtomicU32>,
}

impl Processor for Learner {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let tuned = self.tune.swap(0, Ordering::Relaxed);
        if tuned != 0 {
            self.gain = f32::from_bits(tuned);
        }
        for ch in 0..ctx.main.num_channels() {
            for s in ctx.main.channel_mut(ch).iter_mut() {
                *s *= self.gain;
            }
        }
        ProcessStatus::Continue
    }

    fn release(&mut self) {
        self.releases.fetch_add(1, Ordering::Relaxed);
    }
}

/// A factory (built-in) insert of a deactivated track parks with its live state and
/// comes back with it at reactivation: the same processor, never released, the same output
/// bit for bit.
#[test]
fn a_deactivated_track_keeps_its_builtin_insert_state() {
    let created = Arc::new(AtomicU32::new(0));
    let releases = Arc::new(AtomicU32::new(0));
    let tune = Arc::new(AtomicU32::new(0));
    let (made, released, knob) = (
        Arc::clone(&created),
        Arc::clone(&releases),
        Arc::clone(&tune),
    );
    let insert = InsertDesc::new(
        InsertId(7),
        Arc::new(move || {
            made.fetch_add(1, Ordering::Relaxed);
            Box::new(Learner {
                gain: 1.0,
                tune: Arc::clone(&knob),
                releases: Arc::clone(&released),
            }) as Box<dyn Processor>
        }),
        BusLayout::stereo_effect(),
    );
    let mut desc = SessionDesc::with_master();
    let mut heavy = audio_track(1, 0.5);
    heavy.inserts.push(insert);
    desc.tracks.push(heavy);
    desc.tracks.push(audio_track(2, 0.25));
    desc.routes.push(to_master(1));
    desc.routes.push(to_master(2));

    let (mut engine, mut handle) = live_engine(512);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Locate(SPB)).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let _ = run(&mut engine, 512);
    tune.store(0.37_f32.to_bits(), Ordering::Relaxed);
    let _ = run(&mut engine, 512);
    let _ = run(&mut engine, 512);
    let tuned = run(&mut engine, 512);
    assert!(
        close(tuned.channel(0)[300], 0.5 * 0.37 + 0.25),
        "{}",
        tuned.channel(0)[300]
    );

    // Deactivated: the insert leaves the plan and parks, unreleased.
    assert!(desc.set_deactivated(TrackId(1), true));
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    // Reactivating before the old plan came back: the processor is on its way, not rebuilt.
    let mut early = desc.clone();
    assert!(early.set_deactivated(TrackId(1), false));
    assert!(matches!(
        compiler.compile(&early, &tempo(), &PlanConfig::for_engine(engine.config())),
        Err(CompileError::InstanceMissing(InsertId(7)))
    ));
    let _ = run(&mut engine, 512);
    let off = run(&mut engine, 512);
    assert!(close(off.channel(0)[300], 0.25), "{}", off.channel(0)[300]);
    handle.collect_garbage();
    assert_eq!(compiler.parked.held(), 1);
    assert_eq!(releases.load(Ordering::Relaxed), 0, "parked, not released");

    // Reactivated: the same processor with its state, the same output bit for bit.
    assert!(desc.set_deactivated(TrackId(1), false));
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    assert_eq!(compiler.parked.held(), 0);
    let _ = run(&mut engine, 512);
    let _ = run(&mut engine, 512);
    let _ = run(&mut engine, 512);
    let back = run(&mut engine, 512);
    assert_eq!(back.channel(0), tuned.channel(0));
    assert_eq!(back.channel(1), tuned.channel(1));
    assert_eq!(created.load(Ordering::Relaxed), 1, "the factory ran once");
    assert_eq!(releases.load(Ordering::Relaxed), 0);
    handle.collect_garbage();

    // Deactivated again, then the track is removed: the parked processor is released.
    assert!(desc.set_deactivated(TrackId(1), true));
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let _ = run(&mut engine, 512);
    handle.collect_garbage();
    assert_eq!(compiler.parked.held(), 1);
    desc.tracks.retain(|t| t.id != TrackId(1));
    desc.routes.retain(|r| r.source != TrackId(1));
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    assert_eq!(compiler.parked.held(), 0);
    assert_eq!(releases.load(Ordering::Relaxed), 1);
    let _ = run(&mut engine, 512);
    handle.collect_garbage();
    assert_eq!(created.load(Ordering::Relaxed), 1);
}

/// A built-in processor whose only state is a value taken from the control side once; it
/// reports the value it holds on every block and counts its creations and releases.
struct Keeper {
    value: u32,
    tune: Arc<AtomicU32>,
    seen: Arc<AtomicU32>,
    releases: Arc<AtomicU32>,
}

impl Processor for Keeper {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, _ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let tuned = self.tune.swap(0, Ordering::Relaxed);
        if tuned != 0 {
            self.value = tuned;
        }
        self.seen.store(self.value, Ordering::Relaxed);
        ProcessStatus::Continue
    }

    fn release(&mut self) {
        self.releases.fetch_add(1, Ordering::Relaxed);
    }
}

/// The counters of one [`Keeper`] factory.
#[derive(Default)]
struct KeeperCounts {
    created: Arc<AtomicU32>,
    releases: Arc<AtomicU32>,
    tune: Arc<AtomicU32>,
    seen: Arc<AtomicU32>,
}

impl KeeperCounts {
    fn factory(&self) -> crate::session::ProcessorFactory {
        let (made, released, tune, seen) = (
            Arc::clone(&self.created),
            Arc::clone(&self.releases),
            Arc::clone(&self.tune),
            Arc::clone(&self.seen),
        );
        Arc::new(move || {
            made.fetch_add(1, Ordering::Relaxed);
            Box::new(Keeper {
                value: 1,
                tune: Arc::clone(&tune),
                seen: Arc::clone(&seen),
                releases: Arc::clone(&released),
            }) as Box<dyn Processor>
        })
    }

    /// Plays from the start until the processor reports a value (at most 100 blocks).
    fn played(&self, engine: &mut Engine, handle: &mut EngineHandle) -> u32 {
        self.seen.store(0, Ordering::Relaxed);
        handle.transport(TransportCommand::Locate(0)).unwrap();
        for _ in 0..100 {
            let _ = run(engine, 512);
            let seen = self.seen.load(Ordering::Relaxed);
            if seen != 0 {
                return seen;
            }
        }
        0
    }
}

/// Deactivation for the built-in processors outside the track's own inserts: `desc` holds one
/// [`Keeper`] of `counts` on track 1 (a clip chain, a pattern chain or a lane instrument).
/// Deactivating the track parks it with its state, reactivating brings the same processor
/// back, removing the deactivated track releases it. `held` counts every built-in processor
/// of the track (its own built-in inserts park as well).
fn assert_parks_across_deactivation(
    mut desc: SessionDesc,
    counts: &KeeperCounts,
    held: usize,
    what: &str,
) {
    const TUNED: u32 = 0x5eed;
    let (mut engine, mut handle) = live_engine(512);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    counts.tune.store(TUNED, Ordering::Relaxed);
    let _ = counts.played(&mut engine, &mut handle);
    assert_eq!(
        counts.played(&mut engine, &mut handle),
        TUNED,
        "{what}: the processor never ran"
    );

    assert!(desc.set_deactivated(TrackId(1), true));
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    assert_eq!(
        counts.played(&mut engine, &mut handle),
        0,
        "{what}: ran deactivated"
    );
    handle.collect_garbage();
    assert_eq!(compiler.parked.held(), held, "{what}: parked");
    assert_eq!(
        counts.releases.load(Ordering::Relaxed),
        0,
        "{what}: released"
    );

    assert!(desc.set_deactivated(TrackId(1), false));
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    assert_eq!(compiler.parked.held(), 0, "{what}: lent back");
    assert_eq!(
        counts.played(&mut engine, &mut handle),
        TUNED,
        "{what}: the state did not come back"
    );
    assert_eq!(counts.created.load(Ordering::Relaxed), 1, "{what}: rebuilt");
    assert_eq!(
        counts.releases.load(Ordering::Relaxed),
        0,
        "{what}: released"
    );
    handle.collect_garbage();

    assert!(desc.set_deactivated(TrackId(1), true));
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let _ = run(&mut engine, 512);
    handle.collect_garbage();
    assert_eq!(compiler.parked.held(), held, "{what}: parked again");
    desc.tracks.retain(|t| t.id != TrackId(1));
    desc.routes.retain(|r| r.source != TrackId(1));
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    assert_eq!(compiler.parked.held(), 0, "{what}: kept after removal");
    assert_eq!(
        counts.releases.load(Ordering::Relaxed),
        1,
        "{what}: not released"
    );
    let _ = run(&mut engine, 512);
    handle.collect_garbage();
    assert_eq!(counts.created.load(Ordering::Relaxed), 1, "{what}: rebuilt");
}

#[test]
fn a_deactivated_track_keeps_its_clip_chain_state() {
    let counts = KeeperCounts::default();
    let mut desc = SessionDesc::with_master();
    let mut t = audio_track(1, 0.25);
    t.clip_chains.push(crate::session::ClipChainDesc {
        clip: 0,
        inserts: vec![InsertDesc::new(
            InsertId(50),
            counts.factory(),
            BusLayout::stereo_effect(),
        )],
        bypassed: false,
        mix: 1.0,
        input_gain: 1.0,
        output_gain: 1.0,
        slot_lanes: Vec::new(),
    });
    desc.tracks.push(t);
    desc.routes.push(to_master(1));
    assert_parks_across_deactivation(desc, &counts, 1, "clip chain");
}

#[test]
fn a_deactivated_track_keeps_its_pattern_chain_state() {
    let counts = KeeperCounts::default();
    let (ons, offs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
    let mut desc = pattern_session(&ons, &offs);
    desc.tracks[1]
        .pattern_chains
        .push(crate::session::PatternChainDesc {
            pattern: 0,
            channel: 0,
            inserts: vec![InsertDesc::new(
                InsertId(70),
                counts.factory(),
                BusLayout::stereo_effect(),
            )],
            bypassed: false,
            mix: 1.0,
            input_gain: 1.0,
            output_gain: 1.0,
            slot_lanes: Vec::new(),
            keys: Vec::new(),
        });
    assert_parks_across_deactivation(desc, &counts, 2, "pattern chain");
}

#[test]
fn a_deactivated_track_keeps_its_lane_instrument_state() {
    let counts = KeeperCounts::default();
    let probe = Arc::new(MpeProbe::default());
    let mut desc = lane_mpe_session(&probe, None);
    let lane = &mut desc.tracks[1].lane_instruments[0];
    assert!(lane.instance.is_none(), "a built-in lane instrument");
    lane.factory = counts.factory();
    assert_parks_across_deactivation(desc, &counts, 1, "lane instrument");
}

// ---------------------------------------------------------------------------------------------
// Hardware latency per track.

/// Track 1 (hard left) and track 2 (hard right) both start a level at beat 1; track 1 has
/// `hardware_ms` of hardware latency.
fn hardware_latency_session(hardware_ms: f32) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    for (id, pan) in [(1, -1.0), (2, 1.0)] {
        let mut t = TrackDesc::new(TrackId(id), TrackKind::Audio, format!("A{id}"));
        t.audio_clips
            .push(audio_clip(1.0, 4.0, dc_source(0.5, 10 * SPB as usize)));
        t.pan = pan;
        desc.tracks.push(t);
        desc.routes.push(to_master(id));
    }
    desc.tracks[1].hardware_latency_ms = hardware_ms;
    desc
}

/// First frame of each channel that is not silent.
fn onsets(out: &[Vec<f32>; 2]) -> [usize; 2] {
    out.each_ref().map(|ch| {
        ch.iter()
            .position(|s| s.abs() > 1e-4)
            .expect("the channel never sounds")
    })
}

#[test]
fn hardware_latency_moves_its_track_earlier_against_the_others_in_an_export() {
    // None: both on the beat (the clips' first frame is the start of their fade-in), no
    // session latency.
    let plain = onsets(&render(
        compile(&hardware_latency_session(0.0), 512),
        2 * SPB,
        512,
    ));
    assert_eq!(plain[0], plain[1]);
    assert!(plain[0].abs_diff(SPB as usize) <= 1, "{plain:?}");
    // 10 ms at 48 kHz: the track with the outboard is taken 480 frames early, so the gear's
    // round trip lands it on the beat with the other track.
    let out = render(compile(&hardware_latency_session(10.0), 512), 2 * SPB, 512);
    assert_eq!(onsets(&out), [plain[0] - 480, plain[1]]);
    let plan = compile(&hardware_latency_session(10.0), 512);
    assert_eq!(plan.latency_frames(), 480);

    // Clamped to 0..=500 ms; non-finite reads 0.
    assert_eq!(
        compile(&hardware_latency_session(900.0), 512).latency_frames(),
        24_000
    );
    assert_eq!(
        compile(&hardware_latency_session(-5.0), 512).latency_frames(),
        0
    );
    assert_eq!(
        compile(&hardware_latency_session(f32::NAN), 512).latency_frames(),
        0
    );
    assert_eq!(hardware_latency_frames(10.0, 44_100.0), 441);
}

#[test]
fn hardware_latency_moves_its_track_earlier_live_and_follows_a_live_change() {
    /// Plays 2 beats from the start and returns the output.
    fn play(engine: &mut Engine, handle: &mut EngineHandle) -> [Vec<f32>; 2] {
        handle.transport(TransportCommand::Stop).unwrap();
        handle.transport(TransportCommand::Locate(0)).unwrap();
        handle.transport(TransportCommand::Play).unwrap();
        let mut out = [Vec::new(), Vec::new()];
        for _ in 0..(2 * SPB / 480) {
            let block = run(engine, 480);
            out[0].extend_from_slice(block.channel(0));
            out[1].extend_from_slice(block.channel(1));
        }
        out
    }
    let (mut engine, mut handle) = live_engine(512);
    let mut compiler = SessionCompiler::new();
    let mut desc = hardware_latency_session(0.0);
    let plan = live_plan(&compiler, &desc, &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    let [left, right] = onsets(&play(&mut engine, &mut handle));
    assert_eq!(left, right, "no hardware latency: together");

    // The audio thread does not realign on its own: the change needs a plan.
    handle
        .send(Command::SetTrack {
            track: TrackId(1),
            change: TrackChange::HardwareLatency(10.0),
        })
        .unwrap();
    let [left, right] = onsets(&play(&mut engine, &mut handle));
    assert_eq!(left, right, "the audio thread took a plan change");

    // The control thread applies it to the session and sends the new plan.
    assert!(desc.apply_plan_change(TrackId(1), TrackChange::HardwareLatency(10.0)));
    assert!(!desc.apply_plan_change(TrackId(1), TrackChange::HardwareLatency(10.0)));
    assert!(!desc.apply_plan_change(TrackId(9), TrackChange::HardwareLatency(10.0)));
    assert!(!desc.apply_plan_change(TrackId(1), TrackChange::Mute(true)));
    let plan = live_plan(&compiler, &desc, &engine);
    assert_eq!(plan.latency_frames(), 480);
    handle.send_session(&mut compiler, plan).unwrap();
    let [left, right] = onsets(&play(&mut engine, &mut handle));
    assert_eq!(right - left, 480, "10 ms at 48 kHz: 480 frames earlier");

    // Clamped like the description.
    assert!(desc.apply_plan_change(TrackId(1), TrackChange::HardwareLatency(800.0)));
    assert!((desc.tracks[1].hardware_latency_ms - 500.0).abs() < f32::EPSILON);
    assert!(desc.apply_plan_change(TrackId(1), TrackChange::HardwareLatency(f32::INFINITY)));
    assert!(desc.tracks[1].hardware_latency_ms == 0.0);
}

/// As in 1.x: a latent plug-in (64 samples) in an insert slot; the chain and
/// the session report a total latency of 64, and two such slots 128.
#[test]
fn a_64_sample_insert_gives_its_chain_a_total_latency_of_64() {
    let latent = |id: u64| {
        InsertDesc::new(
            InsertId(id),
            Arc::new(|| {
                Box::new(LatencyDelay {
                    lines: [vec![0.0; 64], vec![0.0; 64]],
                    position: 0,
                })
            }),
            BusLayout::stereo_effect(),
        )
    };
    let mut desc = SessionDesc::with_master();
    let mut t = audio_track(1, 0.5);
    t.inserts.push(latent(10));
    desc.tracks.push(t);
    desc.routes.push(to_master(1));
    let compiler = SessionCompiler::new();
    let config = plan_config(256, ProcessMode::Offline);
    let plan = compiler.compile(&desc, &tempo(), &config).unwrap();
    assert_eq!(plan.latency_frames(), 64);
    assert_eq!(compiler.insert_latency(InsertId(10)), Some(64));
    desc.tracks[1].inserts.push(latent(11));
    let plan = compiler.compile(&desc, &tempo(), &config).unwrap();
    assert_eq!(plan.latency_frames(), 128);
    assert_eq!(compiler.insert_latency(InsertId(11)), Some(64));
}

/// As in 1.x: a pre-fader send (gain 0.5, its own pan -0.5) is heard at
/// zero track volume and ignores the source's volume and pan; switched to post-fader it
/// follows them before its own pan; a muted source sends nothing, not even its last block.
#[test]
fn a_pre_fader_send_ignores_the_source_fader_and_a_muted_source_sends_nothing() {
    let build = |point: SendPoint, volume: f32, pan: f32| {
        let mut desc = SessionDesc::with_master();
        let mut source = audio_track(1, 0.2);
        source.volume = volume;
        source.pan = pan;
        desc.tracks.push(source);
        desc.routes.push(RouteDesc {
            point,
            gain: 0.5,
            pan: -0.5,
            ..RouteDesc::audio(TrackId(1), TrackId(0))
        });
        desc
    };
    let mid = SPB as usize;
    let at = |desc: &SessionDesc| {
        let out = render(compile(desc, 64), 2 * SPB, 64);
        (out[0][mid], out[1][mid])
    };
    let (l, r) = at(&build(SendPoint::Pre, 0.0, 0.0));
    assert!(
        close(l, 0.1) && close(r, 0.05),
        "pre at zero volume: {l} {r}"
    );
    let (l, r) = at(&build(SendPoint::Pre, 0.75, 1.0));
    assert!(
        close(l, 0.1) && close(r, 0.05),
        "pre ignores volume and pan: {l} {r}"
    );
    let (l, r) = at(&build(SendPoint::Post, 0.75, 1.0));
    assert!(
        close(l, 0.0) && close(r, 0.0375),
        "post follows volume and pan: {l} {r}"
    );

    // Live: the source plays through its pre-fader send, then is muted.
    let (mut engine, mut handle) = live_engine(64);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &build(SendPoint::Pre, 1.0, 0.0), &engine);
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    for _ in 0..(SPB / 64) {
        run(&mut engine, 64);
    }
    let heard = run(&mut engine, 64);
    assert!(close(heard.channel(0)[0], 0.1), "{}", heard.channel(0)[0]);
    handle
        .send(Command::SetTrack {
            track: TrackId(1),
            change: TrackChange::Mute(true),
        })
        .unwrap();
    for block in 0..8 {
        let out = run(&mut engine, 64);
        assert!(
            out.channel(0)
                .iter()
                .chain(out.channel(1))
                .all(|s| *s == 0.0),
            "block {block} after the mute replayed the source"
        );
    }
}

/// As in 1.x: a bus with its fader at zero still feeds a pre-fader route
/// from it at full level.
#[test]
fn a_bus_pre_fader_route_is_heard_with_the_bus_fader_at_zero() {
    let mut desc = SessionDesc::with_master();
    let mut source = audio_track(1, 0.2);
    source.pan = -1.0 / 3.0;
    desc.tracks.push(source);
    let mut bus = TrackDesc::new(TrackId(2), TrackKind::Bus, "Bus");
    bus.volume = 0.0;
    desc.tracks.push(bus);
    desc.routes.push(RouteDesc::audio(TrackId(1), TrackId(2)));
    desc.routes.push(RouteDesc {
        point: SendPoint::Pre,
        ..to_master(2)
    });
    let mid = SPB as usize;
    let out = render(compile(&desc, 64), 2 * SPB, 64);
    let direct = {
        let mut plain = SessionDesc::with_master();
        let mut source = audio_track(1, 0.2);
        source.pan = -1.0 / 3.0;
        plain.tracks.push(source);
        plain.routes.push(to_master(1));
        render(compile(&plain, 64), 2 * SPB, 64)
    };
    assert!(out[0][mid] > 0.1, "{}", out[0][mid]);
    assert!(
        close(out[0][mid], direct[0][mid]),
        "{} vs {}",
        out[0][mid],
        direct[0][mid]
    );
    assert!(
        close(out[1][mid], direct[1][mid]),
        "{} vs {}",
        out[1][mid],
        direct[1][mid]
    );
    // The same bus post-fader is silent.
    desc.routes[1].point = SendPoint::Post;
    let silent = render(compile(&desc, 64), 2 * SPB, 64);
    assert!(close(silent[0][mid], 0.0) && close(silent[1][mid], 0.0));
}

/// As in 1.x: a stereo signal reaching the Master (0.5 left, 0.125 right) is
/// unchanged, lights no unrelated audio or bus channel, and the Master meters keep left and
/// right apart.
#[test]
fn a_stereo_master_feed_lights_no_unrelated_channel_and_keeps_left_and_right() {
    let mut desc = SessionDesc::with_master();
    let mut source = audio_track(1, 0.5);
    source.pan = -0.75;
    desc.tracks.push(source);
    desc.tracks
        .push(TrackDesc::new(TrackId(2), TrackKind::Audio, "Idle"));
    desc.tracks
        .push(TrackDesc::new(TrackId(3), TrackKind::Bus, "Bus"));
    desc.routes.push(to_master(1));
    desc.routes.push(RouteDesc::audio(TrackId(2), TrackId(3)));
    desc.routes.push(to_master(3));
    let mid = SPB as usize;
    let out = render(compile(&desc, 64), 2 * SPB, 64);
    assert!(
        close(out[0][mid], 0.5) && close(out[1][mid], 0.125),
        "{} {}",
        out[0][mid],
        out[1][mid]
    );

    let (mut engine, mut handle) = live_engine(512);
    let mut compiler = SessionCompiler::new();
    let plan = live_plan(&compiler, &desc, &engine);
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    for _ in 0..(2 * SPB / 512) {
        run(&mut engine, 512);
    }
    assert_eq!(meters.vu(TrackId(2)), Some([0.0, 0.0]));
    assert_eq!(meters.vu(TrackId(3)), Some([0.0, 0.0]));
    let source = meters.vu(TrackId(1)).unwrap();
    assert!(
        (source[0] - 0.5).abs() < 1e-3 && (source[1] - 0.125).abs() < 1e-3,
        "{source:?}"
    );
    let left = handle.shared().master_peak[0].load(Ordering::Relaxed);
    let right = handle.shared().master_peak[1].load(Ordering::Relaxed);
    assert!(close(left, 0.5) && close(right, 0.125), "{left} {right}");
}

/// As in 1.x: a plain clip with a warp marker
/// (clip 0.55 s, source 0.49 s) plays its click at source 0.5 s 60 ms late, at 0.56 s.
#[test]
fn a_warped_plain_clip_plays_its_click_at_the_warped_time() {
    use crate::clip::SourceInfo;
    use crate::clip_stretch::{ClipStretchParams, StretchPlan, StretchedClipSource, WarpMarker};

    let mut buffer = AudioBuffer::new(2, SR as usize);
    for ch in 0..2 {
        for (k, s) in buffer.channel_mut(ch)[24_000..24_048]
            .iter_mut()
            .enumerate()
        {
            *s = 0.9 * (-(k as f32) / 8.0).exp();
        }
    }
    let buffer = Arc::new(buffer);
    let params = AudioClipParams {
        start_beat: 0.0,
        length_beats: 2.0,
        ..AudioClipParams::default()
    };
    let info = SourceInfo {
        sample_rate: SR,
        channels: 2,
        frames: buffer.frames() as u64,
    };
    let first_loud = |markers: Vec<WarpMarker>, block: u32| {
        let stretch = ClipStretchParams {
            warp_markers: markers,
            ..ClipStretchParams::default()
        };
        let plan = StretchPlan::resolve(&params, &stretch, &info, 120.0, SR, false);
        let source = StretchedClipSource::new(
            Arc::clone(&buffer),
            stretch.warp_markers.clone().into(),
            plan,
            2 * SPB as u64,
            SR,
        );
        let mut desc = SessionDesc::with_master();
        let mut track = TrackDesc::new(TrackId(1), TrackKind::Audio, "A1");
        track.audio_clips.push(AudioClipDesc {
            params: StretchedClipSource::playback_params(&params),
            source: Arc::new(source),
        });
        desc.tracks.push(track);
        desc.routes.push(to_master(1));
        let out = render(compile(&desc, block), 94 * 512, block);
        out[0].iter().position(|s| s.abs() > 0.05)
    };
    for block in [512, 100] {
        let plain = first_loud(Vec::new(), block).unwrap();
        assert!((plain as f64 / SR - 0.5).abs() < 0.001, "{block}: {plain}");
        let warped = first_loud(
            vec![WarpMarker {
                clip_seconds: 0.55,
                source_seconds: 0.49,
            }],
            block,
        )
        .unwrap();
        assert!(
            (warped as f64 / SR - 0.56).abs() < 0.01,
            "{block}: {warped}"
        );
    }
}

/// A MIDI clip note's probability is rolled when the session compiles, so the
/// instrument really gets about that share of the notes; the roll is the same in every
/// compile of the same clip (a note does not come and go between plays), 1 keeps every note
/// and 0 drops every note.
#[test]
fn note_probability_decides_which_notes_reach_the_instrument() {
    const NOTES: u8 = 200;
    let heard = |probability: f32| {
        let probe = Arc::new(MpeProbe::default());
        let recorder = Arc::clone(&probe);
        let mut desc = SessionDesc::with_master();
        let mut t = TrackDesc::new(TrackId(1), TrackKind::Instrument, "I1");
        t.inserts.push(InsertDesc {
            id: InsertId(1),
            source: InsertSource::Factory(Arc::new(move || {
                Box::new(MpeRecorder(Arc::clone(&recorder), 0))
            })),
            layout: BusLayout::stereo_instrument(),
            bypass: false,
            param_lanes: Vec::new(),
            mix: 1.0,
            midi_channel: 0,
            midi_out: false,
            idle: crate::session::IdleSkip::NEVER,
        });
        t.midi_clips.push(MidiClipDesc {
            id: 1,
            start_beats: 0.0,
            length_beats: f64::from(NOTES) * 0.25,
            notes: (0..NOTES)
                .map(|i| MidiNoteDesc {
                    start_beats: f64::from(i) * 0.25,
                    length_beats: 0.125,
                    key: 20 + i % 100,
                    probability,
                    ..MidiNoteDesc::default()
                })
                .collect(),
            ..MidiClipDesc::default()
        });
        desc.tracks.push(t);
        desc.routes.push(to_master(1));
        let end = SPB * (i64::from(NOTES) / 4 + 1);
        let _ = render(compile(&desc, 512), end, 512);
        probe.keys.lock().unwrap().clone()
    };
    assert_eq!(
        heard(1.0).len(),
        usize::from(NOTES),
        "probability 1 keeps every note"
    );
    assert!(heard(0.0).is_empty(), "probability 0 drops every note");
    let half = heard(0.5);
    assert!(
        (70..=130).contains(&half.len()),
        "kept {} of {NOTES}",
        half.len()
    );
    assert_eq!(heard(0.5), half, "the same notes play in every compile");
    let quarter = heard(0.25).len();
    assert!((25..=75).contains(&quarter), "kept {quarter} of {NOTES}");
}
