//! Idle wake-ups: how a plugin request made outside `PluginController::idle` reaches a host loop
//! that sleeps until [`crate::PluginController::next_idle_deadline`].
//!
//! Host callbacks (CLAP `request_callback`, `request_restart`, parameter rescans, VST3
//! `restartComponent`, edits from the plugin editor, ...) record the request and then call the
//! waker installed with [`crate::PluginController::set_idle_waker`]. Calls made on the audio
//! thread while a processor is inside `process` never call the waker (it may make a system call):
//! those requests wait for the next idle, which the host drives at frame rate while the
//! transport runs or an editor is open.

use core::cell::Cell;
use core::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// Waker the host loop installs; callable from any thread.
pub type IdleWaker = Arc<dyn Fn() + Send + Sync>;

/// Earliest re-run of `idle` while work is pending: pending requests that cannot finish in one
/// idle (edits not yet seen by the processor, for example) are retried at most at this rate.
pub(crate) const PENDING_RETRY: Duration = Duration::from_millis(10);

thread_local! {
    /// Set while this thread is inside a processor's `process` call.
    static IN_PROCESS: Cell<bool> = const { Cell::new(false) };
}

/// Marks the current thread as running `process` until dropped (real-time safe: a thread-local
/// flag, no allocation).
#[must_use = "the scope ends when the guard is dropped"]
pub(crate) struct ProcessScope {
    outer: bool,
}

impl ProcessScope {
    /// Enters the scope.
    pub(crate) fn enter() -> Self {
        Self {
            outer: IN_PROCESS.replace(true),
        }
    }
}

impl Drop for ProcessScope {
    fn drop(&mut self) {
        IN_PROCESS.set(self.outer);
    }
}

/// `true` while the current thread is inside a processor's `process` call.
pub(crate) fn in_process() -> bool {
    IN_PROCESS.get()
}

/// The waker slot of one plugin instance.
#[derive(Default)]
pub(crate) struct WakeSlot {
    waker: Mutex<Option<IdleWaker>>,
}

impl WakeSlot {
    /// Installs (or replaces) the waker.
    pub(crate) fn set(&self, waker: IdleWaker) {
        *self.waker.lock().unwrap_or_else(PoisonError::into_inner) = Some(waker);
    }

    /// Calls the waker, unless the current thread is inside `process` or none is installed.
    pub(crate) fn wake(&self) {
        if in_process() {
            return;
        }
        hyperion_rt::no_alloc::note_blocking_call();
        let waker = self
            .waker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(waker) = waker {
            waker();
        }
    }
}

impl fmt::Debug for WakeSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let set = self
            .waker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        f.debug_struct("WakeSlot").field("set", &set).finish()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn wakes_outside_process_only() {
        let slot = WakeSlot::default();
        slot.wake(); // No waker: nothing happens.
        let count = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        slot.set(Arc::new(move || {
            seen.fetch_add(1, Ordering::Relaxed);
        }));
        slot.wake();
        assert_eq!(count.load(Ordering::Relaxed), 1);
        {
            let _scope = ProcessScope::enter();
            assert!(in_process());
            {
                let _nested = ProcessScope::enter();
            }
            assert!(in_process(), "a nested scope restores the outer state");
            slot.wake();
        }
        assert!(!in_process());
        assert_eq!(count.load(Ordering::Relaxed), 1);
        slot.wake();
        assert_eq!(count.load(Ordering::Relaxed), 2);
        assert_eq!(format!("{slot:?}"), "WakeSlot { set: true }");
    }
}
