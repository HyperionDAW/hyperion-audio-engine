//! Fake host clock for deterministic tests of time-driven code (MIDI scheduling, timers,
//! timestamp → sample mapping).

use hyperion_rt::clock::{Clock, HostTime, frames_to_nanos};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Manually advanced clock. Clones share the same time. RT-safe to read.
#[derive(Debug, Clone, Default)]
pub struct FakeClock {
    nanos: Arc<AtomicU64>,
}

impl FakeClock {
    /// Clock starting at `start`.
    pub fn new(start: HostTime) -> Self {
        Self {
            nanos: Arc::new(AtomicU64::new(start.as_nanos())),
        }
    }

    /// Jumps to `t` (may go backwards, to test robustness).
    pub fn set(&self, t: HostTime) {
        self.nanos.store(t.as_nanos(), Ordering::Release);
    }

    /// Moves forward by `d`.
    pub fn advance(&self, d: Duration) {
        let n = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        self.nanos.fetch_add(n, Ordering::AcqRel);
    }

    /// Moves forward by `frames` at `sample_rate` (rounded to the nearest nanosecond).
    pub fn advance_frames(&self, frames: u64, sample_rate: f64) {
        let n = frames_to_nanos(frames as f64, sample_rate);
        self.nanos
            .fetch_add(u64::try_from(n).unwrap_or(0), Ordering::AcqRel);
    }
}

impl Clock for FakeClock {
    fn now(&self) -> HostTime {
        HostTime::from_nanos(self.nanos.load(Ordering::Acquire))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advances_and_shares() {
        let c = FakeClock::new(HostTime::from_nanos(1_000));
        let c2 = c.clone();
        c.advance(Duration::from_micros(2));
        assert_eq!(c2.now().as_nanos(), 3_000);
        c2.advance_frames(48, 48_000.0);
        assert_eq!(c.now().as_nanos(), 1_003_000);
        c.set(HostTime::ZERO);
        assert_eq!(c2.now(), HostTime::ZERO);
        let dynamic: &dyn Clock = &c;
        assert_eq!(dynamic.now(), HostTime::ZERO);
    }
}
