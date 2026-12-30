//! [`WasapiStream`]: one device thread per stream running event-driven WASAPI clients.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use hyperion_core::{AudioBuffer, AudioViewMut};
use hyperion_rt::{AtomicF32, HostTime, RtScope};
use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AudioSessionDisconnectReason, AudioSessionState,
    DEVICE_STATE_ACTIVE, DisconnectReasonFormatChanged, EDataFlow, IAudioCaptureClient,
    IAudioClient, IAudioClient3, IAudioClock, IAudioRenderClient, IAudioSessionControl,
    IAudioSessionEvents, IAudioSessionEvents_Impl, IMMDevice, IMMDeviceEnumerator, IMMEndpoint,
    MMDeviceEnumerator, WAVEFORMATEX, eCapture, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::System::Threading::{INFINITE, WaitForMultipleObjects, WaitForSingleObject};
use windows::core::{BOOL, GUID, Interface, PCWSTR, implement};

use super::backend::Shared;
use super::com::{ComThread, Event, TaskMem, from_waveformat, hr_error, to_waveformat};
use super::plan::{
    LatencyRule, WasapiMode, WaveFormat, channels_to_open, exclusive_candidates,
    exclusive_period_hns, frames_to_hns, hns_to_frames, input_ring_frames, reported_latency,
};
use crate::convert::{SampleCodec, Scaling};
use crate::events::{EventDispatcher, EventHub};
use crate::rt_support::DeviceThread;
use crate::{
    AudioCallback, AudioIo, AudioIoError, AudioStream, BackendKind, StreamConfig, StreamEvent,
    StreamEventHandler, StreamInfo, StreamTime,
};

/// How long a device event may stay silent before the wait counts a time-out.
const EVENT_TIMEOUT_MS: u32 = 2_000;

/// After a start, device events are not counted as xruns for this long (or four device buffers,
/// whichever is longer). Measured on a USB interface in shared mode (2026-11-12): the engine drains
/// the silent pre-roll and capture positions jump within the first ~100 ms (one stray event at
/// 264 ms), while the following seconds stayed clean. The legacy watchdog likewise lets a fresh
/// stream settle. Lost frames still advance the position and set `discontinuity`.
const STARTUP_SETTLE_NS: u64 = 300_000_000;

/// Exclusive mode: the render clock is compared with the host clock over windows this long.
const THROUGHPUT_WINDOW_NS: u64 = 250_000_000;

/// The device clock advanced `advanced` frames in `elapsed_ns` of host time: did it fall behind
/// by more than two periods plus 0.1 % (clock drift between the two clocks)?
fn clock_fell_behind(elapsed_ns: u64, advanced: u64, rate: u32, period: u32) -> bool {
    let expected = u128::from(elapsed_ns) * u128::from(rate) / 1_000_000_000;
    let expected = u64::try_from(expected).unwrap_or(u64::MAX);
    let allowance = 2 * u64::from(period) + expected / 1000;
    expected > advanced.saturating_add(allowance)
}
/// How long `start`/`stop` wait for the device thread.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
/// Device threads that did not open in time (stuck in a driver call); joined once they return.
static LATE_THREADS: hyperion_rt::thread::LateJoins = hyperion_rt::thread::LateJoins::new();
/// How long opening waits for the device thread to initialise the clients.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// Time constant of the DSP-load average.
const LOAD_TIME_CONSTANT_S: f64 = 0.1;

const CMD_NONE: u8 = 0;
const CMD_START: u8 = 1;
const CMD_STOP: u8 = 2;
const CMD_CLOSE: u8 = 3;

/// What the backend's notification client and the session callbacks know about a stream.
#[derive(Debug)]
pub(crate) struct StreamLink {
    input_id: Option<String>,
    output_id: Option<String>,
    pub(crate) hub: Arc<EventHub>,
    /// One device-lost/reset report per stream.
    reported: AtomicBool,
    /// The stream cannot run any more.
    invalidated: AtomicBool,
}

impl StreamLink {
    /// `true` when the stream uses the endpoint `id`.
    pub(crate) fn uses_device(&self, id: &str) -> bool {
        self.input_id.as_deref() == Some(id) || self.output_id.as_deref() == Some(id)
    }

    /// Invalidates the stream and reports [`StreamEvent::DeviceLost`] once. Not real-time safe.
    pub(crate) fn mark_lost(&self) {
        self.invalidated.store(true, Ordering::Release);
        if !self.reported.swap(true, Ordering::AcqRel) {
            self.hub.post(StreamEvent::DeviceLost);
        }
    }

    /// Invalidates the stream and reports [`StreamEvent::ResetRequested`] once (the device format
    /// changed; reopening works). Not real-time safe.
    fn report_reset(&self) {
        self.invalidated.store(true, Ordering::Release);
        if !self.reported.swap(true, Ordering::AcqRel) {
            self.hub.post(StreamEvent::ResetRequested);
        }
    }
}

/// `IAudioSessionEvents`: the session of a running client was disconnected.
#[implement(IAudioSessionEvents)]
struct SessionEvents {
    link: Arc<StreamLink>,
}

impl IAudioSessionEvents_Impl for SessionEvents_Impl {
    fn OnDisplayNameChanged(&self, _: &PCWSTR, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnIconPathChanged(&self, _: &PCWSTR, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnSimpleVolumeChanged(&self, _: f32, _: BOOL, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnChannelVolumeChanged(
        &self,
        _: u32,
        _: *const f32,
        _: u32,
        _: *const GUID,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnGroupingParamChanged(&self, _: *const GUID, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnStateChanged(&self, _: AudioSessionState) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnSessionDisconnected(
        &self,
        reason: AudioSessionDisconnectReason,
    ) -> windows::core::Result<()> {
        // Device removal, server shutdown, logoff and exclusive-mode override end the stream for
        // good (a reopen reports `DeviceBusy` while another application holds the device); a
        // format change only needs a reopen.
        if reason == DisconnectReasonFormatChanged {
            self.link.report_reset();
        } else {
            self.link.mark_lost();
        }
        Ok(())
    }
}

/// Device-side facts about an open stream (for logs, settings UI and device trials).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasapiStreamDetails {
    /// Mode the stream runs in.
    pub mode: WasapiMode,
    /// Negotiated capture format.
    pub input_format: Option<WaveFormat>,
    /// Negotiated render format.
    pub output_format: Option<WaveFormat>,
    /// Capture endpoint buffer (`GetBufferSize`) in frames.
    pub input_buffer_frames: u32,
    /// Render endpoint buffer (`GetBufferSize`) in frames.
    pub output_buffer_frames: u32,
    /// Capture stream latency reported by `GetStreamLatency`, in frames.
    pub input_stream_latency_frames: u32,
    /// Render stream latency reported by `GetStreamLatency`, in frames.
    pub output_stream_latency_frames: u32,
    /// Rule that turned the stream latencies into [`StreamInfo`]'s latencies.
    pub latency_rule: LatencyRule,
}

/// Counters of a running WASAPI stream.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WasapiStats {
    /// Callback periods processed.
    pub periods: u64,
    /// Input overruns/discontinuities (the sum of the three counters below).
    pub input_xruns: u64,
    /// Capture packets the device flagged or whose position jumped (the device lost input).
    pub input_device_gaps: u64,
    /// Capture packets that overflowed the input ring (the callback fell behind).
    pub input_overflows: u64,
    /// Periods the callback got less input than a full period (capture fell behind).
    pub input_shortfalls: u64,
    /// Output underruns.
    pub output_xruns: u64,
    /// Waits that timed out without a device event.
    pub timeouts: u64,
    /// Longest callback in nanoseconds.
    pub max_callback_ns: u64,
    /// Longest time between two device events the thread handled, in nanoseconds (an OS stall
    /// of the device thread longer than the device buffer shows up here and as xruns).
    pub max_event_gap_ns: u64,
    /// Exclusive mode: throughput windows in which the render clock fell behind the host clock
    /// (also counted in `output_xruns`).
    pub clock_stalls: u64,
    /// Frames handed to the render endpoint since the last start (silent pre-roll included).
    pub rendered_frames: u64,
    /// Exclusive mode: frames the render clock reported played at the last device event
    /// (0 without a clock or in shared mode).
    pub clock_played_frames: u64,
    /// Smoothed DSP load.
    pub dsp_load: f32,
    /// The device thread runs with real-time scheduling.
    pub thread_promoted: bool,
}

/// State shared by the stream handle and its device thread.
#[derive(Debug)]
struct Control {
    command: AtomicU8,
    wake: Event,
    running: AtomicBool,
    promoted: AtomicBool,
    periods: AtomicU64,
    input_xruns: AtomicU64,
    input_device_gaps: AtomicU64,
    input_overflows: AtomicU64,
    input_shortfalls: AtomicU64,
    output_xruns: AtomicU64,
    timeouts: AtomicU64,
    max_callback_ns: AtomicU64,
    max_event_gap_ns: AtomicU64,
    clock_stalls: AtomicU64,
    rendered_frames: AtomicU64,
    clock_played_frames: AtomicU64,
    load: AtomicF32,
}

impl Control {
    fn new() -> Result<Self, AudioIoError> {
        Ok(Self {
            command: AtomicU8::new(CMD_NONE),
            wake: Event::new()?,
            running: AtomicBool::new(false),
            promoted: AtomicBool::new(false),
            periods: AtomicU64::new(0),
            input_xruns: AtomicU64::new(0),
            input_device_gaps: AtomicU64::new(0),
            input_overflows: AtomicU64::new(0),
            input_shortfalls: AtomicU64::new(0),
            output_xruns: AtomicU64::new(0),
            timeouts: AtomicU64::new(0),
            max_callback_ns: AtomicU64::new(0),
            max_event_gap_ns: AtomicU64::new(0),
            clock_stalls: AtomicU64::new(0),
            rendered_frames: AtomicU64::new(0),
            clock_played_frames: AtomicU64::new(0),
            load: AtomicF32::new(0.0),
        })
    }

    fn take_command(&self) -> u8 {
        self.command.swap(CMD_NONE, Ordering::AcqRel)
    }
}

/// A WASAPI stream. Dropping it stops the device and releases it.
#[derive(Debug)]
pub struct WasapiStream {
    info: StreamInfo,
    details: WasapiStreamDetails,
    control: Arc<Control>,
    link: Arc<StreamLink>,
    acks: Receiver<Result<(), AudioIoError>>,
    thread: Option<JoinHandle<()>>,
    _events: EventDispatcher,
    _shared: Arc<Shared>,
}

/// Everything the device thread needs to open the clients.
struct Setup {
    mode: WasapiMode,
    latency_rule: LatencyRule,
    sample_rate: u32,
    buffer_frames: u32,
    input: Option<(String, Vec<u16>)>,
    output: Option<(String, Vec<u16>)>,
}

impl WasapiStream {
    pub(crate) fn open(
        shared: &Arc<Shared>,
        mode: WasapiMode,
        latency_rule: LatencyRule,
        config: &StreamConfig,
        callback: Box<dyn AudioCallback>,
        events: StreamEventHandler,
    ) -> Result<Self, AudioIoError> {
        if config.sample_rate == 0 {
            return Err(AudioIoError::InvalidConfig("sample rate is 0".into()));
        }
        if config.input_device.is_none() && !config.input_channels.is_empty() {
            return Err(AudioIoError::InvalidConfig(
                "input channels selected without an input device".into(),
            ));
        }
        if config.output_device.is_none() && !config.output_channels.is_empty() {
            return Err(AudioIoError::InvalidConfig(
                "output channels selected without an output device".into(),
            ));
        }
        let input = config
            .input_device
            .as_ref()
            .filter(|_| !config.input_channels.is_empty())
            .map(|id| (id.0.clone(), config.input_channels.clone()));
        let output = config
            .output_device
            .as_ref()
            .filter(|_| !config.output_channels.is_empty())
            .map(|id| (id.0.clone(), config.output_channels.clone()));
        if input.is_none() && output.is_none() {
            return Err(AudioIoError::InvalidConfig(
                "no device with active channels".into(),
            ));
        }

        let hub = Arc::new(EventHub::default());
        let link = Arc::new(StreamLink {
            input_id: input.as_ref().map(|(id, _)| id.clone()),
            output_id: output.as_ref().map(|(id, _)| id.clone()),
            hub: Arc::clone(&hub),
            reported: AtomicBool::new(false),
            invalidated: AtomicBool::new(false),
        });
        let dispatcher = EventDispatcher::spawn(hub, events)?;
        LATE_THREADS.join_ended();
        let control = Arc::new(Control::new()?);
        let setup = Setup {
            mode,
            latency_rule,
            sample_rate: config.sample_rate,
            buffer_frames: config.buffer_frames,
            input,
            output,
        };
        let (init_tx, init_rx) = sync_channel(1);
        let (ack_tx, ack_rx) = sync_channel(1);
        let thread_control = Arc::clone(&control);
        let thread_link = Arc::clone(&link);
        let thread = thread::Builder::new()
            .name("hyperion-wasapi".into())
            .spawn(move || {
                device_thread(
                    setup,
                    callback,
                    &thread_control,
                    &thread_link,
                    &init_tx,
                    &ack_tx,
                );
            })
            .map_err(|err| AudioIoError::Backend {
                code: i64::from(err.raw_os_error().unwrap_or(-1)),
                message: format!("cannot start the WASAPI device thread: {err}"),
            })?;
        let opened = init_rx.recv_timeout(OPEN_TIMEOUT);
        let (info, details) = match opened {
            Ok(Ok(opened)) => opened,
            Ok(Err(err)) => {
                let _ = thread.join();
                return Err(err);
            }
            Err(_) => {
                control.command.store(CMD_CLOSE, Ordering::Release);
                control.wake.set();
                // The device thread is stuck in a driver call: keep its handle so it is joined
                // once it returns (next open), instead of dropping it detached.
                LATE_THREADS.keep(thread);
                return Err(AudioIoError::Backend {
                    code: -1,
                    message: "the WASAPI device did not open in time".into(),
                });
            }
        };
        shared.registry.register(&link);
        Ok(Self {
            info,
            details,
            control,
            link,
            acks: ack_rx,
            thread: Some(thread),
            _events: dispatcher,
            _shared: Arc::clone(shared),
        })
    }

    /// Device-side facts (formats, endpoint buffers, stream latencies).
    pub fn details(&self) -> &WasapiStreamDetails {
        &self.details
    }

    /// Counters since the stream was opened.
    pub fn stats(&self) -> WasapiStats {
        let c = &self.control;
        WasapiStats {
            periods: c.periods.load(Ordering::Acquire),
            input_xruns: c.input_xruns.load(Ordering::Acquire),
            input_device_gaps: c.input_device_gaps.load(Ordering::Acquire),
            input_overflows: c.input_overflows.load(Ordering::Acquire),
            input_shortfalls: c.input_shortfalls.load(Ordering::Acquire),
            output_xruns: c.output_xruns.load(Ordering::Acquire),
            timeouts: c.timeouts.load(Ordering::Acquire),
            max_callback_ns: c.max_callback_ns.load(Ordering::Acquire),
            max_event_gap_ns: c.max_event_gap_ns.load(Ordering::Acquire),
            clock_stalls: c.clock_stalls.load(Ordering::Acquire),
            rendered_frames: c.rendered_frames.load(Ordering::Acquire),
            clock_played_frames: c.clock_played_frames.load(Ordering::Acquire),
            dsp_load: c.load.load(Ordering::Acquire),
            thread_promoted: c.promoted.load(Ordering::Acquire),
        }
    }

    fn command(&self, command: u8) -> Result<(), AudioIoError> {
        // Drop a stale acknowledgement (a command that timed out earlier).
        while self.acks.try_recv().is_ok() {}
        self.control.command.store(command, Ordering::Release);
        self.control.wake.set();
        self.acks.recv_timeout(COMMAND_TIMEOUT).unwrap_or_else(|_| {
            Err(AudioIoError::Backend {
                code: -1,
                message: "the WASAPI device thread did not respond".into(),
            })
        })
    }
}

impl AudioStream for WasapiStream {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn start(&mut self) -> Result<(), AudioIoError> {
        if self.link.invalidated.load(Ordering::Acquire) {
            return Err(AudioIoError::StreamInvalidated);
        }
        self.command(CMD_START)
    }

    fn stop(&mut self) -> Result<(), AudioIoError> {
        self.command(CMD_STOP)
    }

    fn is_running(&self) -> bool {
        self.control.running.load(Ordering::Acquire)
    }

    fn dsp_load(&self) -> f32 {
        self.control.load.load(Ordering::Acquire)
    }

    fn xrun_count(&self) -> Option<u64> {
        let s = self.stats();
        Some(s.input_xruns + s.output_xruns)
    }
}

impl Drop for WasapiStream {
    fn drop(&mut self) {
        self.control.command.store(CMD_CLOSE, Ordering::Release);
        self.control.wake.set();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One opened endpoint.
struct Endpoint {
    client: IAudioClient,
    event: Event,
    format: WaveFormat,
    codec: SampleCodec,
    /// Device buffer (`GetBufferSize`).
    buffer_frames: u32,
    /// Frames per device event.
    period_frames: u32,
    /// Device channel of each planar channel.
    map: Vec<u16>,
    stream_latency_hns: i64,
    session: Option<(IAudioSessionControl, IAudioSessionEvents)>,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if let Some((control, events)) = self.session.take() {
            // SAFETY: plain COM call on the device thread that registered it.
            let _ = unsafe { control.UnregisterAudioSessionNotification(&events) };
        }
        // SAFETY: plain COM call; stopping an already stopped client is harmless.
        let _ = unsafe { self.client.Stop() };
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}

fn find_device(
    enumerator: &IMMDeviceEnumerator,
    id: &str,
    flow: EDataFlow,
) -> Result<IMMDevice, AudioIoError> {
    let id_w = wide(id);
    // SAFETY: `id_w` is NUL-terminated and outlives the call.
    let device = unsafe { enumerator.GetDevice(PCWSTR(id_w.as_ptr())) }
        .map_err(|_| AudioIoError::DeviceNotFound(id.to_owned()))?;
    // SAFETY: plain COM calls.
    let actual = unsafe { device.cast::<IMMEndpoint>().and_then(|e| e.GetDataFlow()) }
        .map_err(|err| hr_error("IMMEndpoint::GetDataFlow", &err))?;
    if actual != flow {
        let what = if flow == eRender {
            "an output"
        } else {
            "an input"
        };
        return Err(AudioIoError::InvalidConfig(format!(
            "device {id} is not {what} device"
        )));
    }
    // SAFETY: plain COM call.
    let state = unsafe { device.GetState() }.map_err(|err| hr_error("GetState", &err))?;
    if state != DEVICE_STATE_ACTIVE {
        return Err(AudioIoError::DeviceNotFound(id.to_owned()));
    }
    Ok(device)
}

fn activate(device: &IMMDevice) -> Result<IAudioClient, AudioIoError> {
    // SAFETY: plain COM call on an MTA thread.
    unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|err| hr_error("IMMDevice::Activate", &err))
}

fn mix_format(client: &IAudioClient) -> Result<(WaveFormat, TaskMem<WAVEFORMATEX>), AudioIoError> {
    // SAFETY: plain COM call; the result is freed by `TaskMem`.
    let raw =
        TaskMem(unsafe { client.GetMixFormat() }.map_err(|err| hr_error("GetMixFormat", &err))?);
    // SAFETY: `GetMixFormat` returns a complete WAVEFORMATEX(TENSIBLE).
    let format = unsafe { from_waveformat(raw.0) }.ok_or_else(|| AudioIoError::Backend {
        code: -1,
        message: "unsupported mix format".into(),
    })?;
    Ok((format, raw))
}

/// Opens one endpoint in `mode` (format negotiation, buffer alignment flow, event handle).
fn open_endpoint(
    enumerator: &IMMDeviceEnumerator,
    id: &str,
    flow: EDataFlow,
    setup: &Setup,
    active: &[u16],
    link: &Arc<StreamLink>,
) -> Result<Endpoint, AudioIoError> {
    let device = find_device(enumerator, id, flow)?;
    let mut client = activate(&device)?;
    let (mix, mix_raw) = mix_format(&client)?;
    let rate = setup.sample_rate;
    let need = channels_to_open(active);
    let mut default_period = 0i64;
    let mut min_period = 0i64;
    // SAFETY: valid out pointers.
    unsafe { client.GetDevicePeriod(Some(&raw mut default_period), Some(&raw mut min_period)) }
        .map_err(|err| hr_error("GetDevicePeriod", &err))?;

    let (format, period_frames) = match setup.mode {
        WasapiMode::Exclusive => {
            let format = exclusive_candidates(need, mix.channels.max(need), rate, &mix)
                .find(|f| {
                    let raw = to_waveformat(f);
                    // SAFETY: `raw` is a complete format structure.
                    let hr = unsafe {
                        client.IsFormatSupported(
                            AUDCLNT_SHAREMODE_EXCLUSIVE,
                            (&raw const raw).cast(),
                            None,
                        )
                    };
                    hr == windows::Win32::Foundation::S_OK
                })
                .ok_or_else(|| {
                    AudioIoError::InvalidConfig(format!(
                        "no exclusive-mode format with {need} channels at {rate} Hz"
                    ))
                })?;
            let raw = to_waveformat(&format);
            // 0 frames = the device's default period (legacy default buffer size).
            let mut period = if setup.buffer_frames == 0 {
                default_period.max(min_period)
            } else {
                exclusive_period_hns(setup.buffer_frames, rate, min_period)
            };
            let mut attempt = 0;
            loop {
                // SAFETY: `raw` outlives the call; no session GUID.
                let result = unsafe {
                    client.Initialize(
                        AUDCLNT_SHAREMODE_EXCLUSIVE,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        period,
                        period,
                        (&raw const raw).cast(),
                        None,
                    )
                };
                match result {
                    Ok(()) => break,
                    Err(err) if err.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED && attempt == 0 => {
                        // Alignment flow: the failed client reports the aligned size; a fresh
                        // client is initialised with exactly that duration.
                        // SAFETY: plain COM call.
                        let aligned = unsafe { client.GetBufferSize() }
                            .map_err(|err| hr_error("GetBufferSize", &err))?;
                        client = activate(&device)?;
                        period = frames_to_hns(aligned, rate);
                        attempt += 1;
                    }
                    Err(err) => return Err(hr_error("IAudioClient::Initialize (exclusive)", &err)),
                }
            }
            (format, 0)
        }
        WasapiMode::Shared => {
            if need > mix.channels {
                return Err(AudioIoError::InvalidConfig(format!(
                    "device has {} channels, channel {} requested",
                    mix.channels,
                    need.saturating_sub(1)
                )));
            }
            let mut flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
            let mut format = mix;
            if rate != mix.sample_rate {
                format.sample_rate = rate;
                flags |=
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            }
            let raw = to_waveformat(&format);
            // SAFETY: `raw` outlives the call.
            unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    0,
                    0,
                    (&raw const raw).cast(),
                    None,
                )
            }
            .map_err(|err| hr_error("IAudioClient::Initialize (shared)", &err))?;
            (format, hns_to_frames(default_period, rate))
        }
        WasapiMode::LowLatency => {
            if need > mix.channels {
                return Err(AudioIoError::InvalidConfig(format!(
                    "device has {} channels, channel {} requested",
                    mix.channels,
                    need.saturating_sub(1)
                )));
            }
            if rate != mix.sample_rate {
                return Err(AudioIoError::InvalidConfig(format!(
                    "low latency mode runs at the device rate ({} Hz), {rate} Hz requested",
                    mix.sample_rate
                )));
            }
            let client3 = client
                .cast::<IAudioClient3>()
                .map_err(|_| AudioIoError::Unsupported)?;
            let (mut default, mut fundamental, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
            // SAFETY: the mix format pointer is valid; out pointers are valid.
            unsafe {
                client3.GetSharedModeEnginePeriod(
                    mix_raw.0,
                    &raw mut default,
                    &raw mut fundamental,
                    &raw mut min,
                    &raw mut max,
                )
            }
            .map_err(|err| hr_error("GetSharedModeEnginePeriod", &err))?;
            // 0 frames = the engine's default period.
            let requested = if setup.buffer_frames == 0 {
                default
            } else {
                setup.buffer_frames
            };
            let period = round_up_period(requested, fundamental, min, max);
            // SAFETY: the mix format pointer is valid.
            unsafe {
                client3.InitializeSharedAudioStream(
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    period,
                    mix_raw.0,
                    None,
                )
            }
            .map_err(|err| hr_error("InitializeSharedAudioStream", &err))?;
            // Another client may already run the engine at a different period.
            let mut current = period;
            let mut current_format: *mut WAVEFORMATEX = core::ptr::null_mut();
            // SAFETY: valid out pointers; the returned format is freed by `TaskMem`.
            if unsafe {
                client3.GetCurrentSharedModeEnginePeriod(&raw mut current_format, &raw mut current)
            }
            .is_ok()
            {
                let _free = TaskMem(current_format);
            } else {
                current = period;
            }
            (mix, current)
        }
    };

    let sample_format = format.sample_format().ok_or_else(|| {
        AudioIoError::InvalidConfig(format!("unsupported device format {format:?}"))
    })?;
    let codec = SampleCodec::new(sample_format, Scaling::Wasapi)?;
    let event = Event::new()?;
    // SAFETY: plain COM calls on an initialised client.
    let (buffer_frames, stream_latency) = unsafe {
        client
            .SetEventHandle(event.handle())
            .map_err(|err| hr_error("SetEventHandle", &err))?;
        (
            client
                .GetBufferSize()
                .map_err(|err| hr_error("GetBufferSize", &err))?,
            client.GetStreamLatency().unwrap_or(0),
        )
    };
    let period_frames = if period_frames == 0 {
        buffer_frames
    } else {
        period_frames.min(buffer_frames)
    };
    // Session notifications are best effort: device loss is also detected from call failures.
    // SAFETY: plain COM calls; the registration is undone in `Endpoint::drop`.
    let session = unsafe {
        client
            .GetService::<IAudioSessionControl>()
            .ok()
            .and_then(|control| {
                let events: IAudioSessionEvents = SessionEvents {
                    link: Arc::clone(link),
                }
                .into();
                control
                    .RegisterAudioSessionNotification(&events)
                    .ok()
                    .map(|()| (control, events))
            })
    };
    Ok(Endpoint {
        client,
        event,
        format,
        codec,
        buffer_frames,
        period_frames,
        map: active.to_vec(),
        stream_latency_hns: stream_latency,
        session,
    })
}

/// Smallest valid low-latency period at or above `requested`.
fn round_up_period(requested: u32, fundamental: u32, min: u32, max: u32) -> u32 {
    if requested <= min || fundamental == 0 {
        return min.max(1);
    }
    let steps = (requested - min).div_ceil(fundamental);
    min.saturating_add(steps.saturating_mul(fundamental))
        .min(max)
}

/// Capture packets waiting for the callback, planar.
struct InputRing {
    buf: AudioBuffer,
    capacity: usize,
    read: usize,
    len: usize,
}

impl InputRing {
    fn new(channels: usize, capacity: usize) -> Self {
        Self {
            buf: AudioBuffer::new(channels, capacity),
            capacity,
            read: 0,
            len: 0,
        }
    }

    fn clear(&mut self) {
        self.read = 0;
        self.len = 0;
    }

    /// Makes room for `frames` new frames, dropping the oldest. Returns `true` on overflow.
    fn reserve(&mut self, frames: usize) -> bool {
        let excess = (self.len + frames).saturating_sub(self.capacity);
        if excess == 0 {
            return false;
        }
        let dropped = excess.min(self.len);
        self.read = (self.read + dropped) % self.capacity;
        self.len -= dropped;
        true
    }

    /// Appends a packet of `frames` interleaved frames with `device_channels` channels (or
    /// silence when `data` is `None`); planar channel `j` takes device channel `map[j]`. Returns
    /// `true` when old input had to be dropped. Real-time safe.
    fn push(
        &mut self,
        codec: &SampleCodec,
        device_channels: usize,
        map: &[u16],
        data: Option<&[u8]>,
        frames: usize,
    ) -> bool {
        let block = device_channels * codec.bytes_per_sample();
        // A packet larger than the ring keeps only its newest frames.
        let skip = frames.saturating_sub(self.capacity);
        let frames = frames - skip;
        let overflow = self.reserve(frames) || skip > 0;
        let write = (self.read + self.len) % self.capacity;
        let first = frames.min(self.capacity - write);
        let mut view = self.buf.view_mut();
        for (range, src_frame) in [
            (write..write + first, skip),
            (0..frames - first, skip + first),
        ] {
            if range.is_empty() {
                continue;
            }
            let count = range.len();
            let mut part = view.slice_mut(range);
            match data.and_then(|d| d.get(src_frame * block..(src_frame + count) * block)) {
                Some(bytes) => codec.decode_interleaved(bytes, device_channels, map, &mut part),
                None => part.clear(),
            }
        }
        self.len += frames;
        overflow
    }

    /// Moves up to `dst.frames()` frames into `dst`, zero-filling what is missing. Returns the
    /// number of frames that were available. Real-time safe.
    fn pop(&mut self, dst: &mut AudioViewMut<'_>) -> usize {
        let wanted = dst.frames();
        let take = wanted.min(self.len);
        let first = take.min(self.capacity - self.read);
        let src = self.buf.view();
        for ch in 0..dst.num_channels() {
            let Some(out) = dst.get_channel_mut(ch) else {
                break;
            };
            let Some(ring) = src.get_channel(ch) else {
                out.fill(0.0);
                continue;
            };
            let (head, tail) = out.split_at_mut(first.min(out.len()));
            if let Some(s) = ring.get(self.read..self.read + head.len()) {
                head.copy_from_slice(s);
            }
            let second = (take - first).min(tail.len());
            let (tail_data, rest) = tail.split_at_mut(second);
            if let Some(s) = ring.get(..second) {
                tail_data.copy_from_slice(s);
            }
            rest.fill(0.0);
        }
        self.read = (self.read + take) % self.capacity;
        self.len -= take;
        take
    }
}

struct Render {
    endpoint: Endpoint,
    client: IAudioRenderClient,
    clock: Option<(IAudioClock, u64)>,
    /// Frames handed to the device since start (including pre-roll).
    written: u64,
}

struct Capture {
    endpoint: Endpoint,
    client: IAudioCaptureClient,
    /// Expected device position of the next packet.
    next_position: Option<u64>,
}

/// Opened clients plus the callback-side state, owned by the device thread.
struct Device {
    mode: WasapiMode,
    rate: u32,
    period: u32,
    render: Option<Render>,
    capture: Option<Capture>,
    callback: Box<dyn AudioCallback>,
    input: AudioBuffer,
    output: AudioBuffer,
    ring: InputRing,
    position: u64,
    discontinuity: bool,
    input_started: bool,
    /// Xruns are counted from this host time on (see [`STARTUP_SETTLE_NS`]).
    settle_until_ns: u64,
    /// `settle_until_ns` has passed (set at the top of every cycle).
    counting: bool,
    /// Longest device buffer of the stream, in nanoseconds.
    buffer_ns: u64,
    /// Exclusive mode: host time and clock position at the start of the current throughput
    /// window (see [`THROUGHPUT_WINDOW_NS`]).
    clock_anchor: Option<(u64, u64)>,
    panicked: bool,
    load: f32,
    load_alpha: f32,
    period_ns: u64,
}

fn open_device(
    setup: &Setup,
    callback: Box<dyn AudioCallback>,
    link: &Arc<StreamLink>,
) -> Result<(Device, StreamInfo, WasapiStreamDetails), AudioIoError> {
    // SAFETY: COM is initialised (MTA) on the device thread.
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|err| hr_error("CoCreateInstance(MMDeviceEnumerator)", &err))?;
    let capture_endpoint = setup
        .input
        .as_ref()
        .map(|(id, ch)| open_endpoint(&enumerator, id, eCapture, setup, ch, link))
        .transpose()?;
    let render_endpoint = setup
        .output
        .as_ref()
        .map(|(id, ch)| open_endpoint(&enumerator, id, eRender, setup, ch, link))
        .transpose()?;
    let rate = setup.sample_rate;
    let period = render_endpoint
        .as_ref()
        .or(capture_endpoint.as_ref())
        .map_or(0, |e| e.period_frames);
    if period == 0 {
        return Err(AudioIoError::Backend {
            code: -1,
            message: "the device reported an empty buffer".into(),
        });
    }

    let details = WasapiStreamDetails {
        mode: setup.mode,
        input_format: capture_endpoint.as_ref().map(|e| e.format),
        output_format: render_endpoint.as_ref().map(|e| e.format),
        input_buffer_frames: capture_endpoint.as_ref().map_or(0, |e| e.buffer_frames),
        output_buffer_frames: render_endpoint.as_ref().map_or(0, |e| e.buffer_frames),
        input_stream_latency_frames: capture_endpoint
            .as_ref()
            .map_or(0, |e| hns_to_frames(e.stream_latency_hns, rate)),
        output_stream_latency_frames: render_endpoint
            .as_ref()
            .map_or(0, |e| hns_to_frames(e.stream_latency_hns, rate)),
        latency_rule: setup.latency_rule,
    };
    let info = StreamInfo {
        backend: BackendKind::Wasapi,
        sample_rate: rate,
        buffer_frames: period,
        input_channels: setup
            .input
            .as_ref()
            .map(|(_, ch)| ch.clone())
            .unwrap_or_default(),
        output_channels: setup
            .output
            .as_ref()
            .map(|(_, ch)| ch.clone())
            .unwrap_or_default(),
        input_latency_frames: capture_endpoint.as_ref().map_or(0, |e| {
            reported_latency(setup.latency_rule, e.stream_latency_hns, rate, period)
        }),
        output_latency_frames: render_endpoint.as_ref().map_or(0, |e| {
            reported_latency(setup.latency_rule, e.stream_latency_hns, rate, period)
        }),
    };

    let capture = match capture_endpoint {
        Some(endpoint) => {
            // SAFETY: plain COM call on an initialised capture client.
            let client = unsafe { endpoint.client.GetService::<IAudioCaptureClient>() }
                .map_err(|err| hr_error("GetService(IAudioCaptureClient)", &err))?;
            Some(Capture {
                endpoint,
                client,
                next_position: None,
            })
        }
        None => None,
    };
    let render = match render_endpoint {
        Some(endpoint) => {
            // SAFETY: plain COM calls on an initialised render client.
            let (client, clock) = unsafe {
                let client = endpoint
                    .client
                    .GetService::<IAudioRenderClient>()
                    .map_err(|err| hr_error("GetService(IAudioRenderClient)", &err))?;
                let clock = endpoint
                    .client
                    .GetService::<IAudioClock>()
                    .ok()
                    .and_then(|clock| {
                        let freq = clock.GetFrequency().ok()?;
                        (freq > 0).then_some((clock, freq))
                    });
                (client, clock)
            };
            Some(Render {
                endpoint,
                client,
                clock,
                written: 0,
            })
        }
        None => None,
    };

    let in_channels = setup.input.as_ref().map_or(0, |(_, ch)| ch.len());
    let out_channels = setup.output.as_ref().map_or(0, |(_, ch)| ch.len());
    let ring_frames = input_ring_frames(
        period,
        capture.as_ref().map_or(0, |c| c.endpoint.buffer_frames),
    );
    let period_s = f64::from(period) / f64::from(rate);
    let device_buffer = render
        .as_ref()
        .map_or(0, |r| r.endpoint.buffer_frames)
        .max(capture.as_ref().map_or(0, |c| c.endpoint.buffer_frames))
        .max(period);
    let buffer_ns = u64::from(device_buffer) * 1_000_000_000 / u64::from(rate.max(1));
    #[allow(clippy::cast_possible_truncation)]
    let load_alpha = (1.0 - (-period_s / LOAD_TIME_CONSTANT_S).exp()) as f32;
    let device = Device {
        mode: setup.mode,
        rate,
        period,
        render,
        capture,
        callback,
        input: AudioBuffer::new(in_channels, period as usize),
        output: AudioBuffer::new(out_channels, period as usize),
        ring: InputRing::new(in_channels, if in_channels == 0 { 1 } else { ring_frames }),
        position: 0,
        discontinuity: false,
        input_started: false,
        settle_until_ns: 0,
        counting: false,
        buffer_ns,
        clock_anchor: None,
        panicked: false,
        load: 0.0,
        load_alpha,
        period_ns: u64::from(period) * 1_000_000_000 / u64::from(rate),
    };
    Ok((device, info, details))
}

/// Why the streaming loop ended.
enum Exit {
    Stop,
    Close,
    Failed,
}

impl Device {
    /// Pre-rolls silence and starts the clients. Not real-time safe.
    fn start(&mut self) -> Result<(), AudioIoError> {
        self.ring.clear();
        self.input_started = false;
        self.settle_until_ns = HostTime::now()
            .as_nanos()
            .saturating_add(STARTUP_SETTLE_NS.max(self.buffer_ns.saturating_mul(4)));
        self.counting = false;
        self.clock_anchor = None;
        // Position stays monotonic across restarts; the first period after one is discontinuous.
        self.discontinuity = self.position > 0;
        if let Some(capture) = &mut self.capture {
            capture.next_position = None;
            // SAFETY: plain COM call on an initialised client.
            unsafe { capture.endpoint.client.Start() }
                .map_err(|err| hr_error("IAudioClient::Start (capture)", &err))?;
        }
        if let Some(render) = &mut self.render {
            render.written = 0;
            // SAFETY: plain COM calls; the buffer is released before `Start`.
            unsafe {
                let padding = if self.mode.is_exclusive() {
                    0
                } else {
                    render.endpoint.client.GetCurrentPadding().unwrap_or(0)
                };
                let frames = render.endpoint.buffer_frames.saturating_sub(padding);
                if frames > 0 && render.client.GetBuffer(frames).is_ok() {
                    let _ = render
                        .client
                        .ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT.0.cast_unsigned());
                    render.written = u64::from(frames);
                }
                render
                    .endpoint
                    .client
                    .Start()
                    .map_err(|err| hr_error("IAudioClient::Start (render)", &err))?;
            }
        }
        Ok(())
    }

    /// Stops and flushes the clients. Not real-time safe.
    fn stop(&mut self) {
        for client in [
            self.capture.as_ref().map(|c| &c.endpoint.client),
            self.render.as_ref().map(|r| &r.endpoint.client),
        ]
        .into_iter()
        .flatten()
        {
            // SAFETY: plain COM calls on initialised clients.
            unsafe {
                let _ = client.Stop();
                let _ = client.Reset();
            }
        }
    }

    /// The event that paces the stream: render for output and duplex, capture otherwise.
    fn pacing_event(&self) -> Option<&Event> {
        self.render
            .as_ref()
            .map(|r| &r.endpoint.event)
            .or_else(|| self.capture.as_ref().map(|c| &c.endpoint.event))
    }

    /// One device event. Real-time path: COM buffer calls, codecs, the callback.
    fn cycle(
        &mut self,
        control: &Control,
        link: &StreamLink,
        host_ns: u64,
    ) -> windows::core::Result<()> {
        self.counting = host_ns >= self.settle_until_ns;
        self.drain_capture(control, link)?;
        if self.render.is_none() {
            while self.ring.len >= self.period as usize {
                self.process(control, link, host_ns);
            }
            return Ok(());
        }
        let Some(render) = self.render.as_mut() else {
            return Ok(());
        };
        let period = self.period;
        // SAFETY: plain COM calls on running clients.
        let periods = unsafe {
            if self.mode.is_exclusive() {
                1
            } else {
                let padding = render.endpoint.client.GetCurrentPadding()?;
                if padding == 0 && render.written > 0 && self.counting {
                    // The shared buffer ran dry before this event: the engine played silence.
                    self.discontinuity = true;
                    control.output_xruns.fetch_add(1, Ordering::Relaxed);
                    link.hub.rt_xrun(false, true);
                }
                (render.endpoint.buffer_frames.saturating_sub(padding)) / period
            }
        };
        let mut clock_played = None;
        if self.mode.is_exclusive()
            && let Some((clock, freq)) = &render.clock
        {
            let mut position = 0u64;
            // SAFETY: valid out pointer.
            if unsafe { clock.GetPosition(&raw mut position, None) }.is_ok() {
                let played = u128::from(position) * u128::from(self.rate) / u128::from(*freq);
                let played = u64::try_from(played).unwrap_or(u64::MAX);
                control.clock_played_frames.store(played, Ordering::Relaxed);
                clock_played = Some(played);
                if played > render.written {
                    // The device consumed frames that were never written: an underrun.
                    let lost = played - render.written;
                    render.written = played;
                    self.position += lost;
                    self.discontinuity = true;
                    if self.counting {
                        control.output_xruns.fetch_add(1, Ordering::Relaxed);
                        link.hub.rt_xrun(false, true);
                    }
                }
            }
        }
        if let Some(played) = clock_played
            && self.counting
        {
            self.check_throughput(control, link, host_ns, played);
        }
        for _ in 0..periods {
            self.process(control, link, host_ns);
            let Some(render) = &mut self.render else {
                break;
            };
            // SAFETY: WASAPI hands out `period × block_align` writable bytes until
            // `ReleaseBuffer`; they are written only inside this block.
            unsafe {
                let data = render.client.GetBuffer(period)?;
                let bytes = period as usize * render.endpoint.format.block_align() as usize;
                let dst = core::slice::from_raw_parts_mut(data, bytes);
                {
                    let _rt = RtScope::enter();
                    render.endpoint.codec.encode_interleaved(
                        &self.output.view(),
                        &render.endpoint.map,
                        usize::from(render.endpoint.format.channels),
                        dst,
                        period as usize,
                    );
                }
                render.client.ReleaseBuffer(period, 0)?;
            }
            render.written += u64::from(period);
            control
                .rendered_frames
                .store(render.written, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Moves every available capture packet into the input ring.
    fn drain_capture(&mut self, control: &Control, link: &StreamLink) -> windows::core::Result<()> {
        let Some(capture) = &mut self.capture else {
            return Ok(());
        };
        loop {
            // SAFETY: plain COM call on a running client.
            if unsafe { capture.client.GetNextPacketSize() }? == 0 {
                return Ok(());
            }
            let mut data: *mut u8 = core::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut device_position = 0u64;
            // SAFETY: valid out pointers; the packet is released below.
            unsafe {
                capture.client.GetBuffer(
                    &raw mut data,
                    &raw mut frames,
                    &raw mut flags,
                    Some(&raw mut device_position),
                    None,
                )?;
            }
            if frames == 0 {
                // SAFETY: releasing an empty packet; an error here is not meaningful.
                let _ = unsafe { capture.client.ReleaseBuffer(0) };
                return Ok(());
            }
            let jumped = capture
                .next_position
                .is_some_and(|expected| device_position != expected);
            let flagged = flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0.cast_unsigned() != 0;
            capture.next_position = Some(device_position + u64::from(frames));
            let silent =
                flags & AUDCLNT_BUFFERFLAGS_SILENT.0.cast_unsigned() != 0 || data.is_null();
            let block = capture.endpoint.format.block_align() as usize;
            let overflow = {
                let _rt = RtScope::enter();
                let bytes = if silent {
                    None
                } else {
                    // SAFETY: WASAPI hands out `frames × block_align` readable bytes until
                    // `ReleaseBuffer`.
                    Some(unsafe { core::slice::from_raw_parts(data, frames as usize * block) })
                };
                let endpoint = &capture.endpoint;
                self.ring.push(
                    &endpoint.codec,
                    usize::from(endpoint.format.channels),
                    &endpoint.map,
                    bytes,
                    frames as usize,
                )
            };
            // SAFETY: releases the packet acquired above.
            unsafe { capture.client.ReleaseBuffer(frames) }?;
            if (jumped || flagged || overflow) && self.input_started && self.counting {
                self.discontinuity = true;
                let counter = if overflow {
                    &control.input_overflows
                } else {
                    &control.input_device_gaps
                };
                counter.fetch_add(1, Ordering::Relaxed);
                control.input_xruns.fetch_add(1, Ordering::Relaxed);
                link.hub.rt_xrun(true, false);
            }
            self.input_started = true;
        }
    }

    /// Exclusive mode: some drivers pause their clock while they starve instead of reporting
    /// a position jump (seen on a USB interface whose hardware buffer was larger than the
    /// requested period: the device played 52 % of real time at 132 frames, 86 % at 441 and
    /// all of it at 1024, with no jump in `IAudioClock`). Compare the clock with the host clock
    /// once per window and count a shortfall of more than two periods (plus 0.1 % for clock
    /// drift) as one output xrun.
    fn check_throughput(
        &mut self,
        control: &Control,
        link: &StreamLink,
        host_ns: u64,
        played: u64,
    ) {
        let Some((anchor_ns, anchor_played)) = self.clock_anchor else {
            self.clock_anchor = Some((host_ns, played));
            return;
        };
        let elapsed_ns = host_ns.saturating_sub(anchor_ns);
        if elapsed_ns < THROUGHPUT_WINDOW_NS {
            return;
        }
        let advanced = played.saturating_sub(anchor_played);
        if clock_fell_behind(elapsed_ns, advanced, self.rate, self.period) {
            self.discontinuity = true;
            control.output_xruns.fetch_add(1, Ordering::Relaxed);
            control.clock_stalls.fetch_add(1, Ordering::Relaxed);
            link.hub.rt_xrun(false, true);
            link.hub.rt_clock_stall();
        }
        self.clock_anchor = Some((host_ns, played));
    }

    /// Runs the callback for one period: input from the ring, output into `self.output`.
    fn process(&mut self, control: &Control, link: &StreamLink, host_ns: u64) {
        let _rt = RtScope::enter();
        if self.capture.is_some() {
            let got = self.ring.pop(&mut self.input.view_mut());
            if got < self.period as usize && self.input_started && self.counting {
                self.discontinuity = true;
                control.input_shortfalls.fetch_add(1, Ordering::Relaxed);
                control.input_xruns.fetch_add(1, Ordering::Relaxed);
                link.hub.rt_xrun(true, false);
            }
        }
        let time = StreamTime {
            sample_position: self.position,
            host_time_ns: host_ns,
            discontinuity: core::mem::take(&mut self.discontinuity),
        };
        let begin = HostTime::now();
        if !self.panicked {
            let callback = &mut self.callback;
            let input = &self.input;
            let output = &mut self.output;
            let frames = self.period;
            let result = catch_unwind(AssertUnwindSafe(|| {
                let mut io = AudioIo {
                    frames,
                    input: input.view(),
                    output: output.view_mut(),
                    time,
                };
                callback.process(&mut io);
            }));
            if result.is_err() {
                self.panicked = true;
                link.invalidated.store(true, Ordering::Release);
                link.hub.rt_panicked();
            }
        }
        if self.panicked {
            self.output.view_mut().clear();
        }
        let elapsed = begin.elapsed();
        let elapsed_ns = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        control
            .max_callback_ns
            .fetch_max(elapsed_ns, Ordering::Relaxed);
        #[allow(clippy::cast_precision_loss)]
        let ratio = elapsed_ns as f32 / self.period_ns.max(1) as f32;
        self.load += self.load_alpha * (ratio - self.load);
        control.load.store(self.load, Ordering::Relaxed);
        control.periods.fetch_add(1, Ordering::Relaxed);
        self.position += u64::from(self.period);
    }
}

fn run(
    device: &mut Device,
    control: &Control,
    link: &StreamLink,
    acks: &SyncSender<Result<(), AudioIoError>>,
) -> Exit {
    let Some(pacing) = device.pacing_event().map(Event::handle) else {
        return Exit::Failed;
    };
    let handles = [control.wake.handle(), pacing];
    // Previous device event of this run (a stop/start does not count as a gap).
    let mut last_event: Option<u64> = None;
    loop {
        // The device thread waits here between periods, outside the callback's RtScope.
        hyperion_rt::no_alloc::note_blocking_call();
        // SAFETY: both handles stay valid while `device` and `control` live.
        let wait = unsafe { WaitForMultipleObjects(&handles, false, EVENT_TIMEOUT_MS) };
        if wait == WAIT_OBJECT_0 {
            match control.take_command() {
                CMD_STOP => return Exit::Stop,
                CMD_CLOSE => return Exit::Close,
                CMD_START => {
                    let _ = acks.try_send(Ok(()));
                }
                _ => {}
            }
        } else if wait.0 == WAIT_OBJECT_0.0 + 1 {
            let host_ns = HostTime::now().as_nanos();
            if let Some(last) = last_event {
                control
                    .max_event_gap_ns
                    .fetch_max(host_ns.saturating_sub(last), Ordering::Relaxed);
            }
            last_event = Some(host_ns);
            if device.cycle(control, link, host_ns).is_err() {
                return Exit::Failed;
            }
            if link.invalidated.load(Ordering::Acquire) && !device.panicked {
                return Exit::Failed;
            }
        } else if wait == WAIT_TIMEOUT {
            control.timeouts.fetch_add(1, Ordering::Relaxed);
        } else {
            return Exit::Failed;
        }
    }
}

/// After a failed cycle: tell a removed device from a reconfigured one. Not real-time safe.
fn report_failure(link: &StreamLink, setup: &Setup) {
    if link.reported.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: COM is initialised on the device thread.
    let enumerator: Option<IMMDeviceEnumerator> =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok();
    let still_there = |entry: &Option<(String, Vec<u16>)>, flow| {
        entry.as_ref().is_none_or(|(id, _)| {
            enumerator
                .as_ref()
                .is_some_and(|e| find_device(e, id, flow).is_ok())
        })
    };
    if still_there(&setup.input, eCapture) && still_there(&setup.output, eRender) {
        link.report_reset();
    } else {
        link.mark_lost();
    }
}

fn device_thread(
    setup: Setup,
    callback: Box<dyn AudioCallback>,
    control: &Control,
    link: &Arc<StreamLink>,
    init: &SyncSender<Result<(StreamInfo, WasapiStreamDetails), AudioIoError>>,
    acks: &SyncSender<Result<(), AudioIoError>>,
) {
    let com = match ComThread::enter() {
        Ok(com) => com,
        Err(err) => {
            let _ = init.send(Err(err));
            return;
        }
    };
    let mut device = match open_device(&setup, callback, link) {
        Ok((device, info, details)) => {
            let _ = init.send(Ok((info, details)));
            device
        }
        Err(err) => {
            let _ = init.send(Err(err));
            return;
        }
    };
    let scope = DeviceThread::enter(device.period_ns, true);
    control.promoted.store(scope.promoted, Ordering::Release);
    loop {
        // SAFETY: the handle lives as long as `control`.
        unsafe { WaitForSingleObject(control.wake.handle(), INFINITE) };
        match control.take_command() {
            CMD_START => {
                if link.invalidated.load(Ordering::Acquire) {
                    let _ = acks.try_send(Err(AudioIoError::StreamInvalidated));
                    continue;
                }
                if let Err(err) = device.start() {
                    device.stop();
                    let _ = acks.try_send(Err(err));
                    continue;
                }
                control.running.store(true, Ordering::Release);
                let _ = acks.try_send(Ok(()));
                let exit = run(&mut device, control, link, acks);
                device.stop();
                control.running.store(false, Ordering::Release);
                match exit {
                    Exit::Stop => {
                        let _ = acks.try_send(Ok(()));
                    }
                    Exit::Close => break,
                    Exit::Failed => {
                        link.invalidated.store(true, Ordering::Release);
                        report_failure(link, &setup);
                    }
                }
            }
            CMD_STOP => {
                let _ = acks.try_send(Ok(()));
            }
            CMD_CLOSE => break,
            _ => {}
        }
    }
    // Release the callback and every COM object on this thread, before leaving the MTA.
    drop(device);
    drop(scope);
    drop(com);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_throughput_check_tolerates_jitter_and_drift_but_not_a_slow_device() {
        let quarter = THROUGHPUT_WINDOW_NS;
        // Real time, one period early or late, and 500 ppm slow: fine.
        assert!(!clock_fell_behind(quarter, 11_025, 44_100, 132));
        assert!(!clock_fell_behind(quarter, 11_025 - 132, 44_100, 132));
        assert!(!clock_fell_behind(quarter, 11_025 + 132, 44_100, 132));
        assert!(!clock_fell_behind(quarter, 11_025 - 6, 44_100, 1024));
        // The measured stalls: 52 % and 86 % of real time.
        assert!(clock_fell_behind(quarter, 5_733, 44_100, 132));
        assert!(clock_fell_behind(quarter, 9_481, 44_100, 441));
        // Just past two periods plus 0.1 %.
        let edge = 11_025 - 2 * 441 - 11;
        assert!(clock_fell_behind(quarter, edge - 1, 44_100, 441));
        assert!(!clock_fell_behind(quarter, edge, 44_100, 441));
        // A stopped clock over a long window, and no overflow on extreme input.
        assert!(clock_fell_behind(1_000_000_000, 0, 192_000, 32));
        assert!(clock_fell_behind(u64::MAX, 0, u32::MAX, u32::MAX));
    }
    use crate::convert::{SampleFormat, SampleType};

    fn i16_packet(frames: std::ops::Range<i16>, channels: i16) -> Vec<u8> {
        frames
            .flat_map(|f| (0..channels).map(move |ch| f * 10 + ch))
            .flat_map(i16::to_le_bytes)
            .collect()
    }

    #[test]
    fn input_ring_wraps_overflows_and_zero_fills() {
        let codec = SampleCodec::new(SampleFormat::le(SampleType::I16), Scaling::Wasapi).unwrap();
        let s = 1.0 / 32768.0;
        let mut ring = InputRing::new(2, 8);
        let mut out = AudioBuffer::new(2, 4);
        // Device has 3 channels; planar 0 <- device 2, planar 1 <- device 0.
        let map = [2u16, 0];
        assert!(!ring.push(&codec, 3, &map, Some(&i16_packet(0..6, 3)), 6));
        assert_eq!(ring.pop(&mut out.view_mut()), 4);
        assert_eq!(
            out.view().channel(0),
            &[2.0 * s, 12.0 * s, 22.0 * s, 32.0 * s]
        );
        assert_eq!(out.view().channel(1), &[0.0, 10.0 * s, 20.0 * s, 30.0 * s]);
        // Wraps around the end: 2 left + 5 new = 7 <= 8.
        assert!(!ring.push(&codec, 3, &map, Some(&i16_packet(6..11, 3)), 5));
        assert_eq!(ring.pop(&mut out.view_mut()), 4);
        assert_eq!(
            out.view().channel(1),
            &[40.0 * s, 50.0 * s, 60.0 * s, 70.0 * s]
        );
        // Overflow drops the oldest frames: 3 left + 6 new > 8.
        assert!(ring.push(&codec, 3, &map, Some(&i16_packet(11..17, 3)), 6));
        assert_eq!(ring.len, 8);
        assert_eq!(ring.pop(&mut out.view_mut()), 4);
        assert_eq!(
            out.view().channel(1),
            &[90.0 * s, 100.0 * s, 110.0 * s, 120.0 * s]
        );
        // Silence packets and short reads.
        assert!(!ring.push(&codec, 3, &map, None, 1));
        assert_eq!(ring.pop(&mut out.view_mut()), 4);
        assert_eq!(ring.pop(&mut out.view_mut()), 1);
        assert_eq!(out.view().channel(1), &[0.0; 4]);
        assert_eq!(ring.pop(&mut out.view_mut()), 0);
        // A packet larger than the ring keeps its newest frames.
        assert!(ring.push(&codec, 3, &map, Some(&i16_packet(0..12, 3)), 12));
        assert_eq!(ring.pop(&mut out.view_mut()), 4);
        assert_eq!(
            out.view().channel(1),
            &[40.0 * s, 50.0 * s, 60.0 * s, 70.0 * s]
        );
    }

    #[test]
    fn low_latency_periods_round_up() {
        assert_eq!(round_up_period(0, 48, 48, 480), 48);
        assert_eq!(round_up_period(48, 48, 48, 480), 48);
        assert_eq!(round_up_period(64, 48, 48, 480), 96);
        assert_eq!(round_up_period(128, 48, 48, 480), 144);
        assert_eq!(round_up_period(4096, 48, 48, 480), 480);
        assert_eq!(round_up_period(256, 0, 480, 480), 480);
    }
}
