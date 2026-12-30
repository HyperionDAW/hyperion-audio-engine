//! The null device's callback path under the soak harness ([`hyperion_testkit::soak`]):
//! one null period per harness block, 64 frames at 48 kHz, on a promoted thread inside the RT
//! allocation check. Periods the harness skips become device xruns
//! ([`OfflineRunner::skip`](hyperion_audio_io::OfflineRunner::skip)), so the engine sees the
//! timeline a device would give it. The one-hour run is `examples/null_harness_soak.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/soak_engine.rs"]
mod soak_engine;

use std::time::Duration;

use hyperion_audio_io::NullBackend;
use hyperion_rt::HostTime;
use hyperion_testkit::soak::{SoakConfig, run_soak};
use hyperion_testkit::timing;
use soak_engine::SoakEngine;

hyperion_testkit::install_rt_guard!();

const RATE: u32 = 48_000;
const FRAMES: u32 = 64;

#[test]
fn null_callback_path_64_frames_48k_harness_soak() {
    let backend = NullBackend::new().with_channels(2, 2);
    let mut runner = backend
        .offline_runner(&backend.config(RATE, FRAMES), SoakEngine::new(RATE))
        .unwrap();
    let config = SoakConfig::new(f64::from(RATE), FRAMES, Duration::from_secs(3));
    // Per-block samples, allocated up front (pushing within capacity does not allocate).
    let capacity = 4096;
    let mut callback_ns: Vec<i64> = Vec::with_capacity(capacity);
    let mut past_deadline_ns: Vec<i64> = Vec::with_capacity(capacity);
    let mut last_block: Option<u64> = None;
    let mut errors = 0u64;
    let report = run_soak(&config, |block| {
        if let Some(last) = last_block
            && block.index > last + 1
        {
            runner.skip(block.index - last - 1);
        }
        last_block = Some(block.index);
        let start = HostTime::now();
        errors += u64::from(runner.run(1).is_err());
        let end = HostTime::now();
        if callback_ns.len() < capacity {
            callback_ns.push(end.nanos_since(start));
            past_deadline_ns.push(end.nanos_since(block.deadline));
        }
    })
    .unwrap();

    let engine = runner.callback();
    let stats = runner.stats();
    // Strict: nothing allocates on the callback path, the timeline is consistent and every
    // period produced finite output at the expected level.
    let violations = report.alloc_violations.expect("guard installed, check on");
    assert!(violations.is_clean(), "{report}");
    assert_eq!(errors, 0);
    assert_eq!(engine.gaps, 0, "position jump without discontinuity");
    assert_eq!(engine.periods, stats.periods);
    assert_eq!(engine.discontinuities, stats.xruns);
    assert!(stats.skipped_periods >= report.skipped_periods);
    assert_eq!(stats.non_finite_samples, 0);
    assert!(
        stats.output_peak <= SoakEngine::LEVEL && stats.output_peak > 0.9 * SoakEngine::LEVEL,
        "{}",
        stats.output_peak
    );
    let measured = config
        .duration
        .as_nanos()
        .div_ceil(config.period().as_nanos());
    assert_eq!(
        u128::from(report.blocks + report.skipped_periods),
        measured,
        "every measured period ran or was skipped"
    );
    // Wall-clock properties as percentiles and counts (`crates/hyperion-testkit/docs/timing.md`):
    // the callback
    // takes microseconds of a 1.33 ms period (p99 checked on an unloaded machine only), and
    // blocks that end past their deadline (OS stalls of a shared machine) stay rare: at most one
    // block in 10 (3 of 2267 ended late at 92 % CPU). Zero misses is claimed only from the
    // one-hour example on an idle machine.
    let period_ns = i64::try_from(config.period().as_nanos()).unwrap();
    if !timing::Conditions::sample(timing::CONDITIONS_WINDOW).is_loaded() {
        timing::assert_percentile(&callback_ns, 99.0, period_ns);
    }
    timing::assert_count_above(&callback_ns, period_ns, callback_ns.len() / 10);
    timing::assert_count_above(&past_deadline_ns, 0, past_deadline_ns.len() / 10);
}
