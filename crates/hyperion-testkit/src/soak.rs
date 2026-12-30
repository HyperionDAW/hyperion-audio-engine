//! Soak harness: runs a processing closure at real-time cadence (one call per block period) for a
//! given time and reports deadline misses, processing-time percentiles, wake-up lateness and a
//! histogram of the load.
//!
//! The closure runs on a dedicated thread that is promoted like an audio thread (MMCSS on
//! Windows) with denormals flushed, inside an [`RtScope`] so that allocations are counted when
//! the test binary installs the guard ([`install_rt_guard!`](crate::install_rt_guard)).
//!
//! ```no_run
//! use hyperion_testkit::soak::{SoakConfig, run_soak};
//! use std::time::Duration;
//! let config = SoakConfig::new(48_000.0, 128, Duration::from_secs(60));
//! let report = run_soak(&config, |_block| { /* process 128 frames */ }).unwrap();
//! assert!(report.is_clean(), "{report}");
//! ```

use crate::stats::{Histogram, Stats, fmt_micros};
use hyperion_rt::DenormalGuard;
use hyperion_rt::clock::{HostTime, frames_to_nanos};
use hyperion_rt::no_alloc::{self, AllocViolations, RtScope};
use hyperion_rt::thread::{PromoteError, PromoteOptions, PromotionReport, promote_current_thread};
use std::fmt;
use std::io;
use std::time::Duration;

/// Soak run settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SoakConfig {
    /// Frames per second.
    pub sample_rate: f64,
    /// Frames per block; the period is `block_frames / sample_rate`.
    pub block_frames: u32,
    /// Measured run time (after warm-up).
    pub duration: Duration,
    /// Blocks run before measuring starts (caches, page faults, lazy init).
    pub warmup_blocks: u64,
    /// Promote the soak thread (`None`: run at normal priority).
    pub promote: Option<PromoteOptions>,
    /// Hold a [`DenormalGuard`] for the run.
    pub flush_denormals: bool,
    /// Run each call inside an [`RtScope`] and report allocations (needs the guard allocator).
    pub rt_check: bool,
    /// The thread sleeps until this long before each block start, then spins. Larger is more
    /// punctual and burns more CPU.
    pub spin_margin: Duration,
}

impl SoakConfig {
    /// `block_frames` at `sample_rate` for `duration`, with 16 warm-up blocks, default
    /// promotion, denormal flushing, RT checking and a 1 ms spin margin.
    pub fn new(sample_rate: f64, block_frames: u32, duration: Duration) -> Self {
        Self {
            sample_rate,
            block_frames,
            duration,
            warmup_blocks: 16,
            promote: Some(PromoteOptions::default()),
            flush_denormals: true,
            rt_check: true,
            spin_margin: Duration::from_millis(1),
        }
    }

    /// Block period.
    pub fn period(&self) -> Duration {
        Duration::from_nanos(u64::try_from(self.period_nanos()).unwrap_or(0))
    }

    fn period_nanos(&self) -> i64 {
        frames_to_nanos(f64::from(self.block_frames), self.sample_rate).max(1)
    }
}

impl Default for SoakConfig {
    /// 48 kHz, 128 frames, 10 s.
    fn default() -> Self {
        Self::new(48_000.0, 128, Duration::from_secs(10))
    }
}

/// What the closure gets for each block.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SoakBlock {
    /// Block number since the start (including warm-up and skipped periods).
    pub index: u64,
    /// Frames in the block.
    pub frames: u32,
    /// Frames per second.
    pub sample_rate: f64,
    /// When the block was due to start.
    pub scheduled: HostTime,
    /// When the next block is due; finishing later is a deadline miss.
    pub deadline: HostTime,
}

/// Process-wide RT counts over a soak run ([`SoakReport::all_threads`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RtTotals {
    /// Allocator calls inside RT scopes.
    pub alloc: AllocViolations,
    /// Marked blocking calls inside RT scopes.
    pub blocking_calls: u64,
}

impl RtTotals {
    /// Nothing counted.
    pub fn is_clean(&self) -> bool {
        self.alloc.is_clean() && self.blocking_calls == 0
    }
}

/// Result of [`run_soak`].
#[derive(Debug, Clone)]
pub struct SoakReport {
    /// Settings used.
    pub config: SoakConfig,
    /// Measured blocks.
    pub blocks: u64,
    /// Blocks whose processing alone took longer than the period.
    pub overruns: u64,
    /// Blocks that finished after their deadline (late wake-up plus processing).
    pub deadline_misses: u64,
    /// Periods skipped because a block ended more than a period late (a device would drop them).
    pub skipped_periods: u64,
    /// Processing time per block.
    pub busy: Stats,
    /// Lateness of the block start relative to its scheduled time.
    pub wake_latency: Stats,
    /// Processing time in percent of the period.
    pub load_histogram: Histogram,
    /// Allocations inside the RT scope; `None` when checking was off or the guard is missing.
    pub alloc_violations: Option<AllocViolations>,
    /// Marked blocking calls inside the RT scope; `None` when checking was off or the guard is
    /// missing.
    pub blocking_calls: Option<u64>,
    /// Allocations and marked blocking calls inside RT scopes on *every* thread during the run
    /// (device callbacks, graph workers started by `process`), including the soak thread; `None`
    /// when checking was off or the guard is missing.
    pub all_threads: Option<RtTotals>,
    /// Promotion result, if promotion was requested.
    pub promotion: Option<Result<PromotionReport, PromoteError>>,
    /// Wall-clock time of the whole run including warm-up.
    pub wall_time: Duration,
}

impl SoakReport {
    /// Largest processing time as a fraction of the period.
    pub fn max_load(&self) -> f64 {
        let period = self.config.period().as_secs_f64();
        if period > 0.0 {
            self.busy.max.as_secs_f64() / period
        } else {
            0.0
        }
    }

    /// No deadline misses, no skipped periods, no allocation or blocking call in any RT scope.
    pub fn is_clean(&self) -> bool {
        self.deadline_misses == 0 && self.skipped_periods == 0 && self.rt_clean()
    }

    /// No allocation or marked blocking call in the soak thread's RT scope or on any other RT
    /// thread during the run (vacuously `true` when checking was off).
    pub fn rt_clean(&self) -> bool {
        self.alloc_violations.is_none_or(|v| v.is_clean())
            && self.blocking_calls.unwrap_or(0) == 0
            && self.all_threads.is_none_or(|t| t.is_clean())
    }
}

impl fmt::Display for SoakReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let c = &self.config;
        writeln!(
            f,
            "soak: {} Hz, {} frames ({} period), {} blocks in {:.1} s",
            c.sample_rate,
            c.block_frames,
            fmt_micros(c.period()),
            self.blocks,
            self.wall_time.as_secs_f64()
        )?;
        writeln!(f, "  busy:  {}", self.busy)?;
        writeln!(f, "  wake:  {}", self.wake_latency)?;
        writeln!(
            f,
            "  overruns {}, deadline misses {}, skipped periods {}, max load {:.1} %",
            self.overruns,
            self.deadline_misses,
            self.skipped_periods,
            self.max_load() * 100.0
        )?;
        match self.alloc_violations {
            None => writeln!(f, "  RT allocation check: off")?,
            Some(v) if v.is_clean() => writeln!(f, "  RT allocation check: clean")?,
            Some(v) => writeln!(
                f,
                "  RT allocation check: {} allocs, {} deallocs, {} reallocs",
                v.allocs, v.deallocs, v.reallocs
            )?,
        }
        if let Some(b) = self.blocking_calls {
            writeln!(f, "  RT blocking calls: {b}")?;
        }
        if let Some(t) = self.all_threads {
            writeln!(
                f,
                "  all RT threads: {} allocs, {} deallocs, {} reallocs, {} blocking calls",
                t.alloc.allocs, t.alloc.deallocs, t.alloc.reallocs, t.blocking_calls
            )?;
        }
        match &self.promotion {
            None => writeln!(f, "  promotion: off")?,
            Some(Ok(r)) => writeln!(
                f,
                "  promotion: MMCSS task {:?}, OS priority {:?}",
                r.mmcss_task_index, r.os_priority
            )?,
            Some(Err(e)) => writeln!(f, "  promotion: {e}")?,
        }
        writeln!(f, "  processing time, % of period:")?;
        write!(f, "{}", self.load_histogram)
    }
}

/// Upper edges (percent of period) of [`SoakReport::load_histogram`].
pub fn load_histogram_edges() -> Vec<f64> {
    let mut edges: Vec<f64> = (1..=20).map(|i| f64::from(i) * 5.0).collect();
    edges.extend([125.0, 150.0, 200.0, 400.0]);
    edges
}

/// Sleeps until shortly before `target`, then spins until it.
fn wait_until(target: HostTime, spin_margin: Duration) {
    loop {
        let now = HostTime::now();
        let remaining = target.saturating_duration_since(now);
        if remaining.is_zero() {
            return;
        }
        if remaining > spin_margin {
            std::thread::sleep(remaining - spin_margin);
        } else {
            std::hint::spin_loop();
        }
    }
}

/// Runs `process` once per block period for `config.duration` (plus warm-up) on a new thread
/// and reports. A panic in `process` propagates. Errors only if the thread cannot be spawned.
pub fn run_soak<F>(config: &SoakConfig, process: F) -> io::Result<SoakReport>
where
    F: FnMut(&SoakBlock) + Send,
{
    let config = *config;
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("hyperion-soak".to_owned())
            .spawn_scoped(scope, move || soak_thread(config, process))?;
        match handle.join() {
            Ok(report) => Ok(report),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

const MAX_SAMPLES: usize = 32 << 20;

fn soak_thread<F: FnMut(&SoakBlock)>(config: SoakConfig, mut process: F) -> SoakReport {
    let promotion = config.promote.as_ref().map(promote_current_thread);
    let promotion_report = promotion
        .as_ref()
        .map(|r| r.as_ref().map(|p| *p.report()).map_err(|e| *e));
    let _denormals = config.flush_denormals.then(DenormalGuard::new);

    let sr = config.sample_rate;
    let frames = u64::from(config.block_frames);
    let period_ns = config.period_nanos();
    let period_u64 = u64::try_from(period_ns).unwrap_or(1);
    let run_ns = i64::try_from(config.duration.as_nanos()).unwrap_or(i64::MAX / 2);
    let measured_periods = u64::try_from((run_ns + period_ns - 1) / period_ns).unwrap_or(0);
    // Percentiles cover at most 32 M blocks (≈ 5 h at 32 frames / 48 kHz); counters cover all.
    let capacity = usize::try_from(measured_periods).map_or(MAX_SAMPLES, |n| n.min(MAX_SAMPLES));
    let mut busy: Vec<u64> = Vec::with_capacity(capacity);
    let mut wake: Vec<u64> = Vec::with_capacity(capacity);
    let mut histogram = Histogram::new(load_histogram_edges());
    let checking = config.rt_check && no_alloc::checker_installed();
    let violations_before = no_alloc::thread_violations();
    let blocking_before = no_alloc::thread_blocking_calls();
    let global_before = (
        no_alloc::global_violations(),
        no_alloc::global_blocking_calls(),
    );

    let block_start =
        |k: u64, t0: HostTime| t0.offset_nanos(frames_to_nanos((k * frames) as f64, sr));
    let wall_start = HostTime::now();
    let t0 = wall_start.offset_nanos(2 * period_ns);
    let measure_from = config.warmup_blocks;
    let end_k = measure_from + measured_periods;
    let (mut overruns, mut misses, mut skipped, mut blocks) = (0u64, 0u64, 0u64, 0u64);
    let mut k = 0u64;
    while k < end_k {
        let scheduled = block_start(k, t0);
        let block = SoakBlock {
            index: k,
            frames: config.block_frames,
            sample_rate: sr,
            scheduled,
            deadline: block_start(k + 1, t0),
        };
        wait_until(scheduled, config.spin_margin);
        let start = HostTime::now();
        {
            let _rt = config.rt_check.then(RtScope::enter);
            process(&block);
        }
        let finish = HostTime::now();

        let busy_ns = u64::try_from(finish.nanos_since(start)).unwrap_or(0);
        let late_ns = u64::try_from(start.nanos_since(scheduled)).unwrap_or(0);
        if k >= measure_from {
            if busy.len() < busy.capacity() {
                busy.push(busy_ns);
                wake.push(late_ns);
            }
            histogram.add(busy_ns as f64 * 100.0 / period_u64 as f64);
            overruns += u64::from(busy_ns > period_u64);
            misses += u64::from(finish > block.deadline);
            blocks += 1;
        }
        // Period index that contains `finish`; if it is past the next block, skip ahead.
        let elapsed = finish.nanos_since(t0).max(0);
        #[allow(clippy::cast_possible_truncation)] // period counts fit easily
        let current = (elapsed as f64 * sr / 1e9 / frames as f64).floor() as u64;
        if current > k + 1 {
            // Count only skipped periods inside the measured range.
            let (lo, hi) = ((k + 1).max(measure_from), current.min(end_k));
            skipped += hi.saturating_sub(lo);
            k = current;
        } else {
            k += 1;
        }
    }

    let alloc_violations =
        checking.then(|| no_alloc::thread_violations().since(&violations_before));
    let blocking_calls = checking.then(|| no_alloc::thread_blocking_calls() - blocking_before);
    let all_threads = checking.then(|| RtTotals {
        alloc: no_alloc::global_violations().since(&global_before.0),
        blocking_calls: no_alloc::global_blocking_calls() - global_before.1,
    });
    let wall_time = HostTime::now().saturating_duration_since(wall_start);
    drop(promotion);
    SoakReport {
        config,
        blocks,
        overruns,
        deadline_misses: misses,
        skipped_periods: skipped,
        busy: Stats::from_nanos(&mut busy),
        wake_latency: Stats::from_nanos(&mut wake),
        load_histogram: histogram,
        alloc_violations,
        blocking_calls,
        all_threads,
        promotion: promotion_report,
        wall_time,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spin_for(d: Duration) {
        let until = HostTime::now() + d;
        while HostTime::now() < until {
            std::hint::spin_loop();
        }
    }

    fn quick(block_frames: u32, millis: u64) -> SoakConfig {
        SoakConfig {
            warmup_blocks: 2,
            promote: None,
            ..SoakConfig::new(48_000.0, block_frames, Duration::from_millis(millis))
        }
    }

    #[test]
    fn runs_at_cadence() {
        // 480 frames = 10 ms period, 200 ms → 20 measured blocks.
        let config = quick(480, 200);
        let mut calls = 0u64;
        let report = run_soak(&config, |b| {
            assert_eq!(b.frames, 480);
            assert!(b.deadline > b.scheduled);
            calls += 1;
        })
        .unwrap();
        assert_eq!(config.period(), Duration::from_millis(10));
        assert_eq!(report.blocks + report.skipped_periods, 20, "{report}");
        assert!(calls >= report.blocks && calls <= report.blocks + 2);
        assert_eq!(report.overruns, 0);
        assert!(report.wall_time >= Duration::from_millis(220));
        assert_eq!(report.load_histogram.total(), report.blocks);
        assert!(report.to_string().contains("soak: 48000 Hz"));
    }

    #[test]
    fn slow_closure_overruns_and_skips() {
        // 2.5 periods of work per block: every block overruns and misses, periods are skipped.
        let config = quick(96, 40); // 2 ms period
        let report = run_soak(&config, |_| spin_for(Duration::from_millis(5))).unwrap();
        assert!(report.blocks > 0);
        assert_eq!(report.overruns, report.blocks, "{report}");
        assert_eq!(report.deadline_misses, report.blocks);
        assert!(report.skipped_periods > 0);
        assert!(report.max_load() > 2.0);
        assert!(!report.is_clean());
    }

    #[test]
    fn promotion_is_reported() {
        let config = SoakConfig {
            promote: Some(PromoteOptions::default()),
            ..quick(480, 30)
        };
        let report = run_soak(&config, |_| {}).unwrap();
        let promotion = report.promotion.expect("promotion requested");
        if cfg!(windows) {
            assert!(promotion.is_ok(), "{promotion:?}");
        } else if cfg!(any(target_os = "linux", target_vendor = "apple")) {
            // Implemented here; without an RT rlimit / root the OS refuses with an error code.
            assert!(
                matches!(promotion, Ok(_) | Err(PromoteError::Os { .. })),
                "{promotion:?}"
            );
        } else {
            assert_eq!(promotion, Err(PromoteError::Unsupported));
        }
        assert!(report.to_string().contains("promotion:"));
    }

    #[test]
    #[should_panic(expected = "boom")]
    fn panics_propagate() {
        let _ = run_soak(&quick(480, 20), |_| panic!("boom"));
    }

    #[test]
    fn histogram_edges_cover_overload() {
        let edges = load_histogram_edges();
        assert_eq!(edges.first(), Some(&5.0));
        assert_eq!(edges.last(), Some(&400.0));
        assert!(edges.windows(2).all(|w| w[0] < w[1]));
    }
}
