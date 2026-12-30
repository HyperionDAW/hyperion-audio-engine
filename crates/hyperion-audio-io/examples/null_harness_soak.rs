//! Long soak of the null device's callback path under the harness
//! (`hyperion_testkit::soak`): 64 frames at 48 kHz for one hour by default, one null period per
//! harness block on a promoted thread with the RT allocation check on. Periods the harness skips
//! become device xruns, as on a real device. Prints the harness report and exits with code 1
//! unless the run is clean: no deadline miss, no skipped period, no allocation, no timeline gap.
//!
//! ```text
//! cargo build -p hyperion-audio-io --example null_harness_soak
//! <target>/debug/examples/null_harness_soak [seconds=3600] [frames=64] [rate=48000] [--no-promote]
//! ```
//!
//! `--no-promote` leaves the harness thread at normal priority (no MMCSS), for comparing wake
//! latency tails with and without promotion.
//!
//! Run the built executable directly so the cargo lock is not held for an hour. The harness
//! thread spins for the last millisecond before each block, so one core stays busy. The device
//! thread's own pacing is soaked by `examples/null_soak.rs`.
#![allow(clippy::print_stdout, clippy::print_stderr)]

#[path = "../tests/support/soak_engine.rs"]
mod soak_engine;

use std::time::Duration;

use hyperion_audio_io::NullBackend;
use hyperion_testkit::soak::{SoakConfig, run_soak};
use soak_engine::SoakEngine;

hyperion_testkit::install_rt_guard!();

/// The `index`-th positional (non-flag) argument, parsed, or `default`.
fn arg<T: std::str::FromStr>(index: usize, default: T) -> T {
    std::env::args()
        .skip(1)
        .filter(|a| !a.starts_with("--"))
        .nth(index)
        .and_then(|a| a.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let seconds: u64 = arg(0, 3600);
    let frames: u32 = arg(1, 64);
    let rate: u32 = arg(2, 48_000);
    let promote = !std::env::args().any(|a| a == "--no-promote");

    let backend = NullBackend::new().with_channels(2, 2);
    let mut runner =
        match backend.offline_runner(&backend.config(rate, frames), SoakEngine::new(rate)) {
            Ok(runner) => runner,
            Err(err) => {
                eprintln!("cannot open the null device: {err}");
                std::process::exit(2);
            }
        };
    println!(
        "null harness soak: {seconds} s, {frames} frames @ {rate} Hz ({:.3} ms period), {}",
        f64::from(frames) * 1000.0 / f64::from(rate),
        if promote { "promoted" } else { "not promoted" }
    );

    let mut config = SoakConfig::new(f64::from(rate), frames, Duration::from_secs(seconds));
    if !promote {
        config.promote = None;
    }
    let mut last_block: Option<u64> = None;
    let mut errors = 0u64;
    let report = match run_soak(&config, |block| {
        if let Some(last) = last_block
            && block.index > last + 1
        {
            runner.skip(block.index - last - 1);
        }
        last_block = Some(block.index);
        errors += u64::from(runner.run(1).is_err());
    }) {
        Ok(report) => report,
        Err(err) => {
            eprintln!("cannot start the soak thread: {err}");
            std::process::exit(2);
        }
    };

    let engine = runner.callback();
    let stats = runner.stats();
    print!("{report}");
    println!(
        "device: periods={} (engine {}) xruns={} (engine discontinuities {}) skipped={} \
         gaps={} errors={errors} non_finite={} peak={:.4} (level {:.4})",
        stats.periods,
        engine.periods,
        stats.xruns,
        engine.discontinuities,
        stats.skipped_periods,
        engine.gaps,
        stats.non_finite_samples,
        stats.output_peak,
        SoakEngine::LEVEL,
    );
    let checked = report.alloc_violations.is_some();
    if !checked {
        eprintln!("RT allocation check did not run");
    }
    let clean = report.is_clean()
        && checked
        && engine.gaps == 0
        && errors == 0
        && stats.non_finite_samples == 0;
    println!("result: {}", if clean { "CLEAN" } else { "NOT CLEAN" });
    if !clean {
        std::process::exit(1);
    }
}
