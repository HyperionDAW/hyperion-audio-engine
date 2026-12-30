//! Triple buffer: one writer publishes the latest value, one reader always gets the newest
//! complete value. Neither side ever waits or allocates. Used for engine → UI state such as
//! meters, playhead and analyzer frames.
//!
//! Three slots rotate between the writer (being filled), the "back" slot (latest published) and
//! the reader (being read). Publishing and fetching are a single atomic swap each.
//!
//! ```
//! let (mut w, mut r) = hyperion_rt::triple::triple([0.0f32; 4]);
//! w.write_mut().copy_from_slice(&[1.0, 2.0, 3.0, 4.0]);
//! w.publish();
//! assert!(r.has_update());
//! assert_eq!(r.read(), &[1.0, 2.0, 3.0, 4.0]);
//! ```

use crate::sync::{Arc, AtomicU8, Ordering, UnsafeCell};
use core::fmt;

const INDEX_MASK: u8 = 0b011;
const DIRTY: u8 = 0b100;

struct Shared<T> {
    slots: [UnsafeCell<T>; 3],
    /// Index of the back slot, plus [`DIRTY`] when it holds a value the reader has not taken.
    back: AtomicU8,
}

// SAFETY: slot ownership is exclusive at all times (writer slot, back slot, reader slot are
// distinct indices exchanged only through `back`), so `T` is only ever accessed by one thread.
// Values move between threads, hence `T: Send`.
unsafe impl<T: Send> Sync for Shared<T> {}

/// Creates a triple buffer with every slot set to `initial`. Allocates; call off the audio thread.
pub fn triple<T: Clone>(initial: T) -> (Writer<T>, Reader<T>) {
    triple_with(|| initial.clone())
}

/// Creates a triple buffer whose three slots are produced by `init`. Allocates.
pub fn triple_with<T>(mut init: impl FnMut() -> T) -> (Writer<T>, Reader<T>) {
    let shared = Arc::new(Shared {
        slots: [
            UnsafeCell::new(init()),
            UnsafeCell::new(init()),
            UnsafeCell::new(init()),
        ],
        back: AtomicU8::new(1),
    });
    (
        Writer {
            shared: shared.clone(),
            index: 0,
        },
        Reader { shared, index: 2 },
    )
}

/// Writing half. `Send`, not `Sync`.
pub struct Writer<T> {
    shared: Arc<Shared<T>>,
    index: u8,
}

impl<T> Writer<T> {
    /// The slot being written. Its contents are stale (whatever was published two or more
    /// publishes ago, or the initial value); overwrite every field the reader looks at.
    #[inline]
    pub fn write_mut(&mut self) -> &mut T {
        // SAFETY: `self.index` is owned exclusively by the writer until `publish` hands it over,
        // and `&mut self` prevents overlapping borrows on this side.
        unsafe { self.shared.slots[usize::from(self.index)].get_mut() }
    }

    /// Publishes the slot returned by [`write_mut`](Self::write_mut) as the latest value.
    #[inline]
    pub fn publish(&mut self) {
        // Release: the reader that takes this slot sees the writes. Acquire: the slot handed back
        // to us is no longer being read.
        let previous = self.shared.back.swap(self.index | DIRTY, Ordering::AcqRel);
        self.index = previous & INDEX_MASK;
    }

    /// Moves `value` into the write slot and publishes it. The value that was in the slot is
    /// dropped here, on the writer's thread; for heap-owning `T` on an RT thread prefer
    /// [`write_mut`](Self::write_mut) + [`publish`](Self::publish).
    #[inline]
    pub fn write(&mut self, value: T) {
        *self.write_mut() = value;
        self.publish();
    }

    /// `true` while the reader has not yet taken the latest published value.
    #[inline]
    pub fn is_pending(&self) -> bool {
        self.shared.back.load(Ordering::Relaxed) & DIRTY != 0
    }
}

impl<T> fmt::Debug for Writer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("triple::Writer")
            .field("pending", &self.is_pending())
            .finish()
    }
}

/// Reading half. `Send`, not `Sync`.
pub struct Reader<T> {
    shared: Arc<Shared<T>>,
    index: u8,
}

impl<T> Reader<T> {
    /// `true` when a value newer than the one last returned by [`read`](Self::read) is available.
    #[inline]
    pub fn has_update(&self) -> bool {
        self.shared.back.load(Ordering::Relaxed) & DIRTY != 0
    }

    /// Fetches the newest published value if there is one and returns it. Without a new publish
    /// this returns the same value as last time (initially the initial value).
    #[inline]
    pub fn read(&mut self) -> &T {
        self.update();
        self.current()
    }

    /// Like [`read`](Self::read) but also says whether the value changed since the last call.
    #[inline]
    pub fn read_updated(&mut self) -> (&T, bool) {
        let updated = self.update();
        (self.current(), updated)
    }

    /// Mutable access to the reader's slot (e.g. to `mem::take` a payload out of it).
    #[inline]
    pub fn read_mut(&mut self) -> &mut T {
        self.update();
        // SAFETY: the reader slot is exclusively owned by this reader.
        unsafe { self.shared.slots[usize::from(self.index)].get_mut() }
    }

    #[inline]
    fn update(&mut self) -> bool {
        if !self.has_update() {
            return false;
        }
        let previous = self.shared.back.swap(self.index, Ordering::AcqRel);
        self.index = previous & INDEX_MASK;
        true
    }

    #[inline]
    fn current(&self) -> &T {
        // SAFETY: the reader slot is exclusively owned by this reader; the writer never touches
        // it until the reader hands it back through `back`, which requires `&mut self`.
        unsafe { self.shared.slots[usize::from(self.index)].get_ref() }
    }
}

impl<T> fmt::Debug for Reader<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("triple::Reader")
            .field("has_update", &self.has_update())
            .finish()
    }
}

#[cfg(all(test, not(feature = "loom")))]
mod tests {
    use super::*;

    #[test]
    fn latest_value_wins() {
        let (mut w, mut r) = triple(0u32);
        assert!(!r.has_update());
        assert_eq!(*r.read(), 0);
        w.write(1);
        w.write(2);
        w.write(3);
        assert!(w.is_pending());
        assert_eq!(r.read_updated(), (&3, true));
        assert!(!w.is_pending());
        assert_eq!(r.read_updated(), (&3, false));
        *w.write_mut() = 4;
        assert!(!r.has_update(), "not visible before publish");
        w.publish();
        assert_eq!(*r.read(), 4);
    }

    #[test]
    fn slots_rotate_without_aliasing() {
        let (mut w, mut r) = triple_with(Vec::<u32>::new);
        for i in 0..100u32 {
            let slot = w.write_mut();
            slot.clear();
            slot.extend([i, i, i]);
            w.publish();
            if i % 3 == 0 {
                assert_eq!(r.read().as_slice(), &[i, i, i]);
            }
        }
        let taken = core::mem::take(r.read_mut());
        assert_eq!(taken, vec![99, 99, 99]);
    }
}

#[cfg(all(test, feature = "loom"))]
mod loom_tests {
    use super::*;

    /// Writer publishes two values while the reader reads; loom checks every interleaving for
    /// data races on the slots and the reader never observes a torn or out-of-order value.
    #[test]
    fn loom_triple_no_race_monotonic() {
        loom::model(|| {
            let (mut w, mut r) = triple([0u32; 2]);
            let t = loom::thread::spawn(move || {
                for v in 1..=2u32 {
                    *w.write_mut() = [v, v];
                    w.publish();
                }
            });
            let mut last = 0;
            for _ in 0..3 {
                let [a, b] = *r.read();
                assert_eq!(a, b, "torn value");
                assert!(a >= last, "went backwards");
                last = a;
            }
            t.join().unwrap();
            assert_eq!(*r.read(), [2, 2]);
        });
    }
}
