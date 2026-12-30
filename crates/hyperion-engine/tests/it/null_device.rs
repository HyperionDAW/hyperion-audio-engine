//! The engine runs on the (interim) real-time null device.

use hyperion_engine::driver::{NullDevice, NullDeviceConfig};
use hyperion_engine::transport::{PlayState, TransportCommand};
use hyperion_engine::{Engine, EngineConfig};

#[test]
fn engine_plays_on_null_device() {
    let (engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 64,
        ..EngineConfig::default()
    });
    handle.transport(TransportCommand::Play).unwrap();
    let device = NullDevice::start(
        NullDeviceConfig {
            buffer_frames: 64,
            ..NullDeviceConfig::default()
        },
        Box::new(engine),
    )
    .unwrap();
    // Wait for telemetry of enough blocks instead of a wall-clock time (the device thread may
    // be scheduled late on a loaded machine).
    let mut blocks = 0u32;
    let mut latest = None;
    hyperion_testkit::timing::assert_eventually("telemetry of more than ten blocks", || {
        handle.drain_telemetry(|frame| {
            blocks += 1;
            latest = Some(*frame);
        });
        blocks > 10
    });
    let telemetry = latest.expect("telemetry");
    let (_engine, stats) = device.stop().unwrap();
    assert_eq!(telemetry.play_state, PlayState::Playing);
    assert!(stats.callbacks > 10);
    // Playhead advanced by whole device periods.
    assert_eq!(telemetry.playhead % 64, 0);
    assert!(telemetry.playhead > 0);
}

/// 1.x `--hyperion-std-audio-test` "Audio while the panels work: block p99 < 50% of budget, no
/// dropouts": playback runs while the audio tools' background
/// jobs keep the other cores busy. The jobs are stand-ins with the same kind of work as Drum
/// Replace analysis and the Find Similar indexer: `hyperion_dsp::similar_features` fingerprints
/// of noise bursts, one worker per core but one. Machine-dependent, so ignored; run it with
/// `cargo test -p hyperion-engine --test it -- --ignored audio_keeps_its_deadlines --nocapture`.
#[test]
#[ignore = "perf: measures this machine's scheduling"]
#[allow(clippy::cast_precision_loss, reason = "statistics")]
fn audio_keeps_its_deadlines_while_the_audio_tools_work() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    handle.transport(TransportCommand::Play).unwrap();
    let device = NullDevice::start(
        NullDeviceConfig {
            buffer_frames: 256,
            ..NullDeviceConfig::default()
        },
        Box::new(engine),
    )
    .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let workers: Vec<_> = (0..std::thread::available_parallelism()
        .map_or(2, |n| n.get())
        .saturating_sub(1)
        .max(1))
        .map(|w| {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut seed = 0x9E37_79B9_u32 ^ u32::try_from(w).unwrap_or(0);
                let mut measured = 0u32;
                while !stop.load(Ordering::Relaxed) {
                    let burst: Vec<f32> = (0..44_100)
                        .map(|_| {
                            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                            (seed >> 8) as f32 / 8_388_608.0 - 1.0
                        })
                        .collect();
                    if hyperion_dsp::similar_features::measure_samples(&burst, 44_100, 1.0)
                        .is_some()
                    {
                        measured += 1;
                    }
                }
                measured
            })
        })
        .collect();

    // At least 500 periods (256 frames at 48 kHz: 2.7 s), counted on the device.
    let mut blocks = 0u32;
    hyperion_testkit::timing::assert_eventually("more than 600 blocks", || {
        handle.drain_telemetry(|_| blocks += 1);
        blocks > 600
    });
    stop.store(true, Ordering::Relaxed);
    let jobs: u32 = workers.into_iter().map(|w| w.join().unwrap()).sum();
    let (_engine, stats) = device.stop().unwrap();

    let p99 = stats.load_percentile(0.99);
    eprintln!(
        "audio blocks rendered {}, p99 {:.0} % of budget, max {:.0} %, over budget {}, background analyses {jobs}",
        stats.callbacks,
        100.0 * p99,
        100.0 * stats.max_load(),
        stats.deadline_misses
    );
    assert!(jobs > 0, "the background work ran");
    assert!(stats.callbacks > 500, "blocks: {}", stats.callbacks);
    assert!(p99 < 0.5, "block p99 {:.0} % of budget", 100.0 * p99);
    assert_eq!(stats.deadline_misses, 0, "blocks over budget");
}
