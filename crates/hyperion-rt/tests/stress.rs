//! Multi-threaded stress tests for the lock-free primitives.
#![cfg(not(feature = "loom"))]

use hyperion_rt::{Collector, Owned, Shared, spsc, triple};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

const SPSC_ITEMS: u64 = 300_000;

#[test]
fn spsc_preserves_order_across_threads() {
    let (mut tx, mut rx) = spsc::channel::<u64>(61);
    let producer = thread::spawn(move || {
        let mut next = 0u64;
        let mut batch = [0u64; 7];
        while next < SPSC_ITEMS {
            match next % 3 {
                0 => {
                    if tx.push(next).is_ok() {
                        next += 1;
                    }
                }
                1 => {
                    for (i, slot) in batch.iter_mut().enumerate() {
                        *slot = next + i as u64;
                    }
                    let n = usize::try_from(SPSC_ITEMS - next)
                        .map_or(batch.len(), |r| r.min(batch.len()));
                    next += tx.push_slice(&batch[..n]) as u64;
                }
                _ => {
                    let end = (next + 5).min(SPSC_ITEMS);
                    next += tx.push_iter(next..end) as u64;
                }
            }
            if tx.is_full() {
                std::hint::spin_loop();
            }
        }
    });
    let mut expected = 0u64;
    let mut buf = [0u64; 13];
    while expected < SPSC_ITEMS {
        match expected % 3 {
            0 => {
                if let Some(v) = rx.pop() {
                    assert_eq!(v, expected);
                    expected += 1;
                }
            }
            1 => {
                let n = rx.pop_slice(&mut buf);
                for &v in &buf[..n] {
                    assert_eq!(v, expected);
                    expected += 1;
                }
            }
            _ => {
                for v in rx.drain(9) {
                    assert_eq!(v, expected);
                    expected += 1;
                }
            }
        }
    }
    producer.join().expect("producer");
    assert!(rx.is_empty());
}

#[test]
fn triple_never_tears_and_never_goes_back() {
    const LAST: u64 = 200_000;
    let (mut w, mut r) = triple::triple([0u64; 16]);
    let writer = thread::spawn(move || {
        for i in 1..=LAST {
            w.write_mut().fill(i);
            w.publish();
        }
    });
    let mut last = 0;
    let mut distinct = 0u64;
    while last < LAST {
        let (v, updated) = r.read_updated();
        let first = v[0];
        assert!(v.iter().all(|&x| x == first), "torn read: {v:?}");
        assert!(first >= last, "went back from {last} to {first}");
        if updated && first != last {
            distinct += 1;
        }
        last = first;
    }
    writer.join().expect("writer");
    assert!(distinct > 0);
}

struct Counted(Arc<AtomicUsize>);

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn collector_frees_everything_exactly_once() {
    const PER_THREAD: usize = 20_000;
    const THREADS: usize = 4;
    let drops = Arc::new(AtomicUsize::new(0));
    let mut collector = Collector::new();
    let done = Arc::new(AtomicBool::new(false));

    // "RT" threads receive values through queues and drop them; the main thread allocates and
    // collects concurrently.
    let mut senders = Vec::new();
    let mut workers = Vec::new();
    for _ in 0..THREADS {
        let (tx, mut rx) = spsc::channel::<(Owned<Counted>, Shared<Counted>)>(128);
        senders.push(tx);
        let done = done.clone();
        workers.push(thread::spawn(move || {
            let mut received = 0usize;
            while received < PER_THREAD {
                for (owned, shared) in rx.drain(usize::MAX) {
                    drop(owned);
                    drop(shared);
                    received += 1;
                }
                if done.load(Ordering::Relaxed) {
                    break;
                }
            }
            received
        }));
    }

    let h = collector.handle();
    let mut keep = Vec::new();
    for i in 0..PER_THREAD {
        for tx in &mut senders {
            let shared = Shared::new(&h, Counted(drops.clone()));
            if i % 1000 == 0 {
                keep.push(shared.clone());
            }
            let mut item = (Owned::new(&h, Counted(drops.clone())), shared);
            loop {
                match tx.push(item) {
                    Ok(()) => break,
                    Err(back) => {
                        item = back;
                        collector.collect();
                    }
                }
            }
        }
        if i % 256 == 0 {
            collector.collect();
        }
    }
    let received: usize = workers.into_iter().map(|w| w.join().expect("worker")).sum();
    done.store(true, Ordering::Relaxed);
    assert_eq!(received, PER_THREAD * THREADS);

    collector.collect();
    let kept = keep.len();
    assert_eq!(
        drops.load(Ordering::Relaxed),
        2 * PER_THREAD * THREADS - kept
    );
    drop(keep);
    collector.collect();
    assert_eq!(drops.load(Ordering::Relaxed), 2 * PER_THREAD * THREADS);
    assert_eq!(collector.allocated(), 0);
}
