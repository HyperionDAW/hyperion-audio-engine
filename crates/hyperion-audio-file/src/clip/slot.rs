//! One cache block shared between a disk worker (writer) and the audio thread (reader).
//!
//! The protocol is a single atomic word, so neither side ever waits and no sample is read while it
//! is being written:
//!
//! ```text
//! state = block_index << 8 | PINNED(4) | status(2 bits: EMPTY, LOADING, READY)
//! ```
//!
//! * The audio thread *pins* a `READY` slot holding the block it needs (CAS), copies, then unpins.
//!   If the slot is not ready it does not wait: the caller writes silence and counts an underrun.
//! * A worker *claims* a slot (CAS to `LOADING`) only while it is unpinned. While `LOADING` no
//!   reader can pin it, so the worker has exclusive access to the data.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering};

const EMPTY: u64 = 0;
const LOADING: u64 = 1;
const READY: u64 = 2;
const STATUS_MASK: u64 = 0b11;
const PINNED: u64 = 0b100;
const INDEX_SHIFT: u32 = 8;

fn pack(status: u64, index: u64) -> u64 {
    (index << INDEX_SHIFT) | status
}

/// A planar block of `channels * block_frames` samples plus its ownership word.
pub(crate) struct Slot {
    state: AtomicU64,
    data: UnsafeCell<Box<[f32]>>,
}

// SAFETY: access to `data` is serialized by the `state` protocol described in the module docs: a
// writer holds the slot exclusively between a successful `claim` and `publish`, a reader only
// touches `data` between a successful `pin` and the drop of the guard, and the two cannot overlap.
unsafe impl Sync for Slot {}
// SAFETY: the slot owns its data.
unsafe impl Send for Slot {}

impl Slot {
    pub(super) fn new(samples: usize) -> Self {
        Self {
            state: AtomicU64::new(EMPTY),
            data: UnsafeCell::new(vec![0.0; samples].into_boxed_slice()),
        }
    }

    /// Block index currently published (`READY`), if any. Used by workers to skip loaded blocks.
    pub(super) fn ready_index(&self) -> Option<u64> {
        let s = self.state.load(Ordering::Acquire);
        (s & STATUS_MASK == READY).then_some(s >> INDEX_SHIFT)
    }

    /// Audio-thread side: pins block `index` for reading. Wait-free; `None` if not ready.
    pub(super) fn pin(&self, index: u64) -> Option<PinGuard<'_>> {
        let s = self.state.load(Ordering::Acquire);
        if s & STATUS_MASK != READY || s & PINNED != 0 || s >> INDEX_SHIFT != index {
            return None;
        }
        self.state
            .compare_exchange(s, s | PINNED, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(PinGuard {
            slot: self,
            unpinned: s,
        })
    }

    /// Worker side: takes exclusive ownership of the slot for loading `index`. Fails while the
    /// audio thread has the slot pinned.
    pub(super) fn claim(&self, index: u64) -> Option<ClaimGuard<'_>> {
        let s = self.state.load(Ordering::Acquire);
        if s & PINNED != 0 {
            return None;
        }
        self.state
            .compare_exchange(s, pack(LOADING, index), Ordering::AcqRel, Ordering::Relaxed)
            .ok()?;
        Some(ClaimGuard {
            slot: self,
            index,
            published: false,
        })
    }
}

/// Read access to a pinned block; unpins on drop.
pub(super) struct PinGuard<'a> {
    slot: &'a Slot,
    unpinned: u64,
}

impl PinGuard<'_> {
    /// The block's samples (`channels * block_frames`, planar).
    pub(super) fn data(&self) -> &[f32] {
        // SAFETY: the slot is pinned: no writer can claim it until this guard drops, so nothing
        // mutates the data while this shared reference lives.
        unsafe { &*self.slot.data.get() }
    }
}

impl Drop for PinGuard<'_> {
    fn drop(&mut self) {
        // Only this guard may modify a pinned slot, so a plain store restores the unpinned word.
        self.slot.state.store(self.unpinned, Ordering::Release);
    }
}

/// Exclusive write access to a claimed block. If dropped without `publish` the slot becomes
/// `EMPTY` (the half-written data is never exposed).
pub(super) struct ClaimGuard<'a> {
    slot: &'a Slot,
    index: u64,
    published: bool,
}

impl ClaimGuard<'_> {
    /// The block's samples for writing.
    pub(super) fn data_mut(&mut self) -> &mut [f32] {
        // SAFETY: the slot is in `LOADING` state owned by this guard: readers cannot pin it and
        // no other worker claims it (claims require the state we replaced).
        unsafe { &mut *self.slot.data.get() }
    }

    /// Makes the block visible to the audio thread.
    pub(super) fn publish(mut self) {
        self.slot
            .state
            .store(pack(READY, self.index), Ordering::Release);
        self.published = true;
    }
}

impl Drop for ClaimGuard<'_> {
    fn drop(&mut self) {
        if !self.published {
            self.slot.state.store(EMPTY, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_publish_pin_cycle() {
        let slot = Slot::new(4);
        assert!(slot.pin(0).is_none());
        let mut w = slot.claim(7).unwrap();
        w.data_mut().copy_from_slice(&[1.0, 2.0, 3.0, 4.0]);
        assert!(slot.pin(7).is_none(), "loading slots cannot be pinned");
        w.publish();
        assert_eq!(slot.ready_index(), Some(7));
        assert!(slot.pin(8).is_none(), "wrong block index");
        let g = slot.pin(7).unwrap();
        assert_eq!(g.data(), &[1.0, 2.0, 3.0, 4.0]);
        assert!(slot.claim(9).is_none(), "pinned slots cannot be claimed");
        drop(g);
        assert!(slot.claim(9).is_some());
    }

    #[test]
    fn abandoned_claim_empties_the_slot() {
        let slot = Slot::new(2);
        drop(slot.claim(1).unwrap());
        assert_eq!(slot.ready_index(), None);
        assert!(slot.pin(1).is_none());
    }
}
