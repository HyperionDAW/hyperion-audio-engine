//! Stress run of streamed clips at small blocks: a clip that starts late, in the middle of
//! its file, must come up and stay up in every run (one run in thirty was seen
//! to stay silent).
#![allow(
    clippy::expect_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "test helpers"
)]

use crate::support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use hyperion_audio_file::{
    AudioEncoder, ClipStreamer, Dither, EncoderConfig, FileFormat, Metadata, OpenOptions,
    Residency, SampleEncoding, StreamerConfig, WavEncoder,
};
use hyperion_core::AudioBuffer;
use hyperion_engine::SessionCompiler;
use hyperion_engine::clip::FileClipSource;
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::session::{ClipSource, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind};
use support::{SR, clip, tempo};

const BLOCK: usize = 32;
/// The longest a run waits for the disk threads to start.
const DISK_START: Duration = Duration::from_secs(10);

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

/// Twelve seconds of stereo audio that is never silent, as a 32-bit float WAV.
fn write_long_wav(path: &Path) {
    let mut buffer = AudioBuffer::new(2, 576_000);
    for ch in 0..2 {
        for (i, s) in buffer.channel_mut(ch).iter_mut().enumerate() {
            *s = 0.2 + 0.1 * ((i / 1000) % 2) as f32;
        }
    }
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

/// What one run saw.
struct Run {
    underruns: u64,
    /// Frames from the clip's start to its first audible frame (`None`: it never sounded).
    late: Option<usize>,
    /// The clip's last 200 ms were silent.
    silent_tail: bool,
    max_load_micros: u64,
    loads: u64,
    open_failures: u64,
    /// Disk threads that had started when the run began, and how long the run waited for them.
    disk_threads: usize,
    disk_start_micros: u64,
    /// Times a disk thread found every clip with missing blocks held by another disk thread.
    held_waits: u64,
    /// Frames the Play waited for the clip under the playhead, and whether it gave up
    /// waiting (`PLAY_SOURCE_WAIT_SECONDS`).
    play_wait_frames: u64,
    play_wait_timed_out: bool,
    /// How the disk threads were scheduled: (MMCSS registered, OS priority) of each.
    disk_priorities: Vec<(bool, Option<i32>)>,
}

/// Plays one streamed clip that starts at `start_beat` and reads its file from
/// `offset_seconds`, for `seconds` of 32-frame blocks at the pace of a device.
///
/// The run begins once the streamer's disk threads have started (at most `DISK_START` later):
/// an application starts them long before the first play, and a disk thread that has not
/// been scheduled yet says nothing about streaming.
fn run(path: &Path, start_beat: f64, offset_seconds: f64, seconds: f64) -> Run {
    let streamer = Arc::new(ClipStreamer::new(StreamerConfig::default()));
    let created = Instant::now();
    streamer.wait_started(DISK_START);
    let disk_threads = streamer.disk_report().threads.len();
    let disk_start_micros = u64::try_from(created.elapsed().as_micros()).unwrap_or(u64::MAX);
    let file = Arc::new(
        FileClipSource::new(
            Arc::clone(&streamer),
            path,
            OpenOptions {
                residency: Residency::Streamed,
            },
        )
        .expect("open"),
    );
    let source: Arc<dyn ClipSource> = Arc::clone(&file) as Arc<dyn ClipSource>;
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "File");
    let mut c = clip(start_beat, 2.0, source);
    c.params.file_offset_seconds = offset_seconds;
    track.audio_clips.push(c);
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));

    let (mut engine, mut handle) = hyperion_engine::Engine::new(hyperion_engine::EngineConfig {
        sample_rate: SR,
        max_block_frames: u32::try_from(BLOCK).expect("block"),
        ..hyperion_engine::EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).expect("send");
    handle
        .transport(hyperion_engine::transport::TransportCommand::Play)
        .expect("play");

    let blocks = (seconds * SR / BLOCK as f64) as usize;
    let block_time = Duration::from_secs_f64(BLOCK as f64 / SR);
    let mut out = AudioBuffer::new(2, BLOCK);
    let mut left = Vec::with_capacity(blocks * BLOCK);
    let began = Instant::now();
    for b in 0..blocks {
        engine.run_device_block(
            u32::try_from(BLOCK).expect("block"),
            hyperion_core::AudioView::empty(),
            out.view_mut(),
            hyperion_audio_io::StreamTime::default(),
        );
        left.extend_from_slice(out.channel(0));
        // Never ahead of a device's clock (behind it after a long sleep, like a late callback).
        let due = began + block_time * u32::try_from(b + 1).expect("block count");
        while Instant::now() < due {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    // Two beats at 120 bpm from `start_beat`; the timeline began when the Play stopped
    // waiting for the clip under the playhead.
    let shared = handle.shared();
    let play_wait_frames = shared.play_wait_frames.load(Ordering::Relaxed);
    let play_wait_timed_out = shared.play_wait_timeouts.load(Ordering::Relaxed) > 0;
    let first = (start_beat * 0.5 * SR) as usize + play_wait_frames as usize;
    let last = (first + 48_000).min(left.len());
    let late = left[first..last].iter().position(|s| s.abs() > 0.01);
    let silent_tail = left[last - 9_600..last].iter().all(|s| s.abs() <= 0.01);
    let report = streamer.disk_report();
    Run {
        underruns: meters.clip_underruns(),
        late,
        silent_tail,
        max_load_micros: report.max_load_micros,
        loads: report.loads,
        open_failures: file.open_failures(),
        disk_threads,
        disk_start_micros,
        held_waits: report.held_waits,
        play_wait_frames,
        play_wait_timed_out,
        disk_priorities: report
            .threads
            .iter()
            .map(|t| (t.mmcss_registered, t.os_priority))
            .collect(),
    }
}

#[allow(clippy::print_stderr, reason = "the report is the output")]
fn report(label: &str, runs: &[Run]) {
    let with_underruns = runs.iter().filter(|r| r.underruns > 0).count();
    let most_underruns = runs.iter().map(|r| r.underruns).max().unwrap_or(0);
    let never = runs.iter().filter(|r| r.late.is_none()).count();
    let silent_tails = runs.iter().filter(|r| r.silent_tail).count();
    let mut late: Vec<usize> = runs.iter().filter_map(|r| r.late).collect();
    late.sort_unstable();
    let at = |p: usize| late.get(late.len().saturating_sub(1) * p / 100).copied();
    let mut waited: Vec<u64> = runs.iter().map(|r| r.play_wait_frames).collect();
    waited.sort_unstable();
    let waited_ms = |p: usize| {
        let frames = waited[waited.len().saturating_sub(1) * p / 100];
        frames as f64 * 1000.0 / SR
    };
    eprintln!(
        "{label}: {} runs of {BLOCK}-frame blocks ({} profile)\n  \
         runs with clip underruns: {with_underruns} (most in one run: {most_underruns})\n  \
         first audible frame after the clip's start: p50 {:?}, p99 {:?}, max {:?}\n  \
         Play waited for the clip: p50 {:.2} ms, p90 {:.2} ms, p99 {:.2} ms, max {:.2} ms; \
         runs that waited: {}, that gave up waiting: {}\n  \
         never audible: {never}; silent in the clip's last 200 ms: {silent_tails}\n  \
         slowest block load: {} us; readers that failed to open: {}\n  \
         disk thread start: slowest {} us, over 100 ms in {} runs, not all started in {} runs",
        runs.len(),
        if cfg!(debug_assertions) {
            "dev"
        } else {
            "release"
        },
        at(50),
        at(99),
        at(100),
        waited_ms(50),
        waited_ms(90),
        waited_ms(99),
        waited_ms(100),
        runs.iter().filter(|r| r.play_wait_frames > 0).count(),
        runs.iter().filter(|r| r.play_wait_timed_out).count(),
        runs.iter().map(|r| r.max_load_micros).max().unwrap_or(0),
        runs.iter().map(|r| r.open_failures).sum::<u64>(),
        runs.iter().map(|r| r.disk_start_micros).max().unwrap_or(0),
        runs.iter()
            .filter(|r| r.disk_start_micros > 100_000)
            .count(),
        runs.iter().filter(|r| r.disk_threads < 2).count(),
    );
    for (i, r) in runs.iter().enumerate() {
        if r.silent_tail || r.late.is_none() {
            eprintln!(
                "  run {i}: late {:?}, underruns {}, block loads {}, slowest load {} us, \
                 open failures {}, disk threads {} after {} us, held waits {}, \
                 disk thread (MMCSS, priority) {:?}",
                r.late,
                r.underruns,
                r.loads,
                r.max_load_micros,
                r.open_failures,
                r.disk_threads,
                r.disk_start_micros,
                r.held_waits,
                r.disk_priorities
            );
        }
    }
}

#[test]
#[ignore = "stress: about four minutes of paced 32-frame runs; report and no silent run"]
fn stress_streamed_clips_come_up_and_stay_up() {
    let dir = scratch_dir("stream-stress");
    let path = dir.join("long.wav");
    write_long_wav(&path);

    // The clip starts on beat 1 (half a second in), from somewhere in the middle of its file.
    let late: Vec<Run> = (0..120)
        .map(|i| run(&path, 1.0, 1.0 + f64::from(i % 9), 1.5))
        .collect();
    report("late clip from the middle of its file", &late);
    // Play in the very first block, the clip under the playhead: nothing could be read ahead.
    let cold: Vec<Run> = (0..120)
        .map(|i| run(&path, 0.0, 1.0 + f64::from(i % 9), 0.4))
        .collect();
    report("clip under the playhead at the first block", &cold);
    let _ = std::fs::remove_dir_all(&dir);

    for runs in [&late, &cold] {
        assert!(runs.iter().all(|r| r.late.is_some() && !r.silent_tail));
    }
    // A clip under the playhead holds the Play back until its first block is there: no
    // underrun unless the wait gave up, and audible as early as a clip that was read ahead.
    assert!(
        cold.iter().all(|r| r.play_wait_timed_out
            || (r.underruns == 0 && r.late.is_some_and(|frames| frames < 16)))
    );
    // With the look-ahead hint a clip that starts later than the look-ahead is on time: no
    // underrun, and audible within the first frames of its 3 ms safety ramp.
    assert!(
        late.iter()
            .all(|r| r.underruns == 0 && r.late.is_some_and(|frames| frames < 16))
    );
}
