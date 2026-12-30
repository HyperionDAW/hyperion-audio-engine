//! The calls into CoreMIDI (macOS only). The design is described in the parent module.

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex, Weak};

use block2::RcBlock;
use hyperion_rt::clock::HostTime;
use objc2_core_foundation::{CFRetained, CFString};
use objc2_core_midi::{
    MIDIClientCreateWithBlock, MIDIClientRef, MIDIDestinationCreateWithProtocol,
    MIDIEndpointDispose, MIDIEndpointGetEntity, MIDIEndpointRef, MIDIEntityRef, MIDIEventList,
    MIDIEventPacket, MIDIGetDestination, MIDIGetNumberOfDestinations, MIDIGetNumberOfSources,
    MIDIGetSource, MIDIInputPortCreateWithProtocol, MIDINotification, MIDINotificationMessageID,
    MIDIObjectGetIntegerProperty, MIDIObjectGetStringProperty, MIDIObjectRef,
    MIDIObjectSetIntegerProperty, MIDIOutputPortCreate, MIDIPortConnectSource,
    MIDIPortDisconnectSource, MIDIPortDispose, MIDIPortRef, MIDIProtocolID, MIDIReceivedEventList,
    MIDISendEventList, MIDISourceCreateWithProtocol, kMIDIPropertyDisplayName,
    kMIDIPropertyManufacturer, kMIDIPropertyName, kMIDIPropertyOffline, kMIDIPropertyPrivate,
    kMIDIPropertyProtocolID, kMIDIPropertyUniqueID,
};

use super::{
    Midi1Decoder, VirtualEndpoint, check, event_list_len, event_packets, for_each_outgoing_ump,
    parse_port_id, port_id, received_time_ns, send_timestamp, source_timestamp, virtual_unique_id,
};
use crate::port_poller::diff_ports;
use crate::virtual_port_config::VirtualPortConfig;
use crate::{
    MidiBackend, MidiBackendKind, MidiData, MidiDirection, MidiHotplug, MidiInputConnection,
    MidiInputHandler, MidiIoError, MidiOutputConnection, MidiPortId, MidiPortInfo, TimestampedMidi,
};

/// Words in CoreMIDI's fixed-size `MIDIEventPacket`.
const PACKET_WORDS: usize = 64;

fn poisoned() -> MidiIoError {
    MidiIoError::Backend {
        code: 0,
        message: "CoreMIDI: internal lock poisoned".into(),
    }
}

// ---------------------------------------------------------------------------------------------
// Properties and port listing
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum Property {
    UniqueId,
    Name,
    DisplayName,
    Manufacturer,
    Offline,
    Private,
    Protocol,
}

fn property_key(property: Property) -> &'static CFString {
    // SAFETY: the keys are immutable CFString constants exported by CoreMIDI and live for the
    // whole process; reading them has no other precondition.
    unsafe {
        match property {
            Property::UniqueId => kMIDIPropertyUniqueID,
            Property::Name => kMIDIPropertyName,
            Property::DisplayName => kMIDIPropertyDisplayName,
            Property::Manufacturer => kMIDIPropertyManufacturer,
            Property::Offline => kMIDIPropertyOffline,
            Property::Private => kMIDIPropertyPrivate,
            Property::Protocol => kMIDIPropertyProtocolID,
        }
    }
}

fn int_property(object: MIDIObjectRef, property: Property) -> Option<i32> {
    let mut value = 0i32;
    // SAFETY: `value` is a live local that the call writes once.
    let status = unsafe {
        MIDIObjectGetIntegerProperty(object, property_key(property), NonNull::from(&mut value))
    };
    (status == 0).then_some(value)
}

fn string_property(object: MIDIObjectRef, property: Property) -> Option<String> {
    let mut value: *const CFString = ptr::null();
    // SAFETY: `value` is a live local that the call writes once.
    let status = unsafe {
        MIDIObjectGetStringProperty(object, property_key(property), NonNull::from(&mut value))
    };
    let value = NonNull::new(value.cast_mut()).filter(|_| status == 0)?;
    // SAFETY: on success CoreMIDI hands over a string the caller must release; `CFRetained`
    // takes that reference and releases it when dropped.
    let value = unsafe { CFRetained::from_raw(value) };
    Some(value.to_string())
}

/// The endpoints of one direction: sources for inputs, destinations for outputs.
fn endpoints(direction: MidiDirection) -> Vec<MIDIEndpointRef> {
    // SAFETY: plain queries; an index that went stale since the count was read returns 0,
    // which is skipped.
    unsafe {
        match direction {
            MidiDirection::Input => (0..MIDIGetNumberOfSources())
                .map(|i| MIDIGetSource(i))
                .filter(|e| *e != 0)
                .collect(),
            MidiDirection::Output => (0..MIDIGetNumberOfDestinations())
                .map(|i| MIDIGetDestination(i))
                .filter(|e| *e != 0)
                .collect(),
        }
    }
}

/// Whether the endpoint belongs to no entity, that is, an application created it.
fn is_virtual(endpoint: MIDIEndpointRef) -> bool {
    let mut entity: MIDIEntityRef = 0;
    // SAFETY: `entity` is a live local that the call writes once.
    let status = unsafe { MIDIEndpointGetEntity(endpoint, &mut entity) };
    status != 0 || entity == 0
}

fn describe(endpoint: MIDIEndpointRef, direction: MidiDirection) -> Option<MidiPortInfo> {
    if int_property(endpoint, Property::Offline).is_some_and(|v| v != 0)
        || int_property(endpoint, Property::Private).is_some_and(|v| v != 0)
    {
        return None;
    }
    let unique_id = int_property(endpoint, Property::UniqueId)?;
    let id = port_id(unique_id);
    let name = string_property(endpoint, Property::DisplayName)
        .or_else(|| string_property(endpoint, Property::Name))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| id.0.clone());
    Some(MidiPortInfo {
        id,
        name,
        direction,
        backend: MidiBackendKind::CoreMidi,
        manufacturer: string_property(endpoint, Property::Manufacturer).filter(|m| !m.is_empty()),
        supports_midi2: int_property(endpoint, Property::Protocol) == Some(2),
        is_virtual: is_virtual(endpoint),
    })
}

fn list_ports(direction: MidiDirection) -> Vec<(MIDIEndpointRef, MidiPortInfo)> {
    endpoints(direction)
        .into_iter()
        .filter_map(|e| describe(e, direction).map(|info| (e, info)))
        .collect()
}

fn all_ports() -> Vec<MidiPortInfo> {
    [MidiDirection::Input, MidiDirection::Output]
        .into_iter()
        .flat_map(list_ports)
        .map(|(_, info)| info)
        .collect()
}

fn find_endpoint(
    direction: MidiDirection,
    id: &MidiPortId,
) -> Result<(MIDIEndpointRef, MidiPortInfo), MidiIoError> {
    let unique_id = parse_port_id(id).ok_or_else(|| MidiIoError::PortNotFound(id.0.clone()))?;
    let wanted = port_id(unique_id);
    list_ports(direction)
        .into_iter()
        .find(|(_, info)| info.id == wanted)
        .ok_or_else(|| MidiIoError::PortNotFound(id.0.clone()))
}

// ---------------------------------------------------------------------------------------------
// Client and hot-plug
// ---------------------------------------------------------------------------------------------

/// The process's CoreMIDI client, 0 until the first backend creates it.
static CLIENT: Mutex<MIDIClientRef> = Mutex::new(0);

/// The registered hot-plug handlers; the backend owning one keeps it alive.
static HOTPLUG: Mutex<Vec<Weak<Hotplug>>> = Mutex::new(Vec::new());

struct Hotplug {
    handler: Box<dyn Fn(MidiHotplug) + Send + Sync>,
    /// The ports at the last report.
    known: Mutex<Vec<MidiPortInfo>>,
}

/// The thread whose run loop receives the client's notifications; it lives as long as the
/// process (kept here, never detached; CoreMIDI has no way to stop delivering to a run loop).
static NOTIFY_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

fn shared_client() -> Result<MIDIClientRef, MidiIoError> {
    let mut client = CLIENT.lock().map_err(|_| poisoned())?;
    if *client == 0 {
        // CoreMIDI calls the notify block on the run loop that was current when the client was
        // created. The backend is often created on a short-lived worker (bounded start) or a
        // thread with no running run loop, where hot-plug would never be reported, so the client
        // is created on a thread of its own that keeps its run loop running.
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("hyperion-coremidi-notify".into())
            .spawn(move || {
                let created = create_client();
                let ok = created.is_ok();
                let _ = tx.send(created);
                if ok {
                    run_notify_loop();
                }
            })
            .map_err(|e| MidiIoError::Backend {
                code: 0,
                message: format!("CoreMIDI: notify thread: {e}"),
            })?;
        let created = rx.recv().map_err(|_| MidiIoError::Backend {
            code: 0,
            message: "CoreMIDI: notify thread ended".into(),
        })?;
        if let Ok(mut kept) = NOTIFY_THREAD.lock() {
            *kept = Some(thread);
        }
        *client = created?;
    }
    Ok(*client)
}

fn create_client() -> Result<MIDIClientRef, MidiIoError> {
    let name = CFString::from_str("HyperION");
    let notify = RcBlock::new(|message: NonNull<MIDINotification>| {
        let _ = catch_unwind(AssertUnwindSafe(|| on_notification(message)));
    });
    let mut created: MIDIClientRef = 0;
    // SAFETY: `created` is a live local the call writes once. CoreMIDI copies the block (block
    // convention for stored callbacks), so dropping `notify` here is fine.
    let status = unsafe {
        MIDIClientCreateWithBlock(&name, NonNull::from(&mut created), RcBlock::as_ptr(&notify))
    };
    check(status, "MIDIClientCreate", None)?;
    Ok(created)
}

/// Runs this thread's run loop for the rest of the process, so notifications are delivered.
fn run_notify_loop() {
    use objc2_core_foundation::{CFRunLoop, CFRunLoopRunResult, kCFRunLoopDefaultMode};
    loop {
        // SAFETY: reading CoreFoundation's exported mode constant has no precondition.
        let mode = unsafe { kCFRunLoopDefaultMode };
        if CFRunLoop::run_in_mode(mode, 1.0, false) == CFRunLoopRunResult::Finished {
            // No source on the run loop yet: do not spin.
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

/// The client's notify block (a CoreMIDI thread).
fn on_notification(message: NonNull<MIDINotification>) {
    // SAFETY: CoreMIDI passes a valid notification that lives for the duration of the call.
    let id = unsafe { message.as_ref() }.messageID;
    if matches!(
        id,
        MIDINotificationMessageID::MsgObjectAdded
            | MIDINotificationMessageID::MsgObjectRemoved
            | MIDINotificationMessageID::MsgSetupChanged
    ) {
        report_changes();
    }
}

/// Lists the ports and reports the difference to each registered handler.
fn report_changes() {
    let listeners: Vec<Arc<Hotplug>> = match HOTPLUG.lock() {
        Ok(mut registry) => {
            registry.retain(|w| w.strong_count() > 0);
            registry.iter().filter_map(Weak::upgrade).collect()
        }
        Err(_) => return,
    };
    if listeners.is_empty() {
        return;
    }
    let now = all_ports();
    for listener in listeners {
        if let Ok(mut known) = listener.known.lock() {
            diff_ports(&known, &now, &mut |event| (listener.handler)(event));
            known.clone_from(&now);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------------------------

/// What a receive block feeds: the handler and the decoder state of one input.
struct InputSink {
    handler: Box<dyn MidiInputHandler>,
    decoder: Midi1Decoder,
}

type ReceiveBlock = RcBlock<dyn Fn(NonNull<MIDIEventList>, *mut c_void)>;

fn receive_block(sink: Arc<Mutex<InputSink>>) -> ReceiveBlock {
    RcBlock::new(move |list: NonNull<MIDIEventList>, _source: *mut c_void| {
        let _ = catch_unwind(AssertUnwindSafe(|| receive(list, &sink)));
    })
}

/// Hands one received event list to the handler (CoreMIDI's receive thread).
fn receive(list: NonNull<MIDIEventList>, sink: &Mutex<InputSink>) {
    let now_ns = HostTime::now().as_nanos();
    let base: *const u32 = list.as_ptr().cast_const().cast();
    // SAFETY: CoreMIDI passes a valid, 4-byte aligned event list that lives for the whole call.
    // `event_list_len` reads only the header and the packet headers, each inside the part of
    // the list measured so far, and the slice covers exactly the list.
    let words = unsafe { std::slice::from_raw_parts(base, event_list_len(|i| base.add(i).read())) };
    hyperion_rt::no_alloc::note_blocking_call();
    let Ok(mut sink) = sink.lock() else {
        return;
    };
    let InputSink { handler, decoder } = &mut *sink;
    for (ticks, packet) in event_packets(words) {
        let host_time_ns =
            received_time_ns(ticks, now_ns, |t| HostTime::from_native_ticks(t).as_nanos());
        let dropped = decoder.decode(packet, &mut |data| {
            handler.on_message(TimestampedMidi { host_time_ns, data });
        });
        for _ in 0..dropped {
            handler.on_error(MidiIoError::InvalidMessage);
        }
    }
}

/// An open input: an input port connected to one source.
struct CoreMidiInput {
    info: MidiPortInfo,
    port: MIDIPortRef,
    source: MIDIEndpointRef,
    connected: bool,
    /// Also owned by the port's receive block; kept here so the handler is dropped with the
    /// connection at the latest.
    _sink: Arc<Mutex<InputSink>>,
}

impl MidiInputConnection for CoreMidiInput {
    fn port(&self) -> &MidiPortInfo {
        &self.info
    }
}

impl Drop for CoreMidiInput {
    fn drop(&mut self) {
        // SAFETY: plain calls on the port this connection owns; it is not used afterwards.
        unsafe {
            if self.connected {
                let _ = MIDIPortDisconnectSource(self.port, self.source);
            }
            let _ = MIDIPortDispose(self.port);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------------------------

/// A one-packet MIDI 1.0 protocol event list holding `words` (one UMP).
fn event_list(timestamp: u64, words: &[u32]) -> Result<MIDIEventList, MidiIoError> {
    let mut packet = [0u32; PACKET_WORDS];
    packet
        .get_mut(..words.len())
        .ok_or(MidiIoError::InvalidMessage)?
        .copy_from_slice(words);
    Ok(MIDIEventList {
        protocol: MIDIProtocolID::Protocol_1_0,
        numPackets: 1,
        packet: [MIDIEventPacket {
            timeStamp: timestamp,
            wordCount: u32::try_from(words.len()).map_err(|_| MidiIoError::InvalidMessage)?,
            words: packet,
        }],
    })
}

/// An open output: an output port and the destination it sends to.
struct CoreMidiOutput {
    info: MidiPortInfo,
    port: MIDIPortRef,
    destination: MIDIEndpointRef,
}

impl MidiOutputConnection for CoreMidiOutput {
    fn port(&self) -> &MidiPortInfo {
        &self.info
    }

    fn send(
        &mut self,
        data: MidiData<'_>,
        at_host_time_ns: Option<u64>,
    ) -> Result<(), MidiIoError> {
        let timestamp = send_timestamp(at_host_time_ns, |ns| {
            HostTime::from_nanos(ns).to_native_ticks()
        });
        let (port, destination, id) = (self.port, self.destination, &self.info.id);
        for_each_outgoing_ump(data, &mut |words| {
            let mut list = event_list(timestamp, words)?;
            // SAFETY: `list` is a complete one-packet event list on the stack, alive for the
            // call; `port` is the output port this connection owns.
            let status = unsafe { MIDISendEventList(port, destination, NonNull::from(&mut list)) };
            check(status, "MIDISendEventList", Some(id))
        })
    }
}

impl Drop for CoreMidiOutput {
    fn drop(&mut self) {
        // SAFETY: plain call on the port this connection owns; it is not used afterwards.
        let _ = unsafe { MIDIPortDispose(self.port) };
    }
}

// ---------------------------------------------------------------------------------------------
// Backend
// ---------------------------------------------------------------------------------------------

/// The CoreMIDI backend.
pub struct CoreMidiBackend {
    client: MIDIClientRef,
    hotplug: Mutex<Option<Arc<Hotplug>>>,
}

impl std::fmt::Debug for CoreMidiBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreMidiBackend")
            .field("client", &self.client)
            .finish_non_exhaustive()
    }
}

impl CoreMidiBackend {
    /// Opens the backend, creating the process's CoreMIDI client on first use (which may start
    /// the MIDI server). Control thread.
    ///
    /// # Errors
    /// [`MidiIoError::Backend`] when the client cannot be created (MIDI server not running,
    /// no permission).
    pub fn new() -> Result<Self, MidiIoError> {
        Ok(Self {
            client: shared_client()?,
            hotplug: Mutex::new(None),
        })
    }

    /// Creates a virtual port other applications can open: with `config.outputs` a virtual
    /// source that receives what is sent through the returned [`VirtualPort`], with
    /// `config.inputs` a virtual destination whose messages arrive at `handler` (on CoreMIDI's
    /// receive thread). Both are named [`VirtualPortConfig::port_name`] and ask for unique ids
    /// derived from `config.product_instance_id`; when another endpoint holds that id, the one
    /// CoreMIDI assigned stays. Control thread.
    ///
    /// # Errors
    /// [`MidiIoError::Unsupported`] when the configuration offers neither direction;
    /// [`MidiIoError::Backend`] when CoreMIDI refuses an endpoint (nothing stays created).
    pub fn create_virtual_port(
        &self,
        config: &VirtualPortConfig,
        handler: Box<dyn MidiInputHandler>,
    ) -> Result<VirtualPort, MidiIoError> {
        config.block_direction().ok_or(MidiIoError::Unsupported)?;
        let display = config.port_name();
        let name = CFString::from_str(&display);
        // Built first so that a failure below disposes what was already created.
        let mut port = VirtualPort {
            info: MidiPortInfo {
                id: MidiPortId(String::new()),
                name: display,
                direction: MidiDirection::Output,
                backend: MidiBackendKind::CoreMidi,
                manufacturer: Some("HyperION".into()),
                supports_midi2: false,
                is_virtual: true,
            },
            source: None,
            destination: None,
            _sink: None,
        };
        if config.outputs {
            let mut source: MIDIEndpointRef = 0;
            // SAFETY: `source` is a live local the call writes once.
            let status = unsafe {
                MIDISourceCreateWithProtocol(
                    self.client,
                    &name,
                    MIDIProtocolID::Protocol_1_0,
                    NonNull::from(&mut source),
                )
            };
            check(status, "MIDISourceCreateWithProtocol", None)?;
            let wanted = virtual_unique_id(&config.product_instance_id, VirtualEndpoint::Source);
            port.source = Some((source, port_id(claim_unique_id(source, wanted))));
        }
        if config.inputs {
            let sink = Arc::new(Mutex::new(InputSink {
                handler,
                decoder: Midi1Decoder::new(),
            }));
            let block = receive_block(Arc::clone(&sink));
            let mut destination: MIDIEndpointRef = 0;
            // SAFETY: `destination` is a live local the call writes once. CoreMIDI copies the
            // block and keeps it until the endpoint is disposed.
            let status = unsafe {
                MIDIDestinationCreateWithProtocol(
                    self.client,
                    &name,
                    MIDIProtocolID::Protocol_1_0,
                    NonNull::from(&mut destination),
                    RcBlock::as_ptr(&block),
                )
            };
            check(status, "MIDIDestinationCreateWithProtocol", None)?;
            let wanted =
                virtual_unique_id(&config.product_instance_id, VirtualEndpoint::Destination);
            port.destination = Some((destination, port_id(claim_unique_id(destination, wanted))));
            port._sink = Some(sink);
        }
        if let Some((_, id)) = &port.source {
            port.info.id = id.clone();
        } else if let Some((_, id)) = &port.destination {
            port.info.id = id.clone();
            port.info.direction = MidiDirection::Input;
        }
        Ok(port)
    }
}

/// Asks for `wanted` as the endpoint's unique id and returns the id it ends up with.
fn claim_unique_id(endpoint: MIDIEndpointRef, wanted: i32) -> i32 {
    // SAFETY: plain call on an endpoint this client just created. It fails with
    // kMIDIIDNotUnique when another endpoint holds the id; the assigned id then stays.
    let _ =
        unsafe { MIDIObjectSetIntegerProperty(endpoint, property_key(Property::UniqueId), wanted) };
    int_property(endpoint, Property::UniqueId).unwrap_or(wanted)
}

impl MidiBackend for CoreMidiBackend {
    fn kind(&self) -> MidiBackendKind {
        MidiBackendKind::CoreMidi
    }

    fn ports(&self) -> Result<Vec<MidiPortInfo>, MidiIoError> {
        Ok(all_ports())
    }

    fn open_input(
        &self,
        port: &MidiPortId,
        handler: Box<dyn MidiInputHandler>,
    ) -> Result<Box<dyn MidiInputConnection>, MidiIoError> {
        let (source, info) = find_endpoint(MidiDirection::Input, port)?;
        let sink = Arc::new(Mutex::new(InputSink {
            handler,
            decoder: Midi1Decoder::new(),
        }));
        let block = receive_block(Arc::clone(&sink));
        let name = CFString::from_str("HyperION input");
        let mut midi_port: MIDIPortRef = 0;
        // SAFETY: `midi_port` is a live local the call writes once. CoreMIDI copies the block
        // and keeps it until the port is disposed.
        let status = unsafe {
            MIDIInputPortCreateWithProtocol(
                self.client,
                &name,
                MIDIProtocolID::Protocol_1_0,
                NonNull::from(&mut midi_port),
                RcBlock::as_ptr(&block),
            )
        };
        check(status, "MIDIInputPortCreateWithProtocol", Some(port))?;
        let mut connection = CoreMidiInput {
            info,
            port: midi_port,
            source,
            connected: false,
            _sink: sink,
        };
        // SAFETY: plain call on the port just created; no connection refCon is passed.
        let status = unsafe { MIDIPortConnectSource(midi_port, source, ptr::null_mut()) };
        // On failure dropping `connection` disposes the port.
        check(status, "MIDIPortConnectSource", Some(port))?;
        connection.connected = true;
        Ok(Box::new(connection))
    }

    fn open_output(&self, port: &MidiPortId) -> Result<Box<dyn MidiOutputConnection>, MidiIoError> {
        let (destination, info) = find_endpoint(MidiDirection::Output, port)?;
        let name = CFString::from_str("HyperION output");
        let mut midi_port: MIDIPortRef = 0;
        // SAFETY: `midi_port` is a live local the call writes once.
        let status =
            unsafe { MIDIOutputPortCreate(self.client, &name, NonNull::from(&mut midi_port)) };
        check(status, "MIDIOutputPortCreate", Some(port))?;
        Ok(Box::new(CoreMidiOutput {
            info,
            port: midi_port,
            destination,
        }))
    }

    fn set_hotplug_handler(
        &self,
        handler: Box<dyn Fn(MidiHotplug) + Send + Sync>,
    ) -> Result<(), MidiIoError> {
        let listener = Arc::new(Hotplug {
            handler,
            known: Mutex::new(all_ports()),
        });
        {
            let mut registry = HOTPLUG.lock().map_err(|_| poisoned())?;
            registry.retain(|w| w.strong_count() > 0);
            registry.push(Arc::downgrade(&listener));
        }
        // Replacing an earlier handler drops it; its registry entry dies with it.
        *self.hotplug.lock().map_err(|_| poisoned())? = Some(listener);
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Virtual port
// ---------------------------------------------------------------------------------------------

/// An open virtual port. Sends like an output port, through its virtual source; what other
/// applications send to its virtual destination arrives at the handler given to
/// [`CoreMidiBackend::create_virtual_port`]. Dropping it removes both endpoints.
pub struct VirtualPort {
    info: MidiPortInfo,
    source: Option<(MIDIEndpointRef, MidiPortId)>,
    destination: Option<(MIDIEndpointRef, MidiPortId)>,
    /// Also owned by the destination's receive block.
    _sink: Option<Arc<Mutex<InputSink>>>,
}

impl std::fmt::Debug for VirtualPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VirtualPort")
            .field("info", &self.info)
            .field("source", &self.source)
            .field("destination", &self.destination)
            .finish_non_exhaustive()
    }
}

impl VirtualPort {
    /// Port id of the virtual source, the input other applications (and this backend's
    /// [`MidiBackend::open_input`]) open to receive what is sent through this port. `None`
    /// without `config.outputs`.
    #[must_use]
    pub fn client_input_id(&self) -> Option<&MidiPortId> {
        self.source.as_ref().map(|(_, id)| id)
    }

    /// Port id of the virtual destination, the output other applications (and
    /// [`MidiBackend::open_output`]) open to send to the handler. `None` without
    /// `config.inputs`.
    #[must_use]
    pub fn client_output_id(&self) -> Option<&MidiPortId> {
        self.destination.as_ref().map(|(_, id)| id)
    }
}

impl MidiOutputConnection for VirtualPort {
    fn port(&self) -> &MidiPortInfo {
        &self.info
    }

    fn send(
        &mut self,
        data: MidiData<'_>,
        at_host_time_ns: Option<u64>,
    ) -> Result<(), MidiIoError> {
        let Some((source, _)) = self.source else {
            return Err(MidiIoError::Unsupported);
        };
        let timestamp = source_timestamp(
            at_host_time_ns,
            || HostTime::now().to_native_ticks(),
            |ns| HostTime::from_nanos(ns).to_native_ticks(),
        );
        for_each_outgoing_ump(data, &mut |words| {
            let mut list = event_list(timestamp, words)?;
            // SAFETY: `list` is a complete one-packet event list on the stack, alive for the
            // call; `source` is the virtual source this port owns.
            let status = unsafe { MIDIReceivedEventList(source, NonNull::from(&mut list)) };
            check(status, "MIDIReceivedEventList", None)
        })
    }
}

impl Drop for VirtualPort {
    fn drop(&mut self) {
        for (endpoint, _) in [self.source.take(), self.destination.take()]
            .into_iter()
            .flatten()
        {
            // SAFETY: plain call on an endpoint this port created; it is not used afterwards.
            let _ = unsafe { MIDIEndpointDispose(endpoint) };
        }
    }
}
