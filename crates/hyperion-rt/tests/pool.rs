//! RtWorkerPool under the allocation checker and under many rapid runs.
#![cfg(not(feature = "loom"))]
#![allow(clippy::expect_used)] // test helpers

use hyperion_rt::no_alloc::{self, RtCheckAlloc, RtScope};
use hyperion_rt::pool::{RtJobCtx, RtWorkerPool, RtWorkerPoolConfig};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

#[global_allocator]
static ALLOC: RtCheckAlloc = RtCheckAlloc::system();

fn with_timeout<T: Send + 'static>(secs: u64, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(secs))
        .expect("pool operation hung")
}

/// A job shaped like the graph scheduler's: participants pull items from a shared counter.
struct Work {
    next: AtomicUsize,
    done: AtomicUsize,
    items: usize,
}

impl Work {
    fn new(items: usize) -> Self {
        Self {
            next: AtomicUsize::new(0),
            done: AtomicUsize::new(0),
            items,
        }
    }

    fn reset(&self) {
        self.next.store(0, Ordering::Relaxed);
        self.done.store(0, Ordering::Relaxed);
    }

    fn run(&self, ctx: &RtJobCtx<'_>) {
        if ctx.worker_index() == 0 && self.items > 8 {
            ctx.wake_helpers(1);
        }
        while self.next.fetch_add(1, Ordering::Relaxed) < self.items {
            std::hint::black_box((0..50u32).fold(0u32, u32::wrapping_add));
            self.done.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[test]
fn run_is_allocation_free_on_every_participant() {
    with_timeout(60, || {
        let pool = RtWorkerPool::new(RtWorkerPoolConfig {
            workers: 3,
            ..RtWorkerPoolConfig::default()
        })
        .expect("pool");
        let work = Work::new(64);
        let job = |ctx: &RtJobCtx<'_>| work.run(ctx);
        pool.run(&job, 3); // warm-up outside the measured region

        drop(Box::new(0u8));
        assert!(no_alloc::checker_installed());
        let global_before = no_alloc::global_violation_count();
        let before = no_alloc::thread_violations();
        let mut joined = 0;
        {
            let _rt = RtScope::enter();
            for i in 0..2_000 {
                work.reset();
                let report = pool.run(&job, i % 4);
                joined += report.joined;
                assert_eq!(work.done.load(Ordering::Relaxed), 64);
            }
            // On a machine with few free cores the short runs above may all end before a helper
            // gets a core: give it more runs, for a limited time.
            let start = std::time::Instant::now();
            while joined == 0 && start.elapsed() < Duration::from_secs(30) {
                work.reset();
                joined += pool.run(&job, 3).joined;
                assert_eq!(work.done.load(Ordering::Relaxed), 64);
            }
        }
        let caller = no_alloc::thread_violations().since(&before);
        assert!(caller.is_clean(), "caller allocated: {caller:?}");
        assert_eq!(
            no_alloc::global_violation_count(),
            global_before,
            "a worker allocated inside its RT scope"
        );
        assert!(joined > 0, "helpers never joined");
    });
}

#[test]
fn many_rapid_runs_complete() {
    with_timeout(120, || {
        let pool = RtWorkerPool::new(RtWorkerPoolConfig {
            workers: 4,
            spin: Duration::from_micros(20),
            ..RtWorkerPoolConfig::default()
        })
        .expect("pool");
        let mut total_joined = 0usize;
        for round in 0..20_000usize {
            let work = Work::new(round % 48);
            let job = |ctx: &RtJobCtx<'_>| work.run(ctx);
            let report = pool.run(&job, round % 5);
            assert!(!report.inline_only && !report.worker_panicked);
            assert_eq!(work.done.load(Ordering::Relaxed), round % 48);
            total_joined += report.joined;
            if round % 5_000 == 0 {
                // Let workers park so the wake path is exercised too.
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        assert!(total_joined > 0);
    });
}

/// Wake-up telemetry is recorded on the RT side without allocating, while a non-RT thread reads
/// snapshots concurrently, and the recorded wake latencies are internally consistent.
#[test]
fn wake_telemetry_is_rt_safe_and_consistent() {
    use hyperion_rt::pool::LATENCY_BUCKETS_US;
    use std::sync::atomic::AtomicBool;

    with_timeout(60, || {
        let pool = RtWorkerPool::new(RtWorkerPoolConfig {
            workers: 2,
            spin: Duration::from_micros(20),
            ..RtWorkerPoolConfig::default()
        })
        .expect("pool");
        let arrived = AtomicUsize::new(0);
        // Keeps the run open until both helpers joined (bounded), so every wake is followed by a
        // join and the wake path is exercised on each round.
        let job = |ctx: &RtJobCtx<'_>| {
            if ctx.worker_index() == 0 {
                let give_up = hyperion_rt::clock::HostTime::now() + Duration::from_millis(20);
                while arrived.load(Ordering::Acquire) < 2
                    && hyperion_rt::clock::HostTime::now() < give_up
                {
                    std::hint::spin_loop();
                }
            } else {
                arrived.fetch_add(1, Ordering::AcqRel);
            }
        };
        pool.run(&job, 2); // warm-up
        pool.reset_telemetry();

        drop(Box::new(0u8));
        let global_before = no_alloc::global_violation_count();
        let stop = AtomicBool::new(false);
        let rounds = 40;
        std::thread::scope(|s| {
            // Non-RT reader: snapshots must never block or tear the writer.
            let reader = s.spawn(|| {
                let mut reads = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    // Fields are read one by one, so nothing cross-field holds mid-run; the
                    // point is that reading never blocks or disturbs the RT side.
                    std::hint::black_box(pool.telemetry());
                    reads += 1;
                    std::thread::yield_now();
                }
                reads
            });
            for _ in 0..rounds {
                // Outside the RT scope: let both helpers finish their spin and park.
                std::thread::sleep(Duration::from_millis(2));
                arrived.store(0, Ordering::Relaxed);
                let before = no_alloc::thread_violations();
                {
                    let _rt = RtScope::enter();
                    let report = pool.run(&job, 2);
                    assert!(!report.inline_only && !report.worker_panicked);
                }
                let caller = no_alloc::thread_violations().since(&before);
                assert!(caller.is_clean(), "caller allocated: {caller:?}");
            }
            stop.store(true, Ordering::Relaxed);
            assert!(reader.join().expect("reader") > 0);
        });
        assert_eq!(
            no_alloc::global_violation_count(),
            global_before,
            "a worker allocated inside its RT scope"
        );

        // Let a helper that was woken but not admitted finish recording.
        std::thread::sleep(Duration::from_millis(20));
        let t = pool.telemetry();
        assert_eq!(t.runs, rounds);
        assert!(t.parks > 0, "helpers never parked: {t:?}");
        assert!(t.wakes > 0, "no parked helper was woken: {t:?}");
        let w = t.wake_latency;
        assert!(w.count > 0 && w.count <= t.wakes, "{t:?}");
        assert_eq!(w.histogram.iter().sum::<u64>(), w.count);
        assert!(w.max_ns >= w.mean_ns() && w.mean_ns() > 0);
        assert!(
            w.quantile_bound_us(0.5)
                .is_none_or(|b| LATENCY_BUCKETS_US.contains(&b))
        );
        let j = t.join_latency;
        assert_eq!(j.count, t.joins);
        assert_eq!(j.histogram.iter().sum::<u64>(), j.count);
    });
}
