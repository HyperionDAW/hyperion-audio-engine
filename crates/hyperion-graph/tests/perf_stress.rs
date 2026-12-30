//! Graph stress session (release criterion 3): 56 channels × 2–4 inserts, four send buses,
//! sidechained inserts and latent inserts (PDC lines) — 229 nodes.
//!
//! The default test only checks that the session runs RT-clean and that parallel output equals
//! serial output. The timing run is opt-in (no wall-clock assertion, `timing.md`):
//!
//! ```text
//! cargo test -p hyperion-graph --release --test perf_stress --no-run
//! target\release\deps\perf_stress-<hash>.exe --ignored --nocapture --test-threads=1 perf_
//! ```
//!
//! `HYP_GRAPH_STRESS_COST` (default 4) sets the cost of every synthetic insert in biquad passes
//! per channel.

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

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use hyperion_core::{
    AudioBuffer, AudioViewMut, BusLayout, EventBuffer, PrepareInfo, ProcessContext, ProcessStatus,
    Processor, ProcessorError, TransportInfo,
};
use hyperion_graph::{
    AudioConnection, CompileOptions, Executor, GraphIo, GraphModel, NodeId, NodeSpec, NodeStore,
    ParallelConfig, WorkerPool, compile,
};
use hyperion_rt::pool::{RtWorkerPool, RtWorkerPoolConfig};
use hyperion_testkit::rt::check_rt_safe;
use hyperion_testkit::timing::{self, Baseline, CONDITIONS_WINDOW, Conditions};

const SR: f64 = 48_000.0;
const CHANNELS: usize = 56;
const BUSES: usize = 4;

/// Synthetic insert: `passes` biquad sections per channel (state kept, so the work is real).
struct Work {
    passes: usize,
    state: Vec<[f32; 4]>,
}

impl Work {
    const B: [f32; 3] = [0.067_455_27, 0.134_910_55, 0.067_455_27];
    const A: [f32; 2] = [-1.142_980_5, 0.412_801_6];

    fn new(passes: usize) -> Self {
        Self {
            passes,
            state: vec![[0.0; 4]; passes * 2],
        }
    }
}

impl Processor for Work {
    fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let frames = ctx.frames as usize;
        for ch in 0..ctx.main.num_channels().min(2) {
            let data = &mut ctx.main.channel_mut(ch)[..frames];
            for pass in 0..self.passes {
                let [x1, x2, y1, y2] = &mut self.state[ch * self.passes + pass];
                for s in data.iter_mut() {
                    let x = *s;
                    let y = Self::B[0] * x + Self::B[1] * *x1 + Self::B[2] * *x2
                        - Self::A[0] * *y1
                        - Self::A[1] * *y2;
                    *x2 = *x1;
                    *x1 = x;
                    *y2 = *y1;
                    *y1 = y;
                    *s = y;
                }
            }
        }
        ProcessStatus::Continue
    }
}

fn cost() -> usize {
    std::env::var("HYP_GRAPH_STRESS_COST")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4)
}

/// The stress session. Channel `c`: sine source → 2–4 inserts (every 5th insert reports 64
/// frames of latency; the first insert of every 4th channel is a sidechain processor keyed by
/// the next channel's source) → master, plus a 0.2 send to bus `c % 4`. Buses (one insert
/// each) → master → output.
fn session(block: u32, passes: usize) -> (Executor, usize) {
    let mut model = GraphModel::new();
    let mut store = NodeStore::new();
    let master = model
        .add_node(NodeSpec::new("master", stereo_fx()))
        .unwrap();
    store.insert(master, Box::new(Work::new(passes)));
    let out = model.add_audio_output(0, 2).unwrap();
    model.connect(AudioConnection::main(master, out)).unwrap();
    let buses: Vec<NodeId> = (0..BUSES)
        .map(|_| {
            let bus = model.add_node(NodeSpec::new("bus", stereo_fx())).unwrap();
            store.insert(bus, Box::new(Work::new(passes)));
            model.connect(AudioConnection::main(bus, master)).unwrap();
            bus
        })
        .collect();
    let sources: Vec<NodeId> = (0..CHANNELS)
        .map(|c| {
            let src = model
                .add_node(NodeSpec::new("src", BusLayout::stereo_instrument()))
                .unwrap();
            store.insert(src, Box::new(Sine::new(0.001 + c as f64 * 1e-4)));
            src
        })
        .collect();
    let mut insert_no = 0usize;
    for c in 0..CHANNELS {
        let mut prev = sources[c];
        for i in 0..2 + c % 3 {
            insert_no += 1;
            let latency = if insert_no.is_multiple_of(5) { 64 } else { 0 };
            let sidechain = i == 0 && c % 4 == 0 && c + 1 < CHANNELS;
            let layout = if sidechain {
                BusLayout::stereo_effect_with_sidechain()
            } else {
                stereo_fx()
            };
            let fx = model
                .add_node(NodeSpec::new("fx", layout).with_latency(latency))
                .unwrap();
            if sidechain {
                store.insert(fx, Box::new(SidechainSum));
                model
                    .connect(
                        AudioConnection::main(sources[c + 1], fx)
                            .to_bus(1)
                            .gain(0.1),
                    )
                    .unwrap();
            } else {
                store.insert(fx, Box::new(Work::new(passes)));
            }
            model.connect(AudioConnection::main(prev, fx)).unwrap();
            prev = fx;
        }
        model
            .connect(AudioConnection::main(prev, master).gain(0.05))
            .unwrap();
        model
            .connect(AudioConnection::main(prev, buses[c % BUSES]).gain(0.2))
            .unwrap();
    }
    let nodes = model.nodes().count();
    let plan = compile(&model, &CompileOptions::new(block)).unwrap();
    (Executor::new(plan, store), nodes)
}

fn pool(workers: usize) -> Arc<dyn WorkerPool> {
    Arc::new(
        RtWorkerPool::new(RtWorkerPoolConfig {
            workers,
            name: "graph-stress".to_owned(),
            ..RtWorkerPoolConfig::default()
        })
        .unwrap(),
    )
}

/// Runs `blocks` blocks; returns per-block times and the left output channel.
fn run(exec: &mut Executor, frames: usize, blocks: usize) -> (Vec<Duration>, Vec<f32>) {
    let mut out = AudioBuffer::new(2, frames);
    out.set_frames(frames);
    let mut ev_out: Vec<EventBuffer> = Vec::new();
    let transport = TransportInfo::default();
    let mut times = Vec::with_capacity(blocks);
    let mut left = Vec::with_capacity(blocks * frames);
    let (_, violations) = check_rt_safe(|| {
        for _ in 0..blocks {
            let mut views: [AudioViewMut<'_>; 1] = [out.view_mut()];
            let mut io = GraphIo {
                frames: frames as u32,
                audio_in: &[],
                audio_out: &mut views,
                events_in: &[],
                events_out: &mut ev_out,
                transport: &transport,
            };
            let t = Instant::now();
            exec.process(&mut io);
            times.push(t.elapsed());
            left.extend_from_slice(&out.channel(0)[..frames]);
        }
    });
    assert!(violations.is_clean(), "RT violations: {violations:?}");
    (times, left)
}

#[test]
fn stress_session_is_rt_clean_and_parallel_matches_serial() {
    let (mut serial, nodes) = session(128, 1);
    assert!(nodes >= 100, "{nodes} nodes");
    let (_, expected) = run(&mut serial, 128, 40);
    for workers in [1, 2, 4] {
        let (mut par, _) = session(128, 1);
        let mut config = ParallelConfig::new(SR).offline();
        config.max_helpers = Some(workers);
        par.set_pool(Some(pool(workers)), config);
        let (_, got) = run(&mut par, 128, 40);
        assert!(
            got.iter()
                .zip(&expected)
                .all(|(a, b)| a.to_bits() == b.to_bits()),
            "{workers} helpers differ from serial"
        );
        assert_eq!(par.counters().parallel_blocks, 40);
    }
}

#[test]
#[ignore = "perf: graph stress session block time, 56 channels, 0/1/2/4 helpers, 64/128/256 frames, profiling cost"]
fn perf_graph_stress() {
    let passes = cost();
    let before = Conditions::sample(CONDITIONS_WINDOW);
    let mut baseline = Baseline::open("hyperion-graph-perf").unwrap();
    let (probe, nodes) = session(64, passes);
    let stats = probe.plan().stats();
    eprintln!(
        "graph stress: {CHANNELS} channels, {BUSES} buses, {nodes} nodes, {} steps, {} delay \
         lines, width {}, parallelism {}, insert cost {passes} biquad passes/ch",
        stats.steps, stats.delay_lines, stats.width, stats.parallelism
    );
    eprintln!("  conditions before: {before}");
    eprintln!(
        "  {:>5} {:>7} {:>9} {:>9} {:>9} {:>7} {:>6} {:>8} {:>7}",
        "block", "helpers", "p50", "p99", "max", "load", "missed", "cutover", "profile"
    );
    // Every block size and helper count with profiling off; 64 frames with 0 and 4 helpers
    // again with per-node profiling on (its cost).
    let runs = [64usize, 128, 256]
        .into_iter()
        .flat_map(|b| [0usize, 1, 2, 4].map(|w| (b, w, false)))
        .chain([(64, 0, true), (64, 4, true)]);
    for (block, workers, profile) in runs {
        let period = Duration::from_secs_f64(block as f64 / SR);
        let blocks = (3.0 * SR / block as f64) as usize; // 3 s of audio
        let (mut exec, _) = session(block as u32, passes);
        exec.set_profiling(profile);
        if workers > 0 {
            let mut config = ParallelConfig::new(SR);
            config.max_helpers = Some(workers);
            exec.set_pool(Some(pool(workers)), config);
        }
        run(&mut exec, block, blocks / 10); // warm-up
        let (times, _) = run(&mut exec, block, blocks);
        let p50 = timing::percentile(&times, 50.0).unwrap();
        let p99 = timing::percentile(&times, 99.0).unwrap();
        let max = times.iter().copied().max().unwrap();
        let missed = timing::count_above(&times, period);
        let mean: Duration = times.iter().sum::<Duration>() / times.len() as u32;
        let c = exec.counters();
        eprintln!(
            "  {block:>5} {workers:>7} {:>9.1?} {:>9.1?} {:>9.1?} {:>6.1}% {missed:>6} {:>8} {:>7}",
            p50,
            p99,
            max,
            100.0 * mean.as_secs_f64() / period.as_secs_f64(),
            c.inline_cutovers,
            if profile { "on" } else { "off" }
        );
        let tag = if profile { "_prof" } else { "" };
        baseline.record(
            &format!("stress_b{block}_h{workers}{tag}_p99_us"),
            p99.as_secs_f64() * 1e6,
            "us",
        );
    }
    let after = Conditions::sample(CONDITIONS_WINDOW);
    eprintln!("  conditions after: {after}");
    baseline.save().unwrap();
}
