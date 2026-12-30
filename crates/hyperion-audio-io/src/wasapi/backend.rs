//! [`WasapiBackend`]: endpoint enumeration, device probing and hot-plug notifications.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_EXCLUSIVE, DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole, IAudioClient,
    IAudioClient3, IMMDevice, IMMDeviceEnumerator, IMMEndpoint, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, eAll, eCapture, eMultimedia, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::core::{Interface, PCWSTR, implement};

use super::com::{
    Mta, MtaUsage, TaskMem, device_id, device_name, from_waveformat, hr_error, on_mta_thread,
    to_waveformat,
};
use super::plan::{
    LatencyRule, WasapiMode, WaveFormat, exclusive_buffer_sizes, exclusive_candidates,
    hns_to_frames, low_latency_buffer_sizes, probe_sample_rates,
};
use super::stream::{StreamLink, WasapiStream};
use crate::channel_map::windows_audio_channel;
use crate::events::{EventDispatcher, EventHub, lock};
use crate::{
    AudioBackend, AudioCallback, AudioIoError, AudioStream, BackendKind, BufferSizes, ChannelInfo,
    DeviceId, DeviceInfo, StreamConfig, StreamEvent, StreamEventHandler,
};

/// Streams and the device listener that hot-plug notifications go to.
#[derive(Debug, Default)]
pub(crate) struct Registry {
    streams: Mutex<Vec<Weak<StreamLink>>>,
    listener: Mutex<Option<EventDispatcher>>,
    listener_hub: Arc<EventHub>,
    has_listener: AtomicBool,
}

impl Registry {
    /// Tracks a stream for device-lost and hot-plug events.
    pub(crate) fn register(&self, link: &Arc<StreamLink>) {
        let mut streams = lock(&self.streams);
        streams.retain(|weak| weak.strong_count() > 0);
        streams.push(Arc::downgrade(link));
    }

    fn live_streams(&self) -> Vec<Arc<StreamLink>> {
        lock(&self.streams)
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }

    fn broadcast(&self, event: &StreamEvent) {
        for link in self.live_streams() {
            link.hub.post(event.clone());
        }
        if self.has_listener.load(Ordering::Acquire) {
            self.listener_hub.post(event.clone());
        }
    }

    fn device_gone(&self, id: &str) {
        for link in self.live_streams() {
            if link.uses_device(id) {
                link.mark_lost();
            }
        }
        self.broadcast(&StreamEvent::DevicesChanged);
    }
}

/// `IMMNotificationClient` implementation. Runs on system threads: it only posts events, the
/// dispatcher threads deliver them (re-opening a device inside these callbacks can deadlock).
#[implement(IMMNotificationClient)]
struct Notifier {
    registry: Arc<Registry>,
}

fn pcwstr_to_string(s: &PCWSTR) -> Option<String> {
    if s.is_null() {
        return None;
    }
    // SAFETY: the system passes a valid NUL-terminated UTF-16 string for the call's duration.
    unsafe { s.to_string() }.ok()
}

impl IMMNotificationClient_Impl for Notifier_Impl {
    fn OnDeviceStateChanged(
        &self,
        pwstrdeviceid: &PCWSTR,
        dwnewstate: DEVICE_STATE,
    ) -> windows::core::Result<()> {
        match pcwstr_to_string(pwstrdeviceid) {
            Some(id) if dwnewstate != DEVICE_STATE_ACTIVE => self.registry.device_gone(&id),
            _ => self.registry.broadcast(&StreamEvent::DevicesChanged),
        }
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        self.registry.broadcast(&StreamEvent::DevicesChanged);
        Ok(())
    }

    fn OnDeviceRemoved(&self, pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        match pcwstr_to_string(pwstrdeviceid) {
            Some(id) => self.registry.device_gone(&id),
            None => self.registry.broadcast(&StreamEvent::DevicesChanged),
        }
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows::core::Result<()> {
        // One notification per role arrives; the legacy engine followed the multimedia role.
        if role == eMultimedia {
            self.registry.broadcast(&StreamEvent::DefaultDeviceChanged {
                input: flow == eCapture,
                output: flow == eRender,
            });
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

/// COM state shared by the backend and its streams.
#[derive(Debug)]
pub(crate) struct Shared {
    pub(crate) enumerator: Mta<IMMDeviceEnumerator>,
    notifier: Mta<IMMNotificationClient>,
    pub(crate) registry: Arc<Registry>,
    _mta: MtaUsage,
}

impl Drop for Shared {
    fn drop(&mut self) {
        let enumerator = &self.enumerator;
        let notifier = &self.notifier;
        let _ = on_mta_thread(|| {
            // SAFETY: plain COM call on an MTA thread with objects created in the MTA.
            unsafe {
                enumerator
                    .0
                    .UnregisterEndpointNotificationCallback(&notifier.0)
            }
            .map_err(|err| hr_error("UnregisterEndpointNotificationCallback", &err))
        });
    }
}

/// WASAPI backend for one [`WasapiMode`].
///
/// Creating the backend registers for endpoint notifications; it does not open any device.
/// Enumeration ([`AudioBackend::devices`]) activates audio clients to read formats and periods
/// but never starts a stream.
#[derive(Debug)]
pub struct WasapiBackend {
    mode: WasapiMode,
    latency_rule: LatencyRule,
    shared: Arc<Shared>,
}

impl WasapiBackend {
    /// Creates a backend for `mode`.
    pub fn new(mode: WasapiMode) -> Result<Self, AudioIoError> {
        let mta = MtaUsage::new()?;
        let registry = Arc::new(Registry::default());
        let notifier_registry = Arc::clone(&registry);
        let (enumerator, notifier) = on_mta_thread(move || {
            // SAFETY: COM is initialised (MTA) on this helper thread.
            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                    .map_err(|err| hr_error("CoCreateInstance(MMDeviceEnumerator)", &err))?;
            let notifier: IMMNotificationClient = Notifier {
                registry: notifier_registry,
            }
            .into();
            // SAFETY: both objects are valid; the registration is undone in `Shared::drop`.
            unsafe { enumerator.RegisterEndpointNotificationCallback(&notifier) }
                .map_err(|err| hr_error("RegisterEndpointNotificationCallback", &err))?;
            Ok((Mta(enumerator), Mta(notifier)))
        })?;
        Ok(Self {
            mode,
            latency_rule: LatencyRule::default(),
            shared: Arc::new(Shared {
                enumerator,
                notifier,
                registry,
                _mta: mta,
            }),
        })
    }

    /// The mode this backend opens streams in.
    pub fn mode(&self) -> WasapiMode {
        self.mode
    }

    /// Sets how streams opened from now on report their latency (default:
    /// [`LatencyRule::StreamLatencyPlusPeriod`], the legacy rule; see [`LatencyRule`]).
    #[must_use]
    pub fn with_latency_rule(mut self, rule: LatencyRule) -> Self {
        self.latency_rule = rule;
        self
    }

    /// The latency rule streams opened from this backend use.
    pub fn latency_rule(&self) -> LatencyRule {
        self.latency_rule
    }

    /// Opens a stream and returns the concrete type (stats, xrun counters).
    pub fn open(
        &self,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
        events: StreamEventHandler,
    ) -> Result<WasapiStream, AudioIoError> {
        if config.share_mode != self.mode.share_mode() {
            return Err(AudioIoError::InvalidConfig(format!(
                "{} streams need share mode {:?}",
                self.mode.type_name(),
                self.mode.share_mode()
            )));
        }
        WasapiStream::open(
            &self.shared,
            self.mode,
            self.latency_rule,
            config,
            callback,
            events,
        )
    }
}

/// Endpoint data needed to describe a device.
struct Probe {
    format: WaveFormat,
    rates: Vec<u32>,
    buffer_sizes: Vec<u32>,
}

fn probe(device: &IMMDevice, mode: WasapiMode) -> Result<Probe, AudioIoError> {
    // SAFETY: COM calls on an MTA thread; the mix format is freed by `TaskMem`.
    unsafe {
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|err| hr_error("IMMDevice::Activate", &err))?;
        let mix = TaskMem(
            client
                .GetMixFormat()
                .map_err(|err| hr_error("IAudioClient::GetMixFormat", &err))?,
        );
        let mix_format = from_waveformat(mix.0).ok_or_else(|| AudioIoError::Backend {
            code: -1,
            message: "unsupported mix format".into(),
        })?;
        let rate = mix_format.sample_rate;
        let mut default_period = 0i64;
        let mut min_period = 0i64;
        client
            .GetDevicePeriod(Some(&raw mut default_period), Some(&raw mut min_period))
            .map_err(|err| hr_error("IAudioClient::GetDevicePeriod", &err))?;
        let default_frames = hns_to_frames(default_period, rate);
        let min_frames = hns_to_frames(min_period, rate);
        match mode {
            WasapiMode::Shared => Ok(Probe {
                format: mix_format,
                rates: vec![rate],
                buffer_sizes: vec![default_frames],
            }),
            WasapiMode::LowLatency => {
                let mut sizes = vec![default_frames];
                if let Ok(client3) = client.cast::<IAudioClient3>() {
                    let (mut default, mut fundamental, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
                    if client3
                        .GetSharedModeEnginePeriod(
                            mix.0,
                            &raw mut default,
                            &raw mut fundamental,
                            &raw mut min,
                            &raw mut max,
                        )
                        .is_ok()
                    {
                        sizes = low_latency_buffer_sizes(default, fundamental, min, max);
                    }
                }
                Ok(Probe {
                    format: mix_format,
                    rates: vec![rate],
                    buffer_sizes: sizes,
                })
            }
            WasapiMode::Exclusive => {
                let supported = |format: &WaveFormat| {
                    let raw = to_waveformat(format);
                    client.IsFormatSupported(
                        AUDCLNT_SHAREMODE_EXCLUSIVE,
                        (&raw const raw).cast(),
                        None,
                    ) == windows::Win32::Foundation::S_OK
                };
                let format = exclusive_candidates(
                    mix_format.channels,
                    mix_format.channels,
                    rate,
                    &mix_format,
                )
                .find(|f| supported(f))
                .unwrap_or(mix_format);
                let mut rates: Vec<u32> = probe_sample_rates()
                    .into_iter()
                    .filter(|&r| {
                        supported(&WaveFormat {
                            sample_rate: r,
                            ..format
                        })
                    })
                    .collect();
                if !rates.contains(&rate) {
                    rates.push(rate);
                    rates.sort_unstable();
                }
                Ok(Probe {
                    format,
                    rates,
                    buffer_sizes: exclusive_buffer_sizes(default_frames, min_frames),
                })
            }
        }
    }
}

fn default_id(enumerator: &IMMDeviceEnumerator, flow: EDataFlow) -> Option<String> {
    // SAFETY: plain COM call on an MTA thread.
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eMultimedia) }.ok()?;
    device_id(&device).ok()
}

/// WASAPI endpoints have no channel names: [`windows_audio_channel`] (the 1.x text, see there).
fn channel_names(input: bool, count: u16) -> Vec<ChannelInfo> {
    (0..count)
        .map(|index| ChannelInfo {
            index,
            name: windows_audio_channel(index, input),
        })
        .collect()
}

fn enumerate(shared: &Shared, mode: WasapiMode) -> Result<Vec<DeviceInfo>, AudioIoError> {
    let enumerator = &shared.enumerator.0;
    // SAFETY: COM calls on an MTA thread.
    let collection = unsafe { enumerator.EnumAudioEndpoints(eAll, DEVICE_STATE_ACTIVE) }
        .map_err(|err| hr_error("EnumAudioEndpoints", &err))?;
    // SAFETY: as above.
    let count = unsafe { collection.GetCount() }.map_err(|err| hr_error("GetCount", &err))?;
    let default_out = default_id(enumerator, eRender);
    let default_in = default_id(enumerator, eCapture);
    let mut devices = Vec::new();
    for index in 0..count {
        // SAFETY: `index < count`.
        let Ok(device) = (unsafe { collection.Item(index) }) else {
            continue;
        };
        let Ok(id) = device_id(&device) else {
            continue;
        };
        // SAFETY: COM calls on an MTA thread.
        let flow = unsafe { device.cast::<IMMEndpoint>().and_then(|e| e.GetDataFlow()) };
        let Ok(flow) = flow else {
            continue;
        };
        // A device that cannot be probed (driver error, exclusive use) is still listed with
        // what is known, so saved settings can match it by name.
        let probe = probe(&device, mode).ok();
        let channels = probe.as_ref().map_or(0, |p| p.format.channels);
        let name = device_name(&device).unwrap_or_else(|| id.clone());
        let is_capture = flow == eCapture;
        let default_rate = probe.as_ref().map_or(0, |p| p.format.sample_rate);
        devices.push(DeviceInfo {
            is_default_input: is_capture && default_in.as_deref() == Some(id.as_str()),
            is_default_output: !is_capture && default_out.as_deref() == Some(id.as_str()),
            id: DeviceId(id),
            name,
            backend: BackendKind::Wasapi,
            inputs: if is_capture {
                channel_names(true, channels)
            } else {
                Vec::new()
            },
            outputs: if is_capture {
                Vec::new()
            } else {
                channel_names(false, channels)
            },
            sample_rates: probe.as_ref().map(|p| p.rates.clone()).unwrap_or_default(),
            buffer_sizes: BufferSizes::List(probe.map(|p| p.buffer_sizes).unwrap_or_default()),
            default_sample_rate: default_rate,
            supports_exclusive: mode.is_exclusive(),
            has_control_panel: false,
        });
    }
    Ok(devices)
}

impl AudioBackend for WasapiBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Wasapi
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>, AudioIoError> {
        let shared = &*self.shared;
        let mode = self.mode;
        on_mta_thread(|| enumerate(shared, mode))
    }

    fn open_stream(
        &self,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
        events: StreamEventHandler,
    ) -> Result<Box<dyn AudioStream>, AudioIoError> {
        Ok(Box::new(self.open(config, callback, events)?))
    }

    fn watch_devices(&self, handler: StreamEventHandler) -> Result<(), AudioIoError> {
        let registry = &self.shared.registry;
        let mut listener = lock(&registry.listener);
        // Drop the previous dispatcher (delivers what it has) before starting the new one.
        *listener = None;
        *listener = Some(EventDispatcher::spawn(
            Arc::clone(&registry.listener_hub),
            handler,
        )?);
        registry.has_listener.store(true, Ordering::Release);
        Ok(())
    }
}
