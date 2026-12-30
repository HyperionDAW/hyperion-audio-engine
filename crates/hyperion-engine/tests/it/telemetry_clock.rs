//! Display clock: every telemetry frame carries the playhead together with the host time stamp
//! of the block it belongs to, so a UI can extrapolate the playhead between frames (1.x: playhead
//! published with a high-resolution time stamp).
#![allow(
    clippy::expect_used,
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "test helpers; small positions"
)]

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView};
use hyperion_engine::transport::{PlayState, TransportCommand};
use hyperion_engine::{Engine, EngineConfig};

const BLOCK: u32 = 480;
/// Duration of one block at 48 kHz, in nanoseconds.
const BLOCK_NS: u64 = 10_000_000;

#[test]
fn telemetry_stamps_the_playhead_with_the_block_host_time() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 512,
        ..EngineConfig::default()
    });
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let mut block = |engine: &mut Engine, index: u64| {
        engine.run_device_block(
            BLOCK,
            AudioView::empty(),
            out.view_mut(),
            StreamTime {
                sample_position: index * u64::from(BLOCK),
                host_time_ns: 1_000_000_000 + index * BLOCK_NS,
                discontinuity: false,
            },
        );
    };

    // Stopped: the stamp advances, the playhead stays.
    block(&mut engine, 0);
    let stopped = handle.poll().expect("telemetry");
    assert_eq!(stopped.play_state, PlayState::Stopped);
    assert_eq!(stopped.host_time_ns, 1_000_000_000);
    assert_eq!(stopped.device_position, 0);
    assert_eq!(stopped.frames, BLOCK);
    assert_eq!(stopped.playhead, 0);

    handle.transport(TransportCommand::Play).expect("play");
    let mut frames = Vec::new();
    for index in 1..=5 {
        block(&mut engine, index);
        handle.drain_telemetry(|t| frames.push(*t));
    }
    assert_eq!(frames.len(), 5);
    for (i, t) in frames.iter().enumerate() {
        let index = i as u64 + 1;
        assert_eq!(t.play_state, PlayState::Playing);
        // Stamp: host time of the block's first frame. Playhead: the frame after the block.
        assert_eq!(t.host_time_ns, 1_000_000_000 + index * BLOCK_NS);
        assert_eq!(t.device_position, index * u64::from(BLOCK));
        assert_eq!(t.playhead, i64::from(BLOCK) * (i as i64 + 1));
        assert_eq!(t.block_index, index + 1);
    }

    // Extrapolation as a UI does it: the playhead of a frame is reached one block after its
    // stamp; from there it runs at the sample rate. Predicting the next frame's playhead from
    // the previous frame is exact while the transport rolls.
    let sample_rate = handle.sample_rate();
    for pair in frames.windows(2) {
        let reached_ns = pair[0].host_time_ns + BLOCK_NS;
        let target_ns = pair[1].host_time_ns + BLOCK_NS;
        let predicted = pair[0].playhead
            + ((target_ns - reached_ns) as f64 * 1e-9 * sample_rate).round() as i64;
        assert_eq!(predicted, pair[1].playhead);
    }
}
