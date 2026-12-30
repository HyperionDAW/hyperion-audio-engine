//! Virtual MIDI devices: an endpoint of this application that other applications see as a MIDI
//! device.
//!
//! * Windows MIDI Services only (`Windows.Devices.Midi2.Transports.Virtual`, MIT). Optional at
//!   run time: when the SDK runtime, the service or the virtual-device transport is missing,
//!   [`WmsBackend::create_virtual_port`] returns [`MidiIoError::Unsupported`] and nothing else
//!   happens. Nothing is installed or shipped for it.
//! * The service creates two endpoints: the device side, which HyperION opens, and the client
//!   side ([`VirtualPort::client_port_id`]), which other applications open. What HyperION sends
//!   arrives at the clients and what clients send arrives at the [`MidiInputHandler`].
//! * One function block on group 1 (index 0). Its name is the MIDI 1.0 port name older
//!   applications see; it is limited to [`MIDI1_PORT_NAME_UNITS`] UTF-16 units.
//! * Dropping the [`VirtualPort`] closes the connection and the device disappears.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::Foundation::TypedEventHandler;
use windows_core::HSTRING;

use super::bindings::{
    IMidiMessageReceivedEventSource, MidiClock, MidiDeclaredEndpointInfo, MidiEndpointConnection,
    MidiFunctionBlock, MidiFunctionBlockDirection, MidiFunctionBlockRepresentsMidi10Connection,
    MidiFunctionBlockUIHint, MidiGroup, MidiMessageReceivedEventArgs, MidiSession,
    MidiVirtualDevice, MidiVirtualDeviceCreationConfig, MidiVirtualDeviceManager,
};
use super::{PORT_PREFIX, WmsBackend, deliver, failed, send_data, wms_error};
use crate::bounded::{Steps, drop_bounded, run_bounded};
use crate::bounded_backend::CALL_TIMEOUT;
pub use crate::virtual_port_config::{BlockDirection, MIDI1_PORT_NAME_UNITS, VirtualPortConfig};
use crate::{
    MidiBackendKind, MidiData, MidiDirection, MidiInputHandler, MidiIoError, MidiOutputConnection,
    MidiPortId, MidiPortInfo,
};

fn wms_direction(
    direction: BlockDirection,
) -> (MidiFunctionBlockDirection, MidiFunctionBlockUIHint) {
    match direction {
        BlockDirection::Input => (
            MidiFunctionBlockDirection::BlockInput,
            MidiFunctionBlockUIHint::Receiver,
        ),
        BlockDirection::Output => (
            MidiFunctionBlockDirection::BlockOutput,
            MidiFunctionBlockUIHint::Sender,
        ),
        BlockDirection::Bidirectional => (
            MidiFunctionBlockDirection::Bidirectional,
            MidiFunctionBlockUIHint::Bidirectional,
        ),
    }
}

/// Whether this machine can create virtual devices (SDK runtime found, service usable,
/// virtual-device transport present).
#[must_use]
pub fn is_virtual_port_available() -> bool {
    super::is_available() && MidiVirtualDeviceManager::IsTransportAvailable().unwrap_or(false)
}

/// Longest time [`WmsBackend::create_virtual_port`] waits for the service, all steps together.
pub const CREATE_TIMEOUT: Duration = Duration::from_secs(5);

impl WmsBackend {
    /// Creates a virtual device other applications can open and connects HyperION to its device
    /// side. Control thread. Waits at most [`CREATE_TIMEOUT`] in total; the steps run on a
    /// worker thread (`crate::bounded`), traced to stderr with `HYPERION_MIDI_TRACE` set.
    ///
    /// # Errors
    /// [`MidiIoError::Unsupported`] when the virtual-device transport is not available, or the
    /// configuration offers neither direction; [`MidiIoError::Backend`] when the service refuses
    /// the device or the connection; [`MidiIoError::Timeout`] (with the step that was running)
    /// when the service does not answer in time. After a timeout nothing stays registered: the
    /// work stops at its next step and drops what it built, and a device finished late is
    /// closed at once.
    pub fn create_virtual_port(
        &self,
        config: &VirtualPortConfig,
        handler: Box<dyn MidiInputHandler>,
    ) -> Result<VirtualPort, MidiIoError> {
        let direction = config.block_direction().ok_or(MidiIoError::Unsupported)?;
        let session = self.session.clone();
        let config = config.clone();
        run_bounded(
            "virtual port",
            CREATE_TIMEOUT,
            move |steps| build_port(steps, session, &config, direction, handler),
            drop,
        )
    }
}

/// The creation steps, in order. Each `steps.step` call fails once the caller has given up;
/// everything built so far is then dropped (`Connection` disconnects on drop).
fn build_port(
    steps: &Steps,
    session: MidiSession,
    config: &VirtualPortConfig,
    direction: BlockDirection,
    handler: Box<dyn MidiInputHandler>,
) -> Result<VirtualPort, MidiIoError> {
    steps.step("transport available")?;
    if !MidiVirtualDeviceManager::IsTransportAvailable().unwrap_or(false) {
        return Err(MidiIoError::Unsupported);
    }
    steps.step("create device")?;
    let name = HSTRING::from(config.port_name());
    let device = create_device(config, &name, direction).map_err(|e| wms_error(&e))?;
    device.SetSuppressHandledMessages(true);
    let device_side = device.DeviceEndpointDeviceId();
    steps.step("create connection")?;
    let connection = session
        .CreateEndpointConnection(&device_side)
        .ok_or_else(|| failed("no connection to the virtual device"))?;
    let mut connection = Connection {
        session,
        connection,
        token: None,
    };
    steps.step("add device plug-in")?;
    // Without the plug-in the device sends but never receives (and does not answer the
    // service's endpoint discovery).
    connection.connection.AddMessageProcessingPlugin(&device);
    steps.step("register input handler")?;
    let handler = Arc::new(Mutex::new(handler));
    let sink = Arc::clone(&handler);
    let callback =
        TypedEventHandler::<IMidiMessageReceivedEventSource, MidiMessageReceivedEventArgs>::new(
            move |_, args| {
                if let Some(args) = args.as_ref() {
                    deliver(args, &sink);
                }
                Ok(())
            },
        );
    connection.token = Some(
        connection
            .connection
            .MessageReceived(&callback)
            .map_err(|e| wms_error(&e))?,
    );
    steps.step("open connection")?;
    if !connection.connection.Open() {
        return Err(failed("the virtual device did not open"));
    }
    steps.step("client endpoint id")?;
    let client_side =
        MidiVirtualDeviceManager::GetAssociatedClientEndpointDeviceId(device.AssociationId())
            .map(|id| id.to_string_lossy())
            .unwrap_or_default();
    steps.step("send timestamp")?;
    let immediately = MidiClock::TimestampConstantSendImmediately().unwrap_or(0);
    Ok(VirtualPort {
        info: MidiPortInfo {
            id: MidiPortId(format!("{PORT_PREFIX}{device_side}")),
            name: name.to_string_lossy(),
            direction: MidiDirection::Output,
            backend: MidiBackendKind::WindowsMidiServices,
            manufacturer: Some("HyperION".into()),
            supports_midi2: false,
            is_virtual: true,
        },
        client: MidiPortId(format!("{PORT_PREFIX}{client_side}")),
        live: Some(Live {
            connection,
            _device: device,
            _handler: handler,
        }),
        immediately,
    })
}

/// The device-side connection; disconnecting it (on drop) removes the virtual device.
struct Connection {
    session: MidiSession,
    connection: MidiEndpointConnection,
    token: Option<i64>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            let _ = self.connection.RemoveMessageReceived(token);
        }
        self.session
            .DisconnectEndpointConnection(self.connection.ConnectionId());
    }
}

fn create_device(
    config: &VirtualPortConfig,
    name: &HSTRING,
    direction: BlockDirection,
) -> windows_core::Result<MidiVirtualDevice> {
    let endpoint = MidiDeclaredEndpointInfo::new()?;
    endpoint.SetName(name);
    endpoint.SetProductInstanceId(&HSTRING::from(config.product_instance_id.as_str()));
    endpoint.SetSpecificationVersionMajor(1);
    endpoint.SetSpecificationVersionMinor(1);
    endpoint.SetSupportsMidi10Protocol(true);
    endpoint.SetSupportsMidi20Protocol(false);
    endpoint.SetSupportsReceivingJitterReductionTimestamps(false);
    endpoint.SetSupportsSendingJitterReductionTimestamps(false);
    endpoint.SetHasStaticFunctionBlocks(true);
    endpoint.SetDeclaredFunctionBlockCount(1);
    let creation = MidiVirtualDeviceCreationConfig::CreateInstance(
        name,
        &HSTRING::from("HyperION virtual MIDI port"),
        &HSTRING::from("HyperION"),
        &endpoint,
    )?;
    let (block_direction, hint) = wms_direction(direction);
    let block = MidiFunctionBlock::new()?;
    block.SetNumber(0);
    block.SetName(name);
    block.SetIsActive(true);
    block.SetDirection(block_direction);
    block.SetUIHint(hint);
    block.SetRepresentsMidi10Connection(MidiFunctionBlockRepresentsMidi10Connection::Not10);
    block.SetFirstGroup(&MidiGroup::CreateInstance(0)?);
    block.SetGroupCount(1);
    block.SetMidiCIMessageVersionFormat(0);
    block.SetMaxSystemExclusive8Streams(0);
    creation
        .FunctionBlocks()
        .ok_or_else(|| windows_core::Error::from_hresult(windows_core::HRESULT(-2_147_467_261)))?
        .Append(&block)?;
    MidiVirtualDeviceManager::CreateVirtualDevice(&creation)?
        .ok_or_else(|| windows_core::Error::from_hresult(windows_core::HRESULT(-2_147_467_259)))
}

/// An open virtual device. Sends like an output port; what other applications send arrives at
/// the handler given to [`WmsBackend::create_virtual_port`]. Dropping it removes the device,
/// waiting at most [`CALL_TIMEOUT`] (the removal goes on in the background if the service is
/// slower).
pub struct VirtualPort {
    info: MidiPortInfo,
    client: MidiPortId,
    /// `None` only while the port is being dropped.
    live: Option<Live>,
    immediately: u64,
}

/// The service objects of a [`VirtualPort`], closed together on a worker when it is dropped.
struct Live {
    // Declared before the device: the connection is closed first.
    connection: Connection,
    _device: MidiVirtualDevice,
    _handler: Arc<Mutex<Box<dyn MidiInputHandler>>>,
}

impl Drop for VirtualPort {
    fn drop(&mut self) {
        if let Some(live) = self.live.take() {
            let _ = drop_bounded("virtual port close", CALL_TIMEOUT, live);
        }
    }
}

impl std::fmt::Debug for VirtualPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VirtualPort")
            .field("info", &self.info)
            .field("client", &self.client)
            .finish_non_exhaustive()
    }
}

impl VirtualPort {
    /// Port id of the client side, the endpoint other applications open (empty id after the
    /// prefix if the service did not report it).
    #[must_use]
    pub fn client_port_id(&self) -> &MidiPortId {
        &self.client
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
        match &self.live {
            Some(live) => send_data(
                &live.connection.connection,
                self.immediately,
                data,
                at_host_time_ns,
            ),
            None => Err(MidiIoError::Unsupported),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_direction_maps_to_the_function_block() {
        assert_eq!(
            wms_direction(BlockDirection::Output),
            (
                MidiFunctionBlockDirection::BlockOutput,
                MidiFunctionBlockUIHint::Sender
            )
        );
        assert_eq!(
            wms_direction(BlockDirection::Input),
            (
                MidiFunctionBlockDirection::BlockInput,
                MidiFunctionBlockUIHint::Receiver
            )
        );
    }
}
