//! Lowest stable buffer size.
//!
//! A silent stream runs for a while at each candidate period size ([`FLOOR_SIZES`] by default)
//! and counts what went wrong: xruns the backend reports and periods that never reached the
//! callback. A period is counted as missed when the device timeline jumps (the frame position
//! moves on by more than the previous period) or when the callback wakes more than one and a
//! half periods after the previous one on the host clock; one late callback counts the periods it
//! covered, never both ways twice. The smallest size with no xrun, no missed period and no
//! discontinuity is the floor ([`lowest_stable_buffer`]).
//!
//! The output stays silent, so a trial on real hardware plays nothing. How long
//! each size runs is the caller's choice: device trials keep it short, the long validation of the
//! floor (minutes per size) runs with the user on an idle machine.

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::{
    AudioBackend, AudioCallback, AudioIo, AudioIoError, BufferSizes, StreamConfig, StreamInfo,
};

/// Period sizes tried by default (frames).
pub const FLOOR_SIZES: [u32; 4] = [32, 64, 96, 128];

/// Default run per size for a device trial: short, so four sizes stay under 5 s.
pub const DEFAULT_STEP_RUN: Duration = Duration::from_millis(750);
/// Callbacks a measurement waits for beyond its run time before it judges a size: a size is
/// only called stable once the device has actually called back this often.
pub const MIN_CALLBACKS: u64 = 4;
/// Longest extra wait for [`MIN_CALLBACKS`] after the run time (a starved or stalled device
/// thread); past it the size is measured with what arrived.
pub const CALLBACK_WAIT: Duration = Duration::from_secs(10);

/// `true` when `sizes` lists `frames` as a period size the device accepts.
pub fn is_offered(sizes: &BufferSizes, frames: u32) -> bool {
    match sizes {
        BufferSizes::List(list) => list.contains(&frames),
        BufferSizes::Range {
            min,
            max,
            granularity,
            ..
        } => {
            if frames < *min || frames > *max {
                false
            } else if *granularity == 0 {
                frames.is_power_of_two()
            } else {
                (frames - min).is_multiple_of(*granularity)
            }
        }
    }
}

/// The smallest period sizes the device offers, at most `count` of them, in ascending order.
pub fn smallest_offered(sizes: &BufferSizes, count: usize) -> Vec<u32> {
    match sizes {
        BufferSizes::List(list) => {
            let mut list = list.clone();
            list.sort_unstable();
            list.dedup();
            list.truncate(count);
            list
        }
        BufferSizes::Range {
            min,
            max,
            granularity,
            ..
        } => {
            let mut out = Vec::with_capacity(count);
            let mut size = if *granularity == 0 {
                (*min).max(1).next_power_of_two()
            } else {
                *min
            };
            while size <= *max && out.len() < count {
                out.push(size);
                let next = if *granularity == 0 {
                    size.checked_mul(2)
                } else {
                    size.checked_add(*granularity)
                };
                match next {
                    Some(next) => size = next,
                    None => break,
                }
            }
            out
        }
    }
}

/// Counts missed periods from the stream timeline. Plain integer state: the callback keeps one
/// and feeds it every period.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PeriodTracker {
    last: Option<(u64, u64, u32)>,
    /// Callbacks seen.
    pub callbacks: u64,
    /// Periods that never reached the callback.
    pub missed_periods: u64,
    /// Periods flagged `discontinuity` without a measurable jump.
    pub discontinuities: u64,
    /// Longest host-clock gap between two callbacks (ns).
    pub max_gap_ns: u64,
}

impl PeriodTracker {
    /// Records one callback: its first frame's device position, its host time (ns), its length
    /// and the backend's discontinuity flag. `sample_rate` gives the period length on the host
    /// clock. Returns the periods missed just before this callback.
    pub fn observe(
        &mut self,
        position: u64,
        host_ns: u64,
        frames: u32,
        discontinuity: bool,
        sample_rate: u32,
    ) -> u64 {
        self.callbacks += 1;
        let missed = match self.last {
            Some((last_pos, last_host, last_frames)) if last_frames > 0 => {
                let period = u64::from(last_frames);
                let expected = last_pos.saturating_add(period);
                let jump = position.saturating_sub(expected);
                let by_position = jump.saturating_add(period / 2) / period;
                let gap = host_ns.saturating_sub(last_host);
                self.max_gap_ns = self.max_gap_ns.max(gap);
                let period_ns =
                    period.saturating_mul(1_000_000_000) / u64::from(sample_rate.max(1));
                let by_clock =
                    if period_ns > 0 && gap.saturating_mul(2) > period_ns.saturating_mul(3) {
                        (gap.saturating_add(period_ns / 2) / period_ns).saturating_sub(1)
                    } else {
                        0
                    };
                by_position.max(by_clock)
            }
            _ => 0,
        };
        if missed == 0 && discontinuity && self.last.is_some() {
            self.discontinuities += 1;
        }
        self.missed_periods += missed;
        self.last = Some((position, host_ns, frames));
        missed
    }
}

/// Counters the silent callback publishes to the control thread.
#[derive(Debug, Default)]
pub struct FloorCounters {
    callbacks: AtomicU64,
    missed_periods: AtomicU64,
    discontinuities: AtomicU64,
    max_gap_ns: AtomicU64,
    sample_rate: AtomicU64,
    stopped: AtomicBool,
}

impl FloorCounters {
    /// Callbacks so far.
    pub fn callbacks(&self) -> u64 {
        self.callbacks.load(Ordering::Relaxed)
    }

    /// Missed periods so far.
    pub fn missed_periods(&self) -> u64 {
        self.missed_periods.load(Ordering::Relaxed)
    }

    /// Discontinuities without a measurable jump so far.
    pub fn discontinuities(&self) -> u64 {
        self.discontinuities.load(Ordering::Relaxed)
    }

    /// Longest host-clock gap between two callbacks so far (ns).
    pub fn max_gap_ns(&self) -> u64 {
        self.max_gap_ns.load(Ordering::Relaxed)
    }
}

/// The silent real-time callback: clears every output and tracks the timeline. No allocation,
/// lock or system call.
#[derive(Debug)]
pub struct FloorCallback {
    tracker: PeriodTracker,
    counters: Arc<FloorCounters>,
}

impl FloorCallback {
    /// A callback and the counters it publishes. Set the stream's sample rate with
    /// [`FloorCallback::set_sample_rate`] before the stream starts.
    pub fn new() -> (Self, Arc<FloorCounters>) {
        let counters = Arc::new(FloorCounters::default());
        (
            Self {
                tracker: PeriodTracker::default(),
                counters: Arc::clone(&counters),
            },
            counters,
        )
    }

    /// The rate the host-clock check uses (the stream's actual rate).
    pub fn set_sample_rate(counters: &FloorCounters, sample_rate: u32) {
        counters
            .sample_rate
            .store(u64::from(sample_rate), Ordering::Relaxed);
    }
}

impl AudioCallback for FloorCallback {
    fn process(&mut self, io: &mut AudioIo<'_>) {
        io.output.clear();
        if self.counters.stopped.load(Ordering::Relaxed) {
            return;
        }
        let rate =
            u32::try_from(self.counters.sample_rate.load(Ordering::Relaxed)).unwrap_or(u32::MAX);
        let missed = self.tracker.observe(
            io.time.sample_position,
            io.time.host_time_ns,
            io.frames,
            io.time.discontinuity,
            rate,
        );
        let c = &self.counters;
        c.callbacks.fetch_add(1, Ordering::Relaxed);
        if missed > 0 {
            c.missed_periods.fetch_add(missed, Ordering::Relaxed);
        }
        c.discontinuities
            .store(self.tracker.discontinuities, Ordering::Relaxed);
        c.max_gap_ns
            .store(self.tracker.max_gap_ns, Ordering::Relaxed);
    }
}

/// One size measured.
#[derive(Debug, Clone, PartialEq)]
pub struct FloorReport {
    /// What the stream ran with (the granted period is `info.buffer_frames`).
    pub info: StreamInfo,
    /// How long the stream ran.
    pub run: Duration,
    /// Callbacks completed.
    pub callbacks: u64,
    /// Periods that never reached the callback.
    pub missed_periods: u64,
    /// Discontinuities without a measurable jump.
    pub discontinuities: u64,
    /// Xruns the backend counted (`None`: the backend cannot tell).
    pub xruns: Option<u64>,
    /// Longest host-clock gap between two callbacks.
    pub max_gap: Duration,
}

impl FloorReport {
    /// Ran, and nothing was lost.
    pub fn is_stable(&self) -> bool {
        self.callbacks > 0
            && self.xruns.unwrap_or(0) == 0
            && self.missed_periods == 0
            && self.discontinuities == 0
    }
}

/// Why a size was not measured.
#[derive(Debug, Clone, PartialEq)]
pub enum FloorError {
    /// The device does not offer this period size.
    NotOffered,
    /// Opening or running the stream failed.
    Io(AudioIoError),
}

impl fmt::Display for FloorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotOffered => f.write_str("not offered by the device"),
            Self::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for FloorError {}

impl From<AudioIoError> for FloorError {
    fn from(err: AudioIoError) -> Self {
        Self::Io(err)
    }
}

/// Opens `config` on `backend` with the silent callback, runs it for at least `run` and until
/// [`MIN_CALLBACKS`] callbacks completed (at most [`CALLBACK_WAIT`] longer), stops and closes it.
/// Blocks for the run. Waiting for callbacks instead of trusting the wall clock keeps the
/// verdict meaningful on a loaded machine, where the device thread may not run for a while.
pub fn measure_buffer(
    backend: &dyn AudioBackend,
    config: &StreamConfig,
    run: Duration,
) -> Result<FloorReport, FloorError> {
    let (callback, counters) = FloorCallback::new();
    FloorCallback::set_sample_rate(&counters, config.sample_rate);
    let mut stream = backend.open_stream(config, Box::new(callback), Box::new(|_| {}))?;
    let info = stream.info().clone();
    FloorCallback::set_sample_rate(&counters, info.sample_rate);
    let xruns_before = stream.xrun_count();
    let started = Instant::now();
    stream.start()?;
    std::thread::sleep(run);
    let deadline = Instant::now() + CALLBACK_WAIT;
    while counters.callbacks() < MIN_CALLBACKS && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    // Freeze the counters first: the periods of the stop itself are not the size's fault.
    counters.stopped.store(true, Ordering::Relaxed);
    let xruns_after = stream.xrun_count();
    let ran = started.elapsed();
    stream.stop()?;
    drop(stream);
    Ok(FloorReport {
        info,
        run: ran,
        callbacks: counters.callbacks(),
        missed_periods: counters.missed_periods(),
        discontinuities: counters.discontinuities(),
        xruns: xruns_before
            .zip(xruns_after)
            .map(|(before, after)| after.saturating_sub(before)),
        max_gap: Duration::from_nanos(counters.max_gap_ns()),
    })
}

/// One size of a [`find_floor`] run.
#[derive(Debug, Clone, PartialEq)]
pub struct FloorStep {
    /// Requested period size.
    pub requested: u32,
    /// The measurement.
    pub result: Result<FloorReport, FloorError>,
}

/// Measures each of `sizes` (`config.buffer_frames` replaced) for `run`, one stream at a time.
/// Sizes `offered` does not accept are skipped without opening the device (`None`: try all).
pub fn find_floor(
    backend: &dyn AudioBackend,
    config: &StreamConfig,
    sizes: &[u32],
    offered: Option<&BufferSizes>,
    run: Duration,
) -> Vec<FloorStep> {
    sizes
        .iter()
        .map(|&requested| {
            let result = if offered.is_some_and(|o| !is_offered(o, requested)) {
                Err(FloorError::NotOffered)
            } else {
                let config = StreamConfig {
                    buffer_frames: requested,
                    ..config.clone()
                };
                measure_buffer(backend, &config, run)
            };
            FloorStep { requested, result }
        })
        .collect()
}

/// The stable measurement with the smallest granted period, if any.
pub fn lowest_stable_buffer(steps: &[FloorStep]) -> Option<&FloorReport> {
    steps
        .iter()
        .filter_map(|s| s.result.as_ref().ok())
        .filter(|r| r.is_stable())
        .min_by_key(|r| r.info.buffer_frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn period_ns(frames: u32) -> u64 {
        u64::from(frames) * 1_000_000_000 / u64::from(RATE)
    }

    #[test]
    fn steady_timeline_misses_nothing() {
        let mut t = PeriodTracker::default();
        for i in 0..100u64 {
            assert_eq!(t.observe(i * 64, i * period_ns(64), 64, false, RATE), 0);
        }
        assert_eq!(t.callbacks, 100);
        assert_eq!(t.missed_periods, 0);
        assert_eq!(t.discontinuities, 0);
        assert_eq!(t.max_gap_ns, period_ns(64));
    }

    #[test]
    fn a_position_jump_and_its_clock_gap_count_once() {
        let mut t = PeriodTracker::default();
        let p = period_ns(64);
        t.observe(0, 0, 64, false, RATE);
        t.observe(64, p, 64, false, RATE);
        // Three periods skipped: the position and the host clock both moved on by four.
        assert_eq!(t.observe(64 * 5, 5 * p, 64, true, RATE), 3);
        assert_eq!(t.missed_periods, 3);
        assert_eq!(t.discontinuities, 0);
    }

    #[test]
    fn a_late_wake_up_without_a_jump_counts_the_periods_it_covered() {
        let mut t = PeriodTracker::default();
        let p = period_ns(128);
        t.observe(0, 0, 128, false, RATE);
        // Woken 1.4 periods late: within tolerance.
        assert_eq!(t.observe(128, p * 14 / 10, 128, false, RATE), 0);
        // Woken three periods after the previous one, position continuous.
        assert_eq!(t.observe(256, p * 14 / 10 + 3 * p, 128, false, RATE), 2);
        assert_eq!(t.missed_periods, 2);
    }

    #[test]
    fn a_bare_discontinuity_is_counted_apart() {
        let mut t = PeriodTracker::default();
        t.observe(0, 0, 32, true, RATE); // the first period has nothing to compare with
        t.observe(32, period_ns(32), 32, true, RATE);
        assert_eq!(t.missed_periods, 0);
        assert_eq!(t.discontinuities, 1);
    }

    #[test]
    fn offered_sizes_follow_the_device_description() {
        let list = BufferSizes::List(vec![132, 160, 1024]);
        assert!(is_offered(&list, 160));
        assert!(!is_offered(&list, 128));
        let fixed = BufferSizes::Range {
            min: 1024,
            max: 1024,
            granularity: 0,
            preferred: 1024,
        };
        assert!(is_offered(&fixed, 1024));
        assert!(!is_offered(&fixed, 64));
        let pow2 = BufferSizes::Range {
            min: 32,
            max: 2048,
            granularity: 0,
            preferred: 256,
        };
        assert!(is_offered(&pow2, 64));
        assert!(!is_offered(&pow2, 96));
        let step = BufferSizes::Range {
            min: 64,
            max: 2048,
            granularity: 8,
            preferred: 512,
        };
        assert!(is_offered(&step, 96));
        assert!(!is_offered(&step, 100));
        assert!(!is_offered(&step, 32));

        assert_eq!(smallest_offered(&list, 2), vec![132, 160]);
        assert_eq!(smallest_offered(&fixed, 4), vec![1024]);
        assert_eq!(smallest_offered(&pow2, 3), vec![32, 64, 128]);
        assert_eq!(smallest_offered(&step, 3), vec![64, 72, 80]);
    }
}
