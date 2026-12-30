//! Out-of-process plugin hosting (Windows, feature `sandbox`).
//!
//! * [`SandboxedFormat`] runs every instance in its own sandbox process; a crash there only mutes
//!   that node ([`crate::HostEvent::Crashed`]). Idle processes are kept started ahead for the next
//!   instances ([`set_spare_workers`], [`reserve_spare_workers`]).
//! * [`run_sandbox`] is the sandbox process's entry point: an executable calls it when started with
//!   [`SANDBOX_FLAG`] (see `examples/sandbox_worker.rs`).
//!
//! Per block the audio thread copies the main bus and events into shared memory, signals one
//! event and waits for the answer until a deadline (real-time rules, bounded-wait exception); a
//! late block outputs silence (instruments) or the dry input (effects).

mod exit_log;
mod host;
#[cfg(feature = "sandbox-m2")]
pub mod m2;

/// Ends a thread whose only blocking call is a synchronous pipe read, and joins it. The read is
/// cancelled until the thread is seen finished: a cancel that arrives between two reads does
/// nothing, so one call is not enough. A thread the system ended without finishing (see
/// [`ended_unfinished`]) is let go.
fn join_reader(reader: std::thread::JoinHandle<()>) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::IO::CancelSynchronousIo;

    while !reader.is_finished() {
        if ended_unfinished(&reader) {
            std::mem::forget(reader);
            return;
        }
        // SAFETY: a valid thread handle owned by `reader`; with no read pending the call fails
        // harmlessly.
        unsafe { CancelSynchronousIo(reader.as_raw_handle() as HANDLE) };
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let _ = reader.join();
}

/// Joins `thread`, or lets it go when the system ended it without it finishing (then `None`).
fn join_or_release<T>(thread: std::thread::JoinHandle<T>) -> Option<T> {
    if !thread.is_finished() && ended_unfinished(&thread) {
        std::mem::forget(thread);
        return None;
    }
    thread.join().ok()
}

/// `true` when the thread has ended without finishing its closure. That happens while the
/// process exits: `ExitProcess` ends every other thread first, then runs the thread-local
/// destructors, which may drop instances. Such a thread never reports finished, so waiting for
/// it never ends, and `join` panics.
fn ended_unfinished<T>(thread: &std::thread::JoinHandle<T>) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    // SAFETY: a valid thread handle owned by `thread`; a zero wait only reads its state.
    let ended =
        unsafe { WaitForSingleObject(thread.as_raw_handle() as HANDLE, 0) } == WAIT_OBJECT_0;
    // A thread that finished normally reports it before its handle is signalled.
    ended && !thread.is_finished()
}
mod background;
mod load_window;
mod proxy;
mod pump;
pub(crate) mod shm;
mod spare;
mod spin;
mod stall_dump;
mod stream_client;
#[cfg(feature = "sandbox-timing")]
pub mod timing;
pub mod wire;

/// Joins the sandbox's background opens and closes, waiting at most `limit` in all; returns how
/// many still run. Called by [`crate::hosting::shutdown_background_threads`].
pub fn join_background_threads(limit: std::time::Duration) -> usize {
    background::join_within(limit)
}

/// Ends every sandbox process of this application when it exits: the spare pool closes for
/// good (spares a still-loading project reserved too), then any process left in the kill-on-exit
/// job ends. Call after the last instance is gone and [`join_background_threads`]; returns
/// whether the job was terminated. Called by [`crate::hosting::shutdown_background_threads`].
pub fn end_all_workers() -> bool {
    spare::shut_down();
    proxy::end_job_processes()
}

pub use self::exit_log::{EXIT_LOG_FILE, set_exit_log_folder};
pub use self::host::{NO_JOB_ENV, PARENT_ENV, SANDBOX_FLAG, run_sandbox};
pub(crate) use self::proxy::helper_memory;
pub use self::proxy::{
    AraSampleError, AraSampleProvider, DECLICK_FRAMES, EDITOR_OPEN_TIMEOUT, MissPolicy, OpenStep,
    PendingOpen, SLOW_CALL_TIMEOUT, SandboxAra, SandboxConfig, SandboxController, SandboxEditor,
    SandboxLatency, SandboxProcessor, SandboxedFormat, StartTiming, last_open_steps,
    last_start_timing,
};
pub(crate) use self::pump::dispatch_all;
pub use self::spare::{
    MAX_SPARE_WORKERS, SpareReservation, reserve_spare_workers, set_spare_worker,
    set_spare_workers, spare_worker_ids,
};
pub use self::stall_dump::{STALL_DUMP_AFTER, STALL_DUMP_ENV};
