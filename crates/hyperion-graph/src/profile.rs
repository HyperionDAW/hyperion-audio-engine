//! Optional per-node timing.
//!
//! Every plan carries one timing slot per step (allocated at compile time). With profiling on
//! ([`Executor::set_profiling`](crate::Executor::set_profiling)) each step reads the host clock
//! before and after its work (input mixing, event merge, processor call, delay-line pushes) and
//! adds the difference to its slot with relaxed atomics: no allocation, no lock. With profiling
//! off the only cost is one predictable branch per step.
//!
//! [`NodeTimings`] is a shared handle to a plan's slots: clone it off the audio thread (for
//! example from [`GraphController::timings`](crate::GraphController::timings)) and read it from
//! any thread while the plan runs. A plan swap starts new slots; handles to the old plan keep
//! their last values.

use core::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use hyperion_rt::clock::HostTime;

use crate::model::NodeId;

/// Timing of one node, summed since the plan was compiled or the slots were reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeTiming {
    /// The node.
    pub node: NodeId,
    /// Timed blocks (steps run while profiling was on, including sleeping processors).
    pub calls: u64,
    /// Total time in nanoseconds.
    pub total_ns: u64,
    /// Longest single block in nanoseconds.
    pub max_ns: u64,
    /// The most recent block in nanoseconds.
    pub last_ns: u64,
}

impl NodeTiming {
    /// Mean nanoseconds per timed block (0 without calls).
    pub fn mean_ns(&self) -> u64 {
        self.total_ns.checked_div(self.calls).unwrap_or(0)
    }
}

#[derive(Debug, Default)]
struct Slot {
    calls: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
    last_ns: AtomicU64,
}

#[derive(Debug)]
struct Table {
    nodes: Box<[NodeId]>,
    slots: Box<[Slot]>,
}

/// Shared, read-anywhere view of a plan's per-node timing slots (in execution order).
#[derive(Debug, Clone)]
pub struct NodeTimings {
    table: Arc<Table>,
}

impl NodeTimings {
    /// Slots for `nodes` (step order). Allocates: compile time.
    pub(crate) fn new(nodes: impl Iterator<Item = NodeId>) -> Self {
        let nodes: Box<[NodeId]> = nodes.collect();
        let slots = nodes.iter().map(|_| Slot::default()).collect();
        Self {
            table: Arc::new(Table { nodes, slots }),
        }
    }

    /// Adds one timed block to step `index`. Real-time safe.
    #[inline]
    pub(crate) fn record(&self, index: usize, start: HostTime) {
        let ns = u64::try_from(HostTime::now().nanos_since(start)).unwrap_or(0);
        if let Some(slot) = self.table.slots.get(index) {
            slot.calls.fetch_add(1, Ordering::Relaxed);
            slot.total_ns.fetch_add(ns, Ordering::Relaxed);
            slot.max_ns.fetch_max(ns, Ordering::Relaxed);
            slot.last_ns.store(ns, Ordering::Relaxed);
        }
    }

    /// Number of slots (steps of the plan).
    pub fn len(&self) -> usize {
        self.table.nodes.len()
    }

    /// `true` for an empty plan.
    pub fn is_empty(&self) -> bool {
        self.table.nodes.is_empty()
    }

    /// Timing of every step, in execution order. Does not allocate.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = NodeTiming> + '_ {
        self.table
            .nodes
            .iter()
            .zip(self.table.slots.iter())
            .map(|(&node, s)| NodeTiming {
                node,
                calls: s.calls.load(Ordering::Relaxed),
                total_ns: s.total_ns.load(Ordering::Relaxed),
                max_ns: s.max_ns.load(Ordering::Relaxed),
                last_ns: s.last_ns.load(Ordering::Relaxed),
            })
    }

    /// Timing of `node`, if the plan runs it.
    pub fn get(&self, node: NodeId) -> Option<NodeTiming> {
        self.iter().find(|t| t.node == node)
    }

    /// Zeroes every slot (a block running concurrently may land half before, half after).
    pub fn reset(&self) {
        for s in &self.table.slots {
            s.calls.store(0, Ordering::Relaxed);
            s.total_ns.store(0, Ordering::Relaxed);
            s.max_ns.store(0, Ordering::Relaxed);
            s.last_ns.store(0, Ordering::Relaxed);
        }
    }

    /// `true` if `self` and `other` are handles to the same plan's slots.
    pub fn same_plan(&self, other: &NodeTimings) -> bool {
        Arc::ptr_eq(&self.table, &other.table)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn record_sums_max_and_last() {
        let ids: Vec<NodeId> = {
            let mut m = crate::GraphModel::new();
            (0..2)
                .map(|_| {
                    let layout = hyperion_core::BusLayout::stereo_instrument();
                    m.add_node(crate::NodeSpec::new("n", layout)).unwrap()
                })
                .collect()
        };
        let t = NodeTimings::new(ids.iter().copied());
        assert_eq!(t.len(), 2);
        let start = HostTime::from_nanos(HostTime::now().as_nanos().saturating_sub(1_000));
        t.record(1, start);
        t.record(1, HostTime::now());
        t.record(7, start); // out of range: ignored
        let a = t.get(ids[0]).unwrap();
        let b = t.get(ids[1]).unwrap();
        assert_eq!(a.calls, 0);
        assert_eq!(b.calls, 2);
        assert!(b.max_ns >= 1_000 && b.total_ns >= b.max_ns);
        assert!(b.last_ns <= b.max_ns);
        assert!(b.mean_ns() <= b.max_ns);
        let clone = t.clone();
        assert!(clone.same_plan(&t));
        clone.reset();
        assert_eq!(t.get(ids[1]).unwrap().calls, 0);
        assert_eq!(a.mean_ns(), 0);
    }
}
