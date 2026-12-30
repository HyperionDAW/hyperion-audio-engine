//! The RT guard must catch allocation and deallocation (negative tests) and pass clean code.

use hyperion_rt::pool::{RtJobCtx, RtWorkerPool, RtWorkerPoolConfig};
use hyperion_testkit::rt::{
    CheckedMutex, assert_rt_safe, assert_rt_safe_on_pool, check_rt, check_rt_safe, guard_installed,
};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

hyperion_testkit::install_rt_guard!();

#[test]
fn guard_is_installed() {
    assert!(guard_installed());
}

#[test]
fn clean_code_passes() {
    let mut buf = [0.0f32; 512];
    let peak = assert_rt_safe(|| {
        for (i, s) in buf.iter_mut().enumerate() {
            *s = (i as f32 * 0.01).sin();
        }
        buf.iter().fold(0.0f32, |m, s| m.max(s.abs()))
    });
    assert!(peak > 0.9);
}

#[test]
#[should_panic(expected = "RT-safety violation: 1 allocation(s)")]
fn allocation_is_caught() {
    assert_rt_safe(|| {
        black_box(Box::new([0u8; 64]));
    });
}

#[test]
#[should_panic(expected = "1 deallocation(s)")]
fn deallocation_is_caught() {
    let v = vec![1.0f32; 128];
    assert_rt_safe(move || drop(black_box(v)));
}

#[test]
#[should_panic(expected = "RT-safety violation")]
fn growth_is_caught() {
    let mut v: Vec<u8> = Vec::with_capacity(4);
    v.extend_from_slice(&[1, 2, 3, 4]);
    assert_rt_safe(|| v.push(5));
}

#[test]
fn counts_are_reported() {
    let ((), v) = check_rt_safe(|| {
        let s = black_box(String::from("x")) + "yz";
        drop(black_box(s));
    });
    assert_eq!(v.allocs, 1);
    assert_eq!(v.deallocs, 1);
    assert!(v.reallocs >= 1, "{v:?}");
}

#[test]
fn other_threads_do_not_count() {
    let ((), v) = check_rt_safe(|| {
        // Spawning would allocate on this thread, so use a pre-spawned helper instead.
    });
    assert!(v.is_clean());
    let helper = std::thread::spawn(|| black_box(vec![0u8; 1024]).len());
    let ((), v) = check_rt_safe(|| {
        black_box(1 + 1);
    });
    assert!(v.is_clean());
    assert_eq!(helper.join().expect("helper"), 1024);
}

#[test]
#[should_panic(expected = "1 blocking call(s)")]
fn marked_lock_is_caught() {
    let m = CheckedMutex::new(0u32);
    assert_rt_safe(|| *m.lock().unwrap_or_else(std::sync::PoisonError::into_inner) += 1);
}

#[test]
fn blocking_calls_are_reported_per_thread() {
    let m = CheckedMutex::new(0u32);
    // The first lock of a mutex allocates on some systems (macOS).
    drop(m.lock());
    let ((), v) = check_rt(|| {
        hyperion_rt::no_alloc::note_blocking_call();
        drop(m.try_lock());
    });
    assert_eq!(v.blocking_calls, 2, "{v}");
    assert!(v.alloc.is_clean());
    assert!(!v.is_clean());
    // Outside an RT scope the same calls are free.
    drop(m.lock());
    let (_, v) = check_rt(|| black_box(1 + 1));
    assert!(v.is_clean(), "{v}");
}

#[cfg(target_os = "linux")]
#[test]
fn unmarked_blocking_shows_as_voluntary_switches_on_linux() {
    let ((), v) = check_rt(|| std::thread::sleep(std::time::Duration::from_millis(2)));
    assert!(v.voluntary_switches.unwrap_or(0) > 0, "{v}");
}

/// One run on `pool` whose helper is still busy when the caller is done, so the caller parks.
fn run_that_parks(pool: &RtWorkerPool) {
    let joined = AtomicBool::new(false);
    pool.run(
        &|ctx: &RtJobCtx<'_>| {
            if ctx.worker_index() == 0 {
                while !joined.load(Ordering::Acquire) {
                    std::hint::spin_loop();
                }
            } else {
                joined.store(true, Ordering::Release);
                std::thread::sleep(Duration::from_millis(5));
            }
        },
        1,
    );
}

#[allow(clippy::expect_used, reason = "test helper")]
fn one_helper() -> RtWorkerPool {
    RtWorkerPool::new(RtWorkerPoolConfig {
        workers: 1,
        ..RtWorkerPoolConfig::default()
    })
    .expect("pool")
}

#[test]
fn the_wait_for_pool_helpers_passes() {
    let pool = one_helper();
    assert_rt_safe_on_pool(Some(&pool), || run_that_parks(&pool));
    assert_eq!(pool.telemetry().runner_parks, 1);
}

#[test]
#[should_panic(expected = "RT-safety violation: 1 allocation(s)")]
fn allocation_beside_a_pool_run_is_caught() {
    let pool = one_helper();
    assert_rt_safe_on_pool(Some(&pool), || {
        run_that_parks(&pool);
        std::mem::forget(black_box(Box::new([0u8; 64])));
    });
}

#[cfg(target_os = "linux")]
#[test]
#[should_panic(expected = "(1 runner park(s))")]
fn blocking_beside_a_pool_run_is_caught_on_linux() {
    let pool = one_helper();
    assert_rt_safe_on_pool(Some(&pool), || {
        run_that_parks(&pool);
        std::thread::sleep(Duration::from_millis(2));
    });
}

#[cfg(target_os = "linux")]
#[test]
#[should_panic(expected = "RT-safety violation")]
fn a_park_without_a_named_pool_is_caught_on_linux() {
    let pool = one_helper();
    assert_rt_safe_on_pool(None, || run_that_parks(&pool));
}
