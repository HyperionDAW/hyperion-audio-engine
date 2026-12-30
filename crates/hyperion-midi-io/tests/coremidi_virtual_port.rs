//! CoreMIDI virtual port and hot-plug (macOS). The tests create endpoints other applications
//! can see while they run, so they are ignored; only non-commercial SysEx (`F0 7D .. F7`) is
//! sent through them, so an application that listens to every source changes nothing. Run on a
//! Mac with `cargo test -p hyperion-midi-io --test coremidi_virtual_port -- --ignored`.

#![cfg(target_os = "macos")]
#![allow(
    clippy::unwrap_used,
    reason = "test: a failed setup step should fail the test"
)]

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hyperion_midi_io::coremidi::CoreMidiBackend;
use hyperion_midi_io::virtual_port_config::VirtualPortConfig;
use hyperion_midi_io::{
    HostClock, MidiBackend, MidiBackendKind, MidiData, MidiDirection, MidiHotplug,
    MidiInputHandler, MidiIoError, MidiOutputConnection, MidiPortId, SystemClock, TimestampedMidi,
};

const WAIT: Duration = Duration::from_secs(5);

struct ToChannel(Mutex<Sender<(u64, Vec<u8>)>>);

impl MidiInputHandler for ToChannel {
    fn on_message(&mut self, message: TimestampedMidi<'_>) {
        if let MidiData::Midi1(bytes) = message.data
            && let Ok(tx) = self.0.lock()
        {
            let _ = tx.send((message.host_time_ns, bytes.to_vec()));
        }
    }
}

fn to_channel() -> (Box<ToChannel>, Receiver<(u64, Vec<u8>)>) {
    let (tx, rx) = channel();
    (Box::new(ToChannel(Mutex::new(tx))), rx)
}

fn config(name: &str, inputs: bool, outputs: bool) -> VirtualPortConfig {
    VirtualPortConfig {
        name: name.into(),
        product_instance_id: format!("hyperion-test-{name}"),
        inputs,
        outputs,
    }
}

/// 300 bytes: several UMP packets, so the SysEx is split and joined again.
fn sysex() -> Vec<u8> {
    [0xF0, 0x7D]
        .into_iter()
        .chain((0..298u16).map(|i| u8::try_from(i % 128).unwrap()))
        .chain([0xF7])
        .collect()
}

#[test]
#[ignore = "creates CoreMIDI virtual endpoints other applications see"]
fn virtual_port_round_trips_through_coremidi() {
    let backend = CoreMidiBackend::new().unwrap();
    let (device_handler, device_rx) = to_channel();
    let mut port = backend
        .create_virtual_port(&config("HyperION Test Port", true, true), device_handler)
        .unwrap();
    let source = port.client_input_id().unwrap().clone();
    let destination = port.client_output_id().unwrap().clone();
    let ports = backend.ports().unwrap();
    let listed = |id: &MidiPortId, direction| {
        ports
            .iter()
            .any(|p| p.id == *id && p.direction == direction && p.is_virtual)
    };
    assert!(listed(&source, MidiDirection::Input), "{ports:?}");
    assert!(listed(&destination, MidiDirection::Output), "{ports:?}");
    assert!(ports.iter().all(|p| p.backend == MidiBackendKind::CoreMidi));

    // HyperION's virtual source -> an input port of this process.
    let (client_handler, client_rx) = to_channel();
    let _input = backend.open_input(&source, client_handler).unwrap();
    let before = SystemClock.now_ns();
    port.send(MidiData::Midi1(&sysex()), None).unwrap();
    let (at, bytes) = client_rx.recv_timeout(WAIT).unwrap();
    assert_eq!(bytes, sysex());
    assert!(at >= before && at <= SystemClock.now_ns(), "{before} {at}");

    // An output port of this process -> HyperION's virtual destination, scheduled 20 ms ahead.
    let mut output = backend.open_output(&destination).unwrap();
    let due = SystemClock.now_ns() + 20_000_000;
    output
        .send(MidiData::Midi1(&[0xF0, 0x7D, 0x01, 0xF7]), Some(due))
        .unwrap();
    let (at, bytes) = device_rx.recv_timeout(WAIT).unwrap();
    assert_eq!(bytes, [0xF0, 0x7D, 0x01, 0xF7]);
    assert!(at + 2_000_000 >= due, "arrived {at}, due {due}");
}

#[test]
#[ignore = "creates CoreMIDI virtual endpoints other applications see"]
fn hotplug_reports_virtual_endpoints() {
    let backend = CoreMidiBackend::new().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    backend
        .set_hotplug_handler(Box::new(move |e| sink.lock().unwrap().push(e)))
        .unwrap();
    let (handler, _rx) = to_channel();
    let port = backend
        .create_virtual_port(&config("HyperION Hotplug Test", true, true), handler)
        .unwrap();
    let source = port.client_input_id().unwrap().clone();
    let added = |events: &[MidiHotplug]| {
        events
            .iter()
            .any(|e| matches!(e, MidiHotplug::Added(p) if p.id == source))
    };
    hyperion_testkit::timing::assert_eventually("source reported added", || {
        added(&events.lock().unwrap())
    });
    drop(port);
    hyperion_testkit::timing::assert_eventually("source reported removed", || {
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| *e == MidiHotplug::Removed(source.clone()))
    });
}

#[test]
fn a_port_without_directions_is_refused() {
    let backend = CoreMidiBackend::new().unwrap();
    let (handler, _rx) = to_channel();
    assert!(matches!(
        backend.create_virtual_port(&config("x", false, false), handler),
        Err(MidiIoError::Unsupported)
    ));
}
