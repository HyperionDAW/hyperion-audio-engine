//! As in 1.x: a take recorded through a delayed input (128
//! frames of input latency) whose recording context changes keeps the audio recorded before the
//! change in exactly one committed WAV take, at the old sample rate, sample-aligned with the
//! timeline.
//!
//! The 2.0 context changes: the engine goes while the take rolls (a device change, a sample rate
//! or block size change and a released device all replace the engine; the shell then shuts the
//! old recorder down), the track is disarmed, the track's input
//! changes, the input latency changes, and the last case of 1.x (stop, then the device changes).
#![allow(
    clippy::expect_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "test helpers; small positions"
)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use hyperion_audio_file::{ClipStreamer, OpenOptions, Residency, StreamerConfig};
use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, TimeSignature};
use hyperion_engine::record::{
    AudioArm, InputChannels, LatencyModel, RecordEvent, RecordedTake, RecorderConfig,
    RecorderHandle, recorder,
};
use hyperion_engine::session::TrackId;
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, TempoMap};

const SR: f64 = 48_000.0;
const BLOCK: u32 = 256;
/// Blocks recorded before the change.
const COUNT: u32 = 8;
/// The delayed input: 128 frames of input latency (1.x: a 128-sample insert on the input).
const DELAY: u32 = 128;
const TRACK: TrackId = TrackId(1);

/// Device input at device frame `d` on channel `ch`: distinct per frame and channel.
fn input_value(d: u64, ch: usize) -> f32 {
    let sign = [1.0, -1.0, 0.5, -0.5][ch % 4];
    ((d % 9973) as f32 + 1.0) / 10_000.0 * sign
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    /// The engine goes while the take rolls (device, rate or block size change, release).
    EngineGoes,
    /// The track is disarmed while the take rolls.
    Disarm,
    /// The track's input moves to other device channels while the take rolls.
    OtherInput,
    /// The input latency changes while the take rolls.
    Latency,
    /// 1.x case 8: Stop, then the engine goes.
    StopThenEngineGoes,
}

fn arm(handle: &mut RecorderHandle, dir: &std::path::Path, input: InputChannels) {
    handle
        .arm_audio(
            TRACK,
            AudioArm {
                input,
                directory: dir.to_path_buf(),
                name: "context take".to_owned(),
            },
        )
        .expect("arm");
}

/// Records [`COUNT`] blocks, applies `change`, and returns every audio take with the device frame
/// the transport started rolling at.
fn record(change: Change, dir: &std::path::Path) -> (Vec<RecordedTake>, u64) {
    let (rt, mut recorder_handle) = recorder(RecorderConfig::new(SR)).expect("recorder");
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    assert!(engine.set_recorder(Some(rt)).is_none());
    recorder_handle
        .set_latency(LatencyModel::new(DELAY, 0))
        .expect("latency");
    arm(&mut recorder_handle, dir, InputChannels::Stereo(0, 1));

    let mut device = 0u64;
    let mut input = AudioBuffer::new(4, BLOCK as usize);
    let mut output = AudioBuffer::new(2, BLOCK as usize);
    let mut run = |engine: &mut Engine, blocks: u32| {
        for _ in 0..blocks {
            for ch in 0..4 {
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

    run(&mut engine, 2);
    let play_device_start = 2 * u64::from(BLOCK);
    handle
        .transport(TransportCommand::SetRecord(true))
        .expect("record");
    handle.transport(TransportCommand::Play).expect("play");
    run(&mut engine, COUNT);

    let tempo = TempoMap::constant(SR, 120.0, TimeSignature::COMMON);
    let mut events = Vec::new();
    match change {
        Change::EngineGoes => {
            drop(engine);
            handle.collect_garbage();
            events.extend(recorder_handle.shutdown(&tempo));
        }
        Change::StopThenEngineGoes => {
            handle.transport(TransportCommand::Stop).expect("stop");
            run(&mut engine, 8);
            drop(engine);
            handle.collect_garbage();
            events.extend(recorder_handle.shutdown(&tempo));
        }
        Change::Disarm | Change::OtherInput | Change::Latency => {
            match change {
                Change::Disarm => recorder_handle.disarm_audio(TRACK).expect("disarm"),
                Change::OtherInput => {
                    arm(&mut recorder_handle, dir, InputChannels::Stereo(2, 3));
                }
                _ => recorder_handle
                    .set_latency(LatencyModel::new(DELAY / 2, 0))
                    .expect("latency"),
            }
            run(&mut engine, COUNT);
            handle.transport(TransportCommand::Stop).expect("stop");
            run(&mut engine, 8);
            let started = Instant::now();
            // Wait for the take that ended at the change and the one that ended at Stop.
            while started.elapsed() < Duration::from_secs(5) {
                events.extend(recorder_handle.poll_finished_takes(&tempo));
                std::thread::sleep(Duration::from_millis(10));
            }
            drop(engine);
            handle.collect_garbage();
            events.extend(recorder_handle.shutdown(&tempo));
        }
    }
    let takes = events
        .into_iter()
        .filter_map(|e| match e {
            RecordEvent::Audio(take) => Some(take),
            _ => None,
        })
        .collect();
    (takes, play_device_start)
}

/// Reads `take` from its WAV file.
fn read(take: &RecordedTake) -> AudioBuffer {
    let streamer = ClipStreamer::new(StreamerConfig::default());
    let mut reader = streamer
        .open(
            &take.path,
            OpenOptions {
                residency: Residency::Resident,
            },
        )
        .expect("open take");
    let mut audio = AudioBuffer::new(2, take.frames as usize);
    let _ = reader.read(
        i64::try_from(take.file_offset).expect("offset"),
        &mut audio.view_mut(),
    );
    audio
}

fn scratch(change: Change) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "hyperion-record-context-{change:?}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

#[test]
fn a_recording_context_change_keeps_the_take_recorded_before_it() {
    let recorded = u64::from(COUNT * BLOCK);
    for change in [
        Change::EngineGoes,
        Change::Disarm,
        Change::OtherInput,
        Change::Latency,
        Change::StopThenEngineGoes,
    ] {
        let dir = scratch(change);
        let (takes, play_start) = record(change, &dir);
        // The take that holds the audio from before the change: the one that starts first.
        let before: Vec<&RecordedTake> = takes
            .iter()
            .filter(|t| t.timeline_start < recorded as i64 - i64::from(DELAY))
            .collect();
        assert_eq!(
            before.len(),
            1,
            "{change:?}: exactly one take holds the audio before the change: {takes:?}"
        );
        let take = before[0];
        assert_eq!(take.track, TRACK, "{change:?}");
        assert_eq!(take.sample_rate, SR as u32, "{change:?}: old sample rate");
        assert_eq!(take.channels, 2, "{change:?}");
        assert_eq!(
            take.path.extension().and_then(|e| e.to_str()),
            Some("wav"),
            "{change:?}"
        );
        // Everything rolled before the change is in the take (the first DELAY frames of the
        // roll belong before the timeline start of the input).
        assert!(
            take.frames + u64::from(DELAY) >= recorded,
            "{change:?}: {} frames of {recorded}",
            take.frames
        );
        if change == Change::StopThenEngineGoes {
            assert!(!take.damaged, "a take stopped before the change is whole");
        }
        // Aligned: timeline sample t holds the device input captured DELAY frames after t was
        // rendered, sample for sample.
        let audio = read(take);
        for ch in 0..2 {
            for (i, s) in audio.channel(ch).iter().enumerate() {
                let timeline = take.timeline_start + i as i64;
                let device = play_start as i64 + timeline + i64::from(DELAY);
                let expected = input_value(device as u64, ch);
                assert!(
                    (s - expected).abs() < 1e-7,
                    "{change:?} ch {ch} frame {i}: {s} != {expected}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
