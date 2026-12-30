//! Long soak of the real-time null device: 64 frames at 48 kHz for one hour by default.
//! Prints a report every `report` seconds and exits with code 1 if any deadline was missed.
//!
//! ```text
//! cargo build -p hyperion-audio-io --example null_soak
//! <target>/debug/examples/null_soak [seconds=3600] [frames=64] [rate=48000] [report=60]
//! ```
//!
//! Run the built executable directly (at a low priority on a busy machine) so the
//! cargo lock is not held for an hour. The device thread is promoted through `hyperion-rt` (MMCSS
//! "Pro Audio" on Windows), but a loaded machine still shows OS stalls as skipped periods.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use hyperion_audio_io::{AudioIo, AudioStream, CallbackFn, NullBackend, StreamEvent};

fn arg<T: std::str::FromStr>(index: usize, default: T) -> T {
    std::env::args()
        .nth(index)
        .and_then(|a| a.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let seconds: u64 = arg(1, 3600);
    let frames: u32 = arg(2, 64);
    let rate: u32 = arg(3, 48_000);
    let report: u64 = arg(4, 60).max(1);

    let backend = NullBackend::new();
    let config = backend.config(rate, frames);
    let gaps = Arc::new(AtomicU64::new(0));
    let cb_gaps = Arc::clone(&gaps);
    let mut next = 0u64;
    // A light, allocation-free callback: continuity check plus a short DSP-like loop.
    let callback = CallbackFn(move |io: &mut AudioIo<'_>| {
        if io.time.sample_position != next {
            cb_gaps.fetch_add(1, Ordering::Relaxed);
        }
        next = io.time.sample_position + u64::from(io.frames);
        let mut acc = 0.0f32;
        for (i, s) in io.input.channel(0).iter().enumerate() {
            acc += s * i as f32;
        }
        std::hint::black_box(acc);
        io.output.clear();
    });
    let events = Box::new(|event: StreamEvent| eprintln!("event: {event:?}"));
    let mut stream = match backend.open(&config, Box::new(callback), events) {
        Ok(stream) => stream,
        Err(err) => {
            eprintln!("cannot open the null device: {err}");
            std::process::exit(2);
        }
    };
    println!(
        "null soak: {seconds} s, {frames} frames @ {rate} Hz ({:.3} ms period)",
        f64::from(frames) * 1000.0 / f64::from(rate)
    );
    let wall = Instant::now();
    if let Err(err) = stream.start() {
        eprintln!("cannot start: {err}");
        std::process::exit(2);
    }
    std::thread::sleep(Duration::from_millis(50));
    println!(
        "device thread promoted: {}",
        stream.handle().is_thread_promoted()
    );
    let mut elapsed = 0;
    while elapsed < seconds {
        let chunk = report.min(seconds - elapsed);
        std::thread::sleep(Duration::from_secs(chunk));
        elapsed += chunk;
        let s = stream.stats();
        println!(
            "t={:>6.0}s periods={} xruns={} deadline_misses={} skipped={} gaps={} \
             max_callback={:.1}us max_wake_late={:.1}us dsp_load={:.4}",
            wall.elapsed().as_secs_f64(),
            s.periods,
            s.xruns,
            s.deadline_misses,
            s.skipped_periods,
            gaps.load(Ordering::Relaxed),
            s.max_callback_ns as f64 / 1000.0,
            s.max_wake_late_ns as f64 / 1000.0,
            s.dsp_load
        );
    }
    let _ = stream.stop();
    let s = stream.stats();
    let audio_s = s.frames as f64 / f64::from(rate);
    let wall_s = wall.elapsed().as_secs_f64();
    println!(
        "done: audio/wall = {:.5}, deadline_misses={}, skipped={}",
        audio_s / wall_s,
        s.deadline_misses,
        s.skipped_periods
    );
    if s.deadline_misses > 0 || s.skipped_periods > 0 {
        std::process::exit(1);
    }
}
