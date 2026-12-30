//! [`BoundedBackend`]: a [`MidiBackend`] whose calls never block the caller for longer than a
//! bound.
//!
//! Driver and service calls (WinMM enumeration and `midiInOpen`, Windows MIDI Services RPCs)
//! can block for ever when a driver or the MIDI service hangs, and an application that calls them
//! from its window thread freezes with them. Every call here runs on a worker
//! thread ([`run_bounded`]) and waits at most [`CALL_TIMEOUT`]:
//!
//! * A late call returns [`MidiIoError::Timeout`]; the caller skips that port. A connection the
//!   blocked call opens after all is closed at once.
//! * While a timed-out call is still blocked, the backend is treated as not answering: further
//!   calls fail at once with [`MidiIoError::Timeout`] (step [`BLOCKED_STEP`]) instead of each
//!   waiting the bound (a hung driver usually blocks every call). When the blocked call
//!   returns, calls go through again.
//! * Closing is bounded the same way: dropping a connection (or the backend) closes it on a
//!   worker and waits at most the bound; a close that runs late finishes on its worker and
//!   counts as a blocked call meanwhile. While the backend is blocked, a drop does not wait at
//!   all. So a port can be reopened right after it was dropped, unless its close hung.
//!
//! [`open_platform_backend`](crate::open_platform_backend) returns its backend wrapped in this.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;

use crate::bounded::run_bounded;
use crate::{
    MidiBackend, MidiBackendKind, MidiData, MidiHotplug, MidiInputConnection, MidiInputHandler,
    MidiIoError, MidiOutputConnection, MidiPortId, MidiPortInfo,
};

/// Longest wait of one call (port list, opening one port, starting a backend).
pub const CALL_TIMEOUT: Duration = Duration::from_secs(2);

/// The `step` of the [`MidiIoError::Timeout`] returned while an earlier call is still blocked.
pub const BLOCKED_STEP: &str = "backend not answering (an earlier call is still blocked)";

const RUNNING: u8 = 0;
const DONE: u8 = 1;
const ABANDONED: u8 = 2;

/// Wraps a backend so that no call blocks longer than its bound (see the module docs).
pub struct BoundedBackend {
    kind: MidiBackendKind,
    /// `None` only while the backend is being dropped.
    inner: Option<Arc<dyn MidiBackend>>,
    guard: Guard,
}

impl std::fmt::Debug for BoundedBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundedBackend")
            .field("kind", &self.kind)
            .field("limit", &self.guard.limit)
            .field("stuck", &self.guard.stuck.load(Ordering::Relaxed))
            .finish()
    }
}

impl BoundedBackend {
    /// Wraps `inner` with [`CALL_TIMEOUT`].
    #[must_use]
    pub fn new(inner: Box<dyn MidiBackend>) -> Self {
        Self::with_limit(inner, CALL_TIMEOUT)
    }

    /// Wraps `inner` with a bound of `limit` per call.
    #[must_use]
    pub fn with_limit(inner: Box<dyn MidiBackend>, limit: Duration) -> Self {
        Self {
            kind: inner.kind(),
            inner: Some(Arc::from(inner)),
            guard: Guard {
                limit,
                stuck: Arc::new(AtomicUsize::new(0)),
            },
        }
    }

    /// Whether a timed-out call (or close) is still blocked (calls fail at once meanwhile).
    #[must_use]
    pub fn is_blocked(&self) -> bool {
        self.guard.is_blocked()
    }

    fn call<T, W>(&self, operation: &'static str, work: W) -> Result<T, MidiIoError>
    where
        T: Send + 'static,
        W: FnOnce(&dyn MidiBackend) -> Result<T, MidiIoError> + Send + 'static,
    {
        if self.guard.is_blocked() {
            return Err(MidiIoError::Timeout {
                operation: operation.to_owned(),
                step: BLOCKED_STEP.to_owned(),
            });
        }
        let inner = self.inner.clone().ok_or(MidiIoError::Unsupported)?;
        self.guard
            .run(operation, self.guard.limit, move || work(&*inner))
    }
}

impl Drop for BoundedBackend {
    fn drop(&mut self) {
        // Closing the backend (the Windows MIDI Services session) is a service call too.
        if let Some(inner) = self.inner.take() {
            self.guard.close("backend close", inner);
        }
    }
}

/// The bound and the count of blocked calls, shared by a backend and its connections.
#[derive(Clone)]
struct Guard {
    limit: Duration,
    /// Timed-out calls whose worker is still blocked.
    stuck: Arc<AtomicUsize>,
}

impl Guard {
    fn is_blocked(&self) -> bool {
        self.stuck.load(Ordering::Acquire) > 0
    }

    /// Drops `value` on a worker, waiting at most the bound (not at all while blocked).
    fn close<T: Send + 'static>(&self, operation: &'static str, value: T) {
        let limit = if self.is_blocked() {
            Duration::ZERO
        } else {
            self.limit
        };
        let _ = self.run(operation, limit, move || {
            drop(value);
            Ok(())
        });
    }

    /// Runs `work` on a worker for at most `limit`; a late call counts as stuck until it ends.
    fn run<T, W>(&self, operation: &'static str, limit: Duration, work: W) -> Result<T, MidiIoError>
    where
        T: Send + 'static,
        W: FnOnce() -> Result<T, MidiIoError> + Send + 'static,
    {
        let state = Arc::new(AtomicU8::new(RUNNING));
        let worker_state = Arc::clone(&state);
        let worker_stuck = Arc::clone(&self.stuck);
        let result = run_bounded(
            operation,
            limit,
            move |steps| {
                let result = match steps.step(operation) {
                    Ok(()) => work(),
                    Err(e) => Err(e),
                };
                if worker_state
                    .compare_exchange(RUNNING, DONE, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    // The caller gave up and counted this call as stuck: it is not any more.
                    worker_stuck.fetch_sub(1, Ordering::AcqRel);
                }
                result
            },
            drop,
        );
        if matches!(result, Err(MidiIoError::Timeout { .. })) {
            // Counted before the state changes, so the worker's decrement never comes first.
            self.stuck.fetch_add(1, Ordering::AcqRel);
            if state
                .compare_exchange(RUNNING, ABANDONED, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                // The work finished (its own result was a timeout): not stuck.
                self.stuck.fetch_sub(1, Ordering::AcqRel);
            }
        }
        result
    }
}

impl MidiBackend for BoundedBackend {
    fn kind(&self) -> MidiBackendKind {
        self.kind
    }

    fn ports(&self) -> Result<Vec<MidiPortInfo>, MidiIoError> {
        self.call("port list", |b| b.ports())
    }

    fn open_input(
        &self,
        port: &MidiPortId,
        handler: Box<dyn MidiInputHandler>,
    ) -> Result<Box<dyn MidiInputConnection>, MidiIoError> {
        let port = port.clone();
        let inner = self.call("input open", move |b| b.open_input(&port, handler))?;
        Ok(Box::new(BoundedInput {
            info: inner.port().clone(),
            inner: Some(inner),
            guard: self.guard.clone(),
        }))
    }

    fn open_output(&self, port: &MidiPortId) -> Result<Box<dyn MidiOutputConnection>, MidiIoError> {
        let port = port.clone();
        let inner = self.call("output open", move |b| b.open_output(&port))?;
        Ok(Box::new(BoundedOutput {
            info: inner.port().clone(),
            inner: Some(inner),
            guard: self.guard.clone(),
        }))
    }

    fn set_hotplug_handler(
        &self,
        handler: Box<dyn Fn(MidiHotplug) + Send + Sync>,
    ) -> Result<(), MidiIoError> {
        self.call("hot-plug handler", move |b| b.set_hotplug_handler(handler))
    }
}

/// An input connection whose close is bounded.
struct BoundedInput {
    info: MidiPortInfo,
    /// `None` only while closing.
    inner: Option<Box<dyn MidiInputConnection>>,
    guard: Guard,
}

impl MidiInputConnection for BoundedInput {
    fn port(&self) -> &MidiPortInfo {
        &self.info
    }
}

impl Drop for BoundedInput {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            self.guard.close("input close", inner);
        }
    }
}

/// An output connection whose close is bounded. Sending goes straight to the connection.
struct BoundedOutput {
    info: MidiPortInfo,
    /// `None` only while closing.
    inner: Option<Box<dyn MidiOutputConnection>>,
    guard: Guard,
}

impl MidiOutputConnection for BoundedOutput {
    fn port(&self) -> &MidiPortInfo {
        &self.info
    }

    fn send(
        &mut self,
        data: MidiData<'_>,
        at_host_time_ns: Option<u64>,
    ) -> Result<(), MidiIoError> {
        match self.inner.as_mut() {
            Some(inner) => inner.send(data, at_host_time_ns),
            None => Err(MidiIoError::Unsupported),
        }
    }
}

impl Drop for BoundedOutput {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            self.guard.close("output close", inner);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Instant;

    use super::*;
    use crate::{MidiDirection, TimestampedMidi};

    /// A backend whose calls block until the test sends on `release` (one send per call), like
    /// a hung driver. Counts open connections; with `hang_close`, closing a connection blocks
    /// on `release` too.
    struct Hung {
        release: Arc<Mutex<Receiver<()>>>,
        live: Arc<AtomicUsize>,
        hang_close: AtomicBool,
    }

    struct Conn {
        info: MidiPortInfo,
        live: Arc<AtomicUsize>,
        release: Option<Arc<Mutex<Receiver<()>>>>,
    }

    impl MidiInputConnection for Conn {
        fn port(&self) -> &MidiPortInfo {
            &self.info
        }
    }

    impl Drop for Conn {
        fn drop(&mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.lock().map(|rx| rx.recv());
            }
            self.live.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn info(id: &str) -> MidiPortInfo {
        MidiPortInfo {
            id: MidiPortId(id.into()),
            name: id.into(),
            direction: MidiDirection::Input,
            backend: MidiBackendKind::WinMm,
            manufacturer: None,
            supports_midi2: false,
            is_virtual: false,
        }
    }

    impl Hung {
        fn wait(&self) {
            let _ = self.release.lock().map(|rx| rx.recv());
        }
    }

    impl MidiBackend for Hung {
        fn kind(&self) -> MidiBackendKind {
            MidiBackendKind::WinMm
        }
        fn ports(&self) -> Result<Vec<MidiPortInfo>, MidiIoError> {
            self.wait();
            Ok(vec![info("a"), info("b"), info("c")])
        }
        fn open_input(
            &self,
            port: &MidiPortId,
            _handler: Box<dyn MidiInputHandler>,
        ) -> Result<Box<dyn MidiInputConnection>, MidiIoError> {
            self.wait();
            self.live.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Conn {
                info: info(&port.0),
                live: Arc::clone(&self.live),
                release: self
                    .hang_close
                    .load(Ordering::SeqCst)
                    .then(|| Arc::clone(&self.release)),
            }))
        }
        fn open_output(
            &self,
            _port: &MidiPortId,
        ) -> Result<Box<dyn MidiOutputConnection>, MidiIoError> {
            self.wait();
            Err(MidiIoError::Unsupported)
        }
    }

    struct Ignore;

    impl MidiInputHandler for Ignore {
        fn on_message(&mut self, _: TimestampedMidi<'_>) {}
    }

    fn hung(limit: Duration) -> (BoundedBackend, Sender<()>, Arc<AtomicUsize>) {
        hung_with(limit, false)
    }

    fn hung_with(
        limit: Duration,
        hang_close: bool,
    ) -> (BoundedBackend, Sender<()>, Arc<AtomicUsize>) {
        let (tx, rx) = channel();
        let live = Arc::new(AtomicUsize::new(0));
        let backend = BoundedBackend::with_limit(
            Box::new(Hung {
                release: Arc::new(Mutex::new(rx)),
                live: Arc::clone(&live),
                hang_close: AtomicBool::new(hang_close),
            }),
            limit,
        );
        (backend, tx, live)
    }

    fn wait_until(what: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if what() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        what()
    }

    #[test]
    fn a_port_list_that_never_returns_times_out_and_later_calls_fail_at_once() {
        let limit = Duration::from_millis(200);
        let (backend, release, _live) = hung(limit);
        let started = Instant::now();
        let r = backend.ports();
        let waited = started.elapsed();
        assert_eq!(
            r,
            Err(MidiIoError::Timeout {
                operation: "port list".into(),
                step: "port list".into()
            })
        );
        assert!(
            waited >= limit && waited < limit + Duration::from_secs(1),
            "{waited:?}"
        );
        assert!(backend.is_blocked());

        // Startup opening every input: no port waits the bound again while the call hangs.
        let started = Instant::now();
        for id in ["a", "b", "c"] {
            let r = backend.open_input(&MidiPortId(id.into()), Box::new(Ignore));
            assert!(
                matches!(r, Err(MidiIoError::Timeout { ref step, .. }) if step == BLOCKED_STEP)
            );
        }
        assert!(started.elapsed() < limit, "{:?}", started.elapsed());

        // The driver recovers: calls go through again.
        release.send(()).expect("worker waiting");
        assert!(wait_until(|| !backend.is_blocked()));
        release.send(()).expect("next call");
        assert_eq!(backend.ports().map(|p| p.len()), Ok(3));
    }

    #[test]
    fn a_port_opened_after_the_deadline_is_closed_at_once() {
        let (backend, release, live) = hung(Duration::from_millis(100));
        let r = backend.open_input(&MidiPortId("a".into()), Box::new(Ignore));
        assert!(matches!(r, Err(MidiIoError::Timeout { .. })));
        release.send(()).expect("worker waiting");
        assert!(wait_until(|| !backend.is_blocked()));
        assert_eq!(live.load(Ordering::SeqCst), 0, "late connection closed");
    }

    #[test]
    fn calls_in_time_pass_through() {
        let (backend, release, live) = hung(Duration::from_secs(5));
        release.send(()).expect("ready");
        let conn = backend
            .open_input(&MidiPortId("a".into()), Box::new(Ignore))
            .expect("opened");
        assert_eq!(conn.port().name, "a");
        assert_eq!(live.load(Ordering::SeqCst), 1);
        drop(conn);
        assert_eq!(live.load(Ordering::SeqCst), 0);
        release.send(()).expect("ready");
        assert_eq!(
            backend.open_output(&MidiPortId("a".into())).err(),
            Some(MidiIoError::Unsupported)
        );
        assert_eq!(backend.kind(), MidiBackendKind::WinMm);
        assert!(!backend.is_blocked());
    }

    #[test]
    fn a_close_that_hangs_returns_after_the_bound_and_blocks_the_backend() {
        let limit = Duration::from_millis(150);
        let (backend, release, live) = hung_with(limit, true);
        release.send(()).expect("open answers");
        let conn = backend
            .open_input(&MidiPortId("a".into()), Box::new(Ignore))
            .expect("opened");

        let started = Instant::now();
        drop(conn);
        let waited = started.elapsed();
        assert!(
            waited >= limit && waited < limit + Duration::from_secs(1),
            "{waited:?}"
        );
        assert_eq!(live.load(Ordering::SeqCst), 1, "still closing");
        assert!(backend.is_blocked());
        let r = backend.open_input(&MidiPortId("a".into()), Box::new(Ignore));
        assert!(matches!(r, Err(MidiIoError::Timeout { ref step, .. }) if step == BLOCKED_STEP));

        release.send(()).expect("close waiting");
        assert!(wait_until(|| !backend.is_blocked()));
        assert_eq!(live.load(Ordering::SeqCst), 0, "closed in the end");
    }

    #[test]
    fn while_blocked_a_drop_does_not_wait() {
        let limit = Duration::from_millis(300);
        let (backend, release, live) = hung(limit);
        release.send(()).expect("open answers");
        let conn = backend
            .open_input(&MidiPortId("a".into()), Box::new(Ignore))
            .expect("opened");
        assert!(matches!(backend.ports(), Err(MidiIoError::Timeout { .. })));
        assert!(backend.is_blocked());

        let started = Instant::now();
        drop(conn);
        assert!(started.elapsed() < limit, "{:?}", started.elapsed());
        assert!(wait_until(|| live.load(Ordering::SeqCst) == 0), "closed");

        release.send(()).expect("port list waiting");
        assert!(wait_until(|| !backend.is_blocked()));
    }

    /// A backend whose own drop (closing its session) blocks until released.
    struct SlowDrop {
        release: Mutex<Receiver<()>>,
        dropped: Arc<AtomicBool>,
    }

    impl MidiBackend for SlowDrop {
        fn kind(&self) -> MidiBackendKind {
            MidiBackendKind::WinMm
        }
        fn ports(&self) -> Result<Vec<MidiPortInfo>, MidiIoError> {
            Ok(Vec::new())
        }
        fn open_input(
            &self,
            _port: &MidiPortId,
            _handler: Box<dyn MidiInputHandler>,
        ) -> Result<Box<dyn MidiInputConnection>, MidiIoError> {
            Err(MidiIoError::Unsupported)
        }
        fn open_output(
            &self,
            _port: &MidiPortId,
        ) -> Result<Box<dyn MidiOutputConnection>, MidiIoError> {
            Err(MidiIoError::Unsupported)
        }
    }

    impl Drop for SlowDrop {
        fn drop(&mut self) {
            let _ = self.release.lock().map(|rx| rx.recv());
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn dropping_the_backend_waits_at_most_the_bound() {
        let limit = Duration::from_millis(150);
        let (tx, rx) = channel();
        let dropped = Arc::new(AtomicBool::new(false));
        let backend = BoundedBackend::with_limit(
            Box::new(SlowDrop {
                release: Mutex::new(rx),
                dropped: Arc::clone(&dropped),
            }),
            limit,
        );
        let started = Instant::now();
        drop(backend);
        let waited = started.elapsed();
        assert!(
            waited >= limit && waited < limit + Duration::from_secs(1),
            "{waited:?}"
        );
        assert!(!dropped.load(Ordering::SeqCst));
        tx.send(()).expect("drop waiting");
        assert!(wait_until(|| dropped.load(Ordering::SeqCst)));
    }
}
