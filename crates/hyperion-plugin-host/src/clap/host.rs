//! The host side handed to CLAP plugins: `clap_host` callbacks and host extensions.
//!
//! Callbacks only record what the plugin asked for (atomics and a small event queue); the
//! controller half acts on them in `PluginController::idle` on the plugin main thread, as the
//! legacy host did from its message-thread timer.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use clack_extensions::audio_ports::{
    AudioPortRescanFlags, HostAudioPorts, HostAudioPortsImpl, PluginAudioPorts,
};
use clack_extensions::gui::{GuiSize, HostGui, HostGuiImpl, PluginGui};
use clack_extensions::latency::{HostLatency, HostLatencyImpl, PluginLatency};
use clack_extensions::log::{HostLog, HostLogImpl, LogSeverity};
use clack_extensions::note_ports::{
    HostNotePorts, HostNotePortsImpl, NoteDialects, NotePortRescanFlags, PluginNotePorts,
};
use clack_extensions::params::{
    HostParams, HostParamsImplMainThread, HostParamsImplShared, ParamClearFlags, ParamRescanFlags,
    PluginParams,
};
#[cfg(target_os = "linux")]
use clack_extensions::posix_fd::{FdFlags, HostPosixFd, HostPosixFdImpl, PluginPosixFd};
use clack_extensions::preset_discovery::HostPresetLoadImpl;
use clack_extensions::preset_discovery::prelude::{HostPresetLoad, Location, PluginPresetLoad};
use clack_extensions::render::PluginRender;
use clack_extensions::state::{HostState, HostStateImpl, PluginState};
use clack_extensions::tail::{HostTail, HostTailImpl, PluginTail};
use clack_extensions::thread_check::{HostThreadCheck, HostThreadCheckImpl};
use clack_extensions::timer::{HostTimer, HostTimerImpl, PluginTimer, TimerId};
use clack_host::prelude::*;

use super::presets::PresetLocation;
use crate::HostEvent;
use crate::wake::WakeSlot;

/// Locks a mutex, ignoring poisoning (the protected data stays consistent). Counted as a
/// blocking call inside an RT scope: host callbacks may arrive on the plugin's audio thread.
pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    hyperion_rt::no_alloc::note_blocking_call();
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Plugin extensions the host uses, queried once after `init`.
#[derive(Clone, Copy, Default)]
pub(crate) struct Extensions {
    pub params: Option<PluginParams>,
    pub state: Option<PluginState>,
    pub latency: Option<PluginLatency>,
    pub tail: Option<PluginTail>,
    pub audio_ports: Option<PluginAudioPorts>,
    pub note_ports: Option<PluginNotePorts>,
    pub gui: Option<PluginGui>,
    pub timer: Option<PluginTimer>,
    pub render: Option<PluginRender>,
    pub preset_load: Option<PluginPresetLoad>,
    #[cfg(target_os = "linux")]
    pub posix_fd: Option<PluginPosixFd>,
}

/// What the plugin asked the host for, recorded by the callbacks.
#[derive(Debug, Default)]
pub(crate) struct Requests {
    /// `clap_host.request_restart`.
    pub restart: AtomicBool,
    /// `clap_host.request_callback`.
    pub callback: AtomicBool,
    /// `clap_host_params.request_flush`.
    pub flush: AtomicBool,
    /// `clap_host_latency.changed`.
    pub latency_changed: AtomicBool,
    /// The reported latency moved (set by the host when it re-reads a different value, e.g. on
    /// activation); turned into [`HostEvent::LatencyChanged`] by the controller.
    pub latency_moved: AtomicBool,
    /// `clap_host_tail.changed`.
    pub tail_changed: AtomicBool,
    /// Accumulated `clap_host_params.rescan` flags.
    pub param_rescan: AtomicU32,
    /// `clap_host_state.mark_dirty`.
    pub state_dirty: AtomicBool,
    /// `clap_host_audio_ports.rescan`.
    pub audio_ports_changed: AtomicBool,
    /// `clap_host.request_process` (`PluginController::editor_wake`); the engine clears it.
    pub process_wanted: Arc<AtomicBool>,
    /// Events for the controller half (editor resize requests), never touched by the audio
    /// thread.
    pub events: Mutex<VecDeque<HostEvent>>,
    /// The host is inside its own editor size or scale call: resize requests the plugin makes
    /// meanwhile raise no event (the caller reads the outcome from the editor).
    pub host_sizing: AtomicBool,
    /// Content scale of the open editor as `f64` bits (0: none set, treated as 1).
    pub gui_scale_bits: AtomicU64,
    /// Timers registered through `clap_host_timer_support` (main thread only).
    pub timers: Mutex<Vec<Timer>>,
    /// Last timer id handed out.
    next_timer: AtomicU32,
    /// Host loop waker, called after a request recorded outside `idle`.
    pub waker: WakeSlot,
    /// Last preset the plugin reported loaded (`clap_host_preset_load.loaded`).
    pub preset_loaded: Mutex<Option<(PresetLocation, Option<std::ffi::CString>)>>,
    /// Message of the last `clap_host_preset_load.on_error`.
    pub preset_error: Mutex<Option<String>>,
    /// File descriptors registered through `clap_host_posix_fd_support` (main thread only).
    #[cfg(target_os = "linux")]
    pub fds: Mutex<super::posix_fd::FdTable>,
}

/// One registered plugin timer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timer {
    /// Id handed to the plugin.
    pub id: u32,
    /// Period (at least 1 ms).
    pub period: Duration,
    /// Next time the timer fires.
    pub due: Instant,
}

impl Requests {
    /// Queues an event for `PluginController::idle`.
    pub(crate) fn push_event(&self, event: HostEvent) {
        lock(&self.events).push_back(event);
        self.waker.wake();
    }

    /// Sets a request flag and wakes the host loop.
    fn raise(&self, flag: &AtomicBool) {
        flag.store(true, Ordering::Release);
        self.waker.wake();
    }

    /// `true` when a recorded request waits for `idle` (timers excluded).
    pub(crate) fn pending(&self) -> bool {
        [
            &self.restart,
            &self.callback,
            &self.flush,
            &self.latency_changed,
            &self.latency_moved,
            &self.tail_changed,
            &self.state_dirty,
            &self.audio_ports_changed,
        ]
        .iter()
        .any(|flag| flag.load(Ordering::Acquire))
            || self.param_rescan.load(Ordering::Acquire) != 0
            || !lock(&self.events).is_empty()
            || lock(&self.preset_loaded).is_some()
    }

    /// When the earliest registered timer is due.
    pub(crate) fn next_timer_due(&self) -> Option<Instant> {
        lock(&self.timers).iter().map(|t| t.due).min()
    }

    /// Takes the next queued event.
    pub(crate) fn pop_event(&self) -> Option<HostEvent> {
        lock(&self.events).pop_front()
    }

    /// Ids of the timers due at `now`; their next due time is advanced.
    pub(crate) fn due_timers(&self, now: Instant, out: &mut Vec<u32>) {
        out.clear();
        for timer in lock(&self.timers).iter_mut() {
            if timer.due <= now {
                out.push(timer.id);
                timer.due = now + timer.period;
            }
        }
    }
}

/// The host handlers type of every CLAP instance.
pub(crate) struct ClapHost;

impl HostHandlers for ClapHost {
    type Shared<'a> = ClapShared;
    type MainThread<'a> = ClapMainThread<'a>;
    type AudioProcessor<'a> = ClapAudio<'a>;

    fn declare_extensions(builder: &mut HostExtensions<'_, Self>, _shared: &Self::Shared<'_>) {
        builder
            .register::<HostLatency>()
            .register::<HostParams>()
            .register::<HostState>()
            .register::<HostTail>()
            .register::<HostGui>()
            .register::<HostAudioPorts>()
            .register::<HostNotePorts>()
            .register::<HostTimer>()
            .register::<HostLog>()
            .register::<HostThreadCheck>()
            .register::<HostPresetLoad>();
        #[cfg(target_os = "linux")]
        builder.register::<HostPosixFd>();
    }
}

/// Thread-safe host data of one instance.
pub(crate) struct ClapShared {
    /// Recorded plugin requests (shared with the controller half).
    pub requests: Arc<Requests>,
    /// Extensions, set once the plugin is initialized.
    pub extensions: OnceLock<Extensions>,
    /// The plug-in main thread: the thread that creates the instance (`clap_host_thread_check`).
    main_thread: std::thread::ThreadId,
}

impl ClapShared {
    /// Called on the thread that creates the instance, which is its main thread from then on.
    pub(crate) fn new(requests: Arc<Requests>) -> Self {
        Self {
            requests,
            extensions: OnceLock::new(),
            main_thread: std::thread::current().id(),
        }
    }
}

/// `clap_host_thread_check`: plug-ins that check their callers (asserts, or work they skip off
/// the audio thread) ask here. The audio thread is the one inside a `process` call of any
/// hosted plug-in (offline renders included), so a render on the main thread answers true for
/// both while it processes. Both answers are a thread-local or a thread id read: no lock, no
/// allocation, callable from the audio thread.
impl HostThreadCheckImpl for ClapShared {
    fn is_main_thread(&self) -> bool {
        std::thread::current().id() == self.main_thread
    }

    fn is_audio_thread(&self) -> bool {
        crate::wake::in_process()
    }
}

impl<'a> SharedHandler<'a> for ClapShared {
    fn request_restart(&self) {
        self.requests.raise(&self.requests.restart);
    }

    fn request_process(&self) {
        // A resting engine calls no processor; its idle gate reads this flag. Any thread,
        // including the audio thread: one relaxed store, no waker.
        self.requests.process_wanted.store(true, Ordering::Relaxed);
    }

    fn request_callback(&self) {
        self.requests.raise(&self.requests.callback);
    }
}

impl HostParamsImplShared for ClapShared {
    fn request_flush(&self) {
        self.requests.raise(&self.requests.flush);
    }
}

impl HostGuiImpl for ClapShared {
    fn resize_hints_changed(&self) {}

    fn request_resize(&self, new_size: GuiSize) -> Result<(), HostError> {
        if self.requests.host_sizing.load(Ordering::Acquire) {
            return Ok(());
        }
        let scale = f64::from_bits(self.requests.gui_scale_bits.load(Ordering::Acquire));
        let (width, height) = super::editor::logical_size((new_size.width, new_size.height), scale);
        self.requests
            .push_event(HostEvent::ResizeRequested { width, height });
        Ok(())
    }

    fn request_show(&self) -> Result<(), HostError> {
        Ok(())
    }

    fn request_hide(&self) -> Result<(), HostError> {
        Ok(())
    }

    fn closed(&self, _was_destroyed: bool) {}
}

impl HostLogImpl for ClapShared {
    fn log(&self, _severity: LogSeverity, _message: &str) {
        // Plugins may log from the audio thread: nothing is done with the text here.
    }
}

/// Main-thread host data of one instance.
pub(crate) struct ClapMainThread<'a> {
    shared: &'a ClapShared,
}

impl<'a> ClapMainThread<'a> {
    pub(crate) fn new(shared: &'a ClapShared) -> Self {
        Self { shared }
    }
}

impl<'a> MainThreadHandler<'a> for ClapMainThread<'a> {
    fn initialized(&self, instance: InitializedPluginHandle<'a>) {
        let extensions = Extensions {
            params: instance.get_extension(),
            state: instance.get_extension(),
            latency: instance.get_extension(),
            tail: instance.get_extension(),
            audio_ports: instance.get_extension(),
            note_ports: instance.get_extension(),
            gui: instance.get_extension(),
            timer: instance.get_extension(),
            render: instance.get_extension(),
            preset_load: instance.get_extension(),
            #[cfg(target_os = "linux")]
            posix_fd: instance.get_extension(),
        };
        let _ = self.shared.extensions.set(extensions);
    }
}

impl HostPresetLoadImpl for ClapMainThread<'_> {
    fn on_error(
        &self,
        _location: Location<'_>,
        _load_key: Option<&std::ffi::CStr>,
        _os_error: i32,
        message: Option<&std::ffi::CStr>,
    ) {
        *lock(&self.shared.requests.preset_error) = Some(message.map_or_else(
            || "unknown error".to_owned(),
            |m| m.to_string_lossy().into_owned(),
        ));
    }

    fn loaded(&self, location: Location<'_>, load_key: Option<&std::ffi::CStr>) {
        let requests = &self.shared.requests;
        *lock(&requests.preset_loaded) = Some((
            PresetLocation::of(location),
            load_key.map(std::ffi::CStr::to_owned),
        ));
        requests.waker.wake();
    }
}

impl HostLatencyImpl for ClapMainThread<'_> {
    fn changed(&self) {
        let requests = &self.shared.requests;
        requests.raise(&requests.latency_changed);
    }
}

impl HostParamsImplMainThread for ClapMainThread<'_> {
    fn rescan(&self, flags: ParamRescanFlags) {
        let requests = &self.shared.requests;
        requests
            .param_rescan
            .fetch_or(flags.bits(), Ordering::AcqRel);
        requests.waker.wake();
    }

    fn clear(&self, _param_id: ClapId, _flags: ParamClearFlags) {}
}

impl HostStateImpl for ClapMainThread<'_> {
    fn mark_dirty(&self) {
        let requests = &self.shared.requests;
        requests.raise(&requests.state_dirty);
    }
}

impl HostAudioPortsImpl for ClapMainThread<'_> {
    fn is_rescan_flag_supported(&self, _flag: AudioPortRescanFlags) -> bool {
        true
    }

    fn rescan(&self, _flags: AudioPortRescanFlags) {
        let requests = &self.shared.requests;
        requests.raise(&requests.audio_ports_changed);
    }
}

impl HostNotePortsImpl for ClapMainThread<'_> {
    fn supported_dialects(&self) -> NoteDialects {
        NoteDialects::CLAP | NoteDialects::MIDI
    }

    fn rescan(&self, _flags: NotePortRescanFlags) {}
}

#[cfg(target_os = "linux")]
impl HostPosixFdImpl for ClapMainThread<'_> {
    fn register_fd(&self, fd: i32, flags: FdFlags) -> Result<(), HostError> {
        let requests = &self.shared.requests;
        lock(&requests.fds).register(fd, flags.bits());
        // Polling starts with the next idle.
        requests.waker.wake();
        Ok(())
    }

    fn modify_fd(&self, fd: i32, flags: FdFlags) -> Result<(), HostError> {
        if lock(&self.shared.requests.fds).modify(fd, flags.bits()) {
            Ok(())
        } else {
            Err(HostError::Message("unknown file descriptor"))
        }
    }

    fn unregister_fd(&self, fd: i32) -> Result<(), HostError> {
        if lock(&self.shared.requests.fds).unregister(fd) {
            Ok(())
        } else {
            Err(HostError::Message("unknown file descriptor"))
        }
    }
}

impl HostTimerImpl for ClapMainThread<'_> {
    fn register_timer(&self, period_ms: u32) -> Result<TimerId, HostError> {
        let requests = &self.shared.requests;
        let id = requests.next_timer.fetch_add(1, Ordering::AcqRel) + 1;
        let period = Duration::from_millis(u64::from(period_ms.max(1)));
        lock(&requests.timers).push(Timer {
            id,
            period,
            due: Instant::now() + period,
        });
        // The next deadline moved earlier (timers register on the main thread, usually outside
        // `idle`).
        requests.waker.wake();
        Ok(TimerId(id))
    }

    fn unregister_timer(&self, timer_id: TimerId) -> Result<(), HostError> {
        let mut timers = lock(&self.shared.requests.timers);
        let before = timers.len();
        timers.retain(|t| t.id != timer_id.0);
        if timers.len() == before {
            Err(HostError::Message("unknown timer"))
        } else {
            Ok(())
        }
    }
}

/// Audio-thread host data of one instance.
pub(crate) struct ClapAudio<'a> {
    shared: &'a ClapShared,
}

impl<'a> ClapAudio<'a> {
    pub(crate) fn new(shared: &'a ClapShared) -> Self {
        Self { shared }
    }
}

impl<'a> AudioProcessorHandler<'a> for ClapAudio<'a> {}

impl HostTailImpl for ClapAudio<'_> {
    fn changed(&mut self) {
        let requests = &self.shared.requests;
        requests.raise(&requests.tail_changed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `clap_host_thread_check`: the creating thread is the main thread, another is not; a
    /// thread is the audio thread only inside a `process` call.
    #[test]
    fn thread_check_names_the_creating_thread_main_and_a_processing_thread_audio() {
        let shared = Arc::new(ClapShared::new(Arc::new(Requests::default())));
        assert!(shared.is_main_thread());
        assert!(!shared.is_audio_thread());
        {
            let _scope = crate::wake::ProcessScope::enter();
            assert!(shared.is_audio_thread());
        }
        assert!(!shared.is_audio_thread());
        let other = Arc::clone(&shared);
        let (main, audio) = std::thread::spawn(move || {
            let _scope = crate::wake::ProcessScope::enter();
            (other.is_main_thread(), other.is_audio_thread())
        })
        .join()
        .unwrap();
        assert!(!main);
        assert!(audio);
    }
}
