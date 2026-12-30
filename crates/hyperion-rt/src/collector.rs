//! Deferred deallocation. Values wrapped in [`Owned`] or [`Shared`] can be dropped on the audio
//! thread: the drop only links the value into the collector's lock-free garbage list (no
//! allocation, no free, no destructor). A non-RT thread calls [`Collector::collect`] (or runs a
//! [`BackgroundCollector`]) to run the destructors and free the memory.
//!
//! The garbage list is intrusive (each allocation carries its own link), so retiring never fails
//! and needs no capacity planning. Retiring is lock-free: one CAS loop that only contends with
//! other threads retiring at the same instant.
//!
//! ```
//! use hyperion_rt::collector::{Collector, Owned};
//! let mut collector = Collector::new();
//! let plan = Owned::new(&collector.handle(), vec![0.0f32; 1024]);
//! drop(plan); // RT-safe: nothing is freed here
//! assert_eq!(collector.collect(), 1);
//! ```
//!
//! Shutdown: drop the [`Collector`] after the audio thread has stopped. Its drop frees everything
//! retired so far; values retired after that are freed inline by the thread that drops them (not
//! RT-safe, but nothing leaks and every destructor runs).

use crate::sync::{Arc, AtomicBool, AtomicPtr, AtomicUsize, Ordering, fence};
use core::fmt;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::ptr::{self, NonNull};
#[cfg(not(feature = "loom"))]
use std::time::Duration;

/// Shared state between the collector and every allocation it owns.
struct Inner {
    /// Treiber stack of retired nodes, linked through [`Header::next`].
    head: AtomicPtr<Header>,
    /// `false` once the [`Collector`] has been dropped.
    alive: AtomicBool,
    /// Threads currently inside [`retire`]; the dropping collector waits for them.
    retiring: AtomicUsize,
    /// Allocations created through this collector and not yet freed.
    live: AtomicUsize,
}

impl Inner {
    /// Frees every retired node. Returns the number freed.
    ///
    /// # Safety
    /// Runs destructors; must not be called on an RT thread.
    unsafe fn sweep(&self) -> usize {
        let mut node = self.head.swap(ptr::null_mut(), Ordering::Acquire);
        let mut freed = 0;
        while !node.is_null() {
            // SAFETY: nodes on the stack are retired, exclusively ours after the swap, and valid
            // until their `drop_fn` runs.
            unsafe {
                let next = (*node).next;
                ((*node).drop_fn)(node);
                node = next;
            }
            freed += 1;
        }
        freed
    }
}

/// Pushes a retired node onto its collector's garbage stack. Lock-free; never allocates or frees
/// while the collector is alive. After the collector is gone the node is freed inline.
///
/// # Safety
/// `node` must come from [`alloc_node`], nobody may reference it any more, and `inner` must be the
/// `Inner` the node's own `Arc` points to.
unsafe fn retire(inner: *const Inner, node: *mut Header) {
    // `inner` is alive here: the node (still exclusively ours) holds an `Arc` to it. After the
    // node is published it may be freed at any moment, so from then on `inner` is kept alive only
    // by the collector, which waits for `retiring == 0` before releasing its `Arc`.
    // SAFETY: see above; every access below happens while `retiring` counts this thread.
    unsafe {
        (*inner).retiring.fetch_add(1, Ordering::Relaxed);
        // Dekker hand-off with `Collector::drop` (store `alive`, fence, load `retiring`): with
        // both fences, either the collector sees this thread counted in `retiring` (and waits for
        // the push below before its final sweep) or this thread sees `alive == false`.
        fence(Ordering::SeqCst);
        if (*inner).alive.load(Ordering::Relaxed) {
            let mut head = (*inner).head.load(Ordering::Relaxed);
            loop {
                (*node).next = head;
                match (*inner).head.compare_exchange_weak(
                    head,
                    node,
                    Ordering::Release,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(current) => head = current,
                }
            }
            (*inner).retiring.fetch_sub(1, Ordering::Release);
        } else {
            // The collector is gone (shutdown): nobody else will free the node.
            (*inner).retiring.fetch_sub(1, Ordering::Release);
            ((*node).drop_fn)(node);
        }
    }
}

/// Link and type-erased destructor at the start of every allocation.
struct Header {
    next: *mut Header,
    drop_fn: unsafe fn(*mut Header),
}

#[repr(C)]
struct Node<T> {
    /// Must stay the first field: `*mut Node<T>` and `*mut Header` are cast into each other.
    header: Header,
    inner: Arc<Inner>,
    /// Reference count for [`Shared`]; unused by [`Owned`].
    refs: AtomicUsize,
    value: T,
}

unsafe fn drop_node<T>(header: *mut Header) {
    // SAFETY: `header` is the first field of a `Node<T>` allocated with `Box` in `alloc_node`
    // (repr(C)), and the caller hands over sole ownership.
    let node = unsafe { Box::from_raw(header.cast::<Node<T>>()) };
    node.inner.live.fetch_sub(1, Ordering::Relaxed);
    drop(node);
}

fn alloc_node<T: Send + 'static>(handle: &Handle, value: T) -> NonNull<Node<T>> {
    handle.inner.live.fetch_add(1, Ordering::Relaxed);
    let node = Box::new(Node {
        header: Header {
            next: ptr::null_mut(),
            drop_fn: drop_node::<T>,
        },
        inner: handle.inner.clone(),
        refs: AtomicUsize::new(1),
        value,
    });
    NonNull::from(Box::leak(node))
}

/// Retires `node` to its collector.
///
/// # Safety
/// The caller owns the last reference to `node`.
unsafe fn retire_node<T>(node: NonNull<Node<T>>) {
    let raw = node.as_ptr();
    // SAFETY: valid node exclusively owned by the caller; `inner` is the node's own collector.
    unsafe {
        let inner: *const Inner = &*(*raw).inner;
        retire(inner, raw.cast::<Header>());
    }
}

/// Owner of the garbage list. Lives on a non-RT thread; [`handle`](Self::handle) gives
/// allocation handles to other threads.
pub struct Collector {
    inner: Arc<Inner>,
}

impl Collector {
    /// Creates an empty collector.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                head: AtomicPtr::new(ptr::null_mut()),
                alive: AtomicBool::new(true),
                retiring: AtomicUsize::new(0),
                live: AtomicUsize::new(0),
            }),
        }
    }

    /// Handle used to create [`Owned`] / [`Shared`] values. Cheap to clone.
    pub fn handle(&self) -> Handle {
        Handle {
            inner: self.inner.clone(),
        }
    }

    /// Runs the destructors of everything retired so far and frees it. Not RT-safe. Returns the
    /// number of allocations freed.
    pub fn collect(&mut self) -> usize {
        crate::no_alloc::note_blocking_call();
        // SAFETY: `&mut self` on the (single) collector; called from a non-RT thread by contract
        // of this method.
        unsafe { self.inner.sweep() }
    }

    /// Allocations made through this collector that have not been freed yet (live values plus
    /// retired values awaiting [`collect`](Self::collect)).
    pub fn allocated(&self) -> usize {
        self.inner.live.load(Ordering::Relaxed)
    }

    /// `true` when retired values are waiting for [`collect`](Self::collect).
    pub fn has_garbage(&self) -> bool {
        !self.inner.head.load(Ordering::Relaxed).is_null()
    }

    /// Moves the collector to a background thread that collects every `period`. The thread
    /// stops (after a final collection) when the returned value is dropped.
    #[cfg(not(feature = "loom"))]
    pub fn spawn_background(
        self,
        name: &str,
        period: Duration,
    ) -> std::io::Result<BackgroundCollector> {
        BackgroundCollector::spawn(self, name, period)
    }
}

impl Default for Collector {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Collector {
    fn drop(&mut self) {
        // Dekker hand-off with `retire`: a retiring thread either is counted in `retiring` (we
        // wait for its push, then sweep it) or sees `!alive` and frees its node itself.
        self.inner.alive.store(false, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        // Acquire pairs with the Release decrement after the push.
        while self.inner.retiring.load(Ordering::Acquire) != 0 {
            crate::sync::yield_now();
        }
        // SAFETY: collector thread, final sweep.
        unsafe { self.inner.sweep() };
    }
}

impl fmt::Debug for Collector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Collector")
            .field("allocated", &self.allocated())
            .field("has_garbage", &self.has_garbage())
            .finish()
    }
}

/// Allocation handle for a [`Collector`]. `Clone + Send + Sync`.
#[derive(Clone)]
pub struct Handle {
    inner: Arc<Inner>,
}

impl fmt::Debug for Handle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("collector::Handle").finish_non_exhaustive()
    }
}

/// Uniquely owned value whose drop is deferred to the collector. Creating one allocates (do it
/// off the audio thread); dropping one is RT-safe.
pub struct Owned<T: Send + 'static> {
    node: NonNull<Node<T>>,
    _owns: PhantomData<T>,
}

// SAFETY: `Owned<T>` behaves like `Box<T>`: it is the unique owner of `T`.
unsafe impl<T: Send + 'static> Send for Owned<T> {}
// SAFETY: shared access only hands out `&T`.
unsafe impl<T: Send + Sync + 'static> Sync for Owned<T> {}

impl<T: Send + 'static> Owned<T> {
    /// Allocates `value` under `handle`'s collector. Not RT-safe.
    pub fn new(handle: &Handle, value: T) -> Self {
        Self {
            node: alloc_node(handle, value),
            _owns: PhantomData,
        }
    }
}

impl<T: Send + 'static> Deref for Owned<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: the node is valid while `self` exists.
        unsafe { &(*self.node.as_ptr()).value }
    }
}

impl<T: Send + 'static> DerefMut for Owned<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: unique owner.
        unsafe { &mut (*self.node.as_ptr()).value }
    }
}

impl<T: Send + 'static> Drop for Owned<T> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: unique owner gives up the node.
        unsafe { retire_node(self.node) };
    }
}

impl<T: Send + 'static + fmt::Debug> fmt::Debug for Owned<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Owned").field(&**self).finish()
    }
}

/// Reference-counted shared value (like `Arc<T>`) whose last drop is deferred to the collector.
/// Creating one allocates; cloning and dropping are RT-safe.
pub struct Shared<T: Send + Sync + 'static> {
    node: NonNull<Node<T>>,
    _owns: PhantomData<T>,
}

// SAFETY: like `Arc<T>`: requires `T: Send + Sync`.
unsafe impl<T: Send + Sync + 'static> Send for Shared<T> {}
// SAFETY: like `Arc<T>`.
unsafe impl<T: Send + Sync + 'static> Sync for Shared<T> {}

impl<T: Send + Sync + 'static> Shared<T> {
    /// Allocates `value` under `handle`'s collector. Not RT-safe.
    pub fn new(handle: &Handle, value: T) -> Self {
        Self {
            node: alloc_node(handle, value),
            _owns: PhantomData,
        }
    }

    /// `true` when both point to the same allocation.
    #[inline]
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        a.node == b.node
    }

    #[inline]
    fn refs(&self) -> &AtomicUsize {
        // SAFETY: node valid while a reference exists.
        unsafe { &(*self.node.as_ptr()).refs }
    }
}

impl<T: Send + Sync + 'static> Clone for Shared<T> {
    #[inline]
    fn clone(&self) -> Self {
        // Relaxed is enough for an increment (same reasoning as `Arc`).
        self.refs().fetch_add(1, Ordering::Relaxed);
        Self {
            node: self.node,
            _owns: PhantomData,
        }
    }
}

impl<T: Send + Sync + 'static> Deref for Shared<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: node valid while a reference exists.
        unsafe { &(*self.node.as_ptr()).value }
    }
}

impl<T: Send + Sync + 'static> Drop for Shared<T> {
    #[inline]
    fn drop(&mut self) {
        if self.refs().fetch_sub(1, Ordering::Release) != 1 {
            return;
        }
        // Synchronise with every other owner's release before handing the value over.
        fence(Ordering::Acquire);
        // SAFETY: we dropped the last reference.
        unsafe { retire_node(self.node) };
    }
}

impl<T: Send + Sync + 'static + fmt::Debug> fmt::Debug for Shared<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Shared").field(&**self).finish()
    }
}

/// A [`Collector`] running on its own low-priority thread. Dropping it stops the thread after a
/// final collection.
#[cfg(not(feature = "loom"))]
pub struct BackgroundCollector {
    handle: Handle,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(not(feature = "loom"))]
impl BackgroundCollector {
    fn spawn(mut collector: Collector, name: &str, period: Duration) -> std::io::Result<Self> {
        let handle = collector.handle();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                while !stop_flag.load(Ordering::Acquire) {
                    collector.collect();
                    std::thread::park_timeout(period);
                }
                drop(collector);
            })?;
        Ok(Self {
            handle,
            stop,
            thread: Some(thread),
        })
    }

    /// Allocation handle of the running collector.
    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }
}

#[cfg(not(feature = "loom"))]
impl Drop for BackgroundCollector {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            // A panic in the collector thread has already been reported by the panic hook.
            let _ = thread.join();
        }
    }
}

#[cfg(not(feature = "loom"))]
impl fmt::Debug for BackgroundCollector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackgroundCollector")
            .finish_non_exhaustive()
    }
}

#[cfg(all(test, not(feature = "loom")))]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize as StdAtomicUsize;

    struct DropCount(std::sync::Arc<StdAtomicUsize>);
    impl Drop for DropCount {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn owned_drop_is_deferred_until_collect() {
        let drops = std::sync::Arc::new(StdAtomicUsize::new(0));
        let mut c = Collector::new();
        let h = c.handle();
        let mut a = Owned::new(&h, (DropCount(drops.clone()), 5u32));
        a.1 += 1;
        assert_eq!(a.1, 6);
        assert_eq!(c.allocated(), 1);
        drop(a);
        assert_eq!(
            drops.load(Ordering::SeqCst),
            0,
            "destructor must not run at drop"
        );
        assert!(c.has_garbage());
        assert_eq!(c.collect(), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(c.allocated(), 0);
        assert!(!c.has_garbage());
        assert_eq!(c.collect(), 0);
    }

    #[test]
    fn shared_is_retired_on_last_drop() {
        let drops = std::sync::Arc::new(StdAtomicUsize::new(0));
        let mut c = Collector::new();
        let a = Shared::new(&c.handle(), DropCount(drops.clone()));
        let b = a.clone();
        assert!(Shared::ptr_eq(&a, &b));
        drop(a);
        assert_eq!(c.collect(), 0);
        drop(b);
        assert_eq!(c.collect(), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn drop_after_collector_is_gone_frees_inline() {
        let drops = std::sync::Arc::new(StdAtomicUsize::new(0));
        let c = Collector::new();
        let a = Owned::new(&c.handle(), DropCount(drops.clone()));
        let pending = Owned::new(&c.handle(), DropCount(drops.clone()));
        drop(pending);
        drop(c); // final sweep frees `pending`
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        drop(a);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn background_collector_frees_without_explicit_collect() {
        let drops = std::sync::Arc::new(StdAtomicUsize::new(0));
        let bg = Collector::new()
            .spawn_background("test-gc", Duration::from_millis(1))
            .expect("spawn");
        for _ in 0..10 {
            drop(Owned::new(&bg.handle(), DropCount(drops.clone())));
        }
        drop(bg);
        assert_eq!(drops.load(Ordering::SeqCst), 10);
    }
}

#[cfg(all(test, feature = "loom"))]
mod loom_tests {
    use super::*;

    struct DropCount(Arc<AtomicUsize>);
    impl Drop for DropCount {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Two threads retire concurrently while the collector sweeps: every value is destroyed
    /// exactly once, never while still owned.
    #[test]
    fn loom_concurrent_retire_and_collect() {
        loom::model(|| {
            let drops = Arc::new(AtomicUsize::new(0));
            let mut c = Collector::new();
            let h = c.handle();
            let a = Owned::new(&h, DropCount(drops.clone()));
            let s1 = Shared::new(&h, DropCount(drops.clone()));
            let s2 = s1.clone();
            let t1 = loom::thread::spawn(move || drop(a));
            let t2 = loom::thread::spawn(move || drop(s1));
            drop(s2);
            c.collect();
            t1.join().unwrap();
            t2.join().unwrap();
            c.collect();
            assert_eq!(drops.load(Ordering::SeqCst), 2);
            assert_eq!(c.allocated(), 0);
        });
    }

    /// Retiring races with the collector's drop: the value is freed exactly once either by the
    /// final sweep or inline by the retiring thread.
    #[test]
    fn loom_retire_races_collector_drop() {
        loom::model(|| {
            let drops = Arc::new(AtomicUsize::new(0));
            let c = Collector::new();
            let a = Owned::new(&c.handle(), DropCount(drops.clone()));
            let t = loom::thread::spawn(move || drop(a));
            drop(c);
            t.join().unwrap();
            assert_eq!(drops.load(Ordering::SeqCst), 1);
        });
    }
}
