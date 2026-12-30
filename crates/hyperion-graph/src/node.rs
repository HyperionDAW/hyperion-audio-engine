//! Node arena: processors live here, indexed by [`NodeId::index`], independent of any plan.
//!
//! Plans only carry node ids, so a processor keeps its state (filters, voices, sleep flag) across
//! plan swaps. Each slot remembers the full id; a plan referring to a stale generation sees no
//! node (its outputs are silent) instead of a different processor.

use core::cell::UnsafeCell;
use core::fmt;

use hyperion_core::Processor;

use crate::model::NodeId;

/// Runtime state the executor keeps per node.
pub(crate) struct NodeState {
    pub processor: Box<dyn Processor>,
    /// The processor returned [`ProcessStatus::Sleep`](hyperion_core::ProcessStatus::Sleep) and
    /// its inputs have been silent since.
    pub asleep: bool,
}

pub(crate) struct NodeEntry {
    id: NodeId,
    state: UnsafeCell<NodeState>,
}

/// Processors indexed by node id.
#[derive(Default)]
pub struct NodeStore {
    slots: Vec<Option<NodeEntry>>,
    len: usize,
}

// SAFETY: processors are `Send`; the store is moved between threads as a whole.
unsafe impl Send for NodeStore {}
// SAFETY: shared access to a node's state only happens through `state_ptr`, whose callers (the
// executor) guarantee that each node is touched by at most one thread at a time (one step per
// node per block, ordered by the schedule).
unsafe impl Sync for NodeStore {}

impl NodeStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty store with room for slot indices `0..slots` without reallocating.
    pub fn with_capacity(slots: usize) -> Self {
        Self {
            slots: Vec::with_capacity(slots),
            len: 0,
        }
    }

    /// Number of processors.
    pub fn len(&self) -> usize {
        self.len
    }

    /// `true` if empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Slot indices that can be filled without reallocating.
    pub fn capacity(&self) -> usize {
        self.slots.capacity()
    }

    /// Inserts `processor` under `id`, replacing (and returning) any processor in that slot.
    /// Allocates when `id.index()` is beyond the current length; use off the audio thread.
    pub fn insert(
        &mut self,
        id: NodeId,
        processor: Box<dyn Processor>,
    ) -> Option<Box<dyn Processor>> {
        if self.slots.len() <= id.index() {
            self.slots.resize_with(id.index() + 1, || None);
        }
        self.put(id, processor)
    }

    /// Like [`insert`](Self::insert) but never allocates: fails (returning the processor) when
    /// `id.index()` is beyond the reserved capacity. Real-time safe (the replaced processor is
    /// returned, not dropped).
    pub fn insert_no_alloc(
        &mut self,
        id: NodeId,
        processor: Box<dyn Processor>,
    ) -> Result<Option<Box<dyn Processor>>, Box<dyn Processor>> {
        if id.index() >= self.slots.capacity() {
            return Err(processor);
        }
        while self.slots.len() <= id.index() {
            self.slots.push(None);
        }
        Ok(self.put(id, processor))
    }

    fn put(&mut self, id: NodeId, processor: Box<dyn Processor>) -> Option<Box<dyn Processor>> {
        let entry = NodeEntry {
            id,
            state: UnsafeCell::new(NodeState {
                processor,
                asleep: false,
            }),
        };
        let old = self.slots[id.index()].replace(entry);
        match old {
            Some(old) => Some(old.state.into_inner().processor),
            None => {
                self.len += 1;
                None
            }
        }
    }

    /// Removes and returns the processor of `id` (exact generation). Real-time safe: the caller
    /// decides where the box is dropped.
    pub fn remove(&mut self, id: NodeId) -> Option<Box<dyn Processor>> {
        let slot = self.slots.get_mut(id.index())?;
        if slot.as_ref().is_some_and(|e| e.id == id) {
            self.len -= 1;
            slot.take().map(|e| e.state.into_inner().processor)
        } else {
            None
        }
    }

    /// `true` if `id` has a processor.
    pub fn contains(&self, id: NodeId) -> bool {
        self.entry(id).is_some()
    }

    /// The processor of `id`.
    pub fn get_mut(&mut self, id: NodeId) -> Option<&mut (dyn Processor + 'static)> {
        let entry = self.slots.get_mut(id.index())?.as_mut()?;
        if entry.id != id {
            return None;
        }
        Some(entry.state.get_mut().processor.as_mut())
    }

    /// Takes every processor out of the store (allocates the result; off the audio thread).
    pub fn take_all(&mut self) -> Vec<(NodeId, Box<dyn Processor>)> {
        self.len = 0;
        self.slots
            .iter_mut()
            .filter_map(Option::take)
            .map(|e| (e.id, e.state.into_inner().processor))
            .collect()
    }

    /// Ids of all stored processors.
    pub fn ids(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.slots.iter().flatten().map(|e| e.id)
    }

    fn entry(&self, id: NodeId) -> Option<&NodeEntry> {
        self.slots
            .get(id.index())?
            .as_ref()
            .filter(|entry| entry.id == id)
    }

    /// Raw access to a node's runtime state for the executor.
    pub(crate) fn state_ptr(&self, id: NodeId) -> Option<*mut NodeState> {
        self.entry(id).map(|e| e.state.get())
    }

    /// Moves every entry into `target` (which must be empty and at least as long as `self`'s
    /// highest occupied slot + 1 in capacity) and leaves `self` holding `target`'s old storage.
    /// Real-time safe: only pointer-sized moves, no allocation, no drops of processors.
    pub(crate) fn migrate_into(
        &mut self,
        mut target: Vec<Option<NodeEntry>>,
    ) -> Vec<Option<NodeEntry>> {
        debug_assert!(target.is_empty());
        let needed = self.slots.len();
        if target.capacity() < needed {
            return target; // refuse: would allocate
        }
        for slot in self.slots.drain(..) {
            target.push(slot);
        }
        core::mem::replace(&mut self.slots, target)
    }

    /// Empty storage for [`migrate_into`](Self::migrate_into) (allocates; control thread).
    pub(crate) fn storage_with_capacity(slots: usize) -> Vec<Option<NodeEntry>> {
        Vec::with_capacity(slots)
    }
}

impl fmt::Debug for NodeStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeStore")
            .field("len", &self.len)
            .field("capacity", &self.slots.capacity())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use hyperion_core::{PrepareInfo, ProcessContext, ProcessStatus, ProcessorError};

    struct Nop(u32);
    impl Processor for Nop {
        fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
            Ok(())
        }
        fn process(&mut self, _: &mut ProcessContext<'_, '_>) -> ProcessStatus {
            ProcessStatus::Continue
        }
        fn latency_frames(&self) -> u32 {
            self.0
        }
    }

    #[test]
    fn generations_are_checked() {
        let mut store = NodeStore::new();
        let a = NodeId::from_raw(3, 0);
        let a2 = NodeId::from_raw(3, 1);
        assert!(store.insert(a, Box::new(Nop(1))).is_none());
        assert_eq!(store.len(), 1);
        assert!(store.get_mut(a2).is_none());
        assert!(store.remove(a2).is_none());
        assert_eq!(store.get_mut(a).unwrap().latency_frames(), 1);
        let old = store.insert(a2, Box::new(Nop(2))).unwrap();
        assert_eq!(old.latency_frames(), 1);
        assert!(!store.contains(a));
        assert_eq!(store.remove(a2).unwrap().latency_frames(), 2);
        assert!(store.is_empty());
    }

    #[test]
    fn no_alloc_insert_respects_capacity() {
        let mut store = NodeStore::with_capacity(2);
        assert!(
            store
                .insert_no_alloc(NodeId::from_raw(1, 0), Box::new(Nop(0)))
                .is_ok()
        );
        assert!(
            store
                .insert_no_alloc(NodeId::from_raw(2, 0), Box::new(Nop(0)))
                .is_err()
        );
        let bigger = NodeStore::storage_with_capacity(8);
        let old = store.migrate_into(bigger);
        assert!(old.is_empty());
        assert!(store.capacity() >= 8);
        assert!(
            store
                .insert_no_alloc(NodeId::from_raw(5, 0), Box::new(Nop(0)))
                .is_ok()
        );
        assert_eq!(store.ids().count(), 2);
    }
}
