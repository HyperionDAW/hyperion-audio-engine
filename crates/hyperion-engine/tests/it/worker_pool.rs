//! The engine's shared worker pools: a plain `SessionCompiler::new()` (what the
//! application and the export use) runs the live engine and offline renders on several
//! threads, and the output is bit-identical to one thread, sends and sidechains included.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::print_stderr,
    reason = "test code"
)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use hyperion_audio_io::StreamTime;
use hyperion_core::{
    AudioBuffer, AudioView, BusLayout, PrepareInfo, ProcessContext, ProcessMode, ProcessStatus,
    Processor, ProcessorError,
};
use hyperion_engine::plan::{ParallelConfig, PlanConfig};
use hyperion_engine::render::{RenderOptions, RenderProgress, render_offline_returning};
use hyperion_engine::session::{
    IdleSkip, InsertDesc, InsertId, InsertSource, RouteDesc, RouteKind, SessionDesc, TrackId,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, SessionCompiler, workers};

use crate::support::{self, SR};

const BLOCK: u32 = 256;

/// Ducks the main bus by the sidechain level and burns `work` iterations per sample, so a
/// track costs enough that more threads finish a render sooner.
struct Ducker {
    work: u32,
    state: f32,
}

impl Processor for Ducker {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let frames = ctx.frames as usize;
        for ch in 0..ctx.main.num_channels() {
            let key = ctx
                .aux_inputs
                .first()
                .filter(|k| k.num_channels() > ch)
                .map(|k| k.channel(ch));
            for (i, s) in ctx.main.channel_mut(ch)[..frames].iter_mut().enumerate() {
                let mut x = self.state;
                for _ in 0..self.work {
                    x = (x * 0.999 + *s * 0.001).sin();
                }
                self.state = x * 1.0e-6;
                let duck = key.map_or(1.0, |k| 1.0 - k[i].abs().min(1.0) * 0.5);
                *s = *s * duck + self.state;
            }
        }
        ProcessStatus::Continue
    }
}

fn ducker(id: u64, work: u32) -> InsertDesc {
    InsertDesc {
        id: InsertId(id),
        source: InsertSource::Factory(Arc::new(move || Box::new(Ducker { work, state: 0.0 }))),
        layout: BusLayout::stereo_effect_with_sidechain(),
        bypass: false,
        param_lanes: Vec::new(),
        mix: 1.0,
        midi_channel: 0,
        midi_out: false,
        idle: IdleSkip::NEVER,
    }
}

/// The shared test session (audio and instrument tracks, a pre-fader send to an aux, a group
/// bus) with a ducker on every third audio track keyed from the next track.
fn session(work: u32) -> SessionDesc {
    let mut desc = support::session(20, 6);
    let ids: Vec<TrackId> = desc
        .tracks
        .iter()
        .map(|t| t.id)
        .filter(|id| id.0 >= 10)
        .collect();
    for (n, pair) in ids.windows(2).enumerate().filter(|(n, _)| n % 3 == 0) {
        if let Some(track) = desc.tracks.iter_mut().find(|t| t.id == pair[0]) {
            track.inserts.push(ducker(9000 + n as u64, work));
        }
        desc.routes.push(RouteDesc {
            kind: RouteKind::Sidechain,
            ..RouteDesc::audio(pair[1], pair[0])
        });
    }
    desc
}

fn single_thread() -> SessionCompiler {
    let mut compiler = SessionCompiler::new();
    compiler.set_worker_pool(None, ParallelConfig::new(SR));
    compiler
}

fn plan_config(mode: ProcessMode) -> PlanConfig {
    PlanConfig {
        sample_rate: SR,
        max_block_frames: BLOCK,
        mode,
    }
}

#[test]
fn a_new_compiler_attaches_the_shared_pool_for_live_and_offline_plans() {
    let expected = workers::default_workers();
    let compiler = SessionCompiler::new();
    let desc = session(1);
    for mode in [ProcessMode::Realtime, ProcessMode::Offline] {
        let plan = compiler
            .compile(&desc, &support::tempo(), &plan_config(mode))
            .expect("compile");
        assert_eq!(plan.worker_count(), expected, "{mode:?}");
        assert_eq!(compiler.worker_count(&plan_config(mode)), expected);
    }
    let plan = single_thread()
        .compile(
            &desc,
            &support::tempo(),
            &plan_config(ProcessMode::Realtime),
        )
        .expect("compile");
    assert_eq!(plan.worker_count(), 0);
    eprintln!("shared pool: {expected} workers");
}

/// Plays `blocks` blocks of `desc` in a fresh live engine compiled by `compiler`; the output
/// (both channels, block after block) and the number of helper joins of the engine's graph.
fn play_live(
    compiler: &mut SessionCompiler,
    desc: &SessionDesc,
    blocks: usize,
) -> (Vec<f32>, u64, u32) {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    let config = PlanConfig::for_engine(engine.config());
    let plan = compiler
        .compile(desc, &support::tempo(), &config)
        .expect("compile");
    handle.send_session(compiler, plan).expect("send");
    handle.transport(TransportCommand::Play).expect("play");
    let mut buffer = AudioBuffer::new(2, BLOCK as usize);
    let mut out = Vec::with_capacity(blocks * 2 * BLOCK as usize);
    for _ in 0..blocks {
        engine.run_device_block(
            BLOCK,
            AudioView::empty(),
            buffer.view_mut(),
            StreamTime::default(),
        );
        out.extend_from_slice(buffer.channel(0));
        out.extend_from_slice(buffer.channel(1));
    }
    let shared = handle.shared();
    let joins = shared
        .graph_helper_joins
        .load(std::sync::atomic::Ordering::Relaxed);
    let workers = shared
        .graph_workers
        .load(std::sync::atomic::Ordering::Relaxed);
    (out, joins, workers)
}

#[test]
fn the_live_engine_on_the_shared_pool_plays_bit_identical_to_one_thread() {
    let desc = session(4);
    let (serial, serial_joins, serial_workers) = play_live(&mut single_thread(), &desc, 400);
    assert_eq!((serial_joins, serial_workers), (0, 0));
    assert!(serial.iter().any(|s| *s != 0.0));
    let (parallel, joins, workers) = play_live(&mut SessionCompiler::new(), &desc, 400);
    assert_eq!(workers as usize, workers::default_workers());
    assert!(
        parallel == serial,
        "shared pool output differs from one thread"
    );
    if workers > 0 {
        assert!(joins > 0, "no worker joined a live block");
    }
    eprintln!("live: {workers} workers, {joins} helper joins in 400 blocks");
}

/// Renders 10 s of `desc` offline; the output, the wall time and the helper joins.
fn export(compiler: &SessionCompiler, desc: &SessionDesc) -> (Vec<f32>, Duration, u64) {
    let plan = compiler
        .compile(desc, &support::tempo(), &plan_config(ProcessMode::Offline))
        .expect("compile");
    let options = RenderOptions {
        start: 0,
        end: (10.0 * SR) as i64,
        block_frames: 512,
        ..RenderOptions::default()
    };
    let mut out = Vec::new();
    let started = Instant::now();
    let (stats, plan) = render_offline_returning(plan, &options, &RenderProgress::new(), |b| {
        out.extend_from_slice(b.channel(0));
        out.extend_from_slice(b.channel(1));
        Ok::<(), ()>(())
    });
    let elapsed = started.elapsed();
    stats.expect("render");
    let joins = plan
        .and_then(|p| p.exec_counters())
        .map_or(0, |c| c.helper_joins);
    (out, elapsed, joins)
}

#[test]
fn an_export_uses_the_offline_pool_and_renders_bit_identical() {
    let desc = session(24);
    let (serial, serial_time, serial_joins) = export(&single_thread(), &desc);
    assert_eq!(serial_joins, 0);
    let (parallel, parallel_time, joins) = export(&SessionCompiler::new(), &desc);
    assert!(
        parallel == serial,
        "parallel export differs from one thread"
    );
    let workers = workers::default_workers();
    if workers > 0 {
        assert!(joins > 0, "no worker joined an export block");
    }
    eprintln!(
        "export 10 s: one thread {:.0} ms ({:.2}x real time), {workers} workers {:.0} ms ({:.2}x), \
         {joins} helper joins, speed-up {:.2}",
        serial_time.as_secs_f64() * 1e3,
        10.0 / serial_time.as_secs_f64(),
        parallel_time.as_secs_f64() * 1e3,
        10.0 / parallel_time.as_secs_f64(),
        serial_time.as_secs_f64() / parallel_time.as_secs_f64(),
    );
}
