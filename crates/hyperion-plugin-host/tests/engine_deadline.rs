//! End-to-end deadline test: a sandboxed fixture plugin as an insert of a
//! live engine session, driven with real host times.
//!
//! The engine gives every callback one absolute deadline (`TransportInfo::deadline_ns`, 70 % of
//! the period). The CLAP Crash fixture in `stall` mode plays its input at 0.5 and sleeps 25 ms in
//! its 8th `process` call, longer than the 15 ms budget of a 1024-frame callback at 48 kHz. The
//! callback must come back by the deadline, not after the stall; the engine then fades the missed
//! block out (`MissPolicy::Silence`, counted as an insert error) or the node plays its dry input
//! (`MissPolicy::DryForEffects`), and the next blocks recover. Only our own fixture plugins
//! are loaded.
#![cfg(all(windows, feature = "sandbox"))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "test code: small sizes"
)]

hyperion_testkit::install_rt_guard!();

use std::sync::Arc;
use std::time::{Duration, Instant};

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView, TimeSignature};
use hyperion_engine::clip::AudioClipParams;
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::session::{
    AudioClipDesc, InsertDesc, InsertId, InsertInstance, MemoryClipSource, RouteDesc, SessionDesc,
    TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, SessionCompiler, TempoMap};
use hyperion_plugin_host::load_limits::LoadLimits;
use hyperion_plugin_host::sandbox::{MissPolicy, SandboxConfig, SandboxedFormat};
use hyperion_plugin_host::{
    ClapFormat, InstantiateConfig, PluginFormat, PluginFormatKind, PluginInstance,
};
use hyperion_rt::clock::HostTime;

const RATE: f64 = 48_000.0;
/// One callback: 21.3 ms at 48 kHz, so the engine's deadline is about 15 ms after its start.
const PERIOD: u32 = 1024;
const TRACK: TrackId = TrackId(1);
/// A track without a plug-in, alone on the right channel.
const OTHER_TRACK: TrackId = TrackId(2);
const OTHER_LEVEL: f32 = 0.25;
const INSERT: InsertId = InsertId(1);
const CRASH: &str = "HyperION Test CLAP Crash";
/// The fixture's `STALL_GAIN`, `STALL_CALL` and `STALL_MS`.
const WET: f32 = 0.5;
const STALL_CALL: usize = 8;
const STALL: Duration = Duration::from_millis(25);
/// The engine's fade after a failed insert and into the first good block (legacy: 96).
const FADE: usize = hyperion_engine::engine::RECOVERY_FADE_FRAMES;

#[path = "common/examples.rs"]
#[allow(dead_code, reason = "shared helpers; each test crate uses a subset")]
mod examples;

/// The stalling fixture's sandbox.
fn stall_config(policy: MissPolicy) -> SandboxConfig {
    let mut config = SandboxConfig::new(examples::executable("sandbox_worker"));
    // A per-node budget of 50 periods: only the engine's absolute deadline can bound the wait.
    config.deadline_fraction = 50.0;
    config.hang_timeout = Duration::from_secs(2);
    config.miss_policy = policy;
    config
        .env
        .push(("HYPERION_TEST_CLAP_CRASH".into(), "stall".into()));
    config
}

fn sandboxed_crash(config: SandboxConfig) -> PluginInstance {
    let module = examples::library("hyperion_test_clap");
    let descriptor = ClapFormat::new()
        .scan(&module)
        .unwrap()
        .into_iter()
        .find(|d| d.name == CRASH)
        .unwrap();
    SandboxedFormat::new(PluginFormatKind::Clap, config)
        .instantiate(&descriptor, &InstantiateConfig::new(RATE, PERIOD))
        .unwrap()
}

/// An audio track with a 10 s clip of constant `levels` (left, right).
fn dc_track(id: TrackId, name: &str, levels: [f32; 2]) -> TrackDesc {
    let tempo = TempoMap::constant(RATE, 120.0, TimeSignature::COMMON);
    let frames = 10 * RATE as usize;
    let mut dc = AudioBuffer::new(2, frames);
    for (ch, level) in levels.into_iter().enumerate() {
        dc.channel_mut(ch).fill(level);
    }
    let mut track = TrackDesc::new(id, TrackKind::Audio, name);
    track.audio_clips.push(AudioClipDesc {
        params: AudioClipParams {
            start_beat: 0.0,
            length_beats: tempo.samples_to_beats(frames as i64),
            ..AudioClipParams::default()
        },
        source: Arc::new(MemoryClipSource::new(Arc::new(dc), RATE)),
    });
    track
}

/// master ← audio track (1.0 on the left only, the sandboxed insert) and a second track
/// ([`OTHER_LEVEL`] on the right only, no insert).
fn session(insert: InsertDesc) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut track = dc_track(TRACK, "Sandboxed", [1.0, 0.0]);
    track.inserts.push(insert);
    desc.tracks.push(track);
    desc.tracks
        .push(dc_track(OTHER_TRACK, "Other", [0.0, OTHER_LEVEL]));
    for id in [TRACK, OTHER_TRACK] {
        desc.routes.push(RouteDesc::audio(id, TrackId(0)));
    }
    desc
}

/// One rendered callback: its channels and how long `run_device_block` took.
struct Block {
    /// The track with the sandboxed insert.
    left: Vec<f32>,
    /// The other track.
    right: Vec<f32>,
    took: Duration,
}

/// Plays the session in real time (one callback per period, real host times) for `count`
/// callbacks. Returns the blocks and the insert's error count.
fn play(config: SandboxConfig, count: usize) -> (Vec<Block>, u64) {
    let PluginInstance {
        processor,
        mut controller,
    } = sandboxed_crash(config);
    let layout = controller.descriptor().layout.clone();
    let handle = InsertInstance::new(processor);
    let desc = session(InsertDesc::with_instance(INSERT, handle, layout));

    let (mut engine, mut control) = Engine::new(EngineConfig {
        max_block_frames: PERIOD,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let tempo = TempoMap::constant(RATE, 120.0, TimeSignature::COMMON);
    let plan = compiler
        .compile(&desc, &tempo, &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    let meters = plan.meters();
    control.send_session(&mut compiler, plan).expect("send");
    control.transport(TransportCommand::Play).expect("play");

    let period = Duration::from_secs_f64(f64::from(PERIOD) / RATE);
    let mut buffer = AudioBuffer::new(2, PERIOD as usize);
    let mut blocks = Vec::with_capacity(count);
    let mut next = Instant::now();
    for index in 0..count {
        // Real-time pacing: a device asks for the next block one period after the last one.
        if let Some(wait) = next.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        next = Instant::now() + period;
        let start = Instant::now();
        engine.run_device_block(
            PERIOD,
            AudioView::empty(),
            buffer.view_mut(),
            StreamTime {
                sample_position: index as u64 * u64::from(PERIOD),
                host_time_ns: HostTime::now().as_nanos(),
                discontinuity: false,
            },
        );
        blocks.push(Block {
            left: buffer.channel(0).to_vec(),
            right: buffer.channel(1).to_vec(),
            took: start.elapsed(),
        });
        controller.idle();
    }
    let errors = meters.insert_errors(INSERT).unwrap();
    assert!(!controller.is_crashed(), "a stall that ends is no crash");
    controller.poison();
    drop(engine);
    control.collect_garbage();
    (blocks, errors)
}

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-4
}

/// The stalled block costs the callback only up to the engine's deadline; the engine fades the
/// failed insert out, counts it, may pass the input through while the sandbox stays busy, and
/// returns to the plugin without a step when it answers again.
#[test]
fn missed_deadline_fades_out_and_recovers_in_the_engine() {
    let (blocks, errors) = play(stall_config(MissPolicy::Silence), STALL_CALL + 6);
    let stalled = &blocks[STALL_CALL - 1];
    assert!(
        stalled.took < STALL,
        "bounded by the deadline: {:?}",
        stalled.took
    );
    for (i, block) in blocks[1..STALL_CALL - 1].iter().enumerate() {
        assert!(
            block.left.iter().all(|&s| near(s, WET)),
            "block {} plays the plugin",
            i + 1
        );
    }
    // From the insert's last sample to silence over the fade, then silent.
    assert!(near(stalled.left[0], WET) || stalled.left[0] < WET);
    assert!(stalled.left[FADE..].iter().all(|&s| s == 0.0), "faded out");
    assert!(
        stalled.left.windows(2).all(|w| w[1] <= w[0] + 1e-6),
        "no step up while fading"
    );
    assert!(errors >= 1, "counted as an insert error");
    // The sandbox answers again and the plugin plays.
    let last = blocks.last().unwrap();
    assert!(last.left.iter().all(|&s| near(s, WET)), "recovered");
    // The sandbox may still be busy in the next block (the stall is longer than a period). Since
    // the 1.x faulted-slot pass-through, a 2nd failed block of an effect
    // slot plays its delayed input, faded in across the block; the first good block then crosses
    // back to the plugin across the whole block. Either path must be free of steps.
    let after = &blocks[STALL_CALL..];
    let good_at = after
        .iter()
        .position(|b| near(*b.left.last().unwrap(), WET))
        .expect("a block after the stall plays the plugin again");
    let (failed, first_good) = (&after[..good_at], &after[good_at]);
    if failed.is_empty() {
        // The next block already works: it fades in from silence.
        assert!(first_good.left[0] < WET, "fades in");
        assert!(first_good.left[FADE..].iter().all(|&s| near(s, WET)));
    } else {
        assert!(
            failed.iter().any(|b| b.left.iter().any(|&s| s > WET + 0.1)),
            "a failed block after the stall plays the input"
        );
        let max_step = 2.0 / PERIOD as f32 + 1e-4;
        let samples: Vec<f32> = failed
            .iter()
            .chain(std::iter::once(first_good))
            .flat_map(|b| b.left.iter().copied())
            .collect();
        assert!(
            samples.windows(2).all(|w| (w[1] - w[0]).abs() <= max_step),
            "no step while falling back and crossing back"
        );
        let from = *failed.last().unwrap().left.last().unwrap();
        let monotonic = if from >= WET {
            first_good.left.windows(2).all(|w| w[1] <= w[0] + 1e-6)
        } else {
            first_good.left.windows(2).all(|w| w[1] + 1e-6 >= w[0])
        };
        assert!(
            monotonic,
            "the first good block moves from {from} to the plugin"
        );
    }
}

/// With the dry fallback, the missed block plays the effect's input instead (declicked by the
/// node) and the engine sees no error.
#[test]
fn missed_deadline_plays_the_dry_input_with_dry_fallback() {
    let (blocks, errors) = play(stall_config(MissPolicy::DryForEffects), STALL_CALL + 6);
    let stalled = &blocks[STALL_CALL - 1];
    assert!(
        stalled.took < STALL,
        "bounded by the deadline: {:?}",
        stalled.took
    );
    assert_eq!(errors, 0);
    assert!(
        stalled.left.iter().any(|&s| s > WET + 0.1),
        "the dry input (1.0) is heard"
    );
    assert!(
        stalled
            .left
            .iter()
            .all(|&s| (WET - 1e-4..=1.0 + 1e-4).contains(&s)),
        "between wet and dry, never silent"
    );
    assert!(blocks.last().unwrap().left.iter().all(|&s| near(s, WET)));
}

/// A plug-in that still loads (its audio call blocks for 3 s, longer than the 2 s hang
/// limit) holds up neither the callback nor the other tracks, and plays when it is ready.
#[test]
fn a_loading_plugin_stalls_only_its_own_track() {
    let stall = Duration::from_secs(3);
    let mut config = stall_config(MissPolicy::Silence);
    config.load_limits = Some(LoadLimits::default());
    config.env.push((
        "HYPERION_TEST_CLAP_STALL_MS".into(),
        stall.as_millis().to_string().into(),
    ));
    // The stall, then a second for the plug-in to play again.
    let period = f64::from(PERIOD) / RATE;
    let count = STALL_CALL + ((stall.as_secs_f64() + 1.0) / period) as usize;
    let (blocks, errors) = play(config, count);
    assert!(errors >= 1, "the stalled blocks count as insert errors");
    let slowest = blocks.iter().map(|b| b.took).max().unwrap();
    assert!(
        slowest < Duration::from_millis(500),
        "no callback waits for the plug-in: {slowest:?}"
    );
    // Block 0 may fade in.
    for (i, block) in blocks.iter().enumerate().skip(1) {
        assert!(
            block.right.iter().all(|&s| near(s, OTHER_LEVEL)),
            "block {i}: the other track plays on"
        );
    }
    let wet = |b: &Block| b.left.iter().all(|&s| near(s, WET));
    let silent_or_through = &blocks[STALL_CALL..STALL_CALL + 100];
    assert!(
        silent_or_through.iter().all(|b| !wet(b)),
        "the plug-in stalls for seconds"
    );
    assert!(wet(blocks.last().unwrap()), "and plays when it is ready");
}
