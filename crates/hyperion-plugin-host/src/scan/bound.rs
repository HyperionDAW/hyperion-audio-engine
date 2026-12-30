//! Scan workers never outlive the application that started them, whatever way it ends
//! (normal exit, a closed window that ends the process before the scan thread does, a crash).
//!
//! * Windows: every worker goes into one job object of the host process with
//!   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. The process holds the job's only handle until it
//!   ends; the system closes it then and ends every worker still in the job. Processes that a
//!   plug-in starts from the worker (vendor services, licence helpers) are not put in the job
//!   (`JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK`), so the host's exit does not end them.
//!   Between the worker's start and its assignment there is a short window in which it is not
//!   in the job; a worker that does nothing but scan starts no process of its own in it.
//!   The application may itself run inside another job (Steam, a debugger):
//!   nested jobs work from Windows 8 on. Where the assignment is refused anyway, the worker
//!   still ends with its scan or through the [`TeardownReaper`](super::TeardownReaper), but not
//!   with a crash of the host; [`unbound_workers`] counts those workers for the application's
//!   report.
//! * Linux and macOS: the worker watches its parent ([`watch_parent`]) and ends itself when it
//!   is gone (it is then re-parented, so its parent id changes). Linux could also ask the
//!   kernel (`prctl(PR_SET_PDEATHSIG)` in a `pre_exec` hook); that needs `libc` and is not
//!   done yet.

use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use std::time::Duration;

/// Scan workers of this process that could not be tied to its life (see [`bind_to_host`]).
static UNBOUND: AtomicU64 = AtomicU64::new(0);

/// How many scan workers this process started that the system would not tie to its life
/// (Windows: the job object could not be made, or the worker could not be put in it). Such a
/// worker still ends with its scan, but would outlive a crash of the application. Always 0 on
/// Linux and macOS, where the worker watches its parent itself.
pub fn unbound_workers() -> u64 {
    UNBOUND.load(Ordering::Relaxed)
}

/// Counts a worker that [`bind_to_host`] could not bind; returns `bound`.
fn note(bound: bool) -> bool {
    if !bound {
        UNBOUND.fetch_add(1, Ordering::Relaxed);
    }
    bound
}

/// Ties `child` (a scan worker just started) to the life of this process. `false` (and
/// counted in [`unbound_workers`]) when the system refused.
#[cfg(windows)]
pub(crate) fn bind_to_host(child: &Child) -> bool {
    use std::os::windows::io::AsHandle as _;

    bind_handle_to_host(child.as_handle())
}

/// [`bind_to_host`] for a process that was not started through [`std::process::Command`].
#[cfg(windows)]
pub(crate) fn bind_handle_to_host(process: std::os::windows::io::BorrowedHandle<'_>) -> bool {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;

    let Some(job) = host_job() else {
        return note(false);
    };
    // SAFETY: `job` is the live job handle of this process (never closed) and the process
    // handle is valid while it is borrowed.
    note(unsafe { AssignProcessToJobObject(job, process.as_raw_handle()) != 0 })
}

/// On other systems the worker watches its parent itself ([`watch_parent`]).
#[cfg(not(windows))]
pub(crate) fn bind_to_host(_child: &Child) -> bool {
    note(true)
}

/// The job object that holds this process's scan workers, created on first use.
#[cfg(windows)]
fn host_job() -> Option<windows_sys::Win32::Foundation::HANDLE> {
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    struct Job(HANDLE);
    // SAFETY: a job handle is a process-wide kernel object reference.
    unsafe impl Send for Job {}
    // SAFETY: as above; it is only passed to thread-safe Win32 calls.
    unsafe impl Sync for Job {}
    static JOB: OnceLock<Option<Job>> = OnceLock::new();
    JOB.get_or_init(|| {
        // SAFETY: plain Win32 calls with valid arguments; `info` is a zeroed plain C struct
        // and outlives the call. The handle is kept for the life of the process on purpose:
        // closing it is what ends the workers.
        unsafe {
            let job = CreateJobObjectW(core::ptr::null(), core::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = core::mem::zeroed();
            info.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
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
    .map(|job| job.0)
}

/// How often a worker on Linux or macOS looks at its parent.
#[cfg(unix)]
const PARENT_POLL: Duration = Duration::from_millis(250);

/// In the worker (Linux, macOS): ends this process with `code` when the process that started
/// it is gone. Windows needs nothing here (the host's job object ends the worker).
pub(crate) fn watch_parent(code: i32) {
    #[cfg(unix)]
    {
        let parent = std::os::unix::process::parent_id();
        // Detached by design: lives as long as this worker process and ends it.
        let _ = std::thread::Builder::new()
            .name("scan worker parent watch".to_owned())
            .spawn(move || {
                loop {
                    std::thread::sleep(PARENT_POLL);
                    if std::os::unix::process::parent_id() != parent {
                        super::end_process_now(code);
                    }
                }
            });
    }
    #[cfg(not(unix))]
    let _ = code;
}

/// `true` when `child` is in this process's job.
#[cfg(all(test, windows))]
pub(crate) fn is_bound(child: &Child) -> bool {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::System::JobObjects::IsProcessInJob;

    let Some(job) = host_job() else {
        return false;
    };
    let mut inside = 0;
    // SAFETY: the live job of this process, a live child handle and a valid out-pointer.
    let asked = unsafe { IsProcessInJob(child.as_raw_handle(), job, &raw mut inside) };
    asked != 0 && inside != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn refused_bindings_are_counted() {
        let before = unbound_workers();
        assert!(!note(false));
        assert!(note(true));
        // Other tests may bind workers at the same time; none of them takes from the count.
        assert!(unbound_workers() > before);
    }

    #[test]
    fn a_started_worker_is_bound() {
        let mut command = if cfg!(windows) {
            let mut command = Command::new("ping");
            command.args(["-n", "3", "127.0.0.1"]);
            command
        } else {
            let mut command = Command::new("sleep");
            command.arg("2");
            command
        };
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start a process");
        assert!(bind_to_host(&child));
        super::super::kill_and_reap(&mut child);
    }
}
