//! 1.x freeze and curve quality floors:
//! - a frozen track plays its render streamed from disk through a fixed buffer under 4 MB, however
//!   long the render;
//! - frozen blocks, seeks included, stay under half the block budget and none goes over it
//!   (512 frames at 48 kHz: budget 10.67 ms, half 5.33 ms);
//! - an automation curve lookup costs under 2 µs per call on the audio thread.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "test signals, positions and figures"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hyperion_audio_file::{
    AudioEncoder, ClipStreamer, Dither, EncoderConfig, FileFormat, Metadata, OpenOptions,
    Residency, SampleEncoding, StreamerConfig, WavEncoder,
};
use hyperion_audio_io::StreamTime;
use hyperion_core::AudioBuffer;
use hyperion_engine::automation::{AutomationLane, AutomationPoint, CurveShape};
use hyperion_engine::clip::FileClipSource;
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::session::{
    ClipSource, FrozenTrack, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, EngineHandle, SessionCompiler};
use hyperion_testkit::timing::{
    MIB, assert_count_above, assert_percentile, measure, percentile, process_private_bytes,
};

use crate::support;

const FRAMES: u32 = 512;
const RATE: f64 = 48_000.0;
/// One minute of stereo render: 22.0 MiB decoded, far over the 4 MB the buffer may hold.
const RENDER_FRAMES: usize = 48_000 * 60;
/// The 1.x ceiling for the frozen reader's buffer.
const BUFFER_LIMIT: usize = 4 * 1024 * 1024;
/// Curve lookups per timed batch.
const CALLS: u32 = 1_000;

fn scratch(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "hyperion-engine-frozen-stream-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// A stereo 32-bit float WAV of `frames` frames: a slow sweep, never silent for long.
fn write_render(path: &Path, frames: usize) {
    let config = EncoderConfig {
        format: FileFormat::Wav,
        sample_rate: 48_000,
        channels: 2,
        encoding: SampleEncoding::Float { bits: 32 },
        quality: None,
        dither: Dither::None,
        metadata: Metadata::default(),
    };
    let mut encoder = WavEncoder::create(path, &config).expect("create wav");
    let chunk = 48_000;
    let mut audio = AudioBuffer::new(2, chunk);
    let mut written = 0;
    while written < frames {
        let n = chunk.min(frames - written);
        for ch in 0..2 {
            for (i, s) in audio.channel_mut(ch).iter_mut().enumerate() {
                let t = (written + i) as f32 / 48_000.0;
                *s = (t * (220.0 + 20.0 * t) * core::f32::consts::TAU).sin() * 0.3;
            }
        }
        encoder.write(&audio.view().slice(0..n)).expect("write wav");
        written += n;
    }
    Box::new(encoder).finish().expect("finish wav");
}

/// The app's streamer (default tuning) and a frozen render opened the way a render too long to
/// keep in memory is opened: streamed.
fn frozen_render(name: &str) -> (Arc<ClipStreamer>, Arc<FileClipSource>, PathBuf) {
    let dir = scratch(name);
    let path = dir.join("freeze.wav");
    write_render(&path, RENDER_FRAMES);
    let streamer = Arc::new(ClipStreamer::new(StreamerConfig::default()));
    assert!(streamer.wait_started(Duration::from_secs(5)));
    let source = FileClipSource::new(
        Arc::clone(&streamer),
        &path,
        OpenOptions {
            residency: Residency::Streamed,
        },
    )
    .expect("open the render");
    (streamer, Arc::new(source), dir)
}

/// The frozen reader's ring: blocks per clip × block frames × channels × 4 bytes.
fn ring_bytes(streamer: &ClipStreamer, channels: usize) -> usize {
    let cfg = streamer.config();
    cfg.blocks_per_clip * cfg.block_frames * channels * 4
}

/// Master plus one frozen audio track playing `source`, transport playing from 0.
fn frozen_engine(source: Arc<FileClipSource>) -> (Engine, EngineHandle, SessionCompiler) {
    let (engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: FRAMES,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let config = PlanConfig::for_engine(engine.config());
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "Frozen");
    track.frozen = Some(FrozenTrack { source });
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    let plan = compiler.compile(&desc, &support::tempo(), &config).unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    (engine, handle, compiler)
}

/// Runs blocks until the frozen render sounds (its first window loads off the audio thread).
fn until_heard(engine: &mut Engine, handle: &mut EngineHandle) {
    let input = AudioBuffer::new(2, FRAMES as usize);
    let mut out = AudioBuffer::new(2, FRAMES as usize);
    for _ in 0..2_000 {
        engine.run_device_block(FRAMES, input.view(), out.view_mut(), StreamTime::default());
        handle.poll();
        if out.channel(0).iter().any(|s| s.abs() > 1e-3) {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("the frozen render never sounded");
}

#[test]
fn a_frozen_render_streams_through_a_fixed_buffer_under_4_mb() {
    let (streamer, source, dir) = frozen_render("buffer");
    let decoded = RENDER_FRAMES * 2 * 4;
    assert!(
        decoded > 5 * BUFFER_LIMIT,
        "the render is long: {decoded} B"
    );
    assert!(
        !source.is_resident(),
        "the render is not decoded into memory"
    );
    let ring = ring_bytes(&streamer, source.info().channels);
    assert!(
        ring < BUFFER_LIMIT,
        "the streamed buffer is {ring} B, the 1.x ceiling {BUFFER_LIMIT} B"
    );

    let (mut engine, mut handle, _compiler) = frozen_engine(Arc::clone(&source));
    until_heard(&mut engine, &mut handle);
    let input = AudioBuffer::new(2, FRAMES as usize);
    let mut out = AudioBuffer::new(2, FRAMES as usize);
    for block in 0..400u32 {
        if block.is_multiple_of(50) {
            handle
                .transport(TransportCommand::Locate(i64::from(block) * 6_000))
                .unwrap();
        }
        engine.run_device_block(FRAMES, input.view(), out.view_mut(), StreamTime::default());
        handle.poll();
    }
    assert_eq!(
        streamer.cached_bytes(),
        0,
        "nothing of the render sits in the resident cache"
    );
    assert_eq!(source.open_failures(), 0);
    drop(engine);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "perf: process memory while a one-minute frozen render plays with seeks"]
#[allow(clippy::print_stderr, reason = "the measurement is the output")]
fn perf_frozen_playback_holds_memory_under_4_mb() {
    let mib = |b: u64| b as f64 / MIB;
    let input = AudioBuffer::new(2, FRAMES as usize);
    let mut out = AudioBuffer::new(2, FRAMES as usize);
    let (_streamer, source, dir) = frozen_render("memory");
    // Before the render plays anywhere: the engine is not built yet, so the baseline holds the
    // source's first reader (its ring) and nothing of the engine.
    let Some(start) = process_private_bytes() else {
        eprintln!("private memory not readable on this platform: skipped");
        return;
    };
    let (mut engine, mut handle, _compiler) = frozen_engine(source);
    until_heard(&mut engine, &mut handle);
    let mut peak = start;
    // 3 000 blocks are 32 s of the minute: the reader walks across it, with a seek every 40.
    for block in 0..3_000u32 {
        if block.is_multiple_of(40) {
            let to = i64::from(block.wrapping_mul(7_919) % 2_700) * 1_000;
            handle.transport(TransportCommand::Locate(to)).unwrap();
        }
        engine.run_device_block(FRAMES, input.view(), out.view_mut(), StreamTime::default());
        handle.poll();
        if block.is_multiple_of(100) {
            peak = peak.max(process_private_bytes().unwrap_or(peak));
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let grown = peak.saturating_sub(start);
    eprintln!(
        "frozen playback: private memory {:.1} MiB at start, peak {:.1} MiB, grown {:.2} MiB \
         (render decoded would be {:.1} MiB)",
        mib(start),
        mib(peak),
        mib(grown),
        (RENDER_FRAMES * 2 * 4) as f64 / MIB,
    );
    assert!(
        grown < BUFFER_LIMIT as u64,
        "frozen playback grew private memory by {:.2} MiB",
        mib(grown)
    );
    drop(engine);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "perf: block time while a frozen render plays with seeks (512 frames at 48 kHz)"]
#[allow(clippy::print_stderr, reason = "the measurement is the output")]
fn perf_frozen_blocks_with_seeks_stay_under_half_the_budget() {
    let (_streamer, source, dir) = frozen_render("blocks");
    let (mut engine, mut handle, _compiler) = frozen_engine(source);
    until_heard(&mut engine, &mut handle);

    let _promotion = hyperion_rt::thread::promote_current_thread(
        &hyperion_rt::thread::PromoteOptions::default(),
    );
    let input = AudioBuffer::new(2, FRAMES as usize);
    let mut out = AudioBuffer::new(2, FRAMES as usize);
    for _ in 0..50 {
        engine.run_device_block(FRAMES, input.view(), out.view_mut(), StreamTime::default());
        handle.poll();
    }
    let mut block = 0u32;
    let mut heard = false;
    let samples = measure(4_000, || {
        // A seek every 16 blocks, anywhere in the minute (the user clicking the ruler).
        if block.is_multiple_of(16) {
            let to = i64::from(block.wrapping_mul(7_919) % 2_700) * 1_000;
            handle.transport(TransportCommand::Locate(to)).unwrap();
        }
        block += 1;
        hyperion_testkit::rt::assert_rt_safe(|| {
            engine.run_device_block(FRAMES, input.view(), out.view_mut(), StreamTime::default());
        });
        heard |= out.channel(0).iter().any(|s| s.abs() > 1e-4);
        handle.poll();
    });
    assert!(heard, "the frozen render never sounded");

    let budget = Duration::from_secs_f64(f64::from(FRAMES) / RATE);
    let half = budget / 2;
    let us = |p: f64| percentile(&samples, p).map_or(0.0, |d| d.as_secs_f64() * 1e6);
    eprintln!(
        "frozen track with seeks, {FRAMES} frames ({} profile): p50 {:.1} us, p99 {:.1} us, \
         max {:.1} us (budget {:.0} us, half {:.0} us)",
        if cfg!(debug_assertions) {
            "dev"
        } else {
            "release"
        },
        us(50.0),
        us(99.0),
        us(100.0),
        budget.as_secs_f64() * 1e6,
        half.as_secs_f64() * 1e6,
    );
    assert_percentile(&samples, 99.0, half);
    assert_count_above(&samples, budget, 0);
    drop(engine);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[allow(clippy::print_stderr, reason = "the measurement is the output")]
fn a_curve_lookup_costs_under_2_us_on_the_audio_thread() {
    // A dense lane: 1 000 points over 250 bars, every shape, bent both ways.
    let shapes = [
        CurveShape::Linear,
        CurveShape::Step,
        CurveShape::Smooth,
        CurveShape::Bezier,
    ];
    let lane = AutomationLane::from_points((0..1_000u32).map(|i| AutomationPoint {
        curve: if i % 3 == 0 { 0.6 } else { -0.4 },
        shape: shapes[i as usize % shapes.len()],
        ..AutomationPoint::new(f64::from(i), ((i * 37) % 100) as f32 / 100.0)
    }));
    let mut seed = 0x9e37_79b9_u32;
    let mut sink = 0.0f32;
    let batches = measure(200, || {
        hyperion_testkit::rt::assert_rt_safe(|| {
            for _ in 0..CALLS {
                // Anywhere on the lane, as a seek or a parameter read at a random beat.
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let beat = f64::from(seed % 1_000_000) / 1_000.0;
                sink += lane.value_at(beat).unwrap_or(0.0);
            }
        });
    });
    assert!(sink.is_finite());
    let per_call =
        |p: f64| percentile(&batches, p).map_or(0.0, |d| d.as_secs_f64() * 1e6 / f64::from(CALLS));
    eprintln!(
        "curve lookup ({} profile): median {:.3} us, p99 {:.3} us per call",
        if cfg!(debug_assertions) {
            "dev"
        } else {
            "release"
        },
        per_call(50.0),
        per_call(99.0),
    );
    // The median batch: the floor is per call on average, a preempted batch is not the curve.
    assert!(
        per_call(50.0) < 2.0,
        "a curve lookup costs {:.3} us",
        per_call(50.0)
    );
}
