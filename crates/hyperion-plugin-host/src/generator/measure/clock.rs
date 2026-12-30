//! How long a step may still take on a computer that is busy with something else.
//!
//! The measurement runs at a low priority: while every processor is taken (a build, a video
//! export of another program) its process gets next to no time, and a plug-in that loads well
//! would count as hanging. So the time in which it had no chance to run is not counted, up to
//! [`LONGEST`] times the limit.

use std::time::{Duration, Instant};

/// How much longer than its limit a step may take, whatever the rest of the computer does.
pub(super) const LONGEST: u32 = 5;
/// Shortest time between two looks: the system counts processor time in steps of 1/64 s.
const LOOK: Duration = Duration::from_millis(250);
/// The computer is busy when less than one part in so many of its processor time is free.
const FREE: u32 = 20;

/// Processor time used since some moment in the past.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Usage {
    /// All processors together, idle or not.
    pub total: Duration,
    /// Of it, what nobody used.
    pub idle: Duration,
    /// Of it, what the watched process used.
    pub own: Duration,
}

/// The time of one step.
#[derive(Debug)]
pub(super) struct StepClock {
    begun: Instant,
    /// Counted up to `looked`.
    counted: Duration,
    looked: Instant,
    usage: Option<Usage>,
}

impl StepClock {
    pub(super) fn new() -> Self {
        let now = Instant::now();
        Self {
            begun: now,
            counted: Duration::ZERO,
            looked: now,
            usage: None,
        }
    }

    /// Time since the step began.
    pub(super) fn elapsed(&self) -> Duration {
        self.begun.elapsed()
    }

    /// Whether the step took longer than `limit`. `usage` tells the processor time used until
    /// now; `None` when the system does not tell, then all time counts.
    pub(super) fn is_over(
        &mut self,
        limit: Duration,
        usage: impl FnOnce() -> Option<Usage>,
    ) -> bool {
        let now = Instant::now();
        let passed = now - self.looked;
        if passed >= LOOK || self.usage.is_none() {
            let usage = usage();
            self.counted += counted(passed, self.usage, usage);
            self.looked = now;
            self.usage = usage;
        }
        self.counted >= limit || now - self.begun >= limit * LONGEST
    }
}

/// How much of `passed` the process had for itself.
fn counted(passed: Duration, before: Option<Usage>, now: Option<Usage>) -> Duration {
    let (Some(before), Some(now)) = (before, now) else {
        return passed;
    };
    let total = now.total.saturating_sub(before.total);
    let idle = now.idle.saturating_sub(before.idle);
    if idle * FREE >= total {
        // A processor was free: it waited for something else than its turn.
        passed
    } else {
        now.own.saturating_sub(before.own).min(passed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn usage(total: u64, idle: u64, own: u64) -> Usage {
        Usage {
            total: ms(total),
            idle: ms(idle),
            own: ms(own),
        }
    }

    #[test]
    fn time_without_a_turn_is_not_counted() {
        let start = Some(usage(1_000, 100, 10));
        let after = |idle: u64, own: u64| {
            counted(ms(1_000), start, Some(usage(9_000, 100 + idle, 10 + own)))
        };
        assert_eq!(after(4_000, 20), ms(1_000), "a free computer");
        assert_eq!(after(400, 0), ms(1_000), "one part in twenty was free");
        assert_eq!(after(100, 20), ms(20), "busy: only what it used");
        assert_eq!(after(0, 3_000), ms(1_000), "on several processors");
        assert_eq!(counted(ms(70), None, start), ms(70));
        assert_eq!(counted(ms(70), start, None), ms(70), "not known");
    }

    #[test]
    fn a_step_ends_on_a_busy_computer_too() {
        let mut clock = StepClock::new();
        assert!(!clock.is_over(ms(100), || Some(usage(0, 0, 0))));
        clock.begun = clock.begun.checked_sub(ms(300)).unwrap();
        clock.looked = clock.looked.checked_sub(ms(300)).unwrap();
        assert!(!clock.is_over(ms(100), || Some(usage(4_800, 0, 5))));
        assert!(clock.elapsed() >= ms(300));
        clock.begun = clock.begun.checked_sub(ms(200)).unwrap();
        assert!(clock.is_over(ms(100), || None), "five times the limit");
    }
}
