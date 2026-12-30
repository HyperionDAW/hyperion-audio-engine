//! Reference A/B through the running engine: B replaces the master at the monitor
//! outputs only while the transport rolls and moves with its own gain, an offline engine
//! refuses the reference and renders bit-identical audio, a reference at another rate is
//! refused before sending. Every block runs under the real-time guard.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    reason = "test code"
)]

use crate::support;

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView, ProcessMode};
use hyperion_engine::audition::AuditionSource;
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::reference::{ReferenceError, ReferenceListen, SetReferenceError};
use hyperion_engine::session::{
    ClipSource, MemoryClipSource, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, EngineHandle, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;
use support::{SR, clip, tempo};

const BLOCK: u32 = 256;
/// Level of the mix (a DC clip).
const MIX: f32 = 0.25;
/// Level of the reference.
const REFERENCE: f32 = 0.5;

fn session() -> SessionDesc {
    let mut buffer = AudioBuffer::new(2, 20 * 48_000);
    buffer.view_mut().fill(MIX);
    let source: Arc<dyn ClipSource> = Arc::new(MemoryClipSource::new(Arc::new(buffer), SR));
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "Clip");
    track.audio_clips.push(clip(0.0, 64.0, source));
    let mut desc = SessionDesc::with_master();
    desc.routes.push(RouteDesc::audio(track.id, TrackId(0)));
    desc.tracks.push(track);
    desc
}

fn reference(rate: f64) -> Arc<AuditionSource> {
    Arc::new(AuditionSource::new(vec![vec![REFERENCE; 10 * 48_000]; 2], rate).unwrap())
}

struct Rig {
    engine: Engine,
    handle: EngineHandle,
    _compiler: SessionCompiler,
}

impl Rig {
    fn new(mode: ProcessMode) -> Self {
        let (engine, mut handle) = Engine::new(EngineConfig {
            sample_rate: SR,
            max_block_frames: BLOCK,
            mode,
            ..EngineConfig::default()
        });
        let mut compiler = SessionCompiler::new();
        let plan = compiler
            .compile(
                &session(),
                &tempo(),
                &PlanConfig::for_engine(engine.config()),
            )
            .expect("compile");
        handle.send_session(&mut compiler, plan).expect("send");
        handle.transport(TransportCommand::Play).unwrap();
        Self {
            engine,
            handle,
            _compiler: compiler,
        }
    }

    /// Runs `blocks` blocks; the last frame of the left output.
    fn run(&mut self, blocks: usize) -> f32 {
        let mut out = AudioBuffer::new(2, BLOCK as usize);
        for _ in 0..blocks {
            assert_rt_safe(|| {
                self.engine.run_device_block(
                    BLOCK,
                    AudioView::empty(),
                    out.view_mut(),
                    StreamTime::default(),
                );
            });
        }
        out.channel(0).last().copied().unwrap_or(0.0)
    }

    /// Every left output sample of `blocks` blocks.
    fn render(&mut self, blocks: usize) -> Vec<f32> {
        let mut all = Vec::new();
        let mut out = AudioBuffer::new(2, BLOCK as usize);
        for _ in 0..blocks {
            self.engine.run_device_block(
                BLOCK,
                AudioView::empty(),
                out.view_mut(),
                StreamTime::default(),
            );
            all.extend_from_slice(out.channel(0));
        }
        all
    }
}

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 1.0e-4
}

#[test]
fn b_replaces_the_mix_at_the_monitor_outputs_only_while_rolling() {
    let mut rig = Rig::new(ProcessMode::Realtime);
    assert!(near(rig.run(20), MIX));
    rig.handle.set_reference(Some(reference(SR))).unwrap();
    let shared = Arc::clone(rig.handle.shared());
    // Loaded, still on A.
    assert!(near(rig.run(20), MIX));
    assert!(shared.reference.loaded());
    shared.reference.set_listen(ReferenceListen::Reference);
    assert!(near(rig.run(20), REFERENCE));
    let peak = shared.reference.take_peak();
    assert!(near(peak[0], REFERENCE), "{peak:?}");
    // The match gain moves the reference only.
    shared.reference.set_gain_db(-6.020_6);
    assert!(near(rig.run(40), REFERENCE * 0.5));
    // Stop: B is silent, no tail.
    rig.handle.transport(TransportCommand::Stop).unwrap();
    assert_eq!(rig.run(4), 0.0);
    // Removed: the mix is back even with B selected.
    rig.handle.transport(TransportCommand::Play).unwrap();
    rig.handle.set_reference(None).unwrap();
    assert!(near(rig.run(20), MIX));
    assert!(!shared.reference.loaded());
}

#[test]
fn an_offline_engine_refuses_the_reference_and_renders_the_same_audio() {
    let mut plain = Rig::new(ProcessMode::Offline);
    let expected = plain.render(40);
    let mut with = Rig::new(ProcessMode::Offline);
    with.handle.set_reference(Some(reference(SR))).unwrap();
    with.handle
        .shared()
        .reference
        .set_listen(ReferenceListen::Reference);
    let rendered = with.render(40);
    assert!(!with.handle.shared().reference.loaded());
    assert!(
        expected
            .iter()
            .zip(&rendered)
            .all(|(a, b)| a.to_bits() == b.to_bits())
    );
    assert!(near(*rendered.last().unwrap(), MIX));
}

#[test]
fn a_reference_at_another_rate_is_refused_before_sending() {
    let mut rig = Rig::new(ProcessMode::Realtime);
    let error = rig
        .handle
        .set_reference(Some(reference(44_100.0)))
        .unwrap_err();
    assert!(matches!(
        error,
        SetReferenceError::Refused(ReferenceError::RateMismatch { .. })
    ));
    rig.handle
        .shared()
        .reference
        .set_listen(ReferenceListen::Reference);
    assert!(near(rig.run(20), MIX));
    assert!(!rig.handle.shared().reference.loaded());
}
