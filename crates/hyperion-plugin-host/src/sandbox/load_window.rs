//! The load window of a sandboxed plug-in: the time after its creation, a prepare, a state or
//! preset load or a program change in which it may still be reading its library, and what a hang
//! may last in it ([`crate::load_limits`]).
//!
//! The window is open for at least the plug-in's load limit after the last load step, and for
//! audio blocks also until the plug-in answered one after it: an instrument loaded into a
//! resting engine may read its samples on its first block, long after the load. A hang seen
//! while the window is open may last the load limit; every other hang keeps its plain, short
//! limit.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::exit_log::KillDetail;

/// A time limit of a call, and whether the load window made it longer (for the exit log).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Limit {
    pub(super) time: Duration,
    /// The plug-in was loading.
    pub(super) loading: bool,
}

impl Limit {
    /// `time`, outside a load.
    pub(super) const fn plain(time: Duration) -> Self {
        Self {
            time,
            loading: false,
        }
    }
}

fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

/// The window of one instance. Plain atomics: any thread may ask, none waits.
#[derive(Debug)]
pub(super) struct LoadWindow {
    born: Instant,
    /// The plug-in's load limit in milliseconds; 0: it gets no extra time
    /// ([`super::SandboxConfig::load_limits`] is `None`).
    limit_ms: AtomicU64,
    ceiling: Duration,
    /// Milliseconds from `born` to the last load step, plus one; 0 before the first.
    opened_ms: AtomicU64,
    /// Blocks answered at the last load step (the region's `done_seq`).
    answered: AtomicU64,
}

impl LoadWindow {
    /// The window of an instance created now. `limits` as configured; the plug-in's own limit
    /// follows with [`Self::set_limit`], until then a small module's holds.
    pub(super) fn new(limits: Option<&crate::load_limits::LoadLimits>) -> Self {
        Self {
            born: Instant::now(),
            limit_ms: AtomicU64::new(limits.map_or(0, |l| millis(l.base.min(l.ceiling)))),
            ceiling: limits.map_or(Duration::ZERO, |l| l.ceiling),
            opened_ms: AtomicU64::new(0),
            answered: AtomicU64::new(0),
        }
    }

    pub(super) fn set_limit(&self, limit: Duration) {
        self.limit_ms.store(millis(limit), Ordering::Release);
    }

    fn limit(&self) -> Duration {
        Duration::from_millis(self.limit_ms.load(Ordering::Acquire))
    }

    /// A load step begins or ended now; `answered` blocks were answered so far.
    pub(super) fn open(&self, answered: u64) {
        self.answered.store(answered, Ordering::Release);
        self.opened_ms
            .store(millis(self.born.elapsed()) + 1, Ordering::Release);
    }

    /// When the last load step was.
    fn opened(&self) -> Option<Instant> {
        let ms = self.opened_ms.load(Ordering::Acquire).checked_sub(1)?;
        self.born.checked_add(Duration::from_millis(ms))
    }

    /// Whether the window is open for calls and the editor.
    pub(super) fn is_open(&self) -> bool {
        self.opened().is_some_and(|at| at.elapsed() < self.limit())
    }

    /// Whether the window is open for audio blocks, of which `answered` were answered so far.
    pub(super) fn is_open_for_blocks(&self, answered: u64) -> bool {
        self.is_open()
            || (!self.limit().is_zero()
                && self.opened().is_some()
                && self.answered.load(Ordering::Acquire) == answered)
    }

    /// The limit of a call that has `time` outside a load.
    pub(super) fn extend(&self, time: Duration) -> Limit {
        if self.is_open() {
            Limit {
                time: time.max(self.limit()),
                loading: true,
            }
        } else {
            Limit::plain(time)
        }
    }

    /// What a hang that may last `plain` outside a load may last now.
    pub(super) fn patience(&self, plain: Duration) -> Patience {
        Patience {
            plain,
            loading: self.limit().max(plain),
            ceiling: self.ceiling.max(self.limit()).max(plain),
            opened: self.opened(),
        }
    }
}

/// How long a hang may last ([`HangClock::look`]).
#[derive(Debug, Clone, Copy)]
pub(super) struct Patience {
    /// Outside a load.
    pub(super) plain: Duration,
    /// While the plug-in loads, from the later of the hang's start and the last load step.
    pub(super) loading: Duration,
    /// While the plug-in loads, from the hang's start, however many load steps follow.
    pub(super) ceiling: Duration,
    /// The last load step.
    pub(super) opened: Option<Instant>,
}

/// Times one hang: from the first look that saw it to the look that ends it.
#[derive(Debug, Default)]
pub(super) struct HangClock(Option<Hang>);

#[derive(Debug)]
struct Hang {
    /// What stands still (the heartbeat of the audio loop); another value is another hang.
    beat: u64,
    since: Instant,
    /// The load window was open at a look during it: it keeps the longer limit, so a load is
    /// not cut off when the window closes behind it.
    loading: bool,
}

impl HangClock {
    /// One look: `hanging` holds what stands still, `None` when nothing does; `open` is whether
    /// the load window is open. `Some` when the hang is over its limit.
    pub(super) fn look(
        &mut self,
        now: Instant,
        hanging: Option<u64>,
        open: bool,
        patience: &Patience,
    ) -> Option<KillDetail> {
        self.look_back(now, Duration::ZERO, hanging, open, patience)
    }

    /// [`Self::look`] at a hang that has lasted `standing` when it is first seen.
    pub(super) fn look_back(
        &mut self,
        now: Instant,
        standing: Duration,
        hanging: Option<u64>,
        open: bool,
        patience: &Patience,
    ) -> Option<KillDetail> {
        let Some(beat) = hanging else {
            self.0 = None;
            return None;
        };
        if self.0.as_ref().is_none_or(|hang| hang.beat != beat) {
            self.0 = Some(Hang {
                beat,
                since: now.checked_sub(standing).unwrap_or(now),
                loading: false,
            });
        }
        let hang = self.0.as_mut()?;
        hang.loading |= open;
        let total = now.saturating_duration_since(hang.since);
        let (waited, limit) = if hang.loading {
            let from = patience.opened.map_or(hang.since, |at| at.max(hang.since));
            (now.saturating_duration_since(from), patience.loading)
        } else {
            (total, patience.plain)
        };
        let limit = if waited >= limit {
            limit
        } else if hang.loading && total >= patience.ceiling {
            patience.ceiling
        } else {
            return None;
        };
        Some(KillDetail {
            elapsed: total,
            limit,
            loading: hang.loading,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::load_limits::LoadLimits;

    const fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    fn patience(opened: Option<Instant>) -> Patience {
        Patience {
            plain: secs(2),
            loading: secs(30),
            ceiling: secs(180),
            opened,
        }
    }

    #[test]
    fn a_hang_outside_a_load_ends_at_the_plain_limit() {
        let mut clock = HangClock::default();
        let t = Instant::now();
        let p = patience(None);
        assert_eq!(clock.look(t, Some(7), false, &p), None);
        // The audio loop went round, then nothing hung: neither is one long hang.
        assert_eq!(clock.look(t + secs(3), Some(8), false, &p), None);
        assert_eq!(clock.look(t + secs(4), None, false, &p), None);
        assert_eq!(clock.look(t + secs(5), Some(8), false, &p), None);
        assert_eq!(clock.look(t + secs(6), Some(8), false, &p), None);
        let over = clock.look(t + secs(7), Some(8), false, &p).unwrap();
        assert_eq!(
            over,
            KillDetail {
                elapsed: secs(2),
                limit: secs(2),
                loading: false
            }
        );
    }

    /// A hang that began in the window keeps the longer limit after the window closed.
    #[test]
    fn a_hang_seen_in_the_window_ends_at_the_load_limit() {
        let mut clock = HangClock::default();
        let t = Instant::now();
        let p = patience(Some(t));
        assert_eq!(clock.look(t + secs(20), Some(1), true, &p), None);
        assert_eq!(clock.look(t + secs(49), Some(1), false, &p), None);
        let over = clock.look(t + secs(50), Some(1), false, &p).unwrap();
        assert_eq!((over.elapsed, over.limit), (secs(30), secs(30)));
        assert!(over.loading);
    }

    /// Windows reports a hung window only after 5 s: outside a load it is over its limit at the
    /// first look, during one the load limit counts from the hang's own start.
    #[test]
    fn a_hang_seen_late_counts_from_its_start() {
        let t = Instant::now() + secs(100);
        let p = Patience {
            plain: secs(5),
            ..patience(None)
        };
        let mut clock = HangClock::default();
        let over = clock.look_back(t, secs(5), Some(0), false, &p).unwrap();
        assert_eq!((over.elapsed, over.limit), (secs(5), secs(5)));
        let mut clock = HangClock::default();
        assert_eq!(clock.look_back(t, secs(5), Some(0), true, &p), None);
        assert_eq!(
            clock.look_back(t + secs(24), secs(5), Some(0), false, &p),
            None
        );
        let over = clock.look_back(t + secs(25), secs(5), Some(0), false, &p);
        assert_eq!(over.unwrap().elapsed, secs(30));
    }

    /// A load step during the hang (a state loaded on the main thread) starts its time again,
    /// but not beyond the ceiling.
    #[test]
    fn load_steps_during_a_hang_extend_it_up_to_the_ceiling() {
        let mut clock = HangClock::default();
        let t = Instant::now();
        for step in 0..9 {
            let at = t + secs(20 * step);
            assert_eq!(clock.look(at, Some(1), true, &patience(Some(at))), None);
        }
        let at = t + secs(180);
        let over = clock
            .look(at, Some(1), true, &patience(Some(at)))
            .expect("the ceiling ends it");
        assert_eq!((over.elapsed, over.limit), (secs(180), secs(180)));
    }

    #[test]
    fn the_window_opens_with_a_load_and_waits_for_a_block() {
        let limits = LoadLimits {
            base: Duration::from_millis(80),
            ..LoadLimits::default()
        };
        let window = LoadWindow::new(Some(&limits));
        assert!(!window.is_open() && !window.is_open_for_blocks(0));
        window.open(5);
        assert!(window.is_open() && window.is_open_for_blocks(9));
        let long = window.extend(Duration::from_millis(10));
        assert_eq!((long.time, long.loading), (limits.base, true));
        assert_eq!(window.extend(secs(60)).time, secs(60), "never shorter");
        std::thread::sleep(Duration::from_millis(100));
        assert!(!window.is_open());
        assert!(window.is_open_for_blocks(5), "no block answered yet");
        assert!(!window.is_open_for_blocks(6));
        assert_eq!(window.extend(secs(1)), Limit::plain(secs(1)));
        window.open(6);
        assert!(window.is_open(), "the next load opens it again");
    }

    #[test]
    fn without_load_limits_nothing_changes() {
        let window = LoadWindow::new(None);
        window.open(0);
        assert!(!window.is_open() && !window.is_open_for_blocks(0));
        assert_eq!(window.extend(secs(1)), Limit::plain(secs(1)));
        assert_eq!(window.patience(secs(2)).loading, secs(2));
    }
}
