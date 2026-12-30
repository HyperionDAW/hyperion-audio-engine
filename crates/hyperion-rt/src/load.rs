//! CPU load of a periodic real-time callback: time spent processing divided by the time the
//! block represents (`frames / sample_rate`). 1.0 means the callback used its whole budget.
//!
//! [`LoadMeter`] lives on the audio thread and records each callback (RT-safe: no allocation, no
//! lock, no system call beyond reading the clock). [`LoadMonitor`] is a cheap, cloneable reader
//! for telemetry and UI threads.
//!
//! ```
//! use hyperion_rt::load::{LoadConfig, load_meter};
//! let (mut meter, monitor) = load_meter(LoadConfig::new(48_000.0));
//! // in the audio callback:
//! meter.measure(256, || { /* process 256 frames */ });
//! // on the UI thread:
//! let snap = monitor.snapshot();
//! assert_eq!(snap.callbacks, 1);
//! ```

use crate::atomic::AtomicF32;
use crate::clock::HostTime;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;
use std::sync::Arc;

/// Settings for [`load_meter`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoadConfig {
    /// Frames per second used to turn block lengths into time budgets.
    pub sample_rate: f64,
    /// Time constant of the exponential moving average ([`LoadSnapshot::average`]).
    pub smoothing: Duration,
}

impl LoadConfig {
    /// `sample_rate` with a 300 ms smoothing time constant.
    pub fn new(sample_rate: f64) -> Self {
        Self {
            sample_rate,
            smoothing: Duration::from_millis(300),
        }
    }
}

#[derive(Debug, Default)]
struct Shared {
    current: AtomicF32,
    average: AtomicF32,
    peak: AtomicF32,
    overruns: AtomicU64,
    callbacks: AtomicU64,
    busy_ns: AtomicU64,
    budget_ns: AtomicU64,
}

/// Creates the RT-side meter and a reader sharing its state.
pub fn load_meter(config: LoadConfig) -> (LoadMeter, LoadMonitor) {
    let shared = Arc::new(Shared::default());
    (
        LoadMeter {
            shared: Arc::clone(&shared),
            sample_rate: config.sample_rate,
            tau_ns: config.smoothing.as_nanos() as f64,
            average: 0.0,
            alpha_budget_ns: 0,
            alpha: 1.0,
        },
        LoadMonitor { shared },
    )
}

/// RT-side recorder. One per periodic callback; not shared.
///
/// Dropping it frees shared state only if every [`LoadMonitor`] is gone, so drop it off the RT
/// thread (as the stream owner normally does) or keep a monitor alive.
#[derive(Debug)]
pub struct LoadMeter {
    shared: Arc<Shared>,
    sample_rate: f64,
    tau_ns: f64,
    average: f64,
    alpha_budget_ns: u64,
    alpha: f64,
}

impl LoadMeter {
    /// Changes the sample rate used for budgets (e.g. after a device reconfiguration).
    pub fn set_sample_rate(&mut self, sample_rate: f64) {
        self.sample_rate = sample_rate;
    }

    /// Current sample rate.
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Time budget of a block of `frames`, in nanoseconds.
    #[inline]
    #[allow(clippy::cast_possible_truncation)] // a u32 block is far below u64::MAX ns
    pub fn budget_nanos(&self, frames: u32) -> u64 {
        if self.sample_rate > 0.0 {
            (f64::from(frames) * 1e9 / self.sample_rate).round() as u64
        } else {
            0
        }
    }

    /// RT-safe: timestamp to pass to [`finish`](Self::finish).
    #[inline]
    pub fn start(&self) -> HostTime {
        HostTime::now()
    }

    /// RT-safe: records a callback that started at `start` and processed `frames`. Returns its
    /// load.
    #[inline]
    pub fn finish(&mut self, start: HostTime, frames: u32) -> f32 {
        let busy = HostTime::now().saturating_duration_since(start);
        let busy_ns = u64::try_from(busy.as_nanos()).unwrap_or(u64::MAX);
        self.record(busy_ns, self.budget_nanos(frames))
    }

    /// RT-safe: runs `f` for a block of `frames` and records it.
    #[inline]
    pub fn measure<R>(&mut self, frames: u32, f: impl FnOnce() -> R) -> R {
        let start = self.start();
        let result = f();
        self.finish(start, frames);
        result
    }

    /// RT-safe: records `busy_ns` of work against a budget of `budget_ns`. Returns the load
    /// (`busy / budget`; 0 for a zero budget).
    pub fn record(&mut self, busy_ns: u64, budget_ns: u64) -> f32 {
        let load = if budget_ns > 0 {
            busy_ns as f64 / budget_ns as f64
        } else {
            0.0
        };
        if budget_ns != self.alpha_budget_ns {
            // EMA weight for one block of this length: 1 - e^(-budget/tau).
            self.alpha = if self.tau_ns > 0.0 {
                1.0 - (-(budget_ns as f64) / self.tau_ns).exp()
            } else {
                1.0
            };
            self.alpha_budget_ns = budget_ns;
        }
        let first = self.shared.callbacks.load(Ordering::Relaxed) == 0;
        self.average = if first {
            load
        } else {
            self.average + self.alpha * (load - self.average)
        };
        #[allow(clippy::cast_possible_truncation)] // telemetry precision
        let (load32, avg32) = (load as f32, self.average as f32);
        let s = &*self.shared;
        s.current.store(load32, Ordering::Relaxed);
        s.average.store(avg32, Ordering::Relaxed);
        s.peak.fetch_max(load32, Ordering::Relaxed);
        if budget_ns > 0 && busy_ns > budget_ns {
            s.overruns.fetch_add(1, Ordering::Relaxed);
        }
        s.busy_ns.fetch_add(busy_ns, Ordering::Relaxed);
        s.budget_ns.fetch_add(budget_ns, Ordering::Relaxed);
        s.callbacks.fetch_add(1, Ordering::Relaxed);
        load32
    }

    /// A reader for this meter.
    pub fn monitor(&self) -> LoadMonitor {
        LoadMonitor {
            shared: Arc::clone(&self.shared),
        }
    }
}

/// Point-in-time view of a [`LoadMeter`]. Each field is read atomically on its own; fields may
/// come from neighbouring callbacks.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LoadSnapshot {
    /// Load of the most recent callback.
    pub current: f32,
    /// Exponential moving average of the load.
    pub average: f32,
    /// Highest load since the last [`LoadMonitor::take_peak`] (or since creation).
    pub peak: f32,
    /// Callbacks whose processing took longer than their (non-zero) budget.
    pub overruns: u64,
    /// Callbacks recorded.
    pub callbacks: u64,
    /// Total processing time.
    pub total_busy: Duration,
    /// Total budget (audio time processed).
    pub total_budget: Duration,
}

impl LoadSnapshot {
    /// Long-run load: total busy time / total budget.
    pub fn overall(&self) -> f64 {
        let budget = self.total_budget.as_secs_f64();
        if budget > 0.0 {
            self.total_busy.as_secs_f64() / budget
        } else {
            0.0
        }
    }
}

/// Reader side of a [`LoadMeter`]; clone freely.
#[derive(Debug, Clone)]
pub struct LoadMonitor {
    shared: Arc<Shared>,
}

impl LoadMonitor {
    /// Current values.
    pub fn snapshot(&self) -> LoadSnapshot {
        let s = &*self.shared;
        LoadSnapshot {
            current: s.current.load(Ordering::Relaxed),
            average: s.average.load(Ordering::Relaxed),
            peak: s.peak.load(Ordering::Relaxed),
            overruns: s.overruns.load(Ordering::Relaxed),
            callbacks: s.callbacks.load(Ordering::Relaxed),
            total_busy: Duration::from_nanos(s.busy_ns.load(Ordering::Relaxed)),
            total_budget: Duration::from_nanos(s.budget_ns.load(Ordering::Relaxed)),
        }
    }

    /// Returns the peak load since the previous call and starts a new peak window (peak-hold
    /// meters call this once per UI refresh).
    pub fn take_peak(&self) -> f32 {
        self.shared.peak.swap(0.0, Ordering::Relaxed)
    }
}

#[cfg(all(test, not(feature = "loom")))]
#[allow(clippy::float_cmp)] // exact values are representable
mod tests {
    use super::*;

    #[test]
    fn records_load_and_overruns() {
        let (mut meter, monitor) = load_meter(LoadConfig::new(48_000.0));
        assert_eq!(meter.budget_nanos(48), 1_000_000);
        assert_eq!(meter.record(250_000, 1_000_000), 0.25);
        assert_eq!(meter.record(1_500_000, 1_000_000), 1.5);
        assert_eq!(meter.record(500_000, 1_000_000), 0.5);
        let s = monitor.snapshot();
        assert_eq!(s.current, 0.5);
        assert_eq!(s.peak, 1.5);
        assert_eq!(s.overruns, 1);
        assert_eq!(s.callbacks, 3);
        assert_eq!(s.total_busy, Duration::from_micros(2_250));
        assert!((s.overall() - 0.75).abs() < 1e-12);
        assert!(s.average > 0.25 && s.average < 1.5);
        assert_eq!(monitor.take_peak(), 1.5);
        assert_eq!(monitor.snapshot().peak, 0.0);
        meter.record(100_000, 1_000_000);
        assert_eq!(monitor.take_peak(), 0.1);
    }

    #[test]
    fn average_follows_time_constant() {
        let (mut meter, monitor) = load_meter(LoadConfig {
            sample_rate: 48_000.0,
            smoothing: Duration::from_millis(100),
        });
        meter.record(0, 1_000_000);
        // 100 blocks of 1 ms at load 1.0 = one time constant: 1 - 1/e of the step.
        for _ in 0..100 {
            meter.record(1_000_000, 1_000_000);
        }
        let avg = f64::from(monitor.snapshot().average);
        assert!((avg - (1.0 - (-1.0f64).exp())).abs() < 0.01, "{avg}");
    }

    #[test]
    fn zero_budget_and_measure() {
        let (mut meter, monitor) = load_meter(LoadConfig::new(0.0));
        assert_eq!(meter.measure(64, || 7), 7);
        assert_eq!(monitor.snapshot().current, 0.0);
        meter.set_sample_rate(48_000.0);
        assert_eq!(meter.sample_rate(), 48_000.0);
        let start = meter.start();
        std::thread::sleep(Duration::from_millis(2));
        let load = meter.finish(start, 48); // 1 ms budget, ≥ 2 ms busy
        assert!(load >= 2.0, "{load}");
        assert_eq!(meter.monitor().snapshot().overruns, 1);
    }
}
