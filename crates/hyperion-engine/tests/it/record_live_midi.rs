//! Live MIDI recorded through the engine: an event sent with `LiveMidiSender` lands in the
//! MIDI take at the timeline position the performer heard it at (the engine plays a live event
//! one device period after its time stamp, at the same frame of the block), moved earlier by
//! the MIDI and output latency.
#![allow(
    clippy::expect_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "test helpers; small positions"
)]

use std::time::{Duration, Instant};

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView, EventBody, TimeSignature};
use hyperion_engine::record::{
    LatencyModel, MidiInputFilter, MidiTakeOptions, RecordEvent, RecorderConfig, recorder,
};
use hyperion_engine::session::TrackId;
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, LiveMidiEvent, TempoMap};

const SR: f64 = 48_000.0;
const BLOCK: u32 = 256;
const TRACK: TrackId = TrackId(11);
/// Host time of device frame 0 (0 means "no time stamp").
const BASE_NS: u64 = 1_000_000_000;

/// Host time of a device position (in frames, may be fractional).
fn host_ns(device: f64) -> u64 {
    BASE_NS + (device / SR * 1e9).round() as u64
}

fn note(on: bool, key: u8) -> EventBody {
    if on {
        EventBody::NoteOn {
            channel: 0,
            key,
            velocity: 100.0 / 127.0,
            note_id: -1,
            tuning: 0.0,
        }
    } else {
        EventBody::NoteOff {
            channel: 0,
            key,
            velocity: 0.0,
            note_id: -1,
        }
    }
}

#[test]
fn a_live_note_is_recorded_where_it_was_heard() {
    let latency = LatencyModel {
        input: 0,
        output: 300,
        midi_input: 50,
        user_offset: 0,
    };
    let compensation = latency.midi_compensation();
    let (rt, mut recorder_handle) = recorder(RecorderConfig::new(SR)).expect("recorder");
    recorder_handle.set_latency(latency).expect("latency");
    recorder_handle.set_midi_options(MidiTakeOptions::EXACT);
    recorder_handle
        .arm_midi(TRACK, MidiInputFilter::ALL)
        .expect("arm");
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    assert!(engine.set_recorder(Some(rt)).is_none());
    let mut sender = handle.take_live_midi_sender().expect("sender");

    // Key presses by the device frame they happen in (half a frame in, so that the rounding
    // of the nanosecond stamp cannot move them to a neighbouring frame).
    let presses: [(i64, bool, u8); 4] = [
        (10_000, true, 60),
        (14_000, false, 60),
        (20_000, true, 64),
        (20_900, false, 64),
    ];
    let mut next = 0usize;
    let mut device = 0i64;
    let mut output = AudioBuffer::new(2, BLOCK as usize);
    let mut run = |engine: &mut Engine, blocks: u32| {
        for _ in 0..blocks {
            // What was played during the periods before this block reaches the engine now.
            while next < presses.len() && presses[next].0 < device {
                let (at, on, key) = presses[next];
                assert!(sender.send(LiveMidiEvent {
                    track: TRACK,
                    body: note(on, key),
                    host_time_ns: host_ns(at as f64 + 0.5),
                    port: 0,
                }));
                // An editor's audition next to it plays but is never recorded.
                if key == 64 {
                    assert!(sender.send_checked(
                        LiveMidiEvent {
                            track: TRACK,
                            body: note(on, 72),
                            host_time_ns: host_ns(at as f64 + 0.5),
                            port: 0,
                        },
                        0
                    ));
                }
                next += 1;
            }
            engine.run_device_block(
                BLOCK,
                AudioView::empty(),
                output.view_mut(),
                StreamTime {
                    sample_position: device as u64,
                    host_time_ns: host_ns(device as f64),
                    ..StreamTime::default()
                },
            );
            device += i64::from(BLOCK);
        }
    };

    // Two stopped blocks, then record from timeline 0 for 100 blocks, stop.
    run(&mut engine, 2);
    let play_device_start = 2 * i64::from(BLOCK);
    handle
        .transport(TransportCommand::SetRecord(true))
        .expect("record");
    handle.transport(TransportCommand::Play).expect("play");
    run(&mut engine, 100);
    handle.transport(TransportCommand::Stop).expect("stop");
    // The post-roll: the take closes once the MIDI cursor (the compensation and the guard
    // behind the device) has passed the stop.
    let post_roll = compensation + i64::from(RecorderConfig::new(SR).midi_guard_frames);
    run(&mut engine, (post_roll / i64::from(BLOCK)) as u32 + 4);

    let tempo = TempoMap::constant(SR, 120.0, TimeSignature::COMMON);
    let started = Instant::now();
    let mut takes = Vec::new();
    while takes.is_empty() {
        assert!(started.elapsed() < Duration::from_secs(20), "no take");
        takes.extend(
            recorder_handle
                .poll_finished_takes(&tempo)
                .into_iter()
                .filter_map(|e| match e {
                    RecordEvent::Midi(take) => Some(take),
                    _ => None,
                }),
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let take = takes.first().expect("take");
    assert_eq!(take.track, TRACK);
    assert_eq!(take.timeline_start, 0);
    assert!(!take.damaged);
    assert_eq!(take.clip.notes.len(), 2, "{:?}", take.clip.notes);
    assert!(
        take.clip.notes.iter().all(|n| n.key != 72),
        "the audition is not in the take"
    );

    // A press at device frame `d` is played (and heard) one period later, at `d + BLOCK`;
    // the take holds it `compensation` frames earlier, on the timeline that started with
    // the play block.
    let heard = |d: i64| d + i64::from(BLOCK) - play_device_start - compensation;
    for (index, (on, off, key)) in [(10_000, 14_000, 60u8), (20_000, 20_900, 64)]
        .into_iter()
        .enumerate()
    {
        let n = &take.clip.notes[index];
        let start = tempo.samples_to_beats(heard(on)) - tempo.samples_to_beats(take.timeline_start);
        let length = tempo.samples_to_beats(heard(off)) - tempo.samples_to_beats(heard(on));
        assert_eq!(n.key, key);
        assert!(
            (n.start_beats - start).abs() < 1e-9,
            "note {index}: start {} != {start}",
            n.start_beats
        );
        assert!(
            (n.length_beats - length).abs() < 1e-9,
            "note {index}: length {} != {length}",
            n.length_beats
        );
    }
    let _ = recorder_handle.shutdown(&tempo);
}

/// Two MIDI-armed tracks, each playing its own live target: every take keeps only the events
/// routed to its own track (before, both takes got every note of every port,
/// so a second armed track also got a clip of the chosen target's playing).
#[test]
fn of_two_armed_tracks_each_take_keeps_only_its_own_events() {
    const OTHER: TrackId = TrackId(12);
    let (rt, mut recorder_handle) = recorder(RecorderConfig::new(SR)).expect("recorder");
    recorder_handle
        .set_latency(LatencyModel::default())
        .expect("latency");
    recorder_handle.set_midi_options(MidiTakeOptions::EXACT);
    for track in [TRACK, OTHER] {
        recorder_handle
            .arm_midi(track, MidiInputFilter::ALL)
            .expect("arm");
    }
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    assert!(engine.set_recorder(Some(rt)).is_none());
    let mut sender = handle.take_live_midi_sender().expect("sender");

    // (device frame, target, on, key): key 60 is played on TRACK only, key 67 on OTHER only,
    // both from the same port.
    let presses: [(i64, TrackId, bool, u8); 6] = [
        (4_000, TRACK, true, 60),
        (6_000, TRACK, false, 60),
        (8_000, OTHER, true, 67),
        (9_000, OTHER, false, 67),
        (12_000, TRACK, true, 60),
        (13_000, TRACK, false, 60),
    ];
    let mut next = 0usize;
    let mut device = 0i64;
    let mut output = AudioBuffer::new(2, BLOCK as usize);
    let mut run = |engine: &mut Engine, blocks: u32| {
        for _ in 0..blocks {
            while next < presses.len() && presses[next].0 < device {
                let (at, track, on, key) = presses[next];
                assert!(sender.send(LiveMidiEvent {
                    track,
                    body: note(on, key),
                    host_time_ns: host_ns(at as f64 + 0.5),
                    port: 0,
                }));
                next += 1;
            }
            engine.run_device_block(
                BLOCK,
                AudioView::empty(),
                output.view_mut(),
                StreamTime {
                    sample_position: device as u64,
                    host_time_ns: host_ns(device as f64),
                    ..StreamTime::default()
                },
            );
            device += i64::from(BLOCK);
        }
    };
    run(&mut engine, 2);
    handle
        .transport(TransportCommand::SetRecord(true))
        .expect("record");
    handle.transport(TransportCommand::Play).expect("play");
    run(&mut engine, 80);
    handle.transport(TransportCommand::Stop).expect("stop");
    let post_roll = i64::from(RecorderConfig::new(SR).midi_guard_frames);
    run(&mut engine, (post_roll / i64::from(BLOCK)) as u32 + 4);

    let tempo = TempoMap::constant(SR, 120.0, TimeSignature::COMMON);
    let started = Instant::now();
    let mut takes = Vec::new();
    while takes.len() < 2 {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "takes: {takes:?}"
        );
        takes.extend(
            recorder_handle
                .poll_finished_takes(&tempo)
                .into_iter()
                .filter_map(|e| match e {
                    RecordEvent::Midi(take) => Some(take),
                    _ => None,
                }),
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let keys_of = |track: TrackId| -> Vec<u8> {
        takes
            .iter()
            .filter(|t| t.track == track)
            .flat_map(|t| t.clip.notes.iter().map(|n| n.key))
            .collect()
    };
    assert_eq!(keys_of(TRACK), vec![60, 60], "{takes:?}");
    assert_eq!(keys_of(OTHER), vec![67], "{takes:?}");
    let _ = recorder_handle.shutdown(&tempo);
}
