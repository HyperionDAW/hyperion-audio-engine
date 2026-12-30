//! File-backed clip sources (hyperion-audio-file streaming) play like in-memory clips.
#![allow(
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_precision_loss,
    reason = "test helpers; exact float comparisons of lossless files"
)]

use crate::support;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hyperion_audio_file::{
    AudioEncoder, ClipStreamer, Dither, EncoderConfig, FileFormat, Metadata, OpenOptions,
    Residency, SampleEncoding, StreamerConfig, WavEncoder,
};
use hyperion_core::{AudioBuffer, ProcessMode};
use hyperion_engine::clip::FileClipSource;
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::render::{RenderOptions, RenderProgress, render_offline};
use hyperion_engine::session::{
    ClipSource, MemoryClipSource, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::{RenderTarget, SessionCompiler};
use support::{SR, clip, tempo};

const FRAMES: usize = 60_000;

fn signal() -> AudioBuffer {
    let mut buffer = AudioBuffer::new(2, FRAMES);
    for ch in 0..2 {
        for (i, s) in buffer.channel_mut(ch).iter_mut().enumerate() {
            let x = (i * (ch + 2)) as f32;
            *s = (x * 0.013).sin() * 0.4;
        }
    }
    buffer
}

fn scratch_dir(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "hyperion-engine-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// Writes `buffer` as a 32-bit float WAV (lossless).
fn write_wav(path: &std::path::Path, buffer: &AudioBuffer) {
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
    encoder.write(&buffer.view()).expect("write wav");
    Box::new(encoder).finish().expect("finish wav");
}

fn session(source: Arc<dyn ClipSource>) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "File");
    track.audio_clips.push(clip(0.5, 2.0, source));
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    desc
}

fn render(desc: &SessionDesc) -> Vec<f32> {
    render_counting(desc).0
}

/// Renders the master and returns the interleaved-by-block samples and the render's
/// `source_timeouts`.
fn render_counting(desc: &SessionDesc) -> (Vec<f32>, u64) {
    let config = PlanConfig {
        sample_rate: SR,
        max_block_frames: 256,
        mode: ProcessMode::Offline,
    };
    let mut plan = SessionCompiler::new()
        .compile(desc, &tempo(), &config)
        .expect("compile");
    plan.set_render_target(RenderTarget::Master)
        .expect("target");
    let options = RenderOptions {
        start: 0,
        end: 96_000,
        block_frames: 256,
        ..RenderOptions::default()
    };
    let mut out = Vec::new();
    let stats = render_offline(plan, &options, &RenderProgress::new(), |block| {
        out.extend_from_slice(block.channel(0));
        out.extend_from_slice(block.channel(1));
        Ok::<(), ()>(())
    })
    .expect("render");
    (out, stats.source_timeouts)
}

/// Three tracks playing `sources[i]`: a plain clip, a pitched clip (interpolated reads) and a
/// reversed clip.
fn varied_session(sources: [Arc<dyn ClipSource>; 3]) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    for (i, source) in sources.into_iter().enumerate() {
        let id = TrackId(10 + i as u64);
        let mut track = TrackDesc::new(id, TrackKind::Audio, "File");
        let mut c = clip(0.25 + 0.5 * i as f64, 2.0, source);
        c.params.file_offset_seconds = 0.1;
        match i {
            1 => {
                c.params.pitch_enabled = true;
                c.params.pitch_semitones = 5.0;
                c.params.fine_tune_cents = 13.0;
            }
            2 => c.params.reversed = true,
            _ => {}
        }
        track.audio_clips.push(c);
        desc.tracks.push(track);
        desc.routes.push(RouteDesc::audio(id, TrackId(0)));
    }
    desc
}

#[test]
fn resident_file_clip_renders_like_the_memory_clip() {
    let dir = scratch_dir("file-clip");
    let path = dir.join("clip.wav");
    let buffer = signal();
    write_wav(&path, &buffer);

    let streamer = Arc::new(ClipStreamer::new(StreamerConfig::default()));
    let file = FileClipSource::new(
        Arc::clone(&streamer),
        &path,
        OpenOptions {
            residency: Residency::Resident,
        },
    )
    .expect("open");
    let info = file.info();
    assert_eq!(info.sample_rate, 48_000.0);
    assert_eq!(info.channels, 2);
    assert_eq!(info.frames, FRAMES as u64);
    let file: Arc<dyn ClipSource> = Arc::new(file);
    let memory: Arc<dyn ClipSource> = Arc::new(MemoryClipSource::new(Arc::new(buffer), SR));

    let from_file = render(&session(Arc::clone(&file)));
    assert!(from_file.iter().any(|s| *s != 0.0));
    assert_eq!(from_file, render(&session(memory)));
    // A second plan reads the decoded audio again.
    assert_eq!(render(&session(file)), from_file);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn streamed_file_clips_render_offline_like_memory_clips() {
    let dir = scratch_dir("file-stream-render");
    let path = dir.join("clip.wav");
    let buffer = Arc::new(signal());
    write_wav(&path, &buffer);
    // A small streamer window, so the render outruns the disk thread unless it waits.
    let streamer = Arc::new(ClipStreamer::new(StreamerConfig {
        block_frames: 1024,
        blocks_per_clip: 6,
        ..StreamerConfig::default()
    }));
    let streamed = || -> Arc<dyn ClipSource> {
        Arc::new(
            FileClipSource::new(
                Arc::clone(&streamer),
                &path,
                OpenOptions {
                    residency: Residency::Streamed,
                },
            )
            .expect("open"),
        )
    };
    let memory =
        || -> Arc<dyn ClipSource> { Arc::new(MemoryClipSource::new(Arc::clone(&buffer), SR)) };
    let (expected, _) = render_counting(&varied_session([memory(), memory(), memory()]));
    assert!(expected.iter().any(|s| *s != 0.0));
    let (from_stream, timeouts) =
        render_counting(&varied_session([streamed(), streamed(), streamed()]));
    assert_eq!(timeouts, 0);
    assert!(
        from_stream == expected,
        "streamed render differs from the in-memory render"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn streamed_file_clip_delivers_the_file_once_prefetched() {
    let dir = scratch_dir("file-stream");
    let path = dir.join("clip.wav");
    let buffer = signal();
    write_wav(&path, &buffer);
    let streamer = Arc::new(ClipStreamer::new(StreamerConfig::default()));
    let source = FileClipSource::new(
        streamer,
        &path,
        OpenOptions {
            residency: Residency::Streamed,
        },
    )
    .expect("open");
    let mut reader = source.open();
    let mut out = AudioBuffer::new(2, 512);
    let started = Instant::now();
    let mut underran = false;
    loop {
        let status = reader.read(1000, &mut out.view_mut());
        if !status.underrun {
            break;
        }
        underran = true;
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "prefetch did not arrive"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    // After underruns the audio fades in over its first frames, then it is the file exactly.
    let fade = if underran {
        hyperion_engine::clip::UNDERRUN_FADE_FRAMES
    } else {
        0
    };
    for ch in 0..2 {
        let file = &buffer.channel(ch)[1000..1512];
        assert_eq!(out.channel(ch)[fade..], file[fade..]);
        for (i, (got, want)) in out.channel(ch).iter().zip(file).take(fade).enumerate() {
            #[allow(clippy::cast_precision_loss, reason = "frame index below 96")]
            let gain = i as f32 / fade as f32;
            assert!(
                (got - want * gain).abs() < 1e-6,
                "frame {i}: {got} vs {want}"
            );
        }
    }
    assert_eq!(source.open_failures(), 0);
    drop(reader);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn missing_file_is_an_error_and_a_vanished_file_plays_silence() {
    let dir = scratch_dir("file-missing");
    let streamer = Arc::new(ClipStreamer::new(StreamerConfig::default()));
    assert!(
        FileClipSource::new(
            Arc::clone(&streamer),
            dir.join("nope.wav"),
            OpenOptions::default()
        )
        .is_err()
    );
    let path = dir.join("gone.wav");
    write_wav(&path, &signal());
    let open = |residency| {
        FileClipSource::new(Arc::clone(&streamer), &path, OpenOptions { residency }).expect("open")
    };
    let source = open(Residency::Streamed);
    let resident = open(Residency::Resident);
    drop(source.open()); // the reader opened at load time
    drop(resident.open());
    std::fs::remove_file(&path).expect("remove");
    // A resident source plays its decoded audio from memory, file or not.
    let mut kept = resident.open();
    assert_eq!(resident.open_failures(), 0);
    let mut out = AudioBuffer::new(2, 64);
    kept.read(0, &mut out.view_mut());
    assert_eq!(out.channel(0), &signal().channel(0)[..64]);
    // A streamed one asks for no file until its reader is used: the reader of a plan that
    // keeps the running one costs nothing (a mute click waited here for a slow disk).
    drop(source.open());
    assert_eq!(source.open_failures(), 0);
    // Used, it opens the file again, and plays silence without it.
    let mut reader = source.open();
    let mut out = AudioBuffer::new(2, 64);
    assert!(reader.wait_ready(0, 64, Duration::from_secs(10)));
    assert_eq!(source.open_failures(), 1);
    out.channel_mut(0).fill(1.0);
    let status = reader.read(0, &mut out.view_mut());
    assert!(!status.underrun);
    assert!(out.channel(0).iter().all(|s| *s == 0.0));
    let _ = std::fs::remove_dir_all(dir);
}

/// A live engine that plays one streamed clip of a five-second file: on the timeline from
/// `start_beat`, in the file from `offset_seconds`. Returns the engine, its handle and the
/// plan's meters.
fn streamed_engine(
    name: &str,
    start_beat: f64,
    offset_seconds: f64,
) -> (
    hyperion_engine::Engine,
    hyperion_engine::EngineHandle,
    Arc<hyperion_engine::plan::MeterBank>,
) {
    let dir = scratch_dir(name);
    let path = dir.join("long.wav");
    let mut buffer = AudioBuffer::new(2, 240_000);
    for ch in 0..2 {
        for (i, s) in buffer.channel_mut(ch).iter_mut().enumerate() {
            *s = 0.2 + 0.1 * ((i / 1000) % 2) as f32;
        }
    }
    write_wav(&path, &buffer);
    let streamer = Arc::new(ClipStreamer::new(StreamerConfig::default()));
    let source: Arc<dyn ClipSource> = Arc::new(
        FileClipSource::new(
            streamer,
            &path,
            OpenOptions {
                residency: Residency::Streamed,
            },
        )
        .expect("open"),
    );
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "File");
    let mut c = clip(start_beat, 4.0, source);
    c.params.file_offset_seconds = offset_seconds;
    track.audio_clips.push(c);
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));

    let (engine, mut handle) = hyperion_engine::Engine::new(hyperion_engine::EngineConfig {
        sample_rate: SR,
        max_block_frames: 64,
        ..hyperion_engine::EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).expect("send");
    (engine, handle, meters)
}

/// Runs `blocks` blocks of 64 frames, about as slowly as a device would, and returns the
/// left channel.
fn run_paced(engine: &mut hyperion_engine::Engine, blocks: usize) -> Vec<f32> {
    let mut out = AudioBuffer::new(2, 64);
    let mut left = Vec::with_capacity(blocks * 64);
    for _ in 0..blocks {
        engine.run_device_block(
            64,
            hyperion_core::AudioView::empty(),
            out.view_mut(),
            hyperion_audio_io::StreamTime::default(),
        );
        left.extend_from_slice(out.channel(0));
        std::thread::sleep(Duration::from_millis(2));
    }
    left
}

#[test]
fn a_streamed_clip_that_starts_late_in_the_middle_of_its_file_is_ready() {
    // The clip starts on beat 1 (frame 24 000) and reads its file from 2.5 s on.
    let (mut engine, mut handle, meters) = streamed_engine("late-clip", 1.0, 2.5);
    handle
        .transport(hyperion_engine::transport::TransportCommand::Play)
        .expect("play");
    let left = run_paced(&mut engine, 420);
    assert_eq!(meters.clip_underruns(), 0);
    assert!(left[..24_000].iter().all(|s| *s == 0.0));
    // Audible within its first block.
    assert!(left[24_032..24_064].iter().all(|s| s.abs() > 0.01));
}

#[test]
fn a_locate_while_stopped_readies_the_streamed_clip_for_play() {
    let (mut engine, mut handle, meters) = streamed_engine("locate-clip", 0.0, 0.0);
    // Stopped at beat 3 (1.5 s into the file) for a moment, then Play.
    handle
        .transport(hyperion_engine::transport::TransportCommand::LocateBeats(
            3.0,
        ))
        .expect("locate");
    run_paced(&mut engine, 150);
    handle
        .transport(hyperion_engine::transport::TransportCommand::Play)
        .expect("play");
    let left = run_paced(&mut engine, 60);
    assert_eq!(meters.clip_underruns(), 0);
    assert!(left[32..64].iter().all(|s| s.abs() > 0.01));
}

/// As in 1.x: the decoded-sample cache is bounded and least recently used. 2.0 bounds it by bytes
/// (`StreamerConfig::cache_budget_bytes`, here 1 MiB: two 469 KiB samples fit, three do not):
/// a sample opened again is served from the cache, the most recently used one survives a new
/// sample, the cold one is evicted, and a sample still playing is never evicted.
#[test]
fn the_decoded_sample_cache_is_a_bounded_lru() {
    let dir = scratch_dir("sample-cache");
    let paths: Vec<PathBuf> = ["a", "b", "c", "d"]
        .iter()
        .map(|name| {
            let path = dir.join(format!("{name}.wav"));
            write_wav(&path, &signal());
            path
        })
        .collect();
    let size = FRAMES * 2 * 4;
    let budget = 1024 * 1024;
    assert!(2 * size <= budget && 3 * size > budget);
    let streamer = ClipStreamer::new(StreamerConfig {
        cache_budget_bytes: budget,
        ..StreamerConfig::default()
    });
    let resident = OpenOptions {
        residency: Residency::Resident,
    };
    let open = |i: usize| {
        streamer
            .open(&paths[i], resident)
            .expect("open")
            .resident()
            .expect("resident")
    };

    let a = open(0);
    let b = open(1);
    assert_eq!(streamer.cached_bytes(), 2 * size);
    // Opened again: the same decoded audio, not a second decode.
    assert!(
        Arc::ptr_eq(&a, &open(0)),
        "a sample in the cache is decoded again"
    );
    drop((a, b));

    // A is used, then C comes in: the cold B goes, A stays, the cache keeps its bound.
    let a = open(0);
    drop(a);
    let c = open(2);
    assert!(
        streamer.cached_bytes() <= budget,
        "{}",
        streamer.cached_bytes()
    );
    assert_eq!(streamer.cached_bytes(), 2 * size);
    let a = open(0);
    assert!(Arc::ptr_eq(&a, &open(0)));
    assert!(Arc::ptr_eq(&c, &open(2)), "the newest sample was evicted");
    // B was evicted: opening it decodes it again (and evicts the colder of A and C).
    drop(a);
    let b = open(1);
    assert!(streamer.cached_bytes() <= budget);
    assert!(
        Arc::ptr_eq(&c, &open(2)),
        "a sample still in use was evicted"
    );
    assert!(Arc::ptr_eq(&b, &open(1)));

    // Samples in use stay, even over the budget; they go once released and a new one comes.
    let a = open(0);
    assert_eq!(
        streamer.cached_bytes(),
        3 * size,
        "a playing sample was evicted"
    );
    drop((a, b, c));
    let d = open(3);
    assert_eq!(
        streamer.cached_bytes(),
        2 * size,
        "the released samples stayed"
    );
    assert!(Arc::ptr_eq(&d, &open(3)));
    let _ = std::fs::remove_dir_all(dir);
}
