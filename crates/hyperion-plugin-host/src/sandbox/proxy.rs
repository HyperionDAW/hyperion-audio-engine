//! Application side of a sandboxed instance: [`SandboxedFormat`] runs one sandbox
//! process per instance (started ahead of time when it can be, see `spare`) and returns a [`SandboxProcessor`] (shared-memory block protocol, bounded
//! by a deadline) and a [`SandboxController`] (control frames over the process's pipes).
//!
//! When the sandbox process dies (crash, `TerminateProcess`) or hangs, the instance is marked dead:
//! its node outputs silence (instruments) or the dry input (effects), the controller raises
//! [`HostEvent::Crashed`] once, and every other node keeps running.
//!
//! The editor ([`SandboxEditor`]) is a window of the sandbox process parented to the application's
//! container window. While a control call waits for its reply it keeps dispatching the messages
//! other threads send to this thread (see [`super::pump`]), so the plugin creating or resizing its
//! window never deadlocks against the waiting application thread.

use std::cell::{Cell, RefCell};
use std::io::Write as _;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::process::{Child, ChildStdin};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use hyperion_core::{
    ParamId, ParamInfo, PrepareInfo, ProcessContext, ProcessMode, ProcessStatus, Processor,
    ProcessorError, Tail,
};
use hyperion_rt::clock::HostTime;
use hyperion_rt::spsc;
use windows_sys::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, HWND, LPARAM, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, EnumChildWindows, EnumWindows, GA_PARENT, GetAncestor,
    GetWindowThreadProcessId, IsHungAppWindow, IsWindowVisible, SW_HIDE, ShowWindowAsync,
};

use super::exit_log::{self, KillCause, KillDetail, KillRecord};
use super::host::status;
use super::load_window::{HangClock, Limit, LoadWindow};
use super::pump::{self, Messages, Wake};
use super::shm::{Layout, Region, STATUS_DEAD, WinEvent, decode_tail, duplicate_into};
use super::spare;
use super::stall_dump;
use super::wire::{
    AraRequest, EditorInfo, EditorSteps, Opened, PROTOCOL_VERSION, Reply, Request, WireEvent,
    WireTransport, read_frame, too_large, write_frame,
};
use crate::memory::HelperMemory;
use crate::reported::MAX_LATENCY;
use crate::{
    EditorOpenPoll, EditorOpenTicket, HostEvent, InstantiateConfig, KeyAnswer, OfferedKey,
    ParentWindow, PluginCategory, PluginController, PluginDescriptor, PluginEditor, PluginError,
    PluginFormat, PluginFormatKind, PluginInstance, PluginState,
};

/// Where the time of a sandboxed instance's start went (diagnostics and timing runs).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StartTiming {
    /// The process was a spare started ahead, not one started for this instance.
    pub from_spare: bool,
    /// Taking the spare (which may wait for one that is still starting) or starting a process.
    pub process: Duration,
    /// Asking for the replacement spare, the pipes and the reply thread.
    pub wiring: Duration,
    /// The open request: the worker loads the module and creates the plug-in.
    pub open: Duration,
    /// The watchdog thread, the shared memory and the audio link.
    pub attach: Duration,
}

thread_local! {
    static LAST_START: Cell<StartTiming> = const { Cell::new(StartTiming {
        from_spare: false,
        process: Duration::ZERO,
        wiring: Duration::ZERO,
        open: Duration::ZERO,
        attach: Duration::ZERO,
    }) };
}

/// The stages of the last sandboxed instance that was started successfully on this thread
/// (all zero before the first one).
#[must_use]
pub fn last_start_timing() -> StartTiming {
    LAST_START.with(Cell::get)
}

/// One load step a sandbox reported during an open ([`last_open_steps`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenStep {
    /// The step (`crate::load_timing` names).
    pub name: String,
    /// When the sandbox began it, by its own clock, from when it took the open request.
    pub at: Duration,
    /// When its report arrived, by the application's clock, from when the request was sent.
    /// Far behind `at`: the reports were held up on their way, not in the sandbox.
    pub received: Duration,
}

thread_local! {
    static LAST_OPEN_STEPS: RefCell<Vec<OpenStep>> = const { RefCell::new(Vec::new()) };
}

/// The load steps the sandbox reported during the last open on this thread, successful or
/// not. The last one of a failed open is the last step the application heard of before the
/// sandbox was lost. Empty before the first open.
#[must_use]
pub fn last_open_steps() -> Vec<OpenStep> {
    LAST_OPEN_STEPS.with(|last| last.borrow().clone())
}

/// What happens to a block whose result did not arrive before the deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissPolicy {
    /// Silence for every node.
    Silence,
    /// Instruments output silence, effects pass their input through.
    DryForEffects,
}

/// Latency mode of a sandboxed node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxLatency {
    /// The node waits for this block's result (no added latency; the round trip counts against
    /// the callback deadline).
    Synchronous,
    /// The node plays the previous block's result and lets the sandbox compute this one during
    /// the next period: `max_block_frames` frames of added latency (reported for PDC), a whole
    /// period for the plugin. Offline rendering stays synchronous.
    OneBlock,
}

/// Sandbox settings.
#[derive(Debug, Clone)]
pub struct SandboxConfig {
    /// Executable that runs [`super::run_sandbox`] when given [`SANDBOX_FLAG`].
    pub worker: PathBuf,
    /// Capacity of each event area.
    pub event_capacity: u32,
    /// Share of the block period available for the round trip, measured from the start of the
    /// node's own call. Only used when the callback gives no absolute deadline
    /// (`TransportInfo::deadline_ns == 0`, e.g. tests and benchmarks driving nodes directly).
    pub deadline_fraction: f64,
    /// Behaviour on a missed deadline.
    pub miss_policy: MissPolicy,
    /// Synchronous round trip or one block of extra latency.
    pub latency: SandboxLatency,
    /// Timeout of one control call; the process is killed when it expires.
    pub call_timeout: Duration,
    /// Timeout of the control calls that do a plug-in's heavy work: prepare and release
    /// (activation), saving and loading its state, a preset file, a program change and the
    /// program list. A large instrument loads its patch and samples there (half
    /// a minute for one create and editor); with [`Self::call_timeout`] a slow
    /// but healthy plug-in would be killed. A plug-in that really hangs there still ends at
    /// this limit.
    pub slow_call_timeout: Duration,
    /// Timeout of the editor open call. Longer than `call_timeout`: a plug-in that builds a
    /// large GPU editor on a loaded machine takes well over 10 s,
    /// and a timeout ends the instance. A really hung editor is still dropped as soon
    /// as Windows reports its window hung (5 s without messages), long before this limit.
    pub editor_open_timeout: Duration,
    /// Timeout of the open (process start to the plug-in's answer): longer than
    /// `call_timeout`, as a first load from a cold disk may take tens of seconds. When it
    /// expires the open fails with [`PluginError::TimedOut`], not as a crash.
    pub open_timeout: Duration,
    /// Hard limit of the open (process start to the plug-in's answer). Time the plug-in spends
    /// in its own module entry code (library load, init and exit functions, factory entry) does
    /// not count against [`Self::open_timeout`], as a slow loader may sit there for minutes;
    /// this ceiling still ends the open.
    pub open_ceiling: Duration,
    /// A realtime block still unanswered after this long counts as a hang (process killed).
    pub hang_timeout: Duration,
    /// Offline blocks wait without deadline but give up after this long without a heartbeat.
    pub offline_heartbeat: Duration,
    /// More time for a plug-in that is loading: after its creation, a prepare, a state or preset
    /// load and a program change, a hung block, an unanswered call and a hung editor may last
    /// its load limit ([`crate::load_limits`]) before the process is killed, where the plain
    /// limits above are shorter. `None`: the plain limits always hold.
    pub load_limits: Option<crate::load_limits::LoadLimits>,
    /// The user asked for nothing of this plug-in and answers no window of it
    /// ([`crate::rehearsal`]): a call during which the sandbox shows a window of its own (a
    /// licence dialog) fails at once and the process ends, instead of waiting for an answer,
    /// and an editor open does not pass on the right to set the foreground window.
    pub unattended: bool,
    /// Extra environment variables of the sandbox process.
    pub env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

impl SandboxConfig {
    /// Sandbox defaults for `worker`.
    pub fn new(worker: impl Into<PathBuf>) -> Self {
        Self {
            worker: worker.into(),
            event_capacity: 1024,
            deadline_fraction: 0.7,
            miss_policy: MissPolicy::DryForEffects,
            latency: SandboxLatency::Synchronous,
            call_timeout: Duration::from_secs(10),
            slow_call_timeout: SLOW_CALL_TIMEOUT,
            editor_open_timeout: EDITOR_OPEN_TIMEOUT,
            open_timeout: default_open_timeout(),
            open_ceiling: OPEN_CEILING,
            hang_timeout: Duration::from_secs(2),
            offline_heartbeat: Duration::from_secs(10),
            load_limits: None,
            unattended: false,
            env: Vec::new(),
        }
    }
}

/// Default [`SandboxConfig::slow_call_timeout`]: 60 s, as the open of the plug-in itself.
pub const SLOW_CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// Calls that get [`SandboxConfig::slow_call_timeout`]: the plug-in's heavy work.
fn is_slow_call(request: &Request) -> bool {
    matches!(
        request,
        Request::Prepare { .. }
            | Request::Release
            | Request::SaveState
            | Request::LoadState(_)
            | Request::LoadStateChecked(_)
            | Request::LoadPresetFile(_)
            | Request::SetProgram(_)
            | Request::Programs
            | Request::Ara(
                AraRequest::Store { .. }
                    | AraRequest::Restore { .. }
                    | AraRequest::ReadContent { .. }
                    | AraRequest::EndEditing
                    | AraRequest::Unbind
                    | AraRequest::DestroyDocument,
            )
    )
}

/// Calls after which the plug-in may read its library for a while: each opens its load window
/// ([`LoadWindow`]).
fn is_load(request: &Request) -> bool {
    matches!(
        request,
        Request::Prepare { .. }
            | Request::LoadState(_)
            | Request::LoadStateChecked(_)
            | Request::LoadPresetFile(_)
            | Request::SetProgram(_)
            | Request::Ara(AraRequest::Restore { .. })
    )
}

/// Default [`SandboxConfig::editor_open_timeout`]: 60 s, as the open of the plug-in itself.
pub const EDITOR_OPEN_TIMEOUT: Duration = Duration::from_secs(60);

/// Default [`SandboxConfig::open_ceiling`]: 600 s, as the scanner's last attempt alone.
pub const OPEN_CEILING: Duration = Duration::from_secs(600);

/// Load steps (`crate::load_timing` names) that run the module's own entry code: time in them
/// extends the open's deadline ([`open_limit`]).
const ENTRY_STEPS: [&str; 5] = [
    "module LoadLibrary",
    "module InitDll",
    "module GetPluginFactory",
    "module exit function",
    "module library free",
];

/// The limit of an open call, from when its request was sent: `timeout`, plus the time the
/// sandbox spent in the module's own entry code by the steps it reported (until `now` for a
/// step still running), at most `ceiling`. A sandbox that reports nothing gets `timeout`.
fn open_limit(timeout: Duration, ceiling: Duration, steps: &[OpenStep], now: Duration) -> Duration {
    let inside = steps
        .iter()
        .enumerate()
        .filter(|(_, step)| ENTRY_STEPS.contains(&step.name.as_str()))
        .map(|(at, step)| {
            let end = steps.get(at + 1).map_or(now, |next| next.received);
            end.saturating_sub(step.received)
        })
        .sum::<Duration>();
    timeout.saturating_add(inside).min(ceiling.max(timeout))
}

/// Default open timeout: 60 s. Debug builds read `HYP_SANDBOX_OPEN_TIMEOUT_MS` (clamped to
/// 100 ms..10 min) so an app walk with a slow fixture can reach the timeout and retry states;
/// release builds ignore it. Read when a config is built, never on the audio thread.
fn default_open_timeout() -> Duration {
    const DEFAULT: Duration = Duration::from_secs(60);
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("HYP_SANDBOX_OPEN_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        return Duration::from_millis(ms.clamp(100, 600_000));
    }
    DEFAULT
}

/// "60 s" for whole seconds, "1500 ms" otherwise.
fn describe_duration(d: Duration) -> String {
    if d.subsec_nanos() == 0 {
        format!("{} s", d.as_secs())
    } else {
        format!("{} ms", d.as_millis())
    }
}

mod ara;
mod stream;
pub use ara::SandboxAra;
pub use stream::{AraSampleError, AraSampleProvider};

/// Plugin format that hosts every instance of `kind` in its own sandbox process.
#[derive(Debug, Clone)]
pub struct SandboxedFormat {
    kind: PluginFormatKind,
    config: SandboxConfig,
}

impl SandboxedFormat {
    /// Sandboxed `kind` (VST3 or CLAP).
    pub fn new(kind: PluginFormatKind, config: SandboxConfig) -> Self {
        Self { kind, config }
    }
}

impl SandboxedFormat {
    /// [`PluginFormat::instantiate`] with the concrete halves (miss counters, CPU time).
    pub fn instantiate_sandboxed(
        &self,
        descriptor: &PluginDescriptor,
        config: &InstantiateConfig,
    ) -> Result<(SandboxProcessor, SandboxController), PluginError> {
        if descriptor.format != self.kind {
            return Err(PluginError::Unsupported);
        }
        let shared = Arc::new(Shared::start(&self.config, descriptor, config, None, None)?);
        Ok(halves(shared))
    }
}

impl SandboxedFormat {
    /// Starts an instance on a background thread: the sandbox process starts and opens the
    /// plug-in there while the calling thread goes on; `on_done` runs on that thread when the
    /// open ended (either way). [`PendingOpen::try_finish`] on the plug-in main thread then
    /// hands out the instance. Nothing of the plug-in runs in the application process, so the
    /// open needs no main thread. Dropping the [`PendingOpen`] first ends a started sandbox.
    pub fn open_in_background(
        &self,
        descriptor: &PluginDescriptor,
        config: &InstantiateConfig,
        on_done: Box<dyn FnOnce() + Send>,
    ) -> Result<PendingOpen, PluginError> {
        if descriptor.format != self.kind {
            return Err(PluginError::Unsupported);
        }
        let (sandbox, descriptor, config) =
            (self.config.clone(), descriptor.clone(), config.clone());
        let (tx, rx) = sync_channel::<Started>(1);
        let done = Arc::new(AtomicBool::new(false));
        let finished = Arc::clone(&done);
        let watch = new_watch();
        let watching = Arc::clone(&watch);
        let opening = std::thread::Builder::new()
            .name("hyperion sandbox open".to_owned())
            .spawn(move || {
                let shared = Shared::start(&sandbox, &descriptor, &config, Some(watching), None)
                    .map(Arc::new);
                let started = Started {
                    shared,
                    timing: last_start_timing(),
                    steps: last_open_steps(),
                };
                // A dropped `PendingOpen`: the sandbox ends here with the last reference.
                let _ = tx.send(started);
                finished.store(true, Ordering::Release);
                on_done();
            })
            .map_err(|e| PluginError::LoadFailed(format!("sandbox open thread: {e}")))?;
        super::background::keep(opening);
        Ok(PendingOpen {
            rx,
            done,
            taken: false,
            watch,
        })
    }
}

/// Where an open is, shared between the opening thread and its [`PendingOpen`].
#[derive(Debug)]
struct WatchState {
    began: Instant,
    step: Option<(String, Instant)>,
    /// The [`PendingOpen`] was dropped: the open ends and its sandbox with it.
    cancelled: bool,
}

/// Shared [`WatchState`] (written by the opening thread as load steps arrive).
type OpenWatch = Arc<Mutex<WatchState>>;

fn new_watch() -> OpenWatch {
    Arc::new(Mutex::new(WatchState {
        began: Instant::now(),
        step: None,
        cancelled: false,
    }))
}

/// What a background open sends back.
struct Started {
    shared: Result<Arc<Shared>, PluginError>,
    timing: StartTiming,
    steps: Vec<OpenStep>,
}

/// A sandboxed instance opening on a background thread
/// ([`SandboxedFormat::open_in_background`]).
pub struct PendingOpen {
    rx: Receiver<Started>,
    done: Arc<AtomicBool>,
    /// The instance (or error) was handed out.
    taken: bool,
    /// Where the open is ([`Self::progress`]).
    watch: OpenWatch,
}

impl std::fmt::Debug for PendingOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingOpen")
            .field("done", &self.is_done())
            .finish()
    }
}

impl PendingOpen {
    /// The open ended (the instance or its error waits for [`Self::try_finish`]).
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    /// Where the open is: the load step the sandbox reported last and how long it has been
    /// running, for a "Loading <plug-in>: <step> (N s)" display while it lasts.
    #[must_use]
    pub fn progress(&self) -> crate::hosting::OpenProgress {
        let state = self
            .watch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::hosting::OpenProgress {
            step: state.step.as_ref().map(|(name, _)| name.clone()),
            elapsed: state.began.elapsed(),
            in_step: state
                .step
                .as_ref()
                .map_or(Duration::ZERO, |(_, at)| at.elapsed()),
        }
    }

    /// The instance once the open ended, `None` before (and after it was taken). Call it on
    /// the plug-in main thread: the controller lives there. Records the open's timing for
    /// [`last_start_timing`] and [`last_open_steps`] on this thread.
    pub fn try_finish(&mut self) -> Option<Result<PluginInstance, PluginError>> {
        if self.taken {
            return None;
        }
        let started = match self.rx.try_recv() {
            Ok(started) => started,
            Err(TryRecvError::Empty) => return None,
            // The thread ended without an answer.
            Err(TryRecvError::Disconnected) => {
                self.taken = true;
                return Some(Err(PluginError::LoadFailed(
                    "sandbox open thread ended".to_owned(),
                )));
            }
        };
        self.taken = true;
        LAST_OPEN_STEPS.with(|last| *last.borrow_mut() = started.steps);
        let shared = match started.shared {
            Ok(shared) => shared,
            Err(e) => return Some(Err(e)),
        };
        LAST_START.with(|last| last.set(started.timing));
        let (processor, controller) = halves(shared);
        Some(Ok(PluginInstance {
            processor: Box::new(processor),
            controller: Box::new(controller),
        }))
    }
}

/// The processor and controller of one sandboxed instance, with the queues that carry the dry
/// fallback's delay rings from the controller (allocates) to the processor (audio thread) and
/// the replaced rings back (freed on the main thread).
fn halves(shared: Arc<Shared>) -> (SandboxProcessor, SandboxController) {
    let (rings_tx, rings_rx) = spsc::channel(RING_QUEUE);
    let (spent_tx, spent_rx) = spsc::channel(RING_QUEUE);
    (
        SandboxProcessor::new(Arc::clone(&shared), rings_rx, spent_tx),
        SandboxController::new(shared, rings_tx, spent_rx),
    )
}

/// Delay rings in flight per direction (a latency change sends one set).
const RING_QUEUE: usize = 4;

/// One delay ring per main channel, as long as the plug-in's latency.
type Rings = Vec<Vec<f32>>;

impl Drop for PendingOpen {
    /// An open nobody waits for any more (slot removed, project closed) ends now: its sandbox
    /// is killed within [`HUNG_POLL`] instead of loading on until its deadline.
    fn drop(&mut self) {
        if !self.is_done() {
            self.watch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .cancelled = true;
        }
    }
}

impl PluginFormat for SandboxedFormat {
    fn kind(&self) -> PluginFormatKind {
        self.kind
    }

    fn default_search_paths(&self) -> Vec<PathBuf> {
        match self.kind {
            PluginFormatKind::Vst3 => crate::Vst3Format::new().default_search_paths(),
            PluginFormatKind::Clap => crate::ClapFormat::new().default_search_paths(),
            _ => Vec::new(),
        }
    }

    fn is_plugin_path(&self, path: &std::path::Path) -> bool {
        match self.kind {
            PluginFormatKind::Vst3 => crate::Vst3Format::new().is_plugin_path(path),
            PluginFormatKind::Clap => crate::ClapFormat::new().is_plugin_path(path),
            _ => false,
        }
    }

    /// Scanning stays in the isolated scanner.
    fn scan(&self, _path: &std::path::Path) -> Result<Vec<PluginDescriptor>, PluginError> {
        Err(PluginError::Unsupported)
    }

    fn instantiate(
        &self,
        descriptor: &PluginDescriptor,
        config: &InstantiateConfig,
    ) -> Result<PluginInstance, PluginError> {
        let (processor, controller) = self.instantiate_sandboxed(descriptor, config)?;
        Ok(PluginInstance {
            processor: Box::new(processor),
            controller: Box::new(controller),
        })
    }
}

/// The kill-on-exit job handle, made on first use.
struct Job(HANDLE);
// SAFETY: a job handle is a process-wide kernel object reference.
unsafe impl Send for Job {}
// SAFETY: as above; it is only passed to thread-safe Win32 calls.
unsafe impl Sync for Job {}
static JOB: OnceLock<Option<Job>> = OnceLock::new();

/// Job object that kills every sandbox process when the application exits.
pub(super) fn job() -> Option<HANDLE> {
    JOB.get_or_init(|| {
        // SAFETY: plain Win32 calls with valid arguments; the handle is kept for the process life.
        unsafe {
            let job = CreateJobObjectW(core::ptr::null(), core::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = core::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).unwrap_or(0),
            );
            if ok == 0 {
                CloseHandle(job);
                return None;
            }
            Some(Job(job))
        }
    })
    .as_ref()
    .map(|j| j.0)
}

/// Exit code of the sandbox processes [`end_job_processes`] ends.
pub(super) const ENDED_AT_EXIT: u32 = 0xE417;

/// Ends every sandbox process still in the job (one whose close outlived the shutdown wait, or
/// whose instance was never dropped). The job would end them anyway once this process is gone,
/// but an exit that stalls before its handles close keeps them running until then. Returns
/// whether a job existed and was terminated.
pub(super) fn end_job_processes() -> bool {
    let Some(Some(job)) = JOB.get() else {
        return false;
    };
    // SAFETY: the job handle lives for the whole process; terminating an empty job is a no-op.
    unsafe { TerminateJobObject(job.0, ENDED_AT_EXIT) != 0 }
}

/// Processes of the job one reading holds; more than this many are not counted.
const HELPERS_READ: usize = 256;

/// `JOBOBJECT_BASIC_PROCESS_ID_LIST` with room for [`HELPERS_READ`] processes.
#[repr(C)]
struct ProcessIds {
    assigned: u32,
    listed: u32,
    ids: [usize; HELPERS_READ],
}

/// The processes in the job and their private memory ([`crate::memory::plugin_helpers`]).
pub(crate) fn helper_memory() -> HelperMemory {
    let mut helpers = HelperMemory::default();
    let Some(Some(job)) = JOB.get() else {
        return helpers;
    };
    let mut list = ProcessIds {
        assigned: 0,
        listed: 0,
        ids: [0; HELPERS_READ],
    };
    // SAFETY: the job handle lives for the whole process; `list` is writable for the given size
    // and has the layout of the information class. With more processes than fit the call reports
    // an error and still fills the list, so the count is read whatever it returns (0 if it
    // wrote nothing).
    unsafe {
        QueryInformationJobObject(
            job.0,
            JobObjectBasicProcessIdList,
            (&raw mut list).cast(),
            u32::try_from(size_of::<ProcessIds>()).unwrap_or(0),
            core::ptr::null_mut(),
        );
    }
    for &id in list.ids.iter().take(list.listed as usize) {
        let Ok(id) = u32::try_from(id) else { continue };
        // SAFETY: a plain call; null for a process that is gone meanwhile.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id) };
        if process.is_null() {
            continue;
        }
        if let Some(bytes) = crate::memory::platform::private_bytes_of(process) {
            helpers.processes += 1;
            helpers.private_bytes += bytes;
        }
        // SAFETY: opened above and used nowhere else.
        unsafe { CloseHandle(process) };
    }
    helpers
}

/// Shared memory and events of one attached region.
struct Link {
    region: Region,
    request: WinEvent,
    done: WinEvent,
}

/// Control channel: the process and its pipes.
struct Control {
    child: Child,
    stdin: ChildStdin,
    replies: Receiver<Vec<u8>>,
    /// Signalled by the reply thread after every frame and when the pipe ends.
    reply_event: Arc<WinEvent>,
    /// The reply thread; joined when the process is killed.
    reader: Option<std::thread::JoinHandle<()>>,
    /// Why the host killed the process (read by the watchdog for the exit log).
    killed: Arc<KillRecord>,
    /// Load steps the sandbox reported during the last call ([`Reply::Progress`]).
    steps: Vec<OpenStep>,
    /// The editor open steps the sandbox reported during the last call
    /// ([`Reply::EditorSteps`]).
    editor_steps: Option<EditorSteps>,
    /// A stall dump still being written (developer diagnostics); joined before the next call
    /// and before the process is killed.
    dump: Option<std::thread::JoinHandle<()>>,
    /// Hears the load steps of the open ([`PendingOpen::progress`]); `None` after it.
    watch: Option<OpenWatch>,
    /// The ceiling of the open call ([`open_limit`]); `None` for every other call.
    open_ceiling: Option<Duration>,
    /// How far the last call's deadline was extended for time in module entry code.
    extended: Duration,
    /// Time the last call spent with a window of the plug-in's own up.
    dialog: DialogClock,
    /// [`SandboxConfig::unattended`].
    unattended: bool,
    /// An editor open sent without waiting ([`SandboxController::begin_editor_open`]).
    pending_open: Option<PendingEditorOpen>,
    /// A background editor open that ended before its ticket was polled (another call waited
    /// for it, or [`PluginController::idle`] saw it end).
    settled_open: Option<SettledEditorOpen>,
    /// An idle request of a loading plug-in that the sandbox has not answered yet
    /// ([`Shared::idle_reply`]). A call sent meanwhile gets that answer first ([`Self::step`]).
    idle_ahead: Option<CallWait>,
    /// How long that idle may keep a call waiting at most, from its own start
    /// ([`crate::load_limits::LoadLimits::ceiling`]).
    load_ceiling: Duration,
    /// The answer to it when another call received it, for the next idle.
    idle_answer: Option<Reply>,
}

/// A control call sent and not answered yet ([`Control::send`], [`Control::step`]).
struct CallWait {
    began: Instant,
    /// From when `limit` counts: `began`, or when the loading idle ahead was answered.
    since: Instant,
    limit: Limit,
    /// Whether the sandbox took the request ([`Reply::Taken`]).
    taken: bool,
    /// Whether the stall dump of this call was started (or dumps are off).
    dumped: bool,
    /// When a poll without waiting last asked whether the editor hangs.
    hung_checked: Instant,
}

impl CallWait {
    /// What the call may take now, and from when that counts. Behind the idle `ahead` of a
    /// loading plug-in it waits for the load, not for its own work: it does not end before the
    /// idle's limit does, even when the load window has closed since the idle was sent, nor
    /// after `ceiling` from the idle's start. Its own time starts with the idle's answer.
    fn due(&self, ahead: Option<&Self>, ceiling: Duration) -> (Instant, Limit) {
        let Some(idle) = ahead.filter(|idle| idle.limit.loading) else {
            return (self.since, self.limit);
        };
        let own = self.began.saturating_duration_since(idle.began) + self.limit.time;
        let load = idle.limit.time;
        let limit = Limit {
            time: load.max(own.min(ceiling)),
            loading: true,
        };
        (idle.began, limit)
    }
}

/// An editor open running in the sandbox while the application keeps drawing.
struct PendingEditorOpen {
    id: u64,
    /// The application's container window.
    parent: isize,
    wait: CallWait,
}

/// How a background editor open ended.
struct SettledEditorOpen {
    id: u64,
    parent: isize,
    result: Result<Reply, PluginError>,
    steps: Option<EditorSteps>,
    total: Duration,
    /// Cancelled before it ended: its editor (if it opened) was closed again.
    cancelled: bool,
}

thread_local! {
    /// Set while this thread waits in [`Control::call`]: a window message dispatched during the
    /// wait must not start another control call (the control mutex is held).
    static IN_CALL: Cell<bool> = const { Cell::new(false) };
}

/// How often a control call waiting for its reply checks whether the editor hangs.
const HUNG_POLL: Duration = Duration::from_millis(250);

/// How long a window's thread took no message when Windows calls it hung (`IsHungAppWindow`).
const WINDOWS_HUNG_AFTER: Duration = Duration::from_secs(5);

/// How long an idle waits for the answer of a plug-in that is loading; a later one takes it.
const LOADING_IDLE_WAIT: Duration = Duration::from_millis(100);

/// Looks whether the editor hangs beyond its limit ([`Shared::editor_hang`]).
type HungCheck<'a> = &'a dyn Fn() -> Option<KillDetail>;

/// Direct children of `parent` that belong to process `pid`: the windows of a sandboxed editor
/// inside the application's container. Queries only; no message reaches those windows.
fn windows_of(parent: HWND, pid: u32) -> Vec<HWND> {
    struct Search {
        parent: HWND,
        pid: u32,
        found: Vec<HWND>,
    }
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> windows_sys::core::BOOL {
        // SAFETY: `data` is the `Search` below, alive for the whole enumeration.
        let search = unsafe { &mut *(data as *mut Search) };
        // SAFETY: plain queries on a window handle the system just enumerated.
        if unsafe { GetAncestor(hwnd, GA_PARENT) } == search.parent {
            let mut pid = 0u32;
            // SAFETY: as above, with a valid out-pointer.
            unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
            if pid == search.pid {
                search.found.push(hwnd);
            }
        }
        1
    }
    let mut search = Search {
        parent,
        pid,
        found: Vec::new(),
    };
    // SAFETY: `visit` only touches `search`, which outlives the call.
    unsafe { EnumChildWindows(parent, Some(visit), (&raw mut search) as LPARAM) };
    search.found
}

/// `true` when process `pid` shows a top-level window of its own. A sandbox's editor
/// lives inside the application's container, so a visible top-level window of the sandbox is
/// the plug-in's own dialog or message box (a notice about its library in its editor open, for
/// example), which waits for the user.
fn shows_own_window(pid: u32) -> bool {
    struct Search {
        pid: u32,
        found: bool,
    }
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> windows_sys::core::BOOL {
        // SAFETY: `data` is the `Search` below, alive for the whole enumeration.
        let search = unsafe { &mut *(data as *mut Search) };
        let mut pid = 0u32;
        // SAFETY: plain queries on a window handle the system just enumerated, with a valid
        // out-pointer.
        unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
        // SAFETY: as above.
        if pid == search.pid && unsafe { IsWindowVisible(hwnd) } != 0 {
            search.found = true;
            return 0;
        }
        1
    }
    let mut search = Search { pid, found: false };
    // SAFETY: `visit` only touches `search`, which outlives the call.
    unsafe { EnumWindows(Some(visit), (&raw mut search) as LPARAM) };
    search.found
}

/// Between two looks for a window of the plug-in's own in a call nobody attends
/// ([`SandboxConfig::unattended`]): it stays on the screen no longer than this.
const UNATTENDED_POLL: Duration = Duration::from_millis(40);

/// How long a call runs before the host looks for a window of the plug-in's own.
const DIALOG_LOOK_AFTER: Duration = Duration::from_secs(1);

/// Time a call spent while the sandbox showed a window of its own ([`shows_own_window`]):
/// the plug-in waits for the user there, so that time does not count against the call's
/// limit ([`dialog_limit`]).
#[derive(Debug, Clone, Copy)]
struct DialogClock {
    /// Since when the window is up (`None`: none is up).
    since: Option<Instant>,
    /// Time with a window up before `since`.
    total: Duration,
    /// The last look.
    checked: Option<Instant>,
}

impl DialogClock {
    const fn new() -> Self {
        Self {
            since: None,
            total: Duration::ZERO,
            checked: None,
        }
    }

    /// Records whether a window is up `now`, in a call that began at `began`. A window seen
    /// up counts from the last look that saw none (from `began` at the first look): when it
    /// appeared in between is not known, and the plug-in gets the benefit.
    fn note(&mut self, up: bool, now: Instant, began: Instant) {
        let last = self.checked.unwrap_or(began);
        self.checked = Some(now);
        match (up, self.since) {
            (true, None) => self.since = Some(last),
            (false, Some(since)) => {
                self.total += now.saturating_duration_since(since);
                self.since = None;
            }
            _ => {}
        }
    }

    /// Whether to look again (every [`HUNG_POLL`]).
    fn due(&self, now: Instant) -> bool {
        self.checked
            .is_none_or(|at| now.saturating_duration_since(at) >= HUNG_POLL)
    }

    /// Time with a window up until `now`.
    fn up_for(&self, now: Instant) -> Duration {
        self.total
            + self
                .since
                .map_or(Duration::ZERO, |since| now.saturating_duration_since(since))
    }
}

/// The limit of a call whose `limit` would otherwise hold, when the plug-in showed its own
/// window for `dialog` of it: `limit` plus that time, at most [`OPEN_CEILING`] (a dialog
/// nobody answers, as on a hidden desktop, still ends the call), never under `limit`.
fn dialog_limit(limit: Duration, dialog: Duration) -> Duration {
    limit.saturating_add(dialog).min(OPEN_CEILING.max(limit))
}

/// Lets process `pid` bring its windows to the front: it passes on this process's
/// right to set the foreground window, which Windows grants only while this process is the
/// foreground process or the user's last input went to it; otherwise the call fails and
/// nothing changes. Returns whether Windows accepted it.
fn allow_foreground(pid: u32) -> bool {
    // SAFETY: a plain call taking a process id; it changes only the foreground permission.
    unsafe { AllowSetForegroundWindow(pid) != 0 }
}

/// Everything both halves share.
struct Shared {
    /// `None` only while the instance is dropped (the close takes it).
    control: Mutex<Option<Control>>,
    link: Mutex<Option<Arc<Link>>>,
    dead: Arc<AtomicBool>,
    /// The controller asked for a DSP reset at the next block (`request_reset`).
    reset_requested: AtomicBool,
    /// Host parameter edits sent to a plug-in that takes them only in a processed block
    /// ([`Shared::queues_edits`]), counted by the controller; the processor reports
    /// [`Processor::has_pending_input`] until a block it ran has seen this count.
    host_edits_sent: AtomicU64,
    /// Blocks given up on (deadline missed or sandbox busy).
    misses: AtomicU64,
    /// Input events that did not fit the shared event area of their block.
    dropped: AtomicU64,
    config: SandboxConfig,
    descriptor: PluginDescriptor,
    params: Vec<ParamInfo>,
    mpe: crate::mpe::MpeProfile,
    /// [`PluginController::output_buses`] of the instance in the sandbox.
    outputs: Vec<hyperion_core::BusInfo>,
    channels: u32,
    /// Channels of each auxiliary input bus.
    aux_in: Vec<usize>,
    /// Channels of each auxiliary output bus.
    aux_out: Vec<usize>,
    process: HANDLE,
    /// Process id of the sandbox.
    pid: u32,
    /// The application's container of the open editor (`HWND` as an integer, 0 = none).
    editor_parent: AtomicIsize,
    /// The thread that waits for the process to exit; joined on drop, after the kill.
    watchdog: Option<std::thread::JoinHandle<()>>,
    /// Why the host killed the process, if it did (shared with [`Control`]).
    killed: Arc<KillRecord>,
    /// The number of a background editor open the application cancelled (0: none). Set without
    /// the control lock: a cancel may come from a window message dispatched inside a call.
    cancelled_open: AtomicU64,
    /// Whether the plug-in may still be loading.
    loads: Arc<LoadWindow>,
    /// Times a hung editor (main thread).
    editor_clock: Mutex<HangClock>,
}

// SAFETY: `process` is a process handle owned by `Shared` (thread-agnostic kernel reference);
// everything else is `Send + Sync`.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

fn crashed(m: impl Into<String>) -> PluginError {
    PluginError::Crashed(m.into())
}

impl Shared {
    /// Whether the plug-in in the sandbox takes host parameter edits only in a processed block
    /// (its controller there queues them for its processor and has a
    /// [`PluginController::host_edit_wake`]: CLAP and VST3). AU and LV2 apply an edit on the
    /// call itself.
    fn queues_edits(&self) -> bool {
        matches!(
            self.descriptor.format,
            PluginFormatKind::Clap | PluginFormatKind::Vst3
        )
    }

    /// Counts a host edit on its way to the plug-in's processor (main thread).
    fn note_host_edit(&self) {
        self.host_edits_sent.fetch_add(1, Ordering::Release);
    }

    /// `true` when a missed block plays the delayed dry input rather than silence (effects
    /// under [`MissPolicy::DryForEffects`]).
    fn dry_fallback(&self) -> bool {
        let instrument = self.descriptor.category == PluginCategory::Instrument
            || self.descriptor.layout.main_input().is_none();
        !instrument && self.config.miss_policy == MissPolicy::DryForEffects
    }

    fn start(
        config: &SandboxConfig,
        descriptor: &PluginDescriptor,
        instantiate: &InstantiateConfig,
        watch: Option<OpenWatch>,
        mut ara: Option<&mut ara::AraStart>,
    ) -> Result<Self, PluginError> {
        let began = Instant::now();
        let mut timing = StartTiming::default();
        // Starting the process is most of the cost: take the one started ahead when there is one.
        let key = spare::Key::of(config);
        let mut child = match spare::take(&key) {
            Some(child) => {
                timing.from_spare = true;
                child
            }
            None => spare::spawn(&key)
                .map_err(|e| PluginError::LoadFailed(format!("sandbox process: {e}")))?,
        };
        timing.process = began.elapsed();
        // The replacement starts while this instance opens its plugin.
        spare::top_up(&key);
        let raw = child.as_raw_handle() as HANDLE;
        let mut process: HANDLE = core::ptr::null_mut();
        // SAFETY: duplicates our own handle to the child into this process.
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                raw,
                GetCurrentProcess(),
                &raw mut process,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 {
            let _ = child.kill();
            return Err(PluginError::LoadFailed("sandbox process handle".to_owned()));
        }
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            // SAFETY: duplicated above, owned here.
            unsafe { CloseHandle(process) };
            return Err(PluginError::LoadFailed("sandbox pipes".to_owned()));
        };
        let (tx, rx) = sync_channel::<Vec<u8>>(16);
        let reply_event = match WinEvent::new() {
            Ok(event) => Arc::new(event),
            Err(e) => {
                let _ = child.kill();
                // SAFETY: duplicated above, owned here.
                unsafe { CloseHandle(process) };
                return Err(PluginError::LoadFailed(format!("reply event: {e}")));
            }
        };
        let signal = Arc::clone(&reply_event);
        let reader = std::thread::Builder::new()
            .name("hyperion sandbox replies".to_owned())
            .spawn(move || {
                let mut stdout = stdout;
                while let Ok(Some(frame)) = read_frame(&mut stdout) {
                    if tx.send(frame).is_err() {
                        break;
                    }
                    signal.set();
                }
                drop(tx);
                signal.set();
            });
        let reader = match reader {
            Ok(reader) => reader,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                // SAFETY: duplicated above, owned here.
                unsafe { CloseHandle(process) };
                return Err(PluginError::LoadFailed(format!("reply thread: {e}")));
            }
        };
        let dead = Arc::new(AtomicBool::new(false));
        let pid = child.id();
        timing.wiring = began.elapsed() - timing.process;
        let open_began = Instant::now();
        let killed = Arc::new(KillRecord::default());
        let mut control = Control {
            child,
            stdin,
            replies: rx,
            reply_event,
            reader: Some(reader),
            killed: Arc::clone(&killed),
            steps: Vec::new(),
            editor_steps: None,
            dump: None,
            watch,
            open_ceiling: Some(config.open_ceiling.saturating_sub(began.elapsed())),
            extended: Duration::ZERO,
            dialog: DialogClock::new(),
            unattended: config.unattended,
            pending_open: None,
            settled_open: None,
            idle_ahead: None,
            load_ceiling: config
                .load_limits
                .as_ref()
                .map_or(Duration::ZERO, |limits| limits.ceiling),
            idle_answer: None,
        };
        // The open's own limit counts from the start of the process.
        let open_left = Limit {
            time: config.open_timeout.saturating_sub(began.elapsed()),
            loading: true,
        };
        // No watchdog runs yet: the exit log hears of a process lost during its open here, with
        // the step it was in and the limit it met.
        let log_lost = |e: &PluginError| {
            let kill = killed
                .kill()
                .filter(|kill| kill.detail.is_some())
                .map(|kill| format!("; killed by the host ({kill})"))
                .unwrap_or_default();
            exit_log::append(&exit_log::line(
                std::time::SystemTime::now(),
                pid,
                &descriptor.name,
                &format!("{:?}", descriptor.format),
                began.elapsed(),
                &format!("lost while opening the plug-in: {e}{kill}"),
            ));
        };
        // An ARA instance gets its document first, then opens bound to it.
        if let Some(start) = ara.as_deref_mut() {
            let made = control.call(
                &Request::Ara(AraRequest::CreateDocument {
                    format: descriptor.format,
                    path: descriptor.path.clone(),
                    id: descriptor.id.clone(),
                    name: start.name.clone(),
                }),
                open_left,
                &dead,
                &|| None,
            );
            match made {
                Ok(Reply::Ara(_)) => {}
                Ok(Reply::AraErr(e)) => {
                    control.kill();
                    // SAFETY: duplicated above, owned here.
                    unsafe { CloseHandle(process) };
                    let text = e.to_string();
                    start.error = Some(e);
                    return Err(PluginError::Rejected(text));
                }
                Ok(Reply::Err(e)) => {
                    control.kill();
                    // SAFETY: as above.
                    unsafe { CloseHandle(process) };
                    return Err(e);
                }
                Ok(_) => {
                    control.kill();
                    // SAFETY: as above.
                    unsafe { CloseHandle(process) };
                    return Err(crashed("unexpected reply to document creation"));
                }
                Err(e) => {
                    // SAFETY: as above.
                    unsafe { CloseHandle(process) };
                    log_lost(&e);
                    return Err(e);
                }
            }
        }
        let request = match ara.as_deref() {
            Some(start) => Request::AraOpen {
                version: PROTOCOL_VERSION,
                format: descriptor.format,
                path: descriptor.path.clone(),
                id: descriptor.id.clone(),
                sample_rate: instantiate.sample_rate,
                max_block_frames: instantiate.max_block_frames,
                all_output_buses: instantiate.all_output_buses,
                roles: start.roles.0,
            },
            None => Request::Open {
                version: PROTOCOL_VERSION,
                format: descriptor.format,
                path: descriptor.path.clone(),
                id: descriptor.id.clone(),
                sample_rate: instantiate.sample_rate,
                max_block_frames: instantiate.max_block_frames,
                all_output_buses: instantiate.all_output_buses,
            },
        };
        let opened = control.call(&request, open_left, &dead, &|| None);
        let steps = control.take_steps();
        control.watch = None;
        control.open_ceiling = None;
        // A plug-in that did not answer in time was slow, not broken: say so, with the step.
        let opened = match opened {
            Err(PluginError::Crashed(why)) if killed.cause() == Some(KillCause::CallTimeout) => {
                let extended = if control.extended.is_zero() {
                    String::new()
                } else {
                    format!(
                        " (plus {} s in its own load code or dialogs)",
                        control.extended.as_secs()
                    )
                };
                Err(PluginError::TimedOut(format!(
                    "\"{}\" did not finish opening within {}{extended}: {why}",
                    descriptor.name,
                    describe_duration(config.open_timeout)
                )))
            }
            other => other,
        };
        let opened = match opened {
            Ok(Reply::Opened(opened)) => *opened,
            Ok(Reply::AraErr(e)) => {
                control.kill();
                // SAFETY: duplicated above, owned here.
                unsafe { CloseHandle(process) };
                let text = e.to_string();
                if let Some(start) = ara {
                    start.error = Some(e);
                }
                return Err(PluginError::Rejected(text));
            }
            Ok(Reply::Err(e)) => {
                control.kill();
                // SAFETY: duplicated above, owned here.
                unsafe { CloseHandle(process) };
                // The worker's own error, kind kept: a plug-in that crashed while loading (caught
                // by the shield in the sandbox) is `Crashed`, a missing module `LoadFailed`.
                return Err(e);
            }
            Ok(_) => {
                control.kill();
                // SAFETY: as above.
                unsafe { CloseHandle(process) };
                return Err(crashed("unexpected reply to open"));
            }
            Err(e) => {
                // SAFETY: as above.
                unsafe { CloseHandle(process) };
                log_lost(&e);
                LAST_OPEN_STEPS.with(|last| *last.borrow_mut() = steps);
                return Err(e);
            }
        };
        LAST_OPEN_STEPS.with(|last| *last.borrow_mut() = steps);
        timing.open = open_began.elapsed();
        let attach_began = Instant::now();
        let Opened {
            descriptor: opened_descriptor,
            params,
            latency: _,
            mpe,
            outputs,
        } = opened;
        let channels = u32::try_from(opened_descriptor.layout.main_channels()).unwrap_or(0);
        let aux_in = opened_descriptor
            .layout
            .aux_inputs()
            .iter()
            .map(hyperion_core::BusInfo::channels)
            .collect();
        let aux_out = opened_descriptor
            .layout
            .aux_outputs()
            .iter()
            .map(hyperion_core::BusInfo::channels)
            .collect();
        let mut shared = Self {
            control: Mutex::new(Some(control)),
            link: Mutex::new(None),
            dead,
            reset_requested: AtomicBool::new(false),
            host_edits_sent: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            config: config.clone(),
            descriptor: opened_descriptor,
            params,
            mpe,
            outputs,
            channels,
            aux_in,
            aux_out,
            process,
            pid,
            editor_parent: AtomicIsize::new(0),
            watchdog: None,
            killed,
            cancelled_open: AtomicU64::new(0),
            loads: Arc::new(LoadWindow::new(config.load_limits.as_ref())),
            editor_clock: Mutex::new(HangClock::default()),
        };
        // Created: from now on it may read its library.
        shared.open_load_window();
        shared.watchdog = Some(shared.spawn_watchdog(timing.open)?);
        shared.attach(instantiate.max_block_frames)?;
        timing.attach = attach_began.elapsed();
        LAST_START.with(|last| last.set(timing));
        Ok(shared)
    }

    /// Marks the instance dead when the process exits, waking a waiting audio thread, and
    /// writes why it ended to the exit log ([`exit_log`]). The thread first works out the load
    /// limit of the plug-in, which opened in `opened_in`, as that reads files.
    fn spawn_watchdog(
        &self,
        opened_in: Duration,
    ) -> Result<std::thread::JoinHandle<()>, PluginError> {
        let mut handle: HANDLE = core::ptr::null_mut();
        // SAFETY: duplicates the owned process handle for the watchdog thread.
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                self.process,
                GetCurrentProcess(),
                &raw mut handle,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 {
            return Err(PluginError::LoadFailed("watchdog handle".to_owned()));
        }
        let handle = handle as usize;
        let dead = Arc::clone(&self.dead);
        let killed = Arc::clone(&self.killed);
        let pid = self.pid;
        let plugin = self.descriptor.name.clone();
        let format = format!("{:?}", self.descriptor.format);
        let measure = self.config.load_limits.clone().map(|limits| {
            (
                limits,
                self.descriptor.path.clone(),
                Arc::clone(&self.loads),
            )
        });
        let started = Instant::now();
        std::thread::Builder::new()
            .name("hyperion sandbox watchdog".to_owned())
            .spawn(move || {
                if let Some((limits, module, loads)) = measure {
                    loads.set_limit(limits.limit_of(&module, opened_in));
                }
                let handle = handle as HANDLE;
                let mut code = 0u32;
                // SAFETY: the duplicated handle is owned by this thread and closed below;
                // `code` outlives the call.
                let ended = unsafe {
                    let ended = WaitForSingleObject(handle, INFINITE) == WAIT_OBJECT_0;
                    if ended {
                        dead.store(true, Ordering::Release);
                        if GetExitCodeProcess(handle, &raw mut code) == 0 {
                            code = 0;
                        }
                    }
                    CloseHandle(handle);
                    ended
                };
                if ended && let Some(how) = exit_log::describe(code, killed.kill()) {
                    exit_log::append(&exit_log::line(
                        std::time::SystemTime::now(),
                        pid,
                        &plugin,
                        &format,
                        started.elapsed(),
                        &how,
                    ));
                }
            })
            .map_err(|e| PluginError::LoadFailed(format!("watchdog: {e}")))
    }

    /// The editor open steps the sandbox reported during the last call.
    fn take_editor_steps(&self) -> Option<EditorSteps> {
        self.control().as_mut().and_then(|c| c.editor_steps.take())
    }

    fn control(&self) -> MutexGuard<'_, Option<Control>> {
        self.control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn link(&self) -> Option<Arc<Link>> {
        self.link
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The plug-in was asked to load something, or did: its load window opens (again).
    fn open_load_window(&self) {
        let answered = self.link().map_or(0, |link| {
            link.region.header().done_seq.load(Ordering::Acquire)
        });
        self.loads.open(answered);
    }

    /// One control call, with [`SandboxConfig::slow_call_timeout`] for the plug-in's heavy
    /// work and [`SandboxConfig::call_timeout`] for everything else; longer while the plug-in
    /// is loading ([`SandboxConfig::load_limits`]).
    fn call(&self, request: &Request) -> Result<Reply, PluginError> {
        let timeout = if is_slow_call(request) {
            self.config.slow_call_timeout
        } else {
            self.config.call_timeout
        };
        self.call_within(request, timeout)
    }

    /// [`Self::call`] with its own `timeout`.
    fn call_within(&self, request: &Request, timeout: Duration) -> Result<Reply, PluginError> {
        if self.dead.load(Ordering::Acquire) {
            return Err(crashed("sandbox process is gone"));
        }
        if IN_CALL.get() {
            return Err(PluginError::InvalidState(
                "sandbox call from a window message dispatched during another call".to_owned(),
            ));
        }
        let hung = || {
            let hang = self.editor_hang();
            if hang.is_some() {
                self.hide_editor();
            }
            hang
        };
        let load = is_load(request);
        if load {
            self.open_load_window();
        }
        let mut control = self.control();
        let control = control
            .as_mut()
            .ok_or_else(|| crashed("sandbox instance is closed"))?;
        // A request sent now would queue behind a background editor open in the sandbox, and
        // its answer would come after the open's: wait for the open first.
        self.settle_open(control, &hung);
        let limit = self.loads.extend(timeout);
        let reply = control.call(request, limit, &self.dead, &hung)?;
        // It answered: what hung before does not count towards a later hang.
        self.reset_editor_clock();
        if load {
            // What the call started may go on after it (samples read in the background).
            self.open_load_window();
        }
        match reply {
            // Calls keep reporting the worker's error as a rejection, with its text.
            Reply::Err(e) => Err(PluginError::Rejected(e.to_string())),
            reply => Ok(reply),
        }
    }

    /// Waits for a background editor open, answering sent window messages meanwhile, and keeps
    /// how it ended for its ticket.
    fn settle_open(&self, control: &mut Control, hung: HungCheck<'_>) {
        let Some(mut open) = control.pending_open.take() else {
            return;
        };
        IN_CALL.set(true);
        let result = loop {
            if let Some(result) = control.step(&mut open.wait, HUNG_POLL, hung) {
                break result;
            }
        };
        IN_CALL.set(false);
        let result = control.finish(result, &self.dead);
        self.keep_settled(control, open, result, hung);
    }

    /// One look at a background editor open, without waiting. Returns `true` while it runs.
    fn drive_open(&self) -> bool {
        if IN_CALL.get() {
            // The control lock is held further up this thread.
            return true;
        }
        let hung = || self.editor_hang();
        let mut control = self.control();
        let Some(control) = control.as_mut() else {
            return false;
        };
        let Some(mut open) = control.pending_open.take() else {
            return false;
        };
        match control.step(&mut open.wait, Duration::ZERO, &hung) {
            None => {
                control.pending_open = Some(open);
                true
            }
            Some(result) => {
                let result = control.finish(result, &self.dead);
                self.keep_settled(control, open, result, &hung);
                false
            }
        }
    }

    /// Keeps the end of a background editor open for its ticket; a cancelled open's editor is
    /// closed at once (the instance stays usable).
    fn keep_settled(
        &self,
        control: &mut Control,
        open: PendingEditorOpen,
        result: Result<Reply, PluginError>,
        hung: HungCheck<'_>,
    ) {
        let steps = control.editor_steps.take();
        let total = open.wait.began.elapsed();
        let cancelled = self.cancelled_open.load(Ordering::Acquire) == open.id;
        if cancelled {
            if matches!(result, Ok(Reply::Editor(_))) {
                let _ = control.call(
                    &Request::EditorClose,
                    self.loads.extend(self.config.call_timeout),
                    &self.dead,
                    hung,
                );
            }
            self.editor_parent.store(0, Ordering::Release);
        }
        control.settled_open = Some(SettledEditorOpen {
            id: open.id,
            parent: open.parent,
            result,
            steps,
            total,
            cancelled,
        });
    }

    /// The sandbox's answer to one idle. A plug-in that is loading may keep its main thread
    /// busy for long: then the request stays with the sandbox and a later idle takes the
    /// answer, so the application's frame loop does not stand still for the load. `None`: no
    /// answer yet, or the call failed.
    fn idle_reply(&self) -> Option<Reply> {
        if self.dead.load(Ordering::Acquire) || IN_CALL.get() {
            return None;
        }
        {
            let mut control = self.control();
            let control = control.as_mut()?;
            if let Some(answer) = control.idle_answer.take() {
                return Some(answer);
            }
            if control.idle_ahead.is_some() || self.loads.is_open() {
                return self.drive_idle(control);
            }
        }
        self.call(&Request::Idle).ok()
    }

    /// Sends an idle and waits [`LOADING_IDLE_WAIT`] for its answer, or looks once whether the
    /// one sent before is answered.
    fn drive_idle(&self, control: &mut Control) -> Option<Reply> {
        let (mut wait, patience) = match control.idle_ahead.take() {
            Some(wait) => (wait, Duration::ZERO),
            None => {
                let limit = self.loads.extend(self.config.call_timeout);
                let wait = control.send(&Request::Idle, limit, &self.dead).ok()?;
                (wait, LOADING_IDLE_WAIT)
            }
        };
        let hung = || self.editor_hang();
        let began = Instant::now();
        IN_CALL.set(true);
        let result = loop {
            let left = patience.saturating_sub(began.elapsed());
            let result = control.step(&mut wait, left, &hung);
            if result.is_some() || left.is_zero() {
                break result;
            }
        };
        IN_CALL.set(false);
        let Some(result) = result else {
            control.idle_ahead = Some(wait);
            return None;
        };
        control.finish(result, &self.dead).ok()
    }

    /// Whether the sandbox works on an idle that [`Self::drive_idle`] sent: its window thread
    /// is busy with it and takes no message, which is no hung editor.
    fn in_idle(&self) -> bool {
        self.control()
            .as_ref()
            .and_then(|control| control.idle_ahead.as_ref())
            .is_some_and(|wait| wait.taken)
    }

    /// Creates a region for blocks of up to `max_frames` and maps it in the sandbox.
    fn attach(&self, max_frames: u32) -> Result<(), PluginError> {
        let io = |e: std::io::Error| PluginError::LoadFailed(format!("shared memory: {e}"));
        let total = |buses: &[usize]| u32::try_from(buses.iter().sum::<usize>()).unwrap_or(0);
        let layout = Layout::new(
            max_frames.max(1),
            self.channels,
            self.config.event_capacity,
            u32::try_from(self.params.len()).unwrap_or(u32::MAX),
        )
        .with_aux(total(&self.aux_in), total(&self.aux_out));
        let link = Link {
            region: Region::create(layout).map_err(io)?,
            request: WinEvent::new().map_err(io)?,
            done: WinEvent::new().map_err(io)?,
        };
        let process = self.process;
        // SAFETY: handles owned by `link`, and the owned handle of the sandbox process (full
        // access, created by `Command::spawn`).
        let request = unsafe {
            Request::Attach {
                mapping: duplicate_into(link.region.handle(), process).map_err(io)?,
                request: duplicate_into(link.request.handle(), process).map_err(io)?,
                done: duplicate_into(link.done.handle(), process).map_err(io)?,
                layout,
            }
        };
        self.call(&request)?;
        *self
            .link
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(link));
        Ok(())
    }

    /// The open editor's windows in the application's container.
    fn editor_windows(&self) -> Vec<HWND> {
        match self.editor_parent.load(Ordering::Acquire) {
            0 => Vec::new(),
            parent => windows_of(parent as HWND, self.pid),
        }
    }

    /// `true` when the open editor stopped answering: Windows considers its thread hung
    /// (`IsHungAppWindow`: no message retrieved for 5 s while not waiting for input).
    fn editor_hung(&self) -> bool {
        self.editor_windows()
            .into_iter()
            // SAFETY: a plain query; no message is sent to the window.
            .any(|hwnd| unsafe { IsHungAppWindow(hwnd) } != 0)
    }

    /// The open editor hangs ([`Self::editor_hung`]) and is over its limit: at once outside a
    /// load, after the load limit while the plug-in loads (its window thread may read the
    /// samples).
    fn editor_hang(&self) -> Option<KillDetail> {
        let hung = self.editor_hung().then_some(0);
        self.editor_clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .look_back(
                Instant::now(),
                WINDOWS_HUNG_AFTER,
                hung,
                self.loads.is_open(),
                &self.loads.patience(WINDOWS_HUNG_AFTER),
            )
    }

    /// The window thread answered.
    fn reset_editor_clock(&self) {
        *self
            .editor_clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = HangClock::default();
    }

    /// Hides the editor's windows without waiting for their thread.
    fn hide_editor(&self) {
        for hwnd in self.editor_windows() {
            // SAFETY: posts the request; never blocks on the hung thread.
            unsafe { ShowWindowAsync(hwnd, SW_HIDE) };
        }
    }

    /// A hung editor: its window shares the application's input queue, so the
    /// application's input freezes with it. The window is hidden and the process killed, which
    /// destroys the window and ends the attachment; the instance is crashed from now on.
    fn drop_hung_editor(&self, detail: KillDetail) {
        self.hide_editor();
        self.kill(KillCause::EditorHung, Some(detail));
        self.dead.store(true, Ordering::Release);
    }

    /// Kills the sandbox process (hang, poison) for `cause`, with the limit it met; the watchdog
    /// marks the instance dead. Recording them is one atomic operation (real-time safe).
    fn kill(&self, cause: KillCause, detail: Option<KillDetail>) {
        self.killed.record(cause, detail);
        // SAFETY: owned process handle; terminating an already exited process fails harmlessly.
        unsafe { TerminateProcess(self.process, 0xDEAD) };
    }
}

/// How long a dropped instance's process may take to answer its shutdown request.
const SHUTDOWN_REPLY_WAIT: Duration = Duration::from_secs(2);

/// How long a dropped instance's process may take to exit after answering its shutdown
/// request (it stops its audio thread and releases the plug-in first) before it is killed.
const CLEAN_EXIT_WAIT_MS: u32 = 2_000;

/// The close of a dropped instance's process: shutdown request, a bounded wait for a clean
/// exit, a kill only when it did not come. Runs on its own thread so that dropping an
/// instance never waits (it happens on the UI thread); dropping a `Closing` finishes it. When
/// the application exits during a close, the sandbox job object ([`job`]) ends the process at
/// once.
struct Closing {
    control: Option<Control>,
    process: HANDLE,
    watchdog: Option<std::thread::JoinHandle<()>>,
    dead: Arc<AtomicBool>,
    killed: Arc<KillRecord>,
}

// SAFETY: `process` is a process handle owned by `Closing` (thread-agnostic kernel reference);
// everything else is `Send`.
unsafe impl Send for Closing {}

impl Drop for Closing {
    fn drop(&mut self) {
        if let Some(mut control) = self.control.take() {
            // Asked to exit: a clean exit after this is not logged, a kill is.
            self.killed.record(KillCause::Closing, None);
            if !self.dead.load(Ordering::Acquire) {
                let limit = Limit::plain(SHUTDOWN_REPLY_WAIT);
                // A close does not wait for a load.
                if let Some(idle) = &mut control.idle_ahead {
                    idle.limit.loading = false;
                }
                let _ = control.call(&Request::Shutdown, limit, &self.dead, &|| None);
            }
            // SAFETY: owned process handle, open until the end of this drop.
            let exited =
                unsafe { WaitForSingleObject(self.process, CLEAN_EXIT_WAIT_MS) } == WAIT_OBJECT_0;
            if !exited {
                self.killed.record(KillCause::Closed, None);
            }
            // Ends a process still running and joins the reply thread.
            control.kill();
        }
        // The process is gone, so the watchdog's wait has ended.
        if let Some(watchdog) = self.watchdog.take() {
            let _ = super::join_or_release(watchdog);
        }
        // SAFETY: owned handle, closed once.
        unsafe { CloseHandle(self.process) };
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let closing = Closing {
            control: self
                .control
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take(),
            process: core::mem::replace(&mut self.process, core::ptr::null_mut()),
            watchdog: self.watchdog.take(),
            dead: Arc::clone(&self.dead),
            killed: Arc::clone(&self.killed),
        };
        // Without a thread (none could start) the closure and with it the close are dropped
        // here: the close then waits on this thread, as before.
        //
        // An instance dropped by a thread-local destructor at the process exit (still held in
        // a thread-local when `exit` runs) can find the standard library's thread start
        // panicking, as thread-local state it uses is already gone. A panic that leaves a
        // thread-local destructor aborts the process ("thread local panicked on drop", exit
        // code 0xC0000409; 1 run in 4 of `an_instance_left_to_the_exit_does_not_hold_it`).
        // The panic is caught here; unwinding out of the start drops the closure, and with it
        // the close runs on this thread, as when no thread could start.
        let started = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            std::thread::Builder::new()
                .name("hyperion sandbox close".to_owned())
                .spawn(move || drop(closing))
        }));
        if let Ok(Ok(close)) = started {
            // Joined at the application's exit, within a limit.
            super::background::keep(close);
        }
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        // A stall dump uses the child's raw process handle: it ends before the `Child` field
        // closes that handle, on every path (a kill joins it already; an unwind does not kill).
        self.join_dump();
    }
}

impl Control {
    /// Sends `request` and waits for its reply; kills the process on timeout, broken pipe or
    /// when `hung` reports a hung editor (checked every [`HUNG_POLL`] until the sandbox took
    /// the request, [`Reply::Taken`]).
    fn call(
        &mut self,
        request: &Request,
        limit: Limit,
        dead: &AtomicBool,
        hung: HungCheck<'_>,
    ) -> Result<Reply, PluginError> {
        let mut wait = self.send(request, limit, dead)?;
        IN_CALL.set(true);
        let result = loop {
            if let Some(result) = self.step(&mut wait, HUNG_POLL, hung) {
                break result;
            }
        };
        IN_CALL.set(false);
        self.finish(result, dead)
    }

    /// Sends `request`; its reply is waited for with [`Self::step`] (within `limit`).
    fn send(
        &mut self,
        request: &Request,
        limit: Limit,
        dead: &AtomicBool,
    ) -> Result<CallWait, PluginError> {
        let frame = request.encode();
        // Refused before a byte is written: the sandbox goes on as if it had not been asked.
        if let Some(error) = too_large(&frame) {
            return Err(error);
        }
        if write_frame(&mut self.stdin, &frame)
            .and_then(|()| self.stdin.flush())
            .is_err()
        {
            // Mostly the process is ending: its own exit code tells more than a kill.
            self.exit_note();
            self.kill_lost();
            dead.store(true, Ordering::Release);
            return Err(crashed("sandbox control pipe closed"));
        }
        let began = Instant::now();
        // The time a dialog gave the idle ahead stays its own: the clock starts again here.
        if let Some(idle) = &mut self.idle_ahead {
            idle.limit.time += self.extended;
        }
        self.extended = Duration::ZERO;
        self.dialog = DialogClock::new();
        self.steps.clear();
        self.editor_steps = None;
        self.join_dump();
        Ok(CallWait {
            began,
            since: began,
            limit,
            // Behind an idle the sandbox is working on: its window thread is busy.
            taken: self.idle_ahead.as_ref().is_some_and(|idle| idle.taken),
            dumped: !stall_dump::enabled(),
            hung_checked: began,
        })
    }

    /// One look at the reply of the call `wait`: takes what arrived, then waits up to `slice`
    /// for more, answering the sandbox's sent window messages meanwhile (`slice` zero: no wait,
    /// for a poll from the application's frame loop). `Some` once the call ended: the reply, or
    /// why it failed (time limit, process gone, hung editor, cancelled load).
    fn step(
        &mut self,
        wait: &mut CallWait,
        slice: Duration,
        hung: HungCheck<'_>,
    ) -> Option<Result<Reply, String>> {
        let began = wait.began;
        loop {
            match self.replies.try_recv() {
                Ok(frame) => match Reply::decode(&frame) {
                    // From now on the sandbox's thread, which owns the editor's windows, handles
                    // the request and takes no window message, so Windows soon calls the editor
                    // hung; a slow request is bounded by the time limit, not by the hang check.
                    Ok(Reply::Taken) => wait.taken = true,
                    Ok(Reply::EditorSteps(steps)) => self.editor_steps = Some(steps),
                    // Not the answer: the sandbox starts a load step.
                    Ok(Reply::Progress(name, at_us)) => {
                        if let Some(watch) = &self.watch {
                            watch
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .step = Some((name.clone(), Instant::now()));
                        }
                        self.steps.push(OpenStep {
                            name,
                            at: Duration::from_micros(at_us),
                            received: began.elapsed(),
                        });
                    }
                    // The answer to an idle sent before this call: kept for the next idle.
                    Ok(reply) if let Some(idle) = self.idle_ahead.take() => {
                        wait.taken = false;
                        if idle.limit.loading {
                            // The call's own time starts now. Windows may still call the
                            // editor hung for the time the idle took: the sandbox takes the
                            // request before the next look.
                            wait.since = Instant::now();
                            wait.hung_checked = wait.since;
                            self.dialog = DialogClock::new();
                        }
                        if matches!(reply, Reply::Events(..)) {
                            self.idle_answer = Some(reply);
                        }
                    }
                    Ok(reply) => return Some(Ok(reply)),
                    Err(e) => return Some(Err(e.to_string())),
                },
                Err(TryRecvError::Disconnected) => {
                    let how = self.exit_note();
                    return Some(Err(format!(
                        "sandbox process exited{}{how}",
                        self.stall_note(began)
                    )));
                }
                Err(TryRecvError::Empty) => {
                    // The process is exiting and the system already ended the reply thread:
                    // no answer can come.
                    if self.reader.as_ref().is_some_and(super::ended_unfinished) {
                        return Some(Err(
                            "sandbox reply thread ended (application exiting)".to_owned()
                        ));
                    }
                    break;
                }
            }
        }
        let (since, due) = wait.due(self.idle_ahead.as_ref(), self.load_ceiling);
        let timeout = due.time;
        let limit = self.open_ceiling.map_or(timeout, |ceiling| {
            open_limit(timeout, ceiling, &self.steps, began.elapsed())
        });
        // A dialog of the plug-in's own: the time it waits for the user does not count.
        // Looked for only in a call that already took a while: most calls answer in
        // milliseconds and need no window enumeration.
        let now = Instant::now();
        if self.unattended && shows_own_window(self.child.id()) {
            return Some(Err("the plug-in opened a window of its own".to_owned()));
        }
        if wait.since.elapsed() >= DIALOG_LOOK_AFTER && self.dialog.due(now) {
            self.dialog
                .note(shows_own_window(self.child.id()), now, wait.since);
        }
        let limit = dialog_limit(limit, self.dialog.up_for(now));
        self.extended = limit.saturating_sub(timeout);
        let left = limit.saturating_sub(since.elapsed());
        if self.watch.as_ref().is_some_and(|watch| {
            watch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .cancelled
        }) {
            return Some(Err("open cancelled".to_owned()));
        }
        if !wait.dumped && began.elapsed() >= stall_dump::STALL_DUMP_AFTER {
            // Developer diagnostics: where the sandbox waits while the call stalls. Written
            // on its own thread: a slow dump must not hold this wait past its deadline.
            wait.dumped = true;
            let (process, pid) = (self.child.as_raw_handle() as usize, self.child.id());
            let (step, waited) = (self.current_step().to_owned(), began.elapsed());
            self.dump = std::thread::Builder::new()
                .name("hyperion sandbox stall dump".to_owned())
                .spawn(move || {
                    let _ = stall_dump::dump(process as HANDLE, pid, &step, waited);
                })
                .ok();
        }
        if left.is_zero() {
            self.killed.record(
                KillCause::CallTimeout,
                Some(KillDetail {
                    elapsed: since.elapsed(),
                    limit,
                    loading: due.loading,
                }),
            );
            if stall_dump::enabled() {
                self.join_dump();
                let _ = stall_dump::dump(
                    self.child.as_raw_handle() as HANDLE,
                    self.child.id(),
                    self.current_step(),
                    began.elapsed(),
                );
            }
            let dialog = self.dialog.up_for(now);
            let dialog = if dialog.is_zero() {
                String::new()
            } else {
                format!(" (its own window was up for {} s)", dialog.as_secs())
            };
            return Some(Err(format!(
                "sandbox did not answer in time{}{dialog}",
                self.stall_note(began)
            )));
        }
        let slice = left.min(if self.unattended {
            slice.min(UNATTENDED_POLL)
        } else {
            slice
        });
        // The sandbox may be creating or resizing an editor window whose parent belongs to this
        // thread: answer its `SendMessage` calls while waiting.
        if !slice.is_zero()
            && pump::wait(self.reply_event.handle(), Some(slice), Messages::Sent) == Wake::Message
        {
            pump::dispatch_sent();
        }
        if wait.hung_checked.elapsed() >= HUNG_POLL && !wait.taken {
            wait.hung_checked = Instant::now();
            if let Some(detail) = hung() {
                self.killed.record(KillCause::EditorHung, Some(detail));
                return Some(Err("sandbox editor is not responding".to_owned()));
            }
        }
        None
    }

    /// The end of a call: a failed call ends the process (its state is unknown).
    fn finish(
        &mut self,
        result: Result<Reply, String>,
        dead: &AtomicBool,
    ) -> Result<Reply, PluginError> {
        result.map_err(|why| {
            self.kill_lost();
            dead.store(true, Ordering::Release);
            crashed(why)
        })
    }

    /// Waits for a stall dump still being written.
    fn join_dump(&mut self) {
        if let Some(dump) = self.dump.take() {
            let _ = super::join_or_release(dump);
        }
    }

    /// The load step the sandbox reported last in this call (`"-"` for none).
    fn current_step(&self) -> &str {
        self.steps.last().map_or("-", |step| step.name.as_str())
    }

    /// `" (in load step X for N ms)"` for a call that reported steps, else nothing. The time is
    /// the application's, since the step's report arrived.
    fn stall_note(&self, began: Instant) -> String {
        self.steps.last().map_or_else(String::new, |step| {
            format!(
                " (in load step \"{}\" for {} ms)",
                step.name,
                began.elapsed().saturating_sub(step.received).as_millis()
            )
        })
    }

    /// How the process ended (`": crashed: exception 0x…"`, `": exited by itself with code 1"`),
    /// once its reply pipe closed; empty when its exit code does not come within a moment.
    fn exit_note(&mut self) -> String {
        // The pipe closes as the process ends: the exit code follows within moments.
        let until = Instant::now() + Duration::from_millis(500);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    return status
                        .code()
                        .and_then(|code| {
                            exit_log::describe(code.cast_unsigned(), self.killed.kill())
                        })
                        .map(|how| format!(": {how}"))
                        .unwrap_or_default();
                }
                Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
                _ => return String::new(),
            }
        }
    }

    /// The load steps of the last call.
    fn take_steps(&mut self) -> Vec<OpenStep> {
        std::mem::take(&mut self.steps)
    }

    /// [`Self::kill`] after a failed call: a process still running is on record as killed for it
    /// unless a cause is recorded already.
    fn kill_lost(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            self.killed.record(KillCause::ControlLost, None);
        }
        self.kill();
    }

    /// Ends the process and its reply thread.
    fn kill(&mut self) {
        self.join_dump();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            super::join_reader(reader);
        }
    }
}

/// Processor half: one shared-memory round trip per block.
pub struct SandboxProcessor {
    shared: Arc<Shared>,
    link: Option<Arc<Link>>,
    seq: u64,
    /// Block budget in nanoseconds per frame (`deadline_fraction / sample_rate`).
    budget_per_frame_ns: f64,
    offline: bool,
    instrument: bool,
    /// [`SandboxLatency::OneBlock`] state (prepared realtime nodes only).
    one_block: Option<OneBlock>,
    /// Wet/dry crossover smoothing of [`MissPolicy::DryForEffects`] (sized in `prepare`).
    declick: Declick,
    /// The dry fallback delayed by the plug-in's latency (sized in `prepare`; resized by rings
    /// from the controller when the latency changes while running).
    dry_delay: DryDelay,
    /// New delay rings sized by the controller after a latency change.
    rings_in: spsc::Consumer<Rings>,
    /// Replaced rings, freed by the controller.
    rings_spent: spsc::Producer<Rings>,
    /// Last value of each parameter whose change did not fit the event area of the previous
    /// block; sent at frame 0 of the next one (fixed capacity).
    carry: Vec<(u32, f64)>,
    /// `Shared::host_edits_sent` as of the last block the sandbox ran: edits counted after it
    /// still wait for one ([`Processor::has_pending_input`]).
    edits_seen: u64,
    /// When the current request was published (`sandbox-timing`).
    #[cfg(feature = "sandbox-timing")]
    submitted_at: u64,
    /// How long `wait` spins before it sleeps (follows this plug-in's answer times).
    spin: super::spin::AdaptiveSpin,
}

impl std::fmt::Debug for SandboxProcessor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxProcessor")
            .field("id", &self.shared.descriptor.id)
            .field("seq", &self.seq)
            .finish_non_exhaustive()
    }
}

impl SandboxProcessor {
    fn new(
        shared: Arc<Shared>,
        rings_in: spsc::Consumer<Rings>,
        rings_spent: spsc::Producer<Rings>,
    ) -> Self {
        let instrument = shared.descriptor.category == PluginCategory::Instrument
            || shared.descriptor.layout.main_input().is_none();
        let carry = Vec::with_capacity(shared.params.len().clamp(16, 4096));
        Self {
            shared,
            link: None,
            seq: 0,
            budget_per_frame_ns: 0.0,
            offline: false,
            instrument,
            one_block: None,
            declick: Declick::new(0),
            dry_delay: DryDelay::default(),
            rings_in,
            rings_spent,
            carry,
            edits_seen: 0,
            #[cfg(feature = "sandbox-timing")]
            submitted_at: 0,
            spin: super::spin::AdaptiveSpin::new(),
        }
    }

    /// Blocks given up on since the instance was created.
    pub fn misses(&self) -> u64 {
        self.shared.misses.load(Ordering::Relaxed)
    }

    /// Puts in the delay rings the controller sized for a latency the plug-in reported while
    /// running, so the dry fallback stays as late as the plug-in's output (no re-prepare
    /// happens on a latency change). Wait-free: the replaced rings go back to be freed off the
    /// audio thread; with no room to send them back the swap waits for a later block.
    fn take_rings(&mut self) {
        if self.rings_spent.free_slots() == 0 {
            return;
        }
        let Some(rings) = self.rings_in.pop() else {
            return;
        };
        let spent = if self.dry_delay.latency() == rings.first().map_or(0, Vec::len) {
            rings
        } else {
            self.dry_delay.swap_rings(rings)
        };
        // Cannot fail: a free slot was checked and only this thread pushes.
        let _ = self.rings_spent.push(spent);
    }

    /// Output of a block that did not come back: silence or the untouched dry input.
    fn give_up(&self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        self.shared.misses.fetch_add(1, Ordering::Relaxed);
        if let Some(link) = &self.link {
            link.region
                .header()
                .overruns
                .fetch_add(1, Ordering::Relaxed);
        }
        for aux in ctx.aux_outputs.iter_mut() {
            aux.clear();
        }
        if self.instrument || self.shared.config.miss_policy == MissPolicy::Silence {
            ctx.main.clear();
            ProcessStatus::Error
        } else {
            // Dry: `main` still holds the input (processing is in place); late by the plug-in's
            // latency, so the track keeps its place against the delay compensation of the others.
            self.dry_delay.play(ctx);
            ProcessStatus::Continue
        }
    }

    /// Waits for `seq` until `deadline_ns` (`None`: offline, heartbeat-bounded). RT-safe apart
    /// from the deadline-bounded wait approved in the real-time rules.
    fn wait(&self, link: &Link, seq: u64, deadline_ns: Option<u64>) -> bool {
        let header = link.region.header();
        let done = || header.done_seq.load(Ordering::Acquire) >= seq;
        // Spin first (`sandbox::spin`): an answer seen while spinning costs no wake-up.
        // Never past the deadline.
        let spin_until =
            (HostTime::now().as_nanos() + self.spin.spin_ns()).min(deadline_ns.unwrap_or(u64::MAX));
        while HostTime::now().as_nanos() < spin_until {
            if done() {
                return true;
            }
            core::hint::spin_loop();
        }
        match deadline_ns {
            Some(deadline) => loop {
                if done() {
                    return true;
                }
                if self.shared.dead.load(Ordering::Acquire) {
                    return false;
                }
                let now = HostTime::now().as_nanos();
                if now >= deadline {
                    return done();
                }
                let remaining = deadline - now;
                if remaining >= 2_000_000 {
                    // Whole milliseconds, leaving at least one for the final spin.
                    let ms = u32::try_from(remaining / 1_000_000 - 1).unwrap_or(u32::MAX);
                    link.done.wait(ms);
                } else {
                    core::hint::spin_loop();
                }
            },
            None => {
                // A loading plug-in gets its load limit ([`SandboxConfig::load_limits`]).
                let loads = &self.shared.loads;
                let plain = self.shared.config.offline_heartbeat;
                let mut clock = HangClock::default();
                loop {
                    if done() {
                        return true;
                    }
                    if self.shared.dead.load(Ordering::Acquire) {
                        return false;
                    }
                    let over = clock.look(
                        Instant::now(),
                        Some(header.heartbeat.load(Ordering::Relaxed)),
                        loads.is_open_for_blocks(header.done_seq.load(Ordering::Acquire)),
                        &loads.patience(plain),
                    );
                    if let Some(detail) = over
                        && !done()
                    {
                        // Hung with no wake for the whole interval.
                        self.shared.kill(KillCause::OfflineHang, Some(detail));
                        return false;
                    }
                    link.done.wait(100);
                }
            }
        }
    }
}

impl Processor for SandboxProcessor {
    fn prepare(&mut self, info: &PrepareInfo) -> Result<(), ProcessorError> {
        let fail = |e: PluginError| ProcessorError::Other(e.to_string());
        let current = self
            .shared
            .link()
            .map_or(0, |l| l.region.layout().max_frames);
        if info.max_block_frames > current {
            self.shared.call(&Request::Release).map_err(fail)?;
            self.shared.attach(info.max_block_frames).map_err(fail)?;
        }
        self.shared
            .call(&Request::Prepare {
                sample_rate: info.sample_rate,
                max_block_frames: info.max_block_frames,
                mode: info.mode,
            })
            .map_err(fail)?;
        let link = self
            .shared
            .link()
            .ok_or_else(|| ProcessorError::Other("no shared memory".to_owned()))?;
        self.seq = link.region.header().done_seq.load(Ordering::Acquire);
        let plugin_latency = link.region.header().plugin_latency();
        self.link = Some(link);
        self.offline = info.mode == ProcessMode::Offline;
        self.one_block = (self.shared.config.latency == SandboxLatency::OneBlock && !self.offline)
            .then(|| {
                OneBlock::new(
                    self.shared.channels as usize,
                    &self.shared.aux_out,
                    info.max_block_frames as usize,
                )
            });
        self.declick = Declick::new(self.shared.channels as usize);
        // Rings sized before this prepare are stale: the latency read above is current.
        while self.rings_in.pop().is_some() {}
        self.dry_delay = if self.dry_on_miss() {
            DryDelay::new(
                self.shared.channels as usize,
                plugin_latency as usize,
                info.max_block_frames as usize,
            )
        } else {
            DryDelay::default()
        };
        self.budget_per_frame_ns = if info.sample_rate > 0.0 {
            self.shared.config.deadline_fraction * 1e9 / info.sample_rate
        } else {
            0.0
        };
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let start = HostTime::now().as_nanos();
        let Some(link) = self.link.clone() else {
            ctx.main.clear();
            return ProcessStatus::Error;
        };
        if ctx.frames > link.region.layout().max_frames {
            self.dry_delay.skip();
            return self.give_up(ctx);
        }
        self.take_rings();
        // Every block, wet or missed, so the delayed dry stays continuous.
        self.dry_delay.push(ctx);
        if self.shared.reset_requested.swap(false, Ordering::AcqRel) {
            self.reset();
        }
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a block budget is a few milliseconds"
        )]
        // The callback's absolute deadline (shared by every node of the callback);
        // without one, a share of this block's period from the start of this call.
        let deadline = (!self.offline).then(|| match ctx.transport.deadline_ns {
            0 => start + (self.budget_per_frame_ns * f64::from(ctx.frames)) as u64,
            absolute => absolute,
        });
        // Edits the controller counted before this block are in the sandbox's queue already
        // (its call returned): the block the sandbox runs now hands them to the plug-in.
        let edits = self.shared.host_edits_sent.load(Ordering::Acquire);
        if self.one_block.is_some() {
            self.edits_seen = edits;
            return self.process_one_block(&link, ctx, deadline);
        }
        let (wet, status) = match self.exchange(&link, ctx, deadline) {
            Some(status) => {
                self.edits_seen = edits;
                (true, status)
            }
            None => (false, self.give_up(ctx)),
        };
        if self.dry_on_miss() {
            let frames = ctx.frames as usize;
            self.declick.begin(wet);
            for c in 0..ctx.main.num_channels() {
                for (i, s) in ctx.main.channel_mut(c)[..frames].iter_mut().enumerate() {
                    *s = self.declick.apply(c, i, *s);
                }
            }
            self.declick.end(frames);
        }
        status
    }

    fn reset(&mut self) {
        // The plugin lives in the sandbox: it resets before its next block.
        if let Some(link) = &self.link {
            link.region.header().reset.store(1, Ordering::Release);
        }
        if let Some(one) = &mut self.one_block {
            one.restart();
        }
        self.declick.reset();
        self.dry_delay.clear();
    }

    fn release(&mut self) {
        let _ = self.shared.call(&Request::Release);
        self.link = None;
        self.one_block = None;
    }

    /// Host edits counted after the last block the sandbox ran (`Shared::host_edits_sent`):
    /// the plug-in there takes them only in a processed block. One atomic load.
    fn has_pending_input(&self) -> bool {
        self.shared.host_edits_sent.load(Ordering::Relaxed) != self.edits_seen
    }

    fn latency_frames(&self) -> u32 {
        let plugin = self
            .shared
            .link()
            .map_or(0, |l| l.region.header().plugin_latency());
        let extra = self
            .one_block
            .as_ref()
            .map_or(0, |o| u32::try_from(o.latency).unwrap_or(u32::MAX));
        plugin.saturating_add(extra)
    }

    /// The tail the plug-in declares in the sandbox (published after prepare and every block).
    /// Without it the host's idle rule would put a delay or reverb to sleep soon after its input
    /// goes quiet and cut its tail live.
    fn tail(&self) -> Tail {
        self.shared.link().map_or(Tail::None, |l| {
            decode_tail(l.region.header().plugin_tail.load(Ordering::Relaxed))
        })
    }
}

/// The dry fallback of an effect with latency, delayed by that latency.
///
/// The host compensates the plug-in's reported latency on every other path. When a block is
/// missed (sandbox dead or late) the undelayed input would play that many frames early against
/// the rest of the mix: a crashed linear-phase EQ or look-ahead limiter shifted its track by its
/// latency. Every block's input goes through this delay line, so the dry
/// fallback lands where the plug-in's output would have. Allocated in `prepare`, RT-safe after.
#[derive(Debug, Default)]
struct DryDelay {
    /// One ring of `latency` frames per main channel (empty without latency).
    rings: Vec<Vec<f32>>,
    /// Next ring position to read and overwrite.
    pos: usize,
    /// This block's input, `latency` frames late (`max_block_frames` per channel).
    out: Vec<Vec<f32>>,
    /// Frames of `out` that belong to the current block (0: none).
    ready: usize,
}

impl DryDelay {
    fn new(channels: usize, latency: usize, max_frames: usize) -> Self {
        // `out` even without latency: a later latency only brings new rings.
        Self {
            rings: vec![vec![0.0; latency]; channels],
            pos: 0,
            out: vec![vec![0.0; max_frames]; channels],
            ready: 0,
        }
    }

    /// Feeds this block's main input and computes its delayed copy.
    fn push(&mut self, ctx: &ProcessContext<'_, '_>) {
        let frames = ctx.frames as usize;
        let latency = self.latency();
        if latency == 0 || self.out.first().is_none_or(|o| o.len() < frames) {
            self.ready = 0;
            return;
        }
        for (c, (ring, out)) in self.rings.iter_mut().zip(&mut self.out).enumerate() {
            let input = (c < ctx.main.num_channels()).then(|| ctx.main.channel(c));
            let mut pos = self.pos;
            for (i, o) in out[..frames].iter_mut().enumerate() {
                let x = input.map_or(0.0, |s| s[i]);
                *o = ring[pos];
                ring[pos] = x;
                pos += 1;
                if pos == latency {
                    pos = 0;
                }
            }
        }
        self.pos = (self.pos + frames) % latency;
        self.ready = frames;
    }

    /// The delay in frames (0: none).
    fn latency(&self) -> usize {
        self.rings.first().map_or(0, Vec::len)
    }

    /// Replaces the rings (a new latency) and returns the old ones. The new rings start silent,
    /// as a re-prepared plug-in does. Moves only; RT-safe.
    fn swap_rings(&mut self, rings: Rings) -> Rings {
        self.pos = 0;
        self.ready = 0;
        core::mem::replace(&mut self.rings, rings)
    }

    /// A block that did not go through [`Self::push`]: its input plays undelayed.
    fn skip(&mut self) {
        self.ready = 0;
    }

    /// Forgets the delayed input (a reset, like the plug-in's own).
    fn clear(&mut self) {
        for ring in &mut self.rings {
            ring.fill(0.0);
        }
        self.pos = 0;
        self.ready = 0;
    }

    /// The delayed copy of channel `c` for this block, when there is one.
    fn output(&self, c: usize, frames: usize) -> Option<&[f32]> {
        (self.ready == frames && frames > 0)
            .then(|| self.out.get(c).map(|o| &o[..frames]))
            .flatten()
    }

    /// Replaces the main channels with their delayed copy (no latency: left as they are).
    fn play(&self, ctx: &mut ProcessContext<'_, '_>) {
        let frames = ctx.frames as usize;
        for c in 0..ctx.main.num_channels() {
            if let Some(delayed) = self.output(c, frames) {
                ctx.main.channel_mut(c)[..frames].copy_from_slice(delayed);
            }
        }
    }
}

/// Length of the wet/dry crossover ramp, the engine's insert fade length.
pub const DECLICK_FRAMES: u32 = 96;

/// Smooths the switch between the plugin's output (wet) and the dry input of
/// [`MissPolicy::DryForEffects`]: the jump between the last sample played and the first sample of
/// the other source is added back and ramped to zero over [`DECLICK_FRAMES`] samples, so no step
/// is larger than a ramp step plus the signal's own. Applied to the main channels; side outputs
/// are silent on a miss. Allocated in `prepare`, RT-safe afterwards.
#[derive(Debug)]
struct Declick {
    /// Last sample played per channel.
    last: Vec<f32>,
    /// Jump being ramped out per channel.
    delta: Vec<f32>,
    /// Ramp samples left.
    left: u32,
    /// Source of the previous segment (`None` after prepare or reset).
    wet: Option<bool>,
    /// A switch started with this segment: its first samples define `delta`.
    switched: bool,
}

impl Declick {
    fn new(channels: usize) -> Self {
        Self {
            last: vec![0.0; channels],
            delta: vec![0.0; channels],
            left: 0,
            wet: None,
            switched: false,
        }
    }

    /// Forgets the previous source (the stream restarts).
    fn reset(&mut self) {
        self.left = 0;
        self.wet = None;
        self.switched = false;
    }

    /// Starts a segment from the plugin (`wet`) or the dry input.
    fn begin(&mut self, wet: bool) {
        if self.wet.is_some_and(|w| w != wet) {
            self.switched = true;
            self.left = DECLICK_FRAMES;
        }
        self.wet = Some(wet);
    }

    /// Sample `i` of channel `c` of the current segment, smoothed.
    #[allow(
        clippy::cast_precision_loss,
        reason = "ramp positions are below DECLICK_FRAMES"
    )]
    fn apply(&mut self, c: usize, i: usize, v: f32) -> f32 {
        let (Some(last), Some(delta)) = (self.last.get_mut(c), self.delta.get_mut(c)) else {
            return v;
        };
        if i == 0 && self.switched {
            *delta = *last - v;
        }
        let left = self.left as usize;
        let out = if i < left {
            v + *delta * (left - i - 1) as f32 / DECLICK_FRAMES as f32
        } else {
            v
        };
        *last = out;
        out
    }

    /// Ends a segment of `frames` samples.
    fn end(&mut self, frames: usize) {
        if frames > 0 {
            self.switched = false;
            self.left = self
                .left
                .saturating_sub(u32::try_from(frames).unwrap_or(u32::MAX));
        }
    }
}

/// The block whose result the next call collects in [`SandboxLatency::OneBlock`] mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outstanding {
    /// Nothing (after prepare or reset).
    None,
    /// Submitted to the sandbox; `frames` long.
    InFlight(usize),
    /// Not submitted (sandbox busy or dead); its dry input is kept.
    Skipped(usize),
}

/// State of [`SandboxLatency::OneBlock`]: the output of block `n` is played during block `n + 1`,
/// through a FIFO primed with `latency` frames of silence so the delay is exactly `latency`
/// frames for any block sizes up to it.
///
/// Invariant at the start of every call: FIFO length + frames of the outstanding block ==
/// `latency`. Side outputs go through the FIFO with the main channels.
#[derive(Debug)]
struct OneBlock {
    latency: usize,
    /// Main channels (the first FIFO channels).
    main: usize,
    /// Channels of each auxiliary output bus (the FIFO channels after `main`).
    aux_out: Vec<usize>,
    /// Per channel ring of `2 * latency` samples.
    fifo: Vec<Vec<f32>>,
    head: usize,
    len: usize,
    /// Input of the outstanding block (dry fallback).
    last_in: Vec<Vec<f32>>,
    outstanding: Outstanding,
    status: ProcessStatus,
}

impl OneBlock {
    fn new(channels: usize, aux_out: &[usize], latency: usize) -> Self {
        let side: usize = aux_out.iter().sum();
        let mut this = Self {
            latency,
            main: channels,
            aux_out: aux_out.to_vec(),
            fifo: vec![vec![0.0; 2 * latency.max(1)]; channels + side],
            head: 0,
            len: 0,
            last_in: vec![vec![0.0; latency.max(1)]; channels],
            outstanding: Outstanding::None,
            status: ProcessStatus::Continue,
        };
        this.restart();
        this
    }

    fn outstanding_frames(&self) -> usize {
        match self.outstanding {
            Outstanding::None => 0,
            Outstanding::InFlight(n) | Outstanding::Skipped(n) => n,
        }
    }

    /// Refills the FIFO with silence, keeping the invariant (reset, prepare).
    fn restart(&mut self) {
        self.head = 0;
        self.len = self.latency - self.outstanding_frames();
        for channel in &mut self.fifo {
            channel.fill(0.0);
        }
    }

    /// Appends `frames` samples per channel; `source(c)` gives channel `c` (`None`: silence).
    /// With `declick`, the main channels go through it as a segment of the given source.
    fn push(
        &mut self,
        frames: usize,
        mut source: impl FnMut(usize) -> Option<*const f32>,
        mut declick: Option<(&mut Declick, bool)>,
    ) {
        let cap = self.fifo.first().map_or(0, Vec::len);
        if cap == 0 {
            return;
        }
        if let Some((d, wet)) = declick.as_mut() {
            d.begin(*wet);
        }
        let tail = (self.head + self.len) % cap;
        for (c, channel) in self.fifo.iter_mut().enumerate() {
            let src = source(c);
            for i in 0..frames {
                // SAFETY: the caller's pointer covers `frames` samples.
                let mut v = src.map_or(0.0, |p| unsafe { p.add(i).read() });
                if c < self.main
                    && let Some((d, _)) = declick.as_mut()
                {
                    v = d.apply(c, i, v);
                }
                channel[(tail + i) % cap] = v;
            }
        }
        if let Some((d, _)) = declick.as_mut() {
            d.end(frames);
        }
        self.len += frames;
    }

    /// Moves `frames` samples per channel into `main` and the side outputs.
    fn pop(
        &mut self,
        main: &mut hyperion_core::AudioViewMut<'_>,
        aux: &mut [hyperion_core::AudioViewMut<'_>],
        frames: usize,
    ) {
        let cap = self.fifo.first().map_or(0, Vec::len);
        if cap == 0 {
            main.clear();
            for view in aux.iter_mut() {
                view.clear();
            }
            return;
        }
        let head = self.head;
        let read = |fifo: &Vec<Vec<f32>>, c: usize, dst: &mut [f32]| match fifo.get(c) {
            Some(channel) => {
                for (i, s) in dst.iter_mut().enumerate() {
                    *s = channel[(head + i) % cap];
                }
            }
            None => dst.fill(0.0),
        };
        for c in 0..main.num_channels() {
            let dst = &mut main.channel_mut(c)[..frames];
            if c < self.main {
                read(&self.fifo, c, dst);
            } else {
                dst.fill(0.0);
            }
        }
        let mut base = self.main;
        for (b, view) in aux.iter_mut().enumerate() {
            let n = self.aux_out.get(b).copied().unwrap_or(0);
            for c in 0..view.num_channels() {
                let dst = &mut view.channel_mut(c)[..frames];
                if c < n {
                    read(&self.fifo, base + c, dst);
                } else {
                    dst.fill(0.0);
                }
            }
            base += n;
        }
        self.head = (self.head + frames) % cap;
        self.len -= frames.min(self.len);
    }
}

impl SandboxProcessor {
    /// One synchronous round trip: the plugin's output in `ctx`, or `None` when the block is
    /// missed (sandbox dead or busy, deadline passed).
    fn exchange(
        &mut self,
        link: &Link,
        ctx: &mut ProcessContext<'_, '_>,
        deadline: Option<u64>,
    ) -> Option<ProcessStatus> {
        if self.shared.dead.load(Ordering::Acquire) {
            link.region
                .header()
                .status
                .store(STATUS_DEAD, Ordering::Relaxed);
            return None;
        }
        // The sandbox is still busy with a block it missed: leave the shared memory alone.
        if !self.idle(link) {
            return None;
        }
        #[cfg(feature = "sandbox-timing")]
        let enter = HostTime::now().as_nanos();
        self.submit(link, ctx);
        let sent = HostTime::now().as_nanos();
        if !self.wait(link, self.seq, deadline) {
            return None;
        }
        let resumed = HostTime::now().as_nanos();
        self.spin.record(resumed.saturating_sub(sent));
        let frames = ctx.frames as usize;
        let channels = (link.region.layout().channels as usize).min(ctx.main.num_channels());
        for c in 0..channels {
            // SAFETY: `done_seq == seq` hands the region back; the sandbox wrote `frames` samples.
            let src = unsafe { core::slice::from_raw_parts(link.region.channel(c), frames) };
            ctx.main.channel_mut(c)[..frames].copy_from_slice(src);
        }
        self.copy_aux_out(link, ctx);
        self.collect_events(link, ctx);
        #[cfg(feature = "sandbox-timing")]
        {
            let header = link.region.header();
            super::timing::record(&super::timing::BlockStages {
                enter,
                submit: self.submitted_at,
                woke: header.stamp_woke.load(Ordering::Relaxed),
                start: header.stamp_start.load(Ordering::Relaxed),
                end: header.stamp_end.load(Ordering::Relaxed),
                resumed,
                exit: HostTime::now().as_nanos(),
            });
        }
        Some(Self::result(link))
    }

    /// `true` when the sandbox answered every submitted block (this side owns the region).
    fn idle(&self, link: &Link) -> bool {
        link.region.header().done_seq.load(Ordering::Acquire) == self.seq
    }

    /// Writes the block's input, events and transport and wakes the sandbox.
    fn submit(&mut self, link: &Link, ctx: &ProcessContext<'_, '_>) {
        let header = link.region.header();
        let layout = link.region.layout();
        let frames = ctx.frames as usize;
        for c in 0..layout.channels as usize {
            // SAFETY: the sandbox is idle (`done_seq == seq`), so this side owns the region; each
            // channel holds `max_frames >= frames` samples.
            let dst = unsafe { core::slice::from_raw_parts_mut(link.region.channel(c), frames) };
            match (c < ctx.main.num_channels()).then(|| ctx.main.channel(c)) {
                Some(src) => dst.copy_from_slice(&src[..frames]),
                None => dst.fill(0.0),
            }
        }
        // Side inputs (sidechains) after the main channels.
        let side_in = layout.aux_in as usize;
        let mut i = 0usize;
        for (b, &n) in self.shared.aux_in.iter().enumerate() {
            let view = ctx.aux_inputs.get(b);
            for c in 0..n {
                if i >= side_in {
                    break;
                }
                // SAFETY: as above.
                let dst = unsafe {
                    core::slice::from_raw_parts_mut(
                        link.region.channel(layout.aux_in_channel(i)),
                        frames,
                    )
                };
                match view.and_then(|v| v.get_channel(c)) {
                    Some(src) if src.len() >= frames => dst.copy_from_slice(&src[..frames]),
                    _ => dst.fill(0.0),
                }
                i += 1;
            }
        }
        let capacity = layout.event_capacity as usize;
        let mut n = 0usize;
        // What overflowed the previous block comes first, so the plugin ends up on the last
        // value of every parameter even when one block carried more events than the area holds.
        let mut kept = 0;
        for i in 0..self.carry.len() {
            let (id, value) = self.carry[i];
            let event = hyperion_core::Event::new(
                0,
                hyperion_core::EventBody::Param {
                    id: ParamId(id),
                    value,
                },
            );
            match WireEvent::encode(&event) {
                Some(wire) if n < capacity => {
                    // SAFETY: `n < capacity`, inside the input event area owned by this side.
                    unsafe { link.region.events_in().add(n).write(wire) };
                    n += 1;
                }
                Some(_) => {
                    self.carry[kept] = (id, value);
                    kept += 1;
                }
                None => {}
            }
        }
        self.carry.truncate(kept);
        let mut dropped = 0u64;
        for event in ctx.events_in {
            if matches!(event.body, hyperion_core::EventBody::ProgramChange { .. }) {
                // The plug-in may read the new program's samples in this block (atomics only).
                self.shared.loads.open(self.seq);
            }
            if n == capacity {
                // Full: a parameter keeps its last value for the next block, everything else
                // is counted as dropped.
                dropped += 1;
                if let hyperion_core::EventBody::Param { id, value } = event.body {
                    if let Some(seen) = self.carry.iter_mut().find(|(i, _)| *i == id.0) {
                        seen.1 = value;
                    } else if self.carry.len() < self.carry.capacity() {
                        self.carry.push((id.0, value));
                    }
                }
                continue;
            }
            if let Some(wire) = WireEvent::encode(event) {
                // SAFETY: `n < capacity`, inside the input event area owned by this side.
                unsafe { link.region.events_in().add(n).write(wire) };
                n += 1;
            }
        }
        if dropped > 0 {
            self.shared.dropped.fetch_add(dropped, Ordering::Relaxed);
        }
        header
            .events_in
            .store(u32::try_from(n).unwrap_or(0), Ordering::Relaxed);
        // SAFETY: as above, the transport slot belongs to this side until `request_seq` is set.
        unsafe {
            link.region
                .transport()
                .write(WireTransport::encode(ctx.transport))
        };
        header.frames.store(ctx.frames, Ordering::Relaxed);
        self.seq += 1;
        header.request_seq.store(self.seq, Ordering::Release);
        #[cfg(feature = "sandbox-timing")]
        {
            self.submitted_at = HostTime::now().as_nanos();
        }
        link.request.set();
    }

    /// Side outputs of the answered block into the context (channels the plugin does not have
    /// are cleared).
    fn copy_aux_out(&self, link: &Link, ctx: &mut ProcessContext<'_, '_>) {
        let layout = link.region.layout();
        let frames = ctx.frames as usize;
        let side_out = layout.aux_out as usize;
        let mut i = 0usize;
        for (b, view) in ctx.aux_outputs.iter_mut().enumerate() {
            let n = self.shared.aux_out.get(b).copied().unwrap_or(0);
            for c in 0..view.num_channels() {
                let dst = &mut view.channel_mut(c)[..frames];
                if c < n && i + c < side_out {
                    // SAFETY: `done_seq == seq` hands the region back; the sandbox wrote `frames`
                    // samples.
                    let src = unsafe {
                        core::slice::from_raw_parts(
                            link.region.channel(layout.aux_out_channel(i + c)),
                            frames,
                        )
                    };
                    dst.copy_from_slice(src);
                } else {
                    dst.fill(0.0);
                }
            }
            i += n;
        }
    }

    /// Output events of the answered block, at their frame (clamped into this block).
    fn collect_events(&self, link: &Link, ctx: &mut ProcessContext<'_, '_>) {
        let header = link.region.header();
        let capacity = link.region.layout().event_capacity as usize;
        let last = ctx.frames.saturating_sub(1);
        let n = (header.events_out.load(Ordering::Relaxed) as usize).min(capacity);
        for i in 0..n {
            // SAFETY: `i < capacity`, written by the sandbox before `done_seq`.
            let wire = unsafe { link.region.events_out().add(i).read() };
            if let Some(mut event) = wire.decode() {
                event.frame = event.frame.min(last);
                let _ = ctx.events_out.push(event);
            }
        }
    }

    fn result(link: &Link) -> ProcessStatus {
        let header = link.region.header();
        status::decode(
            header.result.load(Ordering::Relaxed),
            header.tail.load(Ordering::Relaxed),
        )
    }

    /// `true` when a missed block plays its dry input rather than silence.
    fn dry_on_miss(&self) -> bool {
        self.shared.dry_fallback()
    }

    /// One block of [`SandboxLatency::OneBlock`]: collect the previous block's result (waiting
    /// until the deadline at most), submit this block without waiting, and play `latency`
    /// frames late from the FIFO.
    fn process_one_block(
        &mut self,
        link: &Link,
        ctx: &mut ProcessContext<'_, '_>,
        deadline: Option<u64>,
    ) -> ProcessStatus {
        let Some(mut one) = self.one_block.take() else {
            return ProcessStatus::Error;
        };
        let frames = ctx.frames as usize;
        let dry = self.dry_on_miss();
        let dead = self.shared.dead.load(Ordering::Acquire);
        let mut missed = false;
        match one.outstanding {
            Outstanding::InFlight(n) if !dead && self.wait(link, self.seq, deadline) => {
                let layout = link.region.layout();
                let main = layout.channels as usize;
                let side_out = layout.aux_out as usize;
                one.push(
                    n,
                    |c| {
                        let index = if c < main {
                            Some(c)
                        } else {
                            (c - main < side_out).then(|| layout.aux_out_channel(c - main))
                        };
                        index.map(|i| link.region.channel(i).cast_const())
                    },
                    dry.then_some((&mut self.declick, true)),
                );
                self.collect_events(link, ctx);
                one.status = Self::result(link);
            }
            Outstanding::InFlight(n) | Outstanding::Skipped(n) => {
                missed = true;
                let last_in = core::mem::take(&mut one.last_in);
                // Dry fallback for the main channels; side outputs are silent.
                one.push(
                    n,
                    |c| {
                        if dry {
                            last_in.get(c).map(|v| v.as_ptr())
                        } else {
                            None
                        }
                    },
                    dry.then_some((&mut self.declick, false)),
                );
                one.last_in = last_in;
            }
            Outstanding::None => {}
        }
        // Keep this block's input as its dry fallback (late by the plug-in's latency).
        for (c, keep) in one.last_in.iter_mut().enumerate() {
            let delayed = self.dry_delay.output(c, frames);
            let input = (c < ctx.main.num_channels()).then(|| ctx.main.channel(c));
            match delayed.or(input) {
                Some(src) => keep[..frames].copy_from_slice(&src[..frames]),
                None => keep[..frames].fill(0.0),
            }
        }
        if !dead && self.idle(link) {
            self.submit(link, ctx);
            one.outstanding = Outstanding::InFlight(frames);
        } else {
            missed = true;
            one.outstanding = Outstanding::Skipped(frames);
        }
        one.pop(&mut ctx.main, ctx.aux_outputs, frames);
        self.one_block = Some(one);
        if missed {
            self.shared.misses.fetch_add(1, Ordering::Relaxed);
            link.region
                .header()
                .overruns
                .fetch_add(1, Ordering::Relaxed);
            if dead {
                link.region
                    .header()
                    .status
                    .store(STATUS_DEAD, Ordering::Relaxed);
            }
            if dry {
                ProcessStatus::Continue
            } else {
                ProcessStatus::Error
            }
        } else {
            self.one_block
                .as_ref()
                .map_or(ProcessStatus::Continue, |o| o.status)
        }
    }
}

/// Controller half (main thread).
pub struct SandboxController {
    shared: Arc<Shared>,
    handler: Option<Box<dyn FnMut(HostEvent)>>,
    /// The last editor open's report ([`PluginController::last_editor_open`]).
    last_open: Option<crate::EditorOpenReport>,
    /// Every delivered event folded into notices, whichever handler is installed.
    notices: crate::ParamNotices,
    crash_reported: bool,
    /// Times an unanswered realtime block by the heartbeat that stands still during it.
    stall: HangClock,
    latency: u32,
    /// The parameter list read again after [`HostEvent::ParamsChanged`]; `None` while the list
    /// from opening the plugin is current.
    params: Option<Vec<ParamInfo>>,
    /// The last state the sandbox handed over or took (save, load, preset file): what
    /// [`PluginController::save_state`] answers once the sandbox process is gone, so a crashed
    /// slot keeps its last good state instead of losing it.
    last_state: Option<Vec<u8>>,
    /// [`PluginController::editor_wake`]: raised when an idle reply says the worker's instance
    /// raised its own flag.
    editor_wake: Arc<AtomicBool>,
    /// [`PluginController::host_edit_wake`] (CLAP and VST3 in the sandbox,
    /// [`Shared::queues_edits`]): raised when a host edit is sent or found still in flight.
    host_edit_wake: Arc<AtomicBool>,
    /// The number of the last background editor open ([`PluginController::begin_editor_open`]).
    last_open_id: u64,
    /// Delay rings for the processor's dry fallback, sized here when the latency changes.
    rings_out: spsc::Producer<Rings>,
    /// Rings the processor replaced, freed here.
    rings_back: spsc::Consumer<Rings>,
}

impl std::fmt::Debug for SandboxController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxController")
            .field("id", &self.shared.descriptor.id)
            .finish_non_exhaustive()
    }
}

impl SandboxController {
    fn new(
        shared: Arc<Shared>,
        rings_out: spsc::Producer<Rings>,
        rings_back: spsc::Consumer<Rings>,
    ) -> Self {
        Self {
            shared,
            handler: None,
            last_open: None,
            notices: crate::ParamNotices::default(),
            crash_reported: false,
            stall: HangClock::default(),
            latency: 0,
            params: None,
            last_state: None,
            editor_wake: Arc::new(AtomicBool::new(false)),
            host_edit_wake: Arc::new(AtomicBool::new(false)),
            last_open_id: 0,
            rings_out,
            rings_back,
        }
    }

    /// Sizes the dry fallback's delay rings for a new latency and sends them to the processor.
    fn resize_dry_delay(&mut self, latency: u32) {
        while self.rings_back.pop().is_some() {}
        if !self.shared.dry_fallback() {
            return;
        }
        let rings = vec![vec![0.0; latency as usize]; self.shared.channels as usize];
        // Full only if the processor has not run through several latency changes; the newest
        // set then waits for the next change (a prepare reads the latency anyway).
        let _ = self.rings_out.push(rings);
    }

    /// The poll answer for a background open that ended: its report becomes
    /// [`PluginController::last_editor_open`].
    fn finish_open(&mut self, settled: SettledEditorOpen) -> EditorOpenPoll {
        if settled.cancelled {
            return EditorOpenPoll::Cancelled;
        }
        let opened = match settled.result {
            Ok(Reply::Editor(info)) => Ok(info),
            Ok(_) => Err(crashed("unexpected reply to editor open")),
            Err(e) => Err(e),
        };
        let mut report = sandboxed_open_report(
            settled.total,
            settled.steps,
            opened.as_ref().map(|info| info.size),
        );
        report.visible_child = crate::editor_open::visible_child(ParentWindow::Win32 {
            hwnd: settled.parent,
        });
        self.last_open = Some(report);
        match opened {
            Ok(info) => EditorOpenPoll::Ready(Box::new(SandboxEditor {
                shared: Arc::clone(&self.shared),
                info,
            })),
            Err(e) => {
                self.shared.editor_parent.store(0, Ordering::Release);
                EditorOpenPoll::Failed(e)
            }
        }
    }

    /// Keeps `data` as the last good state (an empty state is not one).
    fn remember_state(&mut self, data: &[u8]) {
        if !data.is_empty() {
            self.last_state = Some(data.to_vec());
        }
    }

    /// The last good state, for a sandbox that is gone (`error` when there is none, or when the
    /// call failed for another reason).
    fn last_good_state(&self, error: PluginError) -> Result<PluginState, PluginError> {
        match &self.last_state {
            Some(data) if self.shared.dead.load(Ordering::Acquire) => Ok(PluginState {
                format: self.shared.descriptor.format,
                data: data.clone(),
            }),
            _ => Err(error),
        }
    }

    /// Blocks given up on since the instance was created.
    pub fn misses(&self) -> u64 {
        self.shared.misses.load(Ordering::Relaxed)
    }

    /// Kills the sandbox process (tests and benchmarks: simulates a crash from outside).
    pub fn kill_process(&self) {
        self.shared.kill(KillCause::Requested, None);
    }

    /// Process id of the sandbox.
    #[must_use]
    pub fn process_id(&self) -> u32 {
        self.shared.pid
    }

    /// CPU time (user + kernel) the sandbox process has used so far.
    pub fn cpu_time(&self) -> Option<Duration> {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::GetProcessTimes;
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: owned process handle and valid out-pointers.
        let ok = unsafe {
            GetProcessTimes(
                self.shared.process,
                &raw mut created,
                &raw mut exited,
                &raw mut kernel,
                &raw mut user,
            )
        };
        let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        (ok != 0).then(|| Duration::from_nanos((ticks(kernel) + ticks(user)) * 100))
    }

    fn emit(&mut self, event: HostEvent) {
        self.notices.observe(&event);
        if let Some(handler) = &mut self.handler {
            handler(event);
        }
    }

    /// Kills a sandbox whose realtime block has been pending past `hang_timeout`, or past the
    /// plug-in's load limit while it loads. The engine does not wait meanwhile: it plays the
    /// block's fallback and leaves the busy sandbox alone (`SandboxProcessor::exchange`).
    fn check_hang(&mut self) {
        let Some(link) = self.shared.link() else {
            return;
        };
        let header = link.region.header();
        let answered = header.done_seq.load(Ordering::Acquire);
        let pending = header.request_seq.load(Ordering::Acquire) != answered;
        let hanging = pending.then(|| header.heartbeat.load(Ordering::Relaxed));
        let loads = &self.shared.loads;
        if let Some(detail) = self.stall.look(
            Instant::now(),
            hanging,
            loads.is_open_for_blocks(answered),
            &loads.patience(self.shared.config.hang_timeout),
        ) {
            self.shared.kill(KillCause::BlockHang, Some(detail));
        }
    }
}

/// The report of a sandboxed editor open: the worker's step times (`None` when it sent none,
/// e.g. it died first), `total` as the application waited, the outcome. A failure the worker
/// did not charge to a step is the transport's.
fn sandboxed_open_report(
    total: Duration,
    steps: Option<EditorSteps>,
    outcome: Result<(u32, u32), &PluginError>,
) -> crate::EditorOpenReport {
    use crate::editor_open::OpenStep as Step;
    let steps = steps.unwrap_or(EditorSteps {
        create_us: 0,
        attach_us: 0,
        first_size_us: 0,
        failed: None,
    });
    crate::EditorOpenReport {
        create: Duration::from_micros(steps.create_us),
        attach: Duration::from_micros(steps.attach_us),
        first_size: Duration::from_micros(steps.first_size_us),
        total,
        size: outcome.as_ref().ok().copied(),
        sandboxed: true,
        visible_child: None,
        error: outcome.err().map(|e| {
            let step = steps.failed.map_or(Step::Transport, Step::from_code);
            (step, e.to_string())
        }),
    }
}

impl PluginController for SandboxController {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.shared.descriptor
    }

    fn params(&self) -> &[ParamInfo] {
        self.params.as_deref().unwrap_or(&self.shared.params)
    }

    fn mpe_profile(&self) -> crate::mpe::MpeProfile {
        self.shared.mpe.clone()
    }

    fn output_buses(&self) -> Vec<hyperion_core::BusInfo> {
        self.shared.outputs.clone()
    }

    fn param_value(&self, id: ParamId) -> f64 {
        // The mirror has one slot per parameter of the list the region was laid out for; a
        // parameter a later list added beyond that reads as its default.
        let params = self.params();
        let Some(index) = params.iter().position(|p| p.id == id) else {
            return 0.0;
        };
        self.shared
            .link()
            .and_then(|l| {
                l.region
                    .params()
                    .get(index)
                    .map(|v| f64::from_bits(v.load(Ordering::Relaxed)))
            })
            .unwrap_or(params[index].default_normalized)
    }

    fn format_param(&self, id: ParamId, normalized: f64) -> String {
        match self.shared.call(&Request::FormatParam(id, normalized)) {
            Ok(Reply::Text(text)) => text,
            _ => format!("{normalized:.3}"),
        }
    }

    fn parse_param(&self, id: ParamId, text: &str) -> Option<f64> {
        match self.shared.call(&Request::ParseParam(id, text.to_owned())) {
            Ok(Reply::Value(value)) => value,
            _ => None,
        }
    }

    /// Once the sandbox process is gone, answers with the last state it handed over or took
    /// (a crashed plug-in keeps its last known state, as in-process).
    fn save_state(&mut self) -> Result<PluginState, PluginError> {
        match self.shared.call(&Request::SaveState) {
            Ok(Reply::State(data)) => {
                self.remember_state(&data);
                Ok(PluginState {
                    format: self.shared.descriptor.format,
                    data,
                })
            }
            Ok(_) => self.last_good_state(crashed("unexpected reply to save")),
            Err(e) => self.last_good_state(e),
        }
    }

    fn load_state(&mut self, state: &PluginState) -> Result<(), PluginError> {
        if state.format != self.shared.descriptor.format {
            return Err(PluginError::InvalidState("format mismatch".to_owned()));
        }
        self.notices.mark_state_touched();
        self.shared.call(&Request::LoadState(state.data.clone()))?;
        self.remember_state(&state.data);
        Ok(())
    }

    fn load_state_checked(&mut self, state: &PluginState) -> Result<(), PluginError> {
        if state.format != self.shared.descriptor.format {
            return Err(PluginError::InvalidState("format mismatch".to_owned()));
        }
        self.notices.mark_state_touched();
        self.shared
            .call(&Request::LoadStateChecked(state.data.clone()))?;
        self.remember_state(&state.data);
        Ok(())
    }

    /// The file is read by the sandbox process (same machine, same user).
    fn load_preset_file(&mut self, path: &std::path::Path) -> Result<PluginState, PluginError> {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        self.notices.mark_state_touched();
        match self.shared.call(&Request::LoadPresetFile(path))? {
            Reply::State(data) => {
                self.remember_state(&data);
                Ok(PluginState {
                    format: self.shared.descriptor.format,
                    data,
                })
            }
            _ => Err(crashed("unexpected reply to preset load")),
        }
    }

    fn has_editor(&self) -> bool {
        self.shared.descriptor.has_editor
    }

    fn open_editor(&mut self, parent: ParentWindow) -> Result<Box<dyn PluginEditor>, PluginError> {
        self.open_editor_scaled(parent, 1.0)
    }

    /// Opens the editor in the sandbox process as a child of `parent` (Win32 only).
    fn open_editor_scaled(
        &mut self,
        parent: ParentWindow,
        scale: f64,
    ) -> Result<Box<dyn PluginEditor>, PluginError> {
        let ParentWindow::Win32 { hwnd } = parent else {
            return Err(PluginError::Unsupported);
        };
        let parent = u64::try_from(hwnd)
            .map_err(|_| PluginError::Rejected("bad parent window".to_owned()))?;
        // What the user does in the editor may not all reach the event stream.
        self.notices.mark_state_touched();
        // Watched from now on: the plugin may hang while it creates its window.
        self.shared.editor_parent.store(hwnd, Ordering::Release);
        // Many editors activate their window while it opens (`SetForegroundWindow`,
        // `SetActiveWindow` on the root). From the sandbox process Windows refuses that while
        // the application is in front, and the editor's root can end up behind the application
        // instead of in front of it. The application is the foreground process here (the user
        // just asked for the editor), so it may pass that right on to the sandbox process.
        if !self.shared.config.unattended {
            allow_foreground(self.shared.pid);
        }
        let began = Instant::now();
        let open = Request::EditorOpen { parent, scale };
        let opened = match self
            .shared
            .call_within(&open, self.shared.config.editor_open_timeout)
        {
            Ok(Reply::Editor(info)) => Ok(info),
            Ok(_) => Err(crashed("unexpected reply to editor open")),
            Err(e) => Err(e),
        };
        let mut report = sandboxed_open_report(
            began.elapsed(),
            self.shared.take_editor_steps(),
            opened.as_ref().map(|info| info.size),
        );
        report.visible_child = crate::editor_open::visible_child(ParentWindow::Win32 { hwnd });
        self.last_open = Some(report);
        if opened.is_err() {
            self.shared.editor_parent.store(0, Ordering::Release);
        }
        let info = opened?;
        Ok(Box::new(SandboxEditor {
            shared: Arc::clone(&self.shared),
            info,
        }))
    }

    /// Sends the open to the sandbox process and returns at once; the application keeps
    /// drawing while the plug-in builds its window. Its time limit is
    /// [`SandboxConfig::editor_open_timeout`].
    fn begin_editor_open(
        &mut self,
        parent: ParentWindow,
        scale: f64,
    ) -> Result<EditorOpenTicket, PluginError> {
        let ParentWindow::Win32 { hwnd } = parent else {
            return Err(PluginError::Unsupported);
        };
        let wire_parent = u64::try_from(hwnd)
            .map_err(|_| PluginError::Rejected("bad parent window".to_owned()))?;
        if self.shared.dead.load(Ordering::Acquire) {
            return Err(crashed("sandbox process is gone"));
        }
        if IN_CALL.get() {
            return Err(PluginError::InvalidState(
                "editor open from a window message dispatched during a sandbox call".to_owned(),
            ));
        }
        // What the user does in the editor may not all reach the event stream.
        self.notices.mark_state_touched();
        let mut control = self.shared.control();
        let control = control
            .as_mut()
            .ok_or_else(|| crashed("sandbox instance is closed"))?;
        if control.pending_open.is_some() {
            return Err(PluginError::InvalidState(
                "another editor open is still running".to_owned(),
            ));
        }
        // An earlier open whose ticket was dropped unpolled: close its editor.
        if let Some(stale) = control.settled_open.take()
            && !stale.cancelled
            && matches!(stale.result, Ok(Reply::Editor(_)))
        {
            let _ = control.call(
                &Request::EditorClose,
                self.shared.loads.extend(self.shared.config.call_timeout),
                &self.shared.dead,
                &|| None,
            );
        }
        // Watched from now on: the plugin may hang while it creates its window.
        self.shared.editor_parent.store(hwnd, Ordering::Release);
        // As in `open_editor_scaled`.
        if !self.shared.config.unattended {
            allow_foreground(self.shared.pid);
        }
        let wait = match control.send(
            &Request::EditorOpen {
                parent: wire_parent,
                scale,
            },
            self.shared
                .loads
                .extend(self.shared.config.editor_open_timeout),
            &self.shared.dead,
        ) {
            Ok(wait) => wait,
            Err(e) => {
                self.shared.editor_parent.store(0, Ordering::Release);
                return Err(e);
            }
        };
        self.last_open_id += 1;
        control.pending_open = Some(PendingEditorOpen {
            id: self.last_open_id,
            parent: hwnd,
            wait,
        });
        Ok(EditorOpenTicket::pending(self.last_open_id))
    }

    fn poll_editor_open(&mut self, ticket: &mut EditorOpenTicket) -> EditorOpenPoll {
        if let Some(done) = ticket.take_finished() {
            return done;
        }
        let Some(id) = ticket.pending_id() else {
            return EditorOpenPoll::Pending;
        };
        // Still running: one look without waiting (a call further up this thread holds the
        // control lock while it dispatches window messages: look next time).
        if self.shared.drive_open() {
            return EditorOpenPoll::Pending;
        }
        let settled = {
            let mut control = self.shared.control();
            match control.as_mut().map(|c| c.settled_open.take()) {
                Some(Some(settled)) if settled.id == id => Some(settled),
                Some(other) => {
                    if let Some(control) = control.as_mut() {
                        control.settled_open = other;
                    }
                    None
                }
                None => None,
            }
        };
        let poll = match settled {
            Some(settled) => self.finish_open(settled),
            None => EditorOpenPoll::Failed(PluginError::InvalidState(format!(
                "no editor open {id} on this instance"
            ))),
        };
        ticket.settle(poll)
    }

    fn cancel_editor_open(&mut self, ticket: &mut EditorOpenTicket) {
        match ticket.pending_id() {
            // Seen when the open ends: its editor is closed then.
            Some(id) => self.shared.cancelled_open.store(id, Ordering::Release),
            None => ticket.cancel_finished(),
        }
    }

    fn last_editor_open(&self) -> Option<crate::EditorOpenReport> {
        self.last_open.clone()
    }

    fn set_host_event_handler(&mut self, handler: Box<dyn FnMut(HostEvent)>) {
        self.handler = Some(handler);
    }

    fn drain_param_notices(&mut self, f: &mut dyn FnMut(crate::ParamNotice)) {
        self.notices.drain(f);
    }

    fn take_restart_request(&mut self) -> bool {
        self.notices.take_restart_request()
    }

    fn take_params_changed(&mut self) -> bool {
        self.notices.take_params_changed()
    }

    fn take_state_touched(&mut self) -> bool {
        // The worker's events reach this side only with an idle: while its editor is open the
        // user may be changing it right now, so it counts as touched.
        let editor_open = self.shared.editor_parent.load(Ordering::Acquire) != 0;
        self.notices.take_state_touched() || editor_open
    }

    fn idle(&mut self) {
        self.check_hang();
        // A background editor open keeps the sandbox's window thread busy: that is no hung
        // editor, and an idle request would wait for the open; look at it instead.
        let opening = self.shared.drive_open();
        if !opening
            && !self.shared.dead.load(Ordering::Acquire)
            && !self.shared.in_idle()
            && let Some(detail) = self.shared.editor_hang()
        {
            self.shared.drop_hung_editor(detail);
        }
        if self.shared.dead.load(Ordering::Acquire) {
            if !self.crash_reported {
                self.crash_reported = true;
                if let Some(link) = self.shared.link() {
                    link.region
                        .header()
                        .status
                        .store(STATUS_DEAD, Ordering::Relaxed);
                }
                self.emit(HostEvent::Crashed { restartable: true });
            }
            return;
        }
        if opening {
            return;
        }
        if let Some(Reply::Events(events, latency, wake)) = self.shared.idle_reply() {
            if wake {
                self.editor_wake.store(true, Ordering::Relaxed);
                // An editor edit there waits in the same queue as a host edit: a slot the
                // engine left out runs a block for it (`has_pending_input`).
                if self.shared.queues_edits() {
                    self.shared.note_host_edit();
                }
            }
            for event in events {
                if event == HostEvent::ParamsChanged
                    && let Ok(Reply::Params(params)) = self.shared.call(&Request::Params)
                {
                    self.params = Some(params);
                }
                self.emit(event);
            }
            let latency = latency.min(MAX_LATENCY);
            if latency != self.latency {
                self.latency = latency;
                self.resize_dry_delay(latency);
                self.emit(HostEvent::LatencyChanged);
            }
        }
    }

    fn set_param_value(&mut self, id: ParamId, normalized: f64) -> Result<(), PluginError> {
        self.notices.mark_state_touched();
        self.shared.call(&Request::SetParam(id, normalized))?;
        if self.shared.queues_edits() {
            // The plug-in in the sandbox takes it in the next block it runs: a resting engine
            // runs one (`host_edit_wake`), a slot it left out too (`has_pending_input`).
            self.shared.note_host_edit();
            self.host_edit_wake.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    fn set_bypassed(&mut self, bypassed: bool) -> Result<(), PluginError> {
        // The plug-in's own bypass parameter, as in process.
        let id = self
            .params()
            .iter()
            .find(|p| p.flags.contains(hyperion_core::ParamFlags::BYPASS))
            .map(|p| p.id)
            .ok_or(PluginError::Unsupported)?;
        self.set_param_value(id, if bypassed { 1.0 } else { 0.0 })
    }

    fn programs(&self) -> Vec<String> {
        match self.shared.call(&Request::Programs) {
            Ok(Reply::Programs(names, _)) => names,
            _ => Vec::new(),
        }
    }

    fn current_program(&self) -> Option<usize> {
        match self.shared.call(&Request::Programs) {
            Ok(Reply::Programs(_, current)) => current.and_then(|c| usize::try_from(c).ok()),
            _ => None,
        }
    }

    fn set_program(&mut self, index: usize) -> Result<PluginState, PluginError> {
        let index = u32::try_from(index)
            .map_err(|_| PluginError::Rejected(format!("no program {index}")))?;
        self.notices.mark_state_touched();
        match self.shared.call(&Request::SetProgram(index))? {
            Reply::State(data) => Ok(PluginState {
                format: self.shared.descriptor.format,
                data,
            }),
            _ => Err(crashed("unexpected reply to set program")),
        }
    }

    fn latency_frames(&self) -> u32 {
        self.shared
            .link()
            .map_or(0, |l| l.region.header().latency.load(Ordering::Relaxed))
    }

    fn is_crashed(&self) -> bool {
        self.shared.dead.load(Ordering::Acquire)
    }

    fn request_reset(&mut self) {
        self.shared.reset_requested.store(true, Ordering::Release);
    }

    fn dropped_event_count(&self) -> u64 {
        let inside = self
            .shared
            .link()
            .map_or(0, |l| l.region.header().dropped.load(Ordering::Relaxed));
        self.shared.dropped.load(Ordering::Relaxed) + inside
    }

    fn editor_wake(&self) -> Option<Arc<AtomicBool>> {
        Some(Arc::clone(&self.editor_wake))
    }

    fn host_edit_wake(&self) -> Option<Arc<AtomicBool>> {
        self.shared
            .queues_edits()
            .then(|| Arc::clone(&self.host_edit_wake))
    }

    /// Asks the sandbox (one call): its plug-in's own check, which also hands edits waiting
    /// for room to the queue. While edits are in flight the flags are raised again so a
    /// resting engine, and a slot it left out, run the block that delivers them.
    fn host_edits_in_flight(&mut self) -> bool {
        if !self.shared.queues_edits() || self.shared.dead.load(Ordering::Acquire) {
            return false;
        }
        let in_flight = matches!(
            self.shared.call(&Request::HostEditsInFlight),
            Ok(Reply::Handled(true))
        );
        if in_flight {
            self.shared.note_host_edit();
            self.host_edit_wake.store(true, Ordering::Relaxed);
        }
        in_flight
    }

    fn host_process_memory_bytes(&self) -> Option<u64> {
        if self.is_crashed() {
            return None;
        }
        crate::memory::platform::private_bytes_of(self.shared.process)
    }

    fn poison(&mut self) {
        self.shared.kill(KillCause::Requested, None);
    }
}

/// Editor of a sandboxed instance: a window of the sandbox process inside the application's
/// container. Sizes are cached from the last reply; dropping it closes the editor.
pub struct SandboxEditor {
    shared: Arc<Shared>,
    info: EditorInfo,
}

impl std::fmt::Debug for SandboxEditor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxEditor")
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl SandboxEditor {
    fn update(&mut self, request: &Request) {
        if let Ok(Reply::Editor(info)) = self.shared.call(request) {
            self.info = info;
        }
    }
}

impl PluginEditor for SandboxEditor {
    fn size(&self) -> (u32, u32) {
        self.info.size
    }

    fn can_resize(&self) -> bool {
        self.info.can_resize
    }

    fn set_size(&mut self, width: u32, height: u32) -> (u32, u32) {
        if self.info.can_resize {
            self.update(&Request::EditorSetSize(width, height));
        }
        self.info.size
    }

    fn set_scale(&mut self, scale: f64) {
        self.update(&Request::EditorSetScale(scale));
    }

    fn native_size(&self) -> (u32, u32) {
        self.info.native_size
    }

    fn set_focus(&mut self, focused: bool) {
        let _ = self.shared.call(&Request::EditorSetFocus(focused));
    }

    fn offer_key(&mut self, key: OfferedKey) -> KeyAnswer {
        match self.shared.call(&Request::EditorKey(key)) {
            Ok(Reply::Key(answer)) => answer,
            _ => KeyAnswer::Unsupported,
        }
    }

    fn wheel(&mut self, distance: f32) -> bool {
        matches!(
            self.shared.call(&Request::EditorWheel(distance)),
            Ok(Reply::Handled(true))
        )
    }
}

impl Drop for SandboxEditor {
    fn drop(&mut self) {
        let _ = self.shared.call(&Request::EditorClose);
        self.shared.editor_parent.store(0, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_timeout_reads_in_whole_seconds_or_milliseconds() {
        assert_eq!(describe_duration(Duration::from_secs(60)), "60 s");
        assert_eq!(describe_duration(Duration::from_millis(1500)), "1500 ms");
    }

    fn step(name: &str, received_s: u64) -> OpenStep {
        OpenStep {
            name: name.to_owned(),
            at: Duration::from_secs(received_s),
            received: Duration::from_secs(received_s),
        }
    }

    #[test]
    fn the_open_deadline_extends_only_inside_module_entry_code() {
        let (timeout, ceiling) = (Duration::from_secs(60), Duration::from_secs(600));
        let secs = Duration::from_secs;
        // A silent sandbox: the plain timeout.
        assert_eq!(open_limit(timeout, ceiling, &[], secs(59)), timeout);
        // Work outside entry code does not extend it.
        let busy = [
            step("worker instantiate class", 0),
            step("component create", 1),
        ];
        assert_eq!(open_limit(timeout, ceiling, &busy, secs(70)), timeout);
        // Still inside the init function after 100 s: 60 s plus those 100 s.
        let init = [step("module LoadLibrary", 0), step("module InitDll", 1)];
        assert_eq!(open_limit(timeout, ceiling, &init, secs(101)), secs(161));
        // The init ended at 120 s: the budget stops growing, the rest must fit in it.
        let after = [
            step("module LoadLibrary", 0),
            step("module InitDll", 1),
            step("module GetPluginFactory", 120),
            step("component create", 121),
        ];
        assert_eq!(open_limit(timeout, ceiling, &after, secs(150)), secs(181));
        assert_eq!(open_limit(timeout, ceiling, &after, secs(500)), secs(181));
        // An entry function that never returns still ends at the ceiling.
        assert_eq!(open_limit(timeout, ceiling, &init, secs(5000)), ceiling);
        // A ceiling under the timeout never shortens the timeout.
        assert_eq!(open_limit(timeout, secs(10), &init, secs(30)), timeout);
    }

    /// A call sent behind the unanswered idle of a loading plug-in, after the load window
    /// closed, ends with the idle's limit, not with its own short one; its own time starts
    /// with the idle's answer.
    #[test]
    fn a_call_behind_a_loading_idle_waits_as_long_as_the_idle_may() {
        let secs = Duration::from_secs;
        let sent = Instant::now();
        let wait = |after: u64, limit: Limit| CallWait {
            began: sent + secs(after),
            since: sent + secs(after),
            limit,
            taken: false,
            dumped: true,
            hung_checked: sent,
        };
        let long = |s: u64| Limit {
            time: secs(s),
            loading: true,
        };
        let ceiling = secs(180);
        let idle = wait(0, long(90));
        // Sent 35 s into the idle with 10 s of its own: until the idle's 90 s, not 45 s.
        let call = wait(35, Limit::plain(secs(10)));
        assert_eq!(call.due(Some(&idle), ceiling), (sent, long(90)));
        // Its own 60 s end after the idle's limit: they hold, but not beyond the ceiling.
        let open = |after| wait(after, Limit::plain(secs(60)));
        assert_eq!(open(85).due(Some(&idle), ceiling), (sent, long(145)));
        assert_eq!(open(85).due(Some(&idle), secs(120)), (sent, long(120)));
        // A ceiling below the idle's limit does not cut the idle's limit.
        assert_eq!(open(85).due(Some(&idle), secs(20)), (sent, long(90)));
        // The idle answered at 80 s: the plain time, from then on.
        let mut call = call;
        call.since = sent + secs(80);
        let own = (sent + secs(80), Limit::plain(secs(10)));
        assert_eq!(call.due(None, ceiling), own);
        // An idle that is not loading (a close waits for none) changes nothing.
        let idle = wait(0, Limit::plain(secs(90)));
        assert_eq!(call.due(Some(&idle), ceiling), own);
    }

    /// The time a plug-in's own dialog is up extends a call's limit, from the last look
    /// that saw none, up to the open ceiling; looks without a window add nothing.
    #[test]
    fn a_dialog_of_the_plug_in_extends_the_call_limit_while_it_is_up() {
        let secs = Duration::from_secs;
        let began = Instant::now();
        let at = |s: u64| began + secs(s);
        let mut clock = DialogClock::new();
        assert!(clock.due(at(0)));
        clock.note(false, at(1), began);
        assert!(!clock.due(at(1)));
        assert_eq!(clock.up_for(at(1)), Duration::ZERO);
        // Seen at 2 s: counted from the look at 1 s that saw none.
        clock.note(true, at(2), began);
        assert_eq!(clock.up_for(at(5)), secs(4));
        // Gone at 6 s: 5 s in all, and no more after.
        clock.note(false, at(6), began);
        assert_eq!(clock.up_for(at(30)), secs(5));
        // A second dialog adds its own time.
        clock.note(true, at(31), began);
        assert_eq!(clock.up_for(at(32)), secs(5 + 26));
        // Seen at the very first look: counted from the start of the call.
        let mut first = DialogClock::new();
        first.note(true, at(1), began);
        assert_eq!(first.up_for(at(1)), secs(1));

        let timeout = secs(60);
        assert_eq!(dialog_limit(timeout, Duration::ZERO), timeout);
        assert_eq!(dialog_limit(timeout, secs(100)), secs(160));
        assert_eq!(dialog_limit(timeout, secs(10_000)), OPEN_CEILING);
        // A limit above the ceiling (an open's own ceiling) is never shortened.
        assert_eq!(dialog_limit(secs(900), secs(5)), secs(900));
    }

    /// A process without windows shows none; a visible top-level window of this process is
    /// found.
    #[test]
    fn a_visible_top_level_window_of_the_process_is_its_own_window() {
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, SW_SHOWNA, ShowWindow, WS_POPUP,
        };
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "ping -n 3 127.0.0.1 >NUL"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("cmd starts");
        assert!(!shows_own_window(child.id()));
        let _ = child.kill();
        let _ = child.wait();
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        // SAFETY: a hidden top-level window of the system `STATIC` class on this thread.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                core::ptr::null(),
                WS_POPUP,
                0,
                0,
                50,
                50,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                GetModuleHandleW(core::ptr::null()),
                core::ptr::null(),
            )
        };
        assert!(!hwnd.is_null());
        // SAFETY: our window, on its thread.
        unsafe { ShowWindow(hwnd, SW_SHOWNA) };
        assert!(shows_own_window(std::process::id()));
        // SAFETY: as above.
        unsafe { DestroyWindow(hwnd) };
    }

    fn run(d: &mut Declick, wet: bool, value: f32, frames: usize, out: &mut Vec<f32>) {
        d.begin(wet);
        for i in 0..frames {
            out.push(d.apply(0, i, value));
        }
        d.end(frames);
    }

    fn max_step(out: &[f32]) -> f32 {
        out.windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max)
    }

    #[test]
    #[allow(
        clippy::float_cmp,
        clippy::cast_precision_loss,
        reason = "exact ramp ends"
    )]
    fn declick_ramps_every_switch() {
        let mut d = Declick::new(1);
        let mut out = Vec::new();
        // Wet 0.5, dry 1.0 for longer than a ramp, wet again: two ramps of 0.5.
        run(&mut d, true, 0.5, 64, &mut out);
        assert_eq!(out[0], 0.5, "no ramp at the start");
        run(&mut d, false, 1.0, 64, &mut out);
        run(&mut d, false, 1.0, 64, &mut out);
        assert_eq!(out[64 + 95], 1.0, "ramp done after DECLICK_FRAMES");
        run(&mut d, true, 0.5, 200, &mut out);
        assert_eq!(*out.last().unwrap(), 0.5);
        let ramp = 0.5 / DECLICK_FRAMES as f32;
        assert!((max_step(&out) - ramp).abs() < 1e-6, "{}", max_step(&out));

        // A switch back in the middle of a ramp starts from what was played.
        let mut out = Vec::new();
        run(&mut d, false, 1.0, 32, &mut out);
        run(&mut d, true, 0.5, 200, &mut out);
        assert!(max_step(&out) <= ramp + 1e-6);
        assert_eq!(*out.last().unwrap(), 0.5);

        // Reset forgets the previous source.
        d.reset();
        let mut out = Vec::new();
        run(&mut d, false, 1.0, 4, &mut out);
        assert_eq!(out, [1.0; 4]);
        // Unknown channels pass through.
        assert_eq!(d.apply(3, 0, 0.25), 0.25);
    }
}
