//! Synchronisation shim: std atomics normally, loom atomics under the `loom` feature so the
//! lock-free algorithms in [`collector`](crate::collector) and [`triple`](crate::triple) can be
//! model-checked.

#[cfg(feature = "loom")]
pub(crate) use loom::sync::Arc;
#[cfg(feature = "loom")]
pub(crate) use loom::sync::atomic::{
    AtomicBool, AtomicPtr, AtomicU8, AtomicUsize, Ordering, fence,
};

#[cfg(not(feature = "loom"))]
pub(crate) use std::sync::Arc;
#[cfg(not(feature = "loom"))]
pub(crate) use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicUsize, Ordering, fence};

/// Yields the CPU inside a non-RT spin loop (loom needs to see the yield to explore other threads).
pub(crate) fn yield_now() {
    #[cfg(feature = "loom")]
    loom::thread::yield_now();
    #[cfg(not(feature = "loom"))]
    std::thread::yield_now();
}

/// `UnsafeCell` whose accesses loom can track. Each accessor marks one logical access; the
/// returned reference must not outlive the caller's exclusive or shared ownership of the slot.
#[derive(Debug)]
pub(crate) struct UnsafeCell<T> {
    #[cfg(feature = "loom")]
    inner: loom::cell::UnsafeCell<T>,
    #[cfg(not(feature = "loom"))]
    inner: core::cell::UnsafeCell<T>,
}

impl<T> UnsafeCell<T> {
    pub(crate) fn new(value: T) -> Self {
        Self {
            #[cfg(feature = "loom")]
            inner: loom::cell::UnsafeCell::new(value),
            #[cfg(not(feature = "loom"))]
            inner: core::cell::UnsafeCell::new(value),
        }
    }

    /// Shared access.
    ///
    /// # Safety
    /// No mutable reference to the value may exist while the returned reference is alive.
    #[allow(clippy::needless_lifetimes)]
    pub(crate) unsafe fn get_ref<'a>(&'a self) -> &'a T {
        #[cfg(feature = "loom")]
        {
            // SAFETY: forwarded from the caller; loom records the access at this point.
            self.inner.with(|p| unsafe { &*p })
        }
        #[cfg(not(feature = "loom"))]
        {
            // SAFETY: forwarded from the caller.
            unsafe { &*self.inner.get() }
        }
    }

    /// Exclusive access.
    ///
    /// # Safety
    /// No other reference to the value may exist while the returned reference is alive.
    #[allow(clippy::mut_from_ref, clippy::needless_lifetimes)]
    pub(crate) unsafe fn get_mut<'a>(&'a self) -> &'a mut T {
        #[cfg(feature = "loom")]
        {
            // SAFETY: forwarded from the caller; loom records the access at this point.
            self.inner.with_mut(|p| unsafe { &mut *p })
        }
        #[cfg(not(feature = "loom"))]
        {
            // SAFETY: forwarded from the caller.
            unsafe { &mut *self.inner.get() }
        }
    }
}
