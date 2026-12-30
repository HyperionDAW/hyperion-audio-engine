//! Plays a sine into the null device (nothing reaches the speakers) and prints device statistics.
//!
//! ```text
//! cargo run -p hyperion-audio-io --example null_play -- [seconds=5] [frames=64] [rate=48000]
//! ```
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::f32::consts::TAU;
use std::time::{Duration, Instant};

use hyperion_audio_io::{AudioIo, AudioStream, CallbackFn, NullBackend, StreamEvent};

fn arg<T: std::str::FromStr>(index: usize, default: T) -> T {
    std::env::args()
        .nth(index)
        .and_then(|a| a.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let seconds: f64 = arg(1, 5.0);
    let frames: u32 = arg(2, 64);
    let rate: u32 = arg(3, 48_000);

    let backend = NullBackend::new();
    let config = backend.config(rate, frames);
    let mut phase = 0.0f32;
    let step = 440.0 * TAU / rate as f32;
    let callback = CallbackFn(move |io: &mut AudioIo<'_>| {
        for i in 0..io.frames as usize {
            let sample = phase.sin() * 0.01;
            phase = (phase + step) % TAU;
            for ch in 0..io.output.num_channels() {
                io.output.channel_mut(ch)[i] = sample;
            }
        }
    });
    let events = Box::new(|event: StreamEvent| eprintln!("event: {event:?}"));
    let mut stream = match backend.open(&config, Box::new(callback), events) {
        Ok(stream) => stream,
        Err(err) => {
            eprintln!("cannot open the null device: {err}");
            std::process::exit(1);
        }
    };
    println!(
        "null device: {} Hz, {} frames ({:.3} ms), latency in/out {}/{} frames",
        stream.info().sample_rate,
        stream.info().buffer_frames,
        f64::from(frames) * 1000.0 / f64::from(rate),
        stream.info().input_latency_frames,
        stream.info().output_latency_frames
    );
    let wall = Instant::now();
    if let Err(err) = stream.start() {
        eprintln!("cannot start: {err}");
        std::process::exit(1);
    }
    std::thread::sleep(Duration::from_millis(50));
    println!(
        "device thread promoted: {}",
        stream.handle().is_thread_promoted()
    );
    std::thread::sleep(Duration::from_secs_f64(seconds));
    let _ = stream.stop();
    let elapsed = wall.elapsed().as_secs_f64();
    let stats = stream.stats();
    println!(
        "{:.2} s: periods={} (expected {:.0}) xruns={} deadline_misses={} skipped={} \
         max_callback={:.1}us max_wake_late={:.1}us dsp_load={:.4} peak={:.4}",
        elapsed,
        stats.periods,
        elapsed * f64::from(rate) / f64::from(frames),
        stats.xruns,
        stats.deadline_misses,
        stats.skipped_periods,
        stats.max_callback_ns as f64 / 1000.0,
        stats.max_wake_late_ns as f64 / 1000.0,
        stats.dsp_load,
        stats.output_peak
    );
}
