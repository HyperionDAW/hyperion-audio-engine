//! macOS Core Audio (HAL) backend: device list, IOProc streams, device and hot-plug events.
//!
//! Layers:
//! * [`model`] (every platform, unit tested): HAL property values → [`crate::DeviceInfo`], rate
//!   and buffer-size negotiation, channel placement in the device's buffers, latency sums.
//! * `bridge` and `cycle` (every platform, unit tested): the FIFO between two devices and what
//!   one IOProc does per cycle.
//! * [`HalSystem`]: the property reads, stream opening and device watching. On macOS the `sys`
//!   and `stream` modules implement it; tests plug in their own.
//! * [`CoreAudioBackend`]: lists devices through the model, validates and routes a stream
//!   request, and hands it to its [`HalSystem`].
//!
//! Design:
//! * Devices: `AudioObjectGetPropertyData` on the system object (`kAudioHardwarePropertyDevices`),
//!   names from `kAudioObjectPropertyName`, stream configuration per scope for channel counts,
//!   `kAudioObjectPropertyElementName` for channel names,
//!   `kAudioDevicePropertyAvailableNominalSampleRates` and `kAudioDevicePropertyBufferFrameSizeRange`
//!   (a [`crate::BufferSizes::Range`]). Separate input and output devices; the legacy type name
//!   is "CoreAudio" and device names are the HAL names, as saved by legacy.
//! * Streams: one `AudioDeviceIOProc` per device (an aggregate device is not created behind the
//!   user's back). Opening sets the nominal rate and buffer frame size the plan asks for and
//!   reports what the device reads back. The IOProc copies the active input channels out of the
//!   device's interleaved `f32` buffers, calls the callback, writes the output channels at their
//!   planned positions and silences the others ([`crate::channel_map`]). Input and output on one
//!   device share one IOProc; on two devices the input device's IOProc feeds a lock-free FIFO the
//!   output device's IOProc reads, which zero-fills and restarts after an xrun.
//! * Stopping: `stop` closes a gate the IOProc checks on entry, calls `AudioDeviceStop` and waits
//!   until no IOProc call is inside; dropping the stream destroys the IOProc ids.
//! * Real time: the IOProc runs on the HAL's IO thread, which the HAL already places in the
//!   device's `os_workgroup`, so there is nothing to join there; it only sets FTZ/DAZ and an RT
//!   scope. Handing the workgroup (`kAudioDevicePropertyIOThreadOSWorkgroup`) to the engine's
//!   worker pool (`hyperion_rt::pool::RtWorkerPool::set_audio_group`) needs an accessor the
//!   [`crate::AudioStream`] contract does not have yet.
//! * Health: `kAudioDevicePropertyDeviceIsAlive` (device lost), `kAudioDeviceProcessorOverload`
//!   (xrun), `kAudioDevicePropertyNominalSampleRate` and `kAudioDevicePropertyBufferFrameSize`
//!   listeners map to [`crate::StreamEvent`]s; the device list and default device listeners on the
//!   system object feed [`AudioBackend::watch_devices`]. Every event is delivered on a dispatcher
//!   thread, never on the IO thread.
//! * Crates: `objc2-core-audio` / `objc2-core-audio-types` (Zlib OR Apache-2.0 OR MIT, pure Rust
//!   declarations, no C compiler; the frameworks link at link time) with the HAL features only.

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod bridge;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod cycle;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod listeners;
pub mod model;
#[cfg(target_os = "macos")]
mod stream;
#[cfg(target_os = "macos")]
mod sys;

use core::fmt;
use std::sync::Arc;

use crate::{
    AudioBackend, AudioCallback, AudioIoError, AudioStream, BackendKind, DeviceInfo, StreamConfig,
    StreamEventHandler,
};
use model::{HalDevice, HalPlan};

/// A validated stream request: the devices that carry active channels and the plan.
#[derive(Debug, Clone)]
pub struct OpenRequest<'a> {
    /// The input device, when input channels are active.
    pub input: Option<&'a HalDevice>,
    /// The output device, when output channels are active.
    pub output: Option<&'a HalDevice>,
    /// Rate, period and channel placement.
    pub plan: HalPlan,
    /// The request as the caller gave it.
    pub config: &'a StreamConfig,
}

/// The HAL services the backend needs.
pub trait HalSystem: Send + Sync + fmt::Debug {
    /// Every device with its properties.
    fn devices(&self) -> Result<Vec<HalDevice>, AudioIoError>;

    /// Opens the stream `request` describes, stopped. The default refuses
    /// ([`AudioIoError::Unsupported`]).
    fn open_stream(
        &self,
        request: &OpenRequest<'_>,
        callback: Box<dyn AudioCallback>,
        events: StreamEventHandler,
    ) -> Result<Box<dyn AudioStream>, AudioIoError> {
        let _ = (request, callback, events);
        Err(AudioIoError::Unsupported)
    }

    /// See [`AudioBackend::watch_devices`]. The default refuses.
    fn watch_devices(&self, handler: StreamEventHandler) -> Result<(), AudioIoError> {
        let _ = handler;
        Err(AudioIoError::Unsupported)
    }
}

/// No HAL to read: lists nothing ([`AudioIoError::Unsupported`]).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoHal;

impl HalSystem for NoHal {
    fn devices(&self) -> Result<Vec<HalDevice>, AudioIoError> {
        Err(AudioIoError::Unsupported)
    }
}

/// Core Audio backend.
#[derive(Debug, Clone)]
pub struct CoreAudioBackend {
    system: Arc<dyn HalSystem>,
}

impl CoreAudioBackend {
    /// The backend on this platform's HAL (macOS; elsewhere [`NoHal`]).
    pub fn new() -> Self {
        #[cfg(target_os = "macos")]
        let system: Arc<dyn HalSystem> = Arc::new(sys::MacHal::new());
        #[cfg(not(target_os = "macos"))]
        let system: Arc<dyn HalSystem> = Arc::new(NoHal);
        Self::with_system(system)
    }

    /// The backend on `system`.
    pub fn with_system(system: Arc<dyn HalSystem>) -> Self {
        Self { system }
    }
}

impl Default for CoreAudioBackend {
    fn default() -> Self {
        Self::new()
    }
}

fn find<'a>(
    devices: &'a [HalDevice],
    id: Option<&crate::DeviceId>,
) -> Result<Option<&'a HalDevice>, AudioIoError> {
    match id {
        None => Ok(None),
        Some(id) => devices
            .iter()
            .find(|d| d.uid == id.0)
            .map(Some)
            .ok_or_else(|| AudioIoError::DeviceNotFound(id.0.clone())),
    }
}

impl AudioBackend for CoreAudioBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::CoreAudio
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>, AudioIoError> {
        Ok(self
            .system
            .devices()?
            .iter()
            .filter(|d| !d.input_buffers.is_empty() || !d.output_buffers.is_empty())
            .map(model::device_info)
            .collect())
    }

    fn open_stream(
        &self,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
        events: StreamEventHandler,
    ) -> Result<Box<dyn AudioStream>, AudioIoError> {
        let devices = self.system.devices()?;
        let input = find(&devices, config.input_device.as_ref())?;
        let output = find(&devices, config.output_device.as_ref())?;
        let plan = model::plan_stream(config, input, output)?;
        // A device without active channels is not opened.
        let input = input.filter(|_| !plan.inputs.is_empty());
        let output = output.filter(|_| !plan.outputs.is_empty());
        if input.is_none() && output.is_none() {
            return Err(AudioIoError::InvalidConfig(
                "no device with active channels".into(),
            ));
        }
        let request = OpenRequest {
            input,
            output,
            plan,
            config,
        };
        self.system.open_stream(&request, callback, events)
    }

    fn watch_devices(&self, handler: StreamEventHandler) -> Result<(), AudioIoError> {
        self.system.watch_devices(handler)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::negotiate::RateRange;
    use crate::{CallbackFn, DeviceId, ShareMode};
    use std::sync::Mutex;

    /// Devices, and the routing of the last stream request: (input uid, output uid, plan).
    type Routed = (Option<String>, Option<String>, HalPlan);

    #[derive(Debug, Default)]
    struct FakeHal(Vec<HalDevice>, Mutex<Option<Routed>>);

    impl FakeHal {
        fn with(devices: Vec<HalDevice>) -> Arc<Self> {
            Arc::new(Self(devices, Mutex::default()))
        }

        fn routed(&self) -> Option<Routed> {
            self.1.lock().unwrap().take()
        }
    }

    impl HalSystem for FakeHal {
        fn devices(&self) -> Result<Vec<HalDevice>, AudioIoError> {
            Ok(self.0.clone())
        }

        fn open_stream(
            &self,
            request: &OpenRequest<'_>,
            _callback: Box<dyn AudioCallback>,
            _events: StreamEventHandler,
        ) -> Result<Box<dyn AudioStream>, AudioIoError> {
            *self.1.lock().unwrap() = Some((
                request.input.map(|d| d.uid.clone()),
                request.output.map(|d| d.uid.clone()),
                request.plan.clone(),
            ));
            Err(AudioIoError::Unsupported)
        }
    }

    fn device(uid: &str, inputs: Vec<u16>, outputs: Vec<u16>) -> HalDevice {
        HalDevice {
            uid: uid.into(),
            name: uid.to_uppercase(),
            input_buffers: inputs,
            output_buffers: outputs,
            rate_ranges: vec![RateRange::exact(48_000)],
            nominal_rate: 48_000.0,
            buffer_frame_range: (32, 2_048),
            buffer_frames: 256,
            ..HalDevice::default()
        }
    }

    fn open(backend: &CoreAudioBackend, config: &StreamConfig) -> Result<(), AudioIoError> {
        backend
            .open_stream(
                config,
                Box::new(CallbackFn(|_: &mut crate::AudioIo<'_>| {})),
                Box::new(|_| {}),
            )
            .map(|_| ())
    }

    #[test]
    fn lists_devices_with_channels_and_validates_requests() {
        let hal = FakeHal::with(vec![
            device("speakers", vec![], vec![2]),
            device("mic", vec![1], vec![]),
            device("aggregate-without-streams", vec![], vec![]),
        ]);
        let backend = CoreAudioBackend::with_system(Arc::clone(&hal) as Arc<dyn HalSystem>);
        assert_eq!(backend.kind(), BackendKind::CoreAudio);
        let names: Vec<String> = backend
            .devices()
            .unwrap()
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(names, ["SPEAKERS", "MIC"]);

        let config = StreamConfig {
            input_device: Some(DeviceId("mic".into())),
            output_device: Some(DeviceId("speakers".into())),
            sample_rate: 48_000,
            buffer_frames: 128,
            input_channels: vec![0],
            output_channels: vec![0, 1],
            share_mode: ShareMode::Shared,
        };
        // A valid request reaches the HAL with both devices and the plan; a bad one is refused
        // with the reason before.
        assert_eq!(open(&backend, &config), Err(AudioIoError::Unsupported));
        let (input, output, plan) = hal.routed().unwrap();
        assert_eq!(input.as_deref(), Some("mic"));
        assert_eq!(output.as_deref(), Some("speakers"));
        assert_eq!((plan.sample_rate, plan.buffer_frames), (48_000, 128));
        assert_eq!((plan.inputs.len(), plan.outputs.len()), (1, 2));
        // A device without active channels is left out; no active channel at all is refused.
        let output_only = StreamConfig {
            input_channels: Vec::new(),
            ..config.clone()
        };
        assert_eq!(open(&backend, &output_only), Err(AudioIoError::Unsupported));
        let (input, output, _) = hal.routed().unwrap();
        assert_eq!((input, output.as_deref()), (None, Some("speakers")));
        let silent = StreamConfig {
            output_channels: Vec::new(),
            ..output_only
        };
        assert!(matches!(
            open(&backend, &silent),
            Err(AudioIoError::InvalidConfig(_))
        ));
        assert!(hal.routed().is_none());
        let bad_channel = StreamConfig {
            output_channels: vec![2],
            ..config.clone()
        };
        assert!(matches!(
            open(&backend, &bad_channel),
            Err(AudioIoError::InvalidConfig(_))
        ));
        assert!(hal.routed().is_none());
        let missing = StreamConfig {
            output_device: Some(DeviceId("gone".into())),
            ..config
        };
        assert_eq!(
            open(&backend, &missing),
            Err(AudioIoError::DeviceNotFound("gone".into()))
        );
    }

    #[test]
    fn without_a_hal_nothing_is_listed() {
        let backend = CoreAudioBackend::with_system(Arc::new(NoHal));
        assert_eq!(backend.devices(), Err(AudioIoError::Unsupported));
        assert_eq!(
            backend.watch_devices(Box::new(|_| {})),
            Err(AudioIoError::Unsupported)
        );
    }
}
