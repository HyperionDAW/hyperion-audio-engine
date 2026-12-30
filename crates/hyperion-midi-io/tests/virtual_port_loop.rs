//! Clock loop through a virtual port (1.x behaviour, Mac/Linux
//! only there): HYPERION clock scheduler -> RT sender thread -> virtual output port -> virtual
//! input port -> clock follower.
//!
//! The legacy test used an OS-created virtual output port. Here the loop runs
//! through the in-process [`VirtualBackend`] loopback on every platform; OS virtual ports
//! (CoreMIDI, ALSA seq, Windows MIDI Services) plug into the same `MidiBackend` contract. On
//! macOS the ignored `coremidi_` test runs the same loop through a CoreMIDI virtual source that
//! this process opens as an input: `cargo test -p hyperion-midi-io --test virtual_port_loop --
//! --ignored coremidi_`. It is ignored because other applications see the source while it
//! runs and an application listening to every source would receive Start and clock. On Linux
//! the same loop also runs through an ALSA sequencer virtual port (skipped when
//! `/dev/snd/seq` is missing).
//!
//! The default test checks what does not depend on machine load (Start arrives once, the clocks
//! arrive). The legacy 0.2 BPM tempo tolerance depends on the sender's wall-clock accuracy, so
//! it lives in the ignored `perf_` test (`crates/hyperion-testkit/docs/timing.md`).

#![allow(
    clippy::unwrap_used,
    reason = "test: a failed setup step should fail the test"
)]

use std::sync::{Arc, Mutex};

use hyperion_midi::clock::{
    ClockBlock, ClockFollower, ClockScheduler, TimedClockMessage, TransportEvent,
    constant_tempo_offset,
};
use hyperion_midi_io::rt_sender::{TimedShort, spawn_rt_sender};
use hyperion_midi_io::virtual_backend::VirtualBackend;
use hyperion_midi_io::{
    HostClock, MidiBackend, MidiData, MidiInputHandler, MidiOutputConnection, MidiPortId,
    SystemClock, TimestampedMidi,
};
use hyperion_testkit::timing::assert_eventually;

#[derive(Default)]
struct Received {
    follower: ClockFollower,
    clocks: usize,
    starts: usize,
}

struct Receiver(Arc<Mutex<Received>>);

impl MidiInputHandler for Receiver {
    fn on_message(&mut self, message: TimestampedMidi<'_>) {
        let MidiData::Midi1(bytes) = message.data else {
            return;
        };
        let mut r = self.0.lock().unwrap();
        if bytes.first() == Some(&0xF8) {
            r.clocks += 1;
        }
        let mut starts = 0;
        #[allow(clippy::cast_precision_loss, reason = "test timestamps")]
        let t = message.host_time_ns as f64 / 1e9;
        r.follower.handle(bytes, t, &mut |e| {
            if e == TransportEvent::Start {
                starts += 1;
            }
        });
        r.starts += starts;
    }
}

const RATE: f64 = 48_000.0;
const BPM: f64 = 126.0;
const BLOCKS: u32 = 400; // 4 s of 10 ms blocks

/// What keeps the input side open while the loop runs, and the output the sender writes to.
type Ports = (Box<dyn std::any::Any>, Box<dyn MidiOutputConnection>);

/// The in-process loopback: a [`VirtualBackend`] device whose output comes back on its input.
fn in_process_ports(receiver: Box<dyn MidiInputHandler>) -> Ports {
    let backend = VirtualBackend::new(Arc::new(SystemClock));
    let device = backend.add_device("HYPERION Sync Test", false, true);
    let input = backend
        .open_input(
            &MidiPortId("virtual:HYPERION Sync Test:in".into()),
            receiver,
        )
        .unwrap();
    let output = backend
        .open_output(&MidiPortId("virtual:HYPERION Sync Test:out".into()))
        .unwrap();
    (Box::new((backend, device, input)), output)
}

/// Runs the loop through the ports `open` returns and reports what the input side saw once
/// every scheduled clock arrived.
fn run_loop(open: impl FnOnce(Box<dyn MidiInputHandler>) -> Ports) -> (usize, usize, f64) {
    let clock: Arc<dyn HostClock> = Arc::new(SystemClock);
    let received = Arc::new(Mutex::new(Received::default()));
    let (_input, output) = open(Box::new(Receiver(received.clone())));
    let (mut producer, sender) = spawn_rt_sender(output, clock.clone(), 2048);

    let mut scheduler = ClockScheduler::new();
    let mut scheduled = 0usize;
    let t0 = clock.now_ns() + 20_000_000;
    let mut beat = 0.0;
    let beats_per_block = 480.0 * BPM / (60.0 * RATE);
    for i in 0..BLOCKS {
        let block = ClockBlock {
            should_roll: true,
            free_running: false,
            start_beat: beat,
            beats_in_block: beats_per_block,
            frames: 480,
            seek_revision: 1,
            beats_to_offset: constant_tempo_offset(BPM, RATE),
        };
        scheduler.process(
            &block,
            RATE,
            t0 + u64::from(i) * 10_000_000,
            0,
            &mut |m: TimedClockMessage| {
                if m.data[0] == 0xF8 {
                    scheduled += 1;
                }
                assert!(producer.push(TimedShort {
                    due_ns: m.due_ns,
                    data: m.data,
                    len: m.len,
                }));
            },
        );
        beat += beats_per_block;
    }
    // 4 s at 126 BPM = 8.4 beats = ~201 clocks.
    assert!(scheduled >= 24 * 8, "{scheduled} clocks scheduled");
    assert_eventually("every scheduled clock reaches the input", || {
        received.lock().unwrap().clocks >= scheduled
    });
    drop(sender);
    let r = received.lock().unwrap();
    (r.starts, r.clocks, r.follower.estimated_bpm())
}

fn check_loop((starts, clocks, bpm): (usize, usize, f64)) {
    assert_eq!(starts, 1, "virtual port: Start received once");
    assert!(clocks >= 24 * 8, "virtual port: {clocks} clocks received");
    assert!(
        (ClockFollower::MIN_BPM..=ClockFollower::MAX_BPM).contains(&bpm),
        "follower locked: {bpm}"
    );
}

#[test]
fn clock_reaches_the_follower_through_a_virtual_port() {
    check_loop(run_loop(in_process_ports));
}

#[test]
#[ignore = "perf: tempo accuracy depends on the sender thread's wall-clock timing"]
fn perf_virtual_port_tempo_within_legacy_tolerance() {
    let (_, _, bpm) = run_loop(in_process_ports);
    assert!((bpm - BPM).abs() < 0.2, "virtual port tempo {bpm} BPM");
}

/// A CoreMIDI virtual source, opened by this process as an input like another application
/// would.
#[cfg(target_os = "macos")]
fn coremidi_ports(receiver: Box<dyn MidiInputHandler>) -> Ports {
    use hyperion_midi_io::coremidi::CoreMidiBackend;
    use hyperion_midi_io::virtual_port_config::VirtualPortConfig;

    struct Unused;
    impl MidiInputHandler for Unused {
        fn on_message(&mut self, _: TimestampedMidi<'_>) {}
    }

    let backend = CoreMidiBackend::new().unwrap();
    let config = VirtualPortConfig {
        name: "HYPERION Sync Test".into(),
        product_instance_id: "hyperion-sync-test".into(),
        inputs: false,
        outputs: true,
    };
    let port = backend
        .create_virtual_port(&config, Box::new(Unused))
        .unwrap();
    let source = port.client_input_id().unwrap().clone();
    let input = backend.open_input(&source, receiver).unwrap();
    (Box::new((backend, input)), Box::new(port))
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "creates a CoreMIDI virtual source other applications see; sends Start and clock"]
fn coremidi_clock_reaches_the_follower_through_an_os_virtual_port() {
    check_loop(run_loop(coremidi_ports));
}

/// An ALSA sequencer virtual source (`SUBS_READ`), read back by an input connection subscribed
/// to it like any other application would.
#[cfg(target_os = "linux")]
fn alsa_ports(receiver: Box<dyn MidiInputHandler>) -> Ports {
    use hyperion_midi_io::alsa_seq::AlsaSeqBackend;
    use hyperion_midi_io::virtual_port_config::VirtualPortConfig;

    struct Unused;
    impl MidiInputHandler for Unused {
        fn on_message(&mut self, _: TimestampedMidi<'_>) {}
    }

    let backend = AlsaSeqBackend::new(Arc::new(SystemClock)).unwrap();
    let config = VirtualPortConfig {
        name: "HYPERION Sync Test".into(),
        product_instance_id: "hyperion-sync-test".into(),
        inputs: false,
        outputs: true,
    };
    let port = backend
        .create_virtual_port(&config, Box::new(Unused))
        .unwrap();
    let source = port.client_port_id().clone();
    let input = backend.open_input(&source, receiver).unwrap();
    (Box::new((backend, input)), Box::new(port))
}

#[cfg(target_os = "linux")]
#[test]
fn clock_reaches_the_follower_through_an_alsa_virtual_port() {
    if !hyperion_midi_io::alsa_seq::is_available() {
        #[allow(clippy::print_stderr, reason = "the skip notice goes to the test log")]
        {
            eprintln!("skipped: no ALSA sequencer (/dev/snd/seq)");
        }
        return;
    }
    check_loop(run_loop(alsa_ports));
}
