//! Measurements (ignored by default; run in release):
//!
//! ```text
//! cargo test -p hyperion-graph --release --test measure -- --ignored --nocapture --test-threads 1
//! ```

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    clippy::cast_possible_truncation
)]

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use hyperion_core::{
    AudioBuffer, AudioViewMut, BusLayout, EventBuffer, PrepareInfo, ProcessContext, ProcessStatus,
    Processor, ProcessorError, TransportInfo,
};
use hyperion_graph::{
    AudioConnection, CompileOptions, Executor, GraphIo, GraphModel, NodeSpec, NodeStore,
    ParallelConfig, WorkerPool, compile,
};
use hyperion_rt::pool::{RtWorkerPool, RtWorkerPoolConfig};

const SR: f64 = 48_000.0;

/// Does nothing (measures pure scheduling and mixing overhead).
struct Nop;

impl Processor for Nop {
    fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }
    fn process(&mut self, _: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        ProcessStatus::Continue
    }
}

/// Stand-in for a light plugin: two biquad sections per channel (direct form I).
struct FakePlugin {
    state: [[f32; 4]; 4],
}

impl FakePlugin {
    const B: [f32; 3] = [0.067_455_27, 0.134_910_55, 0.067_455_27];
    const A: [f32; 2] = [-1.142_980_5, 0.412_801_6];

    fn new() -> Self {
        Self {
            state: [[0.0; 4]; 4],
        }
    }
}

impl Processor for FakePlugin {
    fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let frames = ctx.frames as usize;
        for ch in 0..ctx.main.num_channels().min(2) {
            let data = &mut ctx.main.channel_mut(ch)[..frames];
            for section in 0..2 {
                let [x1, x2, y1, y2] = &mut self.state[ch * 2 + section];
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

struct Stats {
    mean: Duration,
    p99: Duration,
    max: Duration,
}

/// Times `blocks` blocks of `frames` (after a warm-up) with no graph inputs and one stereo out.
fn time_blocks(exec: &mut Executor, frames: usize, blocks: usize) -> Stats {
    let mut out = AudioBuffer::new(2, frames);
    out.set_frames(frames);
    let mut ev_out: Vec<EventBuffer> = Vec::new();
    let transport = TransportInfo::default();
    let mut times = Vec::with_capacity(blocks);
    for i in 0..(blocks + blocks / 10) {
        let mut views: Vec<AudioViewMut<'_>> = vec![out.view_mut()];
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
        let dt = t.elapsed();
        if i >= blocks / 10 {
            times.push(dt);
        }
    }
    times.sort_unstable();
    let total: Duration = times.iter().sum();
    Stats {
        mean: total / times.len() as u32,
        p99: times[times.len() * 99 / 100],
        max: *times.last().unwrap(),
    }
}

fn period(frames: usize) -> Duration {
    Duration::from_secs_f64(frames as f64 / SR)
}

/// `tracks` sources (sine) × `plugins` fake plugins in series → master → output.
fn session(tracks: usize, plugins: usize, block: u32) -> Executor {
    let mut model = GraphModel::new();
    let mut store = NodeStore::new();
    let master = model
        .add_node(NodeSpec::new("master", stereo_fx()))
        .unwrap();
    store.insert(master, Box::new(Gain(0.25)));
    let out = model.add_audio_output(0, 2).unwrap();
    model.connect(AudioConnection::main(master, out)).unwrap();
    for t in 0..tracks {
        let src = model
            .add_node(NodeSpec::new("src", BusLayout::stereo_instrument()))
            .unwrap();
        store.insert(src, Box::new(Sine::new(0.001 + t as f64 * 1e-4)));
        let mut prev = src;
        for _ in 0..plugins {
            let p = model.add_node(NodeSpec::new("fx", stereo_fx())).unwrap();
            store.insert(p, Box::new(FakePlugin::new()));
            model.connect(AudioConnection::main(prev, p)).unwrap();
            prev = p;
        }
        model
            .connect(AudioConnection::main(prev, master).gain(0.05))
            .unwrap();
    }
    Executor::new(compile(&model, &CompileOptions::new(block)).unwrap(), store)
}

fn with_pool(exec: &mut Executor, workers: usize) {
    let pool: Arc<dyn WorkerPool> = Arc::new(
        RtWorkerPool::new(RtWorkerPoolConfig {
            workers,
            spin: Duration::from_micros(200),
            ..RtWorkerPoolConfig::default()
        })
        .unwrap(),
    );
    let mut config = ParallelConfig::new(SR).offline();
    config.helper_spin = Duration::from_micros(200);
    // Measure scaling past the automatic limit too.
    config.max_helpers = Some(workers);
    exec.set_pool(Some(pool), config);
}

#[test]
#[ignore = "measurement; run in release with --ignored --nocapture"]
fn measure_per_node_overhead() {
    let n = 1000;
    let frames = 64;
    // Chain of n no-op nodes (in place, no mixing).
    let mut model = GraphModel::new();
    let mut store = NodeStore::new();
    let input = model.add_audio_input(0, 2).unwrap();
    let mut prev = input;
    for _ in 0..n {
        let id = model.add_node(NodeSpec::new("nop", stereo_fx())).unwrap();
        store.insert(id, Box::new(Nop));
        model.connect(AudioConnection::main(prev, id)).unwrap();
        prev = id;
    }
    let out = model.add_audio_output(0, 2).unwrap();
    model.connect(AudioConnection::main(prev, out)).unwrap();
    let mut chain = Executor::new(compile(&model, &CompileOptions::new(64)).unwrap(), store);
    let s = time_blocks(&mut chain, frames, 5000);
    eprintln!(
        "per-node overhead, chain of {n} no-op nodes, 64 frames stereo, serial: {:.1} ns/node \
         (block mean {:?}, p99 {:?})",
        s.mean.as_nanos() as f64 / n as f64,
        s.mean,
        s.p99
    );

    // n no-op sources (sine-free: silent) summed into one master: mixing dominates.
    let mut model = GraphModel::new();
    let mut store = NodeStore::new();
    let master = model
        .add_node(NodeSpec::new("master", stereo_fx()))
        .unwrap();
    store.insert(master, Box::new(Nop));
    let out = model.add_audio_output(0, 2).unwrap();
    model.connect(AudioConnection::main(master, out)).unwrap();
    for t in 0..n {
        let id = model
            .add_node(NodeSpec::new("src", BusLayout::stereo_instrument()))
            .unwrap();
        store.insert(id, Box::new(Sine::new(0.001 + t as f64 * 1e-5)));
        model.connect(AudioConnection::main(id, master)).unwrap();
    }
    let mut fan = Executor::new(compile(&model, &CompileOptions::new(64)).unwrap(), store);
    let s = time_blocks(&mut fan, frames, 2000);
    eprintln!(
        "fan-in of {n} sine sources into one bus, 64 frames stereo, serial: {:.1} ns/node \
         incl. sine + mix (block mean {:?})",
        s.mean.as_nanos() as f64 / n as f64,
        s.mean
    );
}

#[test]
#[ignore = "measurement; run in release with --ignored --nocapture"]
fn measure_200_tracks_x_5_plugins() {
    let frames = 64;
    let p = period(frames);
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    eprintln!(
        "200 tracks x 5 fake plugins (2 biquads/ch each), 64 frames @ 48 kHz, period {p:?}, \
         {cores} logical CPUs"
    );
    let mut serial = session(200, 5, 64);
    let s = time_blocks(&mut serial, frames, 3000);
    eprintln!(
        "  serial:      mean {:>9?} p99 {:>9?} max {:>9?} load {:5.1} %",
        s.mean,
        s.p99,
        s.max,
        100.0 * s.mean.as_secs_f64() / p.as_secs_f64()
    );
    for workers in [1, 2, 3, 5, 7, 11, 15] {
        if workers + 1 > cores {
            break;
        }
        let mut par = session(200, 5, 64);
        with_pool(&mut par, workers);
        let s = time_blocks(&mut par, frames, 3000);
        let c = par.counters();
        eprintln!(
            "  {:>2} helpers:  mean {:>9?} p99 {:>9?} max {:>9?} load {:5.1} % \
             (avg helpers joined {:.2})",
            workers,
            s.mean,
            s.p99,
            s.max,
            100.0 * s.mean.as_secs_f64() / p.as_secs_f64(),
            c.helper_joins as f64 / c.parallel_blocks.max(1) as f64
        );
    }
}
