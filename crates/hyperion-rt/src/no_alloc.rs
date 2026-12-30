//! RT guard: allocation and blocking-call checks for RT code.
//!
//! RT code marks its scope with [`RtScope`] (audio callbacks, graph workers, `process()` tests).
//! The mark is a thread-local counter and costs a few nanoseconds, so backends keep it on in every
//! build. When the process runs with [`RtCheckAlloc`] as its global allocator (test binaries,
//! debug builds of tools), every allocation, reallocation and deallocation made by a thread inside
//! an [`RtScope`] is counted as a violation. The allocator never panics or allocates itself; the
//! caller inspects [`thread_violations`] afterwards (`hyperion-testkit` wraps this in
//! `assert_rt_safe`).
//!
//! Blocking calls (locks, waits, I/O) cannot be intercepted the same way. Code that blocks marks
//! the spot with [`note_blocking_call`] (or [`debug_assert_not_rt`], or uses [`CheckedMutex`]);
//! inside an [`RtScope`] the call is counted ([`thread_blocking_calls`],
//! [`global_blocking_calls`]) in every build. On Linux, [`thread_voluntary_switches`] also
//! catches unmarked blocking: a thread that never blocks never switches voluntarily.
//!
//! [`global_violations`] and [`global_blocking_calls`] sum all threads, so a test that drives
//! several RT threads (device callback, graph workers) checks them all with one before/after
//! snapshot.
//!
//! ```ignore
//! #[global_allocator]
//! static ALLOC: hyperion_rt::no_alloc::RtCheckAlloc = hyperion_rt::no_alloc::RtCheckAlloc::system();
//! ```

use core::alloc::{GlobalAlloc, Layout};
use core::cell::Cell;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::alloc::System;
use std::sync::{LockResult, Mutex, MutexGuard, TryLockResult};

thread_local! {
    static RT_DEPTH: Cell<u32> = const { Cell::new(0) };
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
    static DEALLOCS: Cell<u64> = const { Cell::new(0) };
    static REALLOCS: Cell<u64> = const { Cell::new(0) };
    static LAST_SIZE: Cell<usize> = const { Cell::new(0) };
    static BLOCKING: Cell<u64> = const { Cell::new(0) };
}

static INSTALLED: AtomicBool = AtomicBool::new(false);
static GLOBAL_VIOLATIONS: AtomicU64 = AtomicU64::new(0);
static GLOBAL_ALLOCS: AtomicU64 = AtomicU64::new(0);
static GLOBAL_DEALLOCS: AtomicU64 = AtomicU64::new(0);
static GLOBAL_REALLOCS: AtomicU64 = AtomicU64::new(0);
static GLOBAL_LAST_SIZE: AtomicUsize = AtomicUsize::new(0);
static GLOBAL_BLOCKING: AtomicU64 = AtomicU64::new(0);

/// Marks the current thread as running RT code until dropped. Nestable. Not `Send`.
#[derive(Debug)]
#[must_use = "the RT mark ends when the scope is dropped"]
pub struct RtScope {
    _not_send: PhantomData<*const ()>,
}

impl RtScope {
    /// Enters an RT scope on the current thread. RT-safe.
    #[inline]
    pub fn enter() -> Self {
        RT_DEPTH.with(|d| d.set(d.get().saturating_add(1)));
        Self {
            _not_send: PhantomData,
        }
    }
}

impl Drop for RtScope {
    #[inline]
    fn drop(&mut self) {
        RT_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// `true` while the current thread is inside an [`RtScope`].
#[inline]
pub fn in_rt_scope() -> bool {
    RT_DEPTH.try_with(Cell::get).unwrap_or(0) > 0
}

/// Marks a function that must never run on an RT thread (it allocates, locks or blocks). Inside
/// an [`RtScope`] it counts a blocking call ([`note_blocking_call`]) in every build and panics in
/// debug builds.
#[inline]
#[track_caller]
pub fn debug_assert_not_rt() {
    note_blocking_call();
    debug_assert!(!in_rt_scope(), "non-RT function called inside an RtScope");
}

/// Records a blocking call (lock, wait, sleep, I/O) at this spot. Inside an [`RtScope`] it is
/// counted on this thread and globally; outside it does nothing. RT-safe itself (thread-local
/// and atomic increments), never panics.
#[inline]
pub fn note_blocking_call() {
    if !in_rt_scope() {
        return;
    }
    let _ = BLOCKING.try_with(|c| c.set(c.get() + 1));
    GLOBAL_BLOCKING.fetch_add(1, Ordering::Relaxed);
}

/// Blocking calls recorded inside RT scopes on the current thread since it started. Monotonic.
#[inline]
pub fn thread_blocking_calls() -> u64 {
    BLOCKING.try_with(Cell::get).unwrap_or(0)
}

/// Blocking calls recorded inside RT scopes on all threads since process start. Monotonic.
#[inline]
pub fn global_blocking_calls() -> u64 {
    GLOBAL_BLOCKING.load(Ordering::Relaxed)
}

/// Voluntary context switches of the current thread since it started (it blocked: lock wait,
/// sleep, I/O, page fault served from disk). Linux only (`getrusage(RUSAGE_THREAD)`); `None`
/// elsewhere. A system call: take the snapshots outside the RT code under test.
pub fn thread_voluntary_switches() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `getrusage` writes into the zeroed struct we own; RUSAGE_THREAD is valid on
        // Linux ≥ 2.6.26.
        let mut usage: libc::rusage = unsafe { core::mem::zeroed() };
        // SAFETY: as above.
        let rc = unsafe { libc::getrusage(libc::RUSAGE_THREAD, &raw mut usage) };
        (rc == 0).then(|| u64::try_from(usage.ru_nvcsw).unwrap_or(0))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// `std::sync::Mutex` whose `lock` / `try_lock` count as blocking calls inside an [`RtScope`]
/// ([`note_blocking_call`]). Use it for control-side state that RT-adjacent code might touch,
/// so tests catch a lock taken on the audio thread.
#[derive(Debug, Default)]
pub struct CheckedMutex<T: ?Sized> {
    inner: Mutex<T>,
}

impl<T> CheckedMutex<T> {
    /// A new unlocked mutex.
    pub const fn new(value: T) -> Self {
        Self {
            inner: Mutex::new(value),
        }
    }

    /// Consumes the mutex and returns the value.
    pub fn into_inner(self) -> LockResult<T> {
        self.inner.into_inner()
    }
}

impl<T: ?Sized> CheckedMutex<T> {
    /// Locks, blocking until the lock is free. Counted as a blocking call inside an RT scope.
    pub fn lock(&self) -> LockResult<MutexGuard<'_, T>> {
        note_blocking_call();
        self.inner.lock()
    }

    /// Tries to lock without waiting. Still counted inside an RT scope (the real-time rules ban
    /// `try_lock` there too: the holder may be a lower-priority thread).
    pub fn try_lock(&self) -> TryLockResult<MutexGuard<'_, T>> {
        note_blocking_call();
        self.inner.try_lock()
    }

    /// Mutable access without locking (`&mut self` proves exclusivity).
    pub fn get_mut(&mut self) -> LockResult<&mut T> {
        self.inner.get_mut()
    }
}

/// Allocator calls counted inside RT scopes on one thread (or summed over a region).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AllocViolations {
    /// `alloc` / `alloc_zeroed` calls.
    pub allocs: u64,
    /// `dealloc` calls.
    pub deallocs: u64,
    /// `realloc` calls.
    pub reallocs: u64,
    /// Size in bytes of the most recent violating request (0 if none).
    pub last_size: usize,
}

impl AllocViolations {
    /// Total number of violating calls.
    #[inline]
    pub fn total(&self) -> u64 {
        self.allocs + self.deallocs + self.reallocs
    }

    /// `true` when nothing was counted.
    #[inline]
    pub fn is_clean(&self) -> bool {
        self.total() == 0
    }

    /// Sum of two counts (e.g. over several blocks); `last_size` from `other` if it has any.
    #[inline]
    #[must_use]
    pub fn add(&self, other: &Self) -> Self {
        Self {
            allocs: self.allocs + other.allocs,
            deallocs: self.deallocs + other.deallocs,
            reallocs: self.reallocs + other.reallocs,
            last_size: if other.is_clean() {
                self.last_size
            } else {
                other.last_size
            },
        }
    }

    /// Counts in `self` that are not in `earlier` (for before/after snapshots).
    #[inline]
    pub fn since(&self, earlier: &Self) -> Self {
        let allocs = self.allocs - earlier.allocs;
        let deallocs = self.deallocs - earlier.deallocs;
        let reallocs = self.reallocs - earlier.reallocs;
        let dirty = allocs + deallocs + reallocs > 0;
        Self {
            allocs,
            deallocs,
            reallocs,
            last_size: if dirty { self.last_size } else { 0 },
        }
    }
}

/// Running totals of violations on the current thread since it started. Monotonic; take two
/// snapshots and use [`AllocViolations::since`].
#[inline]
pub fn thread_violations() -> AllocViolations {
    AllocViolations {
        allocs: ALLOCS.try_with(Cell::get).unwrap_or(0),
        deallocs: DEALLOCS.try_with(Cell::get).unwrap_or(0),
        reallocs: REALLOCS.try_with(Cell::get).unwrap_or(0),
        last_size: LAST_SIZE.try_with(Cell::get).unwrap_or(0),
    }
}

/// Violations on all threads since process start (for soak tests watching every RT thread).
#[inline]
pub fn global_violation_count() -> u64 {
    GLOBAL_VIOLATIONS.load(Ordering::Relaxed)
}

/// Violations by kind on all threads since process start; `last_size` is the most recent
/// violating request on any thread. Monotonic; use [`AllocViolations::since`] on two snapshots.
#[inline]
pub fn global_violations() -> AllocViolations {
    AllocViolations {
        allocs: GLOBAL_ALLOCS.load(Ordering::Relaxed),
        deallocs: GLOBAL_DEALLOCS.load(Ordering::Relaxed),
        reallocs: GLOBAL_REALLOCS.load(Ordering::Relaxed),
        last_size: GLOBAL_LAST_SIZE.load(Ordering::Relaxed),
    }
}

/// `true` once an [`RtCheckAlloc`] global allocator has served at least one request, i.e. the
/// checks are live in this process.
#[inline]
pub fn checker_installed() -> bool {
    INSTALLED.load(Ordering::Relaxed)
}

#[derive(Clone, Copy)]
enum Kind {
    Alloc,
    Dealloc,
    Realloc,
}

#[inline]
fn note(kind: Kind, size: usize) {
    if !INSTALLED.load(Ordering::Relaxed) {
        INSTALLED.store(true, Ordering::Relaxed);
    }
    if !in_rt_scope() {
        return;
    }
    let (counter, global) = match kind {
        Kind::Alloc => (&ALLOCS, &GLOBAL_ALLOCS),
        Kind::Dealloc => (&DEALLOCS, &GLOBAL_DEALLOCS),
        Kind::Realloc => (&REALLOCS, &GLOBAL_REALLOCS),
    };
    // `try_with` never allocates for const-initialised, destructor-free thread locals; it only
    // fails during thread teardown, where nothing is recorded.
    let _ = counter.try_with(|c| c.set(c.get() + 1));
    let _ = LAST_SIZE.try_with(|c| c.set(size));
    global.fetch_add(1, Ordering::Relaxed);
    GLOBAL_LAST_SIZE.store(size, Ordering::Relaxed);
    GLOBAL_VIOLATIONS.fetch_add(1, Ordering::Relaxed);
}

/// Global allocator wrapper that counts allocator calls made inside [`RtScope`]s. Forwards every
/// request to `A` unchanged.
#[derive(Debug, Default)]
pub struct RtCheckAlloc<A = System> {
    inner: A,
}

impl RtCheckAlloc<System> {
    /// Wraps the system allocator.
    pub const fn system() -> Self {
        Self { inner: System }
    }
}

impl<A> RtCheckAlloc<A> {
    /// Wraps `inner`.
    pub const fn new(inner: A) -> Self {
        Self { inner }
    }
}

// SAFETY: every method forwards to the wrapped allocator with the caller's arguments unchanged;
// the bookkeeping only touches atomics and destructor-free thread locals, so it neither allocates
// (no recursion) nor unwinds.
unsafe impl<A: GlobalAlloc> GlobalAlloc for RtCheckAlloc<A> {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(Kind::Alloc, layout.size());
        // SAFETY: forwarded caller contract.
        unsafe { self.inner.alloc(layout) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note(Kind::Alloc, layout.size());
        // SAFETY: forwarded caller contract.
        unsafe { self.inner.alloc_zeroed(layout) }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        note(Kind::Dealloc, layout.size());
        // SAFETY: forwarded caller contract.
        unsafe { self.inner.dealloc(ptr, layout) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note(Kind::Realloc, new_size);
        // SAFETY: forwarded caller contract.
        unsafe { self.inner.realloc(ptr, layout, new_size) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_nesting() {
        assert!(!in_rt_scope());
        {
            let _a = RtScope::enter();
            assert!(in_rt_scope());
            {
                let _b = RtScope::enter();
                assert!(in_rt_scope());
            }
            assert!(in_rt_scope());
        }
        assert!(!in_rt_scope());
        debug_assert_not_rt();
    }

    #[test]
    fn scope_is_per_thread() {
        let _rt = RtScope::enter();
        std::thread::spawn(|| assert!(!in_rt_scope()))
            .join()
            .expect("thread");
    }

    #[test]
    fn blocking_calls_count_only_inside_rt_scopes() {
        let thread0 = thread_blocking_calls();
        let global0 = global_blocking_calls();
        note_blocking_call();
        let m = CheckedMutex::new(1);
        drop(m.lock());
        assert_eq!(
            thread_blocking_calls(),
            thread0,
            "outside a scope nothing counts"
        );
        {
            let _rt = RtScope::enter();
            note_blocking_call();
            drop(m.lock());
            drop(m.try_lock());
        }
        assert_eq!(thread_blocking_calls() - thread0, 3);
        assert!(global_blocking_calls() - global0 >= 3);
        assert_eq!(m.into_inner().ok(), Some(1));
    }

    #[test]
    #[cfg_attr(miri, ignore = "getrusage is not supported by Miri")]
    fn voluntary_switches_only_on_linux() {
        let v = thread_voluntary_switches();
        assert_eq!(v.is_some(), cfg!(target_os = "linux"));
    }

    #[test]
    fn violations_add() {
        let a = AllocViolations {
            allocs: 1,
            deallocs: 0,
            reallocs: 0,
            last_size: 8,
        };
        let sum = a.add(&AllocViolations::default());
        assert_eq!(sum, a, "a clean addend keeps last_size");
        let b = a.add(&AllocViolations {
            allocs: 0,
            deallocs: 2,
            reallocs: 1,
            last_size: 64,
        });
        assert_eq!(
            (b.allocs, b.deallocs, b.reallocs, b.last_size),
            (1, 2, 1, 64)
        );
    }

    #[test]
    fn violations_since() {
        let a = AllocViolations {
            allocs: 3,
            deallocs: 1,
            reallocs: 0,
            last_size: 16,
        };
        let b = AllocViolations {
            allocs: 5,
            deallocs: 1,
            reallocs: 1,
            last_size: 32,
        };
        let d = b.since(&a);
        assert_eq!(
            (d.allocs, d.deallocs, d.reallocs, d.last_size),
            (2, 0, 1, 32)
        );
        assert_eq!(d.total(), 3);
        assert!(a.since(&a).is_clean());
        assert_eq!(a.since(&a).last_size, 0);
    }
}
