//! The mixer on hyperion-graph: plug-in delay compensation, plan swaps with audio in flight,
//! panned and doubled routes, and worker threads.
#![allow(
    clippy::float_cmp,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "test helpers; signals compare exact renders"
)]

use crate::support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use hyperion_audio_io::StreamTime;
use hyperion_core::{
    AudioBuffer, AudioView, BusLayout, PrepareInfo, ProcessContext, ProcessMode, ProcessStatus,
    Processor, ProcessorError, Tail,
};
use hyperion_engine::automation::{AutomationLane, AutomationPoint};
use hyperion_engine::plan::{ParallelConfig, PlanConfig, WorkerPool};
use hyperion_engine::render::{RenderOptions, RenderProgress, render_offline};
use hyperion_engine::session::{
    ClipChainDesc, InputMonitor, InsertDesc, InsertId, InsertInstance, MemoryClipSource, RouteDesc,
    SendPoint, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, RenderTarget, SessionCompiler};
use hyperion_rt::pool::{RtWorkerPool, RtWorkerPoolConfig};
use support::{SR, clip, session, source, tempo};

const FRAMES: i64 = 72_000;
const MASTER: TrackId = TrackId(0);
const BUS: TrackId = TrackId(1);
const A: TrackId = TrackId(10);
const B: TrackId = TrackId(11);
const LATENCY: u32 = 777;

/// Delays its input by a fixed number of frames and reports that as its latency.
struct Latent {
    frames: usize,
    ring: Vec<[f32; 2]>,
    write: usize,
}

impl Latent {
    fn new(frames: usize) -> Self {
        Self {
            frames,
            ring: vec![[0.0; 2]; frames.max(1)],
            write: 0,
        }
    }
}

impl Processor for Latent {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        if self.frames == 0 {
            return ProcessStatus::Continue;
        }
        for i in 0..ctx.main.frames() {
            let mut delayed = self.ring[self.write];
            for (ch, d) in delayed.iter_mut().enumerate() {
                if ch < ctx.main.num_channels() {
                    core::mem::swap(d, &mut ctx.main.channel_mut(ch)[i]);
                }
            }
            self.ring[self.write] = delayed;
            self.write = (self.write + 1) % self.frames;
        }
        ProcessStatus::Continue
    }

    fn latency_frames(&self) -> u32 {
        self.frames as u32
    }
}

fn latent_insert(id: u64, frames: u32) -> InsertDesc {
    InsertDesc::new(
        InsertId(id),
        Arc::new(move || Box::new(Latent::new(frames as usize))),
        BusLayout::stereo_effect(),
    )
}

/// master ← bus ← {A, B}; the bus fader is automated. `latency` frames of insert latency sit
/// on track B (0: no insert).
fn two_tracks(latency: u32) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut bus = TrackDesc::new(BUS, TrackKind::Bus, "Bus");
    bus.volume_lane = Some(AutomationLane::from_points([
        AutomationPoint::new(0.0, 0.3),
        AutomationPoint::new(1.5, 1.0),
        AutomationPoint::new(3.0, 0.6),
    ]));
    desc.tracks.push(bus);
    let mut a = TrackDesc::new(A, TrackKind::Audio, "A");
    a.volume = 0.8;
    a.pan = -0.25;
    a.audio_clips
        .push(clip(0.0, 2.5, source(140_000, 48_000.0, 1)));
    desc.tracks.push(a);
    let mut b = TrackDesc::new(B, TrackKind::Audio, "B");
    b.volume = 0.7;
    b.audio_clips
        .push(clip(0.25, 2.5, source(140_000, 44_100.0, 2)));
    if latency > 0 {
        b.inserts.push(latent_insert(1, latency));
    }
    desc.tracks.push(b);
    desc.routes.push(RouteDesc::audio(BUS, MASTER));
    desc.routes.push(RouteDesc::audio(A, BUS));
    desc.routes.push(RouteDesc::audio(B, BUS));
    desc
}

fn config(mode: ProcessMode) -> PlanConfig {
    PlanConfig {
        sample_rate: SR,
        max_block_frames: 256,
        mode,
    }
}

/// Renders `0..FRAMES` of `target`: the left and right channel, and the plan's latency.
fn render_with(
    compiler: &SessionCompiler,
    desc: &SessionDesc,
    target: RenderTarget,
    block: u32,
) -> ([Vec<f32>; 2], u32) {
    let mut plan = compiler
        .compile(desc, &tempo(), &config(ProcessMode::Offline))
        .expect("compile");
    plan.set_render_target(target).expect("target");
    let latency = plan.latency_frames();
    let options = RenderOptions {
        start: 0,
        end: FRAMES,
        block_frames: block,
        ..RenderOptions::default()
    };
    let mut out = [Vec::new(), Vec::new()];
    let stats = render_offline(plan, &options, &RenderProgress::new(), |b| {
        out[0].extend_from_slice(b.channel(0));
        out[1].extend_from_slice(b.channel(1));
        Ok::<(), ()>(())
    })
    .expect("render");
    assert_eq!(stats.frames, FRAMES as u64);
    assert_eq!(out[0].len(), FRAMES as usize);
    assert_eq!(out[1].len(), FRAMES as usize);
    (out, latency)
}

fn render(desc: &SessionDesc, target: RenderTarget, block: u32) -> ([Vec<f32>; 2], u32) {
    render_with(&SessionCompiler::new(), desc, target, block)
}

fn audible(out: &[Vec<f32>; 2]) -> bool {
    out.iter().flatten().any(|s| *s != 0.0)
}

#[test]
fn insert_latency_is_compensated() {
    let (plain, plain_latency) = render(&two_tracks(0), RenderTarget::Master, 256);
    assert_eq!(plain_latency, 0);
    assert!(audible(&plain));

    // The latent insert delays track B; the graph delays track A and the bus automation with
    // it, and the render drops the lead-in: the mix is the same, sample for sample, whatever
    // the block size.
    for block in [256u32, 64, 100, 255] {
        let (compensated, latency) = render(&two_tracks(LATENCY), RenderTarget::Master, block);
        assert_eq!(latency, LATENCY);
        assert!(
            compensated == plain,
            "compensated mix differs (block {block})"
        );
    }
}

#[test]
fn stems_and_freezes_are_compensated() {
    for target in [
        RenderTarget::Stem(BUS),
        RenderTarget::Stem(A),
        RenderTarget::Stem(B),
        RenderTarget::Freeze(BUS),
        RenderTarget::Freeze(B),
    ] {
        let (plain, _) = render(&two_tracks(0), target, 256);
        let (compensated, _) = render(&two_tracks(LATENCY), target, 256);
        assert!(audible(&plain), "{target:?} is silent");
        assert!(compensated == plain, "{target:?} differs");
    }
    // Track A alone carries no latency: its freeze needs no lead-in.
    let mut plan = SessionCompiler::new()
        .compile(
            &two_tracks(LATENCY),
            &tempo(),
            &config(ProcessMode::Offline),
        )
        .expect("compile");
    plan.set_render_target(RenderTarget::Freeze(A))
        .expect("target");
    assert_eq!(plan.latency_frames(), 0);
    plan.set_render_target(RenderTarget::Master)
        .expect("target");
    assert_eq!(plan.latency_frames(), LATENCY);
}

fn play(engine: &mut Engine, blocks: usize, out: &mut Vec<f32>) {
    let mut buffer = AudioBuffer::new(2, 256);
    for _ in 0..blocks {
        engine.run_device_block(
            256,
            AudioView::empty(),
            buffer.view_mut(),
            StreamTime::default(),
        );
        out.extend_from_slice(buffer.channel(0));
        out.extend_from_slice(buffer.channel(1));
    }
}

#[test]
fn plan_swap_keeps_compensated_audio_in_flight() {
    let desc = two_tracks(LATENCY);
    let run = |swap_after: Option<usize>| {
        let (mut engine, mut handle) = Engine::new(EngineConfig {
            max_block_frames: 256,
            ..EngineConfig::default()
        });
        let mut compiler = SessionCompiler::new();
        let live = PlanConfig::for_engine(engine.config());
        let plan = compiler.compile(&desc, &tempo(), &live).expect("compile");
        handle.send_session(&mut compiler, plan).expect("send");
        handle.transport(TransportCommand::Play).expect("play");
        let mut out = Vec::new();
        let total = 120usize;
        let first = swap_after.unwrap_or(total);
        play(&mut engine, first, &mut out);
        if swap_after.is_some() {
            // The same session again: the running insert, the clip readers and the audio held
            // in the compensation delay lines all move to the new plan.
            let plan = compiler.compile(&desc, &tempo(), &live).expect("compile");
            handle.send_session(&mut compiler, plan).expect("send");
            play(&mut engine, total - first, &mut out);
        }
        drop(engine);
        handle.collect_garbage();
        out
    };
    let reference = run(None);
    assert!(reference.iter().any(|s| *s != 0.0));
    for swap_after in [1usize, 37, 80] {
        assert!(
            run(Some(swap_after)) == reference,
            "swap after {swap_after}"
        );
    }
}

#[test]
fn panned_and_doubled_routes_sum_like_the_legacy_mixer() {
    let dc = |value: f32| -> Arc<MemoryClipSource> {
        let mut buffer = AudioBuffer::new(2, 96_000);
        for ch in 0..2 {
            buffer.channel_mut(ch).fill(value);
        }
        Arc::new(MemoryClipSource::new(Arc::new(buffer), SR))
    };
    let mut desc = SessionDesc::with_master();
    let mut a = TrackDesc::new(A, TrackKind::Audio, "A");
    a.audio_clips.push(clip(0.0, 4.0, dc(0.2)));
    desc.tracks.push(a);
    // Two routes between the same buses, a panned route and a pre-fader panned route.
    desc.routes.push(RouteDesc {
        gain: 0.5,
        ..RouteDesc::audio(A, MASTER)
    });
    desc.routes.push(RouteDesc {
        gain: 0.25,
        ..RouteDesc::audio(A, MASTER)
    });
    desc.routes.push(RouteDesc {
        gain: 1.0,
        pan: 0.5,
        ..RouteDesc::audio(A, MASTER)
    });
    desc.routes.push(RouteDesc {
        gain: 2.0,
        pan: -0.25,
        point: SendPoint::Pre,
        ..RouteDesc::audio(A, MASTER)
    });
    let ([left, right], _) = render(&desc, RenderTarget::Master, 256);
    // Past the clip's fade-in; positive pan attenuates the left channel, negative the right.
    let at = 24_000;
    let expected_left = 0.2 * (0.5 + 0.25 + 1.0 * 0.5 + 2.0);
    let expected_right = 0.2 * (0.5 + 0.25 + 1.0 + 2.0 * 0.75);
    assert!(
        (left[at] - expected_left).abs() < 1e-6,
        "left {} != {expected_left}",
        left[at]
    );
    assert!(
        (right[at] - expected_right).abs() < 1e-6,
        "right {} != {expected_right}",
        right[at]
    );
}

fn pool(workers: usize) -> Arc<dyn WorkerPool> {
    Arc::new(
        RtWorkerPool::new(RtWorkerPoolConfig {
            workers,
            name: "engine-test".to_owned(),
            spin: Duration::from_micros(20),
            ..RtWorkerPoolConfig::default()
        })
        .expect("worker pool"),
    )
}

#[test]
fn worker_threads_render_the_same_mix() {
    let mut desc = session(24, 6);
    // Latency on two tracks, so compensation delay lines run on the workers too.
    for (i, track) in desc
        .tracks
        .iter_mut()
        .filter(|t| t.kind == TrackKind::Audio)
        .enumerate()
    {
        if i % 9 == 0 {
            track.inserts.push(latent_insert(5000 + i as u64, 300));
        }
    }
    // The reference runs on one thread (a new compiler uses the shared worker pools).
    let mut single = SessionCompiler::new();
    single.set_worker_pool(None, ParallelConfig::new(SR));
    let (serial, latency) = render_with(&single, &desc, RenderTarget::Master, 256);
    assert_eq!(latency, 300);
    assert!(audible(&serial));
    for workers in [1usize, 3] {
        let mut compiler = SessionCompiler::new();
        compiler.set_worker_pool(Some(pool(workers)), ParallelConfig::new(SR));
        let (parallel, _) = render_with(&compiler, &desc, RenderTarget::Master, 256);
        assert!(parallel == serial, "{workers} workers differ from serial");
    }
}

#[test]
fn lent_instances_return_to_the_application() {
    let instance = InsertInstance::new(Box::new(Latent::new(LATENCY as usize)));
    let with_instance = || {
        let mut desc = two_tracks(0);
        if let Some(b) = desc.tracks.iter_mut().find(|t| t.id == B) {
            b.inserts.push(InsertDesc::with_instance(
                InsertId(1),
                instance.clone(),
                BusLayout::stereo_effect(),
            ));
        }
        desc
    };

    // Offline: the instance is in the plan during the render and home again after it.
    let (reference, _) = render(&two_tracks(LATENCY), RenderTarget::Master, 256);
    for _ in 0..2 {
        assert!(instance.is_home());
        let (lent, latency) = render(&with_instance(), RenderTarget::Master, 256);
        assert_eq!(latency, LATENCY);
        assert!(lent == reference, "lent instance renders differently");
    }
    assert!(instance.is_home());

    // Live: it stays in the engine across a plan swap and comes home when the insert leaves
    // the session and the retired plan is collected.
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let live = PlanConfig::for_engine(engine.config());
    let mut out = Vec::new();
    for _ in 0..2 {
        let plan = compiler
            .compile(&with_instance(), &tempo(), &live)
            .expect("compile");
        handle.send_session(&mut compiler, plan).expect("send");
        play(&mut engine, 2, &mut out);
        handle.collect_garbage();
        assert!(!instance.is_home());
    }
    let plan = compiler
        .compile(&two_tracks(0), &tempo(), &live)
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    play(&mut engine, 1, &mut out);
    assert!(!instance.is_home());
    handle.collect_garbage();
    assert!(instance.take().is_some());

    // A second plan cannot take an instance that is not home.
    let desc = with_instance();
    let fresh = SessionCompiler::new();
    assert!(fresh.compile(&desc, &tempo(), &live).is_err());
}

/// Fails every block and declares a tail.
struct Failing;

impl Processor for Failing {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        ctx.main.clear();
        ProcessStatus::Error
    }

    fn tail(&self) -> Tail {
        Tail::Frames(1000)
    }
}

/// Declares a tail and passes audio through.
struct Ringing(Tail);

impl Processor for Ringing {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, _ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        ProcessStatus::Continue
    }

    fn tail(&self) -> Tail {
        self.0
    }
}

fn ringing(id: u64, tail: Tail) -> InsertDesc {
    InsertDesc::new(
        InsertId(id),
        Arc::new(move || Box::new(Ringing(tail))),
        BusLayout::stereo_effect(),
    )
}

#[test]
fn insert_errors_and_tails_are_reported() {
    let mut desc = two_tracks(0);
    for track in &mut desc.tracks {
        if track.id == A {
            track.inserts.push(ringing(10, Tail::Frames(300)));
            track.inserts.push(ringing(11, Tail::Frames(200)));
        } else if track.id == B {
            track.inserts.push(InsertDesc::new(
                InsertId(20),
                Arc::new(|| Box::new(Failing)),
                BusLayout::stereo_effect(),
            ));
        } else if track.id == BUS {
            track.inserts.push(ringing(30, Tail::Frames(50)));
            let mut bypassed = ringing(31, Tail::Infinite);
            bypassed.bypass = true;
            track.inserts.push(bypassed);
        }
    }
    let compiler = SessionCompiler::new();
    let plan = compiler
        .compile(&desc, &tempo(), &config(ProcessMode::Offline))
        .expect("compile");
    // Longest path: B (1000) into the bus (50); the bypassed infinite tail does not count.
    assert_eq!(plan.tail(), Tail::Frames(1050));
    let meters = plan.meters();
    assert_eq!(meters.insert_errors(InsertId(20)), Some(0));
    assert_eq!(meters.insert_errors(InsertId(99)), None);

    let options = RenderOptions {
        start: 0,
        end: 2560,
        block_frames: 256,
        ..RenderOptions::default()
    };
    let stats = render_offline(plan, &options, &RenderProgress::new(), |_| Ok::<(), ()>(()))
        .expect("render");
    assert_eq!(stats.failed_inserts, vec![(InsertId(20), 10)]);
    assert_eq!(stats.param_events_dropped, 0);
    assert_eq!(meters.insert_errors(InsertId(10)), Some(0));

    // An unbypassed infinite tail anywhere on the way to the master makes the plan's infinite.
    for track in &mut desc.tracks {
        if track.id == BUS {
            track.inserts.push(ringing(32, Tail::Infinite));
        }
    }
    let plan = SessionCompiler::new()
        .compile(&desc, &tempo(), &config(ProcessMode::Offline))
        .expect("compile");
    assert_eq!(plan.tail(), Tail::Infinite);
}

/// Records the transport deadline and host time of every block it processes.
struct DeadlineProbe {
    seen: Arc<[AtomicU64; 4]>,
}

impl Processor for DeadlineProbe {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let deadline = ctx.transport.deadline_ns;
        self.seen[0].fetch_add(1, Ordering::Relaxed);
        self.seen[1].fetch_min(deadline, Ordering::Relaxed);
        self.seen[2].fetch_max(deadline, Ordering::Relaxed);
        self.seen[3].store(ctx.transport.host_time_ns, Ordering::Relaxed);
        ProcessStatus::Continue
    }
}

#[test]
fn every_node_of_a_callback_sees_one_deadline() {
    let seen = Arc::new([
        AtomicU64::new(0),
        AtomicU64::new(u64::MAX),
        AtomicU64::new(0),
        AtomicU64::new(0),
    ]);
    let mut desc = two_tracks(0);
    for (i, track) in desc.tracks.iter_mut().enumerate() {
        let seen = Arc::clone(&seen);
        track.inserts.push(InsertDesc::new(
            InsertId(100 + i as u64),
            Arc::new(move || {
                Box::new(DeadlineProbe {
                    seen: Arc::clone(&seen),
                })
            }),
            BusLayout::stereo_effect(),
        ));
    }
    let reset = || {
        seen[0].store(0, Ordering::Relaxed);
        seen[1].store(u64::MAX, Ordering::Relaxed);
        seen[2].store(0, Ordering::Relaxed);
    };

    // Live: a 1000-frame callback at 48 kHz, split into four sub-blocks of at most 256 frames;
    // the deadline is the callback's host time plus 70 % of its 20.83 ms.
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    handle.transport(TransportCommand::Play).expect("play");
    let mut buffer = AudioBuffer::new(2, 1000);
    let host = 5_000_000_000u64;
    engine.run_device_block(
        1000,
        AudioView::empty(),
        buffer.view_mut(),
        StreamTime {
            sample_position: 0,
            host_time_ns: host,
            discontinuity: false,
        },
    );
    let expected = host + 14_583_333;
    assert_eq!(seen[0].load(Ordering::Relaxed), 4 * 4);
    assert_eq!(seen[1].load(Ordering::Relaxed), expected);
    assert_eq!(seen[2].load(Ordering::Relaxed), expected);
    assert_eq!(seen[3].load(Ordering::Relaxed), host);

    // A backend without a host clock: no deadline.
    reset();
    engine.run_device_block(
        256,
        AudioView::empty(),
        buffer.view_mut(),
        StreamTime::default(),
    );
    assert_eq!(seen[1].load(Ordering::Relaxed), 0);
    assert_eq!(seen[2].load(Ordering::Relaxed), 0);
    drop(engine);
    handle.collect_garbage();

    // Offline: never a deadline.
    reset();
    let (out, _) = render(&desc, RenderTarget::Master, 256);
    assert!(audible(&out));
    assert!(seen[0].load(Ordering::Relaxed) > 0);
    assert_eq!(seen[2].load(Ordering::Relaxed), 0);
}

/// Delays by a number of frames that another thread can change, like a plug-in whose latency
/// changes while it runs.
struct Adjustable {
    frames: Arc<AtomicU64>,
    ring: Vec<[f32; 2]>,
    write: usize,
}

impl Processor for Adjustable {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let delay = self.frames.load(Ordering::Relaxed) as usize;
        let len = self.ring.len();
        for i in 0..ctx.main.frames() {
            let input = [ctx.main.channel(0)[i], ctx.main.channel(1)[i]];
            self.ring[self.write] = input;
            let read = (self.write + len - delay) % len;
            let output = self.ring[read];
            ctx.main.channel_mut(0)[i] = output[0];
            ctx.main.channel_mut(1)[i] = output[1];
            self.write = (self.write + 1) % len;
        }
        ProcessStatus::Continue
    }

    fn latency_frames(&self) -> u32 {
        self.frames.load(Ordering::Relaxed) as u32
    }
}

#[test]
fn a_running_inserts_latency_change_is_recompiled() {
    let frames = Arc::new(AtomicU64::new(0));
    let mut desc = two_tracks(0);
    for track in &mut desc.tracks {
        if track.id == B {
            let frames = Arc::clone(&frames);
            track.inserts.push(InsertDesc::new(
                InsertId(1),
                Arc::new(move || {
                    Box::new(Adjustable {
                        frames: Arc::clone(&frames),
                        ring: vec![[0.0; 2]; 4096],
                        write: 0,
                    })
                }),
                BusLayout::stereo_effect(),
            ));
        }
    }
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let live = PlanConfig::for_engine(engine.config());
    let plan = compiler.compile(&desc, &tempo(), &live).expect("compile");
    assert_eq!(plan.latency_frames(), 0);
    assert_eq!(compiler.insert_latency(InsertId(1)), Some(0));
    assert_eq!(compiler.insert_latency(InsertId(99)), None);
    handle.send_session(&mut compiler, plan).expect("send");
    let mut out = Vec::new();
    play(&mut engine, 2, &mut out);

    // The running insert starts delaying; a plain recompile still believes the old value.
    frames.store(500, Ordering::Relaxed);
    let stale = compiler.compile(&desc, &tempo(), &live).expect("compile");
    assert_eq!(stale.latency_frames(), 0);
    drop(stale);

    // Told about it, the compiler compensates in the next plan; telling it again is a no-op.
    assert!(compiler.set_insert_latency(InsertId(1), 500));
    assert!(!compiler.set_insert_latency(InsertId(1), 500));
    assert!(!compiler.set_insert_latency(InsertId(99), 500));
    let plan = compiler.compile(&desc, &tempo(), &live).expect("compile");
    assert_eq!(plan.latency_frames(), 500);
    // The display query reads what the compensation counts.
    assert_eq!(compiler.insert_latency(InsertId(1)), Some(500));
    handle.send_session(&mut compiler, plan).expect("send");
    play(&mut engine, 2, &mut out);
    drop(engine);
    handle.collect_garbage();
}

#[test]
fn a_dropout_fades_out_and_the_next_block_fades_in() {
    // A constant signal makes every discontinuity visible as a step.
    let mut buffer = AudioBuffer::new(2, 144_000);
    for ch in 0..2 {
        buffer.channel_mut(ch).fill(0.25);
    }
    let mut desc = SessionDesc::with_master();
    let mut a = TrackDesc::new(A, TrackKind::Audio, "A");
    a.audio_clips.push(clip(
        0.0,
        6.0,
        Arc::new(MemoryClipSource::new(Arc::new(buffer), SR)),
    ));
    desc.tracks.push(a);
    desc.routes.push(RouteDesc::audio(A, MASTER));

    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let shared = Arc::clone(handle.shared());
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    handle.transport(TransportCommand::Play).expect("play");

    let mut out = AudioBuffer::new(2, 256);
    let mut signal = Vec::new();
    let mut render = |engine: &mut Engine, discontinuity: bool, signal: &mut Vec<f32>| {
        engine.run_device_block(
            256,
            AudioView::empty(),
            out.view_mut(),
            StreamTime {
                discontinuity,
                ..StreamTime::default()
            },
        );
        signal.extend_from_slice(out.channel(0));
        assert_eq!(out.channel(0), out.channel(1));
    };
    // Past the clip's own fade-in.
    for _ in 0..20 {
        render(&mut engine, false, &mut signal);
    }
    let level = *signal.last().expect("signal");
    assert!((level - 0.25).abs() < 1e-6, "{level}");

    // A block the engine cannot render: a ramp from the last sample down to zero.
    let position = engine.transport().position();
    let mut missed = AudioBuffer::new(2, 256);
    missed.channel_mut(0).fill(9.0);
    missed.channel_mut(1).fill(9.0);
    engine.process_dropout(missed.view_mut());
    signal.extend_from_slice(missed.channel(0));
    assert_eq!(missed.channel(0), missed.channel(1));
    assert_eq!(missed.channel(0)[255], 0.0);
    assert_eq!(engine.transport().position(), position);
    assert_eq!(shared.dropouts.load(Ordering::Relaxed), 1);

    // The next block fades in over 96 frames, then plays at full level.
    render(&mut engine, false, &mut signal);
    let back = &signal[signal.len() - 256..];
    assert_eq!(back[0], 0.0);
    assert!(back[..96].windows(2).all(|w| w[1] >= w[0]));
    assert!(back[96..].iter().all(|s| (s - level).abs() < 1e-6));

    // A device discontinuity (frames lost) fades in the same way.
    render(&mut engine, true, &mut signal);
    let after_xrun = &signal[signal.len() - 256..];
    assert_eq!(after_xrun[0], 0.0);
    assert!((after_xrun[96] - level).abs() < 1e-6);

    // No click anywhere from the dropout on: the largest step is one fade increment
    // (level / 96), except the one jump down to zero that the lost device frames forced.
    let from = 20 * 256 - 1;
    let largest = signal[from..]
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .filter(|step| (*step - level).abs() > 1e-6)
        .fold(0.0f32, f32::max);
    assert!(largest <= level / 96.0 + 1e-6, "step {largest}");

    drop(engine);
    handle.collect_garbage();
}

/// Passes audio through, or fails (output silenced, `Error`) while the switch is on.
struct Flaky(Arc<AtomicBool>);

impl Processor for Flaky {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        if self.0.load(Ordering::Relaxed) {
            ctx.main.clear();
            ProcessStatus::Error
        } else {
            ProcessStatus::Continue
        }
    }
}

fn dc_session(insert: Option<InsertDesc>) -> SessionDesc {
    let mut buffer = AudioBuffer::new(2, 144_000);
    for ch in 0..2 {
        buffer.channel_mut(ch).fill(0.25);
    }
    let mut desc = SessionDesc::with_master();
    let mut a = TrackDesc::new(A, TrackKind::Audio, "A");
    a.audio_clips.push(clip(
        0.0,
        6.0,
        Arc::new(MemoryClipSource::new(Arc::new(buffer), SR)),
    ));
    a.inserts.extend(insert);
    desc.tracks.push(a);
    desc.routes.push(RouteDesc::audio(A, MASTER));
    desc
}

#[test]
fn a_failing_insert_fades_out_falls_back_to_its_input_and_back_in() {
    let failing = Arc::new(AtomicBool::new(false));
    let switch = Arc::clone(&failing);
    let desc = dc_session(Some(InsertDesc::new(
        InsertId(1),
        Arc::new(move || Box::new(Flaky(Arc::clone(&switch)))),
        BusLayout::stereo_effect(),
    )));
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).expect("send");
    handle.transport(TransportCommand::Play).expect("play");

    // Left channel of every block, in order.
    let mut signal = Vec::new();
    let run = |engine: &mut Engine, blocks: usize, signal: &mut Vec<f32>| {
        let mut out = Vec::new();
        play(engine, blocks, &mut out);
        for block in out.chunks(512) {
            signal.extend_from_slice(&block[..256]);
        }
    };
    run(&mut engine, 20, &mut signal);
    let level = *signal.last().expect("signal");
    assert!((level - 0.25).abs() < 1e-6, "{level}");

    failing.store(true, Ordering::Relaxed);
    run(&mut engine, 1, &mut signal);
    // The first failed block fades to silence.
    assert_eq!(*signal.last().expect("signal"), 0.0);
    run(&mut engine, 2, &mut signal);
    // From the next one the slot passes its input (legacy: the audio keeps playing).
    assert!((signal.last().expect("signal") - level).abs() < 1e-6);
    assert_eq!(meters.insert_errors(InsertId(1)), Some(3));
    failing.store(false, Ordering::Relaxed);
    run(&mut engine, 3, &mut signal);
    assert!((signal.last().expect("signal") - level).abs() < 1e-6);

    // Into the failure and out of it, the track never steps by more than one fade increment.
    let largest = signal[20 * 256 - 1..]
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0f32, f32::max);
    assert!(largest <= level / 96.0 + 1e-6, "step {largest}");
    drop(engine);
    handle.collect_garbage();
}

/// [`Latent`] that fails (output silenced, `Error`) while the switch is on; its delay line
/// stands still meanwhile.
struct FlakyLatent {
    inner: Latent,
    failing: Arc<AtomicBool>,
}

impl Processor for FlakyLatent {
    fn prepare(&mut self, info: &PrepareInfo) -> Result<(), ProcessorError> {
        self.inner.prepare(info)
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        if self.failing.load(Ordering::Relaxed) {
            ctx.main.clear();
            ProcessStatus::Error
        } else {
            self.inner.process(ctx)
        }
    }

    fn latency_frames(&self) -> u32 {
        self.inner.latency_frames()
    }
}

/// An insert that fails while `failing` is on and delays by `latency` frames.
fn flaky_insert(failing: &Arc<AtomicBool>, latency: usize) -> InsertDesc {
    let switch = Arc::clone(failing);
    InsertDesc::new(
        InsertId(1),
        Arc::new(move || {
            Box::new(FlakyLatent {
                inner: Latent::new(latency),
                failing: Arc::clone(&switch),
            })
        }),
        BusLayout::stereo_effect(),
    )
}

/// Plays `desc` 20 blocks, fails insert 1 for `failed` blocks, recovers for 3; returns the
/// left channel and the insert's error count.
fn fault_cycle(desc: &SessionDesc, failing: &AtomicBool, failed: usize) -> (Vec<f32>, u64) {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).expect("send");
    handle.transport(TransportCommand::Play).expect("play");
    let mut signal = Vec::new();
    let mut run = |engine: &mut Engine, blocks: usize| {
        let mut out = Vec::new();
        play(engine, blocks, &mut out);
        for block in out.chunks(512) {
            signal.extend_from_slice(&block[..256]);
        }
    };
    run(&mut engine, 20);
    failing.store(true, Ordering::Relaxed);
    run(&mut engine, failed);
    let errors = meters.insert_errors(InsertId(1)).expect("insert meter");
    failing.store(false, Ordering::Relaxed);
    run(&mut engine, 3);
    drop(engine);
    handle.collect_garbage();
    (signal, errors)
}

/// Largest step between neighbouring samples from the last settled one on.
fn largest_step(signal: &[f32]) -> f32 {
    signal[20 * 256 - 1..]
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0f32, f32::max)
}

#[test]
fn a_failing_clip_chain_slot_falls_back_to_the_clip_and_back() {
    let failing = Arc::new(AtomicBool::new(false));
    let mut desc = dc_session(None);
    let track = desc.tracks.iter_mut().find(|t| t.id == A).expect("track");
    track.clip_chains.push(ClipChainDesc {
        clip: 0,
        inserts: vec![flaky_insert(&failing, 0)],
        bypassed: false,
        mix: 1.0,
        input_gain: 1.0,
        output_gain: 1.0,
        slot_lanes: Vec::new(),
    });
    let (signal, errors) = fault_cycle(&desc, &failing, 3);
    let level = signal[20 * 256 - 1];
    assert!((level - 0.25).abs() < 1e-6, "{level}");
    let block = |n: usize| &signal[n * 256..(n + 1) * 256];
    // The first failed block fades to silence, the next fades the clip back in, then it stays.
    assert_eq!(block(20)[255], 0.0);
    assert!((block(21)[255] - level).abs() < 1e-6);
    assert!(block(22).iter().all(|s| (s - level).abs() < 1e-6));
    assert_eq!(errors, 3);
    // Back to the working slot without a step.
    assert!(block(25).iter().all(|s| (s - level).abs() < 1e-6));
    let largest = largest_step(&signal);
    assert!(largest <= level / 96.0 + 1e-6, "step {largest}");
}

#[test]
fn a_failing_latent_insert_waits_for_its_delayed_input_before_fading_it_in() {
    // Longer than a block: the fallback's delay line needs two blocks to fill.
    const LATENT: usize = 300;
    let failing = Arc::new(AtomicBool::new(false));
    let desc = dc_session(Some(flaky_insert(&failing, LATENT)));
    let (signal, errors) = fault_cycle(&desc, &failing, 6);
    let level = signal[20 * 256 - 1];
    assert!((level - 0.25).abs() < 1e-6, "{level}");
    let block = |n: usize| &signal[n * 256..(n + 1) * 256];
    // Fade out, then silence while the delayed input is still the reset delay line.
    assert_eq!(block(20)[255], 0.0);
    assert!(block(21).iter().chain(block(22)).all(|s| *s == 0.0));
    // Once full, the delayed input fades in across one block and stays.
    assert!(block(23).windows(2).all(|w| w[1] >= w[0]));
    assert!((block(23)[255] - level).abs() < 1e-6);
    assert!(
        block(24)
            .iter()
            .chain(block(25))
            .all(|s| (s - level).abs() < 1e-6)
    );
    assert_eq!(errors, 6);
    // Recovered, the plug-in's (delayed) output plays.
    assert!(block(28).iter().all(|s| (s - level).abs() < 1e-6));
    // No jump from silence to the input anywhere.
    let largest = largest_step(&signal);
    assert!(largest <= level / 96.0 + 1e-6, "step {largest}");
}

/// Passes its input while working and reports 64 frames of latency; silences it and fails
/// while the switch is on. The work left is the engine's own.
struct ClaimsLatency {
    failing: Arc<AtomicBool>,
}

impl Processor for ClaimsLatency {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        if self.failing.load(Ordering::Relaxed) {
            ctx.main.clear();
            ProcessStatus::Error
        } else {
            ProcessStatus::Continue
        }
    }

    fn latency_frames(&self) -> u32 {
        64
    }
}

/// Cost of the faulted-slot fallback: `tracks` DC tracks, each with one 64-frame-latency
/// insert that works or keeps failing; nanoseconds per 256-frame block, best of five runs.
fn fallback_block_ns(tracks: u64, failing: bool) -> f64 {
    let switch = Arc::new(AtomicBool::new(failing));
    let mut desc = SessionDesc::with_master();
    for n in 0..tracks {
        let id = TrackId(100 + n);
        let failing = Arc::clone(&switch);
        let insert = InsertDesc::new(
            InsertId(1000 + n),
            Arc::new(move || {
                Box::new(ClaimsLatency {
                    failing: Arc::clone(&failing),
                })
            }),
            BusLayout::stereo_effect(),
        );
        let mut track = dc_session(Some(insert)).tracks.pop().expect("track");
        track.id = id;
        desc.tracks.push(track);
        desc.routes.push(RouteDesc::audio(id, MASTER));
    }
    let mut best = f64::MAX;
    for _ in 0..5 {
        let (mut engine, mut handle) = Engine::new(EngineConfig {
            max_block_frames: 256,
            ..EngineConfig::default()
        });
        let mut compiler = SessionCompiler::new();
        let plan = compiler
            .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
            .expect("compile");
        handle.send_session(&mut compiler, plan).expect("send");
        handle.transport(TransportCommand::Play).expect("play");
        let mut out = Vec::with_capacity(2 * 256 * 2100);
        play(&mut engine, 100, &mut out);
        out.clear();
        let started = std::time::Instant::now();
        play(&mut engine, 2000, &mut out);
        best = best.min(started.elapsed().as_secs_f64() * 1e9 / 2000.0);
        drop(engine);
        handle.collect_garbage();
    }
    best
}

#[test]
#[ignore = "measurement, run by hand with --release"]
#[allow(clippy::print_stdout, reason = "measurement output")]
fn fallback_cost_while_a_slot_keeps_failing() {
    for tracks in [1, 16] {
        let working = fallback_block_ns(tracks, false);
        let failing = fallback_block_ns(tracks, true);
        println!(
            "tracks {tracks}: working {working:.0} ns/block, failing {failing:.0} ns/block, failed slot {:.0} ns per slot and block (silencing, click guard, fallback)",
            (failing - working) / tracks as f64
        );
    }
}

#[test]
fn a_block_larger_than_the_output_is_a_dropout() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let shared = Arc::clone(handle.shared());
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &dc_session(None),
            &tempo(),
            &PlanConfig::for_engine(engine.config()),
        )
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    handle.transport(TransportCommand::Play).expect("play");
    let mut signal = Vec::new();
    play(&mut engine, 20, &mut signal);
    let level = signal[signal.len() - 257];
    assert!((level - 0.25).abs() < 1e-6, "{level}");

    // The device announces 512 frames but hands over room for 256: nothing is rendered, the
    // whole buffer ramps down, the transport stays, and the next block fades back in.
    let position = engine.transport().position();
    let mut out = AudioBuffer::new(2, 256);
    out.channel_mut(0).fill(9.0);
    engine.run_device_block(
        512,
        AudioView::empty(),
        out.view_mut(),
        StreamTime::default(),
    );
    assert!((out.channel(0)[0] - level * 255.0 / 256.0).abs() < 1e-6);
    assert_eq!(out.channel(0)[255], 0.0);
    assert_eq!(engine.transport().position(), position);
    assert_eq!(shared.dropouts.load(Ordering::Relaxed), 1);
    engine.run_device_block(
        256,
        AudioView::empty(),
        out.view_mut(),
        StreamTime::default(),
    );
    assert_eq!(out.channel(0)[0], 0.0);
    assert!((out.channel(0)[96] - level).abs() < 1e-6);
    drop(engine);
    handle.collect_garbage();
}

/// master ← {A (monitored or not), B (latent insert)}.
fn monitored(monitor: bool) -> SessionDesc {
    let mut desc = dc_session(None);
    for track in &mut desc.tracks {
        if track.id == A {
            track.monitor_uncompensated = monitor;
        }
    }
    let mut b = TrackDesc::new(B, TrackKind::Audio, "B");
    b.inserts.push(latent_insert(1, LATENCY));
    desc.tracks.push(b);
    desc.routes.push(RouteDesc::audio(B, MASTER));
    desc
}

/// Plays `desc` live from the start and returns the first frame of the left channel that is
/// not silent.
fn first_live_sound(desc: &SessionDesc) -> usize {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    handle.transport(TransportCommand::Play).expect("play");
    let mut out = Vec::new();
    play(&mut engine, 8, &mut out);
    drop(engine);
    handle.collect_garbage();
    out.chunks(512)
        .flat_map(|block| block[..256].iter().copied())
        .position(|s| s.abs() > 1e-4)
        .expect("sound")
}

/// [`monitored`] with track A monitoring a device input instead of carrying the flag, and the
/// user's reduced latency monitoring setting.
fn input_monitored(reduced_latency: bool) -> SessionDesc {
    let mut desc = monitored(false);
    desc.reduced_latency_monitoring = reduced_latency;
    for track in &mut desc.tracks {
        if track.id == A {
            track.input_monitor = Some(InputMonitor {
                left: 0,
                right: Some(1),
            });
        }
    }
    desc
}

/// 1.x: an export right after live monitoring
/// does not replay the last live monitor block. Track A monitors the device input through a
/// 128-frame insert and has no clip; the live engine plays loud input through it, then the same
/// compiler renders the session offline while the live engine still runs: every rendered sample
/// is silent.
#[test]
fn an_export_right_after_live_monitoring_does_not_replay_the_last_monitor_block() {
    let mut desc = SessionDesc::with_master();
    let mut a = TrackDesc::new(A, TrackKind::Audio, "A");
    a.inserts.push(latent_insert(1, 128));
    a.input_monitor = Some(InputMonitor {
        left: 0,
        right: Some(1),
    });
    desc.tracks.push(a);
    desc.routes.push(RouteDesc::audio(A, MASTER));

    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let compiler = {
        let mut compiler = SessionCompiler::new();
        let plan = compiler
            .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
            .expect("compile");
        handle.send_session(&mut compiler, plan).expect("send");
        compiler
    };
    handle.transport(TransportCommand::Play).expect("play");
    let mut input = AudioBuffer::new(2, 256);
    let mut output = AudioBuffer::new(2, 256);
    let mut heard = false;
    for b in 0..8usize {
        for ch in 0..2 {
            for (i, s) in input.channel_mut(ch).iter_mut().enumerate() {
                *s = 0.25 * (0.05 * (b * 256 + i) as f32).sin();
            }
        }
        engine.run_device_block(256, input.view(), output.view_mut(), StreamTime::default());
        heard |= output.channel(0).iter().any(|s| s.abs() > 1e-3);
    }
    assert!(heard, "the live input is monitored");

    let (out, latency) = render_with(&compiler, &desc, RenderTarget::Master, 256);
    assert_eq!(latency, 128);
    let leaked = out.iter().flatten().fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(
        leaked < 1e-6,
        "the export replays live input: level {leaked}"
    );
    drop(engine);
    handle.collect_garbage();
}

/// The Control Room is for the ears only: a monitor turned down in the live engine, its gain
/// still on the way, changes no bit of an export that runs beside it.
#[test]
fn a_moving_monitor_gain_never_reaches_an_export() {
    let desc = two_tracks(LATENCY);
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    let (untouched, _) = render_with(&compiler, &desc, RenderTarget::Master, 256);
    assert!(audible(&untouched));

    handle.transport(TransportCommand::Play).expect("play");
    let mut output = AudioBuffer::new(2, 64);
    let mut heard = [0.0f32; 2];
    for (peak, gain) in heard.iter_mut().zip([1.0, 0.25]) {
        let mut config = handle.shared().control_room.config();
        config.main.gain = gain;
        handle.set_control_room(config);
        // The last gain is still on its way (64 of 240 frames) when the export starts.
        let blocks = if gain < 1.0 { 1 } else { 40 };
        for _ in 0..blocks {
            engine.run_device_block(
                64,
                AudioView::empty(),
                output.view_mut(),
                StreamTime::default(),
            );
        }
        *peak = output.channel(0).iter().fold(0.0, |m, s| m.max(s.abs()));
    }
    assert!(heard[0] > 0.0 && heard[1] > 0.0, "the live mix is heard");
    let (beside, _) = render_with(&compiler, &desc, RenderTarget::Master, 256);
    for (a, b) in untouched.iter().flatten().zip(beside.iter().flatten()) {
        assert_eq!(a.to_bits(), b.to_bits());
    }
    drop(engine);
    handle.collect_garbage();
}

/// 1.x: compensation is skipped when the pass is live, the reduced
/// latency monitoring setting is on and the track is monitored live.
#[test]
fn an_input_monitored_track_follows_the_reduced_latency_setting() {
    // Offline the setting changes nothing.
    let (off, latency) = render(&input_monitored(false), RenderTarget::Master, 256);
    let (on, _) = render(&input_monitored(true), RenderTarget::Master, 256);
    assert_eq!(latency, LATENCY);
    assert!(on == off, "offline render must stay compensated");

    // Live, the monitored track is heard at once with the setting on (the default) and
    // LATENCY frames late with it off.
    assert!(SessionDesc::with_master().reduced_latency_monitoring);
    let early = first_live_sound(&input_monitored(true));
    let late = first_live_sound(&input_monitored(false));
    assert!(early < 64, "monitored sound at {early}");
    assert!(late >= LATENCY as usize, "compensated sound at {late}");

    // The setting off keeps a track carrying the flag compensated too.
    let mut flagged = monitored(true);
    flagged.reduced_latency_monitoring = false;
    let late = first_live_sound(&flagged);
    assert!(late >= LATENCY as usize, "compensated sound at {late}");
}

#[test]
fn a_monitored_track_skips_compensation_live_and_switches_without_a_click() {
    // Offline the flag changes nothing: the render is compensated either way.
    let (plain, latency) = render(&monitored(false), RenderTarget::Master, 256);
    let (flagged, _) = render(&monitored(true), RenderTarget::Master, 256);
    assert_eq!(latency, LATENCY);
    assert!(flagged == plain, "offline render must stay compensated");

    // Live: track A (a constant 0.25 once its clip has faded in) is the only sound. Compensated,
    // it reaches the output LATENCY frames after the transport starts; monitored, at once.
    let late = first_live_sound(&monitored(false));
    let early = first_live_sound(&monitored(true));
    assert!(late >= LATENCY as usize, "compensated sound at {late}");
    assert!(early < 64, "monitored sound at {early}");

    // Switching monitoring on and off while playing: the route cross-fades, no step larger
    // than the fade allows.
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let live = PlanConfig::for_engine(engine.config());
    let mut signal = Vec::new();
    let mut run =
        |engine: &mut Engine, handle: &mut hyperion_engine::EngineHandle, monitor: bool| {
            let plan = compiler
                .compile(&monitored(monitor), &tempo(), &live)
                .expect("compile");
            handle.send_session(&mut compiler, plan).expect("send");
            let mut out = Vec::new();
            play(engine, 20, &mut out);
            for block in out.chunks(512) {
                signal.extend_from_slice(&block[..256]);
            }
        };
    handle.transport(TransportCommand::Play).expect("play");
    run(&mut engine, &mut handle, false);
    // The last frame of the first run (20 blocks of 256).
    let steady = 20 * 256 - 1;
    run(&mut engine, &mut handle, true);
    run(&mut engine, &mut handle, false);
    let level = signal[steady];
    assert!((level - 0.25).abs() < 1e-6, "{level}");
    let largest = signal[steady..]
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0f32, f32::max);
    assert!(largest <= level / 64.0, "step {largest}");
    drop(engine);
    handle.collect_garbage();
}
