//! Device manager: opens the saved device the way legacy did, falls back, watches the stream and
//! reopens it.
//!
//! * **Configuration** — [`DeviceConfig`] is the plain device choice the manager opens and
//!   reports ([`DeviceManager::state_to_save`]); the application stores it. Saved type names
//!   stay valid; "DirectSound" (retired) migrates to "Windows Audio"
//!   ([`select::migrate_setup`]).
//! * **Startup** ([`DeviceManager::start`]) — preflight the saved names and drop a stale setup
//!   before anything opens; open 2 in / 2 out; on failure open output-only with the
//!   [`Notice::InputUnavailable`] notice; then every other device type in order (default devices,
//!   output-only) with [`Notice::DriverFallback`]; otherwise return the error.
//! * **Device types** ([`DeviceType`]) are backends under their legacy names; their order is the
//!   fallback order ([`platform_device_types`]).
//! * **Running** — call [`DeviceManager::tick`] every [`WATCH_INTERVAL`]. It handles stream
//!   events latched since the previous tick (driver reset and rate/size changes reopen at once,
//!   silently, as 1.x did; device loss is a driver error for the watchdog;
//!   a removed device switches to the saved or default device as legacy did), counts xruns and
//!   runs the [`Watchdog`] (stall/runaway/stop detection with backoff and recording guard).
//! * **Callback** — the engine callback is owned by the manager and survives reopens: each stream
//!   gets a forwarder that measures timing for the `[PERF]` line ([`CallbackTelemetry`]). A
//!   callback that panicked is never called again; the device stays closed.
//!
//! Notices and `[AUDIO]` log lines go to the [`ManagerEventHandler`]; the English notice text is
//! the localisation fallback ([`Notice::key`]).

mod callback;
pub mod config;
mod notice;
pub mod select;
pub mod telemetry;
pub mod watchdog;

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use hyperion_rt::{Clock, HostTime, SystemClock};

pub use callback::OutputMute;
pub use config::{ChannelMask, DeviceConfig, MidiDeviceEntry};
pub use notice::Notice;
pub use select::{DEFAULT_CHANNELS, DIRECT_SOUND, TypeListing, WINDOWS_AUDIO};
pub use telemetry::{CallbackTelemetry, PerfReport};
pub use watchdog::{WATCH_INTERVAL, Watchdog};

use self::callback::{CallbackSlot, Forwarder, TestToneRequest};
use self::select::{choose_buffer_size, choose_channels, choose_sample_rate, larger_buffer_size};
use self::watchdog::{DeviceState, Observation, WatchdogHost};
use crate::hwio::HardwareIo;
use crate::{
    AudioBackend, AudioCallback, AudioIoError, AudioStream, BufferSizes, DeviceId, DeviceInfo,
    ShareMode, StreamConfig, StreamEvent, StreamEventHandler, StreamInfo,
};

/// How long a stopped stream may keep the reason to itself before the watchdog reopens it.
const STOP_REASON_MS: f64 = 100.0;

/// Adaptive exclusive-mode fallback: this many [`StreamEvent::ClockStalled`]
/// within [`STALL_WINDOW_MS`] reopen the device with a larger buffer.
pub const STALL_TRIGGER: usize = 3;
/// Window of [`STALL_TRIGGER`], in milliseconds of the manager clock.
pub const STALL_WINDOW_MS: f64 = 2_000.0;
/// At most this many doublings; then the device moves to a shared type of the same backend.
pub const MAX_BUFFER_STEPS: u8 = 3;
/// The adaptive fallback never goes above this buffer size (frames).
pub const MAX_ADAPTIVE_BUFFER: u32 = 2_048;

/// Legacy Core Audio type name.
pub const CORE_AUDIO: &str = "CoreAudio";
/// Legacy ALSA type name.
pub const ALSA: &str = "ALSA";
/// JACK type name.
pub const JACK: &str = "JACK";
/// PipeWire type name.
pub const PIPEWIRE: &str = "PipeWire";

/// A device type: a backend under the name saved in `audio_settings.xml`.
#[derive(Clone)]
pub struct DeviceType {
    name: String,
    backend: Arc<dyn AudioBackend>,
    share_mode: ShareMode,
    single_device: bool,
}

impl DeviceType {
    /// A type with separate input and output devices, opened in shared mode.
    pub fn new(name: impl Into<String>, backend: Arc<dyn AudioBackend>) -> Self {
        Self {
            name: name.into(),
            backend,
            share_mode: ShareMode::Shared,
            single_device: false,
        }
    }

    /// Sets the share mode written into every [`StreamConfig`].
    #[must_use]
    pub fn with_share_mode(mut self, share_mode: ShareMode) -> Self {
        self.share_mode = share_mode;
        self
    }

    /// Marks the type as one device for both directions: see
    /// [`TypeListing::single_device`].
    #[must_use]
    pub fn single_device(mut self) -> Self {
        self.single_device = true;
        self
    }

    /// Type name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The backend.
    pub fn backend(&self) -> &Arc<dyn AudioBackend> {
        &self.backend
    }

    /// `true` when one device serves both directions.
    pub fn is_single_device(&self) -> bool {
        self.single_device
    }

    /// The type's devices (an unavailable backend lists none).
    pub fn devices(&self) -> Vec<DeviceInfo> {
        self.backend.devices().unwrap_or_default()
    }

    fn listing<'a>(&'a self, devices: &'a [DeviceInfo]) -> TypeListing<'a> {
        TypeListing {
            name: &self.name,
            devices,
            single_device: self.single_device,
        }
    }
}

impl fmt::Debug for DeviceType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceType")
            .field("name", &self.name)
            .field("kind", &self.backend.kind())
            .field("share_mode", &self.share_mode)
            .field("single_device", &self.single_device)
            .finish()
    }
}

/// The platform's device types in legacy order, which is also the startup fallback order.
/// Windows: "Windows Audio", "Windows Audio (Exclusive Mode)", "Windows Audio (Low Latency
/// Mode)". macOS: "CoreAudio". Linux: "ALSA", "JACK", "PipeWire".
/// Backends that cannot start are left out; the JACK and PipeWire backends are
/// skeletons.
// Each platform pushes its own types below; on macOS that is a single push.
#[allow(clippy::vec_init_then_push)]
pub fn platform_device_types() -> Vec<DeviceType> {
    #[allow(unused_mut)]
    let mut types: Vec<DeviceType> = Vec::new();
    #[cfg(windows)]
    {
        for mode in crate::WasapiMode::ALL {
            if let Ok(backend) = crate::WasapiBackend::new(mode) {
                types.push(
                    DeviceType::new(mode.type_name(), Arc::new(backend))
                        .with_share_mode(mode.share_mode()),
                );
            }
        }
    }
    #[cfg(target_os = "macos")]
    types.push(DeviceType::new(
        CORE_AUDIO,
        Arc::new(crate::coreaudio::CoreAudioBackend::new()),
    ));
    #[cfg(target_os = "linux")]
    {
        types.push(DeviceType::new(
            ALSA,
            Arc::new(crate::alsa::AlsaBackend::new()),
        ));
        types
            .push(DeviceType::new(JACK, Arc::new(crate::jack::JackBackend::new())).single_device());
        types.push(DeviceType::new(
            PIPEWIRE,
            Arc::new(crate::pipewire::PipeWireBackend::new()),
        ));
    }
    types
}

/// What the manager reports to its owner (on the thread that calls the manager).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ManagerEvent {
    /// A user-facing notice.
    Notice(Notice),
    /// A log line (`[AUDIO] ...`).
    Log(String),
    /// A stream opened and is about to start; the callback is not running yet.
    DeviceStarting(StreamInfo),
    /// The device stopped and closed.
    DeviceStopped,
    /// The running device's latencies changed.
    LatencyChanged(StreamInfo),
    /// The engine callback panicked. The device was closed and the manager stays idle.
    CallbackPanicked,
}

/// Receives [`ManagerEvent`]s.
pub type ManagerEventHandler = Box<dyn FnMut(ManagerEvent) + Send>;

/// Stream events latched for the next [`DeviceManager::tick`] (one latch per stream, so late
/// events of a closed stream never touch its successor).
#[derive(Debug, Default)]
struct Latch {
    error: AtomicBool,
    reset: AtomicBool,
    rate: AtomicU32,
    buffer: AtomicU32,
    latency: AtomicBool,
    devices: AtomicBool,
    panicked: AtomicBool,
    xruns: AtomicU64,
    clock_stalls: AtomicU64,
}

impl Latch {
    fn post(&self, event: &StreamEvent) {
        match *event {
            StreamEvent::Xrun { .. } => {
                self.xruns.fetch_add(1, Ordering::AcqRel);
            }
            StreamEvent::ResetRequested => self.reset.store(true, Ordering::Release),
            StreamEvent::LatencyChanged => self.latency.store(true, Ordering::Release),
            StreamEvent::BufferSizeChanged { frames } => {
                self.buffer.store(frames, Ordering::Release)
            }
            StreamEvent::SampleRateChanged { sample_rate } => {
                self.rate.store(sample_rate, Ordering::Release);
            }
            StreamEvent::DeviceLost => self.error.store(true, Ordering::Release),
            StreamEvent::DevicesChanged | StreamEvent::DefaultDeviceChanged { .. } => {
                self.devices.store(true, Ordering::Release);
            }
            StreamEvent::CallbackPanicked => self.panicked.store(true, Ordering::Release),
            StreamEvent::ClockStalled => {
                self.clock_stalls.fetch_add(1, Ordering::AcqRel);
            }
        }
    }
}

struct Current {
    stream: Box<dyn AudioStream>,
    type_index: usize,
    device_id: DeviceId,
    device_name: String,
    latch: Arc<Latch>,
    xruns_seen: u64,
    /// Manager-clock times (ms) of recent clock stalls, within [`STALL_WINDOW_MS`].
    stall_times: Vec<f64>,
    /// Manager-clock time (ms) at which the stream was first seen stopped.
    stopped_since_ms: Option<f64>,
}

/// The adaptive buffer fallback in effect. The user's setup is not changed: the
/// saved state keeps the requested type and size, and a user action (start, new setup, reset,
/// close) tries them again.
#[derive(Debug, Clone, Copy)]
struct BufferBoost {
    /// Buffer size before the first increase.
    requested: u32,
    /// Device type before the fallback.
    original_type: usize,
    /// Increases so far.
    steps: u8,
}

/// Opens, persists, watches and reopens the audio device. Not real-time; owned by one thread.
pub struct DeviceManager {
    types: Vec<DeviceType>,
    slot: Arc<CallbackSlot>,
    telemetry: Arc<CallbackTelemetry>,
    test_tone: Arc<TestToneRequest>,
    hardware_io: Option<Arc<HardwareIo>>,
    mute: OutputMute,
    clock: Arc<dyn Clock>,
    origin: HostTime,
    current: Option<Current>,
    /// Setup in use. Device names are empty when nothing is open (legacy forgot the names of a
    /// device that failed to open).
    setup: DeviceConfig,
    current_type: Option<usize>,
    /// The device should run but does not (a driver-initiated reopen failed).
    failed: bool,
    /// The user's explicit choice / the loaded settings: what `audio_settings.xml` gets. A
    /// fallback device opened after a failure or an unplug never replaces it.
    explicit: Option<DeviceConfig>,
    watchdog: Watchdog,
    start_serial: u64,
    recording: bool,
    halted: bool,
    devices_changed: Arc<AtomicBool>,
    handler: Option<ManagerEventHandler>,
    boost: Option<BufferBoost>,
    clock_stalls_seen: u64,
    /// The running device's buffer size differs from the one asked for.
    buffer_fallback: Option<BufferFallback>,
    /// The broken driver another device stands in for.
    skipped: Option<String>,
}

/// The running device opened at another buffer size than the one the setup asked for
/// ([`DeviceManager::buffer_fallback`], announced once as [`Notice::BufferNotOffered`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferFallback {
    /// Requested buffer size in frames.
    pub requested: u32,
    /// Buffer size in use, in frames.
    pub opened: u32,
    /// What the device reported it offers.
    pub offered: BufferSizes,
}

impl BufferFallback {
    /// The offered sizes as text: "512", "64, 128, 256", "64-2048"; empty when the device
    /// reported none.
    pub fn offered_text(&self) -> String {
        match &self.offered {
            BufferSizes::List(list) => list
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", "),
            BufferSizes::Range { min, max, .. } => format!("{min}-{max}"),
        }
    }
}

impl fmt::Debug for DeviceManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceManager")
            .field("types", &self.types)
            .field("setup", &self.setup)
            .field("open", &self.current.is_some())
            .field("explicit", &self.explicit)
            .field("watchdog", &self.watchdog)
            .finish_non_exhaustive()
    }
}

impl DeviceManager {
    /// A manager over `types` (in fallback order) driving `callback`.
    pub fn new(types: Vec<DeviceType>, callback: Box<dyn AudioCallback>) -> Self {
        Self::with_clock(types, callback, Arc::new(SystemClock))
    }

    /// Same, timed by `clock` (tests use a fake clock).
    pub fn with_clock(
        types: Vec<DeviceType>,
        callback: Box<dyn AudioCallback>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let devices_changed = Arc::new(AtomicBool::new(false));
        for ty in &types {
            let flag = Arc::clone(&devices_changed);
            // Backends without hot-plug notifications are covered by the watchdog.
            let _ = ty.backend.watch_devices(Box::new(move |_| {
                flag.store(true, Ordering::Release);
            }));
        }
        let origin = clock.now();
        Self {
            types,
            slot: CallbackSlot::new(callback),
            telemetry: Arc::new(CallbackTelemetry::new()),
            test_tone: Arc::new(TestToneRequest::default()),
            hardware_io: None,
            mute: OutputMute::default(),
            clock,
            origin,
            current: None,
            setup: DeviceConfig::default(),
            current_type: None,
            failed: false,
            explicit: None,
            watchdog: Watchdog::new(),
            start_serial: 0,
            recording: false,
            halted: false,
            devices_changed,
            handler: None,
            boost: None,
            clock_stalls_seen: 0,
            buffer_fallback: None,
            skipped: None,
        }
    }

    /// Sets the receiver of notices, log lines and device start/stop events.
    pub fn set_event_handler(&mut self, handler: ManagerEventHandler) {
        self.handler = Some(handler);
    }

    /// The switch that silences every stream opened from now on (set it before the device opens).
    pub fn set_output_mute(&mut self, mute: OutputMute) {
        self.mute = mute;
    }

    /// Clock stalls of the open exclusive-mode device within the last [`STALL_WINDOW_MS`]
    /// (0 for other share modes).
    pub fn recent_clock_stalls(&self) -> usize {
        let now = self.now_ms();
        self.current.as_ref().map_or(0, |c| {
            c.stall_times
                .iter()
                .filter(|&&t| now - t <= STALL_WINDOW_MS)
                .count()
        })
    }

    /// [`StreamEvent::ClockStalled`] events handled since the manager was created.
    pub fn clock_stalls_seen(&self) -> u64 {
        self.clock_stalls_seen
    }

    /// Device types in fallback order.
    pub fn device_types(&self) -> &[DeviceType] {
        &self.types
    }

    /// Name of the type in use (also while its device is closed).
    pub fn current_type_name(&self) -> Option<&str> {
        self.current_type.map(|i| self.types[i].name())
    }

    /// The setup in use (device names empty when nothing is open).
    pub fn current_setup(&self) -> &DeviceConfig {
        &self.setup
    }

    /// The running stream's configuration.
    pub fn stream_info(&self) -> Option<&StreamInfo> {
        self.current.as_ref().map(|c| c.stream.info())
    }

    /// The running device opened at another buffer size than the one asked for (`None` when
    /// it runs at the requested size, or nothing runs). Kept across reconnects at the same
    /// size; the notice is sent once, when it happens.
    pub fn buffer_fallback(&self) -> Option<&BufferFallback> {
        self.current.as_ref().and(self.buffer_fallback.as_ref())
    }

    /// The driver another device stands in for, because it crashed or never came back while it
    /// was opening ([`Notice::DriverSkipped`]). `None` once the user chose a device.
    pub fn skipped_driver(&self) -> Option<&str> {
        self.skipped.as_deref()
    }

    /// `true` while a device runs.
    pub fn is_running(&self) -> bool {
        self.current.as_ref().is_some_and(|c| c.stream.is_running())
    }

    /// Callback timing counters (shared with the real-time forwarder).
    pub fn telemetry(&self) -> &Arc<CallbackTelemetry> {
        &self.telemetry
    }

    /// The `[PERF]` counters; resets the maxima.
    pub fn take_perf_report(&self) -> PerfReport {
        self.telemetry.take_report()
    }

    /// The watchdog (state for diagnostics).
    pub fn watchdog(&self) -> &Watchdog {
        &self.watchdog
    }

    /// Tells the watchdog whether a recording is running (reconnects wait until it ends).
    pub fn set_recording(&mut self, recording: bool) {
        self.recording = recording;
    }

    /// The explicit choice (or the loaded settings), `None` on a fresh install.
    pub fn explicit_setup(&self) -> Option<&DeviceConfig> {
        self.explicit.as_ref()
    }

    /// What the application should store: the explicit choice, `None` while nothing was ever
    /// chosen (a fresh install keeps following the system default). Hand it back to
    /// [`DeviceManager::start`] on the next run.
    pub fn state_to_save(&self) -> Option<DeviceConfig> {
        self.explicit.clone()
    }

    /// The legacy startup sequence. Returns the notice explaining a degraded start, or the error
    /// when no output could be opened at all.
    pub fn start(&mut self, saved: Option<DeviceConfig>) -> Result<Option<Notice>, AudioIoError> {
        self.halted = false;
        self.skipped = None;
        self.clear_boost();
        let mut saved = saved;
        if let Some(setup) = &mut saved {
            let (migrated, present) = {
                let lists = self.device_lists();
                let listings = self.listings(&lists);
                let migrated = select::migrate_setup(setup, &listings);
                (migrated, select::preflight(setup, &listings))
            };
            if migrated {
                self.log(format!(
                    "[AUDIO] Saved device type {DIRECT_SOUND} migrated to {WINDOWS_AUDIO}."
                ));
            }
            if !present {
                self.log(
                    "[AUDIO] Saved startup device unavailable; using the current default device."
                        .into(),
                );
                saved = None;
            }
        }
        self.explicit.clone_from(&saved);
        let result = match self.initialise(saved.as_ref(), true) {
            Ok(()) => Ok(None),
            Err(err @ AudioIoError::DriverCrashed { .. }) => {
                self.open_without_driver(&err, saved.as_ref()).map(Some)
            }
            Err(err) => self.recover_output_only(&err),
        };
        match &result {
            Ok(_) => {
                let line = self.started_line();
                self.log(line);
            }
            Err(err) => self.log(format!(
                "[AUDIO] No audio output device could be opened: {err}"
            )),
        }
        result
    }

    /// Opens `setup` as the user's explicit choice (Audio Settings). Both device names empty =
    /// "none": the device closes and the watchdog stops reconnecting.
    pub fn set_setup(&mut self, setup: &DeviceConfig) -> Result<(), AudioIoError> {
        let index = self
            .type_index(&setup.device_type)
            .ok_or_else(|| AudioIoError::DeviceNotFound(setup.device_type.clone()))?;
        self.halted = false;
        self.clear_boost();
        // A new explicit choice replaces an earlier fallback; the open reports a new one.
        self.buffer_fallback = None;
        if setup.output_device.is_empty() && setup.input_device.is_empty() {
            self.close_device();
            self.current_type = Some(index);
            self.setup = setup.clone();
            self.setup.device_type = self.types[index].name.clone();
        } else {
            // The one place that opens a driver whose last open never ended: the user asked.
            self.open_device(index, setup, true)?;
        }
        self.skipped = None;
        self.update_explicit(Some(setup));
        Ok(())
    }

    /// Records the MIDI part of the settings (enabled inputs, default output). Like legacy, this
    /// also pins the current audio device as the explicit choice, except while it stands in for
    /// a broken driver.
    pub fn set_midi_state(
        &mut self,
        midi_inputs: Vec<MidiDeviceEntry>,
        default_midi_output: Option<MidiDeviceEntry>,
    ) {
        if self.skipped.is_none() || self.explicit.is_none() {
            self.update_explicit(None);
        }
        if let Some(explicit) = &mut self.explicit {
            explicit.midi_inputs = midi_inputs;
            explicit.default_midi_output = default_midi_output;
        }
    }

    /// Closes and reopens the device in use (Audio Settings "Reset Device"). `true` when it runs
    /// again.
    pub fn restart(&mut self) -> bool {
        self.clear_boost();
        let setup = self.setup.clone();
        self.restart_setup(&setup)
    }

    /// Closes the device on purpose (shutdown, Settings). The watchdog leaves a closed device
    /// alone.
    pub fn close(&mut self) {
        self.clear_boost();
        self.close_device();
        self.setup.output_device.clear();
        self.setup.input_device.clear();
    }

    /// Plays the Audio Settings test sound on the running device: 0.75 s of 1 kHz at -12 dBFS
    /// with 15 ms fades, added (mono) to every active output after the engine callback; another
    /// call restarts it. `false` when no device is running.
    pub fn play_test_sound(&self) -> bool {
        self.play_test_sound_at(callback::TEST_TONE_AMPLITUDE)
    }

    /// [`DeviceManager::play_test_sound`] at peak `amplitude` (clamped to 0..=0.5). Device
    /// trials and tests on real hardware use at most -30 dBFS (about 0.0316).
    pub fn play_test_sound_at(&self, amplitude: f32) -> bool {
        let Some(current) = &self.current else {
            return false;
        };
        if !current.stream.is_running() {
            return false;
        }
        let amplitude = if amplitude.is_finite() {
            amplitude.clamp(0.0, callback::TEST_TONE_MAX_AMPLITUDE)
        } else {
            0.0
        };
        self.test_tone
            .trigger(current.stream.info().sample_rate, amplitude);
        true
    }

    /// Installs the Hardware Insert bridge (`None` removes it). The streams opened from now on
    /// capture their inputs into it before the engine callback and add its sends after; the
    /// manager configures it with each stream's channels and period. A device already running
    /// picks it up on its next reopen ([`DeviceManager::restart`]).
    pub fn set_hardware_io(&mut self, bridge: Option<Arc<HardwareIo>>) {
        if bridge.is_none()
            && let Some(old) = &self.hardware_io
        {
            old.device_stopped();
        }
        self.hardware_io = bridge;
    }

    /// The installed Hardware Insert bridge.
    pub fn hardware_io(&self) -> Option<&Arc<HardwareIo>> {
        self.hardware_io.as_ref()
    }

    /// Opens the driver control panel of the device in use.
    pub fn show_control_panel(&self) -> Result<(), AudioIoError> {
        let current = self.current.as_ref().ok_or(AudioIoError::Unsupported)?;
        self.types[current.type_index]
            .backend
            .show_control_panel(&current.device_id)
    }

    /// Periodic work, every [`WATCH_INTERVAL`] on the owner's thread: latched stream events,
    /// xrun counting, device-list changes and the watchdog.
    pub fn tick(&mut self) {
        if self.halted {
            return;
        }
        let now_ms = self.now_ms();
        let driver_error = self.handle_stream_events();
        if self.halted {
            return;
        }
        self.handle_device_list_change();
        if !driver_error && self.stop_reason_pending(now_ms) {
            return;
        }

        let device = match &self.current {
            None if self.failed => DeviceState::Stopped,
            None => DeviceState::Closed,
            Some(c) if !c.stream.is_running() => DeviceState::Stopped,
            Some(c) => DeviceState::Running {
                samples: self.telemetry.samples(),
                work_micros: self.telemetry.work_micros(),
                callback_active: self.telemetry.callback_active(),
                sample_rate: f64::from(c.stream.info().sample_rate),
            },
        };
        let setup = self.setup.clone();
        let explicit = self.explicit.clone();
        let obs = Observation {
            now_ms,
            setup: &setup,
            start_serial: self.start_serial,
            device,
            driver_error,
            explicit_choice: explicit
                .as_ref()
                .map(|s| (s.output_device.as_str(), s.input_device.as_str())),
            recording: self.recording,
        };
        let mut watchdog = core::mem::take(&mut self.watchdog);
        let mut host = Host {
            manager: self,
            replaced: false,
        };
        watchdog.check(&obs, &mut host);
        self.telemetry.set_realtime_ratio(watchdog.realtime_ratio());
        self.watchdog = watchdog;
    }

    // ---- internals -------------------------------------------------------------------------

    /// A stream stops before its event (new rate, new buffer size, reset) reaches the latch,
    /// because events arrive on another thread. Reopening in that gap would use the old format
    /// and lose the event with the old stream, so the watchdog waits [`STOP_REASON_MS`] first.
    fn stop_reason_pending(&mut self, now_ms: f64) -> bool {
        let Some(current) = &mut self.current else {
            return false;
        };
        if current.stream.is_running() {
            current.stopped_since_ms = None;
            return false;
        }
        let since = *current.stopped_since_ms.get_or_insert(now_ms);
        now_ms - since < STOP_REASON_MS
    }

    fn now_ms(&self) -> f64 {
        self.clock.now().nanos_since(self.origin) as f64 / 1_000_000.0
    }

    fn emit(&mut self, event: ManagerEvent) {
        if let Some(handler) = &mut self.handler {
            handler(event);
        }
    }

    fn log(&mut self, line: String) {
        self.emit(ManagerEvent::Log(line));
    }

    fn notice(&mut self, notice: Notice) {
        self.emit(ManagerEvent::Notice(notice));
    }

    fn type_index(&self, name: &str) -> Option<usize> {
        self.types.iter().position(|t| t.name == name)
    }

    fn device_lists(&self) -> Vec<Vec<DeviceInfo>> {
        self.types.iter().map(DeviceType::devices).collect()
    }

    fn listings<'a>(&'a self, lists: &'a [Vec<DeviceInfo>]) -> Vec<TypeListing<'a>> {
        self.types
            .iter()
            .zip(lists)
            .map(|(ty, devices)| ty.listing(devices))
            .collect()
    }

    fn started_line(&self) -> String {
        match (&self.current, self.current_type) {
            (Some(current), Some(index)) => {
                let info = current.stream.info();
                format!(
                    "[AUDIO] Started {} / {} at {} Hz, {} samples, {} in / {} out",
                    self.types[index].name,
                    current.device_name,
                    info.sample_rate,
                    info.buffer_frames,
                    info.input_channels.len(),
                    info.output_channels.len()
                )
            }
            _ => "[AUDIO] No audio device is open".to_owned(),
        }
    }

    /// Default devices of a type: rate and size from the device, default channels.
    fn default_request(&self, index: usize, with_input: bool) -> DeviceConfig {
        let ty = &self.types[index];
        let devices = ty.devices();
        let (output, input) = ty.listing(&devices).default_pair();
        DeviceConfig {
            device_type: ty.name.clone(),
            output_device: output.map(|d| d.name.clone()).unwrap_or_default(),
            input_device: if with_input {
                input.map(|d| d.name.clone()).unwrap_or_default()
            } else {
                String::new()
            },
            // Nothing chosen yet: ask for 48 kHz; a device that does not offer it keeps the
            // rate it runs at ([`choose_sample_rate`]).
            sample_rate: f64::from(select::PREFERRED_SAMPLE_RATE),
            ..DeviceConfig::default()
        }
    }

    /// Opens the saved setup, falling back to the default devices of its type (keeping the
    /// chosen rate); without a saved setup the default devices of the current type (or the
    /// first type that has devices). Policy pinned by `tests/device_manager.rs`
    /// (`saved_setup_is_restored`, `unplugged_choice_stays_saved_and_replug_does_not_switch`).
    fn initialise(
        &mut self,
        saved: Option<&DeviceConfig>,
        with_input: bool,
    ) -> Result<(), AudioIoError> {
        if let Some(saved) = saved {
            let index = if saved.device_type.is_empty() {
                Some(0)
            } else {
                self.type_index(&saved.device_type)
            }
            .filter(|&i| i < self.types.len())
            .ok_or_else(|| AudioIoError::DeviceNotFound(saved.device_type.clone()))?;
            let mut request = saved.clone();
            if !with_input {
                request.input_device.clear();
            }
            let first = match self.open_setup(index, &request) {
                Ok(()) => return Ok(()),
                // Not another driver of the same kind: see `open_without_driver`.
                Err(err @ AudioIoError::DriverCrashed { .. }) => return Err(err),
                Err(err) => err,
            };
            let mut fallback = self.default_request(index, with_input);
            if request.sample_rate > 0.0 {
                // The default devices keep the rate the user chose.
                fallback.sample_rate = request.sample_rate;
            }
            if fallback.output_device == request.output_device
                && fallback.input_device == request.input_device
            {
                return Err(first);
            }
            return self.open_setup(index, &fallback);
        }
        let index = self
            .current_type
            .or_else(|| self.types.iter().position(|t| !t.devices().is_empty()))
            .ok_or_else(|| AudioIoError::DeviceNotFound("no audio device found".into()))?;
        let request = self.default_request(index, with_input);
        self.open_setup(index, &request)
    }

    /// A duplex start failed: opens a default output without input and
    /// reports [`Notice::InputUnavailable`].
    fn recover_output_only(
        &mut self,
        duplex: &AudioIoError,
    ) -> Result<Option<Notice>, AudioIoError> {
        let error_text = duplex.to_string().trim().to_owned();
        self.log(format!("[AUDIO] Duplex device start failed: {error_text}"));
        let original_type = self.current_type;
        let mut last = match self.initialise(None, false) {
            Ok(()) => {
                let device = self.current_device_name();
                self.log(format!("[AUDIO] Started output-only on {device}"));
                return Ok(Some(Notice::InputUnavailable { error: error_text }));
            }
            Err(err) => err,
        };
        for index in 0..self.types.len() {
            if Some(index) == original_type {
                continue;
            }
            let request = self.default_request(index, false);
            match self.open_setup(index, &request) {
                Ok(()) if self.is_running() => {
                    let driver = self.types[index].name.clone();
                    let device = self.current_device_name();
                    self.log(format!(
                        "[AUDIO] Started fallback driver {driver} / {device}"
                    ));
                    // Legacy switched the type as a chosen device: the fallback is saved.
                    self.update_explicit(None);
                    return Ok(Some(Notice::DriverFallback {
                        error: error_text,
                        driver,
                        device,
                    }));
                }
                Ok(()) => {}
                Err(err) => last = err,
            }
        }
        Err(match duplex {
            AudioIoError::DeviceNotFound(_) if self.current.is_none() => {
                if matches!(last, AudioIoError::DeviceNotFound(_)) {
                    AudioIoError::DeviceNotFound("No audio output device found.".into())
                } else {
                    last
                }
            }
            _ => duplex.clone(),
        })
    }

    /// The driver of `saved` crashed while opening (`crash`), in this run or the last one: plays
    /// through the default devices of the first type that loads no driver into this process, at
    /// the saved rate, and keeps the saved choice.
    fn open_without_driver(
        &mut self,
        crash: &AudioIoError,
        saved: Option<&DeviceConfig>,
    ) -> Result<Notice, AudioIoError> {
        self.log(format!("[AUDIO] {crash}; opening another device"));
        let AudioIoError::DriverCrashed { driver, .. } = crash else {
            return Err(crash.clone());
        };
        let with_input = saved.is_none_or(|saved| !saved.input_device.is_empty());
        for index in 0..self.types.len() {
            if self.types[index].single_device {
                continue;
            }
            for input in [true, false] {
                if input && !with_input {
                    continue;
                }
                let mut request = self.default_request(index, input);
                if let Some(saved) = saved
                    && saved.sample_rate > 0.0
                {
                    request.sample_rate = saved.sample_rate;
                }
                if self.open_setup(index, &request).is_ok() && self.is_running() {
                    self.skipped = Some(driver.clone());
                    return Ok(Notice::DriverSkipped {
                        driver: driver.clone(),
                        used: self.types[index].name.clone(),
                    });
                }
            }
        }
        Err(crash.clone())
    }

    fn current_device_name(&self) -> String {
        self.current
            .as_ref()
            .map(|c| c.device_name.clone())
            .unwrap_or_default()
    }

    /// Stops and closes the open stream (if any).
    fn close_device(&mut self) {
        self.failed = false;
        if let Some(current) = self.current.take() {
            drop(current);
            if let Some(hardware_io) = &self.hardware_io {
                hardware_io.device_stopped();
            }
            self.telemetry.set_format(0, 0);
            self.emit(ManagerEvent::DeviceStopped);
        }
    }

    /// Opens `request` as anything but the user's own choice: a driver whose last open never
    /// ended is refused ([`AudioBackend::unfinished_open`]).
    fn open_setup(&mut self, index: usize, request: &DeviceConfig) -> Result<(), AudioIoError> {
        self.open_device(index, request, false)
    }

    /// Closes the current device and opens `request` on type `index`. On failure the device names are forgotten (type, rate and size stay).
    fn open_device(
        &mut self,
        index: usize,
        request: &DeviceConfig,
        chosen_now: bool,
    ) -> Result<(), AudioIoError> {
        self.close_device();
        let ty = self.types[index].clone();
        self.current_type = Some(index);
        self.setup = DeviceConfig {
            device_type: ty.name.clone(),
            output_device: String::new(),
            input_device: String::new(),
            ..request.clone()
        };

        let devices = ty.backend.devices()?;
        let listing = ty.listing(&devices);
        let output = named_device(&listing, &request.output_device, false)?;
        let input = named_device(&listing, &request.input_device, true)?;
        if ty.single_device
            && let (Some(o), Some(i)) = (output, input)
            && o.id != i.id
        {
            return Err(AudioIoError::InvalidConfig(format!(
                "{} uses one device for input and output",
                ty.name
            )));
        }
        let main = output
            .or(input)
            .ok_or_else(|| AudioIoError::InvalidConfig("no audio device selected".into()))?;
        if !chosen_now && ty.backend.unfinished_open(&main.id) {
            return Err(AudioIoError::DriverCrashed {
                driver: main.name.clone(),
                reason: "it did not finish opening the last time".into(),
            });
        }
        // A single-device driver that was never loaded has no channel lists yet.
        let count = |d: &DeviceInfo, input: bool| {
            let unknown = ty.single_device && d.inputs.is_empty() && d.outputs.is_empty();
            (!unknown).then_some(if input {
                d.inputs.len()
            } else {
                d.outputs.len()
            })
        };
        let input_channels = input.map_or_else(Vec::new, |d| {
            choose_channels(
                request.input_channels.as_ref(),
                count(d, true),
                DEFAULT_CHANNELS,
            )
        });
        let output_channels = output.map_or_else(Vec::new, |d| {
            choose_channels(
                request.output_channels.as_ref(),
                count(d, false),
                DEFAULT_CHANNELS,
            )
        });
        let config = StreamConfig {
            input_device: input.map(|d| d.id.clone()),
            output_device: output.map(|d| d.id.clone()),
            sample_rate: choose_sample_rate(
                request.sample_rate,
                &main.sample_rates,
                main.default_sample_rate,
            ),
            buffer_frames: choose_buffer_size(request.buffer_size, &main.buffer_sizes),
            input_channels,
            output_channels,
            share_mode: ty.share_mode,
        };
        let offered = main.buffer_sizes.clone();
        let device_id = main.id.clone();
        let device_name = main.name.clone();
        let output_name = output.map(|d| d.name.clone()).unwrap_or_default();
        let input_name = input.map(|d| d.name.clone()).unwrap_or_default();

        let latch = Arc::new(Latch::default());
        let events: StreamEventHandler = {
            let latch = Arc::clone(&latch);
            Box::new(move |event| latch.post(&event))
        };
        let forwarder = Forwarder::new(
            Arc::clone(&self.slot),
            Arc::clone(&self.telemetry),
            Arc::clone(&self.clock),
            Arc::clone(&self.test_tone),
            self.hardware_io.clone(),
            self.mute.clone(),
        );
        let mut stream = ty
            .backend
            .open_stream(&config, Box::new(forwarder), events)?;
        let info = stream.info().clone();
        self.telemetry
            .set_format(info.sample_rate, info.buffer_frames);
        if let Some(hardware_io) = &self.hardware_io
            && !hardware_io.configure(
                &info.input_channels,
                &info.output_channels,
                info.buffer_frames,
            )
        {
            self.log(format!(
                "[AUDIO] Hardware inserts are off: the {}-sample period exceeds the bridge \
                 capacity",
                info.buffer_frames
            ));
        }
        self.emit(ManagerEvent::DeviceStarting(info.clone()));
        if let Err(err) = stream.start() {
            drop(stream);
            if let Some(hardware_io) = &self.hardware_io {
                hardware_io.device_stopped();
            }
            self.telemetry.set_format(0, 0);
            self.emit(ManagerEvent::DeviceStopped);
            return Err(err);
        }
        self.start_serial += 1;
        self.setup.output_device = output_name;
        self.setup.input_device = input_name;
        self.setup.sample_rate = f64::from(info.sample_rate);
        self.setup.buffer_size = info.buffer_frames;
        // Legacy switched sizes silently (a 1.x defect). A reopen at the size in use keeps the
        // earlier fallback without a second notice.
        let previous = self.buffer_fallback.take();
        if request.buffer_size != 0 && info.buffer_frames != request.buffer_size {
            let fallback = BufferFallback {
                requested: request.buffer_size,
                opened: info.buffer_frames,
                offered,
            };
            let notice = Notice::BufferNotOffered {
                requested: fallback.requested,
                opened: fallback.opened,
                offered: fallback.offered_text(),
            };
            self.log(format!("[AUDIO] {notice}"));
            self.notice(notice);
            self.buffer_fallback = Some(fallback);
        } else if request.buffer_size == info.buffer_frames {
            self.buffer_fallback = previous.filter(|f| f.opened == info.buffer_frames);
        }
        self.current = Some(Current {
            stream,
            type_index: index,
            device_id,
            device_name,
            latch,
            xruns_seen: 0,
            stall_times: Vec::new(),
            stopped_since_ms: None,
        });
        Ok(())
    }

    /// Ends the adaptive buffer fallback: the setup gets the requested type and size back.
    fn clear_boost(&mut self) {
        if let Some(boost) = self.boost.take() {
            self.setup.buffer_size = boost.requested;
            self.setup.device_type = self.types[boost.original_type].name.clone();
            if self.current.is_none() {
                self.current_type = Some(boost.original_type);
            }
        }
    }

    /// An exclusive-mode device whose clock stalled [`STALL_TRIGGER`] times within
    /// [`STALL_WINDOW_MS`] is reopened with the next larger buffer (doubling, at most
    /// [`MAX_BUFFER_STEPS`] times and [`MAX_ADAPTIVE_BUFFER`] frames); after that it moves to the
    /// first non-exclusive type of the same backend, like the driver-type fallback. Each step
    /// emits a notice and a `[PERF]` log line. Returns `true` when the device was reopened (or
    /// the reopen failed and the watchdog takes over).
    fn adapt_to_clock_stalls(&mut self, stalls: u64) -> bool {
        let now = self.now_ms();
        let Some(current) = &mut self.current else {
            return false;
        };
        let index = current.type_index;
        if self.types[index].share_mode != ShareMode::Exclusive {
            return false;
        }
        for _ in 0..stalls.min(STALL_TRIGGER as u64) {
            current.stall_times.push(now);
        }
        current.stall_times.retain(|&t| now - t <= STALL_WINDOW_MS);
        let count = current.stall_times.len();
        if count < STALL_TRIGGER {
            return false;
        }
        current.stall_times.clear();
        let from = current.stream.info().buffer_frames;
        let device_id = current.device_id.clone();
        let device = current.device_name.clone();
        let reason = format!("the device clock stalled {count} times in 2 s");
        let boost = self.boost.unwrap_or(BufferBoost {
            requested: self.setup.buffer_size,
            original_type: index,
            steps: 0,
        });
        let sizes = self.types[index]
            .devices()
            .into_iter()
            .find(|d| d.id == device_id)
            .map(|d| d.buffer_sizes);
        let next = sizes
            .filter(|_| boost.steps < MAX_BUFFER_STEPS)
            .and_then(|sizes| larger_buffer_size(from, &sizes, MAX_ADAPTIVE_BUFFER));

        if let Some(to) = next {
            self.boost = Some(BufferBoost {
                steps: boost.steps + 1,
                ..boost
            });
            self.log(format!(
                "[PERF] {device}: {reason} at {from} samples; reopening with {to} samples"
            ));
            let mut setup = self.setup.clone();
            setup.buffer_size = to;
            match self.open_setup(index, &setup) {
                Ok(()) => {
                    let to = self.setup.buffer_size;
                    self.notice(Notice::BufferIncreased { from, to, reason });
                }
                Err(_) => {
                    self.setup = setup;
                    self.failed = true;
                }
            }
            return true;
        }

        let kind = self.types[index].backend.kind();
        let Some(shared) = self
            .types
            .iter()
            .position(|t| t.share_mode != ShareMode::Exclusive && t.backend.kind() == kind)
        else {
            self.log(format!(
                "[PERF] {device}: {reason} at {from} samples; no larger buffer and no shared mode"
            ));
            return false;
        };
        self.boost = Some(boost);
        let driver = self.types[shared].name.clone();
        self.log(format!(
            "[PERF] {device}: {reason} at {from} samples; switching to {driver}"
        ));
        let mut setup = self.setup.clone();
        setup.device_type.clone_from(&driver);
        setup.buffer_size = 0;
        match self.open_setup(shared, &setup) {
            Ok(()) => {
                let device = self.current_device_name();
                self.notice(Notice::DriverFallback {
                    error: reason,
                    driver,
                    device,
                });
            }
            Err(_) => {
                self.setup = setup;
                self.failed = true;
            }
        }
        true
    }

    /// Reopens the device without changing the explicit choice; when that
    /// fails at the saved rate, try the device's own rate (another application may have moved the
    /// hardware to its rate).
    fn restart_setup(&mut self, setup: &DeviceConfig) -> bool {
        self.close_device();
        if setup.output_device.is_empty() && setup.input_device.is_empty() {
            return false;
        }
        let Some(index) = self.type_index(&setup.device_type) else {
            return false;
        };
        match self.open_setup(index, setup) {
            Ok(()) if self.is_running() => return true,
            Err(crash @ AudioIoError::DriverCrashed { .. }) => {
                return self.replace_driver(&crash, setup);
            }
            _ => {}
        }
        if setup.sample_rate > 0.0 {
            let mut any_rate = setup.clone();
            any_rate.sample_rate = 0.0;
            if self.open_setup(index, &any_rate).is_ok() {
                return self.is_running();
            }
        }
        false
    }

    /// A driver that ran crashed when it was opened again. `true` when another device plays now
    /// (reported with a notice).
    fn replace_driver(&mut self, crash: &AudioIoError, setup: &DeviceConfig) -> bool {
        match self.open_without_driver(crash, Some(setup)) {
            Ok(notice) => {
                self.notice(notice);
                true
            }
            Err(err) => {
                self.log(format!("[AUDIO] No audio device could be opened: {err}"));
                false
            }
        }
    }

    /// Updates the explicit choice from the device in use (rate and size only while open), keeping
    /// the MIDI part; `chosen` carries the channel masks the user asked for.
    fn update_explicit(&mut self, chosen: Option<&DeviceConfig>) {
        let mut state = self.setup.clone();
        if let Some(boost) = &self.boost {
            state.buffer_size = boost.requested;
            state.device_type = self.types[boost.original_type].name.clone();
        }
        if self.current.is_none() {
            state.sample_rate = 0.0;
            state.buffer_size = 0;
        }
        if let Some(chosen) = chosen {
            state.input_channels.clone_from(&chosen.input_channels);
            state.output_channels.clone_from(&chosen.output_channels);
            if self.current.is_none() {
                state.output_device.clone_from(&chosen.output_device);
                state.input_device.clone_from(&chosen.input_device);
            }
        }
        let (midi_inputs, default_midi_output) = self.explicit.as_ref().map_or_else(
            || {
                (
                    self.setup.midi_inputs.clone(),
                    self.setup.default_midi_output.clone(),
                )
            },
            |e| (e.midi_inputs.clone(), e.default_midi_output.clone()),
        );
        state.midi_inputs = midi_inputs;
        state.default_midi_output = default_midi_output;
        self.explicit = Some(state);
    }

    /// Latched stream events. Returns `true` when the watchdog should treat the device as having
    /// reported an error.
    fn handle_stream_events(&mut self) -> bool {
        let Some(current) = &mut self.current else {
            return false;
        };
        let latch = Arc::clone(&current.latch);
        let events = latch.xruns.swap(0, Ordering::AcqRel);
        let xruns = match current.stream.xrun_count() {
            Some(total) => {
                let delta = total.saturating_sub(current.xruns_seen);
                current.xruns_seen = total;
                delta
            }
            None => events,
        };
        self.telemetry.add_xruns(xruns);

        if latch.panicked.swap(false, Ordering::AcqRel) {
            self.close_device();
            self.halted = true;
            self.log("[AUDIO] The audio callback panicked; the device was closed".into());
            self.emit(ManagerEvent::CallbackPanicked);
            return false;
        }
        let stalls = latch.clock_stalls.swap(0, Ordering::AcqRel);
        self.clock_stalls_seen += stalls;
        if stalls > 0 && self.adapt_to_clock_stalls(stalls) {
            return false;
        }
        if latch.latency.swap(false, Ordering::AcqRel)
            && let Some(current) = &mut self.current
            && current.stream.refresh_info().is_ok()
        {
            let info = current.stream.info().clone();
            self.emit(ManagerEvent::LatencyChanged(info));
        }
        let error = latch.error.swap(false, Ordering::AcqRel);
        let reset = latch.reset.swap(false, Ordering::AcqRel);
        let rate = latch.rate.swap(0, Ordering::AcqRel);
        let buffer = latch.buffer.swap(0, Ordering::AcqRel);
        if error || !(reset || rate != 0 || buffer != 0) {
            return error;
        }
        // The driver asked for a reset or changed its format: reopen with its values, at once and
        // without a notice (as 1.x did).
        let Some(index) = self.current_type else {
            return false;
        };
        let mut setup = self.setup.clone();
        if rate != 0 {
            setup.sample_rate = f64::from(rate);
        }
        if buffer != 0 {
            setup.buffer_size = buffer;
        }
        self.log("[AUDIO] Driver requested a reset; reopening the device".into());
        let reopened = self.open_setup(index, &setup);
        if let Err(crash @ AudioIoError::DriverCrashed { .. }) = &reopened
            && self.replace_driver(crash, &setup)
        {
            return false;
        }
        if reopened.is_err() {
            // Behave like a device the driver stopped: the watchdog reconnects it.
            self.setup = setup;
            self.failed = true;
        }
        false
    }

    /// Device list changed: only when the open device disappeared, the saved setup opens
    /// (falling back to the defaults). A device that comes back does not take over a running
    /// one; the saved choice opens again at the next start. Pinned by
    /// `unplugged_choice_stays_saved_and_replug_does_not_switch`.
    fn handle_device_list_change(&mut self) {
        let mut changed = self.devices_changed.swap(false, Ordering::AcqRel);
        if let Some(current) = &self.current {
            changed |= current.latch.devices.swap(false, Ordering::AcqRel);
        }
        let Some(current) = &self.current else {
            return;
        };
        if !changed {
            return;
        }
        let ty = &self.types[current.type_index];
        let devices = ty.devices();
        let listing = ty.listing(&devices);
        let still_there = listing.find(&current.device_name, true).is_some()
            || listing.find(&current.device_name, false).is_some();
        if still_there {
            return;
        }
        let name = current.device_name.clone();
        self.log(format!(
            "[AUDIO] {name} was removed; opening the saved or default device"
        ));
        self.close_device();
        let explicit = self.explicit.clone();
        match (self.initialise(explicit.as_ref(), true), explicit) {
            (Ok(()), _) => {}
            (Err(crash @ AudioIoError::DriverCrashed { .. }), Some(saved)) => {
                self.replace_driver(&crash, &saved);
            }
            (Err(err), _) => self.log(format!("[AUDIO] No audio device could be opened: {err}")),
        }
    }
}

impl Drop for DeviceManager {
    /// Closes the device, then drops the engine callback here, on the owner's control thread,
    /// even when a stream handle still holds the per-stream forwarder.
    /// A callback that panicked is poisoned and goes with the last reference instead.
    fn drop(&mut self) {
        self.close_device();
        drop(self.slot.take());
    }
}

/// The device called `name` (`None` for an empty name, an error when it is not listed).
fn named_device<'a>(
    listing: &TypeListing<'a>,
    name: &str,
    input: bool,
) -> Result<Option<&'a DeviceInfo>, AudioIoError> {
    if name.is_empty() {
        return Ok(None);
    }
    listing
        .find(name, input)
        .map(Some)
        .ok_or_else(|| AudioIoError::DeviceNotFound(name.to_owned()))
}

/// The watchdog's view of the manager.
struct Host<'a> {
    manager: &'a mut DeviceManager,
    /// The restart opened another device than the one that stopped, and said so.
    replaced: bool,
}

impl WatchdogHost for Host<'_> {
    fn restart(&mut self, setup: &DeviceConfig) -> bool {
        self.manager.telemetry.add_reconnect();
        let before = self.manager.skipped.take();
        let running = self.manager.restart_setup(setup);
        self.replaced = running && self.manager.skipped.is_some();
        if self.manager.skipped.is_none() {
            // The same stand-in runs again.
            self.manager.skipped = before;
        }
        running
    }

    fn notice(&mut self, notice: Notice) {
        // "Reconnected" would be wrong for a device that was replaced.
        if !(self.replaced && notice == Notice::Reconnected) {
            self.manager.notice(notice);
        }
    }

    fn log(&mut self, line: &str) {
        self.manager.log(line.to_owned());
    }
}
