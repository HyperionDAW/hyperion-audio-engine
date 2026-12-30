//! Windows MIDI Services virtual device. The default test only checks the paths that create
//! nothing visible: availability answers and a port offering neither direction is refused. The
//! round trip (HyperION's virtual device <-> its client endpoint, opened as another application
//! would) creates a device other applications can see while it runs, so it is ignored and also
//! needs `HYPERION_WMS_VIRTUAL_PROBE=1`. Only non-commercial SysEx (`F0 7D .. F7`) is sent: no
//! channel message, so an application that auto-connects new endpoints changes nothing (no
//! volume, no notes). Set `HYPERION_WMS_SDK` to the SDK runtime directory when Windows has no
//! copy of its own.
//!
//! Run the probe on purpose only, at a time when no other MIDI application is in use.
//!
//! How to run the probe (`create_virtual_port` has been seen to hang for hours):
//! 1. Build the test binary without running it, so no build lock is held while the probe waits:
//!    `cargo test -p hyperion-midi-io
//!    --test wms_virtual_port --no-run`. Then run the printed binary directly:
//!    `target\debug\deps\wms_virtual_port-<hash>.exe --ignored --exact
//!    probe_virtual_port_round_trip --nocapture` (with the two environment variables above;
//!    `HYPERION_MIDI_TRACE=1` traces each creation step).
//! 2. The probe has an outer watchdog ([`PROBE_WATCHDOG`]): past it the process exits with code
//!    2 whatever is blocking, and the service removes the endpoints of the dead process.

#![cfg(windows)]
#![allow(
    clippy::expect_used,
    clippy::print_stderr,
    reason = "test helpers; the skip notice goes to the test log"
)]

use std::path::Path;
use std::sync::Mutex;
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use hyperion_midi_io::wms::{
    VirtualPortConfig, WmsBackend, add_sdk_directory, is_available, is_virtual_port_available,
};
use hyperion_midi_io::{
    MidiBackend, MidiData, MidiInputHandler, MidiIoError, MidiOutputConnection, TimestampedMidi,
};

struct ToChannel(Mutex<Sender<Vec<u32>>>);

impl MidiInputHandler for ToChannel {
    fn on_message(&mut self, message: TimestampedMidi<'_>) {
        if let MidiData::Ump(words) = message.data
            && let Ok(tx) = self.0.lock()
        {
            let _ = tx.send(words.to_vec());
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
    Some(WmsBackend::new().expect("session"))
}

fn config(inputs: bool, outputs: bool) -> VirtualPortConfig {
    VirtualPortConfig {
        name: "HyperION Test Port".into(),
        product_instance_id: "hyperion-test-0001".into(),
        inputs,
        outputs,
    }
}

#[test]
fn a_port_without_directions_is_refused() {
    // Answers without creating anything, whether or not WMS is installed.
    let _ = is_virtual_port_available();
    let Some(backend) = backend() else { return };
    let (tx, _rx) = channel();
    let result = backend.create_virtual_port(&config(false, false), Box::new(ToChannel(tx.into())));
    assert!(matches!(result, Err(MidiIoError::Unsupported)));
}

/// Receives until a packet whose first word is `first` arrives (endpoint discovery may come
/// first).
fn wait_for(rx: &std::sync::mpsc::Receiver<Vec<u32>>, first: u32) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(words) if words.first() == Some(&first) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

#[test]
#[ignore = "creates a virtual MIDI device other applications can see; only on the user's own yes, with HYPERION_WMS_VIRTUAL_PROBE=1"]
fn probe_virtual_port_round_trip() {
    if std::env::var_os("HYPERION_WMS_VIRTUAL_PROBE").is_none() {
        eprintln!("skipped: set HYPERION_WMS_VIRTUAL_PROBE=1");
        return;
    }
    let _watchdog = Watchdog::start(PROBE_WATCHDOG);
    let started = std::time::Instant::now();
    let created = std::panic::catch_unwind(probe_body);
    eprintln!("probe finished in {:?}", started.elapsed());
    if let Err(panic) = created {
        std::panic::resume_unwind(panic);
    }
}

/// Outer bound of the whole probe: creation (at most `CREATE_TIMEOUT`, 5 s), two 5 s receive
/// waits and teardown, with margin.
const PROBE_WATCHDOG: Duration = Duration::from_secs(30);

/// Exits the process when the probe is not done in time; dropping it (probe done) disarms it.
struct Watchdog(Option<Sender<()>>);

impl Watchdog {
    #[allow(
        clippy::exit,
        reason = "the watchdog must end a test blocked in a native call"
    )]
    fn start(limit: Duration) -> Self {
        let (tx, rx) = channel::<()>();
        std::thread::spawn(move || {
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(limit) {
                eprintln!("watchdog: the probe did not finish in {limit:?}; exiting with code 2");
                std::process::exit(2);
            }
        });
        Self(Some(tx))
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        // Dropping the sender wakes the watchdog thread with Disconnected: disarmed.
        self.0.take();
    }
}

fn probe_body() {
    let Some(backend) = backend() else { return };
    if !is_virtual_port_available() {
        eprintln!("skipped: the virtual-device transport is not available");
        return;
    }
    let (device_tx, device_rx) = channel();
    let mut port = backend
        .create_virtual_port(&config(true, true), Box::new(ToChannel(device_tx.into())))
        .expect("virtual port");
    let client = port.client_port_id().clone();

    // Another "application": the client side, opened through a second session.
    let other = WmsBackend::new().expect("second session");
    let (client_tx, client_rx) = channel();
    let _client_in = other
        .open_input(&client, Box::new(ToChannel(client_tx.into())))
        .expect("client input");
    let mut client_out = other.open_output(&client).expect("client output");

    // HyperION -> client: non-commercial SysEx F0 7D 01 02 F7, one complete SysEx7 UMP on
    // group 0 (type 3, status complete, 3 bytes: 7D 01 02).
    port.send(MidiData::Midi1(&[0xF0, 0x7D, 0x01, 0x02, 0xF7]), None)
        .expect("send from the device");
    assert!(
        wait_for(&client_rx, 0x3003_7D01),
        "the client got HyperION's message"
    );

    // Client -> HyperION.
    client_out
        .send(MidiData::Midi1(&[0xF0, 0x7D, 0x03, 0x04, 0xF7]), None)
        .expect("send from the client");
    assert!(
        wait_for(&device_rx, 0x3003_7D03),
        "HyperION got the client's message"
    );
}
