//! The retrospective record on the engine: the device input reaches the audio ring and
//! incoming MIDI the MIDI ring with the transport state of the last block, and the audio
//! thread neither allocates nor frees doing it.

#![allow(clippy::unwrap_used, clippy::float_cmp, clippy::cast_precision_loss)]

use hyperion_audio_io::StreamTime;
use hyperion_core::AudioBuffer;
use hyperion_engine::engine::DEFAULT_BPM;
use hyperion_engine::protocol::Garbage;
use hyperion_engine::record::retro::{RETRO_LOOPING, RETRO_PLAYING, RETRO_RECORDING};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig};
use hyperion_testkit::rt::assert_rt_safe;

const BLOCK: u32 = 512;
const BLOCK_NS: u64 = 10_666_667;

#[test]
fn device_input_and_midi_reach_the_retro_record_in_real_time() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let sender = handle.take_live_midi_sender().unwrap();
    handle.set_retro_audio(4.0).unwrap();
    handle.set_output_history(2.0).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut input = AudioBuffer::new(2, BLOCK as usize);
    for i in 0..BLOCK as usize {
        input.channel_mut(0)[i] = i as f32;
        input.channel_mut(1)[i] = -(i as f32);
    }
    let mut output = AudioBuffer::new(2, BLOCK as usize);
    let blocks = 200u64;
    assert_rt_safe(|| {
        for block in 0..blocks {
            engine.run_device_block(
                BLOCK,
                input.view(),
                output.view_mut(),
                StreamTime {
                    sample_position: block * u64::from(BLOCK),
                    host_time_ns: 1_000_000 + block * BLOCK_NS,
                    discontinuity: false,
                },
            );
        }
        sender.keep_retro(&[0x90, 60, 100], 0);
        // Clock is not kept.
        sender.keep_retro(&[0xf8], 0);
        sender.keep_retro(&[0x80, 60, 0], 3_000_000_000);
    });

    // Two seconds of history: the newest block is the last device input.
    let audio = handle.capture_retro_audio(2.0).unwrap();
    assert_eq!(audio.sample_rate, 48_000.0);
    assert_eq!(audio.channels[0].len(), 96_000);
    let tail = 96_000 - BLOCK as usize;
    for i in 0..BLOCK as usize {
        assert_eq!(audio.channels[0][tail + i], i as f32);
        assert_eq!(audio.channels[1][tail + i], -(i as f32));
    }

    // The output history holds the final output: silence, the session is empty.
    let history = handle.output_history().unwrap();
    assert_eq!(history.frames_written(), blocks * u64::from(BLOCK));
    let heard = history.capture(0.5).unwrap();
    assert_eq!(heard.channels[0].len(), 24_000);
    assert!(heard.channels.iter().flatten().all(|s| *s == 0.0));

    let mut events = Vec::new();
    assert_eq!(handle.retro_midi().collect(0, &mut events), 2);
    assert_eq!(events.len(), 2);
    let (on, off) = (events[0], events[1]);
    assert!(on.is_note_on() && off.is_note_off());
    assert_eq!(on.flags & RETRO_PLAYING, RETRO_PLAYING);
    assert_eq!(on.flags & (RETRO_RECORDING | RETRO_LOOPING), 0);
    assert!((f64::from(on.bpm) - DEFAULT_BPM).abs() < 1e-3);
    let seconds = (blocks * u64::from(BLOCK)) as f64 / 48_000.0;
    assert!(
        (on.beat - seconds * DEFAULT_BPM / 60.0).abs() < 1e-9,
        "{}",
        on.beat
    );
    // Without a time stamp: the host time of the last block.
    let last_ns = 1_000_000 + (blocks - 1) * BLOCK_NS;
    assert!((on.wall_ms - last_ns as f64 * 1e-6).abs() < 1e-6);
    assert!((off.wall_ms - 3_000.0).abs() < 1e-9);

    // Off: the ring comes back to be freed here.
    handle.set_retro_audio(0.0).unwrap();
    handle.set_output_history(0.0).unwrap();
    assert!(handle.retro_audio().is_none() && handle.output_history().is_none());
    assert_rt_safe(|| {
        engine.run_device_block(
            BLOCK,
            input.view(),
            output.view_mut(),
            StreamTime::default(),
        );
    });
    let mut returned = 0;
    while let Some(garbage) = handle.take_garbage() {
        returned += usize::from(matches!(garbage, Garbage::RetroAudio(_)));
    }
    assert_eq!(returned, 2);
    assert!(handle.capture_retro_audio(1.0).is_none());
}

/// 1.x (engine half): a fast, overlapping performance (per
/// bar a three-note chord held 900 ms, a 25 ms trill of twelve notes, four overlapping notes
/// with random velocities; six bars, 228 messages) sent through the live MIDI sender from its
/// own thread while the audio thread runs: the ring keeps every message in order with its
/// exact time stamp, so every note comes back with its pitch, velocity, onset and length.
/// Turning the kept messages into clip notes is the Clip Stage capture's part.
#[test]
fn a_dense_overlapping_performance_is_kept_whole_and_on_time() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let sender = handle.take_live_midi_sender().unwrap();
    // (key, velocity, on ms, off ms), like the probe's plan.
    let mut plan: Vec<(u8, u8, f64, f64)> = Vec::new();
    let mut seed = 5u32;
    let mut random = |below: u32| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) % below
    };
    for bar in 0..6u8 {
        let at = f64::from(bar) * 1000.0;
        for key in [48, 55, 64] {
            plan.push((
                key + bar % 3,
                70 + bar * 5,
                at + f64::from(random(8)),
                at + 900.0,
            ));
        }
        for k in 0..12u8 {
            let start = at + 100.0 + f64::from(k) * 25.0;
            plan.push((
                72 + (k % 2) * 2 + bar % 2,
                20 + u8::try_from(random(100)).unwrap(),
                start,
                start + 18.0,
            ));
        }
        for k in 0..4u8 {
            let start = at + 450.0 + f64::from(k) * 90.0 + f64::from(random(15));
            plan.push((
                67 + k,
                1 + u8::try_from(random(126)).unwrap(),
                start,
                at + 520.0 + f64::from(k) * 90.0,
            ));
        }
    }
    // (ms, message), in sending order.
    let mut messages: Vec<(f64, [u8; 3])> = plan
        .iter()
        .flat_map(|&(key, velocity, on, off)| [(on, [0x90, key, velocity]), (off, [0x80, key, 0])])
        .collect();
    messages.sort_by(|a, b| a.0.total_cmp(&b.0));
    assert_eq!(messages.len(), 228);
    let origin_ns = 5_000_000_000u64;
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a few seconds of nanoseconds"
    )]
    let stamp = |ms: f64| origin_ns + (ms * 1e6).round() as u64;

    let mut input = AudioBuffer::new(2, BLOCK as usize);
    let mut output = AudioBuffer::new(2, BLOCK as usize);
    std::thread::scope(|scope| {
        let to_send = &messages;
        let sending = scope.spawn(move || {
            for (ms, message) in to_send {
                sender.keep_retro(message, stamp(*ms));
            }
        });
        for block in 0..400u64 {
            input.channel_mut(0).fill(0.0);
            engine.run_device_block(
                BLOCK,
                input.view(),
                output.view_mut(),
                StreamTime {
                    sample_position: block * u64::from(BLOCK),
                    host_time_ns: 1_000_000 + block * BLOCK_NS,
                    discontinuity: false,
                },
            );
            if sending.is_finished() {
                break;
            }
        }
        sending.join().unwrap();
    });

    let mut events = Vec::new();
    assert_eq!(handle.retro_midi().collect(0, &mut events), 228);
    assert_eq!(events.len(), 228);
    for (event, (ms, message)) in events.iter().zip(&messages) {
        assert_eq!(event.message(), message.as_slice());
        let kept_ms = event.wall_ms - origin_ns as f64 * 1e-6;
        assert!((kept_ms - ms).abs() < 1e-6, "{kept_ms} against {ms}");
    }
    // Notes again: each note-off ends the oldest open note of its key.
    let mut open: Vec<(u8, u8, f64)> = Vec::new();
    let mut notes: Vec<(u8, u8, f64, f64)> = Vec::new();
    for event in &events {
        let at = event.wall_ms - origin_ns as f64 * 1e-6;
        if event.is_note_on() {
            open.push((event.note(), event.velocity(), at));
        } else if let Some(index) = open.iter().position(|(key, _, _)| *key == event.note()) {
            let (key, velocity, on) = open.remove(index);
            notes.push((key, velocity, on, at));
        }
    }
    assert!(open.is_empty());
    let sorted = |mut list: Vec<(u8, u8, f64, f64)>| {
        list.sort_by(|a, b| a.2.total_cmp(&b.2).then(a.0.cmp(&b.0)));
        list
    };
    let (notes, plan) = (sorted(notes), sorted(plan));
    assert_eq!(notes.len(), plan.len());
    for (got, want) in notes.iter().zip(&plan) {
        assert_eq!((got.0, got.1), (want.0, want.1));
        assert!((got.2 - want.2).abs() < 1e-6 && (got.3 - want.3).abs() < 1e-6);
    }
}

/// Retrospective audio follows the armed track's input: on a four-input device the record
/// keeps the picked pair, a mono pick on both sides, a pick made before the history is
/// switched on survives into the ring, and switching inputs costs the audio thread nothing.
#[test]
fn the_audio_record_keeps_the_picked_device_inputs() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    assert_eq!(handle.retro_audio_inputs(), (0, Some(1)));
    // Picked before the history exists: the new ring takes it.
    handle.set_retro_audio_inputs(2, Some(3));
    handle.set_retro_audio(2.0).unwrap();
    assert_eq!(handle.retro_audio().unwrap().inputs(), (2, Some(3)));
    let mut input = AudioBuffer::new(4, BLOCK as usize);
    for ch in 0..4 {
        input.channel_mut(ch).fill((ch + 1) as f32);
    }
    let mut output = AudioBuffer::new(2, BLOCK as usize);
    let mut run = |engine: &mut Engine, blocks: u64| {
        for block in 0..blocks {
            engine.run_device_block(
                BLOCK,
                input.view(),
                output.view_mut(),
                StreamTime {
                    sample_position: block * u64::from(BLOCK),
                    host_time_ns: 1_000_000 + block * BLOCK_NS,
                    discontinuity: false,
                },
            );
        }
    };
    assert_rt_safe(|| run(&mut engine, 4));
    let audio = handle.capture_retro_audio(0.04).unwrap();
    assert!(audio.channels[0].iter().all(|s| *s == 3.0));
    assert!(audio.channels[1].iter().all(|s| *s == 4.0));

    // Mono input 2 of the armed track: on both sides, from the next block.
    handle.set_retro_audio_inputs(1, None);
    assert_rt_safe(|| run(&mut engine, 4));
    let audio = handle.capture_retro_audio(0.04).unwrap();
    assert!(audio.channels.iter().flatten().all(|s| *s == 2.0));

    // An input the device does not have: silence, never another channel.
    handle.set_retro_audio_inputs(9, Some(10));
    assert_rt_safe(|| run(&mut engine, 4));
    let audio = handle.capture_retro_audio(0.04).unwrap();
    assert!(audio.channels.iter().flatten().all(|s| *s == 0.0));
}
