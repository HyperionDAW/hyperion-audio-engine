//! Linux ALSA backend.
//!
//! Layers:
//! * [`model`] (every platform, unit tested): PCM hints and card devices → [`crate::DeviceInfo`],
//!   period / ring-buffer plan, channels to open and where the active ones sit in the
//!   interleaved frame, sample-format order, error classes, which PCMs to link.
//! * [`AlsaSystem`]: the `libasound` calls. On Linux the `sys` module implements it through the
//!   `alsa` crate; tests plug in their own.
//! * [`AlsaBackend`]: lists devices through the model, plans a stream, asks the system to open it
//!   and watches the card list.
//!
//! Design:
//! * Devices: `default`, then the `snd_device_name_hint` ("pcm") entries, then a `hw:` and a
//!   `plughw:` entry for each card device (`snd_card_next`, `snd_ctl_pcm_info`) the hints left
//!   out. Ids are PCM names with the card id (`hw:CARD=PCH,DEV=0`), never the card index. Each
//!   direction is probed on a briefly opened, non-blocking handle (`snd_pcm_hw_params_any` and
//!   the `get_*_min/max` limits); a busy PCM stays listed with stand-in limits.
//! * Streams (`stream`, Linux): read/write interleaved access in the first format of
//!   [`model::PcmFormat::PREFERENCE`] the PCM takes, converted with [`crate::convert`]; one device
//!   thread per running stream, promoted with `hyperion-rt`, waits in `poll` on the playback PCM
//!   (the capture PCM for input-only streams). Capture and playback on one card are linked
//!   (`snd_pcm_link`: one start, one clock); otherwise capture is read without blocking and a
//!   short read is zero-filled.
//! * Health: `EPIPE` / `ESTRPIPE` are xruns (recovered with `snd_pcm_recover`, counted in
//!   `xrun_count` and reported as [`crate::StreamEvent::Xrun`]); `ENODEV` is
//!   [`crate::StreamEvent::DeviceLost`]; a thread polls the card list once a second for
//!   [`crate::StreamEvent::DevicesChanged`].
//! * Crate: `alsa` (Apache-2.0 OR MIT) over `alsa-sys` (MIT), which finds the system `libasound`
//!   with `pkg-config` and links it dynamically. `libasound` is LGPL-2.1: dynamic linking to the
//!   OS library only, never static or vendored.

pub mod model;
#[cfg(target_os = "linux")]
mod stream;
#[cfg(target_os = "linux")]
mod sys;

use core::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::events::lock;
use crate::{
    AudioBackend, AudioCallback, AudioIoError, AudioStream, BackendKind, DeviceId, DeviceInfo,
    StreamConfig, StreamEvent, StreamEventHandler,
};
use model::{PcmCaps, PcmHint, PcmProbe, StreamPlan};

/// The `libasound` calls the backend needs.
pub trait AlsaSystem: Send + Sync + fmt::Debug {
    /// The PCMs to list ([`model::pcm_list`] of the hints and the card devices).
    fn hints(&self) -> Result<Vec<PcmHint>, AudioIoError>;
    /// Probes one direction of a PCM.
    fn caps(&self, pcm: &str, input: bool) -> PcmProbe;
    /// The PCM the system treats as default.
    fn default_pcm(&self) -> String {
        model::DEFAULT_PCM.to_owned()
    }
    /// Ids of the sound cards present (for hot-plug detection).
    fn card_ids(&self) -> Result<Vec<String>, AudioIoError> {
        Err(AudioIoError::Unsupported)
    }
    /// Opens a planned stream (stopped).
    fn open_stream(
        &self,
        _plan: &StreamPlan,
        _callback: Box<dyn AudioCallback>,
        _events: StreamEventHandler,
    ) -> Result<Box<dyn AudioStream>, AudioIoError> {
        Err(AudioIoError::Unsupported)
    }
}

/// No `libasound` to call: lists nothing ([`AudioIoError::Unsupported`]).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoAlsa;

impl AlsaSystem for NoAlsa {
    fn hints(&self) -> Result<Vec<PcmHint>, AudioIoError> {
        Err(AudioIoError::Unsupported)
    }

    fn caps(&self, _pcm: &str, _input: bool) -> PcmProbe {
        PcmProbe::Unavailable
    }
}

/// How often the watcher reads the card list.
const WATCH_INTERVAL: Duration = Duration::from_secs(1);

/// The card-list watcher thread; dropping it stops and joins the thread.
#[derive(Debug)]
struct Watcher {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    fn spawn(
        system: Arc<dyn AlsaSystem>,
        interval: Duration,
        initial: Vec<String>,
        handler: StreamEventHandler,
    ) -> Result<Self, AudioIoError> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("hyperion-alsa-watch".into())
            .spawn(move || {
                let mut last = initial;
                loop {
                    thread::park_timeout(interval);
                    if thread_stop.load(Ordering::Acquire) {
                        return;
                    }
                    // A failed read keeps the last list (no change reported).
                    let Ok(now) = system.card_ids() else {
                        continue;
                    };
                    if now != last {
                        last = now;
                        let _ = catch_unwind(AssertUnwindSafe(|| {
                            handler(StreamEvent::DevicesChanged);
                        }));
                    }
                }
            })
            .map_err(|err| AudioIoError::Backend {
                code: i64::from(err.raw_os_error().unwrap_or(-1)),
                message: format!("cannot start the ALSA device watcher: {err}"),
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            // Dropped by its own handler: the thread cannot wait for itself. It ends after the call.
            if thread.thread().id() != std::thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

/// ALSA backend.
#[derive(Debug, Clone)]
pub struct AlsaBackend {
    system: Arc<dyn AlsaSystem>,
    /// Shared by clones; the watcher stops when the last clone goes.
    watcher: Arc<Mutex<Option<Watcher>>>,
    watch_interval: Duration,
}

impl AlsaBackend {
    /// The backend on this platform's `libasound` (Linux; elsewhere [`NoAlsa`]).
    pub fn new() -> Self {
        #[cfg(target_os = "linux")]
        let system: Arc<dyn AlsaSystem> = Arc::new(sys::SystemAlsa::new());
        #[cfg(not(target_os = "linux"))]
        let system: Arc<dyn AlsaSystem> = Arc::new(NoAlsa);
        Self::with_system(system)
    }

    /// The backend on `system`.
    pub fn with_system(system: Arc<dyn AlsaSystem>) -> Self {
        Self {
            system,
            watcher: Arc::new(Mutex::new(None)),
            watch_interval: WATCH_INTERVAL,
        }
    }

    /// Limits of one direction of a listed PCM.
    fn direction_caps(&self, id: &DeviceId, input: bool) -> Result<PcmCaps, AudioIoError> {
        let hints = self.system.hints()?;
        let hint = hints
            .iter()
            .find(|h| h.name == id.0)
            .ok_or_else(|| AudioIoError::DeviceNotFound(id.0.clone()))?;
        if !hint.allows(input) {
            return Err(AudioIoError::InvalidConfig(format!(
                "{} has no {}",
                id.0,
                if input { "capture" } else { "playback" }
            )));
        }
        match self.system.caps(&hint.name, input) {
            PcmProbe::Ready(caps) => Ok(caps),
            PcmProbe::Busy => Err(AudioIoError::DeviceBusy(id.0.clone())),
            PcmProbe::Unavailable => Err(AudioIoError::DeviceNotFound(id.0.clone())),
        }
    }

    /// Plans a stream against the PCMs' current limits.
    fn plan(&self, config: &StreamConfig) -> Result<StreamPlan, AudioIoError> {
        let (input, output) = model::active_directions(config)?;
        let caps = |device: &Option<DeviceId>, used: bool, is_input: bool| match device {
            Some(id) if used => self.direction_caps(id, is_input).map(Some),
            _ => Ok(None),
        };
        let input_caps = caps(&config.input_device, input, true)?;
        let output_caps = caps(&config.output_device, output, false)?;
        // An unused direction has no caps, so the plan leaves it out.
        model::plan_stream(config, input_caps.as_ref(), output_caps.as_ref())
    }
}

impl Default for AlsaBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBackend for AlsaBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Alsa
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>, AudioIoError> {
        let default = self.system.default_pcm();
        Ok(self
            .system
            .hints()?
            .iter()
            .filter(|h| h.is_listed())
            .map(|h| {
                let probe = |input: bool| {
                    h.allows(input)
                        .then(|| self.system.caps(&h.name, input).listed_caps())
                        .flatten()
                };
                let (input, output) = (probe(true), probe(false));
                model::device_info(h, input.as_ref(), output.as_ref(), &default)
            })
            .filter(|d| !d.inputs.is_empty() || !d.outputs.is_empty())
            .collect())
    }

    fn open_stream(
        &self,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
        events: StreamEventHandler,
    ) -> Result<Box<dyn AudioStream>, AudioIoError> {
        let plan = self.plan(config)?;
        self.system.open_stream(&plan, callback, events)
    }

    fn watch_devices(&self, handler: StreamEventHandler) -> Result<(), AudioIoError> {
        let initial = self.system.card_ids()?;
        let mut slot = lock(&self.watcher);
        // Stop the previous watcher before the new one starts.
        *slot = None;
        *slot = Some(Watcher::spawn(
            Arc::clone(&self.system),
            self.watch_interval,
            initial,
            handler,
        )?);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::negotiate::{AlsaLimits, RateRange};
    use crate::{CallbackFn, ShareMode};
    use model::PcmDirection;
    use std::sync::mpsc;

    #[derive(Debug, Default)]
    struct FakeAlsa {
        cards: Mutex<Vec<String>>,
    }

    fn caps(rate: u32) -> PcmCaps {
        PcmCaps {
            channels_min: 1,
            channels_max: 2,
            rates: RateRange::exact(rate),
            limits: AlsaLimits {
                period_min: 32,
                period_max: 4_096,
                periods_min: 2,
                periods_max: 16,
                buffer_max: 32_768,
            },
        }
    }

    impl AlsaSystem for FakeAlsa {
        fn hints(&self) -> Result<Vec<PcmHint>, AudioIoError> {
            let hint = |name: &str, direction| PcmHint {
                name: name.into(),
                description: format!("{name} card"),
                direction,
            };
            Ok(vec![
                hint("default", None),
                hint("null", None),
                hint("hw:mic", Some(PcmDirection::Input)),
                hint("hw:busy", None),
                hint("hw:gone", None),
                hint("hw:slow", Some(PcmDirection::Output)),
            ])
        }

        fn caps(&self, pcm: &str, _input: bool) -> PcmProbe {
            match pcm {
                "default" | "hw:mic" | "null" => PcmProbe::Ready(caps(48_000)),
                "hw:slow" => PcmProbe::Ready(caps(44_100)),
                "hw:busy" => PcmProbe::Busy,
                _ => PcmProbe::Unavailable,
            }
        }

        fn card_ids(&self) -> Result<Vec<String>, AudioIoError> {
            Ok(lock(&self.cards).clone())
        }
    }

    fn open(backend: &AlsaBackend, config: &StreamConfig) -> Result<(), AudioIoError> {
        backend
            .open_stream(
                config,
                Box::new(CallbackFn(|_: &mut crate::AudioIo<'_>| {})),
                Box::new(|_| {}),
            )
            .map(|_| ())
    }

    #[test]
    fn lists_openable_pcms_and_validates_requests() {
        let backend = AlsaBackend::with_system(Arc::new(FakeAlsa::default()));
        assert_eq!(backend.kind(), BackendKind::Alsa);
        let devices = backend.devices().unwrap();
        let ids: Vec<&str> = devices.iter().map(|d| d.id.0.as_str()).collect();
        assert_eq!(ids, ["default", "hw:mic", "hw:busy", "hw:slow"]);
        assert!(devices[0].is_default_output);
        assert!(devices[1].outputs.is_empty());
        // A busy PCM is listed with the stand-in stereo limits.
        assert_eq!(devices[2].outputs.len(), 2);

        let config = StreamConfig {
            input_device: Some(DeviceId("hw:mic".into())),
            output_device: Some(DeviceId("default".into())),
            sample_rate: 48_000,
            buffer_frames: 64,
            input_channels: vec![0],
            output_channels: vec![0, 1],
            share_mode: ShareMode::Exclusive,
        };
        // The plan is valid; the fake system opens nothing.
        assert_eq!(open(&backend, &config), Err(AudioIoError::Unsupported));
        let plan = backend.plan(&config).unwrap();
        assert_eq!(plan.sample_rate, 48_000);
        assert!(!plan.link);
        let mismatched = StreamConfig {
            output_device: Some(DeviceId("hw:slow".into())),
            ..config.clone()
        };
        assert!(matches!(
            open(&backend, &mismatched),
            Err(AudioIoError::InvalidConfig(_))
        ));
        let wrong_way = StreamConfig {
            output_device: Some(DeviceId("hw:mic".into())),
            ..config.clone()
        };
        assert!(matches!(
            open(&backend, &wrong_way),
            Err(AudioIoError::InvalidConfig(_))
        ));
        let output_only = |id: &str| StreamConfig {
            input_device: None,
            input_channels: Vec::new(),
            output_device: Some(DeviceId(id.into())),
            ..config.clone()
        };
        assert_eq!(
            open(&backend, &output_only("hw:busy")),
            Err(AudioIoError::DeviceBusy("hw:busy".into()))
        );
        assert_eq!(
            open(&backend, &output_only("hw:gone")),
            Err(AudioIoError::DeviceNotFound("hw:gone".into()))
        );
        assert_eq!(
            open(&backend, &output_only("hw:none")),
            Err(AudioIoError::DeviceNotFound("hw:none".into()))
        );
        // An input device without active channels is ignored, so the rates need not match.
        let idle_input = StreamConfig {
            input_channels: Vec::new(),
            ..mismatched
        };
        assert_eq!(backend.plan(&idle_input).unwrap().sample_rate, 44_100);
        let none = StreamConfig {
            input_device: None,
            output_device: None,
            ..config
        };
        assert!(matches!(
            open(&backend, &none),
            Err(AudioIoError::InvalidConfig(_))
        ));
    }

    #[test]
    fn without_libasound_nothing_is_listed() {
        let backend = AlsaBackend::with_system(Arc::new(NoAlsa));
        assert_eq!(backend.devices(), Err(AudioIoError::Unsupported));
        assert_eq!(
            backend.watch_devices(Box::new(|_| {})),
            Err(AudioIoError::Unsupported)
        );
    }

    #[test]
    fn the_watcher_reports_card_list_changes() {
        let system = Arc::new(FakeAlsa::default());
        *lock(&system.cards) = vec!["PCH".into()];
        let mut backend = AlsaBackend::with_system(Arc::clone(&system) as Arc<dyn AlsaSystem>);
        backend.watch_interval = Duration::from_millis(5);
        let (tx, rx) = mpsc::channel();
        backend
            .watch_devices(Box::new(move |event| {
                let _ = tx.send(event);
            }))
            .unwrap();
        // No change, no event.
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
        lock(&system.cards).push("USB".into());
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(30)).unwrap(),
            StreamEvent::DevicesChanged
        );
        lock(&system.cards).clear();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(30)).unwrap(),
            StreamEvent::DevicesChanged
        );
        // Dropping the backend stops the watcher (the sender goes with its thread).
        drop(backend);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(30)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn the_handler_may_drop_the_backend_of_its_own_watcher() {
        let system = Arc::new(FakeAlsa::default());
        let mut backend = AlsaBackend::with_system(Arc::clone(&system) as Arc<dyn AlsaSystem>);
        backend.watch_interval = Duration::from_millis(5);
        let slot: Arc<Mutex<Option<AlsaBackend>>> = Arc::default();
        let (tx, rx) = mpsc::channel();
        let own = Arc::clone(&slot);
        backend
            .watch_devices(Box::new(move |event| {
                let taken = lock(&own).take();
                drop(taken);
                let _ = tx.send(event);
            }))
            .unwrap();
        *lock(&slot) = Some(backend);
        lock(&system.cards).push("USB".into());
        let timeout = Duration::from_secs(10);
        assert_eq!(rx.recv_timeout(timeout), Ok(StreamEvent::DevicesChanged));
        assert_eq!(
            rx.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
}
