//! Cross-track MIDI ([`TrackDesc::midi_target`], user feature F1): a track's MIDI plays another
//! track's instrument on a chosen channel, in the same block, live and offline alike.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    reason = "test positions and exact expected samples"
)]

use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{
    AudioBuffer, AudioView, BusLayout, Event, EventBody, PrepareInfo, ProcessContext, ProcessMode,
    ProcessStatus, Processor, ProcessorError, TimeSignature,
};

use super::*;
use crate::engine::{Engine, EngineConfig};
use crate::midi_clip::{MidiClipDesc, MidiNoteDesc};
use crate::render::{RenderOptions, RenderProgress, render_offline};
use crate::session::{InsertDesc, MidiPortDesc, MidiTargetDesc, RouteDesc, TrackDesc};
use crate::transport::TransportCommand;

const SR: f64 = 48_000.0;
/// Samples per beat at 120 bpm.
const SPB: usize = 24_000;

fn tempo() -> TempoMap {
    TempoMap::constant(SR, 120.0, TimeSignature::COMMON)
}

/// Plays `0.1 * (channel + 1)` for every channel that holds a note, sample accurate; counts the
/// note-ons it hears.
struct ChannelSynth {
    held: [bool; 16],
    ons: Arc<AtomicU32>,
}

impl ChannelSynth {
    fn level(&self) -> f32 {
        self.held
            .iter()
            .enumerate()
            .filter(|(_, held)| **held)
            .map(|(channel, _)| 0.1 * (channel as f32 + 1.0))
            .sum()
    }
}

impl Processor for ChannelSynth {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let frames = ctx.frames as usize;
        let mut start = 0usize;
        let mut events = ctx.events_in.iter().peekable();
        loop {
            let end = events
                .peek()
                .map_or(frames, |e| (e.frame as usize).min(frames));
            let level = self.level();
            for ch in 0..ctx.main.num_channels() {
                for s in &mut ctx.main.channel_mut(ch)[start..end] {
                    *s += level;
                }
            }
            start = end;
            let mut any = false;
            while let Some(e) = events.next_if(|e| e.frame as usize <= start) {
                any = true;
                match e.body {
                    EventBody::NoteOn { channel, .. } => {
                        self.held[usize::from(channel & 15)] = true;
                        self.ons.fetch_add(1, Ordering::Relaxed);
                    }
                    EventBody::NoteOff { channel, .. } => {
                        self.held[usize::from(channel & 15)] = false;
                    }
                    EventBody::ControlChange { controller, .. }
                        if controller == hyperion_midi::cc::ALL_NOTES_OFF
                            || controller == hyperion_midi::cc::ALL_SOUND_OFF =>
                    {
                        self.held = [false; 16];
                    }
                    _ => {}
                }
            }
            if start >= frames && !any {
                break;
            }
        }
        ProcessStatus::Continue
    }

    fn reset(&mut self) {
        self.held = [false; 16];
    }
}

fn synth(id: u64, ons: &Arc<AtomicU32>) -> InsertDesc {
    let ons = Arc::clone(ons);
    let mut insert = InsertDesc::new(
        InsertId(id),
        Arc::new(move || {
            Box::new(ChannelSynth {
                held: [false; 16],
                ons: Arc::clone(&ons),
            })
        }),
        BusLayout::stereo_instrument(),
    );
    insert.midi_channel = 0;
    insert
}

/// An instrument track with one note of key 60 (start, length in beats) on MIDI channel 1.
fn keys(id: u64, insert: InsertDesc, note: (f64, f64)) -> TrackDesc {
    let mut t = TrackDesc::new(TrackId(id), TrackKind::Instrument, format!("I{id}"));
    t.inserts.push(insert);
    t.midi_clips.push(MidiClipDesc {
        id,
        start_beats: 0.0,
        length_beats: 8.0,
        notes: vec![MidiNoteDesc {
            start_beats: note.0,
            length_beats: note.1,
            key: 60,
            velocity: 100,
            ..MidiNoteDesc::default()
        }],
        ..MidiClipDesc::default()
    });
    t
}

struct Probes {
    target: Arc<AtomicU32>,
    sender: Arc<AtomicU32>,
}

/// Track 1 plays its note at beat 0.5..1.5; track 2 plays beat 1..2 and sends it to track 1
/// on channel 3.
fn session(route: bool) -> (SessionDesc, Probes) {
    let probes = Probes {
        target: Arc::new(AtomicU32::new(0)),
        sender: Arc::new(AtomicU32::new(0)),
    };
    let mut desc = SessionDesc::with_master();
    desc.tracks
        .push(keys(1, synth(101, &probes.target), (0.5, 1.0)));
    let mut sender = keys(2, synth(102, &probes.sender), (1.0, 1.0));
    if route {
        sender.midi_target = Some(MidiTargetDesc {
            track: TrackId(1),
            channel: 3,
        });
    }
    desc.tracks.push(sender);
    desc.routes.push(RouteDesc::audio(TrackId(1), TrackId(0)));
    desc.routes.push(RouteDesc::audio(TrackId(2), TrackId(0)));
    (desc, probes)
}

fn render(desc: &SessionDesc, block: u32) -> Vec<f32> {
    let plan = SessionCompiler::new()
        .compile(
            desc,
            &tempo(),
            &PlanConfig {
                sample_rate: SR,
                max_block_frames: block,
                mode: ProcessMode::Offline,
            },
        )
        .unwrap();
    let mut out = Vec::new();
    render_offline::<()>(
        plan,
        &RenderOptions {
            end: 3 * SPB as i64,
            block_frames: block,
            ..RenderOptions::default()
        },
        &RenderProgress::new(),
        |view| {
            out.extend_from_slice(view.channel(0));
            Ok(())
        },
    )
    .unwrap();
    out
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-5
}

#[test]
fn a_tracks_midi_plays_another_tracks_instrument_on_its_channel_sample_accurately() {
    for block in [256u32, 333, 1024] {
        let (desc, probes) = session(true);
        let out = render(&desc, block);
        // Its own note on channel 1 (0.1) from beat 0.5; the sent note on channel 3 (0.3) from
        // beat 1 exactly; its own note ends at 1.5, the sent one at 2.
        let half = SPB / 2;
        assert!(close(out[half - 1], 0.0), "block {block}");
        assert!(close(out[half], 0.1), "block {block}: {}", out[half]);
        assert!(close(out[SPB - 1], 0.1), "block {block}: {}", out[SPB - 1]);
        assert!(close(out[SPB], 0.4), "block {block}: {}", out[SPB]);
        assert!(close(out[SPB + half], 0.3), "block {block}");
        assert!(close(out[2 * SPB - 1], 0.3), "block {block}");
        assert!(close(out[2 * SPB], 0.0), "block {block}");
        assert_eq!(probes.target.load(Ordering::Relaxed), 2, "block {block}");
        // The sender's own instrument hears nothing.
        assert_eq!(probes.sender.load(Ordering::Relaxed), 0, "block {block}");
    }
    // Without the route each track plays its own note on channel 1.
    let (plain, probes) = session(false);
    let out = render(&plain, 256);
    assert!(close(out[SPB], 0.2));
    assert_eq!(probes.sender.load(Ordering::Relaxed), 1);
}

#[test]
fn a_route_that_would_close_a_cycle_or_has_no_target_is_left_out() {
    // Track 1 also feeds track 2's sidechain: a MIDI route 2 -> 1 would close a cycle.
    let (mut desc, probes) = session(true);
    desc.routes.push(RouteDesc {
        kind: RouteKind::Sidechain,
        ..RouteDesc::audio(TrackId(1), TrackId(2))
    });
    let out = render(&desc, 256);
    assert_eq!(probes.target.load(Ordering::Relaxed), 1);
    assert_eq!(probes.sender.load(Ordering::Relaxed), 1);
    assert!(
        close(out[SPB], 0.2),
        "both play their own notes: {}",
        out[SPB]
    );

    // A target that is not in the session.
    let (mut desc, probes) = session(true);
    desc.tracks[2].midi_target = Some(MidiTargetDesc {
        track: TrackId(9),
        channel: 3,
    });
    render(&desc, 256);
    assert_eq!(probes.sender.load(Ordering::Relaxed), 1);
}

/// Plays `desc` live in blocks of `block` frames from 0, `blocks` blocks.
fn play(engine: &mut Engine, block: u32, blocks: usize) -> Vec<f32> {
    let mut out = Vec::new();
    let mut buffer = AudioBuffer::new(2, block as usize);
    for _ in 0..blocks {
        engine.run_device_block(
            block,
            AudioView::empty(),
            buffer.view_mut(),
            StreamTime::default(),
        );
        out.extend_from_slice(buffer.channel(0));
    }
    out
}

fn live() -> (Engine, crate::engine::EngineHandle, SessionCompiler) {
    let (engine, handle) = Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    (engine, handle, SessionCompiler::new())
}

#[test]
fn playback_plays_the_route_exactly_like_the_offline_render() {
    let (desc, _) = session(true);
    let offline = render(&desc, 256);
    let (mut engine, mut handle, mut compiler) = live();
    let plan = compiler
        .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut played = play(&mut engine, 256, offline.len().div_ceil(256));
    played.truncate(offline.len());
    assert_eq!(played.len(), offline.len());
    let first = played
        .iter()
        .zip(&offline)
        .position(|(a, b)| a.to_bits() != b.to_bits());
    assert!(first.is_none(), "live differs from offline at {first:?}");
}

#[test]
fn removing_the_sender_or_the_route_releases_the_notes_it_held_on_the_target() {
    for removal in ["sender", "route", "target"] {
        let (desc, probes) = session(true);
        let (mut engine, mut handle, mut compiler) = live();
        let plan = compiler
            .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
            .unwrap();
        handle.send_session(&mut compiler, plan).unwrap();
        handle.transport(TransportCommand::Play).unwrap();
        // Into beat 1.6: track 1's own note is over, the sent one sounds on channel 3.
        let played = play(&mut engine, 256, (SPB * 16 / 10) / 256);
        assert!(
            close(*played.last().unwrap(), 0.3),
            "{removal}: {}",
            played.last().unwrap()
        );
        let mut next = desc.clone();
        match removal {
            "sender" => {
                next.tracks.retain(|t| t.id != TrackId(2));
                next.routes.retain(|r| r.source != TrackId(2));
            }
            "route" => next.tracks[2].midi_target = None,
            _ => {
                next.tracks.retain(|t| t.id != TrackId(1));
                next.routes.retain(|r| r.source != TrackId(1));
            }
        }
        let plan = compiler
            .compile(&next, &tempo(), &PlanConfig::for_engine(engine.config()))
            .unwrap();
        handle.send_session(&mut compiler, plan).unwrap();
        let after = play(&mut engine, 256, 4);
        let tail = &after[after.len() - 256..];
        match removal {
            // The target let go of the sent note.
            "sender" => assert!(tail.iter().all(|s| close(*s, 0.0)), "{removal}: {tail:?}"),
            // The route is gone: the target let go, the sender's own instrument plays its notes
            // from now on (the note already sounding was sent away, so it is not heard).
            "route" => assert!(tail.iter().all(|s| close(*s, 0.0)), "{removal}: {tail:?}"),
            // The target track is gone: nothing dangles, the sender plays on (silent until
            // its next note).
            _ => assert!(tail.iter().all(|s| s.is_finite()), "{removal}"),
        }
        assert!(probes.target.load(Ordering::Relaxed) >= 1, "{removal}");
    }
}

/// A multi-timbral instrument: a note on MIDI channel 1 sounds on its main output, a note on
/// channel `k + 1` (k = 1..=3) puts 1.0 on its auxiliary output `k` ("Part 2".."Part 4").
struct MultiTimbral {
    held: [bool; 4],
}

impl Processor for MultiTimbral {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let frames = ctx.frames as usize;
        let mut start = 0usize;
        let mut events = ctx.events_in.iter().peekable();
        loop {
            let end = events
                .peek()
                .map_or(frames, |e| (e.frame as usize).min(frames));
            let level = |held: bool| if held { 1.0 } else { 0.0 };
            for ch in 0..ctx.main.num_channels() {
                ctx.main.channel_mut(ch)[start..end].fill(level(self.held[0]));
            }
            for (part, out) in ctx.aux_outputs.iter_mut().enumerate().take(3) {
                for ch in 0..out.num_channels() {
                    out.channel_mut(ch)[start..end].fill(level(self.held[part + 1]));
                }
            }
            start = end;
            let mut any = false;
            while let Some(e) = events.next_if(|e| e.frame as usize <= start) {
                any = true;
                match e.body {
                    EventBody::NoteOn { channel, .. } if channel < 4 => {
                        self.held[usize::from(channel)] = true;
                    }
                    EventBody::NoteOff { channel, .. } if channel < 4 => {
                        self.held[usize::from(channel)] = false;
                    }
                    _ => {}
                }
            }
            if start >= frames && !any {
                break;
            }
        }
        ProcessStatus::Continue
    }

    fn reset(&mut self) {
        self.held = [false; 4];
    }
}

/// Several MIDI tracks play ONE multi-timbral instrument, each on its own MIDI
/// channel (`TrackDesc::midi_target`), and each part comes out on its own mixer channel (an
/// auxiliary-output tap, `TrackDesc::aux_output_tap`). Senders on channels 2, 3 and 4 play at
/// beats 0..1, 0.5..2 and 1.5..2.5; the tap channels of parts 2, 3 and 4 have the faders 0.2,
/// 0.3 and 0.4, so the master tells which part sounded on which channel. The instrument's own
/// main output (channel 1) is routed to the master too and stays silent: no part leaks there.
#[test]
fn several_tracks_play_one_multi_timbral_instrument_each_part_on_its_own_channel() {
    use hyperion_core::{BusInfo, ChannelLayout};

    let mut desc = SessionDesc::with_master();
    let mut instrument = TrackDesc::new(TrackId(1), TrackKind::Instrument, "Multi");
    let mut insert = InsertDesc::new(
        InsertId(100),
        Arc::new(|| Box::new(MultiTimbral { held: [false; 4] })),
        BusLayout {
            inputs: Vec::new(),
            outputs: vec![
                BusInfo::main("Part 1", ChannelLayout::Stereo),
                BusInfo::aux("Part 2", ChannelLayout::Stereo),
                BusInfo::aux("Part 3", ChannelLayout::Stereo),
                BusInfo::aux("Part 4", ChannelLayout::Stereo),
            ],
        },
    );
    insert.midi_channel = 0;
    instrument.inserts.push(insert);
    desc.tracks.push(instrument);
    desc.routes.push(RouteDesc::audio(TrackId(1), TrackId(0)));
    let ons = Arc::new(AtomicU32::new(0));
    for (k, (note, fader)) in [((0.0, 1.0), 0.2f32), ((0.5, 1.5), 0.3), ((1.5, 1.0), 0.4)]
        .into_iter()
        .enumerate()
    {
        let k = k as u64;
        let mut sender = keys(2 + k, synth(200 + k, &ons), note);
        sender.midi_target = Some(MidiTargetDesc {
            track: TrackId(1),
            channel: 2 + k as u8,
        });
        desc.tracks.push(sender);
        desc.routes
            .push(RouteDesc::audio(TrackId(2 + k), TrackId(0)));
        let mut part = TrackDesc::new(TrackId(10 + k), TrackKind::Bus, format!("Part {}", k + 2));
        part.aux_output_tap = Some(crate::session::AuxOutputTap {
            source: TrackId(1),
            bus: 1 + k as u16,
        });
        part.volume = fader;
        desc.tracks.push(part);
        desc.routes
            .push(RouteDesc::audio(TrackId(10 + k), TrackId(0)));
    }

    let quarter = SPB / 4;
    let expected = [
        (quarter, 0.2),      // part 2
        (3 * quarter, 0.5),  // parts 2 + 3
        (5 * quarter, 0.3),  // part 3
        (7 * quarter, 0.7),  // parts 3 + 4
        (9 * quarter, 0.4),  // part 4
        (11 * quarter, 0.0), // all let go
    ];
    for block in [256u32, 333, 1024] {
        let out = render(&desc, block);
        for (frame, level) in expected {
            assert!(
                close(out[frame], level),
                "block {block}, frame {frame}: {} instead of {level}",
                out[frame]
            );
        }
        // Each part starts on its note's exact sample.
        assert!(
            close(out[SPB / 2 - 1], 0.2) && close(out[SPB / 2], 0.5),
            "block {block}"
        );
    }
    // The senders' own instruments hear nothing.
    assert_eq!(ons.load(Ordering::Relaxed), 0);

    // Playback gives the same samples as the offline render.
    let offline = render(&desc, 256);
    let (mut engine, mut handle, mut compiler) = live();
    let plan = compiler
        .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut played = play(&mut engine, 256, offline.len().div_ceil(256));
    played.truncate(offline.len());
    let first = played
        .iter()
        .zip(&offline)
        .position(|(a, b)| a.to_bits() != b.to_bits());
    assert!(first.is_none(), "live differs from offline at {first:?}");
}

/// A MIDI effect of a plug-in: every note it hears leaves it on channel 5, `latency` frames
/// later (it reports that latency). It makes no sound.
struct ToChannelFive {
    latency: u32,
    waiting: Vec<(u32, EventBody)>,
}

impl Processor for ToChannelFive {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        self.waiting.reserve(64);
        Ok(())
    }

    fn latency_frames(&self) -> u32 {
        self.latency
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for event in ctx.events_in {
            let mut body = event.body;
            if let EventBody::NoteOn { channel, .. } | EventBody::NoteOff { channel, .. } =
                &mut body
            {
                *channel = 4;
                self.waiting.push((event.frame + self.latency, body));
            }
        }
        let frames = ctx.frames;
        for (at, body) in &mut self.waiting {
            if *at < frames {
                let _ = ctx.events_out.push(Event::new(*at, *body));
                *at = u32::MAX;
            } else {
                *at -= frames;
            }
        }
        self.waiting.retain(|(at, _)| *at < u32::MAX / 2);
        ProcessStatus::Continue
    }

    fn reset(&mut self) {
        self.waiting.clear();
    }
}

fn to_channel_five(id: u64, latency: u32) -> InsertDesc {
    let mut insert = InsertDesc::new(
        InsertId(id),
        Arc::new(move || {
            Box::new(ToChannelFive {
                latency,
                waiting: Vec::new(),
            })
        }),
        BusLayout::stereo_effect(),
    );
    insert.midi_out = true;
    insert
}

/// Track 1 plays its note at beat 0.5..1.5; the plug-in 201 of track 2 hears the note of
/// beat 1..2 and plays track 1 with it (channel 5: 0.5), and the synth 102 behind it.
fn port_session() -> (SessionDesc, Probes) {
    let (mut desc, probes) = session(false);
    let sender = &mut desc.tracks[2];
    sender.inserts.insert(0, to_channel_five(201, 0));
    sender.midi_port = Some(MidiPortDesc {
        insert: InsertId(201),
        track: TrackId(1),
    });
    // Only the target is heard.
    desc.routes.retain(|r| r.source != TrackId(2));
    (desc, probes)
}

#[test]
fn a_plug_ins_midi_output_plays_another_track_on_its_own_channel_sample_accurately() {
    for block in [256u32, 333, 1024] {
        let (desc, probes) = port_session();
        let out = render(&desc, block);
        let half = SPB / 2;
        assert!(close(out[half - 1], 0.0), "block {block}");
        assert!(close(out[half], 0.1), "block {block}: {}", out[half]);
        assert!(close(out[SPB - 1], 0.1), "block {block}: {}", out[SPB - 1]);
        assert!(close(out[SPB], 0.6), "block {block}: {}", out[SPB]);
        assert!(close(out[SPB + half], 0.5), "block {block}");
        assert!(close(out[2 * SPB - 1], 0.5), "block {block}");
        assert!(close(out[2 * SPB], 0.0), "block {block}");
        assert_eq!(probes.target.load(Ordering::Relaxed), 2, "block {block}");
        // Unlike a track that sends its MIDI away, the slots behind the plug-in hear it too.
        assert_eq!(probes.sender.load(Ordering::Relaxed), 1, "block {block}");
    }
}

#[test]
fn an_audio_tracks_plug_in_plays_an_instrument_track_and_playback_equals_the_render() {
    // An audio track has no notes of its own: its plug-in (audio to MIDI) makes them.
    struct EveryBeat {
        at: usize,
    }
    impl Processor for EveryBeat {
        fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
            Ok(())
        }
        fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
            for frame in 0..ctx.frames {
                let body = match self.at % SPB {
                    1000 => EventBody::NoteOn {
                        channel: 1,
                        key: 40,
                        velocity: 0.5,
                        note_id: 7,
                        tuning: 0.0,
                    },
                    3000 => EventBody::NoteOff {
                        channel: 1,
                        key: 40,
                        velocity: 0.0,
                        note_id: 7,
                    },
                    _ => {
                        self.at += 1;
                        continue;
                    }
                };
                let _ = ctx.events_out.push(Event::new(frame, body));
                self.at += 1;
            }
            ProcessStatus::Continue
        }
        fn reset(&mut self) {
            self.at = 0;
        }
    }
    let (mut desc, probes) = session(false);
    desc.tracks.truncate(2);
    desc.tracks[1].midi_clips.clear();
    let mut audio = TrackDesc::new(TrackId(2), TrackKind::Audio, "Drums");
    let mut finder = InsertDesc::new(
        InsertId(301),
        Arc::new(|| Box::new(EveryBeat { at: 0 })),
        BusLayout::stereo_effect(),
    );
    finder.midi_out = true;
    audio.inserts.push(finder);
    audio.midi_port = Some(MidiPortDesc {
        insert: InsertId(301),
        track: TrackId(1),
    });
    desc.tracks.push(audio);
    desc.routes.retain(|r| r.source != TrackId(2));
    let offline = render(&desc, 256);
    assert_eq!(probes.target.load(Ordering::Relaxed), 3);
    for beat in 0..3 {
        let on = beat * SPB + 1000;
        assert!(close(offline[on - 1], 0.0) && close(offline[on], 0.2));
        assert!(close(offline[on + 1999], 0.2) && close(offline[on + 2000], 0.0));
    }

    let (mut engine, mut handle, mut compiler) = live();
    let plan = compiler
        .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut played = play(&mut engine, 256, offline.len().div_ceil(256));
    played.truncate(offline.len());
    let first = played
        .iter()
        .zip(&offline)
        .position(|(a, b)| a.to_bits() != b.to_bits());
    assert!(first.is_none(), "live differs from offline at {first:?}");
}

/// The sent note and the target's own one start and end together, whatever latency the sender's
/// chain has in front of the plug-in, in it or behind it.
#[test]
fn sent_midi_lands_in_time_through_a_sender_with_latency() {
    // (latency in front, the plug-in's own, behind)
    for (front, own, behind) in [(0, 0, 0), (0, 0, 700), (0, 300, 0), (90, 300, 700)] {
        for whole_track in [false, true] {
            for block in [256u32, 1024] {
                let (mut desc, _) = port_session();
                desc.tracks[1].midi_clips[0].notes[0].start_beats = 1.0;
                let sender = &mut desc.tracks[2];
                sender.inserts = vec![
                    to_channel_five(200, front),
                    to_channel_five(201, own),
                    to_channel_five(202, behind),
                ];
                if whole_track {
                    // The whole track's MIDI (F1) leaves in front of all its inserts.
                    sender.midi_port = None;
                    sender.midi_target = Some(MidiTargetDesc {
                        track: TrackId(1),
                        channel: 5,
                    });
                }
                let name = format!("{front}/{own}/{behind}, {whole_track}, block {block}");
                let out = render(&desc, block);
                let on = out.iter().position(|s| *s != 0.0).expect("a note sounds");
                assert!(close(out[on], 0.6), "{name}: {}", out[on]);
                let off = on + SPB;
                assert!(
                    out[on..off].iter().all(|s| close(*s, 0.6)),
                    "{name}: both notes sound for a whole beat"
                );
                assert!(close(out[off], 0.0), "{name}: {}", out[off]);
            }
        }
    }
}

#[test]
fn a_midi_output_that_goes_away_releases_the_notes_it_held_on_the_target() {
    for change in [
        "port",
        "bypass",
        "reload",
        "sender",
        "suspend",
        "stop",
        "new target",
    ] {
        let (mut desc, probes) = port_session();
        // A second instrument track, silent until it gets the port.
        let other = Arc::new(AtomicU32::new(0));
        desc.tracks.push(keys(3, synth(103, &other), (7.0, 0.5)));
        desc.routes.push(RouteDesc::audio(TrackId(3), TrackId(0)));
        let (mut engine, mut handle, mut compiler) = live();
        let config = PlanConfig::for_engine(engine.config());
        let plan = compiler.compile(&desc, &tempo(), &config).unwrap();
        handle.send_session(&mut compiler, plan).unwrap();
        handle.transport(TransportCommand::Play).unwrap();
        let played = play(&mut engine, 256, (SPB * 16 / 10) / 256);
        assert!(close(*played.last().unwrap(), 0.5), "{change}");
        assert_eq!(probes.target.load(Ordering::Relaxed), 2, "{change}");

        let mut next = desc.clone();
        match change {
            "port" => next.tracks[2].midi_port = None,
            "bypass" => next.tracks[2].inserts[0].bypass = true,
            "reload" => {
                next.tracks[2].inserts[0] = to_channel_five(251, 0);
                next.tracks[2].midi_port = Some(MidiPortDesc {
                    insert: InsertId(251),
                    track: TrackId(1),
                });
            }
            "sender" => {
                next.tracks.remove(2);
            }
            "new target" => {
                next.tracks[2].midi_port = Some(MidiPortDesc {
                    insert: InsertId(201),
                    track: TrackId(3),
                });
            }
            _ => {}
        }
        match change {
            "suspend" => handle
                .send(crate::protocol::Command::SetTrack {
                    track: TrackId(2),
                    change: TrackChange::InsertSuspend {
                        insert: InsertId(201),
                        suspended: true,
                    },
                })
                .unwrap(),
            "stop" => handle.transport(TransportCommand::Stop).unwrap(),
            _ => {
                let plan = compiler.compile(&next, &tempo(), &config).unwrap();
                handle.send_session(&mut compiler, plan).unwrap();
            }
        }
        let after = play(&mut engine, 256, 6);
        let tail = &after[after.len() - 256..];
        assert!(tail.iter().all(|s| close(*s, 0.0)), "{change}: {}", tail[0]);
    }
}

#[test]
fn a_midi_output_with_a_target_it_cannot_play_is_left_out() {
    let expect = |desc: &SessionDesc, probes: &Probes, why: &str| {
        let out = render(desc, 256);
        assert!(close(out[SPB + SPB / 4], 0.1), "{why}");
        assert_eq!(probes.target.load(Ordering::Relaxed), 1, "{why}");
    };
    let port = |insert: u64, track: u64| {
        Some(MidiPortDesc {
            insert: InsertId(insert),
            track: TrackId(track),
        })
    };
    for (insert, track, why) in [
        (201, 2, "itself"),
        (201, 9, "no such track"),
        (201, 0, "the master"),
        (999, 1, "no such insert"),
    ] {
        let (mut desc, probes) = port_session();
        desc.tracks[2].midi_port = port(insert, track);
        expect(&desc, &probes, why);
    }
    let (mut desc, probes) = port_session();
    desc.tracks[2].inserts[0].bypass = true;
    expect(&desc, &probes, "a bypassed plug-in");
    // The target feeds the sender's sidechain: a circle.
    let (mut desc, probes) = port_session();
    desc.routes.push(RouteDesc {
        kind: RouteKind::Sidechain,
        ..RouteDesc::audio(TrackId(1), TrackId(2))
    });
    expect(&desc, &probes, "a circle over a sidechain");
    // The sender's whole MIDI goes elsewhere: its plug-ins hear nothing and send nothing.
    let (mut desc, probes) = port_session();
    let third = Arc::new(AtomicU32::new(0));
    desc.tracks.push(keys(3, synth(103, &third), (7.0, 0.5)));
    desc.tracks[2].midi_target = Some(MidiTargetDesc {
        track: TrackId(3),
        channel: 1,
    });
    expect(&desc, &probes, "a track that sends its MIDI away");
    assert_eq!(third.load(Ordering::Relaxed), 1);
}
