//! Audio device backends: WASAPI (exclusive + low-latency shared),
//! CoreAudio, ALSA and a deterministic null device for tests; PipeWire and JACK are
//! experimental skeletons.
//!
//! Contract:
//! * An [`AudioBackend`] enumerates devices and opens one duplex [`AudioStream`].
//! * The backend's real-time thread calls [`AudioCallback::process`] once per device period with
//!   planar `f32` audio. Sample-format conversion (int16/24/32, interleaving, channel selection)
//!   is the backend's job and must itself be real-time safe.
//! * The callback thread is promoted by the backend (MMCSS "Pro Audio", os_workgroup, SCHED_FIFO)
//!   using `hyperion-rt`; timestamps use the shared `hyperion-rt` host clock so MIDI and audio align.
//! * [`StreamEvent`]s are never delivered on the real-time thread.
//!
//! Backends in this crate:
//! * [`null::NullBackend`] — software-clocked device (real-time pace, free-running or manually
//!   stepped) and [`sim::OfflineRunner`] for synchronous, deterministic tests.
//! * [`fake::FakeBackend`] — programmable simulated devices with fault injection (xruns, device
//!   loss, sample-rate/buffer-size changes, stalls, clock drift) for engine and device-manager tests.
//! * `wasapi::WasapiBackend` (Windows) — exclusive, shared and low-latency shared WASAPI streams.
//! * `coreaudio::CoreAudioBackend` (macOS) — HAL IOProc streams on one device or two devices
//!   bridged by a FIFO.
//! * `alsa::AlsaBackend` (Linux) — ALSA PCM devices (`hw:`, `plughw:`, `default`, hints),
//!   read/write interleaved streams on a promoted device thread.
//! * `jack`, `pipewire` — skeletons on their platforms (not filled in yet).
//! * [`convert`] — real-time safe sample-format conversion shared by the hardware backends.
//! * [`manager`] — device manager: legacy `audio_settings.xml`, startup fallback, watchdog,
//!   callback telemetry.

use core::fmt;

use hyperion_core::{AudioView, AudioViewMut};

#[cfg(any(target_os = "linux", test, doc))]
pub mod alsa;
pub mod channel_map;
pub mod convert;
#[cfg(any(target_os = "macos", test, doc))]
pub mod coreaudio;
mod events;
pub mod fake;
pub mod floor;
pub mod hwio;
#[cfg(any(target_os = "linux", test, doc))]
pub mod jack;
pub mod latency;
pub mod manager;
pub mod negotiate;
pub mod null;
pub mod open_marker;
#[cfg(any(target_os = "linux", test, doc))]
pub mod pipewire;
pub mod sim;
#[cfg(any(target_os = "linux", test, doc))]
mod skeleton;
pub mod wasapi;

mod rt_support;

pub use fake::{FakeBackend, FakeController};
pub use manager::{
    BufferFallback, DeviceConfig, DeviceManager, DeviceType, ManagerEvent, Notice, OutputMute,
};
pub use null::NullBackend;
pub use open_marker::{DriverSafety, DriverShield, OpenMarker, Opening};
pub use sim::{
    CapturedAudio, OfflineRunner, Pacing, SimDevice, SimInput, SimStream, SimStreamHandle,
    StreamStats,
};
#[cfg(windows)]
pub use wasapi::WasapiBackend;
pub use wasapi::{LatencyRule, WasapiMode};

/// Backend family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BackendKind {
    /// Windows Audio Session API.
    Wasapi,
    /// macOS Core Audio (HAL).
    CoreAudio,
    /// Linux ALSA.
    Alsa,
    /// JACK Audio Connection Kit.
    Jack,
    /// PipeWire native.
    PipeWire,
    /// Android AAudio.
    AAudio,
    /// Deterministic in-process device for tests and offline use.
    Null,
}

/// Stable, backend-specific device identifier (persisted in settings).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeviceId(pub String);

/// One hardware channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelInfo {
    /// Zero-based channel index on the device.
    pub index: u16,
    /// Driver-provided channel name.
    pub name: String,
}

/// Supported period sizes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BufferSizes {
    /// Contiguous range (`granularity == 0` means powers of two only).
    Range {
        /// Smallest period.
        min: u32,
        /// Largest period.
        max: u32,
        /// Step between sizes, 0 = powers of two.
        granularity: u32,
        /// Driver-preferred period.
        preferred: u32,
    },
    /// Explicit list.
    List(Vec<u32>),
}

/// Device description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Identifier.
    pub id: DeviceId,
    /// Display name.
    pub name: String,
    /// Backend family.
    pub backend: BackendKind,
    /// Input channels.
    pub inputs: Vec<ChannelInfo>,
    /// Output channels.
    pub outputs: Vec<ChannelInfo>,
    /// Supported sample rates (Hz).
    pub sample_rates: Vec<u32>,
    /// Supported period sizes.
    pub buffer_sizes: BufferSizes,
    /// Current/default sample rate.
    pub default_sample_rate: u32,
    /// System default input device.
    pub is_default_input: bool,
    /// System default output device.
    pub is_default_output: bool,
    /// Exclusive mode available (WASAPI).
    pub supports_exclusive: bool,
    /// Driver control panel available.
    pub has_control_panel: bool,
}

/// Device sharing mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ShareMode {
    /// Exclusive access (lowest latency).
    #[default]
    Exclusive,
    /// Shared with the system mixer.
    Shared,
}

/// Requested stream configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamConfig {
    /// Input device (`None` = output only). Some drivers need the same device for both
    /// directions.
    pub input_device: Option<DeviceId>,
    /// Output device (`None` = input only).
    pub output_device: Option<DeviceId>,
    /// Sample rate (Hz).
    pub sample_rate: u32,
    /// Period size in frames; 0 = the device's default period (the WASAPI default device
    /// period). [`StreamInfo::buffer_frames`] reports the size in use.
    pub buffer_frames: u32,
    /// Active input channel indices.
    pub input_channels: Vec<u16>,
    /// Active output channel indices.
    pub output_channels: Vec<u16>,
    /// Sharing mode (WASAPI).
    pub share_mode: ShareMode,
}

/// Configuration the device actually runs with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamInfo {
    /// Backend family.
    pub backend: BackendKind,
    /// Sample rate (Hz).
    pub sample_rate: u32,
    /// Period size in frames.
    pub buffer_frames: u32,
    /// Active input channel indices (order of `AudioIo::input` channels).
    pub input_channels: Vec<u16>,
    /// Active output channel indices (order of `AudioIo::output` channels).
    pub output_channels: Vec<u16>,
    /// Total input latency in frames as reported by the driver (incl. safety offsets).
    pub input_latency_frames: u32,
    /// Total output latency in frames as reported by the driver (incl. safety offsets).
    pub output_latency_frames: u32,
}

/// Timing of one device period.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StreamTime {
    /// Device frame counter at the first frame of this period.
    pub sample_position: u64,
    /// Host clock (ns, `hyperion-rt` clock) associated with the start of this period.
    pub host_time_ns: u64,
    /// Frames were lost since the previous period (xrun, device reset).
    pub discontinuity: bool,
}

/// Audio handed to the callback for one period.
#[derive(Debug)]
pub struct AudioIo<'b> {
    /// Frames in this period.
    pub frames: u32,
    /// Captured input (planar f32), one channel per active input.
    pub input: AudioView<'b>,
    /// Output to fill completely (contents on entry are unspecified).
    pub output: AudioViewMut<'b>,
    /// Timing.
    pub time: StreamTime,
}

/// Real-time callback implemented by the engine.
pub trait AudioCallback: Send + 'static {
    /// Called on the device thread once per period. Must be real-time safe and must write every
    /// output sample.
    fn process(&mut self, io: &mut AudioIo<'_>);
}

impl<T: AudioCallback + ?Sized> AudioCallback for Box<T> {
    fn process(&mut self, io: &mut AudioIo<'_>) {
        (**self).process(io);
    }
}

/// Adapts a closure into an [`AudioCallback`] (handy in tests and examples).
///
/// ```
/// use hyperion_audio_io::{AudioCallback, CallbackFn};
/// let cb = CallbackFn(|io: &mut hyperion_audio_io::AudioIo<'_>| io.output.clear());
/// let _boxed: Box<dyn AudioCallback> = Box::new(cb);
/// ```
pub struct CallbackFn<F>(pub F);

impl<F> AudioCallback for CallbackFn<F>
where
    F: FnMut(&mut AudioIo<'_>) + Send + 'static,
{
    fn process(&mut self, io: &mut AudioIo<'_>) {
        (self.0)(io);
    }
}

impl<F> fmt::Debug for CallbackFn<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CallbackFn")
    }
}

/// Asynchronous stream notifications (delivered on a non-real-time thread).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StreamEvent {
    /// Input and/or output under/overrun detected.
    Xrun {
        /// Input overrun.
        input: bool,
        /// Output underrun.
        output: bool,
    },
    /// Driver asked for a full reset; the stream must be reopened.
    ResetRequested,
    /// Driver latencies changed; re-read [`AudioStream::info`].
    LatencyChanged,
    /// Driver changed the period size.
    BufferSizeChanged {
        /// New period size.
        frames: u32,
    },
    /// Driver changed the sample rate.
    SampleRateChanged {
        /// New rate in Hz.
        sample_rate: u32,
    },
    /// The device disappeared.
    DeviceLost,
    /// The set of available devices changed (hot-plug).
    DevicesChanged,
    /// The operating system's default input and/or output device changed. Streams keep running on
    /// their device; a device manager that follows the default reopens.
    DefaultDeviceChanged {
        /// The default input (capture) device changed.
        input: bool,
        /// The default output (render) device changed.
        output: bool,
    },
    /// The audio callback panicked. The backend silenced the output, stopped calling the callback
    /// and invalidated the stream; it must be reopened with a fresh callback.
    CallbackPanicked,
    /// The device clock fell behind real time over a measuring window (WASAPI exclusive mode:
    /// a driver that pauses its clock while it starves, typically because the period is shorter
    /// than the hardware buffer). Also reported as an output [`StreamEvent::Xrun`]. A device
    /// manager may reopen with a larger buffer.
    ClockStalled,
}

/// Errors from backends.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AudioIoError {
    /// Operation not supported by this backend.
    Unsupported,
    /// Device id not found.
    DeviceNotFound(String),
    /// Device in use by another application or exclusive stream.
    DeviceBusy(String),
    /// Invalid or unsupported configuration.
    InvalidConfig(String),
    /// Backend/driver error code.
    Backend {
        /// Native error code (HRESULT, OSStatus, errno).
        code: i64,
        /// Description.
        message: String,
    },
    /// The stream can no longer run (device lost, format changed by the driver, callback panic);
    /// close it and open a new one.
    StreamInvalidated,
    /// The driver crashed inside a call while it was opening or starting. The program survived it
    /// (see [`open_marker::DriverShield`]); the driver object is given up, not released.
    DriverCrashed {
        /// The driver's name.
        driver: String,
        /// What went wrong in it.
        reason: String,
    },
}

impl fmt::Display for AudioIoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("operation not supported by this audio backend"),
            Self::DeviceNotFound(id) => write!(f, "audio device not found: {id}"),
            Self::DeviceBusy(id) => write!(f, "audio device busy: {id}"),
            Self::InvalidConfig(msg) => write!(f, "invalid stream configuration: {msg}"),
            Self::Backend { code, message } => {
                write!(f, "audio backend error {code:#x}: {message}")
            }
            Self::StreamInvalidated => {
                f.write_str("audio stream invalidated; close it and open a new one")
            }
            Self::DriverCrashed { driver, reason } => {
                write!(f, "audio driver crashed: {driver} ({reason})")
            }
        }
    }
}

impl std::error::Error for AudioIoError {}

/// Handler for [`StreamEvent`]s.
pub type StreamEventHandler = Box<dyn Fn(StreamEvent) + Send + Sync>;

/// An audio driver family.
pub trait AudioBackend: Send + Sync {
    /// Backend family.
    fn kind(&self) -> BackendKind;

    /// Enumerates devices. Not real-time safe.
    fn devices(&self) -> Result<Vec<DeviceInfo>, AudioIoError>;

    /// Opens a stream (stopped). The callback moves to the device thread.
    fn open_stream(
        &self,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
        events: StreamEventHandler,
    ) -> Result<Box<dyn AudioStream>, AudioIoError>;

    /// Opens the driver's control panel.
    fn show_control_panel(&self, _device: &DeviceId) -> Result<(), AudioIoError> {
        Err(AudioIoError::Unsupported)
    }

    /// Whether the last open of this device never ended: its driver took the program down, never
    /// came back, or crashed in a call that was contained. Such a device opens only when the user
    /// picks it (see [`open_marker`]).
    fn unfinished_open(&self, _device: &DeviceId) -> bool {
        false
    }

    /// Registers a handler for device-set notifications ([`StreamEvent::DevicesChanged`] and
    /// [`StreamEvent::DefaultDeviceChanged`]; [`StreamEvent::DeviceLost`] stays per stream) that
    /// arrive whether or not a stream is open, replacing any previous handler. Delivered on a
    /// non-real-time thread. Backends without hot-plug notifications return
    /// [`AudioIoError::Unsupported`].
    fn watch_devices(&self, _handler: StreamEventHandler) -> Result<(), AudioIoError> {
        Err(AudioIoError::Unsupported)
    }
}

/// A running or stopped device stream. Dropping it stops and closes the device.
pub trait AudioStream: Send {
    /// Actual configuration and latencies.
    fn info(&self) -> &StreamInfo;
    /// Starts the device.
    fn start(&mut self) -> Result<(), AudioIoError>;
    /// Stops the device (blocks until the callback has returned for the last time).
    fn stop(&mut self) -> Result<(), AudioIoError>;
    /// `true` while running.
    fn is_running(&self) -> bool;
    /// Smoothed DSP load: callback duration / period duration (0.0..=1.0+).
    fn dsp_load(&self) -> f32;

    /// Cumulative number of xruns detected since the stream was opened, or `None` when the
    /// backend cannot detect them.
    fn xrun_count(&self) -> Option<u64> {
        None
    }

    /// Re-reads driver-reported values (latencies) into [`AudioStream::info`], typically after a
    /// [`StreamEvent::LatencyChanged`]. Not real-time safe.
    fn refresh_info(&mut self) -> Result<(), AudioIoError> {
        Ok(())
    }
}
