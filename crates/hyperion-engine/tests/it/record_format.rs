//! Take file formats: the recorder writes 32-bit float WAV by default and the legacy 24-bit
//! integer WAV on request; both hold the captured input at the same aligned positions. While
//! a take is open its part file is checkpointed every second of recorded audio.
#![allow(
    clippy::expect_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "test helpers; small positions"
)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hyperion_audio_file::{ClipStreamer, OpenOptions, Residency, StreamerConfig};
use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, TimeSignature};
use hyperion_engine::record::{
    AudioArm, InputChannels, RecordEncoding, RecordEvent, RecordedTake, RecorderConfig, recorder,
};
use hyperion_engine::session::TrackId;
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, TempoMap};

const SR: f64 = 48_000.0;
const BLOCK: u32 = 256;
const RECORDED_BLOCKS: u32 = 20;

/// Device input value at device frame `d` (channel `ch`): distinct per frame, below full scale.
fn input_value(d: u64, ch: usize) -> f32 {
    ((d % 9973) as f32 + 1.0) / 10_000.0 * if ch == 0 { 1.0 } else { -1.0 }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "hyperion-record-format-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Records `RECORDED_BLOCKS` blocks of the test input from timeline 0 and returns the take
/// with its decoded audio.
fn record(dir: &Path, encoding: RecordEncoding) -> (RecordedTake, AudioBuffer) {
    let (rt, mut recorder_handle) = recorder(RecorderConfig {
        audio_encoding: encoding,
        ..RecorderConfig::new(SR)
    })
    .expect("recorder");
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
                directory: dir.to_path_buf(),
                name: "format".to_owned(),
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
    run(&mut engine, 2);
    handle
        .transport(TransportCommand::SetRecord(true))
        .expect("record");
    handle.transport(TransportCommand::Play).expect("play");
    run(&mut engine, RECORDED_BLOCKS);
    handle.transport(TransportCommand::Stop).expect("stop");
    run(&mut engine, 8);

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
    let take = takes.remove(0);
    assert!(!take.damaged);
    assert_eq!(take.frames, u64::from(RECORDED_BLOCKS * BLOCK));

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
    drop(reader);
    let _ = recorder_handle.shutdown(&tempo);
    (take, audio)
}

/// `(format tag, bits per sample)` of the WAV file's `fmt ` chunk.
fn wav_format(path: &Path) -> (u16, u16) {
    let bytes = std::fs::read(path).expect("read take");
    let at = bytes
        .windows(4)
        .position(|w| w == b"fmt ")
        .expect("fmt chunk");
    let body = &bytes[at + 8..];
    (
        u16::from_le_bytes([body[0], body[1]]),
        u16::from_le_bytes([body[14], body[15]]),
    )
}

#[test]
fn the_default_take_is_32_bit_float() {
    let dir = Scratch::new("f32");
    let (take, audio) = record(&dir.0, RecordEncoding::default());
    // WAVE_FORMAT_IEEE_FLOAT, 32 bits.
    assert_eq!(wav_format(&take.path), (3, 32));
    let start = 2 * u64::from(BLOCK);
    for ch in 0..2 {
        for (i, s) in audio.channel(ch).iter().enumerate() {
            let expected = input_value(start + i as u64, ch);
            assert!((s - expected).abs() < 1e-7, "ch {ch} frame {i}");
        }
    }
}

#[test]
fn a_24_bit_take_holds_the_same_audio_to_its_resolution() {
    let dir = Scratch::new("pcm24");
    let (take, audio) = record(&dir.0, RecordEncoding::Pcm24);
    // WAVE_FORMAT_PCM, 24 bits (the legacy take format).
    assert_eq!(wav_format(&take.path), (1, 24));
    assert_eq!(take.path.extension().and_then(|e| e.to_str()), Some("wav"));
    let start = 2 * u64::from(BLOCK);
    // One 24-bit step is 2^-23.
    let step = 1.0 / 8_388_608.0;
    for ch in 0..2 {
        for (i, s) in audio.channel(ch).iter().enumerate() {
            let expected = input_value(start + i as u64, ch);
            assert!(
                (s - expected).abs() <= 2.0 * step,
                "ch {ch} frame {i}: {s} != {expected}"
            );
        }
    }
}

/// `(data offset, data bytes)` of a WAV file's `data` chunk as its header states it.
fn wav_data(bytes: &[u8]) -> Option<(usize, usize)> {
    let at = bytes.windows(4).position(|w| w == b"data")?;
    let size = bytes.get(at + 4..at + 8)?;
    Some((
        at + 8,
        u32::from_le_bytes([size[0], size[1], size[2], size[3]]) as usize,
    ))
}

#[test]
fn an_open_take_is_a_valid_wav_after_every_second() {
    let dir = Scratch::new("checkpoint");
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
                directory: dir.0.clone(),
                name: "open".to_owned(),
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
            // The capture pool is finite: let the writer thread keep up.
            std::thread::sleep(Duration::from_micros(200));
        }
    };
    handle
        .transport(TransportCommand::SetRecord(true))
        .expect("record");
    handle.transport(TransportCommand::Play).expect("play");
    // 1.5 s of audio: one checkpoint is due, the take stays open.
    let blocks = 72_000 / BLOCK;
    run(&mut engine, blocks);

    // The writer thread creates the part file when the first chunk arrives.
    let find_part = || {
        std::fs::read_dir(&dir.0)
            .ok()?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.to_string_lossy().ends_with(".recording.part"))
    };
    let second = 48_000usize;
    let started = Instant::now();
    let mut part = PathBuf::new();
    let (bytes, offset, size) = loop {
        assert!(started.elapsed() < Duration::from_secs(20), "no checkpoint");
        if let Some(found) = find_part() {
            part = found;
        }
        let bytes = std::fs::read(&part).unwrap_or_default();
        if let Some((offset, size)) = wav_data(&bytes)
            && size >= second * 8
        {
            break (bytes, offset, size);
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // The header describes float32 stereo and no more audio than was recorded; the samples
    // it covers are on disk and are the captured input.
    assert_eq!(wav_format(&part), (3, 32));
    assert!(size <= blocks as usize * BLOCK as usize * 8);
    assert!(bytes.len() >= offset + size);
    for frame in [0usize, 1, 4_799, second - 1] {
        for ch in 0..2 {
            let at = offset + (frame * 2 + ch) * 4;
            let sample =
                f32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
            assert!(
                (sample - input_value(frame as u64, ch)).abs() < 1e-7,
                "frame {frame} ch {ch}"
            );
        }
    }

    // A crash would leave exactly these bytes: they decode as a WAV up to the checkpoint.
    let crashed = dir.0.join("crashed.wav");
    std::fs::write(&crashed, &bytes).expect("copy of the part file");
    let streamer = ClipStreamer::new(StreamerConfig::default());
    let mut reader = streamer
        .open(
            &crashed,
            OpenOptions {
                residency: Residency::Resident,
            },
        )
        .expect("open the part copy");
    let mut decoded = AudioBuffer::new(2, second);
    let _ = reader.read(0, &mut decoded.view_mut());
    drop(reader);
    for ch in 0..2 {
        for (i, s) in decoded.channel(ch).iter().enumerate() {
            assert!(
                (s - input_value(i as u64, ch)).abs() < 1e-7,
                "decoded frame {i} ch {ch}"
            );
        }
    }

    // The finished take is whole and the part file is gone.
    handle.transport(TransportCommand::Stop).expect("stop");
    run(&mut engine, 8);
    let tempo = TempoMap::constant(SR, 120.0, TimeSignature::COMMON);
    let started = Instant::now();
    let take = loop {
        assert!(started.elapsed() < Duration::from_secs(20), "no take");
        let found = recorder_handle
            .poll_finished_takes(&tempo)
            .into_iter()
            .find_map(|e| match e {
                RecordEvent::Audio(take) => Some(take),
                _ => None,
            });
        if let Some(take) = found {
            break take;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(!take.damaged);
    assert_eq!(take.frames, u64::from(blocks * BLOCK));
    assert!(!part.exists());
    let bytes = std::fs::read(&take.path).expect("take");
    let (_, size) = wav_data(&bytes).expect("data chunk");
    assert_eq!(size as u64, take.frames * 8);
    let _ = recorder_handle.shutdown(&tempo);
}

/// The writer thread reports how it was started: above normal priority, read inside the thread.
#[cfg(windows)]
#[test]
fn the_writer_thread_runs_above_normal_priority() {
    let (_rt, recorder_handle) = recorder(RecorderConfig::new(SR)).expect("recorder");
    let started = Instant::now();
    let info = loop {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "writer not started"
        );
        if let Some(info) = recorder_handle.writer_thread() {
            break info;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    // A plain thread of this process, for comparison (the process may run in any class).
    let plain = std::thread::spawn(hyperion_rt::thread::current_thread_priority)
        .join()
        .expect("plain thread")
        .expect("plain priority");
    assert!(info.promoted, "the writer was not promoted: {info:?}");
    let writer = info.os_priority.expect("writer priority");
    assert!(writer > plain, "writer {writer} is not above {plain}");
    let tempo = TempoMap::constant(SR, 120.0, TimeSignature::COMMON);
    let _ = recorder_handle.shutdown(&tempo);
}

/// A writer that wakes only every 250 ms (a stalled disk) loses nothing while the audio that
/// piles up fits the capture pool: two seconds arrive at once, the pool holds eight.
#[test]
fn a_stalled_writer_drops_nothing_within_the_buffer_budget() {
    let dir = Scratch::new("stall");
    let (rt, mut recorder_handle) = recorder(RecorderConfig {
        writer_poll: Duration::from_millis(250),
        ..RecorderConfig::new(SR)
    })
    .expect("recorder");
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
                directory: dir.0.clone(),
                name: "stall".to_owned(),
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
    handle
        .transport(TransportCommand::SetRecord(true))
        .expect("record");
    handle.transport(TransportCommand::Play).expect("play");
    let blocks = 96_000 / BLOCK;
    run(&mut engine, blocks);
    handle.transport(TransportCommand::Stop).expect("stop");
    run(&mut engine, 8);

    let tempo = TempoMap::constant(SR, 120.0, TimeSignature::COMMON);
    let started = Instant::now();
    let take = loop {
        assert!(started.elapsed() < Duration::from_secs(30), "no take");
        let found = recorder_handle
            .poll_finished_takes(&tempo)
            .into_iter()
            .find_map(|e| match e {
                RecordEvent::Audio(take) => Some(take),
                _ => None,
            });
        if let Some(take) = found {
            break take;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(recorder_handle.stats().dropped_frames, 0);
    assert!(!take.damaged);
    assert_eq!(take.dropped_frames, 0);
    assert_eq!(take.frames, u64::from(blocks * BLOCK));
    let _ = recorder_handle.shutdown(&tempo);
}
