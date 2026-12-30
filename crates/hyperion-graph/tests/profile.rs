//! Per-node timing (`Executor::set_profiling`, `NodeTimings`) and the floating-point mode of
//! every thread that runs graph steps (FTZ/DAZ on the callback thread and on pool helpers).
//!
//! The default tests assert counts and lower bounds only (no wall-clock maximum, `timing.md`).
//! `perf_denormal_flush` (ignored) times a denormal-producing node on the callback thread and on
//! helpers against the same node fed normal numbers, and against the unflushed kernel:
//!
//! ```text
//! cargo test -p hyperion-graph --release --test profile --no-run
//! target\release\deps\profile-<hash>.exe --ignored --nocapture --test-threads=1 perf_
//! ```

#![allow(
    missing_docs,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss
)]

mod common;

hyperion_testkit::install_rt_guard!();

use core::cell::Cell;
use core::hint::black_box;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use common::*;
use hyperion_core::{
    BusLayout, PrepareInfo, ProcessContext, ProcessStatus, Processor, ProcessorError,
};
use hyperion_graph::{
    AudioConnection, CompileOptions, Executor, GraphConfig, GraphModel, NodeId, NodeSpec,
    NodeStore, ParallelConfig, compile, graph,
};
use hyperion_rt::clock::HostTime;
use hyperion_rt::collector::Collector;
use hyperion_rt::denormal::DenormalGuard;
use hyperion_rt::pool::{RtWorkerPool, RtWorkerPoolConfig};
use hyperion_testkit::rt::{assert_rt_safe, assert_rt_safe_on_pool};
use hyperion_testkit::timing::{self, Baseline, CONDITIONS_WINDOW, Conditions, assert_eventually};

const BLOCK: usize = 64;

thread_local! {
    /// Set on the thread that calls `Executor::process` (pool helpers keep `false`).
    static CALLBACK: Cell<bool> = const { Cell::new(false) };
}

fn rt_pool(workers: usize) -> Arc<RtWorkerPool> {
    Arc::new(
        RtWorkerPool::new(RtWorkerPoolConfig {
            workers,
            name: "graph-profile".to_owned(),
            spin: Duration::from_micros(20),
            ..RtWorkerPoolConfig::default()
        })
        .unwrap(),
    )
}

/// Busy-waits `micros` per block (a known lower bound for its timing slot).
struct Spin(u64);

impl Processor for Spin {
    fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }
    fn process(&mut self, _: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let start = HostTime::now();
        while start.elapsed() < Duration::from_micros(self.0) {
            core::hint::spin_loop();
        }
        ProcessStatus::Continue
    }
}

/// Where and how a [`Denorm`] node ran.
#[derive(Default)]
struct DenormStats {
    callback_runs: AtomicU64,
    helper_runs: AtomicU64,
    callback_ns: AtomicU64,
    helper_ns: AtomicU64,
    /// Runs where FTZ/DAZ was off or a denormal survived the arithmetic probe.
    unflushed: AtomicU64,
    /// When set, a node on a helper waits (bounded) until the callback thread has run one, so
    /// the callback is guaranteed a node: the helpers hold at most one node each and the rest
    /// stay in the ready queue for the callback.
    hold_helpers: AtomicBool,
}

/// Upper bound of a held helper's wait (a stuck callback fails the test, it does not hang it).
const HOLD_LIMIT: Duration = Duration::from_secs(1);

impl DenormStats {
    /// `[callback_runs, callback_ns, helper_runs, helper_ns]`.
    fn snapshot(&self) -> [u64; 4] {
        [
            &self.callback_runs,
            &self.callback_ns,
            &self.helper_runs,
            &self.helper_ns,
        ]
        .map(|c| c.load(Ordering::Relaxed))
    }
}

/// `ops` multiply-adds per sample on `seed` (a denormal seed keeps every value denormal unless
/// the thread flushes). Returns the last value.
fn kernel(data: &mut [f32], seed: f32, ops: usize) -> f32 {
    let mut y = 0.0;
    for s in data.iter_mut() {
        y = seed;
        for _ in 0..ops {
            y = y * 0.999_9 + seed * 1e-3;
        }
        *s = y;
    }
    y
}

/// `true` when the current thread flushes denormal results (FTZ) and inputs (DAZ).
fn flushes() -> bool {
    if !DenormalGuard::is_supported() {
        return true;
    }
    let ftz = black_box(f32::MIN_POSITIVE) * black_box(0.5) == 0.0;
    let daz = black_box(f32::from_bits(1)) * black_box(1.0) == 0.0;
    DenormalGuard::is_active() && ftz && daz
}

/// Source that runs [`kernel`] on its main bus and records which thread ran it.
struct Denorm {
    seed: f32,
    ops: usize,
    stats: Arc<DenormStats>,
}

impl Processor for Denorm {
    fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let on_callback = CALLBACK.with(Cell::get);
        if !on_callback && self.stats.hold_helpers.load(Ordering::Relaxed) {
            let held = HostTime::now();
            while self.stats.callback_runs.load(Ordering::Acquire) == 0
                && held.elapsed() < HOLD_LIMIT
            {
                core::hint::spin_loop();
            }
        }
        let start = HostTime::now();
        if !flushes() {
            self.stats.unflushed.fetch_add(1, Ordering::Relaxed);
        }
        let frames = ctx.frames as usize;
        for ch in 0..ctx.main.num_channels() {
            kernel(
                &mut ctx.main.channel_mut(ch)[..frames],
                black_box(self.seed),
                self.ops,
            );
        }
        let ns = u64::try_from(HostTime::now().nanos_since(start)).unwrap_or(0);
        let s = &self.stats;
        if on_callback {
            s.callback_runs.fetch_add(1, Ordering::Release);
            s.callback_ns.fetch_add(ns, Ordering::Relaxed);
        } else {
            s.helper_runs.fetch_add(1, Ordering::Relaxed);
            s.helper_ns.fetch_add(ns, Ordering::Relaxed);
        }
        ProcessStatus::Continue
    }
}

/// `n` [`Denorm`] sources → sum → output. Every source shares `stats`.
fn denorm_graph(n: usize, seed: f32, ops: usize, stats: &Arc<DenormStats>) -> Executor {
    let mut model = GraphModel::new();
    let mut store = NodeStore::new();
    let sum = model.add_node(NodeSpec::new("sum", stereo_fx())).unwrap();
    store.insert(sum, Box::new(Gain(1.0)));
    let out = model.add_audio_output(0, 2).unwrap();
    model.connect(AudioConnection::main(sum, out)).unwrap();
    for _ in 0..n {
        let src = model
            .add_node(NodeSpec::new("denorm", BusLayout::stereo_instrument()))
            .unwrap();
        store.insert(
            src,
            Box::new(Denorm {
                seed,
                ops,
                stats: stats.clone(),
            }),
        );
        model.connect(AudioConnection::main(src, sum)).unwrap();
    }
    let plan = compile(&model, &CompileOptions::new(BLOCK as u32)).unwrap();
    Executor::new(plan, store)
}

/// cheap sources → spin node → out, plus a gain. Returns the spin node.
fn spin_graph(spin_us: u64) -> (Executor, NodeId) {
    let mut model = GraphModel::new();
    let mut store = NodeStore::new();
    let out = model.add_audio_output(0, 2).unwrap();
    let spin = model.add_node(NodeSpec::new("spin", stereo_fx())).unwrap();
    store.insert(spin, Box::new(Spin(spin_us)));
    model.connect(AudioConnection::main(spin, out)).unwrap();
    for i in 0..8 {
        let src = model
            .add_node(NodeSpec::new("sine", BusLayout::stereo_instrument()))
            .unwrap();
        store.insert(src, Box::new(Sine::new(0.001 * f64::from(i + 1))));
        let gain = model.add_node(NodeSpec::new("gain", stereo_fx())).unwrap();
        store.insert(gain, Box::new(Gain(0.5)));
        model.connect(AudioConnection::main(src, gain)).unwrap();
        model.connect(AudioConnection::main(gain, spin)).unwrap();
    }
    let plan = compile(&model, &CompileOptions::new(BLOCK as u32)).unwrap();
    (Executor::new(plan, store), spin)
}

/// Renders `blocks` blocks of `BLOCK` frames, each under the RT allocation check, marking the
/// calling thread as the callback thread.
fn play(exec: &mut Executor, blocks: usize) {
    play_on(exec, None, blocks);
}

/// [`play`] with the pool `exec` runs on: the wait for its helpers may park the callback thread.
fn play_on(exec: &mut Executor, pool: Option<&RtWorkerPool>, blocks: usize) {
    CALLBACK.with(|c| c.set(true));
    render_with(
        exec,
        &Stimulus::default(),
        &[2],
        0,
        blocks * BLOCK,
        &[BLOCK],
        |exec, io| assert_rt_safe_on_pool(pool, || exec.process(io)),
    );
    CALLBACK.with(|c| c.set(false));
}

#[test]
fn profiling_off_records_nothing() {
    let (mut exec, _) = spin_graph(1);
    assert!(!exec.profiling());
    play(&mut exec, 4);
    let timings = exec.timings();
    assert_eq!(timings.len(), exec.plan().stats().steps);
    assert!(timings.iter().all(|t| t.calls == 0 && t.total_ns == 0));
}

#[test]
fn serial_profile_times_every_step() {
    const SPIN_US: u64 = 200;
    let (mut exec, spin) = spin_graph(SPIN_US);
    exec.set_profiling(true);
    play(&mut exec, 10);
    let timings = exec.timings();
    let order: Vec<NodeId> = exec.plan().order().collect();
    assert_eq!(timings.iter().map(|t| t.node).collect::<Vec<_>>(), order);
    for t in timings.iter() {
        assert_eq!(t.calls, 10, "{:?}", t.node);
        assert!(t.total_ns >= t.max_ns && t.max_ns >= t.last_ns);
    }
    // The busy-wait is a lower bound of the spin node's slot.
    let s = timings.get(spin).unwrap();
    assert!(s.max_ns >= SPIN_US * 1_000, "{s:?}");
    assert!(s.total_ns >= 10 * SPIN_US * 1_000, "{s:?}");
    assert!(s.mean_ns() >= SPIN_US * 1_000);

    // Off again: the slots stop counting; reset zeroes them.
    exec.set_profiling(false);
    play(&mut exec, 3);
    assert_eq!(exec.timings().get(spin).unwrap().calls, 10);
    exec.timings().reset();
    assert!(exec.timings().iter().all(|t| t.calls == 0));
}

#[test]
fn parallel_profile_times_every_step_once_per_block() {
    let (mut exec, spin) = spin_graph(50);
    let pool = rt_pool(3);
    exec.set_pool(Some(pool.clone()), ParallelConfig::new(48_000.0).offline());
    exec.set_profiling(true);
    play_on(&mut exec, Some(&pool), 20);
    assert_eq!(exec.counters().parallel_blocks, 20);
    for t in exec.timings().iter() {
        assert_eq!(t.calls, 20, "{:?}", t.node);
    }
    assert!(exec.timings().get(spin).unwrap().max_ns >= 50_000);
}

#[test]
fn plan_swap_starts_new_slots() {
    let (mut exec, _) = spin_graph(1);
    exec.set_profiling(true);
    play(&mut exec, 2);
    let old = exec.timings();
    let plan = compile_like(&exec);
    drop(exec.swap_plan(Box::new(plan)));
    play(&mut exec, 3);
    assert!(!old.same_plan(&exec.timings()));
    assert!(old.iter().all(|t| t.calls == 2));
    assert!(exec.timings().iter().all(|t| t.calls == 3));
}

/// A fresh plan for the same topology as `exec`'s (rebuilt from the spin graph).
fn compile_like(exec: &Executor) -> hyperion_graph::GraphPlan {
    let steps = exec.plan().stats().steps;
    let (other, _) = spin_graph(1);
    let (plan, _) = other.into_parts();
    assert_eq!(plan.stats().steps, steps);
    *plan
}

#[test]
fn live_controller_reads_the_runtime_timings() {
    let collector = Collector::new();
    let (mut ctl, mut rt) = graph(
        GraphConfig::new(48_000.0, BLOCK as u32),
        &collector.handle(),
    )
    .unwrap();
    let sine = ctl
        .add_processor(
            NodeSpec::new("sine", BusLayout::stereo_instrument()),
            Box::new(Sine::new(0.01)),
        )
        .unwrap();
    let out = ctl.add_audio_output(0, 2).unwrap();
    ctl.connect(AudioConnection::main(sine, out)).unwrap();
    ctl.commit().unwrap();
    let timings = ctl.timings();
    assert_eq!(timings.get(sine).unwrap().calls, 0);
    rt.set_profiling(true);
    render_with(
        &mut rt,
        &Stimulus::default(),
        &[2],
        0,
        5 * BLOCK,
        &[BLOCK],
        |rt, io| assert_rt_safe(|| rt.process(io)),
    );
    assert!(rt.executor().timings().same_plan(&timings));
    assert_eq!(timings.get(sine).unwrap().calls, 5);
    assert_eq!(timings.get(out).unwrap().calls, 5);

    // Measured means become cost hints; within the tolerance nothing changes again.
    assert!(!ctl.has_pending());
    assert_eq!(ctl.apply_measured_costs(0.25), 2);
    let hint = ctl.model().cost(sine).unwrap();
    assert_eq!(u64::from(hint), timings.get(sine).unwrap().mean_ns().max(1));
    assert!(ctl.has_pending());
    assert_eq!(ctl.apply_measured_costs(0.25), 0);
    assert!(ctl.commit().unwrap());
    assert!(ctl.timings().get(sine).is_some());
}

#[test]
fn every_participant_flushes_denormals() {
    // Twelve independent denormal sources: the pool helpers take some of them. Helpers hold
    // their node until the callback thread has run one, so under any load the callback runs at
    // least one denormal node too (three helpers hold at most three of the twelve).
    let stats = Arc::new(DenormStats::default());
    stats.hold_helpers.store(true, Ordering::Relaxed);
    let mut exec = denorm_graph(12, f32::from_bits(0x0001_0000), 8, &stats);
    let mut config = ParallelConfig::new(48_000.0).offline();
    config.helper_spin = Duration::from_millis(5);
    let pool = rt_pool(3);
    exec.set_pool(Some(pool.clone()), config);
    // The test thread itself does not flush: the executor must set the mode.
    assert!(!DenormalGuard::is_active());
    assert_eventually("a pool helper ran a denormal node", || {
        play_on(&mut exec, Some(&pool), 8);
        stats.helper_runs.load(Ordering::Relaxed) > 0
    });
    assert!(stats.callback_runs.load(Ordering::Relaxed) > 0);
    assert_eq!(stats.unflushed.load(Ordering::Relaxed), 0);
    assert!(!DenormalGuard::is_active(), "the caller's mode is restored");
}

#[test]
#[ignore = "perf: denormal node time on the callback thread and helpers vs normal input"]
fn perf_denormal_flush() {
    const NODES: usize = 12;
    const OPS: usize = 16;
    const BLOCKS: usize = 3000;
    let before = Conditions::sample(CONDITIONS_WINDOW);
    let mut baseline = Baseline::open("hyperion-graph-perf").unwrap();
    eprintln!(
        "denormal flush: {NODES} sources, {OPS} multiply-adds per sample, {BLOCK} frames, \
         {BLOCKS} blocks"
    );
    eprintln!("  conditions before: {before}");
    eprintln!(
        "  {:<9} {:>7} {:>13} {:>13} {:>11} {:>11} {:>10}",
        "input", "helpers", "callback ns", "helper ns", "node p99 ns", "node max ns", "unflushed"
    );
    for (label, seed) in [
        ("normal", 1e-3f32),
        ("denormal", f32::from_bits(0x0001_0000)),
    ] {
        for helpers in [0usize, 2] {
            let stats = Arc::new(DenormStats::default());
            let mut exec = denorm_graph(NODES, seed, OPS, &stats);
            let pool = (helpers > 0).then(|| rt_pool(helpers));
            if let Some(pool) = &pool {
                let mut config = ParallelConfig::new(48_000.0).offline();
                config.max_helpers = Some(helpers);
                exec.set_pool(Some(pool.clone()), config);
            }
            play_on(&mut exec, pool.as_deref(), 100); // warm-up
            let warm = stats.snapshot();
            exec.set_profiling(true);
            let timings = exec.timings();
            // Per-block time of every denormal node (from the profile slots).
            let nodes: Vec<NodeId> = exec.plan().processor_nodes().collect();
            let mut samples: Vec<Duration> = Vec::with_capacity(BLOCKS * nodes.len());
            for _ in 0..BLOCKS {
                play_on(&mut exec, pool.as_deref(), 1);
                for t in timings.iter() {
                    if nodes.contains(&t.node) {
                        samples.push(Duration::from_nanos(t.last_ns));
                    }
                }
            }
            let run = stats.snapshot();
            let mean = |runs: u64, ns: u64| {
                if runs == 0 {
                    0.0
                } else {
                    ns as f64 / runs as f64
                }
            };
            let p99 = timing::percentile(&samples, 99.0).unwrap();
            let max = samples.iter().copied().max().unwrap();
            eprintln!(
                "  {label:<9} {helpers:>7} {:>13.0} {:>13.0} {:>11} {:>11} {:>10}",
                mean(run[0] - warm[0], run[1] - warm[1]),
                mean(run[2] - warm[2], run[3] - warm[3]),
                p99.as_nanos(),
                max.as_nanos(),
                stats.unflushed.load(Ordering::Relaxed),
            );
            baseline.record(
                &format!("denormal_{label}_h{helpers}_node_p99_ns"),
                p99.as_nanos() as f64,
                "ns",
            );
        }
    }
    // Control: the same kernel on this (unflushed) thread, to show the penalty the guard avoids.
    assert!(!DenormalGuard::is_active());
    let mut buf = vec![0.0f32; BLOCK];
    for (label, seed) in [
        ("normal", 1e-3f32),
        ("denormal", f32::from_bits(0x0001_0000)),
    ] {
        let times = timing::measure(2000, || {
            for _ in 0..2 {
                kernel(&mut buf, black_box(seed), OPS);
            }
        });
        let p50 = timing::percentile(&times, 50.0).unwrap();
        eprintln!("  unflushed kernel (one node's work), {label}: p50 {p50:.1?}");
        baseline.record(
            &format!("denormal_unflushed_{label}_p50_ns"),
            p50.as_nanos() as f64,
            "ns",
        );
    }
    let after = Conditions::sample(CONDITIONS_WINDOW);
    eprintln!("  conditions after: {after}");
    baseline.save().unwrap();
}
