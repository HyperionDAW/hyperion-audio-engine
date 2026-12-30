//! Process-wide RT checks: RT scopes on threads the test does not run itself (device callbacks,
//! graph workers) are caught by `GlobalRtWatch` and by the soak report. One test function, so
//! nothing else in this binary touches the global counters meanwhile.
#![allow(clippy::unwrap_used, missing_docs)]

use hyperion_rt::no_alloc::{CheckedMutex, RtScope, note_blocking_call};
use hyperion_testkit::rt::GlobalRtWatch;
use hyperion_testkit::soak::{SoakConfig, run_soak};
use std::hint::black_box;
use std::time::Duration;

hyperion_testkit::install_rt_guard!();

/// Runs `f` inside an RT scope on a new thread (as a device callback would).
fn on_rt_thread(f: impl FnOnce() + Send + 'static) {
    std::thread::spawn(move || {
        let _rt = RtScope::enter();
        f();
    })
    .join()
    .unwrap();
}

#[test]
fn rt_threads_are_watched_process_wide() {
    // Clean RT work on another thread.
    let watch = GlobalRtWatch::start();
    on_rt_thread(|| {
        black_box(1 + 1);
    });
    watch.assert_clean();

    // An allocation and a marked lock on another RT thread.
    // The first lock of a mutex allocates on some systems (macOS), so it happens outside.
    let m = std::sync::Arc::new(CheckedMutex::new(()));
    drop(m.lock());
    let rt_m = std::sync::Arc::clone(&m);
    let watch = GlobalRtWatch::start();
    on_rt_thread(move || {
        black_box(Box::new(7u64));
        drop(rt_m.lock());
    });
    let v = watch.since();
    assert_eq!(v.alloc.allocs, 1, "{v}");
    assert_eq!(v.alloc.deallocs, 1, "{v}");
    assert_eq!(v.blocking_calls, 1, "{v}");
    assert!(std::panic::catch_unwind(|| watch.assert_clean()).is_err());

    // Soak: a blocking call on the soak thread shows in its own and the process-wide counts.
    let mut config = SoakConfig::new(48_000.0, 256, Duration::from_millis(50));
    config.promote = None;
    config.warmup_blocks = 0;
    let report = run_soak(&config, |b| {
        if b.index == 0 {
            note_blocking_call();
        }
    })
    .unwrap();
    assert_eq!(report.blocking_calls, Some(1), "{report}");
    let all = report.all_threads.unwrap();
    assert!(all.blocking_calls >= 1, "{report}");
    assert!(!report.rt_clean(), "{report}");
    assert!(
        report.to_string().contains("RT blocking calls: 1"),
        "{report}"
    );

    // A clean soak is clean on all threads.
    let report = run_soak(&config, |_| {
        black_box(1 + 1);
    })
    .unwrap();
    assert!(report.rt_clean(), "{report}");
    assert_eq!(report.blocking_calls, Some(0));
    assert_eq!(report.all_threads.unwrap(), Default::default());
}
