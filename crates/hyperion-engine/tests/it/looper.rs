//! The live loopers through the engine: a loop of the device input on an audio track, a loop
//! of live MIDI on an instrument track, their requests and what the handle reads back.
#![allow(
    clippy::unwrap_used,
    clippy::float_cmp,
    clippy::cast_precision_loss,
    reason = "tests"
)]

use crate::support;

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, BusLayout, EventBody};
use hyperion_engine::looper::LooperError;
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::session::{
    InsertDesc, InsertId, InsertSource, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{
    Engine, EngineConfig, EngineHandle, LiveMidiEvent, LooperRequest, LooperSetup, LooperState,
    SessionCompiler,
};

const BLOCK: usize = 256;
/// One beat at 120 bpm and 48 kHz.
const BEAT: usize = 24_000;
const TRACK: TrackId = TrackId(10);

/// An engine whose session is one track (an instrument track gets the gate synth) into the
/// master.
fn engine(instrument: bool) -> (Engine, EngineHandle) {
    let (engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let mut desc = SessionDesc::with_master();
    let mut track = if instrument {
        TrackDesc::new(TRACK, TrackKind::Instrument, "Loop")
    } else {
        TrackDesc::new(TRACK, TrackKind::Audio, "Loop")
    };
    if instrument {
        track.inserts.push(InsertDesc {
            id: InsertId(1),
            source: InsertSource::Factory(Arc::new(|| Box::new(support::GateSynth::default()))),
            layout: BusLayout::stereo_instrument(),
            bypass: false,
            param_lanes: Vec::new(),
            mix: 1.0,
            midi_channel: 0,
            midi_out: false,
            idle: hyperion_engine::session::IdleSkip::NEVER,
        });
    }
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &desc,
            &support::tempo(),
            &PlanConfig::for_engine(engine.config()),
        )
        .unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    (engine, handle)
}

/// The device input at absolute frame `frame`: never zero, different on the two sides.
fn input_at(frame: usize) -> (f32, f32) {
    let x = (frame % 977) as f32 / 977.0 * 0.5 + 0.1;
    (x, -x * 0.5)
}

/// The engine with the frames it has processed and its left output.
struct Rig {
    engine: Engine,
    handle: EngineHandle,
    frame: usize,
    left: Vec<f32>,
}

impl Rig {
    fn new(instrument: bool) -> Self {
        let (engine, handle) = engine(instrument);
        Self {
            engine,
            handle,
            frame: 0,
            left: Vec::new(),
        }
    }

    /// Processes blocks up to absolute frame `end`.
    fn run_to(&mut self, end: usize) {
        let mut input = AudioBuffer::new(2, BLOCK);
        let mut out = AudioBuffer::new(2, BLOCK);
        while self.frame < end {
            let frames = BLOCK.min(end - self.frame);
            for i in 0..frames {
                let (l, r) = input_at(self.frame + i);
                input.channel_mut(0)[i] = l;
                input.channel_mut(1)[i] = r;
            }
            self.engine.run_device_block(
                u32::try_from(frames).unwrap(),
                input.view(),
                out.view_mut(),
                StreamTime::default(),
            );
            self.left.extend_from_slice(&out.channel(0)[..frames]);
            self.frame += frames;
        }
    }

    fn status(&self) -> hyperion_engine::looper::LooperStatus {
        self.handle.looper_view().of_track(TRACK).unwrap().1
    }
}

fn setup(midi: bool) -> LooperSetup {
    LooperSetup {
        track: TRACK,
        midi,
        bars: 1,
        beats_per_bar: 1,
        input: [0, 1],
        bpm: 120.0,
    }
}

#[test]
fn an_audio_loop_records_the_device_input_and_plays_it_into_its_track() {
    let mut rig = Rig::new(false);
    let index = rig.handle.looper_arm(&setup(false)).unwrap();
    assert_eq!(index, 0);
    assert_eq!(rig.status().state, LooperState::Waiting);
    assert!(rig.handle.looper_audio(TRACK).is_none());

    // Nothing happens while the transport stands.
    rig.run_to(4 * BLOCK);
    assert_eq!(rig.status().state, LooperState::Waiting);
    rig.handle.transport(TransportCommand::Play).unwrap();
    let start = rig.frame;
    rig.run_to(start + 3 * BEAT);
    let status = rig.status();
    assert_eq!(status.state, LooperState::Playing);
    assert_eq!((status.active_layers, status.loop_beats), (1, 1.0));
    assert_eq!((status.start_beat, status.record_bpm), (0.0, 120.0));

    // The first pass is silent (the track does not monitor); then the loop repeats the input
    // of the first beat, at the track's gain.
    assert!(rig.left[..start + BEAT].iter().all(|s| *s == 0.0));
    let gain = rig.left[start + BEAT + 100] / input_at(start + 100).0;
    assert!(gain > 0.1, "gain {gain}");
    for i in (0..BEAT).step_by(7) {
        let expected = gain * input_at(start + i).0;
        for pass in [1, 2] {
            let got = rig.left[start + pass * BEAT + i];
            assert!(
                (got - expected).abs() < 1e-5,
                "pass {pass} frame {i}: {got}"
            );
        }
    }

    // The loop, for the control thread.
    let audio = rig.handle.looper_audio(TRACK).unwrap();
    assert_eq!((audio.left.len(), audio.sample_rate), (BEAT, 48_000.0));
    assert_eq!((audio.loop_beats, audio.anchor_beat), (1.0, 0.0));
    for i in (0..BEAT).step_by(11) {
        assert_eq!((audio.left[i], audio.right[i]), input_at(start + i), "{i}");
    }
    assert!(rig.handle.looper_notes(TRACK).is_none());

    // An overdub of one pass, then undo and redo.
    let overdub_from = rig.frame;
    assert!(
        rig.handle
            .looper_request(TRACK, LooperRequest::Overdub)
            .unwrap()
    );
    rig.run_to(overdub_from + BEAT);
    assert_eq!(rig.status().state, LooperState::Overdubbing);
    assert!(rig.handle.looper_audio(TRACK).is_none());
    assert!(
        rig.handle
            .looper_request(TRACK, LooperRequest::EndOverdub)
            .unwrap()
    );
    rig.run_to(overdub_from + BEAT + 4 * BLOCK);
    let status = rig.status();
    assert_eq!(
        (status.state, status.active_layers),
        (LooperState::Playing, 2)
    );
    let both = rig.handle.looper_audio(TRACK).unwrap();
    for i in (0..BEAT).step_by(13) {
        let expected = input_at(start + i).0 + input_at(overdub_from + i).0;
        assert_eq!(both.left[i], expected, "{i}");
    }

    assert!(
        rig.handle
            .looper_request(TRACK, LooperRequest::Undo)
            .unwrap()
    );
    rig.run_to(rig.frame + 2 * BLOCK);
    let status = rig.status();
    assert_eq!((status.active_layers, status.redo_layers), (1, 1));
    assert_eq!(rig.handle.looper_audio(TRACK).unwrap().left, audio.left);
    assert!(
        rig.handle
            .looper_request(TRACK, LooperRequest::Redo)
            .unwrap()
    );
    rig.run_to(rig.frame + 2 * BLOCK);
    assert_eq!(rig.status().active_layers, 2);

    // A second and a third overdub: a spare layer is always there.
    for layers in [3, 4] {
        assert!(
            rig.handle
                .looper_request(TRACK, LooperRequest::Overdub)
                .unwrap()
        );
        rig.run_to(rig.frame + 8 * BLOCK);
        assert!(
            rig.handle
                .looper_request(TRACK, LooperRequest::EndOverdub)
                .unwrap()
        );
        rig.run_to(rig.frame + 2 * BEAT);
        assert_eq!(rig.status().active_layers, layers);
        assert!(rig.handle.looper_audio(TRACK).is_some());
    }

    assert!(
        rig.handle
            .looper_request(TRACK, LooperRequest::Clear)
            .unwrap()
    );
    assert!(rig.handle.looper_view().of_track(TRACK).is_none());
    assert!(
        !rig.handle
            .looper_request(TRACK, LooperRequest::Stop)
            .unwrap()
    );
    let cleared = rig.frame;
    rig.run_to(cleared + 4 * BLOCK);
    assert!(rig.left[cleared + BLOCK..].iter().all(|s| *s == 0.0));
}

#[test]
fn a_midi_loop_replays_the_live_notes_of_its_track() {
    let mut rig = Rig::new(true);
    let mut sender = rig.handle.take_live_midi_sender().unwrap();
    let mut send = |on: bool| {
        let body = if on {
            EventBody::NoteOn {
                channel: 0,
                key: 60,
                velocity: 0.8,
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
        };
        assert!(sender.send(LiveMidiEvent {
            track: TRACK,
            body,
            host_time_ns: 0,
            port: 0,
        }));
    };
    rig.handle.looper_arm(&setup(true)).unwrap();
    rig.handle.transport(TransportCommand::Play).unwrap();

    // A note from block 20 to block 50 of the first pass (it sounds live, too).
    let (on, off) = (20 * BLOCK, 50 * BLOCK);
    rig.run_to(on);
    send(true);
    rig.run_to(off);
    send(false);
    rig.run_to(2 * BEAT);
    assert_eq!(rig.status().state, LooperState::Playing);
    let sounding = |rig: &Rig, frame: usize| rig.left[frame].abs() > 0.01;
    assert!(sounding(&rig, on + 10) && !sounding(&rig, off + 300));
    // The second pass plays it again from the loop.
    assert!(!sounding(&rig, BEAT + on - 300));
    assert!(sounding(&rig, BEAT + on + 10) && sounding(&rig, BEAT + off - 10));
    assert!(!sounding(&rig, BEAT + off + 300));

    let notes = rig.handle.looper_notes(TRACK).unwrap();
    assert_eq!((notes.loop_beats, notes.anchor_beat), (1.0, 0.0));
    assert_eq!(notes.notes.len(), 1);
    let note = notes.notes[0];
    assert!(
        (note.start - on as f64 / BEAT as f64).abs() < 1e-9,
        "{note:?}"
    );
    assert!(
        (note.length - (off - on) as f64 / BEAT as f64).abs() < 1e-9,
        "{note:?}"
    );
    assert_eq!((note.key, note.velocity, note.channel), (60, 0.8, 0));
    assert!(rig.handle.looper_audio(TRACK).is_none());

    // The transport stops inside the note of the third pass: the note ends.
    rig.run_to(2 * BEAT + on + 10 * BLOCK);
    assert!(sounding(&rig, 2 * BEAT + on + 10));
    rig.handle.transport(TransportCommand::Stop).unwrap();
    let stopped = rig.frame;
    rig.run_to(stopped + 4 * BLOCK);
    assert!(!sounding(&rig, stopped + 2 * BLOCK));
}

#[test]
fn a_loop_that_is_too_long_or_one_looper_too_many_is_refused() {
    let (_engine, mut handle) = engine(false);
    let long = LooperSetup {
        bars: 32,
        beats_per_bar: 16,
        ..setup(false)
    };
    assert_eq!(handle.looper_arm(&long), Err(LooperError::TooLong));
    for track in 10..14 {
        let armed = handle.looper_arm(&LooperSetup {
            track: TrackId(track),
            ..setup(true)
        });
        assert_eq!(armed, Ok(usize::try_from(track - 10).unwrap()));
    }
    let fifth = LooperSetup {
        track: TrackId(20),
        ..setup(true)
    };
    assert_eq!(handle.looper_arm(&fifth), Err(LooperError::AllBusy));
    // Arming a track again uses its looper; a cleared looper is free.
    assert_eq!(handle.looper_arm(&setup(true)), Ok(0));
    assert!(
        handle
            .looper_request(TrackId(12), LooperRequest::Clear)
            .unwrap()
    );
    assert_eq!(handle.looper_arm(&fifth), Ok(2));
}
