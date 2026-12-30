//! Timing assertions that hold on a shared, loaded machine, a summary of the measuring
//! conditions, and machine-local performance baselines. Rules:
//! `crates/hyperion-testkit/docs/timing.md`.
//!
//! A wall-clock maximum is not a property of the code: one preemption by the OS turns a 50 µs
//! call into 10 ms. Assert a percentile ([`assert_percentile`]) or a bounded number of slow
//! samples ([`assert_count_above`]) instead. The hard real-time check is the RT guard
//! (allocations, locks; [`crate::rt`]), not the clock. Both assertions print the
//! [`Conditions`] (CPU load, free RAM, priority) when they fail.
//!
//! ```no_run
//! use hyperion_testkit::timing;
//! use std::time::Duration;
//! let samples = timing::measure(10_000, || std::hint::black_box(2 + 2));
//! timing::assert_percentile(&samples, 99.0, Duration::from_millis(1));
//! timing::assert_count_above(&samples, Duration::from_millis(5), 10);
//! ```

use crate::audio::dump_dir;
use crate::stats::nearest_rank;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// CPU sampling window of the conditions printed by failing assertions.
pub const CONDITIONS_WINDOW: Duration = Duration::from_millis(250);

/// Default deadline of [`wait_until`] / [`assert_eventually`]: a liveness bound against hangs,
/// not a timing requirement. Generous so a loaded machine never trips it.
pub const WAIT_DEADLINE: Duration = Duration::from_secs(30);

/// Polls `cond` (1 ms, backing off to 10 ms) until it returns `true` or `deadline` passes;
/// returns the last result. Use it instead of `sleep(N ms)` followed by an assert that another
/// thread did something: the wait ends as soon as it happened, and only a hang fails.
pub fn wait_until(deadline: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    let mut pause = Duration::from_millis(1);
    loop {
        if cond() {
            return true;
        }
        if start.elapsed() >= deadline {
            return cond();
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(10));
    }
}

/// [`wait_until`] with [`WAIT_DEADLINE`]; panics with `what` and the [`Conditions`] if `cond`
/// never became `true`.
#[track_caller]
pub fn assert_eventually(what: &str, cond: impl FnMut() -> bool) {
    assert!(
        wait_until(WAIT_DEADLINE, cond),
        "not reached within {WAIT_DEADLINE:?}: {what}
conditions: {}",
        Conditions::snapshot()
    );
}

/// Times `iterations` calls of `f`, one sample per call (the vector is allocated up front).
pub fn measure<R>(iterations: usize, mut f: impl FnMut() -> R) -> Vec<Duration> {
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let start = Instant::now();
        std::hint::black_box(f());
        samples.push(start.elapsed());
    }
    samples
}

/// The samples sorted ascending; `None` when empty or when one does not compare (NaN).
fn sorted<T: Copy + PartialOrd>(samples: &[T]) -> Option<Vec<T>> {
    if samples.is_empty() || samples.iter().any(|x| x.partial_cmp(x).is_none()) {
        return None;
    }
    let mut v = samples.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    Some(v)
}

/// Nearest-rank percentile `p` (0–100) of `samples`, as [`crate::stats::percentile`]. `None`
/// for an empty slice or when a sample does not compare (NaN).
pub fn percentile<T: Copy + PartialOrd>(samples: &[T], p: f64) -> Option<T> {
    let v = sorted(samples)?;
    Some(v[nearest_rank(v.len(), p) - 1])
}

/// Samples strictly above `threshold`; samples that do not compare (NaN) count as above.
pub fn count_above<T: Copy + PartialOrd>(samples: &[T], threshold: T) -> usize {
    samples
        .iter()
        .filter(|&x| matches!(x.partial_cmp(&threshold), Some(Ordering::Greater) | None))
        .count()
}

/// Outcome of [`check_percentile`].
#[derive(Debug, Clone, PartialEq)]
pub struct PercentileCheck<T> {
    /// Percentile checked (0–100).
    pub percentile: f64,
    /// The percentile of the samples (`None`: empty, or a NaN sample).
    pub value: Option<T>,
    /// Largest allowed value.
    pub limit: T,
    /// Number of samples.
    pub samples: usize,
    /// Samples above the limit.
    pub above_limit: usize,
    /// Median of the samples.
    pub median: Option<T>,
    /// Largest sample (reported, never asserted).
    pub max: Option<T>,
}

impl<T: Copy + PartialOrd> PercentileCheck<T> {
    /// `true` when the percentile exists and is at most the limit.
    pub fn passed(&self) -> bool {
        self.value.is_some_and(|v| v <= self.limit)
    }
}

/// `Debug` of a value, or `none`.
struct Opt<'a, T>(&'a Option<T>);

impl<T: fmt::Debug> fmt::Display for Opt<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(v) => write!(f, "{v:?}"),
            None => f.write_str("none (empty or NaN)"),
        }
    }
}

impl<T: fmt::Debug> fmt::Display for PercentileCheck<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "p{} of {} samples = {} (limit {:?}); {} above the limit, median {}, max {}",
            self.percentile,
            self.samples,
            Opt(&self.value),
            self.limit,
            self.above_limit,
            Opt(&self.median),
            Opt(&self.max)
        )
    }
}

/// Checks that percentile `p` (0–100) of `samples` is at most `limit`.
pub fn check_percentile<T: Copy + PartialOrd>(
    samples: &[T],
    p: f64,
    limit: T,
) -> PercentileCheck<T> {
    let v = sorted(samples);
    let at = |q: f64| v.as_ref().map(|v| v[nearest_rank(v.len(), q) - 1]);
    PercentileCheck {
        percentile: p,
        value: at(p),
        limit,
        samples: samples.len(),
        above_limit: count_above(samples, limit),
        median: at(50.0),
        max: v.as_ref().and_then(|v| v.last().copied()),
    }
}

/// Panics, with the measuring conditions, unless percentile `p` of `samples` is at most
/// `limit`. An empty sample set or a NaN sample fails.
#[track_caller]
pub fn assert_percentile<T: Copy + PartialOrd + fmt::Debug>(samples: &[T], p: f64, limit: T) {
    let check = check_percentile(samples, p, limit);
    if !check.passed() {
        panic!(
            "timing: {check}\n  conditions: {}",
            Conditions::sample(CONDITIONS_WINDOW)
        );
    }
}

/// Outcome of [`check_count_above`].
#[derive(Debug, Clone, PartialEq)]
pub struct CountCheck<T> {
    /// The threshold.
    pub threshold: T,
    /// Largest allowed number of samples above the threshold.
    pub max_allowed: usize,
    /// Samples above the threshold (NaN included).
    pub above: usize,
    /// Number of samples.
    pub samples: usize,
    /// Largest comparable sample.
    pub worst: Option<T>,
}

impl<T> CountCheck<T> {
    /// `true` when at most `max_allowed` samples are above the threshold.
    pub fn passed(&self) -> bool {
        self.above <= self.max_allowed
    }
}

impl<T: fmt::Debug> fmt::Display for CountCheck<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} of {} samples above {:?} (at most {} allowed), worst {}",
            self.above,
            self.samples,
            self.threshold,
            self.max_allowed,
            Opt(&self.worst)
        )
    }
}

/// Counts the samples above `threshold` against `max_allowed`.
pub fn check_count_above<T: Copy + PartialOrd>(
    samples: &[T],
    threshold: T,
    max_allowed: usize,
) -> CountCheck<T> {
    let worst = samples
        .iter()
        .copied()
        .filter(|x| x.partial_cmp(x).is_some())
        .reduce(|a, b| if b > a { b } else { a });
    CountCheck {
        threshold,
        max_allowed,
        above: count_above(samples, threshold),
        samples: samples.len(),
        worst,
    }
}

/// Panics, with the measuring conditions, when more than `max_allowed` samples are above
/// `threshold` (NaN samples count as above).
#[track_caller]
pub fn assert_count_above<T: Copy + PartialOrd + fmt::Debug>(
    samples: &[T],
    threshold: T,
    max_allowed: usize,
) {
    let check = check_count_above(samples, threshold, max_allowed);
    if !check.passed() {
        panic!(
            "timing: {check}\n  conditions: {}",
            Conditions::sample(CONDITIONS_WINDOW)
        );
    }
}

/// The machine's state while measuring: what a timing figure needs next to it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Conditions {
    /// `std::env::consts::OS`.
    pub os: &'static str,
    /// Logical CPUs available to this process.
    pub logical_cpus: usize,
    /// System-wide CPU busy percentage over [`cpu_window_ms`](Self::cpu_window_ms) (`None`:
    /// not sampled or not available on this OS).
    pub cpu_busy_percent: Option<f64>,
    /// CPU sampling window, ms (0: CPU load not sampled).
    pub cpu_window_ms: u64,
    /// Physical memory, bytes.
    pub ram_total_bytes: Option<u64>,
    /// Available physical memory, bytes.
    pub ram_available_bytes: Option<u64>,
    /// Process priority (Windows priority class such as `BelowNormal`; `nice N` on Unix).
    pub process_priority: Option<String>,
    /// Priority of the calling thread (Windows relative priority).
    pub thread_priority: Option<i32>,
    /// This process' private memory, bytes ([`process_private_bytes`]).
    pub process_private_bytes: Option<u64>,
    /// `true` in builds with debug assertions.
    pub debug_assertions: bool,
}

impl Conditions {
    /// Samples the CPU load over `window` (the calling thread sleeps for it; zero skips the CPU
    /// figure) and reads memory and priorities.
    pub fn sample(window: Duration) -> Self {
        let before = platform::cpu_times();
        if !window.is_zero() {
            std::thread::sleep(window);
        }
        let cpu_busy_percent = match (before, platform::cpu_times()) {
            (Some((idle0, total0)), Some((idle1, total1)))
                if !window.is_zero() && total1 > total0 =>
            {
                let idle = idle1.saturating_sub(idle0) as f64;
                let total = (total1 - total0) as f64;
                Some((100.0 * (1.0 - idle / total)).clamp(0.0, 100.0))
            }
            _ => None,
        };
        let memory = platform::memory();
        Self {
            os: std::env::consts::OS,
            logical_cpus: std::thread::available_parallelism().map_or(0, usize::from),
            cpu_busy_percent,
            cpu_window_ms: if cpu_busy_percent.is_some() {
                u64::try_from(window.as_millis()).unwrap_or(u64::MAX)
            } else {
                0
            },
            ram_total_bytes: memory.map(|m| m.0),
            ram_available_bytes: memory.map(|m| m.1),
            process_priority: platform::process_priority(),
            thread_priority: platform::thread_priority(),
            process_private_bytes: process_private_bytes(),
            debug_assertions: cfg!(debug_assertions),
        }
    }

    /// Memory and priorities only, without waiting for a CPU sample.
    pub fn snapshot() -> Self {
        Self::sample(Duration::ZERO)
    }

    /// Available RAM as a percentage of the total.
    pub fn ram_available_percent(&self) -> Option<f64> {
        match (self.ram_total_bytes, self.ram_available_bytes) {
            (Some(total), Some(avail)) if total > 0 => Some(100.0 * avail as f64 / total as f64),
            _ => None,
        }
    }

    /// `true` on a busy machine: available RAM
    /// below 20 % or CPU above 85 %. Timing figures from a loaded machine are not comparable.
    pub fn is_loaded(&self) -> bool {
        self.ram_available_percent().is_some_and(|p| p < 20.0)
            || self.cpu_busy_percent.is_some_and(|c| c > 85.0)
    }

    /// One JSON object.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

impl fmt::Display for Conditions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
        write!(f, "{}, {} logical CPUs", self.os, self.logical_cpus)?;
        match self.cpu_busy_percent {
            Some(c) => write!(f, ", CPU {c:.0} % busy over {} ms", self.cpu_window_ms)?,
            None => write!(f, ", CPU load not sampled")?,
        }
        if let (Some(total), Some(avail), Some(pct)) = (
            self.ram_total_bytes,
            self.ram_available_bytes,
            self.ram_available_percent(),
        ) {
            write!(
                f,
                ", RAM {:.1} of {:.1} GiB available ({pct:.0} %)",
                avail as f64 / GIB,
                total as f64 / GIB
            )?;
        }
        if let Some(p) = &self.process_priority {
            write!(f, ", process priority {p}")?;
        }
        if let Some(p) = self.thread_priority {
            write!(f, ", thread priority {p}")?;
        }
        if let Some(bytes) = self.process_private_bytes {
            write!(f, ", process private {:.0} MiB", bytes as f64 / MIB)?;
        }
        if self.debug_assertions {
            write!(f, ", debug assertions on")?;
        }
        if self.is_loaded() {
            write!(f, " — LOADED MACHINE, figures not comparable")?;
        }
        Ok(())
    }
}

/// Bytes in a MiB, for the private-memory figures.
pub const MIB: f64 = 1024.0 * 1024.0;

/// This process' private memory in bytes. Windows: the private commit
/// charge (`PrivateUsage`); Linux: anonymous resident memory (`RssAnon`); `None` elsewhere.
#[must_use]
pub fn process_private_bytes() -> Option<u64> {
    platform::private_bytes()
}

// Under Miri the OS queries are FFI that Miri cannot run; conditions read as unknown there.
#[cfg(all(windows, not(miri)))]
mod platform {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::{
        ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess,
        GetCurrentThread, GetPriorityClass, GetSystemTimes, GetThreadPriority, HIGH_PRIORITY_CLASS,
        IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, REALTIME_PRIORITY_CLASS,
    };

    /// `GetThreadPriority` failure value (`THREAD_PRIORITY_ERROR_RETURN`, `MAXLONG`).
    const THREAD_PRIORITY_ERROR: i32 = i32::MAX;

    /// The private commit charge of this process.
    pub(super) fn private_bytes() -> Option<u64> {
        use windows_sys::Win32::System::ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
        };
        let size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS_EX>()).ok()?;
        let mut counters = PROCESS_MEMORY_COUNTERS_EX {
            cb: size,
            ..Default::default()
        };
        // SAFETY: `counters` is a writable PROCESS_MEMORY_COUNTERS_EX whose `cb` is its size, which
        // the call accepts through the PROCESS_MEMORY_COUNTERS pointer; `GetCurrentProcess` is a
        // pseudo-handle that is always valid.
        let ok = unsafe {
            GetProcessMemoryInfo(
                GetCurrentProcess(),
                (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
                size,
            )
        } != 0;
        (ok && counters.PrivateUsage > 0).then_some(counters.PrivateUsage as u64)
    }

    /// `(total, available)` physical memory in bytes.
    pub(super) fn memory() -> Option<(u64, u64)> {
        let mut status = MEMORYSTATUSEX {
            dwLength: u32::try_from(size_of::<MEMORYSTATUSEX>()).ok()?,
            ..Default::default()
        };
        // SAFETY: `status` is a writable MEMORYSTATUSEX whose `dwLength` is set, as required.
        let ok = unsafe { GlobalMemoryStatusEx(&mut status) } != 0;
        ok.then_some((status.ullTotalPhys, status.ullAvailPhys))
    }

    /// `(idle, total)` CPU time of all processors in 100 ns ticks (kernel time includes idle).
    pub(super) fn cpu_times() -> Option<(u64, u64)> {
        let (mut idle, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        // SAFETY: three valid, writable FILETIME out-pointers.
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } != 0;
        let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        ok.then(|| (ticks(idle), ticks(kernel).saturating_add(ticks(user))))
    }

    pub(super) fn process_priority() -> Option<String> {
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle that is always valid and never
        // closed; `GetPriorityClass` only reads it.
        let class = unsafe { GetPriorityClass(GetCurrentProcess()) };
        let name = match class {
            0 => return None,
            IDLE_PRIORITY_CLASS => "Idle",
            BELOW_NORMAL_PRIORITY_CLASS => "BelowNormal",
            NORMAL_PRIORITY_CLASS => "Normal",
            ABOVE_NORMAL_PRIORITY_CLASS => "AboveNormal",
            HIGH_PRIORITY_CLASS => "High",
            REALTIME_PRIORITY_CLASS => "RealTime",
            other => return Some(format!("class {other:#x}")),
        };
        Some(name.to_owned())
    }

    pub(super) fn thread_priority() -> Option<i32> {
        // SAFETY: `GetCurrentThread` returns the calling thread's pseudo-handle; reading its
        // priority has no other precondition.
        let p = unsafe { GetThreadPriority(GetCurrentThread()) };
        (p != THREAD_PRIORITY_ERROR).then_some(p)
    }
}

#[cfg(all(target_os = "linux", not(miri)))]
mod platform {
    /// `(total, available)` physical memory in bytes from `/proc/meminfo`.
    pub(super) fn memory() -> Option<(u64, u64)> {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        let field = |name: &str| {
            text.lines().find_map(|line| {
                let kib: u64 = line
                    .strip_prefix(name)?
                    .trim()
                    .strip_suffix("kB")?
                    .trim()
                    .parse()
                    .ok()?;
                Some(kib * 1024)
            })
        };
        Some((field("MemTotal:")?, field("MemAvailable:")?))
    }

    /// Anonymous resident memory of this process (`RssAnon` in `/proc/self/status`), bytes.
    pub(super) fn private_bytes() -> Option<u64> {
        let text = std::fs::read_to_string("/proc/self/status").ok()?;
        text.lines().find_map(|line| {
            let kib: u64 = line
                .strip_prefix("RssAnon:")?
                .trim()
                .strip_suffix("kB")?
                .trim()
                .parse()
                .ok()?;
            Some(kib * 1024)
        })
    }

    /// `(idle, total)` CPU time in clock ticks from the `cpu` line of `/proc/stat` (idle
    /// includes iowait).
    pub(super) fn cpu_times() -> Option<(u64, u64)> {
        let text = std::fs::read_to_string("/proc/stat").ok()?;
        let fields: Vec<u64> = text
            .lines()
            .next()?
            .strip_prefix("cpu ")?
            .split_whitespace()
            .filter_map(|x| x.parse().ok())
            .collect();
        if fields.len() < 5 {
            return None;
        }
        // user nice system idle iowait irq softirq steal (guest time is inside user/nice).
        Some((fields[3] + fields[4], fields.iter().take(8).sum()))
    }

    pub(super) fn process_priority() -> Option<String> {
        super::unix_nice()
    }

    pub(super) fn thread_priority() -> Option<i32> {
        None
    }
}

#[cfg(all(unix, not(target_os = "linux"), not(miri)))]
mod platform {
    // macOS and other Unixes: memory and CPU load need Mach/sysctl calls, not wired yet.
    pub(super) fn memory() -> Option<(u64, u64)> {
        None
    }

    pub(super) fn private_bytes() -> Option<u64> {
        None
    }

    pub(super) fn cpu_times() -> Option<(u64, u64)> {
        None
    }

    pub(super) fn process_priority() -> Option<String> {
        super::unix_nice()
    }

    pub(super) fn thread_priority() -> Option<i32> {
        None
    }
}

#[cfg(any(miri, not(any(windows, unix))))]
mod platform {
    pub(super) fn memory() -> Option<(u64, u64)> {
        None
    }

    pub(super) fn private_bytes() -> Option<u64> {
        None
    }

    pub(super) fn cpu_times() -> Option<(u64, u64)> {
        None
    }

    pub(super) fn process_priority() -> Option<String> {
        None
    }

    pub(super) fn thread_priority() -> Option<i32> {
        None
    }
}

#[cfg(all(unix, not(miri)))]
fn unix_nice() -> Option<String> {
    // SAFETY: `getpriority` takes plain integers and has no memory preconditions. A result of
    // -1 is also a valid nice value, so it is reported as is.
    let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
    Some(format!("nice {nice}"))
}

/// One stored performance figure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BaselineEntry {
    /// The figure.
    pub value: f64,
    /// Its unit (`"µs"`, `"% CPU"`, ...).
    pub unit: String,
    /// [`Conditions`] summary when it was recorded.
    #[serde(default)]
    pub conditions: String,
}

/// A figure compared with its baseline by [`Baseline::record`].
#[derive(Debug, Clone, PartialEq)]
pub struct BaselineDelta {
    /// Figure name.
    pub name: String,
    /// The new figure.
    pub value: f64,
    /// Its unit.
    pub unit: String,
    /// The stored figure, when there was one.
    pub baseline: Option<f64>,
    /// `true` when this call (re)wrote the stored figure.
    pub recorded: bool,
}

impl BaselineDelta {
    /// `value / baseline` (`None` without a non-zero baseline).
    pub fn ratio(&self) -> Option<f64> {
        self.baseline
            .filter(|b| *b != 0.0 && b.is_finite())
            .map(|b| self.value / b)
    }

    /// `true` when the figure grew by more than `fraction` (0.25 = 25 %) over the baseline.
    /// For opt-in gates in `perf_` tests; default tests never assert it.
    pub fn regressed_by_more_than(&self, fraction: f64) -> bool {
        self.ratio().is_some_and(|r| r > 1.0 + fraction)
    }
}

impl fmt::Display for BaselineDelta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "perf {}: {:.3} {}", self.name, self.value, self.unit)?;
        match (self.baseline, self.ratio()) {
            (Some(b), Some(r)) => write!(
                f,
                " vs baseline {b:.3} {} ({:+.1} %)",
                self.unit,
                (r - 1.0) * 100.0
            )?,
            (Some(b), None) => write!(f, " vs baseline {b:.3} {}", self.unit)?,
            (None, _) => write!(f, " (no baseline)")?,
        }
        if self.recorded {
            write!(f, " [recorded]")?;
        }
        Ok(())
    }
}

/// Machine-local performance baselines of one suite: a JSON map `name → BaselineEntry`.
///
/// `perf_` tests report against it rather than assert. A figure without a stored value is
/// recorded; with `HYPERION_PERF_BLESS=1` every figure is re-recorded. Call [`save`](Self::save)
/// at the end.
#[derive(Debug, Clone, PartialEq)]
pub struct Baseline {
    path: PathBuf,
    entries: BTreeMap<String, BaselineEntry>,
    bless: bool,
    dirty: bool,
}

impl Baseline {
    /// `$HYPERION_PERF_BASELINE_DIR/<suite>.json`, else `<dump dir>/perf/<suite>.json`
    /// ([`crate::audio::dump_dir`]); blessing from `HYPERION_PERF_BLESS=1`.
    pub fn open(suite: &str) -> io::Result<Self> {
        let dir = std::env::var_os("HYPERION_PERF_BASELINE_DIR")
            .map_or_else(|| dump_dir().join("perf"), PathBuf::from);
        let bless = std::env::var("HYPERION_PERF_BLESS").is_ok_and(|v| v.trim() == "1");
        Ok(Self::at(dir.join(format!("{suite}.json")))?.with_bless(bless))
    }

    /// Baselines in `path` (empty when the file does not exist); blessing off.
    pub fn at(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        let entries = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e),
        };
        Ok(Self {
            path,
            entries,
            bless: false,
            dirty: false,
        })
    }

    /// Turns re-recording of every figure on or off.
    pub fn with_bless(mut self, bless: bool) -> Self {
        self.bless = bless;
        self
    }

    /// The JSON file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A stored figure.
    pub fn get(&self, name: &str) -> Option<&BaselineEntry> {
        self.entries.get(name)
    }

    /// Compares `value` with the stored figure `name`, recording it when none is stored or
    /// while blessing. Print the result; it never panics.
    pub fn record(&mut self, name: &str, value: f64, unit: &str) -> BaselineDelta {
        let baseline = self.entries.get(name).map(|e| e.value);
        let recorded = self.bless || baseline.is_none();
        if recorded {
            self.entries.insert(
                name.to_owned(),
                BaselineEntry {
                    value,
                    unit: unit.to_owned(),
                    conditions: Conditions::snapshot().to_string(),
                },
            );
            self.dirty = true;
        }
        BaselineDelta {
            name: name.to_owned(),
            value,
            unit: unit.to_owned(),
            baseline,
            recorded,
        }
    }

    /// Writes the file when a figure was recorded.
    pub fn save(&self) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&self.entries)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        std::fs::write(&self.path, json + "\n")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::float_cmp)]
mod tests {
    use super::*;
    use crate::stats;

    #[test]
    fn wait_until_returns_once_the_condition_holds() {
        let mut calls = 0;
        assert!(wait_until(WAIT_DEADLINE, || {
            calls += 1;
            calls == 3
        }));
        assert_eq!(calls, 3);
        assert!(!wait_until(Duration::ZERO, || false));
        let flag = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| flag.store(true, std::sync::atomic::Ordering::Release));
            assert_eventually("flag set by the other thread", || {
                flag.load(std::sync::atomic::Ordering::Acquire)
            });
        });
    }

    fn micros(v: &[u64]) -> Vec<Duration> {
        v.iter().map(|&u| Duration::from_micros(u)).collect()
    }

    #[test]
    fn percentile_matches_stats_nearest_rank() {
        let raw: Vec<u64> = (1..=1000).rev().collect();
        let mut sorted_raw = raw.clone();
        sorted_raw.sort_unstable();
        for p in [0.0, 1.0, 50.0, 90.0, 99.0, 99.9, 100.0] {
            assert_eq!(
                percentile(&raw, p),
                Some(stats::percentile(&sorted_raw, p)),
                "p{p}"
            );
        }
        assert_eq!(percentile::<u64>(&[], 50.0), None);
        assert_eq!(percentile(&[1.0, f64::NAN], 50.0), None);
    }

    #[test]
    fn one_outlier_does_not_fail_a_percentile() {
        // 999 fast calls and one 10.5 ms preemption: the p99.9 holds, a max assert would not.
        let mut samples = micros(&[40; 999]);
        samples.push(Duration::from_micros(10_500));
        let check = check_percentile(&samples, 99.9, Duration::from_micros(100));
        assert!(check.passed(), "{check}");
        assert_eq!(check.above_limit, 1);
        assert_eq!(check.max, Some(Duration::from_micros(10_500)));
        assert_percentile(&samples, 99.9, Duration::from_micros(100));
        assert_count_above(&samples, Duration::from_millis(5), 1);
        assert!(!check_count_above(&samples, Duration::from_millis(5), 0).passed());
    }

    /// The figure is this
    /// process' own private memory, so 128 MiB written by the test shows up in it and the
    /// conditions carry and print it.
    #[cfg(all(any(windows, target_os = "linux"), not(miri)))]
    #[test]
    fn private_memory_follows_what_the_process_writes_and_is_in_the_conditions() {
        const SIZE: usize = 128 * 1024 * 1024;
        let before = process_private_bytes().unwrap();
        let block = vec![1_u8; SIZE];
        let held = process_private_bytes().unwrap();
        assert_eq!(std::hint::black_box(&block)[SIZE - 1], 1);
        assert!(
            held >= before + (SIZE as u64) / 2,
            "before {before} held {held}"
        );
        let conditions = Conditions::snapshot();
        assert!(conditions.process_private_bytes.unwrap() >= (SIZE as u64) / 2);
        assert!(conditions.to_string().contains(" MiB"), "{conditions}");
        assert!(conditions.to_json().contains("\"process_private_bytes\":"));
        drop(block);
    }

    #[test]
    fn failing_assertions_print_the_conditions() {
        let samples = micros(&[40, 50, 60, 5_000]);
        let err = std::panic::catch_unwind(|| {
            assert_percentile(&samples, 75.0, Duration::from_micros(55));
        })
        .unwrap_err();
        let msg = err.downcast_ref::<String>().unwrap();
        assert!(
            msg.contains("p75 of 4 samples") && msg.contains("conditions:"),
            "{msg}"
        );

        let err = std::panic::catch_unwind(|| {
            assert_count_above(&samples, Duration::from_micros(45), 2);
        })
        .unwrap_err();
        let msg = err.downcast_ref::<String>().unwrap();
        assert!(msg.contains("3 of 4 samples above"), "{msg}");
    }

    #[test]
    fn nan_and_empty_samples_fail() {
        assert!(!check_percentile::<f64>(&[], 50.0, 1.0).passed());
        assert!(!check_percentile(&[0.1, f64::NAN], 50.0, 1.0).passed());
        assert_eq!(count_above(&[0.1, f64::NAN, 2.0], 1.0), 2);
        let c = check_count_above(&[0.1, f64::NAN, 2.0], 1.0, 1);
        assert!(!c.passed());
        assert_eq!(c.worst, Some(2.0));
    }

    #[test]
    fn conditions_are_read_on_this_os() {
        let c = Conditions::sample(Duration::from_millis(50));
        assert!(c.logical_cpus > 0);
        let text = c.to_string();
        assert!(text.contains("logical CPUs"), "{text}");
        assert!(c.to_json().contains("\"logical_cpus\""));
        // Under Miri the OS readers are compiled out (no FFI), so only the portable fields exist.
        if cfg!(all(any(windows, target_os = "linux"), not(miri))) {
            let cpu = c.cpu_busy_percent.unwrap();
            assert!((0.0..=100.0).contains(&cpu), "{text}");
            let pct = c.ram_available_percent().unwrap();
            assert!(pct > 0.0 && pct <= 100.0, "{text}");
            assert!(c.process_priority.is_some(), "{text}");
        }
        let quick = Conditions::snapshot();
        assert_eq!(quick.cpu_busy_percent, None);
        assert_eq!(quick.cpu_window_ms, 0);
    }

    #[test]
    fn loaded_thresholds_follow_the_build_wrapper() {
        let mut c = Conditions {
            os: "test",
            logical_cpus: 8,
            cpu_busy_percent: Some(50.0),
            cpu_window_ms: 250,
            ram_total_bytes: Some(100),
            ram_available_bytes: Some(30),
            process_priority: None,
            thread_priority: None,
            process_private_bytes: None,
            debug_assertions: false,
        };
        assert!(!c.is_loaded());
        c.ram_available_bytes = Some(19);
        assert!(c.is_loaded() && c.to_string().contains("LOADED"));
        c.ram_available_bytes = Some(30);
        c.cpu_busy_percent = Some(86.0);
        assert!(c.is_loaded());
    }

    #[test]
    fn baseline_records_compares_and_blesses() {
        let dir =
            std::env::temp_dir().join(format!("hyperion-testkit-baseline-{}", std::process::id()));
        let path = dir.join("suite.json");
        let _ = std::fs::remove_dir_all(&dir);

        let mut b = Baseline::at(&path).unwrap();
        let first = b.record("block_us", 10.0, "µs");
        assert!(first.recorded && first.baseline.is_none());
        b.save().unwrap();

        let mut b = Baseline::at(&path).unwrap();
        assert_eq!(b.get("block_us").unwrap().unit, "µs");
        let d = b.record("block_us", 12.5, "µs");
        assert!(!d.recorded);
        assert_eq!(d.baseline, Some(10.0));
        assert!((d.ratio().unwrap() - 1.25).abs() < 1e-12);
        assert!(d.regressed_by_more_than(0.2) && !d.regressed_by_more_than(0.3));
        assert!(d.to_string().contains("+25.0 %"), "{d}");
        b.save().unwrap();
        assert_eq!(
            Baseline::at(&path).unwrap().get("block_us").unwrap().value,
            10.0
        );

        let mut b = Baseline::at(&path).unwrap().with_bless(true);
        assert!(b.record("block_us", 12.5, "µs").recorded);
        b.save().unwrap();
        assert_eq!(
            Baseline::at(&path).unwrap().get("block_us").unwrap().value,
            12.5
        );

        std::fs::write(&path, "not json").unwrap();
        assert!(Baseline::at(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
