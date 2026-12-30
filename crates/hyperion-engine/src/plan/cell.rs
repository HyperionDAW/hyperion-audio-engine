//! [`ExclusiveCell`]: data shared by two owners that never use it at the same time.
//!
//! A compiled track is reached from two places: the graph node that processes it (on the audio
//! thread or one of its helpers) and the [`SessionPlan`](super::SessionPlan) that owns the
//! session (plan swaps, live parameter changes, offline source waits). The executor never runs
//! while the plan is being edited, so the two never overlap; the cell enforces that with one
//! atomic flag instead of trusting it. Access is `try`-only: it never blocks, so it is real-time
//! safe, and a (never expected) collision is reported to the caller instead of waited out.

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

/// A value with non-blocking exclusive access.
pub(crate) struct ExclusiveCell<T> {
    busy: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: the value is only reached through an `ExclusiveGuard`, and `try_borrow` hands out at
// most one guard at a time (the `busy` flag), so sharing the cell between threads never yields
// two references to the value. The value itself moves between threads, hence `T: Send`.
unsafe impl<T: Send> Sync for ExclusiveCell<T> {}

impl<T> ExclusiveCell<T> {
    /// Wraps `value`.
    pub(crate) fn new(value: T) -> Self {
        Self {
            busy: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    /// Exclusive access to the value, or `None` while another guard exists. Never blocks.
    pub(crate) fn try_borrow(&self) -> Option<ExclusiveGuard<'_, T>> {
        self.busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(ExclusiveGuard {
            cell: self,
            value: PhantomData,
        })
    }
}

/// Exclusive access to the value of an [`ExclusiveCell`]; released on drop.
pub(crate) struct ExclusiveGuard<'a, T> {
    cell: &'a ExclusiveCell<T>,
    /// The guard is a `&mut T` to the thread rules: shared only when `T` may be.
    value: PhantomData<&'a mut T>,
}

impl<T> Deref for ExclusiveGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: this guard holds the cell's `busy` flag, so no other reference to the value
        // exists until the guard is dropped.
        unsafe { &*self.cell.value.get() }
    }
}

impl<T> DerefMut for ExclusiveGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as in `deref`; `&mut self` makes this the only reference derived from the
        // guard.
        unsafe { &mut *self.cell.value.get() }
    }
}

impl<T> Drop for ExclusiveGuard<'_, T> {
    fn drop(&mut self) {
        self.cell.busy.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_guard_at_a_time() {
        let cell = ExclusiveCell::new(1u32);
        {
            let mut guard = cell.try_borrow();
            assert!(guard.is_some());
            assert!(cell.try_borrow().is_none());
            if let Some(value) = guard.as_deref_mut() {
                *value = 2;
            }
        }
        let guard = cell.try_borrow();
        assert_eq!(guard.as_deref().copied(), Some(2));
    }

    #[test]
    fn shared_between_threads() {
        let cell = std::sync::Arc::new(ExclusiveCell::new(0u64));
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let cell = std::sync::Arc::clone(&cell);
                std::thread::spawn(move || {
                    let mut done = 0;
                    while done < 1000 {
                        if let Some(mut value) = cell.try_borrow() {
                            *value += 1;
                            done += 1;
                        }
                    }
                })
            })
            .collect();
        for worker in workers {
            assert!(worker.join().is_ok());
        }
        assert_eq!(cell.try_borrow().as_deref().copied(), Some(4000));
    }
}
