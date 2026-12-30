//! Device registry and stream opening shared by the null and fake backends.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use super::device::{
    SimDevice, SimInput, default_buffer_size, supports_buffer_size, validate_channels,
};
use super::engine::PeriodEngine;
use super::offline::OfflineRunner;
use super::stream::{
    DEFAULT_SPIN, Pacing, RtState, SimStream, SimStreamHandle, StreamSetup, StreamShared,
};
use crate::events::{EventDispatcher, EventHub, lock};
use crate::{
    AudioCallback, AudioIoError, BackendKind, DeviceId, DeviceInfo, LatencyRule, StreamConfig,
    StreamEvent, StreamEventHandler, StreamInfo,
};

/// A device plus its injected open behaviour.
#[derive(Debug, Clone)]
pub(crate) struct DeviceEntry {
    pub(crate) device: SimDevice,
    pub(crate) busy: bool,
    pub(crate) open_error: Option<AudioIoError>,
}

/// Devices and live streams of one simulated backend (shared with its controller).
#[derive(Debug, Default)]
pub(crate) struct Registry {
    pub(crate) devices: Mutex<Vec<DeviceEntry>>,
    streams: Mutex<Vec<Weak<StreamShared>>>,
    pub(crate) open_attempts: AtomicU64,
    pub(crate) opens: AtomicU64,
}

impl Registry {
    /// Locks the device list.
    pub(crate) fn devices_lock(&self) -> std::sync::MutexGuard<'_, Vec<DeviceEntry>> {
        lock(&self.devices)
    }

    pub(crate) fn add(&self, device: SimDevice) {
        let mut devices = lock(&self.devices);
        devices.retain(|entry| entry.device.id != device.id);
        devices.push(DeviceEntry {
            device,
            busy: false,
            open_error: None,
        });
    }

    /// Live (not yet dropped) streams, oldest first.
    pub(crate) fn live_streams(&self) -> Vec<SimStreamHandle> {
        let mut streams = lock(&self.streams);
        streams.retain(|weak| weak.strong_count() > 0);
        streams
            .iter()
            .filter_map(Weak::upgrade)
            .map(|shared| SimStreamHandle { shared })
            .collect()
    }

    fn register(&self, shared: &Arc<StreamShared>) {
        let mut streams = lock(&self.streams);
        streams.retain(|weak| weak.strong_count() > 0);
        streams.push(Arc::downgrade(shared));
    }

    /// Posts `event` to every live stream.
    pub(crate) fn broadcast(&self, event: &StreamEvent) {
        for stream in self.live_streams() {
            stream.post_event(event.clone());
        }
    }
}

/// Everything needed to build a stream once the configuration is validated.
struct OpenPlan {
    info: StreamInfo,
    setup: StreamSetup,
    signal: SimInput,
    capture_frames: usize,
    poison: bool,
    extra_latency: (u32, u32),
    latency_rule: LatencyRule,
}

/// Shared implementation of [`NullBackend`](crate::NullBackend) and
/// [`FakeBackend`](crate::FakeBackend).
#[derive(Debug, Clone)]
pub(crate) struct SimBackend {
    pub(crate) kind: BackendKind,
    pub(crate) pacing: Pacing,
    pub(crate) spin: Duration,
    pub(crate) registry: Arc<Registry>,
}

impl SimBackend {
    pub(crate) fn new(kind: BackendKind, pacing: Pacing) -> Self {
        Self {
            kind,
            pacing,
            spin: DEFAULT_SPIN,
            registry: Arc::new(Registry::default()),
        }
    }

    pub(crate) fn devices(&self) -> Vec<DeviceInfo> {
        lock(&self.registry.devices)
            .iter()
            .map(|entry| entry.device.info(self.kind))
            .collect()
    }

    pub(crate) fn open(
        &self,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
        events: StreamEventHandler,
    ) -> Result<SimStream, AudioIoError> {
        self.registry.open_attempts.fetch_add(1, Ordering::AcqRel);
        let plan = self.plan(config)?;
        let engine = Self::engine(&plan, config);
        let hub = Arc::new(EventHub::default());
        let dispatcher = EventDispatcher::spawn(Arc::clone(&hub), events)?;
        let state = RtState {
            engine,
            callback,
            starts: 0,
        };
        let shared = Arc::new(StreamShared::new(
            plan.setup,
            state,
            hub,
            plan.extra_latency,
            plan.latency_rule,
        ));
        self.registry.register(&shared);
        self.registry.opens.fetch_add(1, Ordering::AcqRel);
        Ok(SimStream::new(plan.info, shared, dispatcher))
    }

    pub(crate) fn offline<C: AudioCallback>(
        &self,
        config: &StreamConfig,
        callback: C,
    ) -> Result<OfflineRunner<C>, AudioIoError> {
        self.registry.open_attempts.fetch_add(1, Ordering::AcqRel);
        let plan = self.plan(config)?;
        let engine = Self::engine(&plan, config);
        self.registry.opens.fetch_add(1, Ordering::AcqRel);
        Ok(OfflineRunner::new(plan.info, engine, callback))
    }

    fn engine(plan: &OpenPlan, config: &StreamConfig) -> PeriodEngine {
        PeriodEngine::new(
            config.sample_rate,
            plan.info.buffer_frames,
            config.input_channels.len(),
            config.output_channels.len(),
            &plan.signal,
            plan.capture_frames,
            plan.poison,
        )
    }

    /// Validates `config` against the registered devices.
    fn plan(&self, config: &StreamConfig) -> Result<OpenPlan, AudioIoError> {
        if config.input_device.is_none() && config.output_device.is_none() {
            return Err(AudioIoError::InvalidConfig(
                "no input or output device selected".into(),
            ));
        }
        if config.sample_rate == 0 {
            return Err(AudioIoError::InvalidConfig(
                "sample rate must be positive".into(),
            ));
        }
        let devices = lock(&self.registry.devices);
        let find = |id: &DeviceId| {
            devices
                .iter()
                .find(|entry| entry.device.id == *id)
                .ok_or_else(|| AudioIoError::DeviceNotFound(id.0.clone()))
        };
        let input = config.input_device.as_ref().map(find).transpose()?;
        let output = config.output_device.as_ref().map(find).transpose()?;

        for entry in input.iter().chain(output.iter()) {
            if let Some(err) = &entry.open_error {
                return Err(err.clone());
            }
            if entry.busy {
                return Err(AudioIoError::DeviceBusy(entry.device.id.0.clone()));
            }
        }
        if let (Some(i), Some(o)) = (input, output)
            && i.device.id != o.device.id
            && i.device.supports_rate(config.sample_rate)
                != o.device.supports_rate(config.sample_rate)
        {
            return Err(AudioIoError::InvalidConfig(format!(
                "{} Hz runs on only one of the two devices; input and output must both run at it",
                config.sample_rate
            )));
        }
        // 0 frames = the device's default period.
        let frames = match config.buffer_frames {
            0 => output
                .or(input)
                .map_or(0, |entry| default_buffer_size(&entry.device.buffer_sizes)),
            frames => frames,
        };
        for entry in input.iter().chain(output.iter()) {
            let device = &entry.device;
            if !device.supports_rate(config.sample_rate) {
                return Err(AudioIoError::InvalidConfig(format!(
                    "{} does not support {} Hz",
                    device.name, config.sample_rate
                )));
            }
            if !supports_buffer_size(&device.buffer_sizes, frames) {
                return Err(AudioIoError::InvalidConfig(format!(
                    "{} does not support a period of {frames} frames",
                    device.name
                )));
            }
        }
        match input {
            Some(entry) => validate_channels(&config.input_channels, entry.device.inputs, "input")?,
            None if !config.input_channels.is_empty() => {
                return Err(AudioIoError::InvalidConfig(
                    "input channels selected without an input device".into(),
                ));
            }
            None => {}
        }
        match output {
            Some(entry) => {
                validate_channels(&config.output_channels, entry.device.outputs, "output")?;
            }
            None if !config.output_channels.is_empty() => {
                return Err(AudioIoError::InvalidConfig(
                    "output channels selected without an output device".into(),
                ));
            }
            None => {}
        }

        let extra_in = input.map_or(0, |e| e.device.extra_input_latency);
        let extra_out = output.map_or(0, |e| e.device.extra_output_latency);
        // A duplex stream follows the output device's rule (one driver reports both sides).
        let latency_rule = output
            .or(input)
            .map_or(LatencyRule::default(), |e| e.device.latency_rule);
        let info = StreamInfo {
            backend: self.kind,
            sample_rate: config.sample_rate,
            buffer_frames: frames,
            input_channels: config.input_channels.clone(),
            output_channels: config.output_channels.clone(),
            input_latency_frames: input.map_or(0, |_| latency_rule.total(extra_in, frames)),
            output_latency_frames: output.map_or(0, |_| latency_rule.total(extra_out, frames)),
        };
        let setup = StreamSetup {
            input_device: config.input_device.clone(),
            output_device: config.output_device.clone(),
            pacing: self.pacing,
            sample_rate: config.sample_rate,
            frames,
            has_input: !config.input_channels.is_empty(),
            has_output: !config.output_channels.is_empty(),
            spin: self.spin,
        };
        Ok(OpenPlan {
            info,
            setup,
            signal: input.map_or(SimInput::Silence, |e| e.device.input_signal.clone()),
            capture_frames: output.map_or(0, |e| e.device.capture_frames),
            poison: output.is_some_and(|e| e.device.poison_output),
            extra_latency: (extra_in, extra_out),
            latency_rule,
        })
    }
}
