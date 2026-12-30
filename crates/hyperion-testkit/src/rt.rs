//! RT-safety assertions.
//!
//! Install the checking allocator once per test binary (integration test file or the crate's
//! unit-test build), then wrap RT code in [`assert_rt_safe`]:
//!
//! ```ignore
//! hyperion_testkit::install_rt_guard!();
//!
//! #[test]
//! fn process_is_rt_safe() {
//!     let mut node = MyNode::prepared(48_000.0, 64); // allocations are fine here
//!     hyperion_testkit::rt::assert_rt_safe(|| node.process(&mut ctx));
//! }
//! ```
//!
//! The check is per thread: allocations by other test threads are not counted. It sees every
//! `alloc`, `alloc_zeroed`, `realloc` and `dealloc` that goes through the global allocator, which
//! includes dropping a heap value inside the closure.
//!
//! Blocking calls are counted where code marks them (`hyperion_rt::no_alloc::note_blocking_call`,
//! `debug_assert_not_rt`, `CheckedMutex`); a plain `std::sync::Mutex` or file read is not seen,
//! except on Linux, where the thread's voluntary context switches catch any blocking.
//!
//! RT code on threads the test does not run itself (device callbacks, graph workers) is checked
//! with [`GlobalRtWatch`]: a before/after snapshot of the process-wide counters.

use hyperion_rt::no_alloc;
pub use hyperion_rt::no_alloc::{AllocViolations, CheckedMutex, RtCheckAlloc, RtScope};
use hyperion_rt::pool::RtWorkerPool;
use std::fmt;

/// Installs [`RtCheckAlloc`] as the `#[global_allocator]` of the current binary. Use once, at
/// module level, in each test binary that calls [`assert_rt_safe`].
#[macro_export]
macro_rules! install_rt_guard {
    () => {
        #[global_allocator]
        static HYPERION_TESTKIT_RT_GUARD: $crate::rt::RtCheckAlloc =
            $crate::rt::RtCheckAlloc::system();
    };
}

/// `true` when the checking allocator is this process's global allocator.
pub fn guard_installed() -> bool {
    // Make sure at least one allocation went through the global allocator.
    drop(std::hint::black_box(Box::new(0u8)));
    no_alloc::checker_installed()
}

/// Runs `f` inside an [`RtScope`] and returns its result together with the allocator calls it
/// made on this thread.
///
/// # Panics
/// If the checking allocator is not installed (the check would be vacuous).
#[track_caller]
pub fn check_rt_safe<R>(f: impl FnOnce() -> R) -> (R, AllocViolations) {
    assert!(
        guard_installed(),
        "hyperion_testkit::install_rt_guard!() is missing in this test binary"
    );
    let before = no_alloc::thread_violations();
    let result = {
        let _rt = RtScope::enter();
        f()
    };
    (result, no_alloc::thread_violations().since(&before))
}

/// RT violations of a check: allocator calls, marked blocking calls and (Linux) voluntary
/// context switches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RtViolations {
    /// Allocator calls.
    pub alloc: AllocViolations,
    /// Blocking calls marked with `note_blocking_call` (locks, waits, I/O).
    pub blocking_calls: u64,
    /// Voluntary context switches of the checked thread (it blocked); `None` where the OS does
    /// not report them (all but Linux) or for process-wide checks.
    pub voluntary_switches: Option<u64>,
}

impl RtViolations {
    /// Nothing was counted.
    pub fn is_clean(&self) -> bool {
        self.alloc.is_clean()
            && self.blocking_calls == 0
            && self.voluntary_switches.unwrap_or(0) == 0
    }
}

impl fmt::Display for RtViolations {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let a = &self.alloc;
        write!(
            f,
            "{} allocation(s), {} deallocation(s), {} reallocation(s) (last request {} bytes), \
             {} blocking call(s)",
            a.allocs, a.deallocs, a.reallocs, a.last_size, self.blocking_calls
        )?;
        if let Some(v) = self.voluntary_switches {
            write!(f, ", {v} voluntary context switch(es)")?;
        }
        Ok(())
    }
}

/// Runs `f` inside an [`RtScope`] and returns its result with every RT violation it caused on
/// this thread (allocations, marked blocking calls, Linux voluntary context switches).
///
/// # Panics
/// If the checking allocator is not installed (the check would be vacuous).
#[track_caller]
pub fn check_rt<R>(f: impl FnOnce() -> R) -> (R, RtViolations) {
    let blocking = no_alloc::thread_blocking_calls();
    let switches = no_alloc::thread_voluntary_switches();
    let (result, alloc) = check_rt_safe(f);
    let switches_after = no_alloc::thread_voluntary_switches();
    let v = RtViolations {
        alloc,
        blocking_calls: no_alloc::thread_blocking_calls() - blocking,
        voluntary_switches: switches
            .zip(switches_after)
            .map(|(a, b)| b.saturating_sub(a)),
    };
    (result, v)
}

/// Runs `f` as RT code and panics if it allocated, reallocated or freed heap memory, made a
/// marked blocking call or (Linux) blocked.
///
/// # Panics
/// On any violation inside `f`, or if the guard is not installed.
#[track_caller]
pub fn assert_rt_safe<R>(f: impl FnOnce() -> R) -> R {
    let (result, v) = check_rt(f);
    assert!(
        v.is_clean(),
        "RT-safety violation: {v} inside assert_rt_safe"
    );
    result
}

/// [`assert_rt_safe`] for code that runs jobs on the helper threads of `pool`.
///
/// At the end of a run the calling thread waits for its helpers: a short spin, then a park. A
/// park is a voluntary context switch, so as many switches as `pool` counted runner parks
/// during `f` pass. Allocations, marked blocking calls and any further switch fail as in
/// [`assert_rt_safe`], and with `None` (no helper threads) this is [`assert_rt_safe`].
///
/// No other thread may run jobs on `pool` meanwhile: its parks would count too.
///
/// # Panics
/// On any other violation inside `f`, or if the guard is not installed.
#[track_caller]
pub fn assert_rt_safe_on_pool<R>(pool: Option<&RtWorkerPool>, f: impl FnOnce() -> R) -> R {
    let Some(pool) = pool else {
        return assert_rt_safe(f);
    };
    let before = pool.telemetry().runner_parks;
    let (result, v) = check_rt(f);
    let parks = pool.telemetry().runner_parks - before;
    let unexplained = v.voluntary_switches.map(|n| n.saturating_sub(parks));
    assert!(
        RtViolations {
            voluntary_switches: unexplained,
            ..v
        }
        .is_clean(),
        "RT-safety violation: {v} inside assert_rt_safe_on_pool ({parks} runner park(s))"
    );
    result
}

/// Process-wide RT counters between [`start`](Self::start) and [`since`](Self::since): every
/// allocation and marked blocking call made inside an [`RtScope`] on any thread (device
/// callbacks, graph workers, soak threads). Other tests running in parallel in the same binary
/// are counted too; keep such tests in their own test binary or run them serially.
#[derive(Debug, Clone, Copy)]
pub struct GlobalRtWatch {
    alloc: AllocViolations,
    blocking: u64,
}

impl GlobalRtWatch {
    /// Snapshots the counters.
    ///
    /// # Panics
    /// If the checking allocator is not installed.
    #[track_caller]
    pub fn start() -> Self {
        assert!(
            guard_installed(),
            "hyperion_testkit::install_rt_guard!() is missing in this test binary"
        );
        Self {
            alloc: no_alloc::global_violations(),
            blocking: no_alloc::global_blocking_calls(),
        }
    }

    /// Violations on all threads since [`start`](Self::start).
    pub fn since(&self) -> RtViolations {
        RtViolations {
            alloc: no_alloc::global_violations().since(&self.alloc),
            blocking_calls: no_alloc::global_blocking_calls() - self.blocking,
            voluntary_switches: None,
        }
    }

    /// Panics with the counts if any RT scope on any thread violated since `start`.
    #[track_caller]
    pub fn assert_clean(&self) {
        let v = self.since();
        assert!(v.is_clean(), "RT-safety violation on some RT thread: {v}");
    }
}
