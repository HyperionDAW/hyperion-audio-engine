//! PipeWire native backend — skeleton; streams are not implemented yet. New in this engine
//! (older versions had ALSA only); the type name is "PipeWire".
//!
//! Layers:
//! * [`model`] (every platform, unit tested): registry node properties → [`crate::DeviceInfo`],
//!   channel names from `audio.position`, the default node from metadata, and the
//!   `node.latency` / `node.rate` a stream asks for.
//! * [`PwSystem`]: the registry and metadata reads. On Linux a `sys` module implements it
//!   (not implemented yet; until then it lists nothing); tests plug in their own.
//! * [`PipeWireBackend`]: lists devices through the model and validates a stream request; the
//!   filter node itself is not written yet.
//!
//! Design:
//! * Devices: registry nodes with `media.class` `Audio/Sink` / `Audio/Source` / `Audio/Duplex`
//!   (separate input and output devices); `node.name` is the saved id (the numeric id changes
//!   between sessions) and `node.description` the shown and saved name.
//! * Streams: a `pw_filter` (or `pw_stream`) with `PW_STREAM_FLAG_RT_PROCESS` so `process` runs
//!   on PipeWire's data thread; the requested period becomes `node.latency`, the rate
//!   `node.rate`, and the values the graph actually runs at are reported in
//!   [`crate::StreamInfo`].
//! * Health: stream state `error` / `unconnected` → `DeviceLost`; `param_changed` (format) →
//!   rate / size events; registry global add/remove → `DevicesChanged`.
//! * Crate: `pipewire` (MIT); links the system `libpipewire` (MIT). Its `libspa-sys` /
//!   `pipewire-sys` run `bindgen` at build time, so a build needs `libclang` and the PipeWire
//!   development headers (found with `pkg-config`); cross checks from Windows need a Linux
//!   sysroot.

pub mod model;
#[cfg(target_os = "linux")]
mod sys;

use core::fmt;
use std::sync::Arc;

use crate::{
    AudioBackend, AudioCallback, AudioIoError, AudioStream, BackendKind, DeviceId, DeviceInfo,
    StreamConfig, StreamEventHandler,
};
use model::PwNode;

/// The registry and metadata reads the backend needs.
pub trait PwSystem: Send + Sync + fmt::Debug {
    /// Every node in the registry with its properties.
    fn nodes(&self) -> Result<Vec<PwNode>, AudioIoError>;
    /// `default.audio.sink` / `default.audio.source` node names (empty when unset).
    fn defaults(&self) -> (String, String) {
        (String::new(), String::new())
    }
}

/// No PipeWire daemon to read: lists nothing ([`AudioIoError::Unsupported`]).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoPipeWire;

impl PwSystem for NoPipeWire {
    fn nodes(&self) -> Result<Vec<PwNode>, AudioIoError> {
        Err(AudioIoError::Unsupported)
    }
}

/// PipeWire backend (skeleton: lists what its [`PwSystem`] reads, opens no stream yet).
#[derive(Debug, Clone)]
pub struct PipeWireBackend {
    system: Arc<dyn PwSystem>,
}

impl PipeWireBackend {
    /// The backend on this platform's PipeWire (Linux; elsewhere [`NoPipeWire`]).
    pub fn new() -> Self {
        #[cfg(target_os = "linux")]
        let system: Arc<dyn PwSystem> = Arc::new(sys::SystemPipeWire::new());
        #[cfg(not(target_os = "linux"))]
        let system: Arc<dyn PwSystem> = Arc::new(NoPipeWire);
        Self::with_system(system)
    }

    /// The backend on `system`.
    pub fn with_system(system: Arc<dyn PwSystem>) -> Self {
        Self { system }
    }
}

impl Default for PipeWireBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBackend for PipeWireBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::PipeWire
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>, AudioIoError> {
        let (sink, source) = self.system.defaults();
        Ok(self
            .system
            .nodes()?
            .iter()
            .filter_map(|n| model::device_info(n, &sink, &source))
            .collect())
    }

    fn open_stream(
        &self,
        config: &StreamConfig,
        _callback: Box<dyn AudioCallback>,
        _events: StreamEventHandler,
    ) -> Result<Box<dyn AudioStream>, AudioIoError> {
        let devices = self.devices()?;
        let check = |id: Option<&DeviceId>, channels: &[u16], input: bool| {
            let Some(id) = id else {
                return if channels.is_empty() {
                    Ok(())
                } else {
                    Err(AudioIoError::InvalidConfig(
                        "channels without a device".into(),
                    ))
                };
            };
            let device = devices
                .iter()
                .find(|d| d.id == *id)
                .ok_or_else(|| AudioIoError::DeviceNotFound(id.0.clone()))?;
            let count = if input {
                device.inputs.len()
            } else {
                device.outputs.len()
            };
            match channels.iter().find(|&&c| usize::from(c) >= count) {
                Some(c) => Err(AudioIoError::InvalidConfig(format!(
                    "channel {c} is past {}'s {count} channels",
                    device.name
                ))),
                None => Ok(()),
            }
        };
        check(config.input_device.as_ref(), &config.input_channels, true)?;
        check(
            config.output_device.as_ref(),
            &config.output_channels,
            false,
        )?;
        model::stream_props(config)?;
        // The filter node is not implemented yet.
        Err(AudioIoError::Unsupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallbackFn, ShareMode};

    #[derive(Debug)]
    struct FakePw;

    impl PwSystem for FakePw {
        fn nodes(&self) -> Result<Vec<PwNode>, AudioIoError> {
            let node = |name: &str, class: &str| PwNode {
                name: name.into(),
                description: name.to_uppercase(),
                media_class: class.into(),
                channels: 2,
                positions: vec!["FL".into(), "FR".into()],
                rate: 48_000,
            };
            Ok(vec![
                node("speakers", "Audio/Sink"),
                node("mic", "Audio/Source"),
                node("browser", "Stream/Output/Audio"),
            ])
        }

        fn defaults(&self) -> (String, String) {
            ("speakers".into(), "mic".into())
        }
    }

    fn open(backend: &PipeWireBackend, config: &StreamConfig) -> Result<(), AudioIoError> {
        backend
            .open_stream(
                config,
                Box::new(CallbackFn(|_: &mut crate::AudioIo<'_>| {})),
                Box::new(|_| {}),
            )
            .map(|_| ())
    }

    #[test]
    fn lists_device_nodes_and_validates_requests() {
        let backend = PipeWireBackend::with_system(Arc::new(FakePw));
        assert_eq!(backend.kind(), BackendKind::PipeWire);
        let devices = backend.devices().unwrap();
        let names: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["SPEAKERS", "MIC"]);
        assert!(devices[0].is_default_output);
        assert!(devices[1].is_default_input);

        let config = StreamConfig {
            input_device: Some(DeviceId("mic".into())),
            output_device: Some(DeviceId("speakers".into())),
            sample_rate: 48_000,
            buffer_frames: 256,
            input_channels: vec![0, 1],
            output_channels: vec![1],
            share_mode: ShareMode::Shared,
        };
        assert_eq!(open(&backend, &config), Err(AudioIoError::Unsupported));
        let past = StreamConfig {
            output_channels: vec![2],
            ..config.clone()
        };
        assert!(matches!(
            open(&backend, &past),
            Err(AudioIoError::InvalidConfig(_))
        ));
        let stream_node = StreamConfig {
            output_device: Some(DeviceId("browser".into())),
            ..config.clone()
        };
        assert_eq!(
            open(&backend, &stream_node),
            Err(AudioIoError::DeviceNotFound("browser".into()))
        );
        let orphan = StreamConfig {
            input_device: None,
            ..config
        };
        assert!(matches!(
            open(&backend, &orphan),
            Err(AudioIoError::InvalidConfig(_))
        ));
    }

    #[test]
    fn without_a_daemon_nothing_is_listed() {
        let backend = PipeWireBackend::with_system(Arc::new(NoPipeWire));
        assert_eq!(backend.devices(), Err(AudioIoError::Unsupported));
    }
}
