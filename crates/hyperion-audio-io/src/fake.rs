//! Fake backend: programmable simulated devices with fault injection.
//!
//! Built for engine, graph and device-manager tests:
//! * devices with any channel count, rate list, buffer sizes and reported latency
//!   ([`SimDevice`]), programmable input ([`SimInput`]: sine, impulses, frame index, loopback,
//!   custom) and output capture ([`SimStreamHandle::captured_output`]);
//! * per-stream faults through [`SimStreamHandle`]: xruns, stalls, clock drift ("runaway"),
//!   device loss, driver sample-rate / buffer-size / latency changes, reset requests;
//! * backend-level faults through [`FakeController`]: hot-plug, busy devices, failing opens;
//! * any [`BackendKind`] can be reported, so device-manager tests can stand in for any of them.
//!
//! ```
//! use std::time::Duration;
//! use hyperion_audio_io::{AudioIo, AudioStream, CallbackFn, FakeBackend, Pacing, SimDevice};
//!
//! let backend = FakeBackend::new()
//!     .with_pacing(Pacing::Manual)
//!     .with_device(SimDevice::new("dev", "Fake Device").with_capture(256));
//! let config = backend.config("dev", 48_000, 64);
//! let mut stream = backend
//!     .open(&config, Box::new(CallbackFn(|io: &mut AudioIo<'_>| io.output.fill(0.5))), Box::new(|_| {}))
//!     .unwrap();
//! let handle = stream.handle();
//! stream.start().unwrap();
//! assert!(handle.step_and_wait(4, Duration::from_secs(5)));
//! stream.stop().unwrap();
//! assert_eq!(handle.captured_output().unwrap().channel(0), &[0.5; 256][..]);
//! ```

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::sim::backend::{DeviceEntry, Registry};
use crate::sim::{
    OfflineRunner, Pacing, SimBackend, SimDevice, SimInput, SimStream, SimStreamHandle,
};
use crate::{
    AudioBackend, AudioCallback, AudioIoError, AudioStream, BackendKind, DeviceId, DeviceInfo,
    ShareMode, StreamConfig, StreamEvent, StreamEventHandler,
};

/// Backend whose devices and faults are scripted by the test (see the module docs).
#[derive(Debug, Clone)]
pub struct FakeBackend {
    sim: SimBackend,
}

impl FakeBackend {
    /// Backend without devices, reporting [`BackendKind::Null`], real-time pacing.
    pub fn new() -> Self {
        Self {
            sim: SimBackend::new(BackendKind::Null, Pacing::RealTime),
        }
    }

    /// Reports `kind` from [`AudioBackend::kind`], device infos and stream infos.
    #[must_use]
    pub fn with_kind(mut self, kind: BackendKind) -> Self {
        self.sim.kind = kind;
        self
    }

    /// Pacing of streams opened from now on.
    #[must_use]
    pub fn with_pacing(mut self, pacing: Pacing) -> Self {
        self.sim.pacing = pacing;
        self
    }

    /// Spin window of the real-time pacer (default 500 µs).
    #[must_use]
    pub fn with_spin(mut self, spin: Duration) -> Self {
        self.sim.spin = spin;
        self
    }

    /// Adds (or replaces, by id) a device.
    #[must_use]
    pub fn with_device(self, device: SimDevice) -> Self {
        self.sim.registry.add(device);
        self
    }

    /// Controller for hot-plug and open faults; shares state with this backend and its clones.
    pub fn controller(&self) -> FakeController {
        FakeController {
            registry: Arc::clone(&self.sim.registry),
        }
    }

    /// Duplex configuration on device `id` with all of its channels (empty lists when the device
    /// is unknown or has no channels in a direction; `None` device for a direction without
    /// channels).
    pub fn config(&self, id: &str, sample_rate: u32, buffer_frames: u32) -> StreamConfig {
        let device = self.sim.devices().into_iter().find(|d| d.id.0 == id);
        let (inputs, outputs) = device
            .as_ref()
            .map_or((0, 0), |d| (d.inputs.len(), d.outputs.len()));
        let channels =
            |n: usize| -> Vec<u16> { (0..n).filter_map(|i| u16::try_from(i).ok()).collect() };
        let id = DeviceId(id.into());
        StreamConfig {
            input_device: (inputs > 0).then(|| id.clone()),
            output_device: (outputs > 0 || device.is_none()).then_some(id),
            sample_rate,
            buffer_frames,
            input_channels: channels(inputs),
            output_channels: channels(outputs),
            share_mode: ShareMode::Exclusive,
        }
    }

    /// Opens a stream and returns the concrete type (with [`SimStream::handle`]).
    pub fn open(
        &self,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
        events: StreamEventHandler,
    ) -> Result<SimStream, AudioIoError> {
        self.sim.open(config, callback, events)
    }

    /// Synchronous, deterministic device for `config` (see [`OfflineRunner`]).
    pub fn offline_runner<C: AudioCallback>(
        &self,
        config: &StreamConfig,
        callback: C,
    ) -> Result<OfflineRunner<C>, AudioIoError> {
        self.sim.offline(config, callback)
    }
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBackend for FakeBackend {
    fn kind(&self) -> BackendKind {
        self.sim.kind
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>, AudioIoError> {
        Ok(self.sim.devices())
    }

    fn open_stream(
        &self,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
        events: StreamEventHandler,
    ) -> Result<Box<dyn AudioStream>, AudioIoError> {
        Ok(Box::new(self.open(config, callback, events)?))
    }
}

/// Scripts the devices of a [`FakeBackend`] while streams run.
#[derive(Debug, Clone)]
pub struct FakeController {
    registry: Arc<Registry>,
}

impl FakeController {
    /// Plugs in (or replaces) a device; every live stream gets [`StreamEvent::DevicesChanged`].
    pub fn add_device(&self, device: SimDevice) {
        self.registry.add(device);
        self.registry.broadcast(&StreamEvent::DevicesChanged);
    }

    /// Unplugs a device: streams using it get [`StreamEvent::DeviceLost`] (and are invalidated),
    /// every live stream gets [`StreamEvent::DevicesChanged`]. Returns `false` if unknown.
    pub fn remove_device(&self, id: &str) -> bool {
        let removed = {
            let mut devices = self.registry.devices_lock();
            let before = devices.len();
            devices.retain(|entry| entry.device.id.0 != id);
            devices.len() != before
        };
        if removed {
            for stream in self.registry.live_streams() {
                let uses = |d: Option<&DeviceId>| d.is_some_and(|d| d.0 == id);
                if uses(stream.input_device()) || uses(stream.output_device()) {
                    stream.disconnect();
                }
            }
            self.registry.broadcast(&StreamEvent::DevicesChanged);
        }
        removed
    }

    /// Marks a device as used by another application: opens fail with
    /// [`AudioIoError::DeviceBusy`] until cleared.
    pub fn set_busy(&self, id: &str, busy: bool) {
        self.update(id, |entry| entry.busy = busy);
    }

    /// Makes every open of device `id` fail with `error` until cleared with `None`.
    pub fn set_open_error(&self, id: &str, error: Option<AudioIoError>) {
        self.update(id, |entry| entry.open_error = error.clone());
    }

    /// Input signal of streams opened on device `id` from now on.
    pub fn set_input_signal(&self, id: &str, signal: SimInput) {
        self.update(id, |entry| entry.device.input_signal = signal.clone());
    }

    /// Changes the device's current sample rate (what enumeration reports as default) and tells
    /// streams on it with [`StreamEvent::SampleRateChanged`] (they are invalidated).
    pub fn change_sample_rate(&self, id: &str, sample_rate: u32) {
        self.update(id, |entry| entry.device.default_sample_rate = sample_rate);
        for stream in self.streams_on(id) {
            stream.change_sample_rate(sample_rate);
        }
    }

    /// Ids of the current devices.
    pub fn device_ids(&self) -> Vec<DeviceId> {
        self.registry
            .devices_lock()
            .iter()
            .map(|entry| entry.device.id.clone())
            .collect()
    }

    /// Live streams (not yet dropped), oldest first.
    pub fn streams(&self) -> Vec<SimStreamHandle> {
        self.registry.live_streams()
    }

    /// Live streams that use device `id` in either direction.
    pub fn streams_on(&self, id: &str) -> Vec<SimStreamHandle> {
        self.registry
            .live_streams()
            .into_iter()
            .filter(|s| {
                let uses = |d: Option<&DeviceId>| d.is_some_and(|d| d.0 == id);
                uses(s.input_device()) || uses(s.output_device())
            })
            .collect()
    }

    /// Most recently opened live stream.
    pub fn last_stream(&self) -> Option<SimStreamHandle> {
        self.registry.live_streams().pop()
    }

    /// Successful opens (threaded and offline) since the backend was created.
    pub fn open_count(&self) -> u64 {
        self.registry.opens.load(Ordering::Acquire)
    }

    /// Open attempts, successful or not.
    pub fn open_attempts(&self) -> u64 {
        self.registry.open_attempts.load(Ordering::Acquire)
    }

    fn update(&self, id: &str, mut f: impl FnMut(&mut DeviceEntry)) {
        for entry in self.registry.devices_lock().iter_mut() {
            if entry.device.id.0 == id {
                f(entry);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AudioIo, CallbackFn};

    fn noop() -> CallbackFn<impl FnMut(&mut AudioIo<'_>) + Send + 'static> {
        CallbackFn(|io: &mut AudioIo<'_>| io.output.clear())
    }

    #[test]
    fn config_follows_device_shape() {
        let backend = FakeBackend::new()
            .with_device(SimDevice::new("out", "Speakers").with_channels(0, 6))
            .with_device(SimDevice::new("mic", "Mic").with_channels(1, 0));
        let out = backend.config("out", 48_000, 128);
        assert_eq!(out.input_device, None);
        assert_eq!(out.output_channels, vec![0, 1, 2, 3, 4, 5]);
        let mic = backend.config("mic", 48_000, 128);
        assert_eq!(mic.output_device, None);
        assert_eq!(mic.input_channels, vec![0]);
    }

    #[test]
    fn busy_and_failing_devices() {
        let backend = FakeBackend::new().with_device(SimDevice::new("a", "A"));
        let ctl = backend.controller();
        let config = backend.config("a", 48_000, 64);
        ctl.set_busy("a", true);
        assert_eq!(
            backend.offline_runner(&config, noop()).err(),
            Some(AudioIoError::DeviceBusy("a".into()))
        );
        ctl.set_busy("a", false);
        let err = AudioIoError::Backend {
            code: -5,
            message: "driver refused".into(),
        };
        ctl.set_open_error("a", Some(err.clone()));
        assert_eq!(backend.offline_runner(&config, noop()).err(), Some(err));
        ctl.set_open_error("a", None);
        assert!(backend.offline_runner(&config, noop()).is_ok());
        assert_eq!(ctl.open_attempts(), 3);
        assert_eq!(ctl.open_count(), 1);
    }

    #[test]
    fn split_devices_must_share_the_rate() {
        let backend = FakeBackend::new()
            .with_device(
                SimDevice::new("mic", "Mic")
                    .with_channels(2, 0)
                    .with_sample_rates(&[44_100], 44_100),
            )
            .with_device(
                SimDevice::new("spk", "Speakers")
                    .with_channels(0, 2)
                    .with_sample_rates(&[48_000], 48_000),
            );
        let mut config = backend.config("spk", 48_000, 480);
        config.input_device = Some(DeviceId("mic".into()));
        config.input_channels = vec![0, 1];
        let err = backend.offline_runner(&config, noop()).err();
        assert!(
            matches!(err, Some(AudioIoError::InvalidConfig(ref m)) if m.contains("runs on only one of the two devices")),
            "{err:?}"
        );
        // Output-only recovery opens.
        config.input_device = None;
        config.input_channels.clear();
        assert!(backend.offline_runner(&config, noop()).is_ok());
    }

    #[test]
    fn reported_kind_and_latency() {
        let backend = FakeBackend::new()
            .with_kind(BackendKind::Jack)
            .with_device(SimDevice::new("rme", "Fireface").with_extra_latency(40, 52));
        assert_eq!(backend.kind(), BackendKind::Jack);
        assert_eq!(backend.devices().unwrap()[0].backend, BackendKind::Jack);
        let runner = backend
            .offline_runner(&backend.config("rme", 48_000, 64), noop())
            .unwrap();
        assert_eq!(runner.info().backend, BackendKind::Jack);
        assert_eq!(runner.info().input_latency_frames, 104);
        assert_eq!(runner.info().output_latency_frames, 116);
    }

    #[test]
    fn remove_unknown_device_is_a_no_op() {
        let backend = FakeBackend::new().with_device(SimDevice::new("a", "A"));
        let ctl = backend.controller();
        assert!(!ctl.remove_device("b"));
        assert!(ctl.remove_device("a"));
        assert!(ctl.device_ids().is_empty());
        assert_eq!(
            backend
                .offline_runner(&backend.config("a", 48_000, 64), noop())
                .err(),
            Some(AudioIoError::DeviceNotFound("a".into()))
        );
    }
}
