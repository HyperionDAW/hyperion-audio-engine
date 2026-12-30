//! Adaptive spin of the application's audio thread on a sandboxed block's answer.
//!
//! `wait` spins on `done_seq` before it sleeps on the `done` event; a sleep costs about 10 µs of
//! wake-up when the answer comes. The spin length follows the plug-in: the p90 of its last 64
//! answer times plus [`MARGIN_NS`] when that is at most [`SPIN_CAP_NS`], otherwise
//! [`BASE_SPIN_NS`] (a plug-in slower than the cap is not caught by spinning, so it sleeps as
//! before). The spin ends as soon as the answer is there; the deadline logic is unchanged.
//!
//! RT: a fixed array per instance, an in-place selection every [`REFRESH`] blocks; no
//! allocation, lock or system call.

/// The shortest spin, and the spin of plug-ins slower than the cap.
pub(crate) const BASE_SPIN_NS: u64 = 20_000;
/// The longest spin: answers expected later than this sleep on the event.
pub(crate) const SPIN_CAP_NS: u64 = 150_000;
/// Added to the p90 answer time.
const MARGIN_NS: u64 = 10_000;
/// Answer times kept for the p90.
const WINDOW: usize = 64;
/// The p90 is recomputed every this many blocks.
const REFRESH: usize = 16;

/// How long the application's audio thread spins on a sandboxed block's answer before it sleeps
/// on the `done` event.
#[derive(Debug)]
pub(crate) struct AdaptiveSpin {
    cap_ns: u64,
    answers: [u32; WINDOW],
    len: usize,
    next: usize,
    since_refresh: usize,
    spin_ns: u64,
}

impl AdaptiveSpin {
    /// A fresh estimator with the default cap ([`SPIN_CAP_NS`]); starts at [`BASE_SPIN_NS`].
    pub(crate) fn new() -> Self {
        Self::with_cap(SPIN_CAP_NS)
    }

    /// A fresh estimator spinning at most `cap_ns`.
    pub(crate) fn with_cap(cap_ns: u64) -> Self {
        Self {
            cap_ns,
            answers: [0; WINDOW],
            len: 0,
            next: 0,
            since_refresh: 0,
            spin_ns: BASE_SPIN_NS,
        }
    }

    /// The spin for the next block.
    pub(crate) fn spin_ns(&self) -> u64 {
        self.spin_ns
    }

    /// Records one block's answer time (submit to seen). RT-safe: fixed array, no allocation.
    pub(crate) fn record(&mut self, answer_ns: u64) {
        self.answers[self.next] = u32::try_from(answer_ns).unwrap_or(u32::MAX);
        self.next = (self.next + 1) % WINDOW;
        self.len = (self.len + 1).min(WINDOW);
        self.since_refresh += 1;
        if self.since_refresh < REFRESH {
            return;
        }
        self.since_refresh = 0;
        let mut sorted = self.answers;
        let window = &mut sorted[..self.len];
        let at = (self.len * 9 / 10).min(self.len - 1);
        let p90 = u64::from(*window.select_nth_unstable(at).1);
        let want = p90 + MARGIN_NS;
        // A plug-in slower than the cap is not caught by spinning: keep the short spin.
        self.spin_ns = if want <= self.cap_ns {
            want.max(BASE_SPIN_NS)
        } else {
            BASE_SPIN_NS
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_spin_follows_the_p90_under_the_cap() {
        let mut spin = AdaptiveSpin::new();
        assert_eq!(spin.spin_ns(), BASE_SPIN_NS);
        for i in 0..64u64 {
            // 56 at 30 µs, 8 at 60 µs: the p90 (index 57 of 64) is a slow one.
            spin.record(if i % 8 == 7 { 60_000 } else { 30_000 });
        }
        assert_eq!(spin.spin_ns(), 60_000 + MARGIN_NS);
        // 60 at 30 µs, 4 at 60 µs: the p90 is a fast one.
        for i in 0..64u64 {
            spin.record(if i % 16 == 15 { 60_000 } else { 30_000 });
        }
        assert_eq!(spin.spin_ns(), 30_000 + MARGIN_NS);
        // A plug-in slower than the cap: back to the short spin.
        for _ in 0..64 {
            spin.record(400_000);
        }
        assert_eq!(spin.spin_ns(), BASE_SPIN_NS);
        // A fast one: the floor stays.
        for _ in 0..64 {
            spin.record(1_000);
        }
        assert_eq!(spin.spin_ns(), BASE_SPIN_NS);
    }

    #[test]
    fn the_spin_never_leaves_its_bounds() {
        let mut spin = AdaptiveSpin::new();
        for answer in [0u64, 5_000, 139_000, 140_000, 141_000, u64::MAX] {
            for _ in 0..REFRESH {
                spin.record(answer);
            }
            assert!(
                (BASE_SPIN_NS..=SPIN_CAP_NS).contains(&spin.spin_ns()),
                "{answer}"
            );
        }
    }
}
