//! Control Room routes through the engine: the master reaches the Main and Phones output pairs
//! with their own gains, a changed route is heard from the next block, and routing stays
//! real-time safe.
#![allow(clippy::expect_used, reason = "test helpers")]

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView};
use hyperion_engine::control_room::{ControlRoomConfig, MonitorRoute};
use hyperion_engine::protocol::Command;
use hyperion_engine::{AuditionParams, AuditionSource, AuditionVoice, Engine, EngineConfig};
use hyperion_testkit::rt::assert_rt_safe;

const BLOCK: u32 = 256;

/// One block into `outputs` device channels.
fn block(engine: &mut Engine, outputs: usize) -> AudioBuffer {
    let mut out = AudioBuffer::new(outputs, BLOCK as usize);
    out.view_mut().fill(7.0);
    assert_rt_safe(|| {
        engine.run_device_block(
            BLOCK,
            AudioView::empty(),
            out.view_mut(),
            StreamTime::default(),
        );
    });
    out
}

fn peak(buffer: &AudioBuffer, channel: usize) -> f32 {
    buffer
        .channel(channel)
        .iter()
        .fold(0.0f32, |acc, s| acc.max(s.abs()))
}

#[test]
fn the_master_reaches_main_and_phones_pairs() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    // A long constant preview is what is heard: left 0.5, right 0.25.
    let source =
        AuditionSource::new(vec![vec![0.5; 48_000], vec![0.25; 48_000]], 48_000.0).expect("source");
    let voice = AuditionVoice::new(Arc::new(source), &AuditionParams::default(), 48_000.0)
        .without_edge_fades();
    handle
        .send(Command::StartAudition(Box::new(voice)))
        .expect("audition");

    // Default: Main on outputs 0/1, everything else silent.
    let out = block(&mut engine, 6);
    assert!((peak(&out, 0) - 0.5).abs() < 1e-6 && (peak(&out, 1) - 0.25).abs() < 1e-6);
    assert!((2..6).all(|ch| peak(&out, ch) == 0.0));
    assert!(handle.shared().control_room.main_available());
    assert!(!handle.shared().control_room.phones_available());

    // Main on 2/3 at half gain, Phones on 4/5 at unity.
    handle.set_control_room(ControlRoomConfig {
        main: MonitorRoute {
            left: Some(2),
            right: Some(3),
            gain: 0.5,
            ..MonitorRoute::MAIN
        },
        phones: MonitorRoute {
            left: Some(4),
            right: Some(5),
            enabled: true,
            ..MonitorRoute::OFF
        },
        phones_cue: None,
    });
    let out = block(&mut engine, 6);
    assert!(peak(&out, 0) == 0.0 && peak(&out, 1) == 0.0);
    assert!((peak(&out, 2) - 0.25).abs() < 1e-6 && (peak(&out, 3) - 0.125).abs() < 1e-6);
    assert!((peak(&out, 4) - 0.5).abs() < 1e-6 && (peak(&out, 5) - 0.25).abs() < 1e-6);
    assert!(handle.shared().control_room.phones_available());

    // A stereo device has neither pair: silence, and both routes report it.
    let out = block(&mut engine, 2);
    assert!(peak(&out, 0) == 0.0 && peak(&out, 1) == 0.0);
    assert!(!handle.shared().control_room.main_available());
    assert!(!handle.shared().control_room.phones_available());
}

#[test]
fn a_pitch_locked_preview_plays_through_the_engine_without_allocating() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    // A 220 Hz tone, played at half tempo with its pitch kept: grains are aligned on the
    // audio thread, every block runs under the RT guard (`block`).
    let tone: Vec<f32> = (0..24_000u16)
        .map(|i| (f32::from(i) * 220.0 * core::f32::consts::TAU / 48_000.0).sin() * 0.5)
        .collect();
    let source = AuditionSource::new(vec![tone], 48_000.0).expect("source");
    let voice = AuditionVoice::new(Arc::new(source), &AuditionParams::default(), 48_000.0)
        .pitch_locked(0.5);
    assert!(voice.is_pitch_locked());
    handle
        .send(Command::StartAudition(Box::new(voice)))
        .expect("audition");
    // Half a second of source at half tempo sounds for a second: 187 blocks of 256.
    let mut sounding = 0;
    for _ in 0..200 {
        let out = block(&mut engine, 2);
        assert!(peak(&out, 0) <= 0.75, "level {}", peak(&out, 0));
        if peak(&out, 0) > 0.2 {
            sounding += 1;
        }
    }
    assert!((170..=188).contains(&sounding), "{sounding}");
}
