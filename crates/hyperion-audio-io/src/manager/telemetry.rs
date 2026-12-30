//! Callback timing telemetry: the counters behind the legacy `[PERF]` line and the measurements
//! the [`Watchdog`](super::Watchdog) reads.
//!
//! The real-time side ([`CallbackTelemetry::begin`] / [`CallbackTelemetry::end`]) only touches
//! atomics. The legacy rules are kept:
//! * a callback that starts more than 1.5 periods after the previous one is *late* (the audio
//!   thread was not scheduled in time);
//! * a callback whose own work takes longer than one period is *slow* (our processing);
//! * counts are cumulative, the maxima reset on every [`CallbackTelemetry::take_report`].
//!
//! One deliberate difference: the gap is measured per stream, so the first callback after a
//! reopen is not counted as late because of the time the device was closed.

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use hyperion_rt::{AtomicF64, HostTime};

/// A callback starting more than this many periods after the previous one is late.
pub const LATE_GAP_PERIODS: f64 = 1.5;

/// Counters shared by the real-time forwarder (writer) and the device manager (reader).
#[derive(Debug)]
pub struct CallbackTelemetry {
    samples: AtomicU64,
    work_ns: AtomicU64,
    active: AtomicBool,
    late: AtomicU64,
    slow: AtomicU64,
    gap_max_ns: AtomicU64,
    work_max_ns: AtomicU64,
    sample_rate: AtomicU32,
    period_frames: AtomicU32,
    xruns: AtomicU64,
    reconnects: AtomicU64,
    realtime_ratio: AtomicF64,
}

impl Default for CallbackTelemetry {
    fn default() -> Self {
        Self {
            samples: AtomicU64::new(0),
            work_ns: AtomicU64::new(0),
            active: AtomicBool::new(false),
            late: AtomicU64::new(0),
            slow: AtomicU64::new(0),
            gap_max_ns: AtomicU64::new(0),
            work_max_ns: AtomicU64::new(0),
            sample_rate: AtomicU32::new(0),
            period_frames: AtomicU32::new(0),
            xruns: AtomicU64::new(0),
            reconnects: AtomicU64::new(0),
            realtime_ratio: AtomicF64::new(1.0),
        }
    }
}

/// Snapshot returned by [`CallbackTelemetry::take_report`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PerfReport {
    /// Callbacks that started more than 1.5 periods after the previous one (cumulative).
    pub late: u64,
    /// Callbacks whose work took longer than one period (cumulative).
    pub slow: u64,
    /// Longest gap between two callback starts since the previous report, in ms.
    pub gap_max_ms: f64,
    /// Longest callback work since the previous report, in ms.
    pub work_max_ms: f64,
    /// Device period in ms (0 while no device runs).
    pub period_ms: f64,
    /// Audio pulled ÷ wall clock over the watchdog's last window (1.0 = real time).
    pub realtime_ratio: f64,
    /// Watchdog reconnect attempts (cumulative).
    pub reconnects: u64,
    /// Xruns reported by the backends (cumulative over every stream the manager opened).
    pub xruns: u64,
}

impl fmt::Display for PerfReport {
    /// The legacy `[PERF]` fragment:
    /// `late=N slow=N gapMax=X.Xms workMax=X.Xms period=X.Xms rt=X.XX reconnects=N`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "late={} slow={} gapMax={:.1}ms workMax={:.1}ms period={:.1}ms rt={:.2} reconnects={}",
            self.late,
            self.slow,
            self.gap_max_ms,
            self.work_max_ms,
            self.period_ms,
            self.realtime_ratio,
            self.reconnects
        )
    }
}

/// Opaque token from [`CallbackTelemetry::begin`] for the matching [`CallbackTelemetry::end`].
#[derive(Debug, Clone, Copy)]
pub struct CallbackStart {
    start: HostTime,
    period_ns: u64,
}

impl CallbackTelemetry {
    /// Fresh counters.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the running format (non-real-time, after a stream opened; 0/0 when closed).
    pub fn set_format(&self, sample_rate: u32, period_frames: u32) {
        self.sample_rate.store(sample_rate, Ordering::Relaxed);
        self.period_frames.store(period_frames, Ordering::Relaxed);
    }

    /// Start of one callback (real-time safe). `last_start` is the forwarder's own state: the
    /// previous callback's start on this stream.
    pub fn begin(
        &self,
        frames: u32,
        now: HostTime,
        last_start: &mut Option<HostTime>,
    ) -> CallbackStart {
        let rate = self.sample_rate.load(Ordering::Relaxed);
        let period_ns = if rate == 0 {
            0
        } else {
            u64::from(frames) * 1_000_000_000 / u64::from(rate)
        };
        if let Some(previous) = *last_start {
            let gap = u64::try_from(now.nanos_since(previous)).unwrap_or(0);
            // gap > 1.5 × period, in integers: 2 × gap > 3 × period.
            if period_ns > 0 && gap.saturating_mul(2) > period_ns.saturating_mul(3) {
                self.late.fetch_add(1, Ordering::Relaxed);
            }
            self.gap_max_ns.fetch_max(gap, Ordering::Relaxed);
        }
        *last_start = Some(now);
        self.samples.fetch_add(u64::from(frames), Ordering::Relaxed);
        self.active.store(true, Ordering::Release);
        CallbackStart {
            start: now,
            period_ns,
        }
    }

    /// End of the callback started with `token` (real-time safe).
    pub fn end(&self, token: CallbackStart, now: HostTime) {
        let work = u64::try_from(now.nanos_since(token.start)).unwrap_or(0);
        self.work_ns.fetch_add(work, Ordering::Relaxed);
        self.active.store(false, Ordering::Release);
        if token.period_ns > 0 && work > token.period_ns {
            self.slow.fetch_add(1, Ordering::Relaxed);
        }
        self.work_max_ns.fetch_max(work, Ordering::Relaxed);
    }

    /// Frames the device pulled through the callback (cumulative).
    pub fn samples(&self) -> u64 {
        self.samples.load(Ordering::Relaxed)
    }

    /// Callback work time in microseconds (cumulative).
    pub fn work_micros(&self) -> u64 {
        self.work_ns.load(Ordering::Relaxed) / 1_000
    }

    /// `true` while a callback is executing.
    pub fn callback_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Adds backend-reported xruns (non-real-time).
    pub fn add_xruns(&self, count: u64) {
        self.xruns.fetch_add(count, Ordering::Relaxed);
    }

    /// Xruns reported so far.
    pub fn xruns(&self) -> u64 {
        self.xruns.load(Ordering::Relaxed)
    }

    pub(crate) fn add_reconnect(&self) {
        self.reconnects.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn set_realtime_ratio(&self, ratio: f64) {
        self.realtime_ratio.store(ratio, Ordering::Relaxed);
    }

    /// Reads the counters and resets the maxima.
    pub fn take_report(&self) -> PerfReport {
        let ms = |ns: u64| ns as f64 / 1_000_000.0;
        let rate = self.sample_rate.load(Ordering::Relaxed);
        let frames = self.period_frames.load(Ordering::Relaxed);
        PerfReport {
            late: self.late.load(Ordering::Relaxed),
            slow: self.slow.load(Ordering::Relaxed),
            gap_max_ms: ms(self.gap_max_ns.swap(0, Ordering::Relaxed)),
            work_max_ms: ms(self.work_max_ns.swap(0, Ordering::Relaxed)),
            period_ms: if rate == 0 {
                0.0
            } else {
                f64::from(frames) * 1000.0 / f64::from(rate)
            },
            realtime_ratio: self.realtime_ratio.load(Ordering::Relaxed),
            reconnects: self.reconnects.load(Ordering::Relaxed),
            xruns: self.xruns.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: f64) -> HostTime {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let nanos = (ms * 1_000_000.0) as u64;
        HostTime::from_nanos(nanos)
    }

    #[test]
    fn late_and_slow_follow_the_legacy_thresholds() {
        let t = CallbackTelemetry::new();
        t.set_format(48_000, 480); // 10 ms period
        let mut last = None;
        // On time, 2 ms of work.
        let s = t.begin(480, at(1000.0), &mut last);
        assert!(t.callback_active());
        t.end(s, at(1002.0));
        assert!(!t.callback_active());
        // 15 ms gap is exactly 1.5 periods: not late. 11 ms of work: slow.
        let s = t.begin(480, at(1015.0), &mut last);
        t.end(s, at(1026.0));
        // 15.1 ms gap: late.
        let s = t.begin(480, at(1030.1), &mut last);
        t.end(s, at(1031.0));
        let report = t.take_report();
        assert_eq!(report.late, 1);
        assert_eq!(report.slow, 1);
        assert!((report.gap_max_ms - 15.1).abs() < 1e-6);
        assert!((report.work_max_ms - 11.0).abs() < 1e-6);
        assert!((report.period_ms - 10.0).abs() < 1e-9);
        assert_eq!(t.samples(), 3 * 480);
        assert_eq!(t.work_micros(), 2_000 + 11_000 + 900);
        // Maxima reset on read, counts do not.
        let again = t.take_report();
        assert_eq!((again.late, again.slow), (1, 1));
        assert!(again.gap_max_ms.abs() < f64::EPSILON);
        assert!(again.work_max_ms.abs() < f64::EPSILON);
    }

    #[test]
    fn report_text_matches_the_legacy_perf_fragment() {
        let t = CallbackTelemetry::new();
        t.set_format(44_100, 512);
        t.set_realtime_ratio(0.996);
        t.add_reconnect();
        t.add_xruns(3);
        let text = t.take_report().to_string();
        assert_eq!(
            text,
            "late=0 slow=0 gapMax=0.0ms workMax=0.0ms period=11.6ms rt=1.00 reconnects=1"
        );
        assert_eq!(t.xruns(), 3);
    }

    #[test]
    fn first_callback_of_a_stream_is_never_late() {
        let t = CallbackTelemetry::new();
        t.set_format(48_000, 64);
        let mut last = None;
        let s = t.begin(64, at(5.0), &mut last);
        t.end(s, at(5.1));
        // New stream after a long pause: fresh `last`.
        let mut last = None;
        let s = t.begin(64, at(9000.0), &mut last);
        t.end(s, at(9000.1));
        assert_eq!(t.take_report().late, 0);
    }
}
