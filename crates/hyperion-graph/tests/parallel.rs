//! Parallel execution is bit-identical to serial execution for any thread count, interleaving,
//! deadline cut-over and (offline) block-size pattern.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::cast_possible_truncation
)]

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use common::*;
use hyperion_core::{
    BusLayout, EventBody, PrepareInfo, ProcessContext, ProcessStatus, Processor, ProcessorError,
};
use hyperion_graph::{
    AUTO_MAX_HELPERS, AudioConnection, BlockTelemetry, ChannelMap, CompileOptions, Executor,
    GraphModel, NodeSpec, NodeStore, ParallelConfig, PoolCtx, WorkerPool, compile,
};
use hyperion_rt::pool::{RtWorkerPool, RtWorkerPoolConfig};
use hyperion_testkit::timing::{WAIT_DEADLINE, assert_eventually};
use proptest::prelude::*;

/// What a random node is.
#[derive(Debug, Clone)]
enum Kind {
    Gain(f32),
    Latent(u32),
    Sidechain,
    Sleepy,
    NoteToImpulse,
    EventThru(u32),
}

#[derive(Debug, Clone)]
struct Edge {
    from: usize,
    to: usize,
    sidechain: bool,
    gain: f32,
    mono: bool,
    events: bool,
}

/// A random acyclic graph: edges only go from lower to higher node index.
#[derive(Debug, Clone)]
struct Recipe {
    nodes: Vec<Kind>,
    edges: Vec<Edge>,
}

fn kind() -> impl Strategy<Value = Kind> {
    prop_oneof![
        (-2.0f32..2.0).prop_map(Kind::Gain),
        (0u32..300).prop_map(Kind::Latent),
        Just(Kind::Sidechain),
        Just(Kind::Sleepy),
        Just(Kind::NoteToImpulse),
        (0u32..64).prop_map(Kind::EventThru),
    ]
}

fn recipe() -> impl Strategy<Value = Recipe> {
    prop::collection::vec(kind(), 2..28).prop_flat_map(|nodes| {
        let n = nodes.len();
        let edge = (
            0..n,
            0..n,
            any::<bool>(),
            -1.5f32..1.5,
            any::<bool>(),
            0u8..8,
        )
            .prop_map(|(a, b, sidechain, gain, mono, e)| Edge {
                from: a.min(b),
                to: a.max(b),
                sidechain,
                gain,
                mono,
                events: e == 0,
            });
        (Just(nodes), prop::collection::vec(edge, 0..(3 * n)))
            .prop_map(|(nodes, edges)| Recipe { nodes, edges })
    })
}

fn processor(kind: &Kind) -> (BusLayout, Box<dyn Processor>) {
    match kind {
        Kind::Gain(g) => (stereo_fx(), Box::new(Gain(*g))),
        Kind::Latent(l) => (stereo_fx(), Box::new(Latent::new(*l, 2))),
        Kind::Sidechain => (
            BusLayout::stereo_effect_with_sidechain(),
            Box::new(SidechainSum),
        ),
        Kind::Sleepy => (
            stereo_fx(),
            Box::new(Sleepy {
                calls: Arc::new(AtomicUsize::new(0)),
            }),
        ),
        Kind::NoteToImpulse => (stereo_fx(), Box::new(NoteToImpulse)),
        Kind::EventThru(l) => (stereo_fx(), Box::new(EventThru(*l))),
    }
}

/// Builds a fresh executor (new processor state) for `recipe`: unconnected inputs read the
/// graph input, unconnected outputs feed the graph output.
fn build(recipe: &Recipe) -> Executor {
    let mut model = GraphModel::new();
    let mut store = NodeStore::new();
    let input = model.add_audio_input(0, 2).unwrap();
    let ev_in = model.add_event_input(0).unwrap();
    let output = model.add_audio_output(0, 2).unwrap();
    let ev_out = model.add_event_output(0).unwrap();
    let mut ids = Vec::new();
    for k in &recipe.nodes {
        let (layout, p) = processor(k);
        let id = model
            .add_node(NodeSpec::new("n", layout).with_latency(p.latency_frames()))
            .unwrap();
        store.insert(id, p);
        ids.push(id);
    }
    let mut has_in = vec![false; ids.len()];
    let mut has_out = vec![false; ids.len()];
    for e in &recipe.edges {
        if e.from == e.to {
            continue;
        }
        let (a, b) = (ids[e.from], ids[e.to]);
        let ok = if e.events {
            model.connect_events(a, b).is_ok()
        } else {
            let sc = e.sidechain && matches!(recipe.nodes[e.to], Kind::Sidechain);
            let mut c = AudioConnection::main(a, b)
                .to_bus(u16::from(sc))
                .gain(e.gain);
            if e.mono {
                c = c.channels(ChannelMap::Range {
                    src: 0,
                    dst: 1,
                    count: 1,
                });
            }
            model.connect(c).is_ok()
        };
        if ok {
            has_in[e.to] = true;
            has_out[e.from] = true;
        }
    }
    for (i, &id) in ids.iter().enumerate() {
        if !has_in[i] {
            model.connect(AudioConnection::main(input, id)).unwrap();
            model.connect_events(ev_in, id).unwrap();
        }
        if !has_out[i] {
            model.connect(AudioConnection::main(id, output)).unwrap();
            model.connect_events(id, ev_out).unwrap();
        }
    }
    let plan = compile(&model, &CompileOptions::new(128)).unwrap();
    Executor::new(plan, store)
}

fn stimulus(frames: usize) -> Stimulus {
    let mut audio = vec![vec![0.0f32; frames]; 2];
    for (ch, c) in audio.iter_mut().enumerate() {
        for (i, s) in c.iter_mut().enumerate() {
            // Bursts with silent gaps (exercises sleeping nodes and silence flags).
            if (i / 700) % 3 != 2 {
                *s = ((i * (ch + 3)) as f32 * 0.013).sin() * 0.5;
            }
        }
    }
    let notes = (0..frames as u64)
        .step_by(331)
        .map(|f| {
            (
                f,
                EventBody::NoteOn {
                    channel: 0,
                    key: 60,
                    velocity: 1.0,
                    note_id: -1,
                    tuning: 0.0,
                },
            )
        })
        .collect();
    Stimulus {
        audio: vec![audio],
        events: vec![notes],
    }
}

fn rt_pool(workers: usize) -> Arc<dyn WorkerPool> {
    Arc::new(
        RtWorkerPool::new(RtWorkerPoolConfig {
            workers,
            name: "graph-test".to_owned(),
            spin: Duration::from_micros(20),
            ..RtWorkerPoolConfig::default()
        })
        .unwrap(),
    )
}

/// Pools with 1..=4 workers, shared by the proptest cases (created once).
fn shared_pool(workers: usize) -> Arc<dyn WorkerPool> {
    static POOLS: OnceLock<Vec<Arc<dyn WorkerPool>>> = OnceLock::new();
    POOLS.get_or_init(|| (1..=4).map(rt_pool).collect())[workers - 1].clone()
}

fn with_pool(exec: &mut Executor, pool: Arc<dyn WorkerPool>, config: ParallelConfig) {
    exec.set_pool(Some(pool), config);
}

const FRAMES: usize = 3000;
const BLOCKS: [usize; 5] = [64, 128, 7, 100, 1];

proptest! {
    #![proptest_config(ProptestConfig { cases: 40, ..ProptestConfig::default() })]

    #[test]
    fn parallel_output_is_bit_identical_to_serial(
        recipe in recipe(),
        offline_blocks in prop::collection::vec(1usize..=128, 1..12),
    ) {
        let stim = stimulus(FRAMES);
        let mut serial = build(&recipe);
        let expected = render(&mut serial, &stim, &[2], 1, FRAMES, &BLOCKS);
        let width = serial.plan().stats().width;

        for workers in 1..=4 {
            let mut config = ParallelConfig::new(48_000.0);
            config.min_steps = 0;
            config.helper_spin = Duration::from_micros(if workers % 2 == 0 { 0 } else { 30 });
            let mut par = build(&recipe);
            with_pool(&mut par, shared_pool(workers), config);
            let got = render(&mut par, &stim, &[2], 1, FRAMES, &BLOCKS);
            prop_assert_eq!(got.bits(), expected.bits(), "workers {}", workers);
            prop_assert_eq!(&got.events, &expected.events);
            if width > 1 {
                prop_assert!(par.counters().parallel_blocks > 0);
            }
        }

        // Deadline cut-over on every block: the callback thread finishes inline.
        let mut config = ParallelConfig::new(48_000.0);
        config.min_steps = 0;
        config.inline_after = Some(0.0);
        let mut cut = build(&recipe);
        with_pool(&mut cut, shared_pool(3), config);
        let got = render(&mut cut, &stim, &[2], 1, FRAMES, &BLOCKS);
        prop_assert_eq!(got.bits(), expected.bits());

        // Offline: same plan, random block sizes, no deadline. Bit-identical to a serial render
        // with the same blocks; equal in value to the fixed-block render (silence detection
        // follows block boundaries, so a zero may come out as -0.0 in one and +0.0 in the other).
        let mut config = ParallelConfig::new(48_000.0).offline();
        config.min_steps = 0;
        let mut off = build(&recipe);
        with_pool(&mut off, shared_pool(4), config);
        let got = render(&mut off, &stim, &[2], 1, FRAMES, &offline_blocks);
        let mut serial_same = build(&recipe);
        let same = render(&mut serial_same, &stim, &[2], 1, FRAMES, &offline_blocks);
        prop_assert_eq!(got.bits(), same.bits());
        prop_assert_eq!(&got.events, &same.events);
        prop_assert_eq!(&got.audio, &expected.audio);
        prop_assert_eq!(&got.events, &expected.events);
    }
}

/// Helpers join only if a pool thread gets CPU time while the block runs; on a saturated
/// machine that can take many blocks. Keeps rendering until one joined (testkit deadline).
fn assert_helper_joins(exec: &mut Executor, stim: &Stimulus) {
    assert_eventually("a pool helper joined a parallel block", || {
        if exec.counters().helper_joins == 0 {
            render(exec, stim, &[2], 1, 640, &[64]);
        }
        exec.counters().helper_joins > 0
    });
}

#[test]
fn wide_graph_uses_helpers_and_cuts_over_on_deadline() {
    let recipe = Recipe {
        nodes: (0..32).map(|i| Kind::Latent(i * 3)).collect(),
        edges: Vec::new(),
    };
    let stim = stimulus(FRAMES);
    let mut serial = build(&recipe);
    let expected = render(&mut serial, &stim, &[2], 1, FRAMES, &[64]);
    assert_eq!(serial.plan().stats().width, 32);

    let mut config = ParallelConfig::new(48_000.0).offline();
    config.helper_spin = Duration::from_millis(5);
    let pool = rt_pool(3);
    let mut par = build(&recipe);
    with_pool(&mut par, pool.clone(), config);
    let got = render(&mut par, &stim, &[2], 1, FRAMES, &[64]);
    assert_eq!(got.bits(), expected.bits());
    let c = par.counters();
    assert_eq!(c.parallel_blocks, c.blocks);
    assert_eq!(c.inline_cutovers, 0);
    assert_helper_joins(&mut par, &stim);

    let mut config = ParallelConfig::new(48_000.0);
    config.inline_after = Some(0.0);
    let mut cut = build(&recipe);
    with_pool(&mut cut, pool, config);
    let got = render(&mut cut, &stim, &[2], 1, FRAMES, &[64]);
    assert_eq!(got.bits(), expected.bits());
    assert_eq!(cut.counters().inline_cutovers, cut.counters().blocks);
}

#[test]
fn block_telemetry_accounts_for_every_step() {
    let recipe = Recipe {
        nodes: (0..32).map(|i| Kind::Latent(i * 3)).collect(),
        edges: Vec::new(),
    };
    let stim = stimulus(FRAMES);
    // Serial blocks report nothing.
    let mut serial = build(&recipe);
    render(&mut serial, &stim, &[2], 1, 640, &[64]);
    let c = serial.counters();
    assert_eq!(
        (c.callback_idle_ns, c.helper_idle_ns, c.helper_steps),
        (0, 0, 0)
    );
    assert_eq!(c.last_block, BlockTelemetry::default());

    let mut config = ParallelConfig::new(48_000.0).offline();
    config.helper_spin = Duration::from_millis(5);
    let mut par = build(&recipe);
    with_pool(&mut par, rt_pool(3), config);
    let steps = par.plan().stats().steps as u64;
    assert_eventually("a helper ran a step", || {
        render(&mut par, &stim, &[2], 1, 64, &[64]);
        par.counters().last_block.helper_steps > 0
    });
    let c = par.counters();
    let t = c.last_block;
    assert!(t.helper_steps <= steps);
    assert!((1..=3).contains(&t.helpers_working));
    // The latest first step is at least the mean first step.
    assert!(t.helper_first_step_max_ns * t.helpers_working >= t.helper_first_step_ns);
    assert!(c.helper_steps >= t.helper_steps);
    assert!(c.helper_steps <= c.parallel_blocks * steps);
    assert!(c.helper_idle_ns >= t.helper_idle_ns);
    assert!(c.callback_idle_ns >= t.callback_idle_ns);
}

#[test]
fn helpers_hand_their_chain_to_the_idle_callback() {
    // Four independent 12-node chains: the callback finishes its chain while helpers are still
    // inside theirs, waits, and takes their continuations.
    let mut edges = Vec::new();
    for c in 0..4 {
        edges.extend(chain_edges(c * 12, c * 12 + 11));
    }
    let recipe = Recipe {
        nodes: (0..48).map(|i| Kind::Latent(i % 7)).collect(),
        edges,
    };
    let stim = stimulus(FRAMES);
    let mut serial = build(&recipe);
    let expected = render(&mut serial, &stim, &[2], 1, FRAMES, &[64]);

    let mut config = ParallelConfig::new(48_000.0).offline();
    config.helper_spin = Duration::from_millis(5);
    config.max_helpers = Some(3);
    let pool = rt_pool(3);
    let mut par = build(&recipe);
    with_pool(&mut par, pool.clone(), config);
    let got = render(&mut par, &stim, &[2], 1, FRAMES, &[64]);
    assert_eq!(got.bits(), expected.bits());
    assert_eventually("a helper handed a step to the callback", || {
        render(&mut par, &stim, &[2], 1, 640, &[64]);
        par.counters().handoffs > 0
    });
    let c = par.counters();
    let steps = par.plan().stats().steps as u64;
    // A handed step is a step the callback ran, so it never exceeds the steps of the blocks.
    assert!(c.handoffs + c.helper_steps <= c.parallel_blocks * steps);
    assert!(c.last_block.handoffs <= c.handoffs);

    // Switched off: helpers keep their chains.
    config.handoff = false;
    let mut off = build(&recipe);
    with_pool(&mut off, pool, config);
    let got = render(&mut off, &stim, &[2], 1, FRAMES, &[64]);
    assert_eq!(got.bits(), expected.bits());
    assert_eq!(off.counters().handoffs, 0);
}

thread_local! {
    /// A small per-thread id (0 = not yet assigned).
    static THREAD_ID: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

/// The calling thread's small id, assigned on first use.
fn thread_id() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    THREAD_ID.with(|id| {
        if id.get() == 0 {
            id.set(NEXT.fetch_add(1, Ordering::Relaxed));
        }
        id.get()
    })
}

/// A stateful node (a `Latent` delay line) that counts how often it ran on a different thread
/// than in its previous block.
struct Migrating {
    inner: Latent,
    last: usize,
    moves: Arc<AtomicUsize>,
}

impl Processor for Migrating {
    fn prepare(&mut self, info: &PrepareInfo) -> Result<(), ProcessorError> {
        self.inner.prepare(info)
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let id = thread_id();
        if self.last != 0 && self.last != id {
            self.moves.fetch_add(1, Ordering::Relaxed);
        }
        self.last = id;
        self.inner.process(ctx)
    }
    fn latency_frames(&self) -> u32 {
        self.inner.latency_frames()
    }
}

/// Eight independent stateful roots (different latencies) into the output.
fn migrating_roots(moves: Option<&Arc<AtomicUsize>>) -> Executor {
    let mut model = GraphModel::new();
    let mut store = NodeStore::new();
    let input = model.add_audio_input(0, 2).unwrap();
    let output = model.add_audio_output(0, 2).unwrap();
    for i in 0..8u32 {
        let latency = 3 + i * 5;
        let id = model
            .add_node(NodeSpec::new("root", stereo_fx()).with_latency(latency))
            .unwrap();
        let inner = Latent::new(latency, 2);
        let p: Box<dyn Processor> = match moves {
            Some(m) => Box::new(Migrating {
                inner,
                last: 0,
                moves: m.clone(),
            }),
            None => Box::new(inner),
        };
        store.insert(id, p);
        model.connect(AudioConnection::main(input, id)).unwrap();
        model.connect(AudioConnection::main(id, output)).unwrap();
    }
    let plan = compile(&model, &CompileOptions::new(128)).unwrap();
    Executor::new(plan, store)
}

#[test]
fn stateful_nodes_may_change_thread_between_blocks_without_changing_the_result() {
    // Legacy pinned each parallel root to one worker lane (cache locality
    // only; no processing relied on thread identity). Here a node may run on any participant;
    // its state lives in the node, so the output stays bit-identical while nodes migrate.
    let stim = stimulus(640);
    let mut serial = migrating_roots(None);
    let mut config = ParallelConfig::new(48_000.0).offline();
    config.min_steps = 0;
    config.helper_spin = Duration::from_millis(5);
    let moves = Arc::new(AtomicUsize::new(0));
    let mut par = migrating_roots(Some(&moves));
    with_pool(&mut par, rt_pool(3), config);
    // Serial and parallel advance in lockstep (same history, same state); every pass must match
    // bit for bit. Keep going until some node ran on another thread than in its previous block.
    assert_eventually("a stateful node changed thread between blocks", || {
        let expected = render(&mut serial, &stim, &[2], 0, 640, &[64]);
        let got = render(&mut par, &stim, &[2], 0, 640, &[64]);
        assert_eq!(got.bits(), expected.bits());
        moves.load(Ordering::Relaxed) > 0
    });
    // And a few more passes with migrations in the history.
    for _ in 0..4 {
        let expected = render(&mut serial, &stim, &[2], 0, 640, &[64]);
        let got = render(&mut par, &stim, &[2], 0, 640, &[64]);
        assert_eq!(got.bits(), expected.bits());
    }
    assert!(par.counters().helper_steps > 0);
}

#[test]
fn narrow_or_small_plans_stay_serial() {
    // A chain has width 1: no helpers are woken.
    let recipe = Recipe {
        nodes: vec![Kind::Gain(0.5); 12],
        edges: (0..11)
            .map(|i| Edge {
                from: i,
                to: i + 1,
                sidechain: false,
                gain: 1.0,
                mono: false,
                events: false,
            })
            .collect(),
    };
    let mut exec = build(&recipe);
    with_pool(&mut exec, rt_pool(2), ParallelConfig::new(48_000.0));
    render(&mut exec, &stimulus(512), &[2], 1, 512, &[64]);
    assert_eq!(exec.counters().parallel_blocks, 0);
}

#[test]
fn rt_pool_adapter_runs_the_caller_once_and_each_helper_at_most_once() {
    let pool = rt_pool(3);
    assert_eq!(pool.num_workers(), 3);
    let hits: Vec<AtomicUsize> = (0..4).map(|_| AtomicUsize::new(0)).collect();
    let mut joined = 0;
    let deadline = std::time::Instant::now() + WAIT_DEADLINE;
    let mut round = 0;
    while round < 2000 || (joined == 0 && std::time::Instant::now() < deadline) {
        round += 1;
        let before: Vec<usize> = hits.iter().map(|h| h.load(Ordering::Relaxed)).collect();
        let run = pool.run(
            &|ctx: &PoolCtx<'_>| {
                hits[ctx.participant()].fetch_add(1, Ordering::Relaxed);
            },
            round % 5,
        );
        assert!(run.joined <= (round % 5).min(3));
        let after: Vec<usize> = hits.iter().map(|h| h.load(Ordering::Relaxed)).collect();
        assert_eq!(after[0], before[0] + 1, "the caller always runs the job");
        let helpers: usize = (1..4).map(|i| after[i] - before[i]).sum();
        assert_eq!(helpers, run.joined);
        assert!((1..4).all(|i| after[i] - before[i] <= 1));
        joined += run.joined;
    }
    assert!(joined > 0, "helpers joined at least sometimes");
}

#[test]
fn staged_wake_admits_helpers_as_the_ready_queue_grows() {
    // Two roots (the graph inputs) fan out to 32 independent nodes: the block starts with one
    // helper and admits the rest once the input step releases its successors.
    let recipe = Recipe {
        nodes: (0..32).map(|i| Kind::Latent(i * 3)).collect(),
        edges: Vec::new(),
    };
    let stim = stimulus(FRAMES);
    let mut serial = build(&recipe);
    let expected = render(&mut serial, &stim, &[2], 1, FRAMES, &[64]);

    let mut config = ParallelConfig::new(48_000.0).offline();
    config.helper_spin = Duration::from_millis(5);
    assert!(config.staged_wake);
    let pool = rt_pool(3);
    let mut staged = build(&recipe);
    with_pool(&mut staged, pool.clone(), config);
    let got = render(&mut staged, &stim, &[2], 1, FRAMES, &[64]);
    assert_eq!(got.bits(), expected.bits());
    let c = staged.counters();
    assert_eq!(c.parallel_blocks, c.blocks);
    assert!(c.staged_wakes > 0, "{c:?}");
    assert!(
        c.staged_wakes <= 2 * c.blocks,
        "at most width-limited helpers: {c:?}"
    );
    assert_helper_joins(&mut staged, &stim);

    config.staged_wake = false;
    let mut eager = build(&recipe);
    with_pool(&mut eager, pool, config);
    let got = render(&mut eager, &stim, &[2], 1, FRAMES, &[64]);
    assert_eq!(got.bits(), expected.bits());
    assert_eq!(eager.counters().staged_wakes, 0);
}

#[test]
fn rt_pool_adapter_admits_helpers_woken_from_inside_the_job() {
    let pool = rt_pool(2);
    let hits: Vec<AtomicUsize> = (0..3).map(|_| AtomicUsize::new(0)).collect();
    let mut joined = 0;
    let deadline = std::time::Instant::now() + WAIT_DEADLINE;
    let mut round = 0;
    while round < 200 || (joined == 0 && std::time::Instant::now() < deadline) {
        round += 1;
        let before: Vec<usize> = hits.iter().map(|h| h.load(Ordering::Relaxed)).collect();
        let run = pool.run(
            &|ctx: &PoolCtx<'_>| {
                hits[ctx.participant()].fetch_add(1, Ordering::Relaxed);
                if ctx.participant() == 0 {
                    ctx.wake_helpers(2);
                    // Give woken helpers a moment to join before the run closes.
                    let start = std::time::Instant::now();
                    while start.elapsed() < Duration::from_micros(500) {
                        std::hint::spin_loop();
                    }
                }
            },
            0,
        );
        assert!(run.joined <= 2);
        let after: Vec<usize> = hits.iter().map(|h| h.load(Ordering::Relaxed)).collect();
        assert_eq!(after[0], before[0] + 1);
        let helpers: usize = (1..3).map(|i| after[i] - before[i]).sum();
        assert_eq!(helpers, run.joined);
        joined += run.joined;
    }
    assert!(
        joined > 0,
        "helpers admitted mid-run joined at least sometimes"
    );
}

fn chain_edges(from: usize, to: usize) -> Vec<Edge> {
    (from..to)
        .map(|i| Edge {
            from: i,
            to: i + 1,
            sidechain: false,
            gain: 1.0,
            mono: false,
            events: false,
        })
        .collect()
}

#[test]
fn plan_parallelism_is_work_over_critical_path() {
    // 32 independent nodes: every one can run at once.
    let wide = Recipe {
        nodes: (0..32).map(|i| Kind::Latent(i * 3)).collect(),
        edges: Vec::new(),
    };
    let stats = build(&wide).plan().stats();
    assert_eq!((stats.width, stats.parallelism), (32, 32));

    // A chain: nothing to share.
    let chain = Recipe {
        nodes: vec![Kind::Gain(0.5); 12],
        edges: chain_edges(0, 11),
    };
    let stats = build(&chain).plan().stats();
    assert_eq!((stats.width, stats.parallelism), (1, 1));

    // 8 parallel nodes feeding a 40-node chain: wide for one level, but 48 steps over a
    // 41-step critical path average out to 2 participants.
    let mut edges: Vec<Edge> = (0..8)
        .map(|i| Edge {
            from: i,
            to: 8,
            sidechain: false,
            gain: 1.0,
            mono: false,
            events: false,
        })
        .collect();
    edges.extend(chain_edges(8, 47));
    let burst = Recipe {
        nodes: vec![Kind::Gain(0.5); 48],
        edges,
    };
    let stats = build(&burst).plan().stats();
    assert_eq!((stats.width, stats.parallelism), (8, 2));
}

#[test]
fn helper_limit_caps_joins_and_extra_workers_stay_parked() {
    let recipe = Recipe {
        nodes: (0..32).map(|i| Kind::Latent(i * 3)).collect(),
        edges: Vec::new(),
    };
    let stim = stimulus(FRAMES);
    let mut serial = build(&recipe);
    let expected = render(&mut serial, &stim, &[2], 1, FRAMES, &[64]);
    let pool = rt_pool(AUTO_MAX_HELPERS + 2);

    for (limit, cap) in [(None, AUTO_MAX_HELPERS), (Some(2), 2)] {
        let mut config = ParallelConfig::new(48_000.0).offline();
        config.helper_spin = Duration::from_millis(2);
        config.max_helpers = limit;
        assert_eq!(config.helper_limit(), cap);
        let mut exec = build(&recipe);
        with_pool(&mut exec, pool.clone(), config);
        let got = render(&mut exec, &stim, &[2], 1, FRAMES, &[64]);
        assert_eq!(got.bits(), expected.bits());
        let c = exec.counters();
        assert_eq!(c.parallel_blocks, c.blocks);
        // Admission is capped: never more joins than the limit allows per block.
        assert!(c.helper_joins <= cap as u64 * c.blocks, "{limit:?}: {c:?}");
        assert!(c.staged_wakes <= cap as u64 * c.blocks, "{limit:?}: {c:?}");
    }

    // Low average parallelism: the burst graph gets one helper at most.
    let mut edges: Vec<Edge> = (0..8)
        .map(|i| Edge {
            from: i,
            to: 8,
            sidechain: false,
            gain: 1.0,
            mono: false,
            events: false,
        })
        .collect();
    edges.extend(chain_edges(8, 47));
    let burst = Recipe {
        nodes: vec![Kind::Gain(0.5); 48],
        edges,
    };
    let mut config = ParallelConfig::new(48_000.0).offline();
    config.min_steps = 0;
    let mut exec = build(&burst);
    with_pool(&mut exec, rt_pool(4), config);
    render(&mut exec, &stim, &[2], 1, FRAMES, &[64]);
    let c = exec.counters();
    assert!(c.helper_joins <= c.blocks, "{c:?}");
}
