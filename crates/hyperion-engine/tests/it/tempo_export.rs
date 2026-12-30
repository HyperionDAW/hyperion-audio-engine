//! Export == playback under a tempo map (function audit 01, item "tempo map in export"): the
//! same session with a tempo step and a tempo ramp, played by the live engine in device blocks
//! and rendered offline (the export path) in other blocks, gives the same samples. Until now
//! only the CLI test `tempo_map_places_clip_onsets` covered a tempo map in an export.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::expect_used,
    reason = "test code: frame counts, and helpers that fail the test"
)]

use crate::support;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView, ProcessMode, TimeSignature};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::render::{RenderOptions, RenderProgress, render_offline};
use hyperion_engine::session::SessionDesc;
use hyperion_engine::tempo::{TempoMap, TempoPoint, TempoShape};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, SessionCompiler};
use support::{SR, session};

/// Beats 0..16 at the map below: 2 s + 2.667 s + the ramp (about 2 s) + 1.6 s.
const FRAMES: usize = 400_000;

/// 120 bpm, a step to 90 at beat 4, a ramp from 90 at beat 8 to 150 at beat 12, then 150.
fn tempo_map() -> TempoMap {
    let point = |beat: f64, bpm: f64, shape: TempoShape| TempoPoint { beat, bpm, shape };
    TempoMap::build(
        SR,
        120.0,
        TimeSignature::COMMON,
        &[
            point(0.0, 120.0, TempoShape::Step),
            point(4.0, 90.0, TempoShape::Step),
            point(8.0, 90.0, TempoShape::Ramp),
            point(12.0, 150.0, TempoShape::Step),
        ],
        &[],
    )
}

type Stereo = [Vec<f32>; 2];

/// Plays `desc` live from 0 in blocks of `block` frames; drops the plan's compensation lead
/// (the device hears the timeline that many frames late) and returns [`FRAMES`] frames.
fn play(desc: &SessionDesc, tempo: &TempoMap, block: u32) -> (Stereo, u32) {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: block,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(desc, tempo, &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    let latency = plan.latency_frames();
    handle.send_session(&mut compiler, plan).expect("send");
    handle.transport(TransportCommand::Play).expect("play");
    let mut out = AudioBuffer::new(2, block as usize);
    let mut heard: Stereo = [Vec::new(), Vec::new()];
    while heard[0].len() < FRAMES + latency as usize {
        engine.run_device_block(
            block,
            AudioView::empty(),
            out.view_mut(),
            StreamTime::default(),
        );
        heard[0].extend_from_slice(out.channel(0));
        heard[1].extend_from_slice(out.channel(1));
        handle.collect_garbage();
    }
    for side in &mut heard {
        side.drain(..latency as usize);
        side.truncate(FRAMES);
    }
    (heard, latency)
}

/// Renders `desc` offline (the export path) in blocks of `block` frames.
fn export(desc: &SessionDesc, tempo: &TempoMap, block: u32) -> Stereo {
    let plan = SessionCompiler::new()
        .compile(
            desc,
            tempo,
            &PlanConfig {
                sample_rate: SR,
                max_block_frames: block,
                mode: ProcessMode::Offline,
            },
        )
        .expect("compile");
    let mut out: Stereo = [Vec::new(), Vec::new()];
    render_offline(
        plan,
        &RenderOptions {
            start: 0,
            end: FRAMES as i64,
            block_frames: block,
            ..RenderOptions::default()
        },
        &RenderProgress::new(),
        |b| {
            out[0].extend_from_slice(b.channel(0));
            out[1].extend_from_slice(b.channel(1));
            Ok::<(), ()>(())
        },
    )
    .expect("render");
    out
}

fn first_difference(a: &Stereo, b: &Stereo) -> Option<usize> {
    (0..2)
        .filter_map(|ch| {
            a[ch]
                .iter()
                .zip(&b[ch])
                .position(|(x, y)| x.to_bits() != y.to_bits())
        })
        .min()
}

/// Audio clips, a volume lane and gate-synth notes across the step (beat 4) and the ramp
/// (beats 8..12): playback in 256-frame device blocks and the export in 512-frame blocks are
/// bit-exact, and the map moves the sound (the same session at a constant 120 bpm differs).
#[test]
fn a_tempo_map_with_a_step_and_a_ramp_exports_what_it_plays() {
    let desc = session(4, 2);
    let tempo = tempo_map();
    assert!(tempo.has_tempo_changes());
    let (played, latency) = play(&desc, &tempo, 256);
    let exported = export(&desc, &tempo, 512);
    let peak = exported
        .iter()
        .flatten()
        .fold(0.0f32, |m, s| m.max(s.abs()));
    let first = first_difference(&played, &exported);
    println!(
        "tempo map export: {FRAMES} frames x 2, plan latency {latency}, peak {peak:.4}, first \
         difference {first:?}; beat 4 at {}, beat 8 at {}, beat 12 at {}",
        tempo.beats_to_samples(4.0),
        tempo.beats_to_samples(8.0),
        tempo.beats_to_samples(12.0),
    );
    assert!(peak > 0.01, "the session sounds");
    assert!(
        first.is_none(),
        "the export differs from playback from frame {first:?}"
    );

    // An odd device block (crossing every tempo point mid-block) plays the same.
    let (odd, _) = play(&desc, &tempo, 100);
    let odd_first = first_difference(&odd, &exported);
    println!("tempo map export vs 100-frame playback: first difference {odd_first:?}");
    assert!(
        odd_first.is_none(),
        "block size changes playback from {odd_first:?}"
    );

    let constant = export(&desc, &support::tempo(), 512);
    let moved = first_difference(&constant, &exported);
    println!("tempo map vs constant 120 bpm: first difference {moved:?}");
    assert!(
        moved.is_some_and(|f| f as i64 >= tempo.beats_to_samples(4.0) - 1),
        "the map changes the sound from the step on, not before: {moved:?}"
    );
}
