//! Stage times of sandboxed blocks, for measuring the transport (feature `sandbox-timing`, off by
//! default and not in the application's feature set). The application's audio thread records one
//! [`BlockStages`] per synchronous block into a fixed ring of atomics (no allocation, no lock);
//! a benchmark reads them with [`take_stages`] after its run.
//!
//! All times are [`hyperion_rt::clock::HostTime`] nanoseconds (QPC on Windows), which is one
//! clock for every process, so the sandbox's stamps compare with the application's.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Blocks kept; older ones are overwritten.
pub const CAPACITY: usize = 1 << 15;
/// Stamps per block.
const STAMPS: usize = 7;

/// The stamps of one synchronous block, in order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlockStages {
    /// The application entered the exchange.
    pub enter: u64,
    /// The application published the request and is about to signal the sandbox.
    pub submit: u64,
    /// The sandbox audio thread woke and saw the request.
    pub woke: u64,
    /// The sandbox called the plug-in.
    pub start: u64,
    /// The plug-in returned (the sandbox then publishes the answer).
    pub end: u64,
    /// The application saw the answer.
    pub resumed: u64,
    /// The application finished copying the result.
    pub exit: u64,
}

impl BlockStages {
    /// Submit copies and event encoding (`enter → submit`).
    pub fn copy_in(&self) -> u64 {
        self.submit.saturating_sub(self.enter)
    }
    /// Wake-up into the sandbox (`submit → woke`).
    pub fn wake_in(&self) -> u64 {
        self.woke.saturating_sub(self.submit)
    }
    /// Sandbox decoding before the plug-in (`woke → start`).
    pub fn decode(&self) -> u64 {
        self.start.saturating_sub(self.woke)
    }
    /// The plug-in's own call (`start → end`).
    pub fn plugin(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }
    /// Answer back to the application (`end → resumed`).
    pub fn wake_back(&self) -> u64 {
        self.resumed.saturating_sub(self.end)
    }
    /// Copying the result out (`resumed → exit`).
    pub fn copy_out(&self) -> u64 {
        self.exit.saturating_sub(self.resumed)
    }
}

#[allow(
    clippy::declare_interior_mutable_const,
    reason = "array initialiser of the static ring only"
)]
const ZERO: AtomicU64 = AtomicU64::new(0);
/// Ring of `CAPACITY` blocks of `STAMPS` values.
static RING: [AtomicU64; CAPACITY * STAMPS] = [ZERO; CAPACITY * STAMPS];
/// Blocks written so far.
static WRITTEN: AtomicUsize = AtomicUsize::new(0);

/// Records one block (application audio thread: relaxed stores only).
pub(crate) fn record(stages: &BlockStages) {
    let slot = WRITTEN.fetch_add(1, Ordering::Relaxed) % CAPACITY;
    let base = slot * STAMPS;
    let values = [
        stages.enter,
        stages.submit,
        stages.woke,
        stages.start,
        stages.end,
        stages.resumed,
        stages.exit,
    ];
    for (i, v) in values.into_iter().enumerate() {
        RING[base + i].store(v, Ordering::Relaxed);
    }
}

/// The blocks recorded since the last call (at most [`CAPACITY`], oldest first), and clears the
/// count. Call while no sandboxed block runs.
pub fn take_stages() -> Vec<BlockStages> {
    let written = WRITTEN.swap(0, Ordering::AcqRel);
    let kept = written.min(CAPACITY);
    (written - kept..written)
        .map(|n| {
            let base = (n % CAPACITY) * STAMPS;
            let at = |i: usize| RING[base + i].load(Ordering::Relaxed);
            BlockStages {
                enter: at(0),
                submit: at(1),
                woke: at(2),
                start: at(3),
                end: at(4),
                resumed: at(5),
                exit: at(6),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_split_a_block_and_the_ring_keeps_the_latest() {
        let block = BlockStages {
            enter: 100,
            submit: 101,
            woke: 120,
            start: 121,
            end: 131,
            resumed: 140,
            exit: 141,
        };
        assert_eq!(
            (
                block.copy_in(),
                block.wake_in(),
                block.decode(),
                block.plugin(),
                block.wake_back(),
                block.copy_out()
            ),
            (1, 19, 1, 10, 9, 1)
        );
        let _ = take_stages();
        for i in 0..CAPACITY as u64 + 3 {
            record(&BlockStages { enter: i, ..block });
        }
        let taken = take_stages();
        assert_eq!(taken.len(), CAPACITY);
        assert_eq!(taken[0].enter, 3);
        assert_eq!(taken.last().map(|b| b.enter), Some(CAPACITY as u64 + 2));
        assert!(take_stages().is_empty());
    }
}
