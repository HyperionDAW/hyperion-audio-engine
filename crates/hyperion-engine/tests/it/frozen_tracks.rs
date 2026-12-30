//! A frozen track sounds as it did live: the session with the track's freeze render against the
//! same session without it, played by the live engine and rendered offline (export). What sits
//! behind the freeze tap (fader, VCAs, hardware latency) works on the render exactly once, and a
//! track whose render would silence another channel plays live.
#![allow(
    clippy::float_cmp,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "test helpers; signals compare exact renders"
)]

use crate::support;

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{
    AudioBuffer, AudioView, BusInfo, BusLayout, ChannelLayout, PrepareInfo, ProcessContext,
    ProcessMode, ProcessStatus, Processor, ProcessorError,
};
use hyperion_engine::automation::{AutomationLane, AutomationPoint};
use hyperion_engine::midi_clip::{MidiClipDesc, MidiNoteDesc};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::render::{RenderOptions, RenderProgress, render_offline};
use hyperion_engine::session::{
    AuxOutputTap, FrozenTrack, InsertDesc, InsertId, MemoryClipSource, MidiPortDesc,
    MidiTargetDesc, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, RenderTarget, SessionCompiler};
use support::{GateSynth, SR, clip, source, tempo};

/// Two beats at 120 bpm.
const FRAMES: usize = 48_000;
/// The freeze renders hold more than what is compared, as a real one holds its tail.
const FREEZE_FRAMES: usize = 60_000;
const BLOCK: u32 = 256;
const MASTER: TrackId = TrackId(0);
/// The track that is frozen.
const TRACK: TrackId = TrackId(10);
/// Another track, live in every session.
const OTHER: TrackId = TrackId(11);
/// The null: 32-bit float rounding, -120 dB.
const NULL: f32 = 1.0e-6;

type Stereo = [Vec<f32>; 2];

/// Renders `0..frames` of `target` offline.
fn render(desc: &SessionDesc, target: RenderTarget, frames: usize) -> Stereo {
    let mut plan = SessionCompiler::new()
        .compile(
            desc,
            &tempo(),
            &PlanConfig {
                sample_rate: SR,
                max_block_frames: BLOCK,
                mode: ProcessMode::Offline,
            },
        )
        .expect("compile");
    plan.set_render_target(target).expect("target");
    let options = RenderOptions {
        start: 0,
        end: frames as i64,
        block_frames: BLOCK,
        ..RenderOptions::default()
    };
    let mut out = [Vec::new(), Vec::new()];
    render_offline(plan, &options, &RenderProgress::new(), |b| {
        out[0].extend_from_slice(b.channel(0));
        out[1].extend_from_slice(b.channel(1));
        Ok::<(), ()>(())
    })
    .expect("render");
    out
}

/// The master of the session, exported.
fn export(desc: &SessionDesc) -> Stereo {
    render(desc, RenderTarget::Master, FRAMES)
}

/// The master of the session as the live engine plays it from 0 (the plan's latency dropped).
fn play(desc: &SessionDesc) -> Stereo {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            desc,
            &tempo(),
            &PlanConfig {
                sample_rate: SR,
                max_block_frames: BLOCK,
                mode: ProcessMode::Realtime,
            },
        )
        .expect("compile");
    let latency = plan.latency_frames() as usize;
    handle.send_session(&mut compiler, plan).expect("send");
    handle.transport(TransportCommand::Play).expect("play");
    let mut block = AudioBuffer::new(2, BLOCK as usize);
    let mut out = [Vec::new(), Vec::new()];
    while out[0].len() < FRAMES + latency {
        engine.run_device_block(
            BLOCK,
            AudioView::empty(),
            block.view_mut(),
            StreamTime::default(),
        );
        for (ch, side) in out.iter_mut().enumerate() {
            side.extend_from_slice(block.channel(ch));
        }
        handle.collect_garbage();
    }
    for side in &mut out {
        side.drain(..latency);
        side.truncate(FRAMES);
    }
    out
}

fn peak(out: &Stereo) -> f32 {
    out.iter().flatten().fold(0.0_f32, |m, s| m.max(s.abs()))
}

fn largest_difference(a: &Stereo, b: &Stereo) -> f32 {
    assert_eq!(a[0].len(), b[0].len());
    a.iter()
        .zip(b)
        .flat_map(|(x, y)| x.iter().zip(y))
        .fold(0.0_f32, |m, (x, y)| m.max((x - y).abs()))
}

fn track(desc: &mut SessionDesc, id: TrackId) -> &mut TrackDesc {
    desc.tracks
        .iter_mut()
        .find(|t| t.id == id)
        .expect("the track is in the session")
}

/// The freeze render of `id`, taken from `side`.
fn freeze_file(side: &SessionDesc, id: TrackId) -> FrozenTrack {
    let samples = render(side, RenderTarget::Freeze(id), FREEZE_FRAMES);
    let mut buffer = AudioBuffer::new(2, FREEZE_FRAMES);
    for (ch, samples) in samples.iter().enumerate() {
        buffer.channel_mut(ch).copy_from_slice(samples);
    }
    FrozenTrack {
        source: Arc::new(MemoryClipSource::new(Arc::new(buffer), SR)),
    }
}

/// `live` with `id` playing the render taken from `side`.
fn frozen_from(live: &SessionDesc, side: &SessionDesc, id: TrackId) -> SessionDesc {
    let mut frozen = live.clone();
    track(&mut frozen, id).frozen = Some(freeze_file(side, id));
    frozen
}

/// `live` with `id` playing its own render, taken as the freeze service takes it: from a session
/// with only that track and the master.
fn frozen(live: &SessionDesc, id: TrackId) -> SessionDesc {
    let mut side = live.clone();
    side.tracks.retain(|t| t.id == id || t.id == MASTER);
    side.routes
        .retain(|r| r.source == id && r.destination == MASTER);
    frozen_from(live, &side, id)
}

/// The null test of a frozen session against the live one, in the export and in playback. Gives
/// the live export back.
fn assert_same(what: &str, live: &SessionDesc, frozen: &SessionDesc) -> Stereo {
    let exported = export(live);
    let difference = largest_difference(&exported, &export(frozen));
    assert!(
        difference < NULL,
        "{what}: the export differs by {difference}"
    );
    let difference = largest_difference(&play(live), &play(frozen));
    assert!(
        difference < NULL,
        "{what}: playback differs by {difference}"
    );
    exported
}

/// Two audio tracks on the master: [`TRACK`] with a fader, a pan and an offset insert, [`OTHER`]
/// quieter beside it.
fn two_tracks() -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut a = TrackDesc::new(TRACK, TrackKind::Audio, "Frozen");
    a.audio_clips.push(clip(0.0, 1.8, source(140_000, SR, 1)));
    a.inserts.push(InsertDesc::new(
        InsertId(1),
        Arc::new(|| Box::new(support::Offset(0.05))),
        BusLayout::stereo_effect(),
    ));
    a.volume = 0.8;
    a.pan = 0.25;
    let mut b = TrackDesc::new(OTHER, TrackKind::Audio, "Other");
    b.audio_clips.push(clip(0.25, 1.5, source(140_000, SR, 2)));
    b.volume = 0.3;
    desc.tracks.extend([a, b]);
    for id in [TRACK, OTHER] {
        desc.routes.push(RouteDesc::audio(id, MASTER));
    }
    desc
}

fn lane(points: &[(f64, f32)]) -> AutomationLane {
    let points = points.iter();
    AutomationLane::from_points(points.map(|&(beat, value)| AutomationPoint::new(beat, value)))
}

/// `live` must sound different from the same session without its VCA, or the null proves nothing.
fn assert_vca_heard(live: &SessionDesc, exported: &Stereo) {
    let mut without = live.clone();
    track(&mut without, TRACK).vca_gain = 1.0;
    track(&mut without, TRACK).vca_lanes.clear();
    assert!(
        largest_difference(exported, &export(&without)) > 0.01,
        "the VCA is not heard"
    );
}

#[test]
fn a_frozen_track_keeps_its_vca_gain() {
    // Below and above unity: a gain applied twice or not at all misses the null either way.
    for gain in [0.25, 1.6] {
        let mut live = two_tracks();
        track(&mut live, TRACK).vca_gain = gain;
        let exported = assert_same("static VCA gain", &live, &frozen(&live, TRACK));
        assert_vca_heard(&live, &exported);
    }
}

#[test]
fn a_muted_vca_silences_a_frozen_track_only() {
    let mut live = two_tracks();
    track(&mut live, TRACK).vca_gain = 0.0;
    let frozen = frozen(&live, TRACK);
    let exported = assert_same("muted VCA", &live, &frozen);
    assert_vca_heard(&live, &exported);
    // What is left is the other track, and it sounds.
    let mut alone = live.clone();
    alone.tracks.retain(|t| t.id != TRACK);
    alone.routes.retain(|r| r.source != TRACK);
    let alone = export(&alone);
    assert!(peak(&alone) > 0.05);
    assert!(largest_difference(&export(&frozen), &alone) < NULL);
}

#[test]
fn a_frozen_track_follows_its_vca_lane() {
    let mut live = two_tracks();
    let t = track(&mut live, TRACK);
    t.vca_lanes = vec![lane(&[(0.0, 1.0), (1.0, 0.1), (2.0, 0.9)])];
    // Beside its own fader lane.
    t.volume_lane = Some(lane(&[(0.0, 0.4), (2.0, 1.0)]));
    let exported = assert_same("VCA lane", &live, &frozen(&live, TRACK));
    assert_vca_heard(&live, &exported);
}

#[test]
fn a_frozen_track_follows_nested_vcas() {
    // Two automated VCAs of the chain and the static gain of the others.
    let mut live = two_tracks();
    let t = track(&mut live, TRACK);
    t.vca_gain = 0.7;
    t.vca_lanes = vec![
        lane(&[(0.0, 1.0), (1.0, 0.2)]),
        lane(&[(0.5, 0.3), (2.0, 1.2)]),
    ];
    let exported = assert_same("nested VCAs", &live, &frozen(&live, TRACK));
    assert_vca_heard(&live, &exported);
}

#[test]
fn a_frozen_track_sits_on_the_sample_it_had_with_hardware_latency() {
    // 10 ms: 480 frames. The lanes read the timeline, so a render placed late or early shows in
    // them as well as in the signal.
    const LATENCY: usize = 480;
    let mut live = two_tracks();
    let t = track(&mut live, TRACK);
    t.hardware_latency_ms = 10.0;
    t.volume_lane = Some(lane(&[(0.0, 0.2), (2.0, 1.0)]));
    t.vca_lanes = vec![lane(&[(0.0, 1.0), (2.0, 0.3)])];
    // The track plays that much early, so what its clip has in the first frames falls in front of
    // the timeline's start: it starts behind them here.
    t.audio_clips[0].params.start_beat = 0.25;
    t.inserts.clear();
    let frozen = frozen(&live, TRACK);
    let exported = assert_same("hardware latency", &live, &frozen);
    // The latency is heard: without it the track sits 480 frames later.
    let mut without = live.clone();
    track(&mut without, TRACK).hardware_latency_ms = 0.0;
    assert!(largest_difference(&exported, &export(&without)) > 0.01);

    // To the sample: both start at the same frame, early by the latency.
    let onset = |desc: &SessionDesc| {
        let mut alone = desc.clone();
        track(&mut alone, OTHER).mute = true;
        let out = export(&alone);
        out[0].iter().position(|s| s.abs() > 1.0e-7).expect("sound")
    };
    let clip_start = 6_000 - LATENCY;
    assert!(
        (clip_start..clip_start + 8).contains(&onset(&live)),
        "{}",
        onset(&live)
    );
    assert_eq!(onset(&live), onset(&frozen));
}

#[test]
fn without_a_vca_or_hardware_latency_the_render_plays_bit_for_bit() {
    // The stand-in 1.x projects and earlier builds play: the render as a clip from beat 0 behind
    // the track's own fader, lanes and pan.
    let mut live = two_tracks();
    track(&mut live, TRACK).volume_lane = Some(lane(&[(0.0, 0.4), (2.0, 1.0)]));
    let file = freeze_file(&live, TRACK);
    let mut frozen = live.clone();
    track(&mut frozen, TRACK).frozen = Some(file.clone());
    let mut by_hand = live;
    let t = track(&mut by_hand, TRACK);
    t.inserts.clear();
    t.audio_clips = vec![clip(0.0, FREEZE_FRAMES as f64 / 24_000.0, file.source)];
    let params = &mut t.audio_clips[0].params;
    params.min_fade_in_seconds = 0.0;
    params.min_fade_out_seconds = 0.0;
    params.source_has_rendered_boundary_fades = true;
    let exported = export(&frozen);
    assert!(peak(&exported) > 0.05);
    assert_eq!(exported, export(&by_hand));
    assert_eq!(play(&frozen), play(&by_hand));
}

/// An instrument with two auxiliary outputs, each with a signal of its own.
struct ThreeOutputs;

impl Processor for ThreeOutputs {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let start = ctx.transport.position.0;
        let wave = |i: usize, period: i64| {
            ((start + i as i64).rem_euclid(period)) as f32 / period as f32 * 0.2
        };
        for ch in 0..ctx.main.num_channels() {
            for (i, s) in ctx.main.channel_mut(ch).iter_mut().enumerate() {
                *s = wave(i, 700);
            }
        }
        for (bus, period) in [(0usize, 900), (1, 1_100)] {
            if let Some(out) = ctx.aux_outputs.get_mut(bus) {
                for ch in 0..out.num_channels() {
                    for (i, s) in out.channel_mut(ch).iter_mut().enumerate() {
                        *s = wave(i, period);
                    }
                }
            }
        }
        ProcessStatus::Continue
    }
}

#[test]
fn a_frozen_multi_output_instrument_keeps_its_linked_channels() {
    let mut live = SessionDesc::with_master();
    let mut synth = TrackDesc::new(TRACK, TrackKind::Instrument, "Drums");
    synth.inserts.push(InsertDesc::new(
        InsertId(1),
        Arc::new(|| Box::new(ThreeOutputs)),
        BusLayout {
            inputs: Vec::new(),
            outputs: vec![
                BusInfo::main("Output", ChannelLayout::Stereo),
                BusInfo::aux("Out 2", ChannelLayout::Stereo),
                BusInfo::aux("Out 3", ChannelLayout::Stereo),
            ],
        },
    ));
    live.tracks.push(synth);
    live.routes.push(RouteDesc::audio(TRACK, MASTER));
    for (id, bus) in [(TrackId(21), 1), (TrackId(22), 2)] {
        let mut channel = TrackDesc::new(id, TrackKind::Bus, format!("Out {bus}"));
        channel.aux_output_tap = Some(AuxOutputTap { source: TRACK, bus });
        live.tracks.push(channel);
        live.routes.push(RouteDesc::audio(id, MASTER));
    }
    let frozen = frozen(&live, TRACK);
    // Every linked channel on its own first: it must not go silent.
    for id in [TrackId(21), TrackId(22)] {
        let stem = render(&frozen, RenderTarget::Stem(id), FRAMES);
        assert!(peak(&stem) > 0.1, "channel {} is silent", id.0);
    }
    assert_same("multi-output", &live, &frozen);
}

/// [`TRACK`] and [`OTHER`] are instruments; `TRACK` has notes at the full beats, `OTHER` at the
/// halves.
fn two_instruments() -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    for (n, id) in [(0u64, TRACK), (1, OTHER)] {
        let mut t = TrackDesc::new(id, TrackKind::Instrument, format!("Synth {n}"));
        t.inserts.push(InsertDesc::new(
            InsertId(n + 1),
            Arc::new(|| Box::new(GateSynth::default())),
            BusLayout::stereo_instrument(),
        ));
        t.midi_clips.push(MidiClipDesc {
            id: id.0,
            start_beats: 0.0,
            length_beats: 2.0,
            notes: (0..2u8)
                .map(|beat| MidiNoteDesc {
                    start_beats: f64::from(beat) + 0.5 * n as f64,
                    length_beats: 0.3,
                    key: 60 + beat,
                    velocity: 100,
                    ..MidiNoteDesc::default()
                })
                .collect(),
            ..MidiClipDesc::default()
        });
        desc.tracks.push(t);
        desc.routes.push(RouteDesc::audio(id, MASTER));
    }
    desc
}

#[test]
fn a_frozen_track_still_plays_the_instrument_its_midi_goes_to() {
    let mut live = two_instruments();
    track(&mut live, TRACK).midi_target = Some(MidiTargetDesc {
        track: OTHER,
        channel: 1,
    });
    assert!(peak(&export(&live)) > 0.05);
    // Frozen at the source, then at the instrument that hears it: a render of either alone lacks
    // the notes that go from one to the other.
    assert_same("MIDI source", &live, &frozen(&live, TRACK));
    assert_same("MIDI target", &live, &frozen(&live, OTHER));
}

/// Passes its input.
struct Through;

impl Processor for Through {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, _ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        ProcessStatus::Continue
    }
}

#[test]
fn a_midi_port_that_leads_nowhere_does_not_hold_a_freeze_back() {
    // Only a link that plays counts: a port to a track that is not there, or to one that is no
    // instrument, leaves the render on.
    let mut live = two_tracks();
    let t = track(&mut live, TRACK);
    t.inserts.push(InsertDesc::new(
        InsertId(7),
        Arc::new(|| Box::new(Through)),
        BusLayout::stereo_effect(),
    ));
    for to in [TrackId(99), OTHER] {
        track(&mut live, TRACK).midi_port = Some(MidiPortDesc {
            insert: InsertId(7),
            track: to,
        });
        // A silent render tells which of the two plays.
        let mut silent = live.clone();
        track(&mut silent, TRACK).frozen = Some(FrozenTrack {
            source: Arc::new(MemoryClipSource::new(
                Arc::new(AudioBuffer::new(2, FREEZE_FRAMES)),
                SR,
            )),
        });
        let stem = render(&silent, RenderTarget::Stem(TRACK), FRAMES);
        assert!(peak(&stem) <= 0.0, "track {} counts as a link", to.0);
    }
}
