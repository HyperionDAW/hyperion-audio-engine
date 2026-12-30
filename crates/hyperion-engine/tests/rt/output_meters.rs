//! Output level tap and meter reset: the engine publishes the exact peak, the RMS and a released
//! level of the block it hands to the device, and drops every meter when the control side
//! reports a device stop. The callback runs under the testkit allocation guard.

use crate::support;

use core::sync::atomic::Ordering;
use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView};
use hyperion_engine::mixer::meter::METER_CEILING;
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::protocol::Command;
use hyperion_engine::session::{
    MemoryClipSource, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{
    AuditionParams, AuditionSource, Engine, EngineConfig, EngineHandle, SessionCompiler,
};
use hyperion_testkit::rt::assert_rt_safe;

fn engine() -> (Engine, EngineHandle) {
    Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    })
}

fn run(engine: &mut Engine, out: &mut AudioBuffer, frames: u32) {
    assert_rt_safe(|| {
        engine.run_device_block(
            frames,
            AudioView::empty(),
            out.view_mut(),
            StreamTime::default(),
        );
    });
}

fn pair(levels: &[hyperion_rt::AtomicF32; 2]) -> [f32; 2] {
    [
        levels[0].load(Ordering::Relaxed),
        levels[1].load(Ordering::Relaxed),
    ]
}

#[test]
#[allow(
    clippy::float_cmp,
    reason = "constant sources: the block values are exact"
)]
fn the_output_tap_measures_the_block_the_device_gets() {
    let (mut engine, mut handle) = engine();
    let mut out = AudioBuffer::new(2, 512);
    // A preview voice joins the master in front of its gain and meters: the master peak and the
    // output tap both see it.
    let source = Arc::new(
        AuditionSource::new(vec![vec![0.5; 48_000], vec![-0.25; 48_000]], 48_000.0).unwrap(),
    );
    handle
        .start_audition(source, &AuditionParams::default())
        .unwrap();
    // The first block holds the preview's fade-in; the second is at full level.
    run(&mut engine, &mut out, 512);
    run(&mut engine, &mut out, 512);
    let shared = Arc::clone(handle.shared());
    assert_eq!(pair(&shared.master_peak), [0.5, 0.25]);
    assert_eq!(pair(&shared.output_peak), [0.5, 0.25]);
    assert_eq!(pair(&shared.output_rms), [0.5, 0.25]);
    assert_eq!(pair(&shared.output_level), [0.5, 0.25]);

    // The voice is stopped (a 96-frame fade from the block's first frame). Once it is silent
    // the block values read zero at once and the level has released for 511 + 512 frames
    // (×0.86 per 512 frames at 48 kHz), whatever the block size.
    handle.stop_audition().unwrap();
    run(&mut engine, &mut out, 512);
    run(&mut engine, &mut out, 200);
    run(&mut engine, &mut out, 312);
    assert_eq!(pair(&shared.output_peak), [0.0, 0.0]);
    assert_eq!(pair(&shared.output_rms), [0.0, 0.0]);
    let level = pair(&shared.output_level);
    let fall = 0.86f32.powf(1023.0 / 512.0);
    assert!((level[0] - 0.5 * fall).abs() < 3e-3, "{level:?}");
    assert!((level[1] - 0.25 * fall).abs() < 2e-3, "{level:?}");
    assert!(level[0] <= METER_CEILING);
}

#[test]
#[allow(
    clippy::float_cmp,
    reason = "constant sources and a gain of one half: the block values are exact"
)]
fn the_master_gain_scales_a_preview() {
    let (mut engine, mut handle) = engine();
    let mut out = AudioBuffer::new(2, 512);
    handle.send(Command::SetMasterGain(0.5)).unwrap();
    let source = Arc::new(
        AuditionSource::new(vec![vec![0.5; 48_000], vec![-0.25; 48_000]], 48_000.0).unwrap(),
    );
    handle
        .start_audition(source, &AuditionParams::default())
        .unwrap();
    // The first block holds the preview's fade-in; the second is at full level.
    run(&mut engine, &mut out, 512);
    run(&mut engine, &mut out, 512);
    assert!(out.channel(0).iter().all(|s| *s == 0.25));
    assert!(out.channel(1).iter().all(|s| *s == -0.125));
    let shared = Arc::clone(handle.shared());
    assert_eq!(pair(&shared.master_peak), [0.25, 0.125]);
    assert_eq!(pair(&shared.output_peak), [0.25, 0.125]);
}

#[test]
#[allow(
    clippy::float_cmp,
    reason = "constant sources and unity or zero gains: the block values are exact"
)]
fn master_mute_and_pan_ramp_over_one_block_and_reach_the_meters() {
    let (mut engine, mut handle) = engine();
    let mut out = AudioBuffer::new(2, 512);
    let source = Arc::new(
        AuditionSource::new(vec![vec![0.5; 96_000], vec![0.5; 96_000]], 48_000.0).unwrap(),
    );
    handle
        .start_audition(source, &AuditionParams::default())
        .unwrap();
    run(&mut engine, &mut out, 512);
    run(&mut engine, &mut out, 512);
    assert!(out.channel(0).iter().all(|s| *s == 0.5));
    let shared = Arc::clone(handle.shared());

    // Hard right: the left side ramps to silence over one block, then stays there.
    handle.send(Command::SetMasterPan(1.0)).unwrap();
    run(&mut engine, &mut out, 512);
    assert_eq!(out.channel(0)[0], 0.5);
    assert!(out.channel(0).windows(2).all(|w| w[1] <= w[0]));
    assert!(out.channel(1).iter().all(|s| *s == 0.5));
    run(&mut engine, &mut out, 512);
    assert!(out.channel(0).iter().all(|s| *s == 0.0));
    assert!(out.channel(1).iter().all(|s| *s == 0.5));

    // Muted: silence after one block, and the master meter reads it.
    handle.send(Command::SetMasterPan(0.0)).unwrap();
    handle.send(Command::SetMasterMute(true)).unwrap();
    run(&mut engine, &mut out, 512);
    run(&mut engine, &mut out, 512);
    assert!(
        out.channel(0)
            .iter()
            .chain(out.channel(1))
            .all(|s| *s == 0.0)
    );
    assert_eq!(pair(&shared.master_peak), [0.0, 0.0]);

    // Unmuted: back to the full level.
    handle.send(Command::SetMasterMute(false)).unwrap();
    run(&mut engine, &mut out, 512);
    run(&mut engine, &mut out, 512);
    assert!(
        out.channel(0)
            .iter()
            .chain(out.channel(1))
            .all(|s| *s == 0.5)
    );
}

#[test]
#[allow(clippy::float_cmp, reason = "a reset level is exactly zero")]
fn a_device_stop_drops_every_meter() {
    let (mut engine, mut handle) = engine();
    let mut compiler = SessionCompiler::new();
    let config = PlanConfig::for_engine(engine.config());
    let desc = support::session(4, 1);
    let plan = compiler.compile(&desc, &support::tempo(), &config).unwrap();
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut out = AudioBuffer::new(2, 256);
    for _ in 0..40 {
        run(&mut engine, &mut out, 256);
    }
    let shared = Arc::clone(handle.shared());
    let sounding: Vec<_> = meters
        .ids()
        .iter()
        .copied()
        .filter(|id| meters.level(*id).is_some_and(|l| l[0] > 1e-3))
        .collect();
    assert!(!sounding.is_empty(), "the test session must be audible");
    assert!(pair(&shared.output_level)[0] > 1e-3);
    assert!(pair(&shared.master_level)[0] > 1e-3);

    // The device stops: the control side clears what it reads.
    handle.transport(TransportCommand::Stop).unwrap();
    handle.reset_meters();
    meters.clear_levels();
    assert_eq!(pair(&shared.master_peak), [0.0, 0.0]);
    assert_eq!(pair(&shared.master_level), [0.0, 0.0]);
    assert_eq!(pair(&shared.output_peak), [0.0, 0.0]);
    assert_eq!(pair(&shared.output_rms), [0.0, 0.0]);
    assert_eq!(pair(&shared.output_level), [0.0, 0.0]);
    for id in meters.ids() {
        assert_eq!(meters.level(*id), Some([0.0, 0.0]));
    }

    // The stream comes back with a stopped transport: no meter releases a level from before
    // the stop.
    run(&mut engine, &mut out, 256);
    assert_eq!(pair(&shared.master_level), [0.0, 0.0]);
    assert_eq!(pair(&shared.output_level), [0.0, 0.0]);
    for id in &sounding {
        assert_eq!(meters.level(*id), Some([0.0, 0.0]), "{id:?}");
    }
    // Without a reset the same block would have shown a released level.
    handle.transport(TransportCommand::Play).unwrap();
    for _ in 0..40 {
        run(&mut engine, &mut out, 256);
    }
    handle.transport(TransportCommand::Stop).unwrap();
    run(&mut engine, &mut out, 256);
    run(&mut engine, &mut out, 256);
    assert!(
        sounding
            .iter()
            .any(|id| meters.level(*id).unwrap()[0] > 0.0)
    );
}

#[test]
#[allow(
    clippy::float_cmp,
    reason = "a constant source: the block values are exact"
)]
fn a_streamed_preview_plays_through_the_master_without_allocating_and_ends() {
    // The Video Editor's preview: one voice fed from a worker in chunks, read by the audio
    // thread under the allocation guard, with no hand-over between buffers.
    let (mut engine, mut handle) = engine();
    let mut out = AudioBuffer::new(2, 256);
    let (source, mut writer) = AuditionSource::streaming(48_000.0, 4096).unwrap();
    handle
        .start_audition(source, &AuditionParams::default())
        .unwrap();
    let chunk = [0.5f32; 700];
    let mut fed = 0;
    for block in 0..60 {
        while fed < 30_000 && writer.free_frames() >= chunk.len() {
            fed += writer.write(&chunk, &[]);
        }
        run(&mut engine, &mut out, 256);
        if block >= 2 {
            assert!(out.channel(0).iter().all(|s| *s == 0.5), "block {block}");
            assert!(out.channel(1).iter().all(|s| *s == 0.5), "block {block}");
        }
    }
    assert!(handle.audition().is_some());
    writer.finish();
    for _ in 0..200 {
        run(&mut engine, &mut out, 256);
    }
    assert!(out.channel(0).iter().all(|s| *s == 0.0));
    assert!(handle.preview_status().finished);
    assert!(writer.is_closed());
}

/// Runs a song of one constant track into the master, optionally with a constant preview, and
/// returns the output peak and the last output frame after four blocks.
#[allow(clippy::unwrap_used, reason = "test code")]
fn song_with_preview(preview: Option<[f32; 2]>) -> ([f32; 2], [f32; 2]) {
    let (mut engine, mut handle) = engine();
    let mut compiler = SessionCompiler::new();
    let config = PlanConfig::for_engine(engine.config());
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "Song");
    let mut constant = AudioBuffer::new(2, 192_000);
    for ch in 0..2 {
        constant.channel_mut(ch).fill(0.25);
    }
    track.audio_clips.push(support::clip(
        0.0,
        8.0,
        Arc::new(MemoryClipSource::new(Arc::new(constant), 48_000.0)),
    ));
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    let plan = compiler.compile(&desc, &support::tempo(), &config).unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    if let Some([left, right]) = preview {
        let source = Arc::new(
            AuditionSource::new(vec![vec![left; 48_000], vec![right; 48_000]], 48_000.0).unwrap(),
        );
        handle
            .start_audition(source, &AuditionParams::default())
            .unwrap();
    }
    handle.transport(TransportCommand::Play).unwrap();
    let mut out = AudioBuffer::new(2, 512);
    for _ in 0..4 {
        run(&mut engine, &mut out, 512);
    }
    let last = [out.channel(0)[511], out.channel(1)[511]];
    (pair(&handle.shared().output_peak), last)
}

/// 1.x: a song and a preview playing together are
/// metered on their summed samples, not on either one alone: the same signal twice reads
/// twice the level, the inverted one reads silence.
#[test]
fn song_and_preview_are_metered_on_their_summed_samples() {
    let (song_peak, song) = song_with_preview(None);
    assert!(song[0] > 0.1 && song[1] > 0.1, "{song:?}");
    for ch in 0..2 {
        assert!(
            (song_peak[ch] - song[ch]).abs() < 1e-6,
            "{song_peak:?} {song:?}"
        );
    }
    let (together, _) = song_with_preview(Some(song));
    let (cancelled, _) = song_with_preview(Some([-song[0], -song[1]]));
    for ch in 0..2 {
        assert!((together[ch] - 2.0 * song[ch]).abs() < 1e-5, "{together:?}");
        assert!(cancelled[ch] < 1e-6, "{cancelled:?}");
    }
}
