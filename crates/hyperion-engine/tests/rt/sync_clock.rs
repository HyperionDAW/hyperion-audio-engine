//! The MIDI clock generator and its queue on the audio thread neither allocate nor lock.

use hyperion_core::TimeSignature;
use hyperion_engine::TempoMap;
use hyperion_engine::sync_clock::{ClockFacts, SYNC_CLOCK_CAPACITY, sync_clock_channel};
use hyperion_midi::sync_hub::{DEFAULT_EVENT_CAPACITY, SyncHub};
use hyperion_midi::sync_settings::{SyncMode, SyncSettings};
use hyperion_testkit::rt::assert_rt_safe;

#[test]
fn clock_out_is_real_time_safe() {
    let (hub, _input, source, _events) =
        SyncHub::new(&SyncSettings::default(), DEFAULT_EVENT_CAPACITY);
    hub.set_mode(SyncMode::SendClock);
    let (mut out, mut receiver) = sync_clock_channel(source, SYNC_CLOCK_CAPACITY);
    let tempo = TempoMap::constant(48_000.0, 128.0, TimeSignature::COMMON);
    assert_rt_safe(|| {
        for block in 0u32..400 {
            let start = i64::from(block * 256);
            out.process_block(
                &ClockFacts {
                    playing: block < 300,
                    free_running: false,
                    start_sample: start,
                    frames: 256,
                    // A relocation half way.
                    seek_revision: u64::from(block >= 150),
                },
                &tempo,
                u64::from(block) * 5_333_333,
                512,
            );
        }
    });
    let mut bytes = Vec::new();
    receiver.forward(|m| bytes.push(m.data[0]));
    assert_eq!(bytes.first(), Some(&0xFA));
    assert_eq!(bytes.last(), Some(&0xFC), "Stop when the transport stops");
    assert!(bytes.iter().filter(|b| **b == 0xF8).count() > 50);
    assert_eq!(out.dropped(), 0);
}
