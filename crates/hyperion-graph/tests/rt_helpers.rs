//! RT safety of the parallel executor's helper threads (audit G1).
//!
//! `assert_rt_safe` only counts the calling thread; pool helpers run graph steps on their own
//! threads, inside an `RtScope` (`parallel::run_block`). This binary watches every thread with
//! `GlobalRtWatch` while helpers run steps, take part in callback handoffs and the deadline
//! cut-over. It holds a single test, because the watch also counts other tests of the same
//! binary running in parallel.

#![allow(
    missing_docs,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss
)]

mod common;

hyperion_testkit::install_rt_guard!();

use core::cell::Cell;
use core::hint::black_box;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use hyperion_core::{
    BusLayout, PrepareInfo, ProcessContext, ProcessStatus, Processor, ProcessorError,
};
use hyperion_graph::{
    AudioConnection, CompileOptions, Executor, GraphModel, NodeSpec, NodeStore, ParallelConfig,
    WorkerPool, compile,
};
use hyperion_rt::pool::{RtWorkerPool, RtWorkerPoolConfig};
use hyperion_testkit::rt::GlobalRtWatch;
use hyperion_testkit::timing::assert_eventually;

const BLOCK: usize = 64;

thread_local! {
    /// Set on the thread that calls `Executor::process` (pool helpers keep `false`).
    static CALLBACK: Cell<bool> = const { Cell::new(false) };
}

/// Allocates and frees a small buffer whenever it runs on a helper thread (proves the watch
/// sees helper threads).
struct AllocOnHelper;

impl Processor for AllocOnHelper {
    fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }
    fn process(&mut self, _: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        if !CALLBACK.with(Cell::get) {
            drop(black_box(vec![0u8; 16]));
        }
        ProcessStatus::Continue
    }
}

/// `chains` independent chains (sine → `len` latent effects) summed into the output, plus
/// `extra` (a processor per chain head) when given.
fn chains(chains: usize, len: usize, extra: Option<fn() -> Box<dyn Processor>>) -> Executor {
    let mut model = GraphModel::new();
    let mut store = NodeStore::new();
    let out = model.add_audio_output(0, 2).unwrap();
    for c in 0..chains {
        let src = model
            .add_node(NodeSpec::new("sine", BusLayout::stereo_instrument()))
            .unwrap();
        store.insert(src, Box::new(Sine::new(0.001 * (c + 1) as f64)));
        let mut prev = src;
        if let Some(make) = extra {
            let x = model.add_node(NodeSpec::new("extra", stereo_fx())).unwrap();
            store.insert(x, make());
            model.connect(AudioConnection::main(prev, x)).unwrap();
            prev = x;
        }
        for i in 0..len {
            let latency = ((c + i) % 5) as u32;
            let fx = model
                .add_node(NodeSpec::new("fx", stereo_fx()).with_latency(latency))
                .unwrap();
            store.insert(fx, Box::new(Latent::new(latency, 2)));
            model.connect(AudioConnection::main(prev, fx)).unwrap();
            prev = fx;
        }
        model.connect(AudioConnection::main(prev, out)).unwrap();
    }
    let plan = compile(&model, &CompileOptions::new(BLOCK as u32)).unwrap();
    Executor::new(plan, store)
}

fn rt_pool(workers: usize) -> Arc<dyn WorkerPool> {
    Arc::new(
        RtWorkerPool::new(RtWorkerPoolConfig {
            workers,
            name: "graph-rt-helpers".to_owned(),
            spin: Duration::from_micros(20),
            ..RtWorkerPoolConfig::default()
        })
        .unwrap(),
    )
}

/// Renders `blocks` blocks on the calling thread, marked as the callback thread.
fn play(exec: &mut Executor, blocks: usize) {
    CALLBACK.with(|c| c.set(true));
    render(
        exec,
        &Stimulus::default(),
        &[2],
        0,
        blocks * BLOCK,
        &[BLOCK],
    );
    CALLBACK.with(|c| c.set(false));
}

#[test]
fn helper_threads_stay_rt_safe() {
    let pool = rt_pool(3);
    let mut config = ParallelConfig::new(48_000.0).offline();
    config.helper_spin = Duration::from_millis(2);

    // 1. Helpers run steps and hand continuations to the callback: no violation anywhere.
    let mut exec = chains(6, 8, None);
    exec.set_pool(Some(pool.clone()), config);
    play(&mut exec, 4); // first blocks may admit helpers lazily
    let watch = GlobalRtWatch::start();
    assert_eventually("helpers ran steps and handed one to the callback", || {
        play(&mut exec, 50);
        let c = exec.counters();
        c.helper_steps > 0 && c.handoffs > 0
    });
    // The deadline cut-over path (helpers push their continuation and leave).
    let mut cut = config;
    cut.inline_after = Some(0.0);
    exec.set_pool(Some(pool.clone()), cut);
    play(&mut exec, 50);
    assert!(exec.counters().inline_cutovers > 0);
    watch.assert_clean();

    // 2. The watch is not vacuous: a processor allocating on helper threads is caught.
    let mut dirty = chains(6, 2, Some(|| Box::new(AllocOnHelper)));
    dirty.set_pool(Some(pool), config);
    let watch = GlobalRtWatch::start();
    assert_eventually("a helper ran the allocating node", || {
        play(&mut dirty, 20);
        !watch.since().is_clean()
    });
    assert!(watch.since().alloc.allocs > 0);
}
