//! The recorder's audio-thread API never touches the allocator: arming and disarming, loops,
//! punch, pre-roll, MIDI input, xruns, pool overflow and take ends all run under the testkit
//! allocation guard.
#![allow(clippy::unwrap_used, reason = "test")]

use std::fs;

use hyperion_core::event::scale::up7;
use hyperion_core::{AudioBuffer, EventBody, TimeSignature};
use hyperion_engine::TempoMap;
use hyperion_engine::record::{
    AudioArm, InputChannels, LatencyModel, MidiInputFilter, RecordEvent, RecorderConfig, recorder,
};
use hyperion_engine::session::TrackId;
use hyperion_engine::transport::{Transport, TransportCommand};
use hyperion_testkit::rt::assert_rt_safe;

#[test]
fn guard_is_installed() {
    assert!(hyperion_testkit::rt::guard_installed());
}

#[test]
fn capture_path_never_allocates() {
    let dir = std::env::temp_dir().join(format!("hyperion-record-rt-{}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    fs::create_dir_all(&dir).unwrap();

    let tempo = TempoMap::constant(48_000.0, 120.0, TimeSignature::COMMON);
    // 3 audio tracks x 1024 frames exceed the 1536-frame pool: blocks of 1024 overflow.
    let config = RecorderConfig {
        chunk_frames: 256,
        pool_chunks: 6,
        max_audio_tracks: 4,
        max_midi_tracks: 4,
        midi_pending_capacity: 64,
        ..RecorderConfig::new(48_000.0)
    };
    let (mut rt, mut handle) = recorder(config).unwrap();
    handle
        .set_latency(LatencyModel {
            input: 100,
            output: 200,
            midi_input: 10,
            user_offset: 3,
        })
        .unwrap();
    let arm = |t: u64| AudioArm {
        input: if t.is_multiple_of(2) {
            InputChannels::Stereo(0, 1)
        } else {
            InputChannels::Mono(1)
        },
        directory: dir.clone(),
        name: format!("T{t}"),
    };
    for t in 0..3 {
        handle.arm_audio(TrackId(t), arm(t)).unwrap();
    }
    handle.arm_midi(TrackId(10), MidiInputFilter::ALL).unwrap();

    let mut transport = Transport::new();
    transport.apply(TransportCommand::SetRecord(true), &tempo);
    let mut input = AudioBuffer::new(2, 1024);
    input.view_mut().fill(0.5);
    let sizes = [1u32, 64, 333, 1024, 7, 512, 1024];
    let mut stream = 5_000u64;
    let mut events: Vec<RecordEvent> = Vec::new();
    for round in 0..600usize {
        // Control thread (allowed to allocate).
        let command = match round {
            20 => Some(TransportCommand::Play),
            60 => Some(TransportCommand::SetLoop {
                start_beats: 0.5,
                end_beats: 1.0,
            }),
            61 => Some(TransportCommand::SetLoopEnabled(true)),
            120 => Some(TransportCommand::SetPunch {
                in_beats: 0.6,
                out_beats: 0.8,
            }),
            121 => Some(TransportCommand::SetPunchEnabled(true)),
            220 => Some(TransportCommand::Stop),
            230 => Some(TransportCommand::SetLoopEnabled(false)),
            231 => Some(TransportCommand::SetPreRoll(1.0)),
            232 => Some(TransportCommand::LocateBeats(3.0)),
            233 => Some(TransportCommand::Play),
            400 => Some(TransportCommand::Stop),
            _ => None,
        };
        if let Some(command) = command {
            transport.apply(command, &tempo);
        }
        match round {
            150 => handle.disarm_audio(TrackId(1)).unwrap(),
            170 => handle.arm_audio(TrackId(1), arm(1)).unwrap(),
            260 => handle.disarm_midi(TrackId(10)).unwrap(),
            280 => handle.arm_midi(TrackId(10), MidiInputFilter::ALL).unwrap(),
            _ => {}
        }
        if round.is_multiple_of(50) {
            events.extend(handle.poll_finished_takes(&tempo));
        }

        // Audio thread.
        let frames = sizes[round % sizes.len()];
        let key = u8::try_from(36 + round % 24).unwrap();
        let body = if round.is_multiple_of(3) {
            EventBody::NoteOff {
                channel: 0,
                key,
                velocity: 0.0,
                note_id: -1,
            }
        } else {
            EventBody::NoteOn {
                channel: 0,
                key,
                velocity: 0.8,
                tuning: 0.0,
                note_id: -1,
            }
        };
        // The bend range, a wide bend, pressure and timbre of an MPE controller.
        let turn = u32::try_from(round).unwrap();
        let controls = [
            EventBody::ControlChange {
                channel: 2,
                controller: [101, 100, 6, 74][round % 4],
                value: up7(if round % 4 == 2 { 24 } else { 0 }),
            },
            EventBody::PitchBend {
                channel: 2,
                value: turn.wrapping_mul(0x0123_4567),
            },
            EventBody::ChannelPressure {
                channel: 2,
                value: turn.wrapping_mul(0x0345_6789),
            },
        ];
        assert_rt_safe(|| {
            let plan = transport.plan_block(frames, &tempo);
            rt.begin_block(stream, round == 90);
            for control in controls {
                rt.push_midi(stream, 0, TrackId(10), control);
            }
            for k in 0..4u64 {
                rt.push_midi(stream.saturating_sub(k * 7), 0, TrackId(10), body);
            }
            for segment in plan.segments() {
                rt.capture(segment, &input.view());
            }
        });
        stream += u64::from(frames);
        if round == 45 {
            assert_eq!(
                handle.pending_takes(),
                4,
                "three audio takes and a MIDI take"
            );
            assert!(handle.is_catching_up(), "MIDI trails the transport");
        }
    }
    // Every take begun comes back through the poll, with or without a result.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while handle.pending_takes() > 0 && std::time::Instant::now() < deadline {
        events.extend(handle.poll_finished_takes(&tempo));
        std::thread::yield_now();
    }
    assert_eq!(handle.pending_takes(), 0, "a take never came back");
    let stats = handle.stats();
    assert!(stats.dropped_frames > 0, "the pool never overflowed");
    assert!(stats.open_takes == 0, "takes still open: {stats:?}");
    assert!(!rt.is_capturing());
    assert!(!handle.is_catching_up());
    events.extend(handle.shutdown(&tempo));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, RecordEvent::Audio(t) if t.damaged)),
        "{events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, RecordEvent::Midi(_))));
    // A take that starts while the starved pool is empty can lose every frame (reported as a
    // failure without a file); nothing else may fail.
    assert!(
        events
            .iter()
            .all(|e| !matches!(e, RecordEvent::Failed(f) if f.part_path.is_some())),
        "{events:?}"
    );
    drop(rt);
    drop(fs::remove_dir_all(&dir));
}
