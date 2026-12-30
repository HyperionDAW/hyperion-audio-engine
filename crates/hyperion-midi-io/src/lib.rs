//! MIDI device backends: Windows MIDI Services (MIDI 2.0) with WinMM fallback,
//! CoreMIDI, ALSA sequencer and virtual ports.
//!
//! Contract:
//! * Input arrives on a backend thread (never the audio thread) and is passed to a
//!   [`MidiInputHandler`] together with a timestamp from the shared `hyperion-rt` host clock.
//!   The engine's handler pushes it into a lock-free queue and maps the timestamp to a sample
//!   offset using the audio stream's `StreamTime::host_time_ns` (`hyperion-audio-io`).
//! * Output can be scheduled ahead with a host-clock timestamp for jitter-free hardware timing.

use core::fmt;

pub mod alsa_seq;
pub mod bounded;
pub mod bounded_backend;
#[cfg(target_os = "macos")]
pub mod coremidi;
// Elsewhere only the platform-independent decoding is built, for its tests.
#[cfg(all(test, not(target_os = "macos")))]
mod coremidi;
pub mod host_clock;
pub mod ids;
pub mod input_watch;
pub mod port_poller;
pub mod queue;
pub mod rt_sender;
pub mod sender;
pub mod sync_output;
pub mod virtual_backend;
pub mod virtual_port_config;
#[cfg(windows)]
pub mod winmm;
#[cfg(windows)]
pub mod wms;

pub use host_clock::{HostClock, SystemClock};

/// Backend family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MidiBackendKind {
    /// Windows MIDI Services (MIDI 1.0 + 2.0, high-resolution timestamps).
    WindowsMidiServices,
    /// Legacy Windows multimedia MIDI.
    WinMm,
    /// macOS CoreMIDI.
    CoreMidi,
    /// Linux ALSA sequencer.
    AlsaSeq,
    /// JACK MIDI.
    Jack,
    /// In-process virtual ports (tests, inter-app routing).
    Virtual,
}

/// Stable port identifier (persisted in settings).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MidiPortId(pub String);

/// Port direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MidiDirection {
    /// Messages come from the device.
    Input,
    /// Messages go to the device.
    Output,
}

/// Port description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MidiPortInfo {
    /// Identifier.
    pub id: MidiPortId,
    /// Display name.
    pub name: String,
    /// Direction.
    pub direction: MidiDirection,
    /// Backend family.
    pub backend: MidiBackendKind,
    /// Manufacturer, if known.
    pub manufacturer: Option<String>,
    /// Endpoint speaks MIDI 2.0 (UMP) natively.
    pub supports_midi2: bool,
    /// Created by software rather than hardware.
    pub is_virtual: bool,
}

/// Message payload as received or sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MidiData<'a> {
    /// One complete MIDI 1.0 message (SysEx including F0..F7).
    Midi1(&'a [u8]),
    /// One complete Universal MIDI Packet (1..=4 words).
    Ump(&'a [u32]),
}

/// A message with its host-clock timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimestampedMidi<'a> {
    /// Host clock time (ns, `hyperion-rt` clock) at which the message was received.
    pub host_time_ns: u64,
    /// Payload.
    pub data: MidiData<'a>,
}

/// Hot-plug notifications.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MidiHotplug {
    /// A port appeared.
    Added(MidiPortInfo),
    /// A port disappeared.
    Removed(MidiPortId),
}

/// Errors from MIDI backends.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MidiIoError {
    /// Operation not supported.
    Unsupported,
    /// Port not found.
    PortNotFound(String),
    /// Port in use.
    PortBusy(String),
    /// Malformed message.
    InvalidMessage,
    /// Backend error.
    Backend {
        /// Native error code.
        code: i64,
        /// Description.
        message: String,
    },
    /// A blocking set-up call did not finish in time; whatever it had created was removed.
    Timeout {
        /// What was being set up (for example `"virtual port"`).
        operation: String,
        /// The step that was running when the time ran out.
        step: String,
    },
}

impl fmt::Display for MidiIoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("operation not supported by this MIDI backend"),
            Self::PortNotFound(id) => write!(f, "MIDI port not found: {id}"),
            Self::PortBusy(id) => write!(f, "MIDI port busy: {id}"),
            Self::InvalidMessage => f.write_str("invalid MIDI message"),
            Self::Backend { code, message } => write!(f, "MIDI backend error {code:#x}: {message}"),
            Self::Timeout { operation, step } => {
                write!(f, "MIDI {operation} timed out (step: {step})")
            }
        }
    }
}

impl std::error::Error for MidiIoError {}

/// Receives input on the backend's thread. Must not block (push into a lock-free queue).
pub trait MidiInputHandler: Send + 'static {
    /// One complete message.
    fn on_message(&mut self, message: TimestampedMidi<'_>);
    /// A non-fatal input error (dropped data, parser resync).
    fn on_error(&mut self, _error: MidiIoError) {}
}

/// An open input port. Dropping it closes the port.
pub trait MidiInputConnection: Send {
    /// Port description.
    fn port(&self) -> &MidiPortInfo;
}

/// An open output port. Dropping it closes the port.
pub trait MidiOutputConnection: Send {
    /// Port description.
    fn port(&self) -> &MidiPortInfo;
    /// Sends a message now (`at_host_time_ns == None`) or schedules it for the given host time.
    fn send(&mut self, data: MidiData<'_>, at_host_time_ns: Option<u64>)
    -> Result<(), MidiIoError>;
}

/// A MIDI driver family.
pub trait MidiBackend: Send + Sync {
    /// Backend family.
    fn kind(&self) -> MidiBackendKind;
    /// Lists ports.
    fn ports(&self) -> Result<Vec<MidiPortInfo>, MidiIoError>;
    /// Opens an input port.
    fn open_input(
        &self,
        port: &MidiPortId,
        handler: Box<dyn MidiInputHandler>,
    ) -> Result<Box<dyn MidiInputConnection>, MidiIoError>;
    /// Opens an output port.
    fn open_output(&self, port: &MidiPortId) -> Result<Box<dyn MidiOutputConnection>, MidiIoError>;
    /// Registers a hot-plug handler (called on a backend thread).
    fn set_hotplug_handler(
        &self,
        _handler: Box<dyn Fn(MidiHotplug) + Send + Sync>,
    ) -> Result<(), MidiIoError> {
        Err(MidiIoError::Unsupported)
    }
}

/// Which hardware backend [`open_platform_backend`] uses. Stored in the user's
/// settings under [`MidiBackendMode::SETTING_KEY`]; the default is [`Auto`](Self::Auto).
/// Only Windows has a choice; elsewhere every mode means the platform backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MidiBackendMode {
    /// Windows MIDI Services when its service runs and its runtime loads, otherwise WinMM.
    #[default]
    Auto,
    /// Always WinMM.
    WinMm,
    /// Windows MIDI Services; falls back to WinMM (with the reason) when it cannot open.
    WindowsMidiServices,
}

impl MidiBackendMode {
    /// Settings key of the backend choice.
    pub const SETTING_KEY: &'static str = "midiBackend";

    /// The value stored under [`SETTING_KEY`](Self::SETTING_KEY).
    #[must_use]
    pub const fn as_setting(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::WinMm => "winmm",
            Self::WindowsMidiServices => "wms",
        }
    }

    /// Parses a stored value; unknown or missing values mean [`Auto`](Self::Auto).
    #[must_use]
    pub fn from_setting(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some(v) if v.eq_ignore_ascii_case("winmm") => Self::WinMm,
            Some(v) if v.eq_ignore_ascii_case("wms") => Self::WindowsMidiServices,
            _ => Self::Auto,
        }
    }
}

/// The hardware backend [`open_platform_backend`] chose.
pub struct PlatformBackend {
    /// The backend.
    pub backend: Box<dyn MidiBackend>,
    /// Why Windows MIDI Services was not used although the mode allowed it (for the
    /// diagnostics log); `None` when the mode's first choice opened.
    pub fallback: Option<MidiIoError>,
}

impl fmt::Debug for PlatformBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlatformBackend")
            .field("backend", &self.backend.kind())
            .field("fallback", &self.fallback)
            .finish()
    }
}

/// Opens the hardware backend of this platform for `mode`, or `None` where no backend exists
/// yet (or, on macOS, when the CoreMIDI client cannot be created). On macOS every mode means
/// CoreMIDI. On Windows, [`Auto`](MidiBackendMode::Auto) and
/// [`WindowsMidiServices`](MidiBackendMode::WindowsMidiServices) try Windows MIDI Services
/// (the runtime the user installed from Microsoft; the application does not ship it) and fall
/// back to WinMM, reporting why in [`PlatformBackend::fallback`]. WinMM inputs are timestamped
/// with `clock`; Windows MIDI Services inputs carry the service's own host-clock timestamps.
/// On Linux it is the ALSA sequencer (`None` when the sequencer cannot be opened).
/// Control thread; call at startup or when the setting changes.
///
/// Never blocks for long: starting Windows MIDI Services waits at most
/// [`bounded_backend::CALL_TIMEOUT`] (then WinMM, with [`MidiIoError::Timeout`] as the fallback
/// reason), creating the CoreMIDI client waits as long (then `None`), and the backend comes
/// wrapped in [`bounded_backend::BoundedBackend`], so a hung driver or service makes calls fail
/// with [`MidiIoError::Timeout`] instead of freezing.
#[allow(
    unused_variables,
    reason = "mode and clock are only used by backends that exist"
)]
pub fn open_platform_backend(
    mode: MidiBackendMode,
    clock: std::sync::Arc<dyn HostClock>,
) -> Option<PlatformBackend> {
    #[cfg(windows)]
    {
        let fallback = match mode {
            MidiBackendMode::WinMm => None,
            MidiBackendMode::Auto | MidiBackendMode::WindowsMidiServices => {
                match bounded::run_bounded(
                    "Windows MIDI Services start",
                    bounded_backend::CALL_TIMEOUT,
                    |_| wms::WmsBackend::new(),
                    drop,
                ) {
                    Ok(backend) => {
                        return Some(PlatformBackend {
                            backend: Box::new(bounded_backend::BoundedBackend::new(Box::new(
                                backend,
                            ))),
                            fallback: None,
                        });
                    }
                    Err(error) => Some(error),
                }
            }
        };
        Some(PlatformBackend {
            backend: Box::new(bounded_backend::BoundedBackend::new(Box::new(
                winmm::WinMmBackend::new(clock),
            ))),
            fallback,
        })
    }
    #[cfg(target_os = "macos")]
    {
        bounded::run_bounded(
            "CoreMIDI start",
            bounded_backend::CALL_TIMEOUT,
            |_| coremidi::CoreMidiBackend::new(),
            drop,
        )
        .ok()
        .map(|backend| PlatformBackend {
            backend: Box::new(bounded_backend::BoundedBackend::new(Box::new(backend))),
            fallback: None,
        })
    }
    #[cfg(target_os = "linux")]
    {
        alsa_seq::AlsaSeqBackend::new(clock)
            .ok()
            .map(|backend| PlatformBackend {
                backend: Box::new(bounded_backend::BoundedBackend::new(Box::new(backend))),
                fallback: None,
            })
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// [`open_platform_backend`] in [`Auto`](MidiBackendMode::Auto) mode, without the fallback
/// reason.
pub fn platform_backend(clock: std::sync::Arc<dyn HostClock>) -> Option<Box<dyn MidiBackend>> {
    open_platform_backend(MidiBackendMode::Auto, clock).map(|p| p.backend)
}

#[cfg(test)]
mod mode_tests {
    use super::*;

    #[test]
    fn setting_values_round_trip_and_default_to_auto() {
        for mode in [
            MidiBackendMode::Auto,
            MidiBackendMode::WinMm,
            MidiBackendMode::WindowsMidiServices,
        ] {
            assert_eq!(MidiBackendMode::from_setting(Some(mode.as_setting())), mode);
        }
        assert_eq!(MidiBackendMode::from_setting(None), MidiBackendMode::Auto);
        assert_eq!(
            MidiBackendMode::from_setting(Some("coremidi")),
            MidiBackendMode::Auto
        );
        assert_eq!(
            MidiBackendMode::from_setting(Some(" WinMM ")),
            MidiBackendMode::WinMm
        );
        assert_eq!(MidiBackendMode::default(), MidiBackendMode::Auto);
    }

    #[cfg(windows)]
    #[test]
    fn winmm_mode_never_tries_wms() {
        let chosen =
            open_platform_backend(MidiBackendMode::WinMm, std::sync::Arc::new(SystemClock))
                .expect("windows has a backend");
        assert_eq!(chosen.backend.kind(), MidiBackendKind::WinMm);
        assert!(chosen.fallback.is_none());
    }

    #[cfg(windows)]
    #[test]
    fn auto_mode_uses_wms_or_says_why_not() {
        let chosen = open_platform_backend(MidiBackendMode::Auto, std::sync::Arc::new(SystemClock))
            .expect("windows has a backend");
        match chosen.backend.kind() {
            MidiBackendKind::WindowsMidiServices => assert!(chosen.fallback.is_none()),
            MidiBackendKind::WinMm => assert!(chosen.fallback.is_some()),
            other => panic!("unexpected backend {other:?}"),
        }
    }
}
