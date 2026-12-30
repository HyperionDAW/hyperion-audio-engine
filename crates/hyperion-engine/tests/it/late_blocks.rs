//! Late blocks: a block whose processing takes longer than its real-time budget
//! counts as an overrun in [`EngineShared::overruns`] and in the telemetry, where the
//! application reads its xrun and dropout counters too.
//!
//! [`EngineShared::overruns`]: hyperion_engine::engine::EngineShared::overruns
#![allow(clippy::expect_used, reason = "test code")]

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use hyperion_audio_io::StreamTime;
use hyperion_core::{
    AudioBuffer, AudioView, BusLayout, PrepareInfo, ProcessContext, ProcessStatus, Processor,
    ProcessorError,
};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::session::{IdleSkip, InsertDesc, InsertId, InsertSource, SessionDesc};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, SessionCompiler};

use crate::support;

const BLOCK: u32 = 256;

/// Spins for the given time every block: a deliberately slow node.
struct Slow(Duration);

impl Processor for Slow {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, _ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let started = Instant::now();
        while started.elapsed() < self.0 {
            std::hint::spin_loop();
        }
        ProcessStatus::Continue
    }
}

/// Two audio tracks; with `spin`, a slow node on the first.
fn session(spin: Option<Duration>) -> SessionDesc {
    let mut desc = support::session(2, 0);
    if let Some(spin) = spin
        && let Some(track) = desc.tracks.iter_mut().find(|t| t.id.0 == 10)
    {
        track.inserts.push(InsertDesc {
            id: InsertId(77),
            source: InsertSource::Factory(Arc::new(move || Box::new(Slow(spin)))),
            layout: BusLayout::stereo_effect(),
            bypass: false,
            param_lanes: Vec::new(),
            mix: 1.0,
            midi_channel: 0,
            midi_out: false,
            idle: IdleSkip::NEVER,
        });
    }
    desc
}

#[test]
fn a_slow_node_counts_every_late_block_where_the_faults_are_read() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    let budget = Duration::from_secs_f64(f64::from(BLOCK) / engine.config().sample_rate);
    let mut compiler = SessionCompiler::new();
    let config = PlanConfig::for_engine(engine.config());
    let mut buffer = AudioBuffer::new(2, BLOCK as usize);
    let mut run = |engine: &mut Engine, blocks: usize| {
        for _ in 0..blocks {
            engine.run_device_block(
                BLOCK,
                AudioView::empty(),
                buffer.view_mut(),
                StreamTime::default(),
            );
        }
    };
    let slow = compiler
        .compile(&session(Some(budget * 3 / 2)), &support::tempo(), &config)
        .expect("compile");
    handle.send_session(&mut compiler, slow).expect("send");
    handle.transport(TransportCommand::Play).expect("play");
    run(&mut engine, 12);
    let late = handle.shared().overruns.load(Ordering::Relaxed);
    assert_eq!(late, 12, "every block of the slow node is late");
    let mut telemetry = 0;
    handle.drain_telemetry(|t| telemetry = telemetry.max(t.overruns));
    assert_eq!(telemetry, 12, "the telemetry carries the late blocks");
    // Device faults stay apart: no xrun, no dropout.
    assert_eq!(handle.shared().xruns.load(Ordering::Relaxed), 0);
    assert_eq!(handle.shared().dropouts.load(Ordering::Relaxed), 0);
    assert!(handle.shared().load.load(Ordering::Relaxed) > 1.0);

    // A fast plan adds no late block.
    let fast = compiler
        .compile(&session(None), &support::tempo(), &config)
        .expect("compile");
    handle.send_session(&mut compiler, fast).expect("send");
    run(&mut engine, 2);
    let settled = handle.shared().overruns.load(Ordering::Relaxed);
    run(&mut engine, 40);
    // A busy shared machine may delay a block now and then; a slow node would add 40.
    assert!(handle.shared().overruns.load(Ordering::Relaxed) <= settled + 2);
    assert!(settled <= 14, "{settled}");
}
