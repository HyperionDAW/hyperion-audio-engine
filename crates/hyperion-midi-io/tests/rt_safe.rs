//! The MIDI callback side (timestamp + push) and the audio-side drain must not allocate.

use std::sync::Arc;

use hyperion_midi_io::host_clock::HostClock;
use hyperion_midi_io::queue::{drain_merged_with, input_queue};
use hyperion_midi_io::rt_sender::{TimedShort, spawn_rt_sender};
use hyperion_midi_io::{MidiData, MidiInputHandler, SystemClock, TimestampedMidi};
use hyperion_testkit::rt::assert_rt_safe;

hyperion_testkit::install_rt_guard!();

#[test]
fn queue_push_and_merged_drain_do_not_allocate() {
    let (mut h0, c0) = input_queue(0, 1024, 4096);
    let (mut h1, c1) = input_queue(1, 1024, 4096);
    let mut consumers = [c0, c1];
    let mut budget = [0usize; 2];
    let sysex: Vec<u8> = std::iter::once(0xF0).chain(1..=100).chain([0xF7]).collect();
    let mut seen = 0usize;
    assert_rt_safe(|| {
        for i in 0..200u64 {
            h0.on_message(TimestampedMidi {
                host_time_ns: i * 10,
                data: MidiData::Midi1(&[0x90, 60, 100]),
            });
            h1.on_message(TimestampedMidi {
                host_time_ns: i * 10 + 5,
                data: MidiData::Midi1(&sysex),
            });
            h1.on_message(TimestampedMidi {
                host_time_ns: i * 10 + 6,
                data: MidiData::Ump(&[0x4090_3C00, 0xC000_0000]),
            });
            drain_merged_with(&mut consumers, &mut budget, &mut |_| seen += 1);
        }
    });
    assert_eq!(seen, 600);
}

#[test]
fn timed_sender_producer_does_not_allocate() {
    use hyperion_midi_io::virtual_backend::VirtualBackend;
    use hyperion_midi_io::{MidiBackend, MidiPortId};
    let clock: Arc<dyn HostClock> = Arc::new(SystemClock);
    let backend = VirtualBackend::new(clock.clone());
    let _device = backend.add_device("Out", false, false);
    let out = backend
        .open_output(&MidiPortId("virtual:Out:out".into()))
        .unwrap();
    let (mut producer, _sender) = spawn_rt_sender(out, clock.clone(), 1024);
    let due = clock.now_ns() + 60_000_000_000;
    assert_rt_safe(|| {
        for _ in 0..100 {
            producer.push(TimedShort {
                due_ns: due,
                data: [0xF8, 0, 0],
                len: 1,
            });
        }
    });
}
