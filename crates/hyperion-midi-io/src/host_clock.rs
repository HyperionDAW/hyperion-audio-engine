//! Monotonic host clock used to timestamp MIDI.
//!
//! The engine maps these timestamps onto audio sample positions using the audio stream's
//! `host_time_ns`, so both sides must read the same clock: [`SystemClock`] is
//! `hyperion_rt::clock::HostTime`. The [`HostClock`] trait stays so tests can drive time by hand
//! ([`ManualClock`]).

use std::sync::Arc;

/// A monotonic nanosecond clock.
pub trait HostClock: core::fmt::Debug + Send + Sync + 'static {
    /// Current time in nanoseconds. Must be monotonic and cheap (no allocation, no locks).
    fn now_ns(&self) -> u64;
}

impl<T: HostClock + ?Sized> HostClock for Arc<T> {
    fn now_ns(&self) -> u64 {
        (**self).now_ns()
    }
}

/// The platform's monotonic clock: `hyperion_rt::clock::HostTime` (QueryPerformanceCounter on
/// Windows, `mach_absolute_time` on macOS, `CLOCK_MONOTONIC` on Linux), the same clock the audio
/// backends report in `StreamTime::host_time_ns`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl HostClock for SystemClock {
    fn now_ns(&self) -> u64 {
        hyperion_rt::clock::HostTime::now().as_nanos()
    }
}

/// A clock driven by hand, for tests.
#[derive(Debug, Default)]
pub struct ManualClock {
    now: std::sync::atomic::AtomicU64,
}

impl ManualClock {
    /// Creates a clock at `ns`.
    pub fn new(ns: u64) -> Self {
        Self {
            now: std::sync::atomic::AtomicU64::new(ns),
        }
    }

    /// Sets the time.
    pub fn set(&self, ns: u64) {
        self.now.store(ns, std::sync::atomic::Ordering::Relaxed);
    }

    /// Advances the time.
    pub fn advance(&self, ns: u64) {
        self.now.fetch_add(ns, std::sync::atomic::Ordering::Relaxed);
    }
}

impl HostClock for ManualClock {
    fn now_ns(&self) -> u64 {
        self.now.load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_clock_is_monotonic_and_advances() {
        let c = SystemClock;
        let a = c.now_ns();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let b = c.now_ns();
        assert!(b >= a + 4_000_000, "{a} -> {b}");
    }

    #[test]
    fn manual_clock_moves_on_demand() {
        let c = ManualClock::new(10);
        c.advance(5);
        assert_eq!(c.now_ns(), 15);
        c.set(100);
        assert_eq!(Arc::new(c).now_ns(), 100);
    }
}
