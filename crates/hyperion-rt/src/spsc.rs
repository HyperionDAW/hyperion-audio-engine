//! Bounded wait-free single-producer / single-consumer queue.
//!
//! A thin wrapper over [`rtrb`] (MIT/Apache-2.0) that fixes the API the engine relies on:
//! single push/pop, batch copy for `Copy` payloads and a bounded drain. Every operation on
//! [`Producer`] and [`Consumer`] is wait-free and never allocates; only [`channel`] allocates.
//!
//! Payloads that own heap memory must not be dropped on the audio thread. Send them as
//! [`collector::Owned`](crate::collector::Owned) (deferred free) or return them through a second
//! queue.
//!
//! ```
//! let (mut tx, mut rx) = hyperion_rt::spsc::channel::<u32>(4);
//! assert!(tx.push(1).is_ok());
//! assert_eq!(tx.push_slice(&[2, 3, 4, 5]), 3); // only three slots left
//! let mut out = [0; 8];
//! assert_eq!(rx.pop_slice(&mut out), 4);
//! assert_eq!(&out[..4], &[1, 2, 3, 4]);
//! ```

use core::fmt;

/// Creates a queue holding at most `capacity` items. Allocates; call off the audio thread.
pub fn channel<T>(capacity: usize) -> (Producer<T>, Consumer<T>) {
    let (tx, rx) = rtrb::RingBuffer::new(capacity);
    (
        Producer {
            inner: tx,
            dropped: 0,
        },
        Consumer { inner: rx },
    )
}

/// Sending half. `Send` but not `Sync`: exactly one thread pushes at a time.
pub struct Producer<T> {
    inner: rtrb::Producer<T>,
    /// Items refused because the queue was full (see [`Producer::dropped`]).
    dropped: u64,
}

impl<T> Producer<T> {
    /// Pushes one item. Returns it back when the queue is full and counts it in
    /// [`dropped`](Self::dropped).
    #[inline]
    pub fn push(&mut self, value: T) -> Result<(), T> {
        self.inner.push(value).map_err(|rtrb::PushError::Full(v)| {
            self.dropped = self.dropped.wrapping_add(1);
            v
        })
    }

    /// Items refused by [`push`](Self::push) and [`push_slice`](Self::push_slice) because the
    /// queue was full (overflow count). A refused item the caller pushes again later still counts
    /// once for the refusal. Items left in a [`push_iter`](Self::push_iter) iterator are not
    /// counted: they were never offered.
    #[inline]
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Returns the overflow count and resets it to zero.
    #[inline]
    pub fn take_dropped(&mut self) -> u64 {
        core::mem::take(&mut self.dropped)
    }

    /// Pushes items from `iter` until the queue is full or the iterator ends. Items beyond the
    /// free space are not pulled from the iterator. Returns the number pushed.
    #[inline]
    pub fn push_iter<I: IntoIterator<Item = T>>(&mut self, iter: I) -> usize {
        let free = self.inner.slots();
        if free == 0 {
            return 0;
        }
        match self.inner.write_chunk_uninit(free) {
            Ok(chunk) => chunk.fill_from_iter(iter),
            Err(_) => 0,
        }
    }

    /// Free slots right now (the consumer may free more concurrently).
    #[inline]
    pub fn free_slots(&self) -> usize {
        self.inner.slots()
    }

    /// Total capacity.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.inner.buffer().capacity()
    }

    /// `true` when no item can be pushed right now.
    #[inline]
    pub fn is_full(&self) -> bool {
        self.inner.is_full()
    }

    /// `true` once the [`Consumer`] has been dropped.
    #[inline]
    pub fn is_abandoned(&self) -> bool {
        self.inner.is_abandoned()
    }
}

impl<T: Copy> Producer<T> {
    /// Copies as many leading items of `items` as fit. Returns the number pushed; the rest count
    /// in [`dropped`](Self::dropped).
    #[inline]
    pub fn push_slice(&mut self, items: &[T]) -> usize {
        let (pushed, rest) = self.inner.push_partial_slice(items);
        self.dropped = self.dropped.wrapping_add(rest.len() as u64);
        pushed.len()
    }
}

impl<T> fmt::Debug for Producer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("spsc::Producer")
            .field("capacity", &self.capacity())
            .field("free_slots", &self.free_slots())
            .field("dropped", &self.dropped)
            .finish()
    }
}

/// Receiving half. `Send` but not `Sync`: exactly one thread pops at a time.
pub struct Consumer<T> {
    inner: rtrb::Consumer<T>,
}

impl<T> Consumer<T> {
    /// Pops the oldest item.
    #[inline]
    pub fn pop(&mut self) -> Option<T> {
        self.inner.pop().ok()
    }

    /// Borrows the oldest item without removing it.
    #[inline]
    pub fn peek(&self) -> Option<&T> {
        self.inner.peek().ok()
    }

    /// Iterator over the items available when called (at most `max`). Items are removed as they
    /// are yielded; items not yielded before the iterator is dropped stay queued. Bounded work:
    /// items pushed during the drain are left for the next call.
    #[inline]
    pub fn drain(&mut self, max: usize) -> Drain<'_, T> {
        let n = self.inner.slots().min(max);
        Drain {
            inner: self.inner.read_chunk(n).ok().map(IntoIterator::into_iter),
        }
    }

    /// Drops the oldest items so that at most `keep` remain, and returns how many were dropped
    /// (keep-newest-N, for readers that only want the latest data, such as a spectrum view).
    /// Wait-free. The dropped items are dropped on this thread, so owning payloads should not be
    /// discarded on the audio thread.
    #[inline]
    pub fn discard_oldest_keeping(&mut self, keep: usize) -> usize {
        let n = self.inner.slots().saturating_sub(keep);
        match self.inner.read_chunk(n) {
            Ok(chunk) => {
                chunk.commit_all();
                n
            }
            Err(_) => 0,
        }
    }

    /// Items available right now (the producer may add more concurrently).
    #[inline]
    pub fn len(&self) -> usize {
        self.inner.slots()
    }

    /// `true` when nothing can be popped right now.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Total capacity.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.inner.buffer().capacity()
    }

    /// `true` once the [`Producer`] has been dropped.
    #[inline]
    pub fn is_abandoned(&self) -> bool {
        self.inner.is_abandoned()
    }
}

impl<T: Copy> Consumer<T> {
    /// Copies up to `out.len()` items into `out`. Returns the number popped.
    #[inline]
    pub fn pop_slice(&mut self, out: &mut [T]) -> usize {
        let (popped, _) = self.inner.pop_partial_slice(out);
        popped.len()
    }
}

impl<T> fmt::Debug for Consumer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("spsc::Consumer")
            .field("capacity", &self.capacity())
            .field("len", &self.len())
            .finish()
    }
}

/// Draining iterator returned by [`Consumer::drain`].
pub struct Drain<'a, T> {
    inner: Option<rtrb::chunks::ReadChunkIntoIter<'a, T>>,
}

impl<T> Iterator for Drain<'_, T> {
    type Item = T;

    #[inline]
    fn next(&mut self) -> Option<T> {
        self.inner.as_mut()?.next()
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner
            .as_ref()
            .map_or((0, Some(0)), Iterator::size_hint)
    }
}

impl<T> ExactSizeIterator for Drain<'_, T> {}

impl<T> fmt::Debug for Drain<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("spsc::Drain")
            .field("remaining", &self.size_hint().0)
            .finish()
    }
}

#[cfg(all(test, not(feature = "loom")))]
mod tests {
    use super::*;

    #[test]
    fn push_pop_order_and_full() {
        let (mut tx, mut rx) = channel::<u32>(3);
        assert_eq!(tx.capacity(), 3);
        assert!(rx.is_empty());
        assert_eq!(tx.push(1), Ok(()));
        assert_eq!(tx.push(2), Ok(()));
        assert_eq!(tx.push(3), Ok(()));
        assert!(tx.is_full());
        assert_eq!(tx.push(4), Err(4));
        assert_eq!(rx.peek(), Some(&1));
        assert_eq!(rx.len(), 3);
        assert_eq!(rx.pop(), Some(1));
        assert_eq!(tx.free_slots(), 1);
        assert_eq!(rx.pop(), Some(2));
        assert_eq!(rx.pop(), Some(3));
        assert_eq!(rx.pop(), None);
    }

    #[test]
    fn batch_copy_wraps_around() {
        let (mut tx, mut rx) = channel::<u16>(5);
        let mut out = [0u16; 5];
        for round in 0..20u16 {
            let items = [round, round + 1, round + 2];
            assert_eq!(tx.push_slice(&items), 3);
            assert_eq!(rx.pop_slice(&mut out[..2]), 2);
            assert_eq!(&out[..2], &items[..2]);
            assert_eq!(rx.pop_slice(&mut out), 1);
            assert_eq!(out[0], items[2]);
        }
        assert_eq!(tx.push_slice(&[1, 2, 3, 4, 5, 6, 7]), 5);
        assert_eq!(tx.push_slice(&[8]), 0);
    }

    #[test]
    fn push_iter_stops_at_capacity_without_consuming_extra() {
        let (mut tx, mut rx) = channel::<u8>(4);
        let mut source = 0u8..10;
        assert_eq!(tx.push_iter(&mut source), 4);
        assert_eq!(
            source.next(),
            Some(4),
            "items beyond the free space stay in the iterator"
        );
        assert_eq!(tx.push_iter(0..3), 0);
        assert_eq!(rx.drain(usize::MAX).collect::<Vec<_>>(), vec![0, 1, 2, 3]);
    }

    #[test]
    fn drain_is_bounded_and_partial_drain_keeps_rest() {
        let (mut tx, mut rx) = channel::<String>(8);
        for i in 0..6 {
            assert!(tx.push(i.to_string()).is_ok());
        }
        let mut d = rx.drain(4);
        assert_eq!(d.len(), 4);
        assert_eq!(d.next().as_deref(), Some("0"));
        assert_eq!(d.next().as_deref(), Some("1"));
        drop(d);
        assert_eq!(rx.len(), 4);
        let rest: Vec<String> = rx.drain(usize::MAX).collect();
        assert_eq!(rest, ["2", "3", "4", "5"]);
        assert_eq!(rx.drain(10).count(), 0);
    }

    /// Mirrors the 1.x shared plug-in foundation FIFO contract: a full FIFO refuses and counts the
    /// overflow, drains in order, and keep-newest-N leaves only the latest items.
    #[test]
    fn overflow_is_counted_and_keep_newest_leaves_the_latest() {
        const CAPACITY: usize = 3_000;
        let (mut tx, mut rx) = channel::<usize>(CAPACITY);
        for i in 0..CAPACITY {
            assert!(tx.push(i).is_ok());
        }
        assert_eq!(tx.dropped(), 0);
        assert_eq!(tx.push(usize::MAX), Err(usize::MAX));
        assert_eq!(tx.dropped(), 1);
        for i in 0..CAPACITY {
            assert_eq!(rx.pop(), Some(i));
        }
        assert_eq!(rx.pop(), None);

        assert_eq!(tx.take_dropped(), 1);
        assert_eq!(tx.dropped(), 0);
        for i in 0..CAPACITY {
            assert!(tx.push(i).is_ok());
        }
        assert_eq!(rx.discard_oldest_keeping(512), 2_488);
        assert_eq!(rx.len(), 512);
        assert_eq!(rx.pop(), Some(2_488));
        assert_eq!(
            rx.discard_oldest_keeping(512),
            0,
            "fewer than N left: nothing dropped"
        );
        assert_eq!(rx.len(), 511);

        // A partial slice push counts what did not fit.
        assert_eq!(tx.push_slice(&vec![0; 3_000]), 2_489);
        assert_eq!(tx.dropped(), 511);
    }

    #[test]
    fn abandonment_is_visible() {
        let (tx, rx) = channel::<u8>(1);
        assert!(!tx.is_abandoned());
        drop(rx);
        assert!(tx.is_abandoned());
    }
}
