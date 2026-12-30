//! [`TaskManager`]: the general background task pool (not real-time).
//!
//! Long jobs off the UI thread (stem separation, analysis, AI media, conversions) run here as
//! named tasks with progress, a log, cancellation and a failure flag the UI can poll. Behaviour
//! follows the legacy task manager:
//!
//! * Workers: `clamp(logical cores − 1, 1, 12)` threads named "Hyperion background task", so
//!   one core always stays free for the audio callback and the UI.
//! * [`TaskManager::start_task`] queues `work` and returns its [`TaskId`] (never
//!   [`INVALID_TASK`]); after [`TaskManager::shutdown`] it refuses with [`INVALID_TASK`].
//! * Cancellation is cooperative: [`TaskHandle::should_cancel`] turns `true`, and the task's
//!   cancellation callback (for example a child-process kill) runs at once, on the cancelling
//!   thread. A callback installed after cancellation won the race runs immediately. A panic in
//!   a callback is swallowed.
//! * A task that panics is marked failed with the panic message (or "Unknown background task
//!   failure."); the worker survives.
//! * When a task ends: not running, finished, cancelled if cancellation was requested, and
//!   progress 1 unless it failed or was cancelled.
//! * Shutdown cancels every task, drops queued tasks that did not start (they end cancelled)
//!   and waits for the running ones. Workers the OS already ended (Windows ends them before
//!   thread-local destructors run at process exit) are not joined, and dropping a manager never
//!   panics.
//!
//! Everything here allocates and locks; never call it from an RT thread.

use std::collections::{BTreeMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

/// Identifies a task; [`INVALID_TASK`] is never handed out.
pub type TaskId = u64;

/// The id of no task.
pub const INVALID_TASK: TaskId = 0;

/// Name of the worker threads.
pub const WORKER_NAME: &str = "Hyperion background task";

/// The most workers a manager starts.
pub const MAX_WORKERS: usize = 12;

/// Failure text for a task that panicked without a message.
pub const UNKNOWN_FAILURE: &str = "Unknown background task failure.";

/// Workers for `logical_cores`: one core left free, at least 1, at most [`MAX_WORKERS`].
pub fn recommended_worker_count(logical_cores: usize) -> usize {
    logical_cores.max(1).saturating_sub(1).clamp(1, MAX_WORKERS)
}

/// A snapshot of one task, for the UI.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TaskProgress {
    /// The task ([`INVALID_TASK`] for an unknown id).
    pub id: TaskId,
    /// Its name.
    pub name: String,
    /// What it works on now ("Failed" after [`TaskHandle::mark_failed`]).
    pub current_item: String,
    /// Its log, one line per entry.
    pub details: String,
    /// 0..=1.
    pub progress: f32,
    /// Started and not ended.
    pub running: bool,
    /// Ended (done, cancelled or failed).
    pub finished: bool,
    /// Ended after cancellation was requested.
    pub cancelled: bool,
    /// Failed (panic or [`TaskHandle::mark_failed`]).
    pub failed: bool,
}

type CancelFn = Arc<dyn Fn() + Send + Sync>;
type Work = Box<dyn FnOnce(&TaskHandle) + Send>;

/// Mutable part of a task.
struct Inner {
    progress: TaskProgress,
    cancel: Option<CancelFn>,
}

struct State {
    cancel_requested: AtomicBool,
    inner: Mutex<Inner>,
}

impl State {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Requests cancellation and runs the callback (outside the lock, panics swallowed).
    fn cancel(&self) {
        self.cancel_requested.store(true, Ordering::Release);
        self.run_cancel_callback();
    }

    fn run_cancel_callback(&self) {
        let callback = self.lock().cancel.clone();
        if let Some(callback) = callback {
            let _ = catch_unwind(AssertUnwindSafe(|| callback()));
        }
    }

    /// Marks the task ended.
    fn finish(&self) {
        let cancelled = self.cancel_requested.load(Ordering::Acquire);
        let mut inner = self.lock();
        let p = &mut inner.progress;
        p.running = false;
        p.finished = true;
        p.cancelled = cancelled;
        if !p.failed && !p.cancelled {
            p.progress = 1.0;
        }
    }
}

/// What a running task gets: cancellation state, progress and log.
pub struct TaskHandle {
    state: Arc<State>,
}

impl std::fmt::Debug for TaskHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskHandle")
            .field("id", &self.task_id())
            .finish_non_exhaustive()
    }
}

impl TaskHandle {
    /// `true` once cancellation was requested; the task should stop soon.
    pub fn should_cancel(&self) -> bool {
        self.state.cancel_requested.load(Ordering::Acquire)
    }

    /// The task's id.
    pub fn task_id(&self) -> TaskId {
        self.state.lock().progress.id
    }

    /// Installs the operation's own cancellation hook (replacing the one given at start). When
    /// cancellation already won the race, the hook runs now.
    pub fn set_cancellation_callback(&self, callback: impl Fn() + Send + Sync + 'static) {
        self.state.lock().cancel = Some(Arc::new(callback));
        if self.should_cancel() {
            self.state.run_cancel_callback();
        }
    }

    /// Sets the progress (clamped to 0..=1; NaN counts as 0) and the current item.
    pub fn set_progress(&self, progress: f32, current_item: &str) {
        let mut inner = self.state.lock();
        inner.progress.progress = if progress.is_nan() {
            0.0
        } else {
            progress.clamp(0.0, 1.0)
        };
        current_item.clone_into(&mut inner.progress.current_item);
    }

    /// Adds a line to the task's log.
    pub fn append_log(&self, line: &str) {
        let mut inner = self.state.lock();
        let details = &mut inner.progress.details;
        if !details.is_empty() {
            details.push('\n');
        }
        details.push_str(line);
    }

    /// Marks the task failed: progress 0, current item "Failed", `detail` added to the log.
    pub fn mark_failed(&self, detail: &str) {
        {
            let mut inner = self.state.lock();
            inner.progress.failed = true;
            inner.progress.progress = 0.0;
            "Failed".clone_into(&mut inner.progress.current_item);
        }
        if !detail.is_empty() {
            self.append_log(detail);
        }
    }
}

struct Queue {
    jobs: VecDeque<(Arc<State>, Work)>,
    closed: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
    tasks: Mutex<BTreeMap<TaskId, Arc<State>>>,
    next_id: AtomicU64,
    shutdown: AtomicBool,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn tasks(&self) -> MutexGuard<'_, BTreeMap<TaskId, Arc<State>>> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn find(&self, id: TaskId) -> Option<Arc<State>> {
        self.tasks().get(&id).cloned()
    }

    /// A worker: runs jobs until the queue is closed and empty.
    fn work(&self) {
        loop {
            let job = {
                let mut queue = self.queue();
                loop {
                    if let Some(job) = queue.jobs.pop_front() {
                        break Some(job);
                    }
                    if queue.closed {
                        break None;
                    }
                    queue = self
                        .ready
                        .wait(queue)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            let Some((state, work)) = job else {
                return;
            };
            run(state, work);
        }
    }
}

/// Runs one task on the calling worker.
fn run(state: Arc<State>, work: Work) {
    let handle = TaskHandle {
        state: Arc::clone(&state),
    };
    if !handle.should_cancel()
        && let Err(panic) = catch_unwind(AssertUnwindSafe(|| work(&handle)))
    {
        let text = panic
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| UNKNOWN_FAILURE.to_owned());
        let mut inner = state.lock();
        inner.progress.failed = true;
        inner.progress.details = text;
    }
    state.finish();
}

/// The background task pool; see the [module docs](self).
pub struct TaskManager {
    shared: Arc<Shared>,
    workers: Mutex<Vec<JoinHandle<()>>>,
    worker_count: usize,
}

impl std::fmt::Debug for TaskManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskManager")
            .field("workers", &self.worker_count)
            .field("shutdown", &self.shared.shutdown.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl TaskManager {
    /// A pool with [`recommended_worker_count`] of this machine's logical cores.
    pub fn new() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        Self::with_workers(recommended_worker_count(cores))
    }

    /// A pool with `workers` threads (at least 1). Threads that cannot be spawned are left out;
    /// with none at all, [`TaskManager::start_task`] runs each task on the calling thread.
    pub fn with_workers(workers: usize) -> Self {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                jobs: VecDeque::new(),
                closed: false,
            }),
            ready: Condvar::new(),
            tasks: Mutex::new(BTreeMap::new()),
            next_id: AtomicU64::new(1),
            shutdown: AtomicBool::new(false),
        });
        let handles: Vec<_> = (0..workers.max(1))
            .filter_map(|_| {
                let shared = Arc::clone(&shared);
                std::thread::Builder::new()
                    .name(WORKER_NAME.to_owned())
                    .spawn(move || shared.work())
                    .ok()
            })
            .collect();
        Self {
            worker_count: handles.len(),
            shared,
            workers: Mutex::new(handles),
        }
    }

    /// Worker threads running.
    pub fn worker_count(&self) -> usize {
        self.worker_count
    }

    /// Queues `work` as task `name`; `on_cancel` (optional) runs when it is cancelled. Returns
    /// its id, or [`INVALID_TASK`] after shutdown.
    pub fn start_task(
        &self,
        name: &str,
        work: impl FnOnce(&TaskHandle) + Send + 'static,
        on_cancel: Option<Box<dyn Fn() + Send + Sync>>,
    ) -> TaskId {
        if self.shared.shutdown.load(Ordering::Acquire) {
            return INVALID_TASK;
        }
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let state = Arc::new(State {
            cancel_requested: AtomicBool::new(false),
            inner: Mutex::new(Inner {
                progress: TaskProgress {
                    id,
                    name: name.to_owned(),
                    running: true,
                    ..TaskProgress::default()
                },
                cancel: on_cancel.map(Arc::from),
            }),
        });
        self.shared.tasks().insert(id, Arc::clone(&state));
        {
            let mut queue = self.shared.queue();
            if queue.closed {
                drop(queue);
                state.cancel();
                state.finish();
                return id;
            }
            queue.jobs.push_back((state, Box::new(work)));
        }
        self.shared.ready.notify_one();
        if self.worker_count == 0 {
            // No thread could be spawned: nothing would ever run the task.
            if let Some((state, work)) = self.shared.queue().jobs.pop_back() {
                run(state, work);
            }
        }
        id
    }

    /// Requests cancellation of task `id` (unknown ids are ignored).
    pub fn cancel_task(&self, id: TaskId) {
        if let Some(state) = self.shared.find(id) {
            state.cancel();
        }
    }

    /// Requests cancellation of every task.
    pub fn cancel_all(&self) {
        let snapshot: Vec<_> = self.shared.tasks().values().cloned().collect();
        for state in snapshot {
            state.cancel();
        }
    }

    /// Task `id` now; an unknown id gives the default (id [`INVALID_TASK`]).
    pub fn task_progress(&self, id: TaskId) -> TaskProgress {
        self.shared
            .find(id)
            .map(|s| s.lock().progress.clone())
            .unwrap_or_default()
    }

    /// Every known task, in start order.
    pub fn tasks_snapshot(&self) -> Vec<TaskProgress> {
        let states: Vec<_> = self.shared.tasks().values().cloned().collect();
        states.iter().map(|s| s.lock().progress.clone()).collect()
    }

    /// Forgets the tasks that ended.
    pub fn forget_finished_tasks(&self) {
        self.shared
            .tasks()
            .retain(|_, s| !s.lock().progress.finished);
    }

    /// Cancels every task, drops the queued ones (they end cancelled) and waits for the running
    /// ones. New tasks are refused afterwards. A second call does nothing.
    pub fn shutdown(&self) {
        if self.shared.shutdown.swap(true, Ordering::AcqRel) {
            return;
        }
        self.cancel_all();
        let dropped: Vec<_> = {
            let mut queue = self.shared.queue();
            queue.closed = true;
            queue.jobs.drain(..).collect()
        };
        self.shared.ready.notify_all();
        for (state, work) in dropped {
            drop(work);
            state.finish();
        }
        let workers =
            std::mem::take(&mut *self.workers.lock().unwrap_or_else(PoisonError::into_inner));
        for worker in workers {
            join_worker(worker);
        }
    }
}

/// Waits for `worker` to end, except when the OS already ended it without letting it finish.
///
/// When the process exits, Windows ends every other thread first and only then runs the
/// exiting thread's thread-local destructors. A manager held in a thread local is dropped there,
/// and joining a worker that was ended that way panics (it never stored a result), which aborts
/// the process from inside a destructor. Such a worker is left alone. A worker that is still
/// running is waited for as usual, and a panic out of the join itself is swallowed.
fn join_worker(worker: JoinHandle<()>) {
    // The thread drops its share of the handle before it ends, so a thread the OS has ended
    // whose handle still reports unfinished never got that far.
    if ended_by_os(&worker) && !worker.is_finished() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| worker.join()));
}

/// Whether the OS thread behind `worker` has ended (finished or ended by the OS).
#[cfg(windows)]
fn ended_by_os(worker: &JoinHandle<()>) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    // SAFETY: the thread handle is owned by `worker`, which outlives the call; a zero timeout
    // only polls whether it is signalled.
    unsafe { WaitForSingleObject(worker.as_raw_handle(), 0) == WAIT_OBJECT_0 }
}

/// Elsewhere other threads keep running while the process exits, so a worker is never ended
/// behind the manager's back.
#[cfg(not(windows))]
fn ended_by_os(_worker: &JoinHandle<()>) -> bool {
    false
}

impl Default for TaskManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TaskManager {
    fn drop(&mut self) {
        // A panic must not leave a destructor: in a thread-local destructor it aborts.
        let _ = catch_unwind(AssertUnwindSafe(|| self.shutdown()));
    }
}

#[cfg(test)]
mod tests;
