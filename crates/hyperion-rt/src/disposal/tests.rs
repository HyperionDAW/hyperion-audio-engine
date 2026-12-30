#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::AtomicUsize;

use super::*;

/// Records the thread that dropped it.
struct Probe(Arc<Mutex<Option<ThreadId>>>);

impl Drop for Probe {
    fn drop(&mut self) {
        *self.0.lock().unwrap() = Some(std::thread::current().id());
    }
}

#[test]
fn a_retired_value_is_destroyed_by_the_control_thread() {
    let woken = Arc::new(AtomicUsize::new(0));
    let w = Arc::clone(&woken);
    let queue = DisposalQueue::with_wake(move || {
        w.fetch_add(1, Ordering::SeqCst);
    });
    let dropped_on = Arc::new(Mutex::new(None));
    let retired = queue.retire(Probe(Arc::clone(&dropped_on)));
    assert!(retired.0.lock().unwrap().is_none(), "derefs to the value");
    let worker = std::thread::spawn(move || {
        drop(retired);
    });
    worker.join().unwrap();
    assert!(dropped_on.lock().unwrap().is_none(), "not on the worker");
    assert_eq!(queue.pending(), 1);
    assert_eq!(woken.load(Ordering::SeqCst), 1, "the loop was woken");
    assert_eq!(queue.drain(), 1);
    assert_eq!(
        *dropped_on.lock().unwrap(),
        Some(std::thread::current().id())
    );
}

#[test]
fn drain_runs_only_on_the_owner_and_repeats_until_empty() {
    let queue = DisposalQueue::new();
    let ran = Arc::new(AtomicUsize::new(0));
    let (q, r) = (queue.clone(), Arc::clone(&ran));
    queue.post(move || {
        r.fetch_add(1, Ordering::SeqCst);
        // Posted by a disposal: runs in the same drain.
        let r = Arc::clone(&r);
        q.post(move || {
            r.fetch_add(1, Ordering::SeqCst);
        });
        // No re-entry from inside a disposal.
        assert_eq!(q.drain(), 0);
    });
    let other = queue.clone();
    let off_thread = std::thread::spawn(move || (other.drain(), other.is_owner_thread()))
        .join()
        .unwrap();
    assert_eq!(off_thread, (0, false));
    assert!(queue.is_owner_thread());
    assert_eq!(queue.drain(), 2);
    assert_eq!(ran.load(Ordering::SeqCst), 2);
    assert_eq!(queue.pending(), 0);
}

#[test]
fn the_last_handle_drains_on_the_owner_thread() {
    let ran = Arc::new(AtomicUsize::new(0));
    let queue = DisposalQueue::new();
    let r = Arc::clone(&ran);
    queue.post(move || {
        r.fetch_add(1, Ordering::SeqCst);
    });
    drop(queue);
    assert_eq!(ran.load(Ordering::SeqCst), 1);
}

#[test]
fn a_panicking_disposal_does_not_block_later_drains() {
    let queue = DisposalQueue::new();
    queue.post(|| panic!("vendor destructor threw"));
    let q = queue.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| q.drain()));
    assert!(result.is_err());
    let ran = Arc::new(AtomicUsize::new(0));
    let r = Arc::clone(&ran);
    queue.post(move || {
        r.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(queue.drain(), 1);
    assert_eq!(ran.load(Ordering::SeqCst), 1);
}

#[test]
fn posting_or_retiring_inside_an_rt_scope_is_flagged() {
    use crate::no_alloc::{RtScope, thread_blocking_calls};
    let queue = DisposalQueue::new();
    // A zero-sized value: in debug builds the drop panics inside the RT scope and the value is
    // leaked by design (`Retired` docs); a heap value would make that a real leak, which Miri's
    // leak check reports.
    let retired = queue.retire(());
    let before = thread_blocking_calls();
    let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _rt = RtScope::enter();
        drop(retired);
    }));
    let posted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _rt = RtScope::enter();
        queue.post(|| {});
    }));
    assert_eq!(
        thread_blocking_calls() - before,
        2,
        "counted in every build"
    );
    if cfg!(debug_assertions) {
        assert!(dropped.is_err() && posted.is_err(), "debug builds panic");
        assert_eq!(queue.pending(), 0, "nothing queued from the RT scope");
    } else {
        assert!(dropped.is_ok() && posted.is_ok());
    }
    queue.drain();
    drop(queue.retire(5_u32));
    assert_eq!(queue.drain(), 1, "outside an RT scope it works");
}

#[test]
fn a_retired_dropped_in_an_rt_scope_while_unwinding_is_counted_without_aborting() {
    use crate::no_alloc::{RtScope, thread_blocking_calls};
    let queue = DisposalQueue::new();
    let before = thread_blocking_calls();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _rt = RtScope::enter();
        let _value = queue.retire(vec![0_u8; 16]);
        panic!("test failure while holding a retired value");
    }));
    assert!(result.is_err());
    assert_eq!(thread_blocking_calls() - before, 1, "still counted");
    assert_eq!(queue.drain(), 1, "the value was queued, not leaked");
}
