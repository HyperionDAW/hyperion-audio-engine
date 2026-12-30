//! A fixed-capacity callback profiler for stress runs (matches HyperION 1.x behaviour: the same
//! counts and statistics as its development profiler).
//!
//! [`CallbackProfiler::record`] takes one callback's processing time, its deadline and its
//! output. It allocates nothing, takes no lock and makes no system call, so the same probe can
//! sit around a development audio callback without changing its real-time shape. It counts
//! callbacks, samples, deadline misses and non-finite output samples. It keeps the mean and
//! peak processing time, the mean load (time over deadline) and the output's peak, and the last
//! [`RETAINED_CALLBACKS`] timings for the percentiles.
//!
//! [`CallbackProfiler::snapshot`] sorts a copy of the retained timings for p95 and p99, so it
//! belongs on a non-real-time thread. The percentile is the nearest rank:
//! `sorted[ceil(p * n) - 1]`, the legacy index.
//!
//! [`crate::load::LoadMeter`] is the always-on load meter of the engine; this profiler is the
//! stress runner's fuller report.

/// Callback timings kept for the percentiles (the last ones, as a ring).
pub const RETAINED_CALLBACKS: usize = 8192;

/// What [`CallbackProfiler::snapshot`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ProfileSnapshot {
    /// Callbacks recorded.
    pub callbacks: u64,
    /// Output frames recorded.
    pub samples: u64,
    /// Callbacks that took longer than their deadline.
    pub deadline_misses: u64,
    /// Output samples that were NaN or infinite.
    pub non_finite_samples: u64,
    /// Mean processing time, ms.
    pub mean_callback_ms: f64,
    /// Longest processing time, ms.
    pub peak_callback_ms: f64,
    /// 95th percentile of the retained timings, ms.
    pub p95_callback_ms: f64,
    /// 99th percentile of the retained timings, ms.
    pub p99_callback_ms: f64,
    /// Mean of `100 * time / deadline` over the callbacks that had a deadline.
    pub mean_load_percent: f64,
    /// Largest finite output sample magnitude.
    pub peak_absolute_sample: f32,
}

/// The profiler. Construct it off the audio thread ([`CallbackProfiler::new`] allocates the
/// ring); [`record`](Self::record) is real-time safe.
#[derive(Debug, Clone)]
pub struct CallbackProfiler {
    timings: Box<[f64]>,
    callbacks: u64,
    samples: u64,
    deadline_misses: u64,
    non_finite: u64,
    elapsed_total_ms: f64,
    load_total_percent: f64,
    peak_callback_ms: f64,
    peak_absolute: f32,
}

impl Default for CallbackProfiler {
    fn default() -> Self {
        Self::new()
    }
}

impl CallbackProfiler {
    /// An empty profiler with room for [`RETAINED_CALLBACKS`] timings.
    #[must_use]
    pub fn new() -> Self {
        Self {
            timings: vec![0.0; RETAINED_CALLBACKS].into_boxed_slice(),
            callbacks: 0,
            samples: 0,
            deadline_misses: 0,
            non_finite: 0,
            elapsed_total_ms: 0.0,
            load_total_percent: 0.0,
            peak_callback_ms: 0.0,
            peak_absolute: 0.0,
        }
    }

    /// Records one callback: `elapsed_ms` of processing against `deadline_ms` (no deadline
    /// when it is not positive), and its output, one slice per channel. Real-time safe.
    pub fn record(&mut self, elapsed_ms: f64, deadline_ms: f64, output: &[&[f32]]) {
        let len = self.timings.len() as u64;
        // The remainder is below the ring length, which is a usize.
        #[allow(clippy::cast_possible_truncation)]
        let index = (self.callbacks % len) as usize;
        self.timings[index] = elapsed_ms;
        self.callbacks += 1;
        self.samples += output.first().map_or(0, |c| c.len() as u64);
        self.elapsed_total_ms += elapsed_ms;
        self.peak_callback_ms = self.peak_callback_ms.max(elapsed_ms);
        if deadline_ms > 0.0 {
            self.load_total_percent += 100.0 * elapsed_ms / deadline_ms;
            if elapsed_ms > deadline_ms {
                self.deadline_misses += 1;
            }
        }
        for channel in output {
            for &value in *channel {
                if value.is_finite() {
                    self.peak_absolute = self.peak_absolute.max(value.abs());
                } else {
                    self.non_finite += 1;
                }
            }
        }
    }

    /// The figures so far. Sorts a copy of the retained timings: call it off the audio thread.
    #[must_use]
    pub fn snapshot(&self) -> ProfileSnapshot {
        // Callback counts stay far below 2^53.
        #[allow(clippy::cast_precision_loss)]
        let count = self.callbacks as f64;
        let mut result = ProfileSnapshot {
            callbacks: self.callbacks,
            samples: self.samples,
            deadline_misses: self.deadline_misses,
            non_finite_samples: self.non_finite,
            peak_callback_ms: self.peak_callback_ms,
            peak_absolute_sample: self.peak_absolute,
            ..ProfileSnapshot::default()
        };
        if self.callbacks > 0 {
            result.mean_callback_ms = self.elapsed_total_ms / count;
            result.mean_load_percent = self.load_total_percent / count;
        }
        let retained = usize::try_from(self.callbacks)
            .unwrap_or(usize::MAX)
            .min(self.timings.len());
        if retained > 0 {
            let mut sorted = self.timings[..retained].to_vec();
            sorted.sort_by(f64::total_cmp);
            result.p95_callback_ms = percentile(&sorted, 0.95);
            result.p99_callback_ms = percentile(&sorted, 0.99);
        }
        result
    }
}

/// Nearest rank of a sorted, non-empty list: `sorted[ceil(p * n) - 1]`, clamped to the list.
fn percentile(sorted: &[f64], p: f64) -> f64 {
    // Ranks are small whole numbers.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let rank =
        ((p * sorted.len() as f64).ceil() - 1.0).clamp(0.0, (sorted.len() - 1) as f64) as usize;
    sorted[rank]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp)]

    use super::*;

    #[test]
    fn counts_misses_load_and_the_output() {
        let mut p = CallbackProfiler::new();
        let quiet = [0.25f32; 64];
        let loud = [-0.5f32, f32::NAN, f32::INFINITY, 0.1];
        p.record(1.0, 2.0, &[&quiet, &quiet]);
        p.record(3.0, 2.0, &[&loud, &quiet[..4]]);
        p.record(0.5, 0.0, &[]);
        let s = p.snapshot();
        assert_eq!(s.callbacks, 3);
        assert_eq!(s.samples, 64 + 4);
        assert_eq!(s.deadline_misses, 1);
        assert_eq!(s.non_finite_samples, 2);
        assert_eq!(s.peak_absolute_sample, 0.5);
        assert_eq!(s.peak_callback_ms, 3.0);
        assert!((s.mean_callback_ms - 1.5).abs() < 1e-12);
        // (50 % + 150 %) over three callbacks, as the legacy mean (no-deadline callbacks count).
        assert!((s.mean_load_percent - 200.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn percentiles_use_the_nearest_rank_of_the_retained_ring() {
        let mut p = CallbackProfiler::new();
        assert_eq!(p.snapshot(), ProfileSnapshot::default());
        for i in 1..=100 {
            p.record(f64::from(i), 0.0, &[]);
        }
        let s = p.snapshot();
        assert_eq!(s.p95_callback_ms, 95.0);
        assert_eq!(s.p99_callback_ms, 99.0);
        // Past the ring, only the last RETAINED_CALLBACKS timings count.
        let mut p = CallbackProfiler::new();
        for _ in 0..RETAINED_CALLBACKS {
            p.record(1000.0, 0.0, &[]);
        }
        for _ in 0..RETAINED_CALLBACKS {
            p.record(1.0, 0.0, &[]);
        }
        let s = p.snapshot();
        assert_eq!(s.callbacks, 2 * RETAINED_CALLBACKS as u64);
        assert_eq!(s.p99_callback_ms, 1.0);
        assert_eq!(s.peak_callback_ms, 1000.0);
    }
}
