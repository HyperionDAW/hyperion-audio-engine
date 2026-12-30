//! Blocking backend set-up with one overall deadline (control thread only, never the audio
//! path).
//!
//! Some native calls (Windows MIDI Services device creation, for one) are synchronous and cannot
//! be interrupted. [`run_bounded`] runs such a sequence of steps on a worker thread and waits at
//! most the given time in total:
//!
//! * In time, the caller gets the result as if it had run the steps itself.
//! * Late, the caller gets [`MidiIoError::Timeout`] naming the step that was running. The worker
//!   is told to stop: the next [`Steps::step`] call fails, so the work returns early and what it
//!   had built is dropped (the work keeps partial state in values that clean up on drop). If
//!   the blocked call returns a finished value after all, it goes to `cleanup` instead of the
//!   caller, so nothing stays registered. A call that never returns keeps its worker thread
//!   blocked; nothing else waits for it.
//!
//! No worker is detached (real-time rules, non-RT threads). A worker that finished in time is
//! joined before [`run_bounded`] returns. A late worker's handle is kept in a process-wide list:
//! every later [`run_bounded`] joins the ones that have finished since, and
//! [`join_abandoned_workers`] joins them at shutdown with a bound. A worker stuck in a native call
//! that never returns cannot be joined by anyone; it stays in the list and is counted, instead
//! of blocking shutdown.
//!
//! [`drop_bounded`] does the same for closing: it drops a connection or device on a worker and
//! waits at most the bound.
//!
//! Tracing: with `HYPERION_MIDI_TRACE` set, each step and its start time since the operation
//! began go to stderr (off by default, no output in normal runs).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::MidiIoError;

/// Environment variable that turns on step tracing.
pub const TRACE_ENV: &str = "HYPERION_MIDI_TRACE";

struct StepState {
    operation: &'static str,
    current: Mutex<&'static str>,
    abandoned: AtomicBool,
    started: Instant,
    trace: bool,
}

/// Handed to the work of [`run_bounded`]: marks steps and tells the work when the caller gave up.
pub struct Steps {
    state: Arc<StepState>,
}

impl std::fmt::Debug for Steps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Steps")
            .field("operation", &self.state.operation)
            .finish_non_exhaustive()
    }
}

impl Steps {
    /// Starts step `name`.
    ///
    /// # Errors
    /// [`MidiIoError::Timeout`] when the caller stopped waiting: the work must return (dropping
    /// what it built) instead of going on.
    pub fn step(&self, name: &'static str) -> Result<(), MidiIoError> {
        if self.state.abandoned.load(Ordering::Acquire) {
            self.trace(name, "skipped: the caller gave up");
            return Err(timeout(self.state.operation, name));
        }
        *self
            .state
            .current
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = name;
        self.trace(name, "start");
        Ok(())
    }

    #[allow(
        clippy::print_stderr,
        reason = "opt-in diagnostics (HYPERION_MIDI_TRACE) on the control-side worker thread"
    )]
    fn trace(&self, step: &str, what: &str) {
        if self.state.trace {
            let ms = self.state.started.elapsed().as_secs_f64() * 1000.0;
            eprintln!(
                "[hyperion-midi-io] {} +{ms:.1} ms: {step}: {what}",
                self.state.operation
            );
        }
    }
}

fn timeout(operation: &str, step: &str) -> MidiIoError {
    MidiIoError::Timeout {
        operation: operation.to_owned(),
        step: step.to_owned(),
    }
}

/// Workers whose caller stopped waiting; joined once they finish.
static ABANDONED: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

/// Joins the abandoned workers that have finished; returns how many are still running.
fn reap_abandoned() -> usize {
    let mut list = ABANDONED.lock().unwrap_or_else(PoisonError::into_inner);
    let mut i = 0;
    while i < list.len() {
        if list[i].is_finished() {
            // A finished thread joins at once; a panic in the work was already contained there.
            let _ = list.swap_remove(i).join();
        } else {
            i += 1;
        }
    }
    list.len()
}

/// Joins the workers of operations that timed out, waiting at most `limit` in total for them to
/// finish (call at shutdown). Returns how many are still blocked in a native call; their handles
/// stay stored and the process exit ends them.
pub fn join_abandoned_workers(limit: Duration) -> usize {
    let deadline = Instant::now() + limit;
    loop {
        let left = reap_abandoned();
        if left == 0 || Instant::now() >= deadline {
            return left;
        }
        std::thread::sleep(Duration::from_millis(5).min(deadline - Instant::now()));
    }
}

enum Slot<T> {
    Pending,
    Ready(Result<T, MidiIoError>),
    Abandoned,
}

/// Runs `work` on a worker thread and waits at most `limit` in total for it (see the module
/// documentation). `cleanup` receives a value the work finished after the deadline.
///
/// # Errors
/// What `work` returns; [`MidiIoError::Timeout`] (operation and running step) after `limit`;
/// [`MidiIoError::Backend`] when no worker thread can be started.
pub fn run_bounded<T, W, C>(
    operation: &'static str,
    limit: Duration,
    work: W,
    cleanup: C,
) -> Result<T, MidiIoError>
where
    T: Send + 'static,
    W: FnOnce(&Steps) -> Result<T, MidiIoError> + Send + 'static,
    C: FnOnce(T) + Send + 'static,
{
    reap_abandoned();
    let state = Arc::new(StepState {
        operation,
        current: Mutex::new("start"),
        abandoned: AtomicBool::new(false),
        started: Instant::now(),
        trace: std::env::var_os(TRACE_ENV).is_some(),
    });
    let shared = Arc::new((Mutex::new(Slot::<T>::Pending), Condvar::new()));
    let worker_state = Arc::clone(&state);
    let worker_shared = Arc::clone(&shared);
    let spawned = std::thread::Builder::new()
        .name(format!("hyperion-midi-{operation}"))
        .spawn(move || {
            let steps = Steps {
                state: worker_state,
            };
            let result = work(&steps);
            let (lock, ready) = &*worker_shared;
            let mut slot = lock.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(*slot, Slot::Abandoned) {
                drop(slot);
                steps.trace("end", "finished after the deadline; cleaning up");
                if let Ok(value) = result {
                    cleanup(value);
                }
            } else {
                steps.trace("end", if result.is_ok() { "done" } else { "failed" });
                *slot = Slot::Ready(result);
                ready.notify_all();
            }
        });
    let handle = match spawned {
        Ok(handle) => handle,
        Err(e) => {
            return Err(MidiIoError::Backend {
                code: 0,
                message: format!("could not start the {operation} worker: {e}"),
            });
        }
    };
    let (lock, ready) = &*shared;
    let slot = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let (mut slot, _) = ready
        .wait_timeout_while(slot, limit, |s| matches!(s, Slot::Pending))
        .unwrap_or_else(PoisonError::into_inner);
    let outcome = std::mem::replace(&mut *slot, Slot::Abandoned);
    drop(slot);
    match outcome {
        Slot::Ready(result) => {
            // The worker only unwinds its locals after handing over the result.
            let _ = handle.join();
            result
        }
        Slot::Pending | Slot::Abandoned => {
            state.abandoned.store(true, Ordering::Release);
            ABANDONED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(handle);
            let step = *state.current.lock().unwrap_or_else(PoisonError::into_inner);
            Err(timeout(operation, step))
        }
    }
}

/// Drops `value` on a worker thread and waits at most `limit` for the drop to finish: closing a
/// port or device (`midiInClose`, a Windows MIDI Services disconnect) can block like any other
/// native call. A late drop goes on finishing on the worker; the caller is not held up.
///
/// # Errors
/// [`MidiIoError::Timeout`] (step `"close"`) when the drop did not finish within `limit`;
/// [`MidiIoError::Backend`] when no worker thread can be started (the value was then dropped
/// on the calling thread).
pub fn drop_bounded<T: Send + 'static>(
    operation: &'static str,
    limit: Duration,
    value: T,
) -> Result<(), MidiIoError> {
    run_bounded(
        operation,
        limit,
        move |steps| {
            let started = steps.step("close");
            // Dropped here on the worker whether or not the caller is still waiting.
            drop(value);
            started
        },
        |()| {},
    )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    use super::*;

    /// Counts live "devices": registered on creation, removed on drop.
    struct Device(Arc<AtomicUsize>);

    impl Device {
        fn new(live: &Arc<AtomicUsize>) -> Self {
            live.fetch_add(1, Ordering::SeqCst);
            Self(Arc::clone(live))
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn wait_until(what: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if what() {
                return true;
            }
            std::thread::yield_now();
        }
        what()
    }

    #[test]
    fn in_time_the_result_comes_back() {
        let r = run_bounded(
            "ok",
            Duration::from_secs(5),
            |s| {
                s.step("one")?;
                s.step("two")?;
                Ok(7)
            },
            drop,
        );
        assert_eq!(r, Ok(7));
        let e = run_bounded::<i32, _, _>(
            "fails",
            Duration::from_secs(5),
            |_| Err(MidiIoError::Unsupported),
            drop,
        );
        assert_eq!(e, Err(MidiIoError::Unsupported));
    }

    #[test]
    fn a_step_that_never_completes_times_out_within_the_bound_and_leaves_no_device() {
        let live = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let worker_live = Arc::clone(&live);
        let limit = Duration::from_millis(200);
        let started = Instant::now();
        let r = run_bounded(
            "virtual port",
            limit,
            move |s| {
                s.step("create device")?;
                let device = Device::new(&worker_live);
                s.step("open")?;
                // Blocks like a native call that does not return (until the test lets go).
                let _ = release_rx.recv();
                s.step("client endpoint id")?;
                Ok(device)
            },
            drop,
        );
        let waited = started.elapsed();
        assert_eq!(
            r.err(),
            Some(MidiIoError::Timeout {
                operation: "virtual port".into(),
                step: "open".into()
            })
        );
        assert!(waited >= limit, "waited the bound: {waited:?}");
        assert!(waited < limit + Duration::from_secs(2), "{waited:?}");
        // The half-created device is still held by the blocked step; when the call returns,
        // the work stops at the next step and drops it.
        assert_eq!(live.load(Ordering::SeqCst), 1);
        release_tx.send(()).expect("worker still waiting");
        assert!(
            wait_until(|| live.load(Ordering::SeqCst) == 0),
            "device left"
        );
    }

    /// No detached workers: a late worker is stored and joined once it finishes.
    #[test]
    fn a_late_worker_is_joined_after_it_finishes() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let r = run_bounded(
            "join check",
            Duration::from_millis(50),
            move |s| {
                s.step("block")?;
                let _ = release_rx.recv();
                Ok(())
            },
            drop,
        );
        assert!(matches!(r, Err(MidiIoError::Timeout { .. })));
        // Other tests may leave their own late workers in the list; ours must leave it.
        let stored = |list: &Vec<JoinHandle<()>>| {
            list.iter()
                .any(|h| h.thread().name() == Some("hyperion-midi-join check"))
        };
        assert!(stored(&ABANDONED.lock().unwrap()), "late worker stored");
        release_tx.send(()).expect("worker still waiting");
        join_abandoned_workers(Duration::from_secs(5));
        assert!(!stored(&ABANDONED.lock().unwrap()), "late worker joined");
    }

    #[test]
    fn a_value_finished_after_the_deadline_goes_to_cleanup() {
        let live = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (cleaned_tx, cleaned_rx) = mpsc::channel::<()>();
        let worker_live = Arc::clone(&live);
        let r = run_bounded(
            "virtual port",
            Duration::from_millis(100),
            move |s| {
                s.step("create device")?;
                let device = Device::new(&worker_live);
                // The last native call blocks, then returns a finished device.
                let _ = release_rx.recv();
                Ok(device)
            },
            move |device| {
                drop(device);
                let _ = cleaned_tx.send(());
            },
        );
        assert!(matches!(r, Err(MidiIoError::Timeout { .. })));
        release_tx.send(()).expect("worker still waiting");
        cleaned_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("cleanup ran");
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }

    /// A device whose close blocks until the test lets go.
    struct HangingClose(Option<mpsc::Receiver<()>>, #[allow(dead_code)] Device);

    impl Drop for HangingClose {
        fn drop(&mut self) {
            if let Some(rx) = self.0.take() {
                let _ = rx.recv();
            }
        }
    }

    #[test]
    fn a_close_that_hangs_returns_after_the_bound_and_finishes_later() {
        let live = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let limit = Duration::from_millis(150);
        let started = Instant::now();
        let r = drop_bounded(
            "input close",
            limit,
            HangingClose(Some(release_rx), Device::new(&live)),
        );
        let waited = started.elapsed();
        assert_eq!(
            r,
            Err(MidiIoError::Timeout {
                operation: "input close".into(),
                step: "close".into()
            })
        );
        assert!(
            waited >= limit && waited < limit + Duration::from_secs(2),
            "{waited:?}"
        );
        assert_eq!(live.load(Ordering::SeqCst), 1, "still closing");
        release_tx.send(()).expect("close still waiting");
        assert!(wait_until(|| live.load(Ordering::SeqCst) == 0), "closed");

        // A close that does not hang returns Ok. The bound here is generous
        // so a loaded machine cannot turn a slow thread start into a Timeout;
        // the timing of the bound itself is checked by the hanging call above.
        assert_eq!(
            drop_bounded("output close", Duration::from_secs(10), Device::new(&live)),
            Ok(())
        );
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }
}
