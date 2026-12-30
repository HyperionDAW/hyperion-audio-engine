//! Micro-benchmarks for the RT primitives: SPSC push/pop, park → wake latency (raw wait/wake and
//! the worker pool), collector cost, clock, load meter and RT log.
//!
//! Full run (release profile):
//! `cargo bench -p hyperion-rt --bench rt_bench`
//! Without `--bench` on the command line (e.g. `cargo test --benches`) it does a short smoke pass.
#![allow(
    clippy::print_stdout,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    missing_docs
)]

#[cfg(feature = "loom")]
fn main() {}

#[cfg(not(feature = "loom"))]
fn main() {
    bench::main();
}

#[cfg(not(feature = "loom"))]
mod bench {
    use hyperion_rt::clock::HostTime;
    use hyperion_rt::collector::{Collector, Owned};
    use hyperion_rt::load::{LoadConfig, load_meter};
    use hyperion_rt::log::{LogHub, LogLevel, LogValue};
    use hyperion_rt::pool::{LatencyStats, RtJobCtx, RtWorkerPool, RtWorkerPoolConfig};
    use hyperion_rt::spsc;
    use hyperion_rt::thread::{self, PromoteOptions};
    use hyperion_rt::wait;
    use std::hint::black_box;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    #[derive(Clone, Copy)]
    struct Scale {
        quick: bool,
    }

    impl Scale {
        fn n(self, full: usize) -> usize {
            if self.quick {
                (full / 1000).max(10)
            } else {
                full
            }
        }
    }

    /// Median and minimum ns per op over `rounds` batches of `iters` ops.
    fn per_op(rounds: usize, iters: usize, mut batch: impl FnMut(usize)) -> (f64, f64) {
        let mut v: Vec<f64> = (0..rounds)
            .map(|_| {
                let t = Instant::now();
                batch(iters);
                t.elapsed().as_nanos() as f64 / iters as f64
            })
            .collect();
        v.sort_by(f64::total_cmp);
        (v[v.len() / 2], v[0])
    }

    fn report(name: &str, (median, min): (f64, f64), unit: &str) {
        println!("{name:<46} {median:>9.1} {unit} (min {min:.1})");
    }

    fn percentiles(name: &str, mut ns: Vec<u64>) {
        if ns.is_empty() {
            println!("{name:<46} no samples");
            return;
        }
        ns.sort_unstable();
        let n = ns.len();
        let p = |q: f64| {
            let rank = ((q * n as f64) - 1e-9).ceil() as usize;
            ns[rank.clamp(1, n) - 1] as f64 / 1000.0
        };
        println!(
            "{name:<46} p50 {:>7.1} µs  p90 {:>7.1}  p99 {:>7.1}  max {:>8.1}  (n={n})",
            p(0.5),
            p(0.9),
            p(0.99),
            p(1.0)
        );
    }

    pub fn main() {
        let quick = !std::env::args().any(|a| a == "--bench");
        let s = Scale { quick };
        println!(
            "hyperion-rt benchmarks ({}), {} logical CPUs, {}",
            if quick { "smoke pass" } else { "full" },
            std::thread::available_parallelism().map_or(0, usize::from),
            std::env::consts::OS
        );
        // Positional arguments select sections by name prefix, e.g. `-- --bench pool`.
        let only: Vec<String> = std::env::args()
            .skip(1)
            .filter(|a| !a.starts_with('-'))
            .collect();
        let on = |name: &str| only.is_empty() || only.iter().any(|o| name.starts_with(o.as_str()));
        if on("mmcss") {
            mmcss_readback();
        }
        if on("clock") {
            clock_and_meter(s);
        }
        if on("spsc") {
            spsc_single_thread(s);
            spsc_cross_thread(s);
        }
        if on("park") {
            park_wake(s, false);
            park_wake(s, true);
        }
        if on("pool") {
            pool_wake(s);
        }
        if on("collector") {
            collector_cost(s);
        }
        if on("log") {
            rt_log(s);
        }
    }

    /// One line of the pool's own latency telemetry (bucket bounds, not exact quantiles).
    fn telemetry_line(name: &str, l: &LatencyStats) {
        if l.count == 0 {
            println!("{name:<46} no samples");
            return;
        }
        let q = |q: f64| {
            l.quantile_bound_us(q)
                .map_or_else(|| ">2000".to_owned(), |b| format!("<={b}"))
        };
        println!(
            "{name:<46} mean {:>7.1} µs  p50 {} µs  p99 {}  max {:>8.1}  (n={})",
            l.mean_ns() as f64 / 1000.0,
            q(0.5),
            q(0.99),
            l.max_ns as f64 / 1000.0,
            l.count
        );
    }

    fn mmcss_readback() {
        let (before, report) = std::thread::spawn(|| {
            let before = thread::current_thread_priority();
            let report =
                thread::promote_current_thread(&PromoteOptions::default()).map(|p| *p.report());
            (before, report)
        })
        .join()
        .unwrap();
        println!("thread priority before promotion {before:?}, after {report:?}");
    }

    fn clock_and_meter(s: Scale) {
        let iters = s.n(1_000_000);
        report(
            "HostTime::now",
            per_op(9, iters, |n| {
                for _ in 0..n {
                    black_box(HostTime::now());
                }
            }),
            "ns/op",
        );
        let (mut meter, monitor) = load_meter(LoadConfig::new(48_000.0));
        report(
            "LoadMeter::measure (2 clock reads + record)",
            per_op(9, iters, |n| {
                for _ in 0..n {
                    meter.measure(128, || black_box(0));
                }
            }),
            "ns/op",
        );
        black_box(monitor.snapshot());
    }

    fn spsc_single_thread(s: Scale) {
        let iters = s.n(2_000_000);
        let (mut tx, mut rx) = spsc::channel::<u64>(1024);
        report(
            "spsc push+pop u64, same thread",
            per_op(9, iters, |n| {
                for i in 0..n as u64 {
                    tx.push(black_box(i)).unwrap();
                    black_box(rx.pop());
                }
            }),
            "ns/pair",
        );
        let batch = [7u64; 64];
        let mut out = [0u64; 64];
        let rounds = s.n(200_000);
        let (median, min) = per_op(9, rounds, |n| {
            for _ in 0..n {
                tx.push_slice(black_box(&batch));
                black_box(rx.pop_slice(&mut out));
            }
        });
        report(
            "spsc push_slice+pop_slice 64×u64, per item",
            (median / 64.0, min / 64.0),
            "ns/item",
        );
    }

    fn spsc_cross_thread(s: Scale) {
        let items = s.n(20_000_000) as u64;
        let (mut tx, mut rx) = spsc::channel::<u64>(4096);
        let start = Instant::now();
        let consumer = std::thread::spawn(move || {
            let mut expect = 0u64;
            while expect < items {
                if let Some(v) = rx.pop() {
                    assert_eq!(v, expect);
                    expect += 1;
                } else {
                    std::hint::spin_loop();
                }
            }
        });
        for i in 0..items {
            let mut v = i;
            while let Err(back) = tx.push(v) {
                v = back;
                std::hint::spin_loop();
            }
        }
        consumer.join().unwrap();
        let secs = start.elapsed().as_secs_f64();
        println!(
            "{:<46} {:>9.1} M items/s ({:.1} ns/item)",
            "spsc cross-thread throughput u64",
            items as f64 / secs / 1e6,
            secs * 1e9 / items as f64
        );

        // Ping-pong: one item there, one back.
        let trips = s.n(500_000);
        let (mut a_tx, mut a_rx) = spsc::channel::<u64>(16);
        let (mut b_tx, mut b_rx) = spsc::channel::<u64>(16);
        let echo = std::thread::spawn(move || {
            for _ in 0..trips {
                let v = loop {
                    if let Some(v) = a_rx.pop() {
                        break v;
                    }
                    std::hint::spin_loop();
                };
                b_tx.push(v).unwrap();
            }
        });
        let start = Instant::now();
        for i in 0..trips as u64 {
            a_tx.push(i).unwrap();
            while b_rx.pop().is_none() {
                std::hint::spin_loop();
            }
        }
        let per = start.elapsed().as_nanos() as f64 / trips as f64;
        echo.join().unwrap();
        println!(
            "{:<46} {per:>9.1} ns/round trip",
            "spsc ping-pong between two spinning threads"
        );
    }

    /// Waker stamps the time, bumps the word and wakes; the parked waiter measures the delay.
    fn park_wake(s: Scale, promoted: bool) {
        let samples = s.n(3_000).min(3_000);
        let word = Arc::new(AtomicU32::new(0));
        let stamp = Arc::new(AtomicU64::new(0));
        let (w2, s2) = (Arc::clone(&word), Arc::clone(&stamp));
        let waiter = std::thread::spawn(move || {
            let _promotion =
                promoted.then(|| thread::promote_current_thread(&PromoteOptions::default()).ok());
            let mut lat = Vec::with_capacity(samples);
            let mut seen = 0u32;
            // Ends on the last value, so a coalesced wake (two bumps seen at once) cannot hang it.
            while seen < samples as u32 {
                let mut now = w2.load(Ordering::Acquire);
                while now == seen {
                    wait::wait(&w2, seen);
                    now = w2.load(Ordering::Acquire);
                }
                let t = HostTime::now().as_nanos();
                seen = now;
                lat.push(t.saturating_sub(s2.load(Ordering::Acquire)));
            }
            lat
        });
        for i in 1..=samples as u32 {
            // Long enough for the waiter to park again.
            std::thread::sleep(Duration::from_micros(300));
            stamp.store(HostTime::now().as_nanos(), Ordering::Release);
            word.store(i, Ordering::Release);
            wait::wake_one(&word);
        }
        let lat = waiter.join().unwrap();
        percentiles(
            if promoted {
                "park → wake (wait/wake_one), MMCSS waiter"
            } else {
                "park → wake (wait/wake_one), normal waiter"
            },
            lat,
        );
    }

    /// Time from `run` start until a parked (or still spinning) helper starts the job.
    fn pool_wake(s: Scale) {
        for (label, spin, gap) in [
            (
                "pool helper start, parked (gap 2 ms)",
                Duration::from_micros(50),
                Some(Duration::from_millis(2)),
            ),
            (
                "pool helper start, spinning (back to back)",
                Duration::from_micros(50),
                None,
            ),
        ] {
            let pool = RtWorkerPool::new(RtWorkerPoolConfig {
                workers: 1,
                spin,
                ..RtWorkerPoolConfig::default()
            })
            .expect("pool");
            let start = AtomicU64::new(0);
            let arrived = AtomicBool::new(false);
            let latency = AtomicU64::new(0);
            let job = |ctx: &RtJobCtx<'_>| {
                if ctx.worker_index() == 0 {
                    // Keep the run open until the helper shows up (bounded).
                    let give_up = HostTime::now() + Duration::from_millis(20);
                    while !arrived.load(Ordering::Acquire) && HostTime::now() < give_up {
                        std::hint::spin_loop();
                    }
                } else {
                    let t = HostTime::now().as_nanos();
                    latency.store(
                        t.saturating_sub(start.load(Ordering::Relaxed)),
                        Ordering::Relaxed,
                    );
                    arrived.store(true, Ordering::Release);
                }
            };
            let samples = s.n(2_000).min(2_000);
            let mut lat = Vec::with_capacity(samples);
            let mut missed = 0;
            for _ in 0..samples {
                if let Some(gap) = gap {
                    std::thread::sleep(gap);
                }
                arrived.store(false, Ordering::Relaxed);
                start.store(HostTime::now().as_nanos(), Ordering::Relaxed);
                let r = pool.run(&job, 1);
                if r.joined == 1 && arrived.load(Ordering::Acquire) {
                    lat.push(latency.load(Ordering::Relaxed));
                } else {
                    missed += 1;
                }
            }
            percentiles(label, lat);
            let t = pool.telemetry();
            telemetry_line(
                "  telemetry: wake (wake call → worker runs)",
                &t.wake_latency,
            );
            telemetry_line(
                "  telemetry: join (gate open → worker joins)",
                &t.join_latency,
            );
            println!(
                "{:<46} runs {} joins {} parks {} wakes {} runner parks {}",
                "  telemetry: counters", t.runs, t.joins, t.parks, t.wakes, t.runner_parks
            );
            if missed > 0 {
                println!("{:<46} {missed} runs without the helper", "");
            }
        }
    }

    fn collector_cost(s: Scale) {
        let n = s.n(200_000);
        let mut collector = Collector::new();
        let handle = collector.handle();
        let mut owned: Vec<Owned<[u64; 8]>> = Vec::with_capacity(n);
        let mut retire = Vec::new();
        let mut collect = Vec::new();
        let mut boxed = Vec::new();
        for _ in 0..7 {
            owned.extend((0..n).map(|i| Owned::new(&handle, [i as u64; 8])));
            let t = Instant::now();
            while let Some(o) = owned.pop() {
                drop(black_box(o));
            }
            retire.push(t.elapsed().as_nanos() as f64 / n as f64);
            let t = Instant::now();
            let freed = collector.collect();
            collect.push(t.elapsed().as_nanos() as f64 / n as f64);
            assert_eq!(freed, n);

            let t = Instant::now();
            for i in 0..n {
                drop(black_box(Box::new([i as u64; 8])));
            }
            boxed.push(t.elapsed().as_nanos() as f64 / n as f64);
        }
        let med = |v: &mut Vec<f64>| {
            v.sort_by(f64::total_cmp);
            (v[v.len() / 2], v[0])
        };
        report(
            "collector: drop Owned on RT side (retire)",
            med(&mut retire),
            "ns/op",
        );
        report(
            "collector: collect() per freed item",
            med(&mut collect),
            "ns/op",
        );
        report(
            "reference: Box::new + drop (64 B)",
            med(&mut boxed),
            "ns/op",
        );
    }

    fn rt_log(s: Scale) {
        let iters = s.n(1_000_000);
        let mut hub = LogHub::new(1 << 16);
        let mut logger = hub.logger();
        report(
            "RtLogger::log with 2 values (+ drain)",
            per_op(9, iters, |n| {
                for i in 0..n {
                    logger.log(
                        LogLevel::Info,
                        "block {} load {}",
                        &[LogValue::from(i), LogValue::from(0.5f32)],
                    );
                    if i % 32_768 == 32_767 {
                        black_box(hub.drain().count());
                    }
                }
                black_box(hub.drain().count());
            }),
            "ns/op",
        );
    }
}
