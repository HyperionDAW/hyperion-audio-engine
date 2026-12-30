//! RT-safety and streaming stress of `ClipReader`.
//!
//! * `reads_are_allocation_free`: resident and streamed `read`/`hint` run under the testkit RT
//!   allocation guard.
//! * `hundred_clips_random_seeks`: 100 streamed clips are played block by block with random
//!   playhead jumps and loop wraps while disk threads feed them; read latency percentiles and the
//!   number of underruns are measured and printed (`--nocapture`). The pass/fail check uses the
//!   99.9th percentile: a wall-clock maximum over 300 000 calls measures OS preemption on a loaded,
//!   shared machine, not the (lock-free) read path.
//! * `perf_stream_read_max_latency` (ignored by default): same run with a strict bound on the
//!   single slowest call, for quiet-machine performance runs:
//!   `cargo test -p hyperion-audio-file --test stream_stress -- --ignored --nocapture`.
#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::print_stderr
)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use hyperion_audio_file::{
    AudioEncoder, ClipStreamer, Dither, EncoderConfig, FileFormat, LoopRegion, Metadata,
    OpenOptions, Residency, SampleEncoding, StreamerConfig, WavEncoder,
};
use hyperion_core::AudioBuffer;

hyperion_testkit::install_rt_guard!();

/// CPU burners at below-normal priority (one per core): the machine is saturated, but not
/// against the higher-priority threads under test, as a busy desktop would be.
struct Burners {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Burners {
    fn start() -> Self {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cores = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
        let threads = (0..cores)
            .map(|_| {
                let stop = std::sync::Arc::clone(&stop);
                std::thread::spawn(move || {
                    lower_priority();
                    let mut x = 1.0f64;
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        for _ in 0..10_000 {
                            x = (x * 1.000_001).sin().abs() + 1.0;
                        }
                        std::hint::black_box(x);
                    }
                })
            })
            .collect();
        Self { stop, threads }
    }
}

impl Drop for Burners {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[cfg(windows)]
fn lower_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    // SAFETY: plain Win32 call on the calling thread's pseudo handle.
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

#[cfg(not(windows))]
fn lower_priority() {}

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_wav(path: &std::path::Path, frames: usize, seed: usize) {
    let mut sig = AudioBuffer::new(2, frames);
    for ch in 0..2 {
        for (i, s) in sig.channel_mut(ch).iter_mut().enumerate() {
            *s = ((i * 13 + seed * 977 + ch * 31) % 4096) as f32 / 4096.0 - 0.5;
        }
    }
    let cfg = EncoderConfig {
        format: FileFormat::Wav,
        sample_rate: 48_000,
        channels: 2,
        encoding: SampleEncoding::Int { bits: 16 },
        quality: None,
        dither: Dither::None,
        metadata: Metadata::default(),
    };
    let mut enc = WavEncoder::create(path, &cfg).unwrap();
    enc.write(&sig.view()).unwrap();
    Box::new(enc).finish().unwrap();
}

fn temp_dir(name: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("hyperion_stress_{}_{name}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

#[test]
fn reads_are_allocation_free() {
    let dir = temp_dir("rt");
    let wav = dir.0.join("a.wav");
    make_wav(&wav, 200_000, 1);
    let streamer = ClipStreamer::new(StreamerConfig {
        block_frames: 4096,
        resident_max_bytes: 0,
        ..StreamerConfig::default()
    });
    let mut streamed = streamer
        .open(
            &wav,
            OpenOptions {
                residency: Residency::Streamed,
            },
        )
        .unwrap();
    let mut resident = streamer
        .open(
            &wav,
            OpenOptions {
                residency: Residency::Resident,
            },
        )
        .unwrap();
    let mut buf = AudioBuffer::new(2, 480);
    // Warm up so the first blocks are loaded.
    let deadline = Instant::now() + Duration::from_secs(10);
    while streamed.read(0, &mut buf.view_mut()).underrun {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    hyperion_testkit::rt::assert_rt_safe(|| {
        let region = Some(LoopRegion {
            start: 100,
            end: 9_000,
        });
        for i in 0..200i64 {
            streamed.hint((i * 480) as u64, 1.0, region);
            let _ = streamed.is_ready(i * 480 - 100, 480);
            let _ = resident.is_ready(i * 480 - 100, 480);
            let _ = streamed.read(i * 480 - 100, &mut buf.view_mut());
            let _ = resident.read(i * 480 - 100, &mut buf.view_mut());
        }
        // Underrun path (far jump) must not allocate either.
        let _ = streamed.read(150_000, &mut buf.view_mut());
    });
}

/// Latency and underrun statistics of one stress run.
struct Stats {
    latencies: Vec<Duration>,
    total_reads: u64,
    underruns: u64,
}

fn run_stress(load: bool, blocks: usize) -> Stats {
    let _burners = load.then(Burners::start);
    const CLIPS: usize = 100;
    const BLOCK: usize = 480;
    let dir = temp_dir("100");
    let mut paths = Vec::new();
    for i in 0..CLIPS {
        let p = dir.0.join(format!("clip{i}.wav"));
        make_wav(&p, 48_000 * 12, i);
        paths.push(p);
    }
    let streamer = ClipStreamer::new(StreamerConfig {
        resident_max_bytes: 0, // force streaming
        ..StreamerConfig::default()
    });
    let mut readers: Vec<_> = paths
        .iter()
        .map(|p| {
            streamer
                .open(
                    p,
                    OpenOptions {
                        residency: Residency::Streamed,
                    },
                )
                .unwrap()
        })
        .collect();
    let mut pos: Vec<i64> = vec![0; CLIPS];
    let mut seed = 0x1234_5678_9ABC_DEF0_u64;
    let mut rand = move || {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) as usize
    };
    let mut buf = AudioBuffer::new(2, BLOCK);
    let (mut max_read, mut total_reads, mut underruns, mut jump_underruns) =
        (Duration::ZERO, 0u64, 0u64, 0u64);
    let mut latencies: Vec<Duration> = Vec::with_capacity(CLIPS * blocks);
    // Reads left in the refill window after a locate (two blocks of audio, 2 x 16384 / 480 reads: the playhead block, then the next).
    let mut since_jump = [u32::MAX; CLIPS];
    let start = Instant::now();
    for block in 0..blocks {
        for (i, r) in readers.iter_mut().enumerate() {
            // ~0.5 % of the clips jump to a random place each block (user seeking / locating).
            if rand() % 200 == 0 {
                pos[i] = (rand() % (48_000 * 11)) as i64;
                since_jump[i] = 0;
            }
            let t = Instant::now();
            let st = r.read(pos[i], &mut buf.view_mut());
            let dt = t.elapsed();
            max_read = max_read.max(dt);
            latencies.push(dt);
            total_reads += 1;
            if st.underrun {
                if since_jump[i] < 80 {
                    jump_underruns += 1;
                } else {
                    underruns += 1;
                }
            }
            since_jump[i] = since_jump[i].saturating_add(1);
            pos[i] += BLOCK as i64;
            if pos[i] > 48_000 * 12 {
                pos[i] = 0;
                since_jump[i] = 0;
            }
        }
        // Pace roughly at real time / 5 so the machine stays usable.
        let due = Duration::from_micros(2_000) * u32::try_from(block + 1).unwrap();
        if let Some(sleep) = due.checked_sub(start.elapsed()) {
            std::thread::sleep(sleep);
        }
    }
    let missed: u64 = readers
        .iter()
        .map(hyperion_audio_file::ClipReader::missed_reads)
        .sum();
    let max = latencies.iter().max().copied().unwrap_or_default();
    eprintln!(
        "stress: {CLIPS} clips, {total_reads} reads, read() max {max:?} (printed, never asserted),          underruns after jumps {jump_underruns}, steady-state underruns {underruns}, counted          missed_reads {missed}"
    );
    let disk = streamer.disk_report();
    eprintln!("disk threads: {disk:?}");
    assert_eq!(missed, underruns + jump_underruns);
    Stats {
        latencies,
        total_reads,
        underruns,
    }
}

#[test]
fn hundred_clips_random_seeks() {
    // Three sub-runs (10 s of audio each at 5x real time) with every core saturated by
    // below-normal burners. Latency is judged on all reads together; underruns on the median
    // sub-run, so a single sub-run starved by an unrelated machine-wide spike (other builds at
    // 100 % CPU) does not fail the gate, while a real regression hits all three. Every sub-run's
    // numbers and the disk threads' scheduling report are printed (`--nocapture`).
    let mut latencies: Vec<Duration> = Vec::new();
    let mut ratios: Vec<(u64, u64)> = Vec::new();
    for run in 0..3 {
        let s = run_stress(true, 1000);
        eprintln!(
            "sub-run {run}: steady-state underruns {}/{}",
            s.underruns, s.total_reads
        );
        ratios.push((s.underruns, s.total_reads));
        latencies.extend(s.latencies);
    }
    // No waiting: 99.9 % of the calls stay far below a 10 ms audio period, and slow calls
    // (OS preemption on a shared machine) stay rare. See crates/hyperion-testkit/docs/timing.md.
    hyperion_testkit::timing::assert_percentile(&latencies, 99.9, Duration::from_millis(5));
    hyperion_testkit::timing::assert_count_above(
        &latencies,
        Duration::from_millis(5),
        latencies.len() / 500,
    );
    // Sequential playback must be prefetched; only locates (and the refill window right after
    // one) may underrun. Measured with every core saturated: 0..1 per 100 000 reads (before the
    // disk threads ran at MMCSS "Audio" priority: 5.6 %). The bound is 0.01 % (the old bound was
    // 1 %), on the median sub-run.
    let bound = |reads: u64| reads / 10_000;
    for (run, (u, reads)) in ratios.iter().enumerate() {
        if *u > bound(*reads) {
            eprintln!(
                "WARNING: starved sub-run {run}: steady-state underruns {u}/{reads} (bound {}); \
                 see the disk threads report above",
                bound(*reads)
            );
        }
    }
    // HYP_STRICT_STRESS=1 (idle machine, release runs): every sub-run must be within the
    // bound, a single starved one fails. Otherwise the median decides, so unrelated machine-wide
    // spikes do not turn a shared gate red (the warnings above keep them visible).
    if std::env::var_os("HYP_STRICT_STRESS").is_some_and(|v| v != "0") {
        for (run, (u, reads)) in ratios.iter().enumerate() {
            assert!(
                *u <= bound(*reads),
                "strict: sub-run {run} starved: {u}/{reads} underruns (bound {})",
                bound(*reads)
            );
        }
    }
    let mut sorted = ratios.clone();
    sorted.sort_unstable_by_key(|(u, _)| *u);
    let (median, reads) = sorted[1];
    assert!(
        median <= bound(reads),
        "median steady-state underruns {median}/{reads} (sub-runs {ratios:?})"
    );
}

#[test]
#[ignore = "perf: slowest single ClipReader::read over 300000 calls; run on a quiet machine"]
fn perf_stream_read_max_latency() {
    let s = run_stress(false, 3000);
    let max = s.latencies.iter().max().copied().unwrap_or_default();
    assert!(max < Duration::from_millis(5), "slowest read {max:?}");
}
