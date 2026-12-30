//! Real-time soak of a full session on the null device (hyperion-audio-io `NullBackend`):
//! 100 tracks (80 audio with clips, automation, inserts and sends; 20 instruments with MIDI)
//! looping, 64 frames at 48 kHz by default. Reports deadline misses and the engine load
//! (callback time / period) and exits with code 1 if a deadline was missed.
//!
//! ```text
//! cargo build -p hyperion-engine --example session_soak
//! target/debug/examples/session_soak [seconds=60] [frames=64] [rate=48000] [tracks=100] [workers=0]
//! ```
//!
//! `workers` helper threads (promoted like the audio thread) process independent tracks in
//! parallel; 0 runs the whole mix on the callback thread.
//!
//! Run the built executable directly so the cargo lock is not held during the soak.
#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "command-line report"
)]

#[path = "../tests/support/mod.rs"]
mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use hyperion_audio_io::{AudioStream, NullBackend, StreamEvent};
use hyperion_core::{ProcessMode, TimeSignature};
use hyperion_engine::plan::{ParallelConfig, PlanConfig, WorkerPool};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, SessionCompiler, TempoMap};
use hyperion_rt::pool::{RtWorkerPool, RtWorkerPoolConfig};

fn arg<T: std::str::FromStr>(index: usize, default: T) -> T {
    std::env::args()
        .nth(index)
        .and_then(|a| a.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let seconds: u64 = arg(1, 60);
    let frames: u32 = arg(2, 64);
    let rate: u32 = arg(3, 48_000);
    let tracks: usize = arg(4, 100).max(1);
    let workers: usize = arg(5, 0);
    let instruments = tracks / 5;
    let audio = tracks - instruments;

    let config = EngineConfig {
        sample_rate: f64::from(rate),
        max_block_frames: frames,
        mode: ProcessMode::Realtime,
        ..EngineConfig::default()
    };
    let tempo = TempoMap::constant(f64::from(rate), 120.0, TimeSignature::COMMON);
    let desc = support::session(audio, instruments);
    let mut compiler = SessionCompiler::new();
    if workers > 0 {
        let pool = RtWorkerPool::new(RtWorkerPoolConfig {
            workers,
            name: "soak-worker".to_owned(),
            ..RtWorkerPoolConfig::default()
        });
        match pool {
            Ok(pool) => {
                let pool: Arc<dyn WorkerPool> = Arc::new(pool);
                compiler.set_worker_pool(Some(pool), ParallelConfig::new(f64::from(rate)));
            }
            Err(err) => {
                eprintln!("cannot start {workers} workers: {err}");
                std::process::exit(2);
            }
        }
    }
    let plan = match compiler.compile(&desc, &tempo, &PlanConfig::for_engine(&config)) {
        Ok(plan) => plan,
        Err(err) => {
            eprintln!("cannot compile the session: {err}");
            std::process::exit(2);
        }
    };
    let (engine, mut handle) = Engine::new(config);
    let setup = handle
        .send_session(&mut compiler, plan)
        .and_then(|()| {
            handle.transport(TransportCommand::SetLoop {
                start_beats: 0.0,
                end_beats: 16.0,
            })
        })
        .and_then(|()| handle.transport(TransportCommand::SetLoopEnabled(true)))
        .and_then(|()| handle.transport(TransportCommand::Play));
    if let Err(err) = setup {
        eprintln!("cannot queue the session: {err:?}");
        std::process::exit(2);
    }

    let backend = NullBackend::new();
    let stream_config = backend.config(rate, frames);
    let events = Box::new(|event: StreamEvent| eprintln!("event: {event:?}"));
    let mut stream = match backend.open(&stream_config, Box::new(engine), events) {
        Ok(stream) => stream,
        Err(err) => {
            eprintln!("cannot open the null device: {err}");
            std::process::exit(2);
        }
    };
    let period_ms = f64::from(frames) * 1000.0 / f64::from(rate);
    println!(
        "session soak: {tracks} tracks ({audio} audio, {instruments} instrument), {seconds} s, \
         {frames} frames @ {rate} Hz ({period_ms:.3} ms period), {workers} workers"
    );
    if let Err(err) = stream.start() {
        eprintln!("cannot start: {err}");
        std::process::exit(2);
    }
    let wall = Instant::now();
    let mut blocks = 0u64;
    let mut load_sum = 0.0f64;
    let mut load_max = 0.0f32;
    let mut loads: Vec<f32> = Vec::new();
    let mut overruns = 0u64;
    let mut next_report = 10u64;
    while wall.elapsed() < Duration::from_secs(seconds) {
        std::thread::sleep(Duration::from_millis(200));
        handle.drain_telemetry(|t| {
            blocks += 1;
            load_sum += f64::from(t.load);
            load_max = load_max.max(t.load);
            loads.push(t.load);
            overruns = t.overruns;
        });
        if wall.elapsed().as_secs() >= next_report {
            next_report += 10;
            let s = stream.stats();
            println!(
                "t={:>5.0}s periods={} deadline_misses={} xruns={} skipped={} \
                 max_callback={:.1}us engine_load mean={:.3} max={:.3}",
                wall.elapsed().as_secs_f64(),
                s.periods,
                s.deadline_misses,
                s.xruns,
                s.skipped_periods,
                s.max_callback_ns as f64 / 1000.0,
                load_sum / blocks.max(1) as f64,
                load_max,
            );
        }
    }
    let _ = stream.stop();
    let s = stream.stats();
    loads.sort_by(f32::total_cmp);
    let pct = |q: f64| {
        let i = ((loads.len().saturating_sub(1)) as f64 * q).round() as usize;
        loads.get(i).copied().unwrap_or(0.0)
    };
    println!(
        "done: periods={} deadline_misses={} xruns={} skipped={} non_finite={} \
         max_callback={:.1}us ({:.1}% of period) telemetry_overruns={}",
        s.periods,
        s.deadline_misses,
        s.xruns,
        s.skipped_periods,
        s.non_finite_samples,
        s.max_callback_ns as f64 / 1000.0,
        s.max_callback_ns as f64 / 1e4 / period_ms,
        overruns,
    );
    println!(
        "engine load (callback time / period) over {} blocks: mean={:.4} p50={:.4} p99={:.4} \
         p99.9={:.4} max={:.4}",
        loads.len(),
        load_sum / blocks.max(1) as f64,
        pct(0.5),
        pct(0.99),
        pct(0.999),
        load_max,
    );
    if s.deadline_misses > 0 || s.skipped_periods > 0 {
        std::process::exit(1);
    }
}
