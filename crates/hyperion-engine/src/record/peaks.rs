//! Live peaks of the takes being recorded, for the growing clip's waveform.
//!
//! The audio thread publishes one entry per captured piece (one per device callback unless a
//! loop wrap or a punch point splits it) into a preallocated ring of the track's lane; the
//! control side copies the entries out. Each entry carries a serial that is cleared while it is
//! rewritten, so a reader never pairs an old range with a new peak. Rings are allocated on the
//! control side when a track is first armed and live as long as the recorder.

use core::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::OnceLock;

/// Entries kept per armed track (legacy 65536). At one entry per 512-frame callback this is
/// about 11 minutes at 48 kHz; older entries are overwritten.
pub const LIVE_PEAK_CAPACITY: usize = 65_536;

/// The loudest sample of one captured stretch of a take being recorded.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LivePeak {
    /// Timeline sample of the stretch's first frame (latency compensated: where the audio lands
    /// in the take). Later passes of a loop recording cover the same range again.
    pub first_frame: i64,
    /// Timeline sample one past the stretch's last frame.
    pub end_frame: i64,
    /// Largest absolute sample over the recorded channels.
    pub peak: f32,
}

#[derive(Debug, Default)]
struct Entry {
    /// `n + 1` for the `n`-th entry ever published, 0 while it is being written.
    serial: AtomicU64,
    first: AtomicI64,
    end: AtomicI64,
    peak: AtomicU32,
}

/// One track lane's ring.
#[derive(Debug)]
pub(crate) struct PeakRing {
    entries: Box<[Entry]>,
    /// Entries ever published.
    count: AtomicU64,
    /// Entries of earlier takes (the copy starts here).
    start: AtomicU64,
}

impl PeakRing {
    fn new(capacity: usize) -> Self {
        Self {
            entries: (0..capacity.max(1)).map(|_| Entry::default()).collect(),
            count: AtomicU64::new(0),
            start: AtomicU64::new(0),
        }
    }

    /// Forgets the entries published so far (a new take, or the lane given to another track).
    /// Real-time safe.
    pub(crate) fn reset(&self) {
        self.start
            .store(self.count.load(Ordering::SeqCst), Ordering::SeqCst);
    }

    /// Publishes `[first, end)` with `peak`. Audio thread only (one writer). Real-time safe.
    pub(crate) fn publish(&self, first: i64, end: i64, peak: f32) {
        let n = self.count.load(Ordering::Relaxed);
        let len = self.entries.len() as u64;
        #[allow(
            clippy::cast_possible_truncation,
            reason = "the index is below the ring length"
        )]
        let Some(entry) = self.entries.get((n % len) as usize) else {
            return;
        };
        entry.serial.store(0, Ordering::SeqCst);
        entry.first.store(first, Ordering::SeqCst);
        entry.end.store(end, Ordering::SeqCst);
        entry.peak.store(peak.to_bits(), Ordering::SeqCst);
        entry.serial.store(n + 1, Ordering::SeqCst);
        self.count.store(n + 1, Ordering::SeqCst);
    }

    /// Rewrites the newest entry (a stretch that grew within the same callback). Audio thread
    /// only. Real-time safe.
    pub(crate) fn rewrite_last(&self, first: i64, end: i64, peak: f32) {
        let n = self.count.load(Ordering::Relaxed);
        if n == 0 || n <= self.start.load(Ordering::Relaxed) {
            self.publish(first, end, peak);
            return;
        }
        let len = self.entries.len() as u64;
        #[allow(
            clippy::cast_possible_truncation,
            reason = "the index is below the ring length"
        )]
        let Some(entry) = self.entries.get(((n - 1) % len) as usize) else {
            return;
        };
        entry.serial.store(0, Ordering::SeqCst);
        entry.first.store(first, Ordering::SeqCst);
        entry.end.store(end, Ordering::SeqCst);
        entry.peak.store(peak.to_bits(), Ordering::SeqCst);
        entry.serial.store(n, Ordering::SeqCst);
    }

    /// Replaces `out` with the entries of the current take, oldest first. Control side.
    fn copy_into(&self, out: &mut Vec<LivePeak>) {
        out.clear();
        let total = self.count.load(Ordering::SeqCst);
        let len = self.entries.len() as u64;
        let first = self
            .start
            .load(Ordering::SeqCst)
            .max(total.saturating_sub(len));
        #[allow(clippy::cast_possible_truncation, reason = "at most the ring length")]
        out.reserve(total.saturating_sub(first) as usize);
        for n in first..total {
            #[allow(
                clippy::cast_possible_truncation,
                reason = "the index is below the ring length"
            )]
            let Some(entry) = self.entries.get((n % len) as usize) else {
                continue;
            };
            if entry.serial.load(Ordering::SeqCst) != n + 1 {
                continue;
            }
            let peak = LivePeak {
                first_frame: entry.first.load(Ordering::SeqCst),
                end_frame: entry.end.load(Ordering::SeqCst),
                peak: f32::from_bits(entry.peak.load(Ordering::SeqCst)),
            };
            // A wrap of the ring while reading must not pair an old range with a new peak.
            if entry.serial.load(Ordering::SeqCst) == n + 1 {
                out.push(peak);
            }
        }
    }
}

/// The rings of every audio lane, shared by the recorder's two halves. A lane's ring is
/// allocated by the control side the first time a track takes the lane.
#[derive(Debug)]
pub(crate) struct PeakTable {
    lanes: Box<[OnceLock<PeakRing>]>,
    capacity: usize,
}

impl PeakTable {
    pub(crate) fn new(lanes: usize, capacity: usize) -> Self {
        Self {
            lanes: (0..lanes.max(1)).map(|_| OnceLock::new()).collect(),
            capacity,
        }
    }

    /// Number of lanes.
    pub(crate) fn lanes(&self) -> usize {
        self.lanes.len()
    }

    /// The ring of `lane`, allocating it on first use. Control side only.
    pub(crate) fn ring_or_init(&self, lane: usize) -> Option<&PeakRing> {
        self.lanes
            .get(lane)
            .map(|cell| cell.get_or_init(|| PeakRing::new(self.capacity)))
    }

    /// The ring of `lane` if it was allocated. Real-time safe (one atomic load).
    pub(crate) fn ring(&self, lane: usize) -> Option<&PeakRing> {
        self.lanes.get(lane).and_then(OnceLock::get)
    }

    /// Replaces `out` with the peaks of `lane`'s current take; `false` (and `out` empty) when
    /// there are none.
    pub(crate) fn copy(&self, lane: usize, out: &mut Vec<LivePeak>) -> bool {
        match self.ring(lane) {
            Some(ring) => ring.copy_into(out),
            None => out.clear(),
        }
        !out.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_come_out_oldest_first_and_a_reset_starts_a_new_take() {
        let table = PeakTable::new(2, 4);
        let mut out = vec![LivePeak {
            first_frame: 9,
            end_frame: 9,
            peak: 9.0,
        }];
        // An unused lane has nothing.
        assert!(!table.copy(1, &mut out));
        assert!(out.is_empty());
        let ring = table.ring_or_init(0).unwrap();
        ring.publish(0, 256, 0.5);
        ring.publish(256, 512, 0.25);
        assert!(table.copy(0, &mut out));
        assert_eq!(
            out,
            [
                LivePeak {
                    first_frame: 0,
                    end_frame: 256,
                    peak: 0.5
                },
                LivePeak {
                    first_frame: 256,
                    end_frame: 512,
                    peak: 0.25
                }
            ]
        );
        // Past the capacity only the newest entries are left.
        for k in 2..7 {
            ring.publish(k * 256, (k + 1) * 256, 0.1);
        }
        table.copy(0, &mut out);
        let firsts: Vec<i64> = out.iter().map(|p| p.first_frame).collect();
        assert_eq!(firsts, [768, 1024, 1280, 1536]);
        // A new take starts empty.
        ring.reset();
        assert!(!table.copy(0, &mut out));
        ring.publish(4096, 4352, 1.0);
        table.copy(0, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].first_frame, 4096);
        assert!(table.ring(5).is_none() && table.ring_or_init(5).is_none());
        // The newest entry grows in place.
        ring.rewrite_last(4096, 4608, 0.5);
        table.copy(0, &mut out);
        assert_eq!(
            out,
            [LivePeak {
                first_frame: 4096,
                end_frame: 4608,
                peak: 0.5
            }]
        );
        // Right after a reset there is nothing to grow: it is a new entry.
        ring.reset();
        ring.rewrite_last(9000, 9100, 0.2);
        table.copy(0, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].first_frame, 9000);
    }

    #[test]
    fn an_entry_being_rewritten_is_left_out() {
        let table = PeakTable::new(1, 2);
        let ring = table.ring_or_init(0).unwrap();
        ring.publish(0, 10, 0.5);
        ring.publish(10, 20, 0.5);
        // The writer is in the middle of entry 2 (slot 0): its serial is cleared.
        ring.entries[0].serial.store(0, Ordering::SeqCst);
        let mut out = Vec::new();
        table.copy(0, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].first_frame, 10);
    }
}
