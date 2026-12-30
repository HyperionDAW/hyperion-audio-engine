//! Recording through the engine: the recorder attached to `Engine` captures the device input of
//! every block and commits an aligned take after stop.
#![allow(
    clippy::expect_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "test helpers; small positions"
)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use hyperion_audio_file::{ClipStreamer, OpenOptions, Residency, StreamerConfig};
use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, TimeSignature};
use hyperion_engine::record::{AudioArm, InputChannels, RecordEvent, RecorderConfig, recorder};
use hyperion_engine::session::TrackId;
use hyperion_engine::transport::{PlayState, TransportCommand};
use hyperion_engine::{Engine, EngineConfig, TempoMap};

const SR: f64 = 48_000.0;
const BLOCK: u32 = 256;

/// Device input value at device frame `d` (channel `ch`): distinct per frame.
fn input_value(d: u64, ch: usize) -> f32 {
    ((d % 9973) as f32 + 1.0) / 10_000.0 * if ch == 0 { 1.0 } else { -1.0 }
}

fn scratch_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hyperion-record-engine-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

#[test]
fn engine_records_the_device_input_into_an_aligned_take() {
    let dir = scratch_dir();
    let (rt, mut recorder_handle) = recorder(RecorderConfig::new(SR)).expect("recorder");
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    assert!(engine.set_recorder(Some(rt)).is_none());
    recorder_handle
        .arm_audio(
            TrackId(1),
            AudioArm {
                input: InputChannels::Stereo(0, 1),
                directory: dir.clone(),
                name: "engine take".to_owned(),
            },
        )
        .expect("arm");

    let mut device = 0u64;
    let mut input = AudioBuffer::new(2, BLOCK as usize);
    let mut output = AudioBuffer::new(2, BLOCK as usize);
    let mut run = |engine: &mut Engine, blocks: u32| {
        for _ in 0..blocks {
            for ch in 0..2 {
                for (i, s) in input.channel_mut(ch).iter_mut().enumerate() {
                    *s = input_value(device + i as u64, ch);
                }
            }
            engine.run_device_block(
                BLOCK,
                input.view(),
                output.view_mut(),
                StreamTime {
                    sample_position: device,
                    ..StreamTime::default()
                },
            );
            device += u64::from(BLOCK);
        }
    };

    // Two stopped blocks, then record from timeline 0 for 100 blocks, stop, post-roll.
    run(&mut engine, 2);
    handle
        .transport(TransportCommand::SetRecord(true))
        .expect("record");
    handle.transport(TransportCommand::Play).expect("play");
    run(&mut engine, 100);
    handle.transport(TransportCommand::Stop).expect("stop");
    run(&mut engine, 8);
    let play_device_start = 2 * u64::from(BLOCK);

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
                    RecordEvent::Audio(take) => Some(take),
                    _ => None,
                }),
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let take = takes.first().expect("take");
    assert_eq!(take.track, TrackId(1));
    assert_eq!(take.timeline_start, 0);
    assert_eq!(take.frames, 100 * u64::from(BLOCK));
    assert!(!take.damaged);
    assert_eq!(take.path.extension().and_then(|e| e.to_str()), Some("wav"));

    // The file holds the device input from the play start on, sample for sample.
    let streamer = ClipStreamer::new(StreamerConfig::default());
    let mut reader = streamer
        .open(
            &take.path,
            OpenOptions {
                residency: Residency::Resident,
            },
        )
        .expect("open take");
    let frames = take.frames as usize;
    let mut audio = AudioBuffer::new(2, frames);
    let _ = reader.read(
        i64::try_from(take.file_offset).expect("offset"),
        &mut audio.view_mut(),
    );
    for ch in 0..2 {
        for (i, s) in audio.channel(ch).iter().enumerate() {
            let expected = input_value(play_device_start + i as u64, ch);
            assert!(
                (s - expected).abs() < 1e-7,
                "ch {ch} frame {i}: {s} != {expected}"
            );
        }
    }
    drop(reader);
    let _ = recorder_handle.shutdown(&tempo);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_dropout_block_leaves_the_take_aligned_and_marked_damaged() {
    let dir = std::env::temp_dir().join(format!("hyperion-record-dropout-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let (rt, mut recorder_handle) = recorder(RecorderConfig::new(SR)).expect("recorder");
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    assert!(engine.set_recorder(Some(rt)).is_none());
    recorder_handle
        .arm_audio(
            TrackId(1),
            AudioArm {
                input: InputChannels::Stereo(0, 1),
                directory: dir.clone(),
                name: "dropout take".to_owned(),
            },
        )
        .expect("arm");

    let mut device = 0u64;
    let mut input = AudioBuffer::new(2, BLOCK as usize);
    let mut output = AudioBuffer::new(2, BLOCK as usize);
    let mut run = |engine: &mut Engine, blocks: u32, oversize: bool| {
        for _ in 0..blocks {
            for ch in 0..2 {
                for (i, s) in input.channel_mut(ch).iter_mut().enumerate() {
                    *s = input_value(device + i as u64, ch);
                }
            }
            // An oversize block announces twice the frames the output has room for: the
            // engine cannot render it and treats it as a dropout.
            let frames = if oversize { 2 * BLOCK } else { BLOCK };
            engine.run_device_block(
                frames,
                input.view(),
                output.view_mut(),
                StreamTime {
                    sample_position: device,
                    ..StreamTime::default()
                },
            );
            device += u64::from(frames);
        }
    };

    handle
        .transport(TransportCommand::SetRecord(true))
        .expect("record");
    handle.transport(TransportCommand::Play).expect("play");
    run(&mut engine, 40, false);
    run(&mut engine, 1, true);
    run(&mut engine, 40, false);
    handle.transport(TransportCommand::Stop).expect("stop");
    run(&mut engine, 8, false);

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
                    RecordEvent::Audio(take) => Some(take),
                    _ => None,
                }),
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let take = takes.first().expect("take");
    // The timeline did not move during the dropout: the take holds the 80 rendered blocks,
    // starts at 0, and is flagged because the dropout's input is missing.
    assert_eq!(take.timeline_start, 0);
    assert_eq!(take.frames, 80 * u64::from(BLOCK));
    assert!(take.damaged);

    let streamer = ClipStreamer::new(StreamerConfig::default());
    let mut reader = streamer
        .open(
            &take.path,
            OpenOptions {
                residency: Residency::Resident,
            },
        )
        .expect("open take");
    let frames = take.frames as usize;
    let mut audio = AudioBuffer::new(2, frames);
    let _ = reader.read(
        i64::try_from(take.file_offset).expect("offset"),
        &mut audio.view_mut(),
    );
    // Before the dropout the take follows the device input; after it, the device input two
    // blocks further on (the lost device frames are not in the file, nothing is shifted).
    let before = 40 * BLOCK as usize;
    let gap = 2 * u64::from(BLOCK);
    for ch in 0..2 {
        for (i, s) in audio.channel(ch).iter().enumerate() {
            let source = if i < before { i as u64 } else { i as u64 + gap };
            let expected = input_value(source, ch);
            assert!(
                (s - expected).abs() < 1e-7,
                "ch {ch} frame {i}: {s} != {expected}"
            );
        }
    }
    drop(reader);
    let _ = recorder_handle.shutdown(&tempo);
    let _ = std::fs::remove_dir_all(dir);
}

/// Pause through the engine: `TransportCommand::Pause` sent on the handle stops the sound and
/// keeps the playhead with return-to-start on; Play continues from there.
#[test]
fn pause_through_the_engine_keeps_the_playhead() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    let input = AudioBuffer::new(2, BLOCK as usize);
    let mut output = AudioBuffer::new(2, BLOCK as usize);
    let mut device = 0u64;
    let mut run = |engine: &mut Engine, blocks: u32| {
        for _ in 0..blocks {
            engine.run_device_block(
                BLOCK,
                input.view(),
                output.view_mut(),
                StreamTime {
                    sample_position: device,
                    ..StreamTime::default()
                },
            );
            device += u64::from(BLOCK);
        }
    };
    handle
        .transport(TransportCommand::SetReturnToStart(true))
        .expect("return to start");
    handle.transport(TransportCommand::Play).expect("play");
    run(&mut engine, 10);
    handle.transport(TransportCommand::Pause).expect("pause");
    run(&mut engine, 3);
    assert_eq!(engine.transport().play_state(), PlayState::Stopped);
    assert_eq!(engine.transport().position(), 10 * i64::from(BLOCK));
    handle.transport(TransportCommand::Play).expect("resume");
    run(&mut engine, 4);
    assert_eq!(engine.transport().position(), 14 * i64::from(BLOCK));
    handle.transport(TransportCommand::Stop).expect("stop");
    run(&mut engine, 1);
    assert_eq!(
        engine.transport().position(),
        0,
        "return-to-start: the first start"
    );
}
