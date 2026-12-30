//! MIDI clock out on the engine: the generator handed over through the handle runs once per
//! device callback after the transport advanced, without allocating or freeing on the audio
//! thread, and comes back to the control thread when replaced.

#![allow(clippy::unwrap_used)]

use hyperion_audio_io::StreamTime;
use hyperion_core::AudioBuffer;
use hyperion_engine::protocol::Garbage;
use hyperion_engine::sync_clock::{SYNC_CLOCK_CAPACITY, sync_clock_channel};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig};
use hyperion_midi::sync_hub::{DEFAULT_EVENT_CAPACITY, SyncHub};
use hyperion_midi::sync_settings::{SyncMode, SyncSettings};
use hyperion_testkit::rt::assert_rt_safe;

const BLOCK: u32 = 480;
const BLOCK_NS: u64 = 10_000_000;

#[test]
fn the_engine_sends_midi_clock_while_the_transport_plays() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let (hub, _input, source, _events) =
        SyncHub::new(&SyncSettings::default(), DEFAULT_EVENT_CAPACITY);
    hub.set_mode(SyncMode::SendClock);
    let (out, mut receiver) = sync_clock_channel(source, SYNC_CLOCK_CAPACITY);
    handle.set_sync_clock(Some(out)).unwrap();
    handle.set_output_latency(256);
    assert_eq!(handle.shared().output_latency_frames(), 256);
    handle.transport(TransportCommand::Play).unwrap();

    let mut output = AudioBuffer::new(2, BLOCK as usize);
    let time = |block: u64| StreamTime {
        sample_position: block * u64::from(BLOCK),
        host_time_ns: 1_000_000_000 + block * BLOCK_NS,
        discontinuity: false,
    };
    assert_rt_safe(|| {
        // One second of play.
        for block in 0..100 {
            engine.run_device_block(
                BLOCK,
                hyperion_core::AudioView::empty(),
                output.view_mut(),
                time(block),
            );
        }
    });
    handle.transport(TransportCommand::Stop).unwrap();
    assert_rt_safe(|| {
        engine.run_device_block(
            BLOCK,
            hyperion_core::AudioView::empty(),
            output.view_mut(),
            time(100),
        );
    });

    let mut messages = Vec::new();
    receiver.forward(|m| messages.push(m));
    assert_eq!(
        messages.first().map(|m| m.data[0]),
        Some(0xfa),
        "Start first"
    );
    assert_eq!(messages.last().map(|m| m.data[0]), Some(0xfc), "Stop last");
    // 124 bpm for one second: about 2.07 beats, 24 clocks each.
    let clocks = messages.iter().filter(|m| m.data[0] == 0xf8).count();
    assert!((48..=51).contains(&clocks), "{clocks}");
    assert!(messages.windows(2).all(|w| w[0].due_ns <= w[1].due_ns));
    // Due times are on the host clock, after the first callback.
    assert!(messages[0].due_ns >= 1_000_000_000);
    assert_eq!(receiver.dropped(), 0);

    // Taken away: the generator comes back to be freed here and nothing more is sent.
    handle.set_sync_clock(None).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    assert_rt_safe(|| {
        engine.run_device_block(
            BLOCK,
            hyperion_core::AudioView::empty(),
            output.view_mut(),
            time(101),
        );
    });
    let mut returned = 0;
    while let Some(garbage) = handle.take_garbage() {
        returned += usize::from(matches!(garbage, Garbage::SyncClock(_)));
    }
    assert_eq!(returned, 1);
    assert_eq!(receiver.forward(|_| {}), 0);
}
