//! In-process virtual MIDI devices: the fake backend for tests and a loopback for inter-component
//! routing. It implements the same `MidiBackend` contract as the hardware backends, so engine and
//! settings code can be tested without any device.
//!
//! A [`VirtualDevice`] is one "hardware unit" with an input port (device -> app) and an output
//! port (app -> device). The test (or another component) holds the `VirtualDevice` handle:
//! [`VirtualDevice::emit`] plays the device (delivers to the app's open input handlers),
//! [`VirtualDevice::take_sent`] collects what the app sent to the output port, and
//! [`VirtualDevice::unplug`] raises a hot-plug removal. With `loopback`, messages the app sends to
//! the output port come back on the input port.

use std::sync::{Arc, Mutex};

use crate::host_clock::HostClock;
use crate::{
    MidiBackend, MidiBackendKind, MidiData, MidiDirection, MidiHotplug, MidiInputConnection,
    MidiInputHandler, MidiIoError, MidiOutputConnection, MidiPortId, MidiPortInfo, TimestampedMidi,
};

/// A message the app sent to a virtual device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentMessage {
    /// Requested host time (`None` = immediately).
    pub at_host_time_ns: Option<u64>,
    /// Bytes (MIDI 1.0 messages) — empty when the message was UMP.
    pub bytes: Vec<u8>,
    /// UMP words — empty when the message was MIDI 1.0 bytes.
    pub words: Vec<u32>,
}

type SharedHandler = Arc<Mutex<Box<dyn MidiInputHandler>>>;
type HotplugFn = Arc<dyn Fn(MidiHotplug) + Send + Sync>;

struct Device {
    name: String,
    midi2: bool,
    loopback: bool,
    listeners: Vec<(u64, SharedHandler)>,
    sent: Vec<SentMessage>,
}

#[derive(Default)]
struct Inner {
    devices: Mutex<Vec<Device>>,
    next_listener: Mutex<u64>,
    hotplug: Mutex<Option<HotplugFn>>,
}

fn in_id(name: &str) -> MidiPortId {
    MidiPortId(format!("virtual:{name}:in"))
}

fn out_id(name: &str) -> MidiPortId {
    MidiPortId(format!("virtual:{name}:out"))
}

fn info(name: &str, midi2: bool, direction: MidiDirection) -> MidiPortInfo {
    MidiPortInfo {
        id: match direction {
            MidiDirection::Input => in_id(name),
            MidiDirection::Output => out_id(name),
        },
        name: name.to_owned(),
        direction,
        backend: MidiBackendKind::Virtual,
        manufacturer: None,
        supports_midi2: midi2,
        is_virtual: true,
    }
}

impl Inner {
    fn notify(&self, event: MidiHotplug) {
        let f = self.hotplug.lock().ok().and_then(|h| h.clone());
        if let Some(f) = f {
            f(event);
        }
    }

    fn deliver(&self, name: &str, host_time_ns: u64, data: MidiData<'_>) {
        hyperion_rt::no_alloc::note_blocking_call();
        let handlers: Vec<SharedHandler> = {
            let Ok(devices) = self.devices.lock() else {
                return;
            };
            devices
                .iter()
                .find(|d| d.name == name)
                .map(|d| d.listeners.iter().map(|(_, h)| h.clone()).collect())
                .unwrap_or_default()
        };
        for h in handlers {
            if let Ok(mut h) = h.lock() {
                h.on_message(TimestampedMidi { host_time_ns, data });
            }
        }
    }
}

/// The virtual backend.
#[derive(Clone)]
pub struct VirtualBackend {
    inner: Arc<Inner>,
    clock: Arc<dyn HostClock>,
}

impl core::fmt::Debug for VirtualBackend {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("VirtualBackend").finish_non_exhaustive()
    }
}

/// Handle to one virtual device (the "hardware side").
#[derive(Clone)]
pub struct VirtualDevice {
    name: String,
    inner: Arc<Inner>,
    clock: Arc<dyn HostClock>,
}

impl core::fmt::Debug for VirtualDevice {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("VirtualDevice")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl VirtualBackend {
    /// Creates an empty backend that timestamps with `clock`.
    pub fn new(clock: Arc<dyn HostClock>) -> Self {
        Self {
            inner: Arc::new(Inner::default()),
            clock,
        }
    }

    /// Plugs in a device named `name` (raises `Added` for both its ports). `loopback` routes the
    /// app's output back to its input; `midi2` marks the ports as UMP-capable.
    pub fn add_device(&self, name: &str, midi2: bool, loopback: bool) -> VirtualDevice {
        if let Ok(mut devices) = self.inner.devices.lock() {
            devices.push(Device {
                name: name.to_owned(),
                midi2,
                loopback,
                listeners: Vec::new(),
                sent: Vec::new(),
            });
        }
        self.inner
            .notify(MidiHotplug::Added(info(name, midi2, MidiDirection::Input)));
        self.inner
            .notify(MidiHotplug::Added(info(name, midi2, MidiDirection::Output)));
        VirtualDevice {
            name: name.to_owned(),
            inner: self.inner.clone(),
            clock: self.clock.clone(),
        }
    }
}

impl VirtualDevice {
    /// Plays the device: delivers `data` to the app's input handlers, timestamped now.
    pub fn emit(&self, data: MidiData<'_>) {
        self.inner.deliver(&self.name, self.clock.now_ns(), data);
    }

    /// Plays the device with an explicit receive timestamp (jitter tests).
    pub fn emit_at(&self, host_time_ns: u64, data: MidiData<'_>) {
        self.inner.deliver(&self.name, host_time_ns, data);
    }

    /// Everything the app sent to the output port since the last call.
    pub fn take_sent(&self) -> Vec<SentMessage> {
        self.inner
            .devices
            .lock()
            .ok()
            .and_then(|mut d| {
                d.iter_mut()
                    .find(|d| d.name == self.name)
                    .map(|d| core::mem::take(&mut d.sent))
            })
            .unwrap_or_default()
    }

    /// Unplugs the device (raises `Removed` for both ports). Open connections stay valid but
    /// receive nothing further and fail on send.
    pub fn unplug(&self) {
        if let Ok(mut devices) = self.inner.devices.lock() {
            devices.retain(|d| d.name != self.name);
        }
        self.inner.notify(MidiHotplug::Removed(in_id(&self.name)));
        self.inner.notify(MidiHotplug::Removed(out_id(&self.name)));
    }
}

struct VirtualInput {
    port: MidiPortInfo,
    inner: Arc<Inner>,
    device: String,
    listener: u64,
}

impl MidiInputConnection for VirtualInput {
    fn port(&self) -> &MidiPortInfo {
        &self.port
    }
}

impl Drop for VirtualInput {
    fn drop(&mut self) {
        if let Ok(mut devices) = self.inner.devices.lock()
            && let Some(d) = devices.iter_mut().find(|d| d.name == self.device)
        {
            d.listeners.retain(|(id, _)| *id != self.listener);
        }
    }
}

struct VirtualOutput {
    port: MidiPortInfo,
    inner: Arc<Inner>,
    device: String,
    clock: Arc<dyn HostClock>,
}

impl MidiOutputConnection for VirtualOutput {
    fn port(&self) -> &MidiPortInfo {
        &self.port
    }

    fn send(
        &mut self,
        data: MidiData<'_>,
        at_host_time_ns: Option<u64>,
    ) -> Result<(), MidiIoError> {
        hyperion_rt::no_alloc::note_blocking_call();
        let (bytes, words) = match data {
            MidiData::Midi1(b) => (b.to_vec(), Vec::new()),
            MidiData::Ump(w) => (Vec::new(), w.to_vec()),
        };
        let loopback = {
            let mut devices = self
                .inner
                .devices
                .lock()
                .map_err(|_| MidiIoError::InvalidMessage)?;
            let d = devices
                .iter_mut()
                .find(|d| d.name == self.device)
                .ok_or_else(|| MidiIoError::PortNotFound(self.port.id.0.clone()))?;
            d.sent.push(SentMessage {
                at_host_time_ns,
                bytes,
                words,
            });
            d.loopback
        };
        if loopback {
            let t = at_host_time_ns.unwrap_or_else(|| self.clock.now_ns());
            self.inner.deliver(&self.device, t, data);
        }
        Ok(())
    }
}

impl MidiBackend for VirtualBackend {
    fn kind(&self) -> MidiBackendKind {
        MidiBackendKind::Virtual
    }

    fn ports(&self) -> Result<Vec<MidiPortInfo>, MidiIoError> {
        let devices = self
            .inner
            .devices
            .lock()
            .map_err(|_| MidiIoError::InvalidMessage)?;
        Ok(devices
            .iter()
            .flat_map(|d| {
                [
                    info(&d.name, d.midi2, MidiDirection::Input),
                    info(&d.name, d.midi2, MidiDirection::Output),
                ]
            })
            .collect())
    }

    fn open_input(
        &self,
        port: &MidiPortId,
        handler: Box<dyn MidiInputHandler>,
    ) -> Result<Box<dyn MidiInputConnection>, MidiIoError> {
        let mut devices = self
            .inner
            .devices
            .lock()
            .map_err(|_| MidiIoError::InvalidMessage)?;
        let d = devices
            .iter_mut()
            .find(|d| in_id(&d.name) == *port)
            .ok_or_else(|| MidiIoError::PortNotFound(port.0.clone()))?;
        let id = {
            let mut n = self
                .inner
                .next_listener
                .lock()
                .map_err(|_| MidiIoError::InvalidMessage)?;
            *n += 1;
            *n
        };
        d.listeners.push((id, Arc::new(Mutex::new(handler))));
        Ok(Box::new(VirtualInput {
            port: info(&d.name, d.midi2, MidiDirection::Input),
            inner: self.inner.clone(),
            device: d.name.clone(),
            listener: id,
        }))
    }

    fn open_output(&self, port: &MidiPortId) -> Result<Box<dyn MidiOutputConnection>, MidiIoError> {
        let devices = self
            .inner
            .devices
            .lock()
            .map_err(|_| MidiIoError::InvalidMessage)?;
        let d = devices
            .iter()
            .find(|d| out_id(&d.name) == *port)
            .ok_or_else(|| MidiIoError::PortNotFound(port.0.clone()))?;
        Ok(Box::new(VirtualOutput {
            port: info(&d.name, d.midi2, MidiDirection::Output),
            inner: self.inner.clone(),
            device: d.name.clone(),
            clock: self.clock.clone(),
        }))
    }

    fn set_hotplug_handler(
        &self,
        handler: Box<dyn Fn(MidiHotplug) + Send + Sync>,
    ) -> Result<(), MidiIoError> {
        *self
            .inner
            .hotplug
            .lock()
            .map_err(|_| MidiIoError::InvalidMessage)? = Some(Arc::from(handler));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_clock::ManualClock;
    use crate::queue::input_queue;

    fn backend() -> (VirtualBackend, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new(1_000));
        (VirtualBackend::new(clock.clone()), clock)
    }

    #[test]
    fn lists_ports_and_delivers_input_with_timestamps() {
        let (b, clock) = backend();
        let dev = b.add_device("Keys", false, false);
        let ports = b.ports().unwrap();
        assert_eq!(ports.len(), 2);
        assert!(ports.iter().all(|p| p.is_virtual && p.name == "Keys"));
        let (handler, mut queue) = input_queue(0, 16, 64);
        let conn = b
            .open_input(&MidiPortId("virtual:Keys:in".into()), Box::new(handler))
            .unwrap();
        assert_eq!(conn.port().direction, MidiDirection::Input);
        clock.set(5_000);
        dev.emit(MidiData::Midi1(&[0x90, 60, 100]));
        dev.emit_at(7_000, MidiData::Midi1(&[0x80, 60, 0]));
        let mut got = Vec::new();
        queue.drain(&mut |p| {
            if let MidiData::Midi1(m) = p.message.data {
                got.push((p.message.host_time_ns, m.to_vec()));
            }
        });
        assert_eq!(
            got,
            [(5_000, vec![0x90, 60, 100]), (7_000, vec![0x80, 60, 0])]
        );
        drop(conn);
        dev.emit(MidiData::Midi1(&[0xF8]));
        assert!(queue.is_empty(), "closed input receives nothing");
    }

    #[test]
    fn output_records_and_loopback_returns() {
        let (b, clock) = backend();
        let dev = b.add_device("Loop", true, true);
        let (handler, mut queue) = input_queue(0, 16, 64);
        let _in = b
            .open_input(&MidiPortId("virtual:Loop:in".into()), Box::new(handler))
            .unwrap();
        let mut out = b
            .open_output(&MidiPortId("virtual:Loop:out".into()))
            .unwrap();
        clock.set(42);
        out.send(MidiData::Midi1(&[0xFA]), None).unwrap();
        out.send(MidiData::Ump(&[0x4090_3C00, 0x8000_0000]), Some(99))
            .unwrap();
        let sent = dev.take_sent();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].bytes, [0xFA]);
        assert_eq!(sent[1].words, [0x4090_3C00, 0x8000_0000]);
        assert_eq!(sent[1].at_host_time_ns, Some(99));
        assert!(dev.take_sent().is_empty());
        let mut times = Vec::new();
        queue.drain(&mut |p| times.push(p.message.host_time_ns));
        assert_eq!(times, [42, 99]);
    }

    #[test]
    fn hotplug_events_and_missing_ports() {
        let (b, _) = backend();
        let log = Arc::new(Mutex::new(Vec::new()));
        let l = log.clone();
        b.set_hotplug_handler(Box::new(move |e| l.lock().unwrap().push(e)))
            .unwrap();
        let dev = b.add_device("Pad", false, false);
        dev.unplug();
        let events = log.lock().unwrap().clone();
        assert_eq!(events.len(), 4);
        assert!(matches!(&events[0], MidiHotplug::Added(p) if p.direction == MidiDirection::Input));
        assert!(matches!(&events[3], MidiHotplug::Removed(id) if id.0 == "virtual:Pad:out"));
        assert!(b.ports().unwrap().is_empty());
        let (h, _) = input_queue(0, 4, 4);
        assert!(matches!(
            b.open_input(&MidiPortId("virtual:Pad:in".into()), Box::new(h)),
            Err(MidiIoError::PortNotFound(_))
        ));
    }
}
