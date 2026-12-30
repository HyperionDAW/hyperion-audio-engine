//! Timed output: schedules messages for a host-clock time on backends that cannot do it natively.
//!
//! WinMM has no timestamped send. [`ScheduledOutput`] wraps any [`MidiOutputConnection`] with a
//! sender thread: it sleeps until shortly before a message is due, then yields until the due
//! time and sends. Backends with native scheduling (Windows MIDI Services, CoreMIDI) implement
//! `send(.., Some(t))` themselves and do not need this wrapper.
//!
//! Messages never go out early. Immediate sends (`None`) are written straight through the same
//! connection (serialised with the thread by a mutex).

use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::host_clock::HostClock;
use crate::{MidiData, MidiIoError, MidiOutputConnection, MidiPortInfo};

/// Maximum queued messages; further ones are dropped and counted.
const MAX_PENDING: usize = 4096;
/// The thread sleeps until this long before the due time, then spins/yields.
const SPIN_NS: u64 = 1_500_000;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Payload {
    Midi1(Vec<u8>),
    Ump(Vec<u32>),
}

#[derive(Debug, PartialEq, Eq)]
struct Pending {
    due_ns: u64,
    seq: u64,
    payload: Payload,
}

impl Ord for Pending {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // BinaryHeap is a max-heap: earliest due (then lowest seq) must compare greatest.
        other
            .due_ns
            .cmp(&self.due_ns)
            .then(other.seq.cmp(&self.seq))
    }
}

impl PartialOrd for Pending {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Counters of a [`ScheduledOutput`].
#[derive(Debug, Default)]
pub struct SenderStats {
    sent: AtomicU64,
    dropped: AtomicU64,
    errors: AtomicU64,
    max_late_ns: AtomicU64,
}

impl SenderStats {
    /// Scheduled messages written to the device.
    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }

    /// Messages dropped because the queue was full.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Device write errors.
    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    /// Largest observed `actual - due` (ns).
    pub fn max_late_ns(&self) -> u64 {
        self.max_late_ns.load(Ordering::Relaxed)
    }
}

struct Shared {
    queue: Mutex<BinaryHeap<Pending>>,
    wake: Condvar,
    stop: AtomicBool,
    stats: SenderStats,
    output: Mutex<Box<dyn MidiOutputConnection>>,
}

impl core::fmt::Debug for Shared {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Shared").finish_non_exhaustive()
    }
}

/// An output connection with host-clock scheduling.
#[derive(Debug)]
pub struct ScheduledOutput {
    port: MidiPortInfo,
    shared: Arc<Shared>,
    clock: Arc<dyn HostClock>,
    seq: AtomicU64,
    thread: Option<JoinHandle<()>>,
}

fn write_payload(out: &mut dyn MidiOutputConnection, p: &Payload) -> Result<(), MidiIoError> {
    match p {
        Payload::Midi1(b) => out.send(MidiData::Midi1(b), None),
        Payload::Ump(w) => out.send(MidiData::Ump(w), None),
    }
}

impl ScheduledOutput {
    /// Wraps `inner`, spawning the sender thread.
    pub fn new(inner: Box<dyn MidiOutputConnection>, clock: Arc<dyn HostClock>) -> Self {
        let port = inner.port().clone();
        let shared = Arc::new(Shared {
            queue: Mutex::new(BinaryHeap::new()),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
            stats: SenderStats::default(),
            output: Mutex::new(inner),
        });
        let thread = {
            let shared = shared.clone();
            let clock = clock.clone();
            std::thread::Builder::new()
                .name("hyperion-midi-sender".into())
                .spawn(move || run(&shared, &*clock))
                .ok()
        };
        Self {
            port,
            shared,
            clock,
            seq: AtomicU64::new(0),
            thread,
        }
    }

    /// Counters.
    pub fn stats(&self) -> &SenderStats {
        &self.shared.stats
    }

    /// Messages waiting for their due time.
    pub fn pending(&self) -> usize {
        hyperion_rt::no_alloc::note_blocking_call();
        self.shared.queue.lock().map_or(0, |q| q.len())
    }

    /// Drops everything still queued (e.g. on transport stop).
    pub fn clear(&self) {
        hyperion_rt::no_alloc::note_blocking_call();
        if let Ok(mut q) = self.shared.queue.lock() {
            q.clear();
        }
    }
}

fn run(shared: &Shared, clock: &dyn HostClock) {
    loop {
        let item = {
            let Ok(mut q) = shared.queue.lock() else {
                return;
            };
            loop {
                if shared.stop.load(Ordering::Acquire) {
                    return;
                }
                let Some(head) = q.peek() else {
                    q = match shared.wake.wait(q) {
                        Ok(q) => q,
                        Err(_) => return,
                    };
                    continue;
                };
                let now = clock.now_ns();
                if head.due_ns <= now.saturating_add(SPIN_NS) {
                    break;
                }
                let wait = Duration::from_nanos(head.due_ns - now - SPIN_NS);
                q = match shared.wake.wait_timeout(q, wait) {
                    Ok((q, _)) => q,
                    Err(_) => return,
                };
            }
            // The head is due within the spin window.
            q.pop()
        };
        let Some(item) = item else { continue };
        while clock.now_ns() < item.due_ns {
            if shared.stop.load(Ordering::Acquire) {
                return;
            }
            std::thread::yield_now();
        }
        let late = clock.now_ns().saturating_sub(item.due_ns);
        shared.stats.max_late_ns.fetch_max(late, Ordering::Relaxed);
        let ok = shared
            .output
            .lock()
            .map(|mut o| write_payload(&mut **o, &item.payload).is_ok())
            .unwrap_or(false);
        if ok {
            shared.stats.sent.fetch_add(1, Ordering::Relaxed);
        } else {
            shared.stats.errors.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl MidiOutputConnection for ScheduledOutput {
    fn port(&self) -> &MidiPortInfo {
        &self.port
    }

    fn send(
        &mut self,
        data: MidiData<'_>,
        at_host_time_ns: Option<u64>,
    ) -> Result<(), MidiIoError> {
        // Locks the queue or the output and allocates the payload: never on the audio thread
        // (the RT path is `rt_sender`).
        hyperion_rt::no_alloc::note_blocking_call();
        let payload = match data {
            MidiData::Midi1(b) => Payload::Midi1(b.to_vec()),
            MidiData::Ump(w) => Payload::Ump(w.to_vec()),
        };
        match at_host_time_ns {
            Some(due) if due > self.clock.now_ns() => {
                let mut q = self
                    .shared
                    .queue
                    .lock()
                    .map_err(|_| MidiIoError::InvalidMessage)?;
                if q.len() >= MAX_PENDING {
                    self.shared.stats.dropped.fetch_add(1, Ordering::Relaxed);
                    return Ok(());
                }
                q.push(Pending {
                    due_ns: due,
                    seq: self.seq.fetch_add(1, Ordering::Relaxed),
                    payload,
                });
                drop(q);
                self.shared.wake.notify_one();
                Ok(())
            }
            _ => {
                let mut out = self
                    .shared
                    .output
                    .lock()
                    .map_err(|_| MidiIoError::InvalidMessage)?;
                write_payload(&mut **out, &payload)
            }
        }
    }
}

impl Drop for ScheduledOutput {
    fn drop(&mut self) {
        // Under the queue lock: set between the thread's check and its wait, the wake-up would be
        // lost and the join below would never return.
        let queue = self.shared.queue.lock();
        self.shared.stop.store(true, Ordering::Release);
        drop(queue);
        self.shared.wake.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_clock::SystemClock;
    use crate::{MidiBackendKind, MidiDirection, MidiPortId};

    type Log = Arc<Mutex<Vec<(u64, Vec<u8>)>>>;

    struct Recorder {
        port: MidiPortInfo,
        log: Log,
        clock: SystemClock,
    }

    impl MidiOutputConnection for Recorder {
        fn port(&self) -> &MidiPortInfo {
            &self.port
        }
        fn send(&mut self, data: MidiData<'_>, _at: Option<u64>) -> Result<(), MidiIoError> {
            if let MidiData::Midi1(b) = data {
                self.log
                    .lock()
                    .unwrap()
                    .push((self.clock.now_ns(), b.to_vec()));
            }
            Ok(())
        }
    }

    fn recorder() -> (Box<dyn MidiOutputConnection>, Log) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let r = Recorder {
            port: MidiPortInfo {
                id: MidiPortId("rec".into()),
                name: "rec".into(),
                direction: MidiDirection::Output,
                backend: MidiBackendKind::Virtual,
                manufacturer: None,
                supports_midi2: false,
                is_virtual: true,
            },
            log: log.clone(),
            clock: SystemClock,
        };
        (Box::new(r), log)
    }

    #[test]
    fn scheduled_messages_go_out_in_order_never_early() {
        let (inner, log) = recorder();
        let clock: Arc<dyn HostClock> = Arc::new(SystemClock);
        let mut out = ScheduledOutput::new(inner, clock.clone());
        // A full second of headroom: the immediate 0xFA must go out before the scheduled ones
        // even when the machine preempts the worker for a while.
        let base = clock.now_ns() + 1_000_000_000;
        // Queue out of order.
        for (i, offset_ms) in [(2u8, 12u64), (0, 0), (1, 6), (3, 18)] {
            out.send(
                MidiData::Midi1(&[0xB0, 1, i]),
                Some(base + offset_ms * 1_000_000),
            )
            .unwrap();
        }
        out.send(MidiData::Midi1(&[0xFA]), None).unwrap();
        hyperion_testkit::timing::assert_eventually("all five messages sent", || {
            log.lock().unwrap().len() >= 5
        });
        let got = log.lock().unwrap().clone();
        assert_eq!(got.len(), 5);
        assert_eq!(got[0].1, [0xFA], "immediate send first");
        let order: Vec<u8> = got[1..].iter().map(|g| g.1[2]).collect();
        assert_eq!(order, [0, 1, 2, 3]);
        for (i, offset_ms) in [(1usize, 0u64), (2, 6), (3, 12), (4, 18)] {
            assert!(
                got[i].0 >= base + offset_ms * 1_000_000,
                "message {i} went out early"
            );
        }
        assert_eq!(out.stats().sent(), 4);
    }

    #[test]
    fn clear_drops_pending_and_drop_joins() {
        let (inner, log) = recorder();
        let clock: Arc<dyn HostClock> = Arc::new(SystemClock);
        let mut out = ScheduledOutput::new(inner, clock.clone());
        out.send(
            MidiData::Midi1(&[0xF8]),
            Some(clock.now_ns() + 10_000_000_000),
        )
        .unwrap();
        assert_eq!(out.pending(), 1);
        out.clear();
        assert_eq!(out.pending(), 0);
        drop(out);
        assert!(log.lock().unwrap().is_empty());
    }

    /// Closing right after opening meets the worker on its way to sleep; it must not sleep
    /// through the stop.
    #[test]
    fn closing_an_idle_output_never_hangs() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let clock: Arc<dyn HostClock> = Arc::new(SystemClock);
            for round in 0..5_000u32 {
                let out = ScheduledOutput::new(recorder().0, clock.clone());
                // Spread the close over the first moments of the worker.
                for _ in 0..(round % 64) * 32 {
                    std::hint::spin_loop();
                }
                drop(out);
            }
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(120))
            .expect("closing hung");
    }

    #[test]
    fn past_due_messages_send_immediately() {
        let (inner, log) = recorder();
        let clock: Arc<dyn HostClock> = Arc::new(SystemClock);
        let mut out = ScheduledOutput::new(inner, clock);
        out.send(MidiData::Midi1(&[0xFC]), Some(1)).unwrap();
        assert_eq!(log.lock().unwrap().len(), 1);
    }
}
