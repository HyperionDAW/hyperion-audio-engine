//! Order statistics and histograms for timing measurements.

use std::fmt;
use std::time::Duration;

/// Summary of a set of durations (nearest-rank percentiles).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    /// Number of samples.
    pub count: usize,
    /// Smallest sample.
    pub min: Duration,
    /// Arithmetic mean.
    pub mean: Duration,
    /// Median.
    pub p50: Duration,
    /// 90th percentile.
    pub p90: Duration,
    /// 99th percentile.
    pub p99: Duration,
    /// 99.9th percentile.
    pub p999: Duration,
    /// Largest sample.
    pub max: Duration,
}

/// Nearest-rank percentile `p` (0–100) of ascending `sorted`; 0 for an empty slice.
pub fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    sorted[nearest_rank(sorted.len(), p) - 1]
}

/// 1-based nearest rank of percentile `p` (0–100) among `n ≥ 1` sorted samples.
pub(crate) fn nearest_rank(n: usize, p: f64) -> usize {
    // The epsilon keeps decimal percentiles such as 99.9 from rounding up a whole rank.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // 0 ≤ rank ≤ n
    let rank = (p.clamp(0.0, 100.0) * n as f64 / 100.0 - 1e-9)
        .ceil()
        .max(0.0) as usize;
    rank.clamp(1, n)
}

impl Stats {
    /// Sorts `nanos` in place and summarises it.
    pub fn from_nanos(nanos: &mut [u64]) -> Self {
        if nanos.is_empty() {
            return Self::default();
        }
        nanos.sort_unstable();
        let sum: u128 = nanos.iter().map(|&v| u128::from(v)).sum();
        let mean = u64::try_from(sum / nanos.len() as u128).unwrap_or(u64::MAX);
        let p = |q| Duration::from_nanos(percentile(nanos, q));
        Self {
            count: nanos.len(),
            min: Duration::from_nanos(nanos[0]),
            mean: Duration::from_nanos(mean),
            p50: p(50.0),
            p90: p(90.0),
            p99: p(99.0),
            p999: p(99.9),
            max: Duration::from_nanos(nanos[nanos.len() - 1]),
        }
    }
}

/// Formats a duration in microseconds with one decimal (`12.3 µs`).
pub fn fmt_micros(d: Duration) -> String {
    format!("{:.1} µs", d.as_secs_f64() * 1e6)
}

impl fmt::Display for Stats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "n={} min {} p50 {} p90 {} p99 {} p99.9 {} max {} mean {}",
            self.count,
            fmt_micros(self.min),
            fmt_micros(self.p50),
            fmt_micros(self.p90),
            fmt_micros(self.p99),
            fmt_micros(self.p999),
            fmt_micros(self.max),
            fmt_micros(self.mean),
        )
    }
}

/// Histogram with fixed bucket edges. Bucket `i` covers `[edge[i-1], edge[i])` (the first starts
/// at −∞ in principle, shown as 0); values at or above the last edge go to an overflow bucket.
/// Adding a value never allocates.
#[derive(Debug, Clone, PartialEq)]
pub struct Histogram {
    edges: Vec<f64>,
    counts: Vec<u64>,
}

impl Histogram {
    /// Histogram with ascending upper `edges` plus an overflow bucket.
    pub fn new(mut edges: Vec<f64>) -> Self {
        edges.sort_by(f64::total_cmp);
        let counts = vec![0; edges.len() + 1];
        Self { edges, counts }
    }

    /// `buckets` buckets of width `step` starting at 0, plus overflow.
    pub fn linear(step: f64, buckets: usize) -> Self {
        Self::new((1..=buckets).map(|i| step * i as f64).collect())
    }

    /// Counts `value` (NaN goes to the overflow bucket).
    #[inline]
    pub fn add(&mut self, value: f64) {
        let i = self.edges.partition_point(|&e| e <= value);
        let i = if value.is_nan() { self.edges.len() } else { i };
        self.counts[i] += 1;
    }

    /// Total count.
    pub fn total(&self) -> u64 {
        self.counts.iter().sum()
    }

    /// `(low, high, count)` per bucket; the overflow bucket has `high = ∞`.
    pub fn buckets(&self) -> impl Iterator<Item = (f64, f64, u64)> + '_ {
        self.counts.iter().enumerate().map(|(i, &c)| {
            let lo = if i == 0 { 0.0 } else { self.edges[i - 1] };
            let hi = self.edges.get(i).copied().unwrap_or(f64::INFINITY);
            (lo, hi, c)
        })
    }
}

impl fmt::Display for Histogram {
    /// One line per non-empty bucket with a bar scaled to the largest bucket.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let max = self.counts.iter().copied().max().unwrap_or(0).max(1);
        for (lo, hi, count) in self.buckets().filter(|b| b.2 > 0) {
            let bar = usize::try_from(count * 40 / max).unwrap_or(40).max(1);
            writeln!(f, "  [{lo:7.1}, {hi:7.1}) {:<40} {count}", "#".repeat(bar))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_nearest_rank() {
        let mut v: Vec<u64> = (1..=1000).rev().collect();
        let s = Stats::from_nanos(&mut v);
        assert_eq!(s.count, 1000);
        assert_eq!(s.min, Duration::from_nanos(1));
        assert_eq!(s.p50, Duration::from_nanos(500));
        assert_eq!(s.p99, Duration::from_nanos(990));
        assert_eq!(s.p999, Duration::from_nanos(999));
        assert_eq!(s.max, Duration::from_nanos(1000));
        assert_eq!(s.mean, Duration::from_nanos(500)); // 500.5 truncated
        assert_eq!(percentile(&[], 50.0), 0);
        assert_eq!(percentile(&[7], 0.0), 7);
        assert_eq!(Stats::from_nanos(&mut []), Stats::default());
        assert!(s.to_string().contains("p99.9 1.0 µs"));
    }

    #[test]
    fn histogram_buckets() {
        let mut h = Histogram::linear(10.0, 3);
        for v in [0.0, 9.9, 10.0, 25.0, 30.0, 1e9, f64::NAN] {
            h.add(v);
        }
        let b: Vec<_> = h.buckets().map(|(_, _, c)| c).collect();
        assert_eq!(b, [2, 1, 1, 3]);
        assert_eq!(h.total(), 7);
        let text = h.to_string();
        assert_eq!(text.lines().count(), 4);
        assert!(text.contains("inf"));
    }
}
