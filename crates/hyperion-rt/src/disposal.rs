//! [`DisposalQueue`]: deferred destruction on the control (UI / plug-in main) thread.
//!
//! Some objects must be destroyed on one thread and never under a lock: hosted plug-in
//! controllers, editor views, vendor SDK objects. Their last owner may let go anywhere (under an
//! engine lock, on a worker), so the drop is posted to a queue and run later by the control
//! thread ([`DisposalQueue::drain`]), outside whatever the releasing code held. Behaviour follows
//! the legacy control-thread disposal:
//!
//! * [`DisposalQueue::post`] queues any work; [`Retired`] wraps a value whose drop is posted.
//! * Posting from any thread is allowed; a wake callback (the event loop's waker) runs after each
//!   post so the control thread drains soon.
//! * [`DisposalQueue::drain`] runs on the thread that created the queue only; it repeats until
//!   nothing is left, so work posted by a disposal runs in the same drain; a drain started from
//!   inside a disposal does nothing (no re-entry).
//! * Dropping the last handle on the control thread drains what is left; elsewhere the pending
//!   work is leaked rather than run on the wrong thread.
//!
//! This is the control-thread counterpart of [`crate::collector`], which takes garbage from the
//! audio thread without locking. Here posting locks a mutex: never post from an RT thread.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;

use crate::no_alloc::{debug_assert_not_rt, note_blocking_call};

/// [`debug_assert_not_rt`], except while the thread is already unwinding: then the blocking call
/// is only counted, because a second panic inside a drop would abort the process.
#[inline]
#[track_caller]
fn check_not_rt() {
    if std::thread::panicking() {
        note_blocking_call();
    } else {
        debug_assert_not_rt();
    }
}

type Disposal = Box<dyn FnOnce() + Send>;
type Wake = Box<dyn Fn() + Send + Sync>;

struct Inner {
    owner: ThreadId,
    pending: Mutex<Vec<Disposal>>,
    wake: Option<Wake>,
    /// A drain runs (only the owner thread drains).
    draining: AtomicBool,
}

/// Clears `draining` when the drain ends, also when a disposal panics.
struct DrainGuard<'a>(&'a AtomicBool);

impl Drop for DrainGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Inner {
    fn pending(&self) -> MutexGuard<'_, Vec<Disposal>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn drain(&self) -> usize {
        if std::thread::current().id() != self.owner || self.draining.swap(true, Ordering::AcqRel) {
            return 0;
        }
        let _guard = DrainGuard(&self.draining);
        let mut ran = 0;
        loop {
            let ready = std::mem::take(&mut *self.pending());
            if ready.is_empty() {
                break;
            }
            for disposal in ready {
                disposal();
                ran += 1;
            }
        }
        ran
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if std::thread::current().id() == self.owner {
            self.drain();
        } else {
            // Not the control thread: leak rather than destroy on the wrong thread.
            for disposal in std::mem::take(&mut *self.pending()) {
                std::mem::forget(disposal);
            }
        }
    }
}

/// The control thread's disposal queue; clones share it. See the [module docs](self).
#[derive(Clone)]
pub struct DisposalQueue {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for DisposalQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DisposalQueue")
            .field("owner", &self.inner.owner)
            .field("pending", &self.pending())
            .finish()
    }
}

impl DisposalQueue {
    /// A queue owned by the calling (control) thread, without a wake callback.
    pub fn new() -> Self {
        Self::build(None)
    }

    /// A queue owned by the calling thread; `wake` runs after every post (from the posting
    /// thread) so the control thread's loop calls [`DisposalQueue::drain`].
    pub fn with_wake(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self::build(Some(Box::new(wake)))
    }

    fn build(wake: Option<Wake>) -> Self {
        Self {
            inner: Arc::new(Inner {
                owner: std::thread::current().id(),
                pending: Mutex::new(Vec::new()),
                wake,
                draining: AtomicBool::new(false),
            }),
        }
    }

    /// Queues `work` for the control thread. Not RT-safe (boxes and locks): inside an
    /// [`RtScope`](crate::no_alloc::RtScope) it counts a blocking call and panics in debug builds
    /// ([`debug_assert_not_rt`]).
    pub fn post(&self, work: impl FnOnce() + Send + 'static) {
        check_not_rt();
        self.push(Box::new(work));
    }

    fn push(&self, work: Disposal) {
        self.inner.pending().push(work);
        if let Some(wake) = &self.inner.wake {
            wake();
        }
    }

    /// Wraps `value` so that dropping the wrapper (on any thread) destroys `value` on the
    /// control thread.
    pub fn retire<T: Send + 'static>(&self, value: T) -> Retired<T> {
        Retired {
            value: ManuallyDrop::new(value),
            queue: self.clone(),
        }
    }

    /// Runs everything queued, repeating until nothing is left. Does nothing (returns 0) off the
    /// owner thread or from inside a disposal. Returns how many disposals ran.
    pub fn drain(&self) -> usize {
        self.inner.drain()
    }

    /// Disposals waiting.
    pub fn pending(&self) -> usize {
        self.inner.pending().len()
    }

    /// `true` on the thread that owns the queue.
    pub fn is_owner_thread(&self) -> bool {
        std::thread::current().id() == self.inner.owner
    }
}

impl Default for DisposalQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// A value destroyed on the control thread ([`DisposalQueue::retire`]); derefs to it.
///
/// Never drop a `Retired` on an RT thread: the drop boxes the value and locks the queue. Values
/// whose last owner may be the audio thread go through [`crate::collector`] instead. Inside an
/// [`RtScope`](crate::no_alloc::RtScope) the drop counts a blocking call and panics in debug
/// builds ([`debug_assert_not_rt`]; while already unwinding it is only counted, and the value is
/// queued as usual); after that panic the value is leaked, not destroyed there.
pub struct Retired<T: Send + 'static> {
    value: ManuallyDrop<T>,
    queue: DisposalQueue,
}

impl<T: Send + 'static + std::fmt::Debug> std::fmt::Debug for Retired<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Retired").field(&*self.value).finish()
    }
}

impl<T: Send + 'static> std::ops::Deref for Retired<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T: Send + 'static> std::ops::DerefMut for Retired<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.value
    }
}

impl<T: Send + 'static> Drop for Retired<T> {
    fn drop(&mut self) {
        check_not_rt();
        // SAFETY: deferred-destruction boundary: `value` is taken exactly once, here, and the
        // wrapper is never used again (this is its drop).
        let value = unsafe { ManuallyDrop::take(&mut self.value) };
        self.queue.push(Box::new(move || drop(value)));
    }
}

#[cfg(test)]
mod tests;
