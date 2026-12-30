//! Real-time thread promotion.
//!
//! [`promote_current_thread`] raises the calling thread to the platform's audio scheduling class:
//! * Windows: MMCSS task "Pro Audio" (`AvSetMmThreadCharacteristicsW`) at `AVRT_PRIORITY_CRITICAL`
//!   (same as the legacy engine), optional joining of an existing MMCSS task so the callback and
//!   the worker pool share one task, and opting the thread out of power throttling (EcoQoS).
//! * macOS / iOS: Mach time-constraint policy for audio threads (an IOProc thread that already
//!   has one is adopted, not changed), QoS user-interactive for streaming threads.
//!   [`promote_current_thread_in`] also joins the device's workgroup.
//! * Linux: the [`sched_plan::linux_plan`] ladder: adopt an existing RT policy, else
//!   `SCHED_FIFO | SCHED_RESET_ON_FORK`, else rtkit, else a nice raise.
//!
//! [`sched_plan::linux_plan`]: crate::sched_plan::linux_plan
//!
//! Promotion makes system calls: do it once when an RT thread starts (or on the first callback of
//! a driver-owned thread), never per block. [`Promotion`] reverts on drop and must be dropped on
//! the thread that created it.
//!
//! [`set_current_thread_priority`] is the ordinary (non-RT) counterpart for service threads
//! (recording writer, log, analysis): one [`ThreadPriority`] level, no revert.
//!
//! [`configure_process_for_audio`] applies the process-wide settings (power throttling and timer
//! resolution opt-outs, Windows 11) once at engine start.
//!
//! [`set_start_hook`] registers work every real-time thread does once when it starts, before
//! its first period (the plug-in host's crash-shield preparation). [`promote_current_thread`],
//! [`promote_current_thread_in`] and [`run_start_hook`] run it, at most once per thread.

use core::cell::Cell;
use core::fmt;
use core::marker::PhantomData;
use core::time::Duration;
use std::sync::OnceLock;

pub use crate::sched_plan::{PromotionClass, RtClass};
pub use priority::{
    PriorityError, ThreadPriority, current_thread_priority_level, set_current_thread_priority,
};
pub use workgroup::AudioWorkgroup;

mod priority;
mod workgroup;

/// MMCSS task (Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MmcssTask {
    /// "Pro Audio": highest scheduling category; for audio callbacks and graph workers.
    #[default]
    ProAudio,
    /// "Audio": for less critical audio work (e.g. disk streaming with deadlines).
    Audio,
}

/// Priority inside the MMCSS task (Windows `AvSetMmThreadPriority`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MmcssPriority {
    /// `AVRT_PRIORITY_LOW`.
    Low,
    /// `AVRT_PRIORITY_NORMAL`.
    Normal,
    /// `AVRT_PRIORITY_HIGH`.
    High,
    /// `AVRT_PRIORITY_CRITICAL` (legacy engine default).
    #[default]
    Critical,
}

/// How to promote a thread. `Default` is right for audio callbacks and graph workers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromoteOptions {
    /// Windows: MMCSS task to register with. Also selects the platform-neutral class on every
    /// platform ([`PromoteOptions::class`]): `ProAudio` → [`RtClass::Audio`], `Audio` →
    /// [`RtClass::Streaming`].
    pub mmcss_task: MmcssTask,
    /// Windows: priority inside the task.
    pub mmcss_priority: MmcssPriority,
    /// Windows: join the MMCSS task of another thread ([`Promotion::mmcss_task_index`]) instead
    /// of creating a new task, so a callback and its workers are scheduled as one group.
    pub mmcss_task_index: Option<u32>,
    /// Opt the thread out of power throttling (EcoQoS / efficiency cores) where supported.
    pub disable_power_throttling: bool,
    /// Expected callback period (macOS time-constraint policy). Ignored on Windows.
    pub period: Option<Duration>,
    /// Linux `SCHED_FIFO` priority (1–99). Ignored elsewhere.
    pub fifo_priority: u8,
}

impl Default for PromoteOptions {
    fn default() -> Self {
        Self {
            mmcss_task: MmcssTask::ProAudio,
            mmcss_priority: MmcssPriority::Critical,
            mmcss_task_index: None,
            disable_power_throttling: true,
            period: None,
            fifo_priority: 80,
        }
    }
}

impl PromoteOptions {
    /// Platform-neutral scheduling class asked for, derived from [`mmcss_task`](Self::mmcss_task).
    pub fn class(&self) -> RtClass {
        match self.mmcss_task {
            MmcssTask::ProAudio => RtClass::Audio,
            MmcssTask::Audio => RtClass::Streaming,
        }
    }
}

/// What a promotion achieved, read back from the OS (for telemetry and logs). Read-only outside
/// this crate (fields are added as platforms are filled in).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct PromotionReport {
    /// Scheduling class achieved; [`PromotionClass::is_realtime`] tells RT from a nice-only
    /// fallback.
    pub class: PromotionClass,
    /// The thread already had RT scheduling from its owner (CoreAudio IOProc, JACK, PipeWire);
    /// it was kept and is not reverted.
    pub adopted: bool,
    /// macOS: the thread joined the audio workgroup it was given.
    pub workgroup_joined: bool,
    /// Windows: MMCSS task index (pass to other threads to join the same task).
    pub mmcss_task_index: Option<u32>,
    /// `true` when the MMCSS priority call succeeded.
    pub mmcss_priority_set: bool,
    /// `true` when the power-throttling opt-out succeeded.
    pub power_throttling_disabled: bool,
    /// OS scheduling priority after promotion: Windows dynamic priority 0–31 (MMCSS "Pro Audio"
    /// threads run in the real-time range 16–31); Linux `SCHED_FIFO`/`SCHED_RR` priority (`None`
    /// under normal scheduling); Apple `pthread_getschedparam` priority. `None` when it could not
    /// be read.
    pub os_priority: Option<i32>,
}

/// Why a promotion failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromoteError {
    /// No promotion mechanism on this platform (anything but Windows, Apple and Linux; Miri).
    Unsupported,
    /// An OS call failed.
    Os {
        /// Failing call.
        call: &'static str,
        /// OS error code (`GetLastError` / `errno`).
        code: i32,
    },
}

impl fmt::Display for PromoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => {
                f.write_str("RT thread promotion is not supported on this platform")
            }
            Self::Os { call, code } => write!(f, "{call} failed (OS error {code})"),
        }
    }
}

impl std::error::Error for PromoteError {}

/// An active promotion of the current thread. Reverts on drop (on the same thread: not `Send`).
pub struct Promotion {
    report: PromotionReport,
    restore: imp::Restore,
    _not_send: PhantomData<*const ()>,
}

impl Promotion {
    /// What the promotion achieved.
    pub fn report(&self) -> &PromotionReport {
        &self.report
    }

    /// Windows: MMCSS task index to pass in [`PromoteOptions::mmcss_task_index`] for threads that
    /// should join this thread's task.
    pub fn mmcss_task_index(&self) -> Option<u32> {
        self.report.mmcss_task_index
    }
}

impl fmt::Debug for Promotion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Promotion")
            .field("report", &self.report)
            .finish()
    }
}

impl Drop for Promotion {
    fn drop(&mut self) {
        imp::revert(&mut self.restore);
    }
}

/// The work [`set_start_hook`] registered.
static START_HOOK: OnceLock<fn()> = OnceLock::new();

thread_local! {
    /// The start hook ran on this thread.
    static STARTED: Cell<bool> = const { Cell::new(false) };
}

/// Registers `hook`, the work every real-time thread (audio device threads, graph worker
/// threads, [`spawn_rt`] threads) does once when it starts, before its first period: the
/// application's plug-in host installs its crash-shield preparation here, which this crate
/// cannot name. Once per process: `false` when a hook is registered already (it stays). Threads
/// that started before the hook was registered run it at their next promotion, if any.
///
/// `hook` runs outside the real-time scope (it may allocate and make system calls) and only
/// once per thread, never on the per-block path.
pub fn set_start_hook(hook: fn()) -> bool {
    START_HOOK.set(hook).is_ok()
}

/// Runs the hook of [`set_start_hook`] on the calling thread unless it ran there already (or
/// none is registered). Not real-time safe the first time on a thread (the hook allocates and
/// makes system calls); call it when a real-time thread starts, before its loop. The promotion
/// functions call it, so threads that promote need not. Afterwards it only reads a thread-local
/// flag.
pub fn run_start_hook() {
    let Some(hook) = START_HOOK.get() else {
        return;
    };
    if STARTED.with(|started| started.replace(true)) {
        return;
    }
    hook();
}

/// `true` when the hook of [`set_start_hook`] ran on the calling thread. Real-time safe (a
/// thread-local read).
#[must_use]
pub fn start_hook_ran() -> bool {
    STARTED.with(Cell::get)
}

/// Promotes the calling thread to RT scheduling. Makes system calls: call once per thread, off
/// the per-block path. Runs the start hook ([`run_start_hook`]) first.
pub fn promote_current_thread(options: &PromoteOptions) -> Result<Promotion, PromoteError> {
    run_start_hook();
    imp::promote(options, None)
}

/// [`promote_current_thread`] plus, for the audio class on Apple, joining `workgroup` (the audio
/// device's IO workgroup). A failed join keeps the promotion: check
/// [`PromotionReport::workgroup_joined`]. `workgroup` is ignored on other targets.
pub fn promote_current_thread_in(
    options: &PromoteOptions,
    workgroup: Option<&AudioWorkgroup>,
) -> Result<Promotion, PromoteError> {
    run_start_hook();
    imp::promote(options, workgroup)
}

/// The calling thread's current OS scheduling priority (see [`PromotionReport::os_priority`]).
pub fn current_thread_priority() -> Option<i32> {
    imp::current_priority()
}

/// Process-wide settings for an audio application, applied once at start-up: opt the process out
/// of power throttling (EcoQoS) and keep high timer resolution while minimised/occluded
/// (Windows 11). No-op elsewhere. Returns `Ok` when there is nothing to do on this platform.
pub fn configure_process_for_audio() -> Result<(), PromoteError> {
    imp::configure_process()
}

/// Spawns a named thread that promotes itself, enables FTZ/DAZ ([`DenormalGuard`]) for its whole
/// life and then runs `f` with the promotion result. A failed promotion does not stop the thread:
/// `f` decides (and should report it).
///
/// [`DenormalGuard`]: crate::denormal::DenormalGuard
pub fn spawn_rt<F, T>(
    name: &str,
    options: PromoteOptions,
    f: F,
) -> std::io::Result<std::thread::JoinHandle<T>>
where
    F: FnOnce(Result<&Promotion, PromoteError>) -> T + Send + 'static,
    T: Send + 'static,
{
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let _ftz = crate::denormal::DenormalGuard::new();
            match promote_current_thread(&options) {
                Ok(promotion) => f(Ok(&promotion)),
                Err(e) => f(Err(e)),
            }
        })
}

/// Threads whose owner stopped waiting for them because they are stuck in a native call (a
/// driver or shell that does not answer; real-time rules, non-RT threads). The handle is kept
/// rather than dropped, and [`join_ended`](Self::join_ended) joins every kept thread that has since
/// returned; the owner calls it on its next use and when it goes away. Not real-time safe
/// (locks).
#[derive(Debug, Default)]
pub struct LateJoins(std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>);

impl LateJoins {
    /// An empty list, usable in a `static`.
    pub const fn new() -> Self {
        Self(std::sync::Mutex::new(Vec::new()))
    }

    /// Keeps `handle` until its thread returns.
    pub fn keep(&self, handle: std::thread::JoinHandle<()>) {
        self.lock().push(handle);
    }

    /// Joins the kept threads that have returned; returns how many are still running.
    pub fn join_ended(&self) -> usize {
        let ended: Vec<_> = {
            let mut kept = self.lock();
            let (ended, running) = kept
                .drain(..)
                .partition::<Vec<_>, _>(std::thread::JoinHandle::is_finished);
            *kept = running;
            ended
        };
        for handle in ended {
            let _ = handle.join();
        }
        self.lock().len()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<std::thread::JoinHandle<()>>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(all(windows, not(miri)))]
mod imp {
    use super::{
        AudioWorkgroup, MmcssPriority, MmcssTask, PromoteError, PromoteOptions, Promotion,
        PromotionClass, PromotionReport,
    };
    use core::ffi::c_void;
    use core::marker::PhantomData;
    use windows_sys::Wdk::System::Threading::{NtQueryInformationThread, ThreadBasicInformation};
    use windows_sys::Win32::Foundation::{GetLastError, HANDLE};
    use windows_sys::Win32::System::Threading::{
        AVRT_PRIORITY_CRITICAL, AVRT_PRIORITY_HIGH, AVRT_PRIORITY_LOW, AVRT_PRIORITY_NORMAL,
        AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, AvSetMmThreadPriority,
        GetCurrentProcess, GetCurrentThread, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
        SetThreadInformation, THREAD_POWER_THROTTLING_CURRENT_VERSION,
        THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
        ThreadPowerThrottling,
    };

    /// NUL-terminated UTF-16 of an ASCII literal, built at compile time (no allocation at
    /// promotion time: promotion may happen on a driver's callback thread).
    const fn wide<const N: usize>(s: &str) -> [u16; N] {
        let bytes = s.as_bytes();
        let mut out = [0u16; N];
        let mut i = 0;
        while i < bytes.len() {
            out[i] = bytes[i] as u16;
            i += 1;
        }
        out
    }

    /// Size of an OS information struct as the `u32` the APIs take.
    #[allow(clippy::cast_possible_truncation)] // these structs are a few dozen bytes
    const fn size_u32<T>() -> u32 {
        size_of::<T>() as u32
    }

    static PRO_AUDIO: [u16; 10] = wide("Pro Audio");
    static AUDIO: [u16; 6] = wide("Audio");

    fn last_error() -> i32 {
        // SAFETY: no preconditions.
        let code = unsafe { GetLastError() };
        code.cast_signed()
    }

    pub(super) fn promote(
        options: &PromoteOptions,
        _workgroup: Option<&AudioWorkgroup>,
    ) -> Result<Promotion, PromoteError> {
        let task: *const u16 = match options.mmcss_task {
            MmcssTask::ProAudio => PRO_AUDIO.as_ptr(),
            MmcssTask::Audio => AUDIO.as_ptr(),
        };
        let mut task_index: u32 = options.mmcss_task_index.unwrap_or(0);
        // SAFETY: `task` is a static NUL-terminated UTF-16 string; `task_index` is a valid in/out
        // pointer (0 = new task, otherwise an index returned by an earlier call).
        let handle = unsafe { AvSetMmThreadCharacteristicsW(task, &mut task_index) };
        if handle.is_null() {
            return Err(PromoteError::Os {
                call: "AvSetMmThreadCharacteristicsW",
                code: last_error(),
            });
        }
        let priority = match options.mmcss_priority {
            MmcssPriority::Low => AVRT_PRIORITY_LOW,
            MmcssPriority::Normal => AVRT_PRIORITY_NORMAL,
            MmcssPriority::High => AVRT_PRIORITY_HIGH,
            MmcssPriority::Critical => AVRT_PRIORITY_CRITICAL,
        };
        // SAFETY: valid MMCSS handle from the call above.
        let mmcss_priority_set = unsafe { AvSetMmThreadPriority(handle, priority) } != 0;
        let power_throttling_disabled =
            options.disable_power_throttling && disable_thread_power_throttling();
        Ok(Promotion {
            report: PromotionReport {
                class: PromotionClass::Mmcss,
                adopted: false,
                workgroup_joined: false,
                mmcss_task_index: Some(task_index),
                mmcss_priority_set,
                power_throttling_disabled,
                os_priority: current_priority(),
            },
            restore: handle,
            _not_send: PhantomData,
        })
    }

    /// MMCSS handle to revert.
    pub(super) type Restore = HANDLE;

    pub(super) fn revert(handle: &mut HANDLE) {
        let handle = *handle;
        if !handle.is_null() {
            // SAFETY: handle from AvSetMmThreadCharacteristicsW on this thread (`Promotion` is
            // not `Send`). Failure leaves the thread promoted, which is harmless at teardown.
            unsafe { AvRevertMmThreadCharacteristics(handle) };
        }
    }

    fn disable_thread_power_throttling() -> bool {
        let state = THREAD_POWER_THROTTLING_STATE {
            Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        // SAFETY: pseudo-handle of the current thread; pointer and size describe `state`.
        unsafe {
            SetThreadInformation(
                GetCurrentThread(),
                ThreadPowerThrottling,
                (&raw const state).cast::<c_void>(),
                size_u32::<THREAD_POWER_THROTTLING_STATE>(),
            ) != 0
        }
    }

    pub(super) fn configure_process() -> Result<(), PromoteError> {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        // SAFETY: pseudo-handle of the current process; pointer and size describe `state`.
        let ok = unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&raw const state).cast::<c_void>(),
                size_u32::<PROCESS_POWER_THROTTLING_STATE>(),
            )
        } != 0;
        if ok {
            Ok(())
        } else {
            Err(PromoteError::Os {
                call: "SetProcessInformation(ProcessPowerThrottling)",
                code: last_error(),
            })
        }
    }

    /// `THREAD_BASIC_INFORMATION` (winternl.h); stable layout since NT 4.
    #[repr(C)]
    struct ThreadBasicInfo {
        exit_status: i32,
        teb_base_address: *mut c_void,
        unique_process: HANDLE,
        unique_thread: HANDLE,
        affinity_mask: usize,
        priority: i32,
        base_priority: i32,
    }

    /// Dynamic priority (0–31) of the current thread.
    pub(super) fn current_priority() -> Option<i32> {
        let mut info = ThreadBasicInfo {
            exit_status: 0,
            teb_base_address: core::ptr::null_mut(),
            unique_process: core::ptr::null_mut(),
            unique_thread: core::ptr::null_mut(),
            affinity_mask: 0,
            priority: 0,
            base_priority: 0,
        };
        let mut returned = 0u32;
        // SAFETY: pseudo-handle of the current thread; the buffer is a correctly sized and aligned
        // THREAD_BASIC_INFORMATION.
        let status = unsafe {
            NtQueryInformationThread(
                GetCurrentThread(),
                ThreadBasicInformation,
                (&raw mut info).cast::<c_void>(),
                size_u32::<ThreadBasicInfo>(),
                &mut returned,
            )
        };
        (status >= 0).then_some(info.priority)
    }
}

#[cfg(all(target_os = "linux", not(miri)))]
mod linux;
#[cfg(all(target_os = "linux", not(miri)))]
use linux as imp;

#[cfg(all(target_vendor = "apple", not(miri)))]
mod apple;
#[cfg(all(target_vendor = "apple", not(miri)))]
use apple as imp;

#[cfg(not(any(
    all(windows, not(miri)),
    all(target_os = "linux", not(miri)),
    all(target_vendor = "apple", not(miri)),
)))]
mod imp {
    use super::{AudioWorkgroup, PromoteError, PromoteOptions, Promotion};

    /// Nothing to undo.
    #[derive(Debug, Clone, Copy, Default)]
    pub(super) struct Restore;

    pub(super) fn revert(_restore: &mut Restore) {}

    pub(super) fn promote(
        _options: &PromoteOptions,
        _workgroup: Option<&AudioWorkgroup>,
    ) -> Result<Promotion, PromoteError> {
        Err(PromoteError::Unsupported)
    }

    pub(super) fn configure_process() -> Result<(), PromoteError> {
        Ok(())
    }

    pub(super) fn current_priority() -> Option<i32> {
        None
    }
}

#[cfg(all(test, not(feature = "loom")))]
mod tests {
    use super::*;

    thread_local! {
        static HOOK_CALLS: Cell<u32> = const { Cell::new(0) };
    }

    fn count_hook() {
        HOOK_CALLS.with(|n| n.set(n.get() + 1));
    }

    #[test]
    fn the_start_hook_runs_once_per_thread() {
        // The process-wide hook of this test binary; other tests' threads only count on their
        // own thread.
        assert!(set_start_hook(count_hook));
        assert!(!set_start_hook(count_hook), "registered once");
        let calls = std::thread::spawn(|| {
            assert!(!start_hook_ran());
            run_start_hook();
            run_start_hook();
            // A promotion (failed or not) runs it too, but not again here.
            drop(promote_current_thread(&PromoteOptions::default()));
            assert!(start_hook_ran());
            HOOK_CALLS.with(Cell::get)
        })
        .join()
        .unwrap();
        assert_eq!(calls, 1);
        let promoted = std::thread::spawn(|| {
            drop(promote_current_thread(&PromoteOptions::default()));
            (start_hook_ran(), HOOK_CALLS.with(Cell::get))
        })
        .join()
        .unwrap();
        assert_eq!(
            promoted,
            (true, 1),
            "a promoting thread runs it at its start"
        );
    }

    #[test]
    #[cfg(all(windows, not(miri)))]
    fn mmcss_promotion_raises_priority_and_reverts() {
        std::thread::spawn(|| {
            let before = current_thread_priority().expect("priority readable");
            assert!(
                before < 16,
                "normal thread starts below the real-time range: {before}"
            );
            let promotion = promote_current_thread(&PromoteOptions::default()).expect("MMCSS");
            let report = *promotion.report();
            assert!(report.mmcss_task_index.is_some());
            assert!(report.mmcss_priority_set);
            assert_eq!(report.class, PromotionClass::Mmcss);
            assert!(report.class.is_realtime() && !report.adopted && !report.workgroup_joined);
            let promoted = report.os_priority.expect("priority readable");
            assert!(
                promoted >= 16,
                "MMCSS Pro Audio thread must run in the real-time range, got {promoted}"
            );

            // A second thread joins the same task.
            let index = promotion.mmcss_task_index();
            let joined = std::thread::spawn(move || {
                let options = PromoteOptions {
                    mmcss_task_index: index,
                    ..PromoteOptions::default()
                };
                let p = promote_current_thread(&options).expect("join MMCSS task");
                (p.mmcss_task_index(), p.report().os_priority)
            })
            .join()
            .expect("joined thread");
            assert_eq!(joined.0, index, "joined the same MMCSS task");
            assert!(joined.1.expect("priority") >= 16);

            drop(promotion);
            let after = current_thread_priority().expect("priority readable");
            assert!(after < 16, "reverted to normal priority, got {after}");
            println!(
                "MMCSS priority: before {before}, promoted {promoted} (task {index:?}), \
                 joined {:?}, after revert {after}",
                joined.1
            );
            (before, promoted, after)
        })
        .join()
        .expect("test thread");
    }

    #[test]
    fn spawn_rt_runs_with_ftz() {
        let handle = spawn_rt("rt-test", PromoteOptions::default(), |promotion| {
            (
                crate::denormal::DenormalGuard::is_active(),
                promotion.is_ok() || !cfg!(all(windows, not(miri))),
            )
        })
        .expect("spawn");
        let (ftz, promoted) = handle.join().expect("join");
        assert_eq!(ftz, crate::denormal::DenormalGuard::is_supported());
        assert!(promoted);
    }

    /// A kept thread is joined once it returns, not before.
    #[test]
    fn late_joins_join_a_thread_once_it_returns() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let late = LateJoins::new();
        assert_eq!(late.join_ended(), 0);
        let release = Arc::new(AtomicBool::new(false));
        let held = Arc::clone(&release);
        late.keep(std::thread::spawn(move || {
            while !held.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }));
        late.keep(std::thread::spawn(|| {}));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while late.join_ended() > 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "the short thread was never joined"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(late.join_ended(), 1, "the held thread stays kept");
        release.store(true, Ordering::Release);
        while late.join_ended() > 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the held thread was never joined"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn process_configuration_succeeds() {
        // Windows 10 before 1709 lacks the information class; the CI and dev machines are newer.
        configure_process_for_audio().expect("process power throttling opt-out");
    }

    #[test]
    fn options_class_follows_mmcss_task() {
        assert_eq!(PromoteOptions::default().class(), RtClass::Audio);
        let disk = PromoteOptions {
            mmcss_task: MmcssTask::Audio,
            ..PromoteOptions::default()
        };
        assert_eq!(disk.class(), RtClass::Streaming);
    }

    #[test]
    fn error_display() {
        let e = PromoteError::Os {
            call: "AvSetMmThreadCharacteristicsW",
            code: 1552,
        };
        assert_eq!(
            e.to_string(),
            "AvSetMmThreadCharacteristicsW failed (OS error 1552)"
        );
        assert!(
            PromoteError::Unsupported
                .to_string()
                .contains("not supported")
        );
    }
}
