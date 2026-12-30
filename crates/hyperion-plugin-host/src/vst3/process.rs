//! Audio-thread COM objects: parameter change queues and event lists. Everything is allocated
//! when the processor is prepared; filling, reading and clearing never allocates, locks or panics.

use core::cell::Cell;

use vst3::Steinberg::Vst::{
    Event, IEventList, IEventListTrait, IParamValueQueue, IParamValueQueueTrait, IParameterChanges,
    IParameterChangesTrait, ParamID, ParamValue,
};
use vst3::Steinberg::{int32, kInvalidArgument, kResultFalse, kResultOk, tresult};
use vst3::{Class, ComWrapper};

/// One parameter's sample-accurate value changes inside a block.
pub(crate) struct ParamValueQueue {
    id: Cell<ParamID>,
    points: Box<[Cell<(int32, ParamValue)>]>,
    len: Cell<usize>,
}

impl ParamValueQueue {
    fn new(capacity: usize) -> Self {
        Self {
            id: Cell::new(0),
            points: (0..capacity).map(|_| Cell::new((0, 0.0))).collect(),
            len: Cell::new(0),
        }
    }

    fn reset(&self, id: ParamID) {
        self.id.set(id);
        self.len.set(0);
    }

    /// Adds a point keeping offsets ascending; an equal offset replaces the value. When the queue is
    /// full the last point is overwritten so the final value of the block is never lost.
    fn add(&self, offset: int32, value: ParamValue) -> Option<usize> {
        let len = self.len.get();
        let mut index = len;
        while index > 0 && self.points[index - 1].get().0 > offset {
            index -= 1;
        }
        if index > 0 && self.points[index - 1].get().0 == offset {
            self.points[index - 1].set((offset, value));
            return Some(index - 1);
        }
        if len == self.points.len() {
            let last = len.checked_sub(1)?;
            if index > last {
                self.points[last].set((offset, value));
                return Some(last);
            }
            return None;
        }
        let mut i = len;
        while i > index {
            self.points[i].set(self.points[i - 1].get());
            i -= 1;
        }
        self.points[index].set((offset, value));
        self.len.set(len + 1);
        Some(index)
    }

    /// The points of this block.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (int32, ParamValue)> + '_ {
        self.points[..self.len.get()].iter().map(Cell::get)
    }

    /// Parameter id.
    pub(crate) fn id(&self) -> ParamID {
        self.id.get()
    }
}

impl Class for ParamValueQueue {
    type Interfaces = (IParamValueQueue,);
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "queue lengths are small fixed capacities"
)]
impl IParamValueQueueTrait for ParamValueQueue {
    unsafe fn getParameterId(&self) -> ParamID {
        self.id.get()
    }

    unsafe fn getPointCount(&self) -> int32 {
        self.len.get() as int32
    }

    unsafe fn getPoint(
        &self,
        index: int32,
        sample_offset: *mut int32,
        value: *mut ParamValue,
    ) -> tresult {
        let Ok(index) = usize::try_from(index) else {
            return kInvalidArgument;
        };
        if index >= self.len.get() || sample_offset.is_null() || value.is_null() {
            return kInvalidArgument;
        }
        let (offset, v) = self.points[index].get();
        // SAFETY: non-null out-pointers from the plugin.
        unsafe {
            *sample_offset = offset;
            *value = v;
        }
        kResultOk
    }

    unsafe fn addPoint(
        &self,
        sample_offset: int32,
        value: ParamValue,
        index: *mut int32,
    ) -> tresult {
        match self.add(sample_offset, value) {
            Some(i) => {
                if !index.is_null() {
                    // SAFETY: non-null out-pointer from the plugin.
                    unsafe { *index = i as int32 };
                }
                kResultOk
            }
            None => kResultFalse,
        }
    }
}

/// A block's parameter changes: a fixed pool of queues, used in order of first appearance.
pub(crate) struct ParameterChanges {
    queues: Box<[ComWrapper<ParamValueQueue>]>,
    /// Interface pointers of `queues`, resolved once.
    queue_ptrs: Box<[*mut IParamValueQueue]>,
    used: Cell<usize>,
}

impl ParameterChanges {
    /// Pool of `queues` queues with `points` points each. Not real-time safe.
    pub(crate) fn new(queues: usize, points: usize) -> Self {
        let queues: Box<[_]> = (0..queues.max(1))
            .map(|_| ComWrapper::new(ParamValueQueue::new(points.max(1))))
            .collect();
        let queue_ptrs = queues
            .iter()
            .map(|q| {
                q.as_com_ref::<IParamValueQueue>()
                    .map_or(core::ptr::null_mut(), |r| r.as_ptr())
            })
            .collect();
        Self {
            queues,
            queue_ptrs,
            used: Cell::new(0),
        }
    }

    /// Forgets all queues.
    pub(crate) fn clear(&self) {
        self.used.set(0);
    }

    /// Index of the queue for `id`, claiming a new one if needed.
    fn queue_for(&self, id: ParamID) -> Option<usize> {
        let used = self.used.get();
        if let Some(i) = self.queues[..used].iter().position(|q| q.id() == id) {
            return Some(i);
        }
        if used == self.queues.len() {
            return None;
        }
        self.queues[used].reset(id);
        self.used.set(used + 1);
        Some(used)
    }

    /// Host-side insertion of a point. Returns `false` when the pool is exhausted.
    pub(crate) fn add_point(&self, id: ParamID, offset: int32, value: ParamValue) -> bool {
        self.queue_for(id)
            .is_some_and(|i| self.queues[i].add(offset, value).is_some())
    }

    /// Queues that received points this block.
    pub(crate) fn queues(&self) -> &[ComWrapper<ParamValueQueue>] {
        &self.queues[..self.used.get()]
    }
}

impl Class for ParameterChanges {
    type Interfaces = (IParameterChanges,);
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "pool sizes are small fixed numbers"
)]
impl IParameterChangesTrait for ParameterChanges {
    unsafe fn getParameterCount(&self) -> int32 {
        self.used.get() as int32
    }

    unsafe fn getParameterData(&self, index: int32) -> *mut IParamValueQueue {
        usize::try_from(index)
            .ok()
            .filter(|i| *i < self.used.get())
            .map_or(core::ptr::null_mut(), |i| self.queue_ptrs[i])
    }

    unsafe fn addParameterData(
        &self,
        id: *const ParamID,
        index: *mut int32,
    ) -> *mut IParamValueQueue {
        if id.is_null() {
            return core::ptr::null_mut();
        }
        // SAFETY: non-null pointer from the plugin.
        let id = unsafe { *id };
        match self.queue_for(id) {
            Some(i) => {
                if !index.is_null() {
                    // SAFETY: non-null out-pointer from the plugin.
                    unsafe { *index = i as int32 };
                }
                self.queue_ptrs[i]
            }
            None => core::ptr::null_mut(),
        }
    }
}

/// Fixed-capacity `IEventList`.
pub(crate) struct EventList {
    events: Box<[Cell<Event>]>,
    len: Cell<usize>,
}

impl EventList {
    /// Room for `capacity` events. Not real-time safe.
    pub(crate) fn new(capacity: usize, zero: Event) -> Self {
        Self {
            events: (0..capacity.max(1)).map(|_| Cell::new(zero)).collect(),
            len: Cell::new(0),
        }
    }

    /// Removes all events.
    pub(crate) fn clear(&self) {
        self.len.set(0);
    }

    /// Host-side append. Returns `false` when full.
    pub(crate) fn push(&self, event: Event) -> bool {
        let len = self.len.get();
        if len == self.events.len() {
            return false;
        }
        self.events[len].set(event);
        self.len.set(len + 1);
        true
    }

    /// Events of this block.
    pub(crate) fn iter(&self) -> impl Iterator<Item = Event> + '_ {
        self.events[..self.len.get()].iter().map(Cell::get)
    }
}

impl Class for EventList {
    type Interfaces = (IEventList,);
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "event list capacity is a small fixed number"
)]
impl IEventListTrait for EventList {
    unsafe fn getEventCount(&self) -> int32 {
        self.len.get() as int32
    }

    unsafe fn getEvent(&self, index: int32, e: *mut Event) -> tresult {
        let Ok(index) = usize::try_from(index) else {
            return kInvalidArgument;
        };
        if index >= self.len.get() || e.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: non-null out-pointer from the plugin.
        unsafe { *e = self.events[index].get() };
        kResultOk
    }

    unsafe fn addEvent(&self, e: *mut Event) -> tresult {
        if e.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: non-null pointer to an event from the plugin.
        if self.push(unsafe { *e }) {
            kResultOk
        } else {
            kResultFalse
        }
    }
}

/// Owner of the audio-thread COM objects. The objects use `Cell`s and are only touched by the
/// thread that currently runs the processor (the plugin may only use them inside `process`).
pub(crate) struct RtObjects {
    pub input_changes: ComWrapper<ParameterChanges>,
    pub output_changes: ComWrapper<ParameterChanges>,
    pub input_events: ComWrapper<EventList>,
    pub output_events: ComWrapper<EventList>,
}

// SAFETY: the `Cell`-based objects are accessed only by the thread that owns the processor
// (exclusively through `&mut Processor` during `process`); ownership moves between threads but the
// objects are never shared concurrently. Plugins must not retain these pointers past `process`.
unsafe impl Send for RtObjects {}

impl RtObjects {
    /// Interface pointer helper.
    pub(crate) fn ptr<C, I>(wrapper: &ComWrapper<C>) -> *mut I
    where
        C: Class,
        I: vst3::Interface,
    {
        wrapper
            .as_com_ref::<I>()
            .map_or(core::ptr::null_mut(), |r| r.as_ptr())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_keeps_order_and_replaces_equal_offsets() {
        let q = ParamValueQueue::new(4);
        q.reset(7);
        assert_eq!(q.add(10, 0.1), Some(0));
        assert_eq!(q.add(5, 0.2), Some(0));
        assert_eq!(q.add(10, 0.3), Some(1));
        let points: Vec<_> = q.iter().collect();
        assert_eq!(points, [(5, 0.2), (10, 0.3)]);
        q.add(20, 0.4);
        q.add(30, 0.5);
        // Full: a later point overwrites the last one, an earlier one is rejected.
        assert_eq!(q.add(40, 0.6), Some(3));
        assert_eq!(q.add(1, 0.0), None);
        assert_eq!(q.iter().last(), Some((40, 0.6)));
    }

    #[test]
    fn parameter_changes_pool() {
        let changes = ParameterChanges::new(2, 4);
        assert!(changes.add_point(1, 0, 0.5));
        assert!(changes.add_point(2, 3, 0.25));
        assert!(changes.add_point(1, 8, 1.0));
        assert!(!changes.add_point(3, 0, 0.0), "pool exhausted");
        assert_eq!(changes.queues().len(), 2);
        // SAFETY: plain calls on our own object.
        unsafe {
            assert_eq!(changes.getParameterCount(), 2);
            assert!(changes.getParameterData(2).is_null());
            let id = 2;
            let mut index = -1;
            assert!(
                !changes
                    .addParameterData(&raw const id, &raw mut index)
                    .is_null()
            );
            assert_eq!(index, 1);
        }
        changes.clear();
        assert!(changes.queues().is_empty());
    }
}
