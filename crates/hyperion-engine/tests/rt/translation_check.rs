//! Translation Check on the engine's output: a
//! real-time engine runs the monitor after everything else on its main output, under the
//! real-time guard; an offline engine (render, export, freeze) never does.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    reason = "test code"
)]

use crate::support;

use std::sync::atomic::Ordering;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView, ProcessMode};
use hyperion_dsp::translation_check::Profile;
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::session::{RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, EngineHandle, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;
use support::{SR, clip, source, tempo};

const BLOCK: u32 = 256;
const TRACK: TrackId = TrackId(10);

fn session() -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, TrackKind::Audio, "Audio");
    track
        .audio_clips
        .push(clip(0.0, 16.0, source(400_000, SR, 1)));
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    desc
}

fn engine(mode: ProcessMode) -> (Engine, EngineHandle) {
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
    (engine, handle)
}

/// Runs `blocks` blocks under the allocation guard; both output channels.
fn run(engine: &mut Engine, blocks: usize) -> Vec<f32> {
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let mut samples = Vec::new();
    for _ in 0..blocks {
        assert_rt_safe(|| {
            engine.run_device_block(
                BLOCK,
                AudioView::empty(),
                out.view_mut(),
                StreamTime::default(),
            );
        });
        samples.extend_from_slice(out.channel(0));
        samples.extend_from_slice(out.channel(1));
    }
    samples
}

#[test]
fn the_monitor_changes_what_a_device_engine_plays_and_off_plays_the_mix() {
    let (mut plain, _plain_handle) = engine(ProcessMode::Realtime);
    let reference = run(&mut plain, 40);
    assert!(reference.iter().any(|s| s.abs() > 0.01));

    let (mut checked, mut handle) = engine(ProcessMode::Realtime);
    let control = handle.translation_check();
    // Later calls hand out the same control.
    assert_eq!(
        handle.translation_check().generation(),
        control.generation()
    );
    // Off: the mix passes untouched and nothing is counted.
    let off = run(&mut checked, 20);
    assert_eq!(off[..], reference[..off.len()]);
    assert_eq!(control.processed_blocks(), 0);

    assert!(control.set_profile(Profile::Phone));
    let phone = run(&mut checked, 20);
    assert_eq!(control.processed_blocks(), 20);
    assert_ne!(phone[..], reference[off.len()..]);
    assert!(phone.iter().all(|s| s.is_finite()));
}

#[test]
fn the_history_and_the_level_tap_see_the_mix_while_a_profile_is_on() {
    let (mut plain, mut plain_handle) = engine(ProcessMode::Realtime);
    plain_handle.set_output_history(1.0).unwrap();
    let reference = run(&mut plain, 20);
    let (mut checked, mut handle) = engine(ProcessMode::Realtime);
    handle.set_output_history(1.0).unwrap();
    let control = handle.translation_check();
    control.set_profile(Profile::Car);
    let heard = run(&mut checked, 20);
    assert_eq!(control.processed_blocks(), 20);
    assert_ne!(heard, reference);

    // The history holds the mix, not what the monitor made of it.
    let frames = 20 * BLOCK as usize;
    let read = |handle: &EngineHandle| {
        let ring = handle.output_history().expect("history");
        let (mut left, mut right) = (vec![9.0; frames + 64], vec![9.0; frames + 64]);
        let (valid, total) = ring.copy_newest(&mut left, &mut right);
        assert_eq!((valid, total), (frames, frames as u64));
        // Start-aligned, oldest first; the rest is left as it was.
        assert!(left[valid..].iter().all(|s| *s == 9.0));
        (left, right)
    };
    let (left, right) = read(&handle);
    let (plain_left, plain_right) = read(&plain_handle);
    assert_eq!(left[..frames], plain_left[..frames]);
    assert_eq!(right[..frames], plain_right[..frames]);
    // The block the device got last, channel 0, is the newest frames of the run.
    let last = &reference[reference.len() - 2 * BLOCK as usize..][..BLOCK as usize];
    assert_eq!(left[frames - BLOCK as usize..frames], *last);
    // The output level tap measured the mix as well.
    let peak = |handle: &EngineHandle| {
        let shared = handle.shared();
        [
            shared.output_peak[0].load(Ordering::Relaxed),
            shared.output_peak[1].load(Ordering::Relaxed),
        ]
    };
    assert_eq!(peak(&handle), peak(&plain_handle));
}

#[test]
fn an_offline_engine_never_runs_the_monitor() {
    let (mut plain, _plain_handle) = engine(ProcessMode::Offline);
    let reference = run(&mut plain, 20);
    let (mut offline, mut handle) = engine(ProcessMode::Offline);
    let control = handle.translation_check();
    control.set_profile(Profile::Club);
    assert_eq!(run(&mut offline, 20), reference);
    assert_eq!(control.processed_blocks(), 0);
}
