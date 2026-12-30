//! Scan workers that have answered and are still tearing their plug-in down.
//!
//! A worker writes its answer first and releases the plug-in afterwards (see
//! [`FAST_EXIT_FLAG`](super::FAST_EXIT_FLAG)). The scanner takes the answer and hands the still
//! running process to a [`TeardownReaper`], so the next file starts at once while the plug-in
//! closes its files in its own time. On the installed plug-ins measured, that took 20-90 s for
//! two that keep databases and never ended for two others.
//!
//! Workers still scanning are registered with the reaper too ([`TeardownReaper::track`]), so
//! that [`TeardownReaper::end_all`] (the application's exit) stops them as well, from whatever
//! thread it is called. What happens when the process ends before that call returns is
//! covered apart (`scan/bound.rs`).

use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::kill_and_reap;

/// How long a worker's teardown may run after its answer before the worker is ended.
pub const TEARDOWN_LIMIT: Duration = Duration::from_secs(120);

/// How many answered workers may be tearing down at a time; a further scan start waits for one
/// of them to end.
pub const MAX_LINGERING: usize = 4;

/// How long a cancelled scan waits for the workers still tearing down before it ends them.
pub const CANCEL_WAIT: Duration = Duration::from_secs(2);

/// How often the reaper looks at its workers.
const SWEEP_INTERVAL: Duration = Duration::from_millis(50);

/// An answered worker and when it was handed over.
#[derive(Debug)]
struct Lingering {
    child: Child,
    since: Instant,
}

/// A worker that is still scanning: the scan owns it, the reaper can take it away.
type Slot = Arc<Mutex<Option<Child>>>;

#[derive(Debug)]
struct State {
    list: Mutex<Vec<Lingering>>,
    /// Workers still scanning ([`TeardownReaper::track`]).
    running: Mutex<Vec<Weak<Mutex<Option<Child>>>>>,
    /// Set while [`TeardownReaper::end_all`] runs: scans stop and start no worker.
    closing: AtomicBool,
    /// `true` while the sweeping thread is alive (changed with `list` locked).
    sweeping: AtomicBool,
    /// The sweeping thread's handle, joined by [`TeardownReaper::end_all`] and by the next
    /// sweep's start (real-time rules, non-RT threads: no detached thread).
    sweeper: Mutex<Option<JoinHandle<()>>>,
    limit: Duration,
    cap: usize,
}

impl State {
    fn lock(&self) -> MutexGuard<'_, Vec<Lingering>> {
        self.list.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_sweeper(&self) -> MutexGuard<'_, Option<JoinHandle<()>>> {
        self.sweeper.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_running(&self) -> MutexGuard<'_, Vec<Weak<Mutex<Option<Child>>>>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Drops the workers that have ended and takes out the ones past the limit.
    fn collect(&self, list: &mut Vec<Lingering>) -> Vec<Lingering> {
        let mut overdue = Vec::new();
        let mut index = 0;
        while index < list.len() {
            let entry = &mut list[index];
            if !matches!(entry.child.try_wait(), Ok(None)) {
                list.swap_remove(index);
            } else if entry.since.elapsed() > self.limit {
                overdue.push(list.swap_remove(index));
            } else {
                index += 1;
            }
        }
        overdue
    }

    /// The sweeping thread: runs until no worker is left.
    fn sweep(&self) {
        loop {
            let overdue = {
                let mut list = self.lock();
                let overdue = self.collect(&mut list);
                if list.is_empty() && overdue.is_empty() {
                    self.sweeping.store(false, Ordering::Release);
                    return;
                }
                overdue
            };
            for mut entry in overdue {
                kill_and_reap(&mut entry.child);
            }
            std::thread::sleep(SWEEP_INTERVAL);
        }
    }
}

/// Keeps the scan workers that have answered until their teardown ends, and ends the ones
/// that take longer than the limit. Clones share the same workers.
///
/// The workers are watched by a thread of their own that lives only while there are any, so a
/// finished scan does not wait for them. Its handle is kept: [`TeardownReaper::end_all`] (the
/// application's exit) ends the workers and joins it. Without that call, a worker left at exit
/// ends on its own, at the latest when its own limit runs out (the worker ends itself then).
#[derive(Debug, Clone)]
pub struct TeardownReaper {
    state: Arc<State>,
}

impl Default for TeardownReaper {
    fn default() -> Self {
        Self::new()
    }
}

impl TeardownReaper {
    /// A reaper with [`TEARDOWN_LIMIT`] and [`MAX_LINGERING`].
    pub fn new() -> Self {
        Self::with_limits(TEARDOWN_LIMIT, MAX_LINGERING)
    }

    /// A reaper that ends a worker `limit` after it was handed over and holds at most `cap`
    /// (at least one) at a time.
    pub fn with_limits(limit: Duration, cap: usize) -> Self {
        Self {
            state: Arc::new(State {
                list: Mutex::new(Vec::new()),
                running: Mutex::new(Vec::new()),
                closing: AtomicBool::new(false),
                sweeping: AtomicBool::new(false),
                sweeper: Mutex::new(None),
                limit,
                cap: cap.max(1),
            }),
        }
    }

    /// Takes over a worker whose answer has been read.
    pub fn adopt(&self, child: Child) {
        let start = {
            let mut list = self.state.lock();
            list.push(Lingering {
                child,
                since: Instant::now(),
            });
            !self.state.sweeping.swap(true, Ordering::AcqRel)
        };
        if start {
            let state = Arc::clone(&self.state);
            let spawned = std::thread::Builder::new()
                .name("hyperion scan teardown".to_owned())
                .spawn(move || state.sweep());
            match spawned {
                Ok(handle) => {
                    // The previous sweep has cleared `sweeping` and is returning: a short join.
                    let previous = self.state.lock_sweeper().replace(handle);
                    if let Some(previous) = previous {
                        let _ = previous.join();
                    }
                }
                Err(_) => {
                    // Nobody would watch them: end them now.
                    self.state.sweeping.store(false, Ordering::Release);
                    self.end_all(Duration::ZERO);
                }
            }
        }
    }

    /// Registers a worker that has just started scanning, so that [`TeardownReaper::end_all`]
    /// can stop it. The scan keeps using it through the returned handle.
    pub fn track(&self, child: Child) -> RunningWorker {
        let slot: Slot = Arc::new(Mutex::new(Some(child)));
        let mut running = self.state.lock_running();
        running.retain(|weak| weak.strong_count() > 0);
        running.push(Arc::downgrade(&slot));
        RunningWorker(slot)
    }

    /// Workers still scanning.
    pub fn running(&self) -> usize {
        let mut running = self.state.lock_running();
        running.retain(|weak| {
            weak.upgrade().is_some_and(|slot| {
                slot.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_mut()
                    .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
            })
        });
        running.len()
    }

    /// `true` while [`TeardownReaper::end_all`] runs: a scan stops its worker and starts no
    /// other one.
    pub fn is_closing(&self) -> bool {
        self.state.closing.load(Ordering::Acquire)
    }

    /// Workers still tearing down.
    pub fn lingering(&self) -> usize {
        let mut list = self.state.lock();
        // Not counted any more once ended, also between two sweeps.
        list.retain_mut(|entry| matches!(entry.child.try_wait(), Ok(None)));
        list.len()
    }

    /// Waits until fewer than the cap are tearing down, or until `cancel` is set. Call before
    /// starting a worker.
    pub fn wait_for_room(&self, cancel: &AtomicBool) {
        self.wait_for_room_ticking(cancel, &|| {});
    }

    /// `true` when a new worker may start now (fewer than the cap are tearing down).
    pub fn has_room(&self) -> bool {
        self.lingering() < self.state.cap
    }

    /// [`TeardownReaper::wait_for_room`] that calls `tick` after every check while it waits.
    pub fn wait_for_room_ticking(&self, cancel: &AtomicBool, tick: &dyn Fn()) {
        while self.lingering() >= self.state.cap
            && !cancel.load(Ordering::Acquire)
            && !self.is_closing()
        {
            std::thread::sleep(SWEEP_INTERVAL);
            tick();
        }
    }

    /// Ends every worker of this reaper; meant for the application's exit. Scans that are
    /// still running are asked to stop (each ends its worker and reports the file as
    /// cancelled, retryable) and start no other worker; workers that had answered get up to
    /// `wait` to finish their teardown (never past their limit). Whatever is left after `wait`
    /// is ended. Returns once no worker is left; the reaper can be used again afterwards.
    pub fn end_all(&self, wait: Duration) {
        self.state.closing.store(true, Ordering::Release);
        let until = Instant::now() + wait;
        while (self.lingering() > 0 || self.running() > 0) && Instant::now() < until {
            std::thread::sleep(SWEEP_INTERVAL);
        }
        let rest = std::mem::take(&mut *self.state.lock());
        for mut entry in rest {
            kill_and_reap(&mut entry.child);
        }
        let running = std::mem::take(&mut *self.state.lock_running());
        for slot in running.iter().filter_map(Weak::upgrade) {
            // Taken away from its scan, which then reports the file as cancelled.
            let child = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(mut child) = child {
                kill_and_reap(&mut child);
            }
        }
        // Nothing is left to watch: the sweep returns within one interval.
        let sweeper = self.state.lock_sweeper().take();
        if let Some(sweeper) = sweeper {
            let _ = sweeper.join();
        }
        self.state.closing.store(false, Ordering::Release);
    }
}

/// A worker that is still scanning, registered with a [`TeardownReaper`]. Gone (`None` from
/// [`RunningWorker::with`]) once [`TeardownReaper::end_all`] has ended it.
#[derive(Debug)]
pub struct RunningWorker(Slot);

impl RunningWorker {
    /// Runs `f` on the worker; `None` when the reaper has taken it away.
    pub fn with<R>(&self, f: impl FnOnce(&mut Child) -> R) -> Option<R> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .map(f)
    }

    /// Takes the worker back from the registry (to hand it over with
    /// [`TeardownReaper::adopt`]); `None` when the reaper has taken it away.
    pub fn take(&self) -> Option<Child> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    /// A process that runs for about `seconds`.
    fn sleeper(seconds: u32) -> Child {
        let mut command = if cfg!(windows) {
            let mut c = Command::new("ping");
            c.args(["-n", &(seconds + 1).to_string(), "127.0.0.1"]);
            c
        } else {
            let mut c = Command::new("sleep");
            c.arg(seconds.to_string());
            c
        };
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start a sleeping process")
    }

    fn wait_until(limit: Duration, done: impl Fn() -> bool) -> bool {
        let until = Instant::now() + limit;
        while Instant::now() < until {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        done()
    }

    /// The sweeping thread is not left detached: `end_all` joins it, and a new sweep after
    /// that keeps its own handle.
    #[test]
    fn end_all_joins_the_sweeping_thread() {
        let reaper = TeardownReaper::with_limits(Duration::from_secs(60), 4);
        reaper.adopt(sleeper(30));
        assert!(reaper.state.lock_sweeper().is_some(), "handle kept");
        let began = Instant::now();
        reaper.end_all(Duration::ZERO);
        assert!(reaper.state.lock_sweeper().is_none(), "joined");
        assert!(!reaper.state.sweeping.load(Ordering::Acquire));
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "{:?}",
            began.elapsed()
        );
        reaper.adopt(sleeper(30));
        assert!(
            reaper.state.lock_sweeper().is_some(),
            "a new sweep keeps its handle"
        );
        reaper.end_all(Duration::ZERO);
        assert!(reaper.state.lock_sweeper().is_none());
    }

    #[test]
    fn a_worker_that_ends_in_time_is_left_alone() {
        let reaper = TeardownReaper::with_limits(Duration::from_secs(60), 4);
        let began = Instant::now();
        reaper.adopt(sleeper(1));
        assert_eq!(reaper.lingering(), 1);
        assert!(wait_until(Duration::from_secs(20), || reaper.lingering() == 0));
        // It ran its course: nothing ended it early.
        assert!(
            began.elapsed() >= Duration::from_millis(700),
            "{:?}",
            began.elapsed()
        );
    }

    #[test]
    fn a_worker_past_the_limit_is_ended() {
        let reaper = TeardownReaper::with_limits(Duration::from_millis(300), 4);
        let began = Instant::now();
        reaper.adopt(sleeper(60));
        assert!(wait_until(Duration::from_secs(20), || reaper.lingering() == 0));
        assert!(began.elapsed() >= Duration::from_millis(300));
        assert!(began.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn a_full_reaper_makes_the_next_start_wait() {
        let reaper = TeardownReaper::with_limits(Duration::from_millis(600), 2);
        reaper.adopt(sleeper(60));
        // The first one's limit runs from here (starting the second takes time too).
        let began = Instant::now();
        reaper.adopt(sleeper(60));
        reaper.wait_for_room(&AtomicBool::new(false));
        // Room came only when the limit ended one of them.
        assert!(
            began.elapsed() >= Duration::from_millis(400),
            "{:?}",
            began.elapsed()
        );
        assert!(reaper.lingering() < 2);
        // A cancelled scan does not wait.
        let full = TeardownReaper::with_limits(Duration::from_secs(60), 1);
        full.adopt(sleeper(60));
        let began = Instant::now();
        full.wait_for_room(&AtomicBool::new(true));
        assert!(began.elapsed() < Duration::from_secs(5));
        full.end_all(Duration::ZERO);
        assert_eq!(full.lingering(), 0);
    }

    #[test]
    fn ending_all_stops_running_workers_too() {
        let reaper = TeardownReaper::with_limits(Duration::from_secs(60), 4);
        let worker = reaper.track(sleeper(60));
        assert_eq!(reaper.running(), 1);
        let began = Instant::now();
        // Nobody polls the worker here: it is ended after the wait.
        reaper.end_all(Duration::from_millis(200));
        assert!(began.elapsed() < Duration::from_secs(10));
        assert_eq!(reaper.running(), 0);
        assert!(worker.with(|_| ()).is_none(), "taken away from its scan");
        assert!(!reaper.is_closing());
        // A worker handed back in time is not touched.
        let kept = reaper.track(sleeper(60));
        let mut child = kept.take().unwrap();
        assert_eq!(reaper.running(), 0);
        reaper.end_all(Duration::ZERO);
        assert!(matches!(child.try_wait(), Ok(None)));
        kill_and_reap(&mut child);
    }

    #[test]
    fn ending_all_waits_briefly_then_leaves_none() {
        let reaper = TeardownReaper::with_limits(Duration::from_secs(60), 4);
        reaper.adopt(sleeper(60));
        reaper.adopt(sleeper(60));
        let began = Instant::now();
        reaper.end_all(Duration::from_millis(300));
        assert!(began.elapsed() >= Duration::from_millis(300));
        assert_eq!(reaper.lingering(), 0);
        // The reaper works again afterwards.
        reaper.adopt(sleeper(60));
        assert_eq!(reaper.lingering(), 1);
        reaper.end_all(Duration::ZERO);
        assert_eq!(reaper.lingering(), 0);
    }
}
