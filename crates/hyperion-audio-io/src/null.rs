//! Null backend: one simulated device clocked in software.
//!
//! * [`Pacing::RealTime`] (default): callbacks at the real-time period rate, missed periods are
//!   dropped and reported as xruns — the soak target for the engine (`examples/null_soak.rs`).
//! * [`Pacing::FreeRun`]: "as fast as possible" offline processing on the device thread.
//! * [`Pacing::Manual`]: periods run on demand ([`SimStreamHandle::step`](crate::SimStreamHandle::step)).
//! * [`NullBackend::offline_runner`]: synchronous, thread-free and deterministic.
//!
//! The input is digital silence and the output is discarded (no audio reaches the speakers).

use std::time::Duration;

use crate::sim::{OfflineRunner, Pacing, SimBackend, SimDevice, SimStream};
use crate::{
    AudioBackend, AudioCallback, AudioIoError, AudioStream, BackendKind, DeviceId, DeviceInfo,
    ShareMode, StreamConfig, StreamEventHandler,
};

/// Identifier of the null device.
pub const NULL_DEVICE_ID: &str = "null";

/// Display name of the null device.
pub const NULL_DEVICE_NAME: &str = "Null Audio Device";

/// Backend with a single software-clocked device ([`NULL_DEVICE_ID`], 2 in / 2 out by default).
#[derive(Debug, Clone)]
pub struct NullBackend {
    sim: SimBackend,
}

impl NullBackend {
    /// Real-time paced null backend.
    pub fn new() -> Self {
        Self::with_pacing(Pacing::RealTime)
    }

    /// Null backend that processes periods as fast as possible.
    pub fn free_running() -> Self {
        Self::with_pacing(Pacing::FreeRun)
    }

    /// Null backend with the given pacing.
    pub fn with_pacing(pacing: Pacing) -> Self {
        let sim = SimBackend::new(BackendKind::Null, pacing);
        sim.registry
            .add(SimDevice::new(NULL_DEVICE_ID, NULL_DEVICE_NAME));
        Self { sim }
    }

    /// Replaces the device's channel counts (for multi-channel engine tests).
    #[must_use]
    pub fn with_channels(self, inputs: u16, outputs: u16) -> Self {
        self.sim
            .registry
            .add(SimDevice::new(NULL_DEVICE_ID, NULL_DEVICE_NAME).with_channels(inputs, outputs));
        self
    }

    /// Sets how long the real-time pacer spins before each period boundary (default 500 µs).
    /// Longer spins lower wake-up jitter at the cost of CPU time.
    #[must_use]
    pub fn with_spin(mut self, spin: Duration) -> Self {
        self.sim.spin = spin;
        self
    }

    /// The null device's identifier.
    pub fn device_id() -> DeviceId {
        DeviceId(NULL_DEVICE_ID.into())
    }

    /// Duplex configuration using every channel of the null device.
    pub fn config(&self, sample_rate: u32, buffer_frames: u32) -> StreamConfig {
        let (inputs, outputs) = self
            .sim
            .devices()
            .first()
            .map_or((0, 0), |d| (d.inputs.len(), d.outputs.len()));
        let channels = |n: usize| (0..n).filter_map(|i| u16::try_from(i).ok()).collect();
        StreamConfig {
            input_device: Some(Self::device_id()),
            output_device: Some(Self::device_id()),
            sample_rate,
            buffer_frames,
            input_channels: channels(inputs),
            output_channels: channels(outputs),
            share_mode: ShareMode::Exclusive,
        }
    }

    /// Opens a stream and returns the concrete type (with [`SimStream::handle`] for statistics).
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

impl Default for NullBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBackend for NullBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Null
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AudioIo, CallbackFn};
    use hyperion_rt::HostTime;

    #[test]
    fn enumerates_one_device() {
        let backend = NullBackend::new().with_channels(4, 8);
        let devices = backend.devices().unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, NullBackend::device_id());
        assert_eq!(devices[0].inputs.len(), 4);
        assert_eq!(devices[0].outputs.len(), 8);
        assert_eq!(backend.config(48_000, 64).output_channels.len(), 8);
    }

    #[test]
    fn rejects_bad_configs() {
        let backend = NullBackend::new();
        let mut config = backend.config(48_000, 64);
        config.sample_rate = 12_345;
        assert!(matches!(
            backend.offline_runner(&config, CallbackFn(|_: &mut AudioIo<'_>| {})),
            Err(AudioIoError::InvalidConfig(_))
        ));
        let mut config = backend.config(48_000, 4);
        assert!(matches!(
            backend.offline_runner(&config, CallbackFn(|_: &mut AudioIo<'_>| {})),
            Err(AudioIoError::InvalidConfig(_))
        ));
        config.buffer_frames = 64;
        config.output_device = Some(DeviceId("nope".into()));
        assert_eq!(
            backend
                .offline_runner(&config, CallbackFn(|_: &mut AudioIo<'_>| {}))
                .err(),
            Some(AudioIoError::DeviceNotFound("nope".into()))
        );
        let mut config = backend.config(48_000, 64);
        config.output_channels = vec![0, 2];
        assert!(matches!(
            backend.offline_runner(&config, CallbackFn(|_: &mut AudioIo<'_>| {})),
            Err(AudioIoError::InvalidConfig(_))
        ));
        let mut config = backend.config(48_000, 64);
        config.input_device = None;
        assert!(matches!(
            backend.offline_runner(&config, CallbackFn(|_: &mut AudioIo<'_>| {})),
            Err(AudioIoError::InvalidConfig(_))
        ));
    }

    #[test]
    fn reports_one_period_of_latency() {
        let backend = NullBackend::new();
        let runner = backend
            .offline_runner(
                &backend.config(44_100, 441),
                CallbackFn(|_: &mut AudioIo<'_>| {}),
            )
            .unwrap();
        let info = runner.info();
        assert_eq!(info.backend, BackendKind::Null);
        assert_eq!(info.input_latency_frames, 441);
        assert_eq!(info.output_latency_frames, 441);
        assert_eq!(info.output_channels, vec![0, 1]);
    }

    #[test]
    fn offline_runner_is_deterministic() {
        let backend = NullBackend::new();
        let config = backend.config(48_000, 64);
        let mut runner = backend
            .offline_runner(
                &config,
                CallbackFn({
                    let mut calls = 0u64;
                    let mut last = None;
                    let mut origin = None;
                    move |io: &mut AudioIo<'_>| {
                        assert_eq!(io.time.sample_position, calls * 64);
                        // On the HostTime clock, exact steps from position 0.
                        let origin = *origin.get_or_insert(io.time.host_time_ns);
                        assert!(origin <= HostTime::now().as_nanos());
                        assert_eq!(
                            io.time.host_time_ns - origin,
                            calls * 64 * 1_000_000_000 / 48_000
                        );
                        if let Some(prev) = last {
                            assert!(io.time.host_time_ns > prev);
                        }
                        last = Some(io.time.host_time_ns);
                        calls += 1;
                        io.output.clear();
                    }
                }),
            )
            .unwrap();
        runner.run(750).unwrap();
        assert_eq!(runner.position(), 48_000);
        assert_eq!(runner.stats().periods, 750);
    }
}
