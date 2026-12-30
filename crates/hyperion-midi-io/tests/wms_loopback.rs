//! Windows MIDI Services on the service's diagnostic loopback (endpoint A sends to B; nothing
//! leaves the machine and nothing sounds). Skips when the API does not resolve: set
//! `HYPERION_WMS_SDK` to the SDK runtime directory (`runtimes/win-x64/native` of the
//! `Microsoft.Windows.Devices.Midi2` NuGet package) when Windows has no copy of its own.

#![cfg(windows)]
#![allow(
    clippy::expect_used,
    clippy::print_stderr,
    reason = "test helpers; the skip notice goes to the test log"
)]

use std::path::Path;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use hyperion_midi_io::wms::{WmsBackend, WmsOptions, add_sdk_directory, is_available};
use hyperion_midi_io::{
    MidiBackend, MidiBackendKind, MidiData, MidiDirection, MidiInputHandler, MidiIoError,
    TimestampedMidi,
};
use hyperion_rt::clock::HostTime;

/// One received packet: host time and words.
type Received = (u64, Vec<u32>);

struct ToChannel(Mutex<Sender<Received>>);

impl MidiInputHandler for ToChannel {
    fn on_message(&mut self, message: TimestampedMidi<'_>) {
        let words = match message.data {
            MidiData::Ump(words) => words.to_vec(),
            MidiData::Midi1(_) => Vec::new(),
        };
        if let Ok(tx) = self.0.lock() {
            let _ = tx.send((message.host_time_ns, words));
        }
    }
}

fn backend() -> Option<WmsBackend> {
    if let Some(dir) = std::env::var_os("HYPERION_WMS_SDK") {
        add_sdk_directory(Path::new(&dir)).expect("HYPERION_WMS_SDK is a directory");
    }
    if !is_available() {
        eprintln!("skipped: Windows MIDI Services not available (set HYPERION_WMS_SDK)");
        return None;
    }
    Some(
        WmsBackend::with_options(WmsOptions {
            diagnostics: true,
            gm_synth: false,
        })
        .expect("session"),
    )
}

/// Receives until a packet whose first word is `first` arrives (the loopback may carry other
/// traffic, such as endpoint discovery).
fn expect(rx: &Receiver<Received>, first: u32) -> Received {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let got = rx
            .recv_timeout(left)
            .unwrap_or_else(|_| panic!("no packet {first:#010x} on loopback B"));
        if got.1.first() == Some(&first) {
            return got;
        }
    }
}

#[test]
fn loopback_carries_midi1_and_ump_with_service_timestamps() {
    let Some(backend) = backend() else { return };
    assert_eq!(backend.kind(), MidiBackendKind::WindowsMidiServices);
    let a = WmsBackend::diagnostics_loopback_id(false).expect("loopback A");
    let b = WmsBackend::diagnostics_loopback_id(true).expect("loopback B");
    let ports = backend.ports().expect("ports");
    for id in [&a, &b] {
        for direction in [MidiDirection::Input, MidiDirection::Output] {
            assert!(
                ports
                    .iter()
                    .any(|p| p.id == *id && p.direction == direction),
                "{id:?} {direction:?} listed"
            );
        }
    }

    let (tx, rx) = channel();
    let _input = backend
        .open_input(&b, Box::new(ToChannel(Mutex::new(tx))))
        .expect("open B");
    let mut output = backend.open_output(&a).expect("open A");
    assert_eq!(output.port().direction, MidiDirection::Output);

    // MIDI 1.0 bytes become a MIDI 1.0 channel voice UMP on group 0.
    let before = HostTime::now().as_nanos();
    output
        .send(MidiData::Midi1(&[0xB3, 0x07, 0x40]), None)
        .expect("send CC");
    let (t, words) = expect(&rx, 0x20B3_0740);
    assert_eq!(words, [0x20B3_0740]);
    assert!(t >= before, "timestamp {t} before send {before}");
    assert!(t - before < 1_000_000_000, "timestamp within a second");

    // A two-word MIDI 2.0 control change goes through unchanged.
    let cc2 = [0x40B3_0700, 0x8000_0000];
    output.send(MidiData::Ump(&cc2), None).expect("send UMP");
    assert_eq!(expect(&rx, cc2[0]).1, cc2);

    // SysEx is split into SysEx7 packets.
    output
        .send(MidiData::Midi1(&[0xF0, 0x7D, 0x01, 0x02, 0xF7]), None)
        .expect("send sysex");
    assert_eq!(expect(&rx, 0x3003_7D01).1, [0x3003_7D01, 0x0200_0000]);

    // Scheduled send: the service holds it until its time.
    let at = HostTime::now().as_nanos() + 50_000_000;
    output
        .send(MidiData::Midi1(&[0xB3, 0x0A, 0x20]), Some(at))
        .expect("scheduled send");
    let (t, _) = expect(&rx, 0x20B3_0A20);
    let now = HostTime::now().as_nanos();
    assert!(
        now + 2_000_000 >= at,
        "arrived {} ms early",
        (at - now) / 1_000_000
    );
    assert!(t + 2_000_000 >= at, "stamped before its time");

    // Malformed input is refused before it reaches the service.
    assert_eq!(
        output.send(MidiData::Ump(&[0x4000_0000]), None),
        Err(MidiIoError::InvalidMessage)
    );
    assert_eq!(
        output.send(MidiData::Midi1(&[]), None),
        Err(MidiIoError::InvalidMessage)
    );
}

#[test]
fn unknown_ports_are_not_found() {
    let Some(backend) = backend() else { return };
    let bogus = hyperion_midi_io::MidiPortId("winmm:in:0".into());
    assert!(matches!(
        backend.open_output(&bogus),
        Err(MidiIoError::PortNotFound(_))
    ));
}

#[test]
fn default_listing_hides_diagnostics() {
    if backend().is_none() {
        return;
    }
    let plain = WmsBackend::new().expect("session");
    let a = WmsBackend::diagnostics_loopback_id(false).expect("loopback A");
    assert!(plain.ports().expect("ports").iter().all(|p| p.id != a));
}

/// The hot-plug poller starts on the service listing and stops when the backend drops.
#[test]
fn hotplug_poller_starts_and_stops() {
    let Some(backend) = backend() else { return };
    backend
        .set_hotplug_handler(Box::new(|_| {}))
        .expect("hot-plug poller");
    drop(backend); // joins the poller thread
}

/// Opens a real device (name containing `HYPERION_WMS_PROBE`) both ways and sends it one MIDI
/// timing clock (0xF8): a non-note message that cannot sound. Manual, needs the device.
#[test]
#[ignore = "device: set HYPERION_WMS_PROBE to part of a device name"]
fn real_device_opens_and_takes_a_clock() {
    let Some(name) = std::env::var("HYPERION_WMS_PROBE").ok() else {
        eprintln!("skipped: HYPERION_WMS_PROBE not set");
        return;
    };
    let Some(_) = backend() else { return };
    let plain = WmsBackend::new().expect("session");
    let port = plain
        .ports()
        .expect("ports")
        .into_iter()
        .find(|p| p.direction == MidiDirection::Output && p.name.contains(&name))
        .expect("device listed");
    let (tx, _rx) = channel();
    let _input = plain
        .open_input(&port.id, Box::new(ToChannel(Mutex::new(tx))))
        .expect("open input");
    let mut output = plain.open_output(&port.id).expect("open output");
    output
        .send(MidiData::Midi1(&[0xF8]), None)
        .expect("send clock");
    eprintln!("ok: {} ({})", port.name, port.id.0);
}
