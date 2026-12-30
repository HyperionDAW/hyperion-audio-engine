//! Stem export and track freeze: render targets against equivalent plain mixes.
#![allow(
    clippy::float_cmp,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "test helpers; signals compare exact renders"
)]

use crate::support;

use std::sync::Arc;

use hyperion_core::{AudioBuffer, BusLayout, ProcessMode};
use hyperion_engine::plan::{PlanConfig, TargetError};
use hyperion_engine::render::{
    RenderOptions, RenderProgress, RenderTail, render_offline, render_offline_with_tail,
};
use hyperion_engine::session::{
    FrozenTrack, InsertDesc, InsertId, MemoryClipSource, RouteDesc, SendPoint, SessionDesc,
    TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::{RenderTarget, SessionCompiler};
use support::{Offset, SR, clip, source, tempo};

const FRAMES: i64 = 96_000;
const MASTER: TrackId = TrackId(0);
const BUS: TrackId = TrackId(1);
const AUX: TrackId = TrackId(2);
const A: TrackId = TrackId(10);
const B: TrackId = TrackId(11);
const C: TrackId = TrackId(12);

/// master ← bus ← {A (insert), C}; master ← B; master ← aux ← C (pre send).
fn base() -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    if let Some(master) = desc.tracks.first_mut() {
        master.volume = 0.8;
    }
    let mut bus = TrackDesc::new(BUS, TrackKind::Bus, "Bus");
    bus.volume = 0.6;
    bus.pan = -0.2;
    desc.tracks.push(bus);
    desc.tracks.push(TrackDesc::new(AUX, TrackKind::Aux, "Aux"));
    let mut a = TrackDesc::new(A, TrackKind::Audio, "A");
    a.volume = 0.7;
    a.pan = 0.3;
    a.audio_clips
        .push(clip(0.0, 3.0, source(150_000, 48_000.0, 1)));
    a.inserts.push(InsertDesc::new(
        InsertId(1),
        Arc::new(|| Box::new(Offset(0.05))),
        BusLayout::stereo_effect(),
    ));
    desc.tracks.push(a);
    let mut b = TrackDesc::new(B, TrackKind::Audio, "B");
    b.audio_clips
        .push(clip(0.5, 3.0, source(150_000, 44_100.0, 2)));
    desc.tracks.push(b);
    let mut c = TrackDesc::new(C, TrackKind::Audio, "C");
    c.volume = 0.9;
    c.audio_clips
        .push(clip(1.0, 2.5, source(150_000, 48_000.0, 3)));
    desc.tracks.push(c);
    desc.routes.extend([
        RouteDesc::audio(BUS, MASTER),
        RouteDesc::audio(AUX, MASTER),
        RouteDesc::audio(A, BUS),
        RouteDesc::audio(B, MASTER),
        RouteDesc::audio(C, BUS),
        RouteDesc {
            point: SendPoint::Pre,
            gain: 0.5,
            ..RouteDesc::audio(C, AUX)
        },
    ]);
    desc
}

fn track(desc: &mut SessionDesc, id: TrackId) -> &mut TrackDesc {
    desc.tracks
        .iter_mut()
        .find(|t| t.id == id)
        .expect("track in session")
}

fn config() -> PlanConfig {
    PlanConfig {
        sample_rate: SR,
        max_block_frames: 512,
        mode: ProcessMode::Offline,
    }
}

/// Renders `desc` (stereo, per channel) with `target` and `master_gain`.
fn render(desc: &SessionDesc, target: RenderTarget, master_gain: f32) -> [Vec<f32>; 2] {
    let mut plan = SessionCompiler::new()
        .compile(desc, &tempo(), &config())
        .expect("compile");
    plan.set_render_target(target).expect("target");
    let options = RenderOptions {
        start: 0,
        end: FRAMES,
        block_frames: 300,
        master_gain,
        ..RenderOptions::default()
    };
    let mut out = [Vec::new(), Vec::new()];
    render_offline(plan, &options, &RenderProgress::new(), |block| {
        for (ch, samples) in out.iter_mut().enumerate() {
            samples.extend_from_slice(block.channel(ch));
        }
        Ok::<(), ()>(())
    })
    .expect("render");
    out
}

fn is_silent(signal: &[Vec<f32>; 2]) -> bool {
    signal.iter().flatten().all(|s| *s == 0.0)
}

#[test]
fn track_stem_equals_the_mix_with_the_other_sources_muted() {
    let desc = base();
    let stem = render(&desc, RenderTarget::Stem(A), 0.5);
    let mut muted = base();
    track(&mut muted, B).mute = true;
    track(&mut muted, C).mute = true;
    let expected = render(&muted, RenderTarget::Master, 0.5);
    assert!(!is_silent(&stem));
    assert_eq!(stem, expected);
    // Solo elsewhere does not change a stem.
    let mut soloed = base();
    track(&mut soloed, B).solo = true;
    assert_eq!(render(&soloed, RenderTarget::Stem(A), 0.5), expected);
}

#[test]
fn bus_stem_is_the_bus_output_before_the_master() {
    let desc = base();
    let stem = render(&desc, RenderTarget::Stem(BUS), 0.25);
    // Same bus output through a unity master with everything else silent.
    let mut plain = base();
    track(&mut plain, MASTER).volume = 1.0;
    track(&mut plain, B).mute = true;
    track(&mut plain, AUX).mute = true;
    let expected = render(&plain, RenderTarget::Master, 1.0);
    assert!(!is_silent(&stem));
    assert_eq!(stem, expected);
}

#[test]
fn freeze_renders_the_pre_fader_signal_ignoring_mute() {
    let mut desc = base();
    track(&mut desc, A).mute = true;
    let frozen = render(&desc, RenderTarget::Freeze(A), 0.25);
    // A alone, unity fader, straight into a unity master.
    let mut plain = base();
    let a = track(&mut plain, A);
    a.volume = 1.0;
    a.pan = 0.0;
    track(&mut plain, MASTER).volume = 1.0;
    track(&mut plain, B).mute = true;
    track(&mut plain, BUS).mute = true;
    track(&mut plain, AUX).mute = true;
    plain.routes.retain(|r| r.source != A);
    plain.routes.push(RouteDesc::audio(A, MASTER));
    let expected = render(&plain, RenderTarget::Master, 1.0);
    assert!(!is_silent(&frozen));
    assert_eq!(frozen, expected);
}

#[test]
fn frozen_track_plays_back_like_the_live_track() {
    let desc = base();
    let live = render(&desc, RenderTarget::Master, 1.0);
    let [left, right] = render(&desc, RenderTarget::Freeze(A), 1.0);
    let mut buffer = AudioBuffer::new(2, left.len());
    buffer.channel_mut(0).copy_from_slice(&left);
    buffer.channel_mut(1).copy_from_slice(&right);
    let rendered = Arc::new(MemoryClipSource::new(Arc::new(buffer), SR));
    let mut frozen = base();
    assert!(frozen.set_frozen(A, Some(FrozenTrack { source: rendered })));
    assert!(!frozen.set_frozen(TrackId(99), None));
    // The content stays on the track: unfreezing is clearing the field.
    assert_eq!(track(&mut frozen, A).inserts.len(), 1);
    assert_eq!(track(&mut frozen, A).audio_clips.len(), 1);
    assert!((track(&mut frozen, A).content_end_beats() - 3.0).abs() < 1e-12);
    let played = render(&frozen, RenderTarget::Master, 1.0);
    let worst = live
        .iter()
        .flatten()
        .zip(played.iter().flatten())
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f32, f32::max);
    assert!(worst < 1e-6, "frozen playback differs by {worst}");
}

#[test]
fn an_unfrozen_track_plays_live_again() {
    let live = render(&base(), RenderTarget::Master, 1.0);
    let mut desc = base();
    // A render that is plainly not the track: silence.
    let silence = Arc::new(MemoryClipSource::new(
        Arc::new(AudioBuffer::new(2, FRAMES as usize)),
        SR,
    ));
    assert!(desc.set_frozen(A, Some(FrozenTrack { source: silence })));
    let frozen = render(&desc, RenderTarget::Master, 1.0);
    assert_ne!(frozen, live);
    assert!(desc.set_frozen(A, None));
    assert_eq!(render(&desc, RenderTarget::Master, 1.0), live);
}

#[test]
fn a_freeze_leaves_out_what_other_tracks_route_into_the_track() {
    let alone = render(&base(), RenderTarget::Freeze(A), 1.0);
    let mut fed = base();
    fed.routes.push(RouteDesc::audio(B, A));
    assert_eq!(render(&fed, RenderTarget::Freeze(A), 1.0), alone);
    // The bus still comes with what feeds it.
    assert!(!is_silent(&render(&base(), RenderTarget::Freeze(BUS), 1.0)));
}

#[test]
fn a_freeze_render_runs_until_the_track_has_died_away() {
    let block = 300u64;
    let run = |tail: RenderTail| {
        let mut plan = SessionCompiler::new()
            .compile(&base(), &tempo(), &config())
            .expect("compile");
        plan.set_render_target(RenderTarget::Freeze(B))
            .expect("target");
        // The range ends in the middle of B's clip (beats 0.5 to 3.5, 84 000 frames).
        let options = RenderOptions {
            start: 0,
            end: 48_000,
            block_frames: 300,
            ..RenderOptions::default()
        };
        let mut frames = 0u64;
        let progress = RenderProgress::new();
        let (stats, plan) = render_offline_with_tail(plan, &options, &tail, &progress, |b| {
            frames += b.frames() as u64;
            Ok::<(), ()>(())
        });
        let stats = stats.expect("render");
        assert!(plan.is_some());
        assert_eq!(stats.frames, frames);
        assert!((progress.fraction() - 1.0).abs() < 1e-12);
        frames
    };
    // The clip plays out, then 4 800 quiet frames: whole blocks, so within two blocks.
    let quiet = run(RenderTail {
        threshold: 1.0e-4,
        quiet_frames: 4_800,
        max_frames: 480_000,
    });
    assert!(quiet + 2 * block >= 84_000 + 4_800, "{quiet}");
    assert!(quiet <= 84_000 + 4_800 + 2 * block, "{quiet}");
    // The cap wins while the clip still sounds.
    let capped = run(RenderTail {
        threshold: 1.0e-4,
        quiet_frames: 4_800,
        max_frames: 6_000,
    });
    assert_eq!(capped, 54_000);
    assert_eq!(RenderTail::freeze(48_000.0).quiet_frames, 96_000);
    assert_eq!(RenderTail::freeze(48_000.0).max_frames, 1_440_000);
}

#[test]
fn unknown_render_target_is_rejected() {
    let mut plan = SessionCompiler::new()
        .compile(&base(), &tempo(), &config())
        .expect("compile");
    assert_eq!(
        plan.set_render_target(RenderTarget::Stem(TrackId(99))),
        Err(TargetError::UnknownTrack(TrackId(99)))
    );
    assert!(!plan.bypasses_master());
    plan.set_render_target(RenderTarget::Freeze(C))
        .expect("freeze");
    assert!(plan.bypasses_master());
    plan.set_render_target(RenderTarget::Master)
        .expect("master");
    assert!(!plan.bypasses_master());
}

/// An insert that counts its blocks and burns `work` rounds of arithmetic on each one, like a
/// heavy effect, then passes the audio on unchanged.
struct Heavy {
    blocks: Arc<std::sync::atomic::AtomicU64>,
    work: u32,
}

impl hyperion_core::Processor for Heavy {
    fn prepare(
        &mut self,
        _info: &hyperion_core::PrepareInfo,
    ) -> Result<(), hyperion_core::ProcessorError> {
        Ok(())
    }

    fn process(
        &mut self,
        ctx: &mut hyperion_core::ProcessContext<'_, '_>,
    ) -> hyperion_core::ProcessStatus {
        self.blocks
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut x = 1.0f32;
        for i in 0..self.work {
            x = (x * 1.000_001 + i as f32 * 1e-9).sin();
        }
        std::hint::black_box(x);
        let _ = ctx;
        hyperion_core::ProcessStatus::Continue
    }
}

/// [`base`] with three [`Heavy`] inserts after track A's own insert.
fn heavy(blocks: &Arc<std::sync::atomic::AtomicU64>, work: u32) -> SessionDesc {
    let mut desc = base();
    for id in 2..5 {
        let blocks = Arc::clone(blocks);
        track(&mut desc, A).inserts.push(InsertDesc::new(
            InsertId(id),
            Arc::new(move || {
                Box::new(Heavy {
                    blocks: Arc::clone(&blocks),
                    work,
                })
            }),
            BusLayout::stereo_effect(),
        ));
    }
    desc
}

/// `desc` with track A frozen to its own freeze render.
fn frozen_heavy(desc: &SessionDesc) -> SessionDesc {
    let [left, right] = render(desc, RenderTarget::Freeze(A), 1.0);
    let mut buffer = AudioBuffer::new(2, left.len());
    buffer.channel_mut(0).copy_from_slice(&left);
    buffer.channel_mut(1).copy_from_slice(&right);
    let mut frozen = desc.clone();
    assert!(frozen.set_frozen(
        A,
        Some(FrozenTrack {
            source: Arc::new(MemoryClipSource::new(Arc::new(buffer), SR)),
        })
    ));
    frozen
}

/// 1.x freeze probe ("freeze: CPU saved, audio match"): a frozen
/// track runs none of its inserts while it plays its render, and sounds as it did live.
#[test]
fn a_frozen_track_runs_none_of_its_inserts_and_sounds_the_same() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let blocks = Arc::new(AtomicU64::new(0));
    let desc = heavy(&blocks, 0);
    let live = render(&desc, RenderTarget::Master, 1.0);
    // Three inserts, one call per block of 300 frames over 96 000 frames.
    assert_eq!(blocks.load(Ordering::Relaxed), 3 * 320);
    let frozen = frozen_heavy(&desc);
    blocks.store(0, Ordering::Relaxed);
    let played = render(&frozen, RenderTarget::Master, 1.0);
    assert_eq!(
        blocks.load(Ordering::Relaxed),
        0,
        "a frozen track ran its inserts"
    );
    let worst = live
        .iter()
        .flatten()
        .zip(played.iter().flatten())
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f32, f32::max);
    assert!(worst < 1e-6, "frozen playback differs by {worst}");
}

/// The CPU a freeze saves ("Freeze CPU < 0.5x live", and
/// "frozen block < 0.5 budget"): the same session rendered with the heavy track live and
/// frozen, timed and reported; then on the audio thread a frozen block costs less than half a
/// live one, and every frozen block after a seek stays under half the block budget (asserted).
#[test]
#[ignore = "perf: block time with a heavy track live and frozen (asserted on the audio thread)"]
#[allow(clippy::print_stderr, reason = "perf report")]
fn perf_freeze_cpu_saved() {
    let blocks = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let desc = heavy(&blocks, 20_000);
    let frozen = frozen_heavy(&desc);
    let time = |desc: &SessionDesc| {
        let start = std::time::Instant::now();
        for _ in 0..5 {
            std::hint::black_box(render(desc, RenderTarget::Master, 1.0));
        }
        start.elapsed().as_secs_f64() / 5.0
    };
    let (live, played) = (time(&desc), time(&frozen));
    eprintln!(
        "freeze: live {:.1} ms, frozen {:.1} ms, CPU saved {:.1} %",
        live * 1000.0,
        played * 1000.0,
        100.0 * (1.0 - played / live)
    );

    // On the audio thread: the engine plays 120 blocks live and frozen
    // (frozen playback costs less than half the live track), then the frozen session four times
    // 40 blocks after a seek (every frozen block stays under half the block budget).
    let block = 512u32;
    let budget_ms = 1000.0 * f64::from(block) / SR;
    let play = |desc: &SessionDesc, at: i64, blocks: usize| {
        let (mut engine, mut handle) =
            hyperion_engine::Engine::new(hyperion_engine::EngineConfig {
                max_block_frames: block,
                ..hyperion_engine::EngineConfig::default()
            });
        let mut compiler = SessionCompiler::new();
        let plan = compiler
            .compile(desc, &tempo(), &PlanConfig::for_engine(engine.config()))
            .expect("compile");
        handle.send_session(&mut compiler, plan).expect("send");
        handle
            .transport(hyperion_engine::transport::TransportCommand::Locate(at))
            .expect("locate");
        handle
            .transport(hyperion_engine::transport::TransportCommand::Play)
            .expect("play");
        let input = AudioBuffer::new(2, block as usize);
        let mut out = AudioBuffer::new(2, block as usize);
        let time = hyperion_audio_io::StreamTime::default();
        // The plan swap and the first block.
        for _ in 0..2 {
            engine.run_device_block(block, input.view(), out.view_mut(), time);
        }
        let ms: Vec<f64> = (0..blocks)
            .map(|_| {
                let start = std::time::Instant::now();
                engine.run_device_block(block, input.view(), out.view_mut(), time);
                start.elapsed().as_secs_f64() * 1000.0
            })
            .collect();
        drop(engine);
        handle.collect_garbage();
        ms
    };
    let mean = |ms: &[f64]| ms.iter().sum::<f64>() / ms.len() as f64;
    let live_ms = mean(&play(&desc, 0, 120));
    let frozen_ms = mean(&play(&frozen, 0, 120));
    let worst = (0..4)
        .map(|i| {
            let at = (SR * (0.2 + 0.7 * f64::from(i))) as i64;
            play(&frozen, at, 40).into_iter().fold(0.0, f64::max)
        })
        .fold(0.0, f64::max);
    eprintln!(
        "freeze on the audio thread: live block {live_ms:.3} ms, frozen {frozen_ms:.3} ms, \
         frozen worst with seeks {worst:.3} ms (budget {budget_ms:.2} ms)"
    );
    assert!(
        frozen_ms < live_ms * 0.5,
        "frozen playback costs less than half the live track"
    );
    assert!(
        worst < budget_ms * 0.5,
        "frozen blocks stay far inside the audio budget"
    );
}
