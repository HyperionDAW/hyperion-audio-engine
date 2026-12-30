//! Automation recording on the audio thread: Touch, Latch and Write passes over lanes reserved
//! for the real-time point capacity run without allocating, and a lane that is full drops
//! points instead of growing.

use hyperion_engine::automation::{AutomationLane, REALTIME_POINT_CAPACITY};
use hyperion_engine::automation_modes::{
    AutomationMode, LaneStep, LaneWriter, PAN_KEY, TouchRegistry, VOLUME_KEY,
};
use hyperion_testkit::rt::assert_rt_safe;

const TRACK: i64 = 3;
const FRAMES: u32 = 256;
const SR: f64 = 48_000.0;
/// Beats per block at 120 bpm.
const BLOCK_BEATS: f64 = 256.0 / 48_000.0 * 2.0;

fn step(mode: AutomationMode, touched: bool, block: u32) -> LaneStep {
    LaneStep {
        mode,
        touched,
        beat: f64::from(block) * BLOCK_BEATS,
        frames: FRAMES,
        sample_rate: SR,
        bpm: 120.0,
        jumped: false,
    }
}

/// A control value that changes every block, so every block writes a point.
fn moving(block: u32) -> f32 {
    f32::from(u16::try_from(block % 1000).unwrap_or(0)) / 1000.0
}

#[test]
fn write_passes_do_not_allocate_and_stop_at_the_reserved_capacity() {
    let registry = TouchRegistry::new();
    registry.begin(TRACK, VOLUME_KEY);

    // An existing curve under the pass, reserved on the control side.
    let mut volume = AutomationLane::new();
    for i in 0..200u32 {
        volume.add_point(f64::from(i) * 0.25, 0.5, 0.0);
    }
    volume.reserve_realtime();
    let mut pan = AutomationLane::with_realtime_capacity();
    let mut latch = AutomationLane::with_realtime_capacity();
    let (mut volume_writer, mut pan_writer, mut latch_writer) =
        (LaneWriter::new(), LaneWriter::new(), LaneWriter::new());
    let capacity = (volume.capacity(), pan.capacity(), latch.capacity());
    let mut applied = 0.0f32;

    // More blocks than a lane holds points: the Write lane fills up on the way.
    let blocks = u32::try_from(REALTIME_POINT_CAPACITY).unwrap_or(u32::MAX) + 2_000;
    assert_rt_safe(|| {
        for block in 0..blocks {
            // Touch: held for the first 4000 blocks, then released (glide back, playback).
            let touched = registry.is_touched(TRACK, VOLUME_KEY) && block < 4_000;
            volume_writer.step(
                &mut volume,
                &step(AutomationMode::Touch, touched, block),
                if touched { moving(block) } else { applied },
                |v| {
                    applied = v;
                    v
                },
            );
            pan_writer.step(
                &mut pan,
                &step(
                    AutomationMode::Write,
                    registry.is_touched(TRACK, PAN_KEY),
                    block,
                ),
                moving(block),
                |v| v,
            );
            latch_writer.step(
                &mut latch,
                &step(AutomationMode::Latch, block == 10, block),
                moving(block),
                |v| v,
            );
        }
        volume_writer.stop(&mut volume);
        pan_writer.stop(&mut pan);
        latch_writer.stop(&mut latch);
    });

    assert_eq!(
        (volume.capacity(), pan.capacity(), latch.capacity()),
        capacity,
        "a lane grew on the audio thread"
    );
    // The Write lane is full and holds the first part of the pass; later points were dropped.
    assert_eq!(pan.len(), pan.capacity());
    assert!(pan.capacity() >= REALTIME_POINT_CAPACITY);
    assert!(
        latch.len() > 8_000,
        "latch stopped writing after the release"
    );
    // The Touch pass wrote while held, then played the original curve back.
    assert!(volume.len() > 3_000, "{}", volume.len());
    assert!((applied - 0.5).abs() < 1e-6, "{applied}");
    for lane in [&volume, &pan, &latch] {
        assert!(lane.points().windows(2).all(|w| w[0].beat <= w[1].beat));
    }
}
