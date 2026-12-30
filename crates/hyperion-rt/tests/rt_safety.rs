//! Every RT-side operation of the core primitives runs under the allocation checker and must not
//! allocate, reallocate or free.
#![cfg(not(feature = "loom"))]

use hyperion_rt::no_alloc::{self, RtCheckAlloc, RtScope};
use hyperion_rt::{AtomicF32, ClockAnchor, Collector, DenormalGuard, HostTime, Owned, Shared};
use hyperion_rt::{spsc, triple};
use std::hint::black_box;
use std::sync::atomic::Ordering;

#[global_allocator]
static ALLOC: RtCheckAlloc = RtCheckAlloc::system();

fn violations_of<R>(f: impl FnOnce() -> R) -> (R, no_alloc::AllocViolations) {
    drop(black_box(Box::new(0u8)));
    assert!(no_alloc::checker_installed());
    let before = no_alloc::thread_violations();
    let r = {
        let _rt = RtScope::enter();
        f()
    };
    (r, no_alloc::thread_violations().since(&before))
}

#[track_caller]
fn assert_clean<R>(f: impl FnOnce() -> R) -> R {
    let (r, v) = violations_of(f);
    assert!(v.is_clean(), "RT section touched the allocator: {v:?}");
    r
}

#[test]
fn checker_catches_alloc_and_free() {
    let ((), v) = violations_of(|| {
        black_box(vec![1u8; 32]);
    });
    assert_eq!((v.allocs, v.deallocs, v.last_size), (1, 1, 32));

    let s = String::from("audio");
    let ((), v) = violations_of(move || drop(black_box(s)));
    assert_eq!((v.allocs, v.deallocs), (0, 1));

    let mut grow = Vec::<u32>::with_capacity(1);
    let ((), v) = violations_of(|| grow.extend([1, 2, 3, 4]));
    assert_eq!(v.reallocs + v.allocs, 1);
    assert!(no_alloc::global_violation_count() >= 4);
}

#[test]
fn callback_profiler_records_without_the_allocator() {
    let mut p = hyperion_rt::profiler::CallbackProfiler::new();
    let block = [0.1f32; 256];
    assert_clean(|| {
        for i in 0..20_000u32 {
            p.record(f64::from(i % 7) * 0.5, 2.9, &[&block, &block]);
        }
    });
    let s = p.snapshot();
    assert_eq!(s.callbacks, 20_000);
    assert!(s.deadline_misses > 0 && (s.p99_callback_ms - 3.0).abs() < 1e-12);
}

#[test]
fn spsc_rt_side() {
    let (mut tx, mut rx) = spsc::channel::<u64>(64);
    let mut out = [0u64; 16];
    assert_clean(|| {
        for round in 0..100u64 {
            assert!(tx.push(round).is_ok());
            assert_eq!(tx.push_slice(&[round; 8]), 8);
            assert_eq!(tx.push_iter(0..4), 4);
            assert_eq!(rx.pop(), Some(round));
            assert_eq!(rx.pop_slice(&mut out[..8]), 8);
            assert_eq!(rx.drain(usize::MAX).count(), 4);
        }
    });
}

#[test]
fn triple_rt_side() {
    let (mut w, mut r) = triple::triple([0.0f32; 256]);
    assert_clean(|| {
        for i in 0..100u16 {
            w.write_mut().fill(f32::from(i));
            w.publish();
            black_box(r.read()[255]);
        }
    });
}

#[test]
fn collector_drops_are_deferred() {
    let mut c = Collector::new();
    let h = c.handle();
    let owned = Owned::new(&h, vec![0.0f32; 4096]);
    let shared = Shared::new(&h, String::from("sample data"));
    let shared2 = shared.clone();
    assert_clean(move || {
        black_box(owned.len());
        drop(owned);
        let s3 = shared2.clone();
        drop(shared2);
        drop(s3);
        drop(shared);
    });
    assert_eq!(c.collect(), 2);
    assert_eq!(c.allocated(), 0);
}

#[test]
fn atomics_clock_and_denormal_guard() {
    let a = AtomicF32::new(0.0);
    assert_clean(|| {
        let _ftz = DenormalGuard::new();
        let anchor = ClockAnchor::new(HostTime::now(), 0, 48_000.0);
        a.store(1.0, Ordering::Relaxed);
        a.fetch_add(0.5, Ordering::AcqRel);
        black_box(anchor.offset_in_block(HostTime::now(), 64));
        black_box(HostTime::now().to_native_ticks());
    });
}

#[test]
fn load_meter_and_rt_log_rt_side() {
    let (mut meter, monitor) =
        hyperion_rt::load::load_meter(hyperion_rt::load::LoadConfig::new(48_000.0));
    let mut hub = hyperion_rt::log::LogHub::new(64);
    let mut logger = hub.logger();
    meter.record(1, 2); // first record outside, like a warm-up callback
    assert_clean(|| {
        for i in 0..1_000u32 {
            meter.measure(128, || black_box(i));
            meter.set_sample_rate(if i % 2 == 0 { 44_100.0 } else { 48_000.0 });
            hyperion_rt::rt_log!(logger, hyperion_rt::log::LogLevel::Warn, "block {}", i);
        }
    });
    assert_eq!(monitor.snapshot().callbacks, 1_001);
    assert_eq!(hub.drain().count(), 64);
    assert_eq!(hub.dropped(), 1_000 - 64);
}
