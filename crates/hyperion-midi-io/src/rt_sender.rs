//! Lock-free timed sender for short messages (MIDI clock, transport, MMC/MTC bytes).
//!
//! The audio thread pushes [`TimedShort`] records (due time on the host clock, up to three
//! bytes) into a fixed SPSC ring without allocating or locking; a dedicated sender thread keeps
//! them ordered by due time and writes each one to the output connection when it is due. It
//! sleeps in ~1 ms slices, then yields for the last 1.5 ms, and never sends early.
//!
//! No catch-up burst: a MIDI clock (`0xF8`) found more than [`CLOCK_LATE_LIMIT_NS`] past its
//! due time (the sender thread was held up) is skipped and counted in
//! [`RtSenderStats::late_skipped`] instead of leaving back to back with the others, so a stall
//! does not show a receiving device a sudden tempo spike; the device's position re-syncs on the
//! next Start / Continue / Song Position. Every other message (transport, MTC, MMC) always
//! leaves, late or not. 1.x differs on purpose here: it sent every overdue message
//! at once.
//!
//! The sender holds at most `capacity` messages that have not left yet,
//! including ones due far in the future: a push beyond that is dropped, counted once in
//! [`RtSenderStats::dropped`] and reported as `false`, never blocking; room comes back as
//! messages leave. The counter only grows for the sender's lifetime (swapping the output port
//! with [`crate::sync_output::SyncSender::set_output`] keeps it). Use [`SYNC_RING_CAPACITY`] for
//! the sync output.
//! The sender thread promotes itself once at start with [`hyperion_rt::thread::spawn_rt`]
//! (1.x ran it at its highest thread priority). It uses the streaming class (Windows MMCSS
//! "Audio" task, priority High), one step below the audio callback's "Pro Audio" so clock timing
//! never competes with the audio graph. A failed promotion keeps the thread running at normal
//! priority; [`RtSenderStats::promoted`] and [`RtSenderStats::thread_priority`] report it.

use std::collections::BinaryHeap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use hyperion_rt::spsc;
use hyperion_rt::thread::{MmcssPriority, MmcssTask, PromoteOptions, spawn_rt};

use crate::host_clock::HostClock;
use crate::{MidiData, MidiIoError, MidiOutputConnection};

/// Last stretch before the due time that is spent yielding instead of sleeping.
const SPIN_NS: u64 = 1_500_000;
/// A clock later than this is skipped rather than sent in a burst (50 ms: far above normal
/// scheduling jitter, at most ~6 clocks at 300 bpm).
pub const CLOCK_LATE_LIMIT_NS: u64 = 50_000_000;
/// MIDI timing clock status byte.
const CLOCK: u8 = 0xF8;
/// Longest sleep slice (also the latency to notice newly pushed messages).
const SLICE: Duration = Duration::from_millis(1);

/// Capacity for the MIDI sync output's sender (2048 messages).
pub const SYNC_RING_CAPACITY: usize = 2048;

/// Promotion for the sender thread: streaming class (MMCSS "Audio", High), below the audio
/// callback.
fn sender_promotion() -> PromoteOptions {
    PromoteOptions {
        mmcss_task: MmcssTask::Audio,
        mmcss_priority: MmcssPriority::High,
        ..PromoteOptions::default()
    }
}

/// A short message with its due time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimedShort {
    /// Host time (ns) at which the message should leave.
    pub due_ns: u64,
    /// Message bytes.
    pub data: [u8; 3],
    /// Valid bytes (1..=3).
    pub len: u8,
}

/// A message in the sender thread's heap. `seq` counts the pushes: messages with one due time
/// leave in the order they were pushed (Stop, Song Position, Continue of a jump).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Waiting {
    message: TimedShort,
    seq: u64,
}

impl PartialOrd for Waiting {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Waiting {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Max-heap: the earliest due time, then the earliest push, compares greatest.
        (other.message.due_ns, other.seq).cmp(&(self.message.due_ns, self.seq))
    }
}

/// Counters shared with the sender thread.
#[derive(Debug)]
pub struct RtSenderStats {
    sent: AtomicU64,
    dropped: AtomicU64,
    errors: AtomicU64,
    max_late_ns: AtomicU64,
    late_skipped: AtomicU64,
    pending: AtomicUsize,
    promoted: AtomicBool,
    priority: AtomicI32,
}

/// `priority` value while no priority has been read.
const NO_PRIORITY: i32 = i32::MIN;

impl Default for RtSenderStats {
    fn default() -> Self {
        Self {
            sent: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            max_late_ns: AtomicU64::new(0),
            late_skipped: AtomicU64::new(0),
            pending: AtomicUsize::new(0),
            promoted: AtomicBool::new(false),
            priority: AtomicI32::new(NO_PRIORITY),
        }
    }
}

impl RtSenderStats {
    /// Messages written to the device.
    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }

    /// Messages dropped because the sender already held `capacity` messages.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Messages accepted that have not left yet (at most the capacity).
    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }

    /// `true` once the sender thread raised its scheduling priority.
    pub fn promoted(&self) -> bool {
        self.promoted.load(Ordering::Acquire)
    }

    /// The sender thread's OS priority, read on that thread right after its promotion attempt
    /// ([`hyperion_rt::thread::current_thread_priority`]; Windows 0-31). `None` before the
    /// thread started or when the OS does not report one.
    pub fn thread_priority(&self) -> Option<i32> {
        match self.priority.load(Ordering::Acquire) {
            NO_PRIORITY => None,
            p => Some(p),
        }
    }

    /// Clocks skipped because they were more than [`CLOCK_LATE_LIMIT_NS`] late.
    pub fn late_skipped(&self) -> u64 {
        self.late_skipped.load(Ordering::Relaxed)
    }

    /// Device write errors.
    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    /// Largest observed `actual - due` (ns) of the messages that left.
    pub fn max_late_ns(&self) -> u64 {
        self.max_late_ns.load(Ordering::Relaxed)
    }
}

/// Producer half, owned by the audio thread.
#[derive(Debug)]
pub struct RtSenderProducer {
    ring: spsc::Producer<TimedShort>,
    stats: Arc<RtSenderStats>,
    capacity: usize,
}

impl RtSenderProducer {
    /// Queues a message. Real-time safe. Returns `false` (and counts one drop) when the sender
    /// already holds `capacity` messages that have not left.
    pub fn push(&mut self, message: TimedShort) -> bool {
        // Single producer: only this call raises `pending`, so the check cannot be overtaken.
        // It is raised before the push so the sender thread never lowers it below zero.
        if self.stats.pending.load(Ordering::Acquire) >= self.capacity {
            self.stats.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        self.stats.pending.fetch_add(1, Ordering::AcqRel);
        if self.ring.push(message).is_err() {
            // Unreachable while `pending` bounds the ring; kept so a full ring never blocks.
            self.stats.pending.fetch_sub(1, Ordering::AcqRel);
            self.stats.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    /// Most messages the sender holds before it drops.
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

/// The sender thread handle. Dropping it stops the thread (queued messages are discarded).
#[derive(Debug)]
pub struct RtTimedSender {
    stop: Arc<AtomicBool>,
    stats: Arc<RtSenderStats>,
    thread: Option<JoinHandle<()>>,
}

impl RtTimedSender {
    /// Counters.
    pub fn stats(&self) -> &Arc<RtSenderStats> {
        &self.stats
    }
}

impl Drop for RtTimedSender {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Spawns the sender thread for `output`. `capacity` bounds the messages that have not left
/// yet (at least 16).
pub fn spawn_rt_sender(
    mut output: Box<dyn MidiOutputConnection>,
    clock: Arc<dyn HostClock>,
    capacity: usize,
) -> (RtSenderProducer, RtTimedSender) {
    spawn_rt_sink(
        move |bytes| output.send(MidiData::Midi1(bytes), None),
        clock,
        capacity,
    )
}

/// Like [`spawn_rt_sender`], but hands each due message to `sink` (on the sender thread)
/// instead of a fixed connection, e.g. a swappable output slot.
pub fn spawn_rt_sink(
    mut sink: impl FnMut(&[u8]) -> Result<(), MidiIoError> + Send + 'static,
    clock: Arc<dyn HostClock>,
    capacity: usize,
) -> (RtSenderProducer, RtTimedSender) {
    let capacity = capacity.max(16);
    let (producer, mut consumer) = spsc::channel(capacity);
    let stats = Arc::new(RtSenderStats::default());
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let stats = stats.clone();
        let stop = stop.clone();
        spawn_rt(
            "hyperion-midi-rt-sender",
            sender_promotion(),
            move |promotion| {
                stats.promoted.store(promotion.is_ok(), Ordering::Release);
                let priority = hyperion_rt::thread::current_thread_priority();
                stats
                    .priority
                    .store(priority.unwrap_or(NO_PRIORITY), Ordering::Release);
                #[cfg(windows)]
                let _timer = TimerResolution::request();
                let mut heap: BinaryHeap<Waiting> = BinaryHeap::with_capacity(capacity);
                let mut seq = 0_u64;
                while !stop.load(Ordering::Acquire) {
                    while let Some(message) = consumer.pop() {
                        heap.push(Waiting { message, seq });
                        seq += 1;
                    }
                    let Some(head) = heap.peek().map(|w| w.message) else {
                        std::thread::sleep(SLICE);
                        continue;
                    };
                    let now = clock.now_ns();
                    if head.due_ns > now.saturating_add(SPIN_NS) {
                        let wait = Duration::from_nanos(head.due_ns - now - SPIN_NS).min(SLICE);
                        std::thread::sleep(wait);
                        continue;
                    }
                    // Within the spin window: wait for the exact time, picking up anything that
                    // is due earlier in the meantime.
                    while clock.now_ns() < head.due_ns {
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        std::thread::yield_now();
                    }
                    while let Some(message) = consumer.pop() {
                        heap.push(Waiting { message, seq });
                        seq += 1;
                    }
                    let Some(next) = heap.pop().map(|w| w.message) else {
                        continue;
                    };
                    let late = clock.now_ns().saturating_sub(next.due_ns);
                    if is_stale_clock(&next, late) {
                        stats.late_skipped.fetch_add(1, Ordering::Relaxed);
                    } else {
                        stats.max_late_ns.fetch_max(late, Ordering::Relaxed);
                        match sink(&next.data[..usize::from(next.len).min(3)]) {
                            Ok(()) => stats.sent.fetch_add(1, Ordering::Relaxed),
                            Err(_) => stats.errors.fetch_add(1, Ordering::Relaxed),
                        };
                    }
                    stats.pending.fetch_sub(1, Ordering::AcqRel);
                }
            },
        )
        .ok()
    };
    (
        RtSenderProducer {
            ring: producer,
            stats: stats.clone(),
            capacity,
        },
        RtTimedSender {
            stop,
            stats,
            thread,
        },
    )
}

/// Whether `message`, `late_ns` past its due time, is a clock too late to send.
fn is_stale_clock(message: &TimedShort, late_ns: u64) -> bool {
    message.len >= 1 && message.data[0] == CLOCK && late_ns > CLOCK_LATE_LIMIT_NS
}

/// Requests 1 ms timer resolution for the thread's lifetime (Windows sleeps otherwise round up
/// to the system tick, 15.6 ms by default).
#[cfg(windows)]
struct TimerResolution;

#[cfg(windows)]
impl TimerResolution {
    fn request() -> Self {
        // SAFETY: plain system call; balanced by `timeEndPeriod` in `Drop`.
        let _ = unsafe { windows::Win32::Media::timeBeginPeriod(1) };
        Self
    }
}

#[cfg(windows)]
impl Drop for TimerResolution {
    fn drop(&mut self) {
        // SAFETY: matches the `timeBeginPeriod(1)` call in `request`.
        let _ = unsafe { windows::Win32::Media::timeEndPeriod(1) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_clock::SystemClock;
    use crate::{MidiBackendKind, MidiDirection, MidiIoError, MidiPortId, MidiPortInfo};
    use std::sync::Mutex;

    type Log = Arc<Mutex<Vec<(u64, u8)>>>;

    struct Recorder {
        port: MidiPortInfo,
        log: Log,
    }

    impl MidiOutputConnection for Recorder {
        fn port(&self) -> &MidiPortInfo {
            &self.port
        }
        fn send(&mut self, data: MidiData<'_>, _at: Option<u64>) -> Result<(), MidiIoError> {
            if let MidiData::Midi1(b) = data {
                self.log.lock().unwrap().push((SystemClock.now_ns(), b[0]));
            }
            Ok(())
        }
    }

    fn recorder() -> (Box<dyn MidiOutputConnection>, Log) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let port = MidiPortInfo {
            id: MidiPortId("rec".into()),
            name: "rec".into(),
            direction: MidiDirection::Output,
            backend: MidiBackendKind::Virtual,
            manufacturer: None,
            supports_midi2: false,
            is_virtual: true,
        };
        (
            Box::new(Recorder {
                port,
                log: log.clone(),
            }),
            log,
        )
    }

    /// Pushes `n` clocks `period` apart (in two out-of-order batches, as consecutive audio
    /// blocks would), waits until all of them left (or a generous deadline passed) and returns
    /// how late each sent one was. Exact properties are asserted here: every clock is handled
    /// (sent, or skipped when a loaded machine held the sender past [`CLOCK_LATE_LIMIT_NS`]),
    /// the sent ones in due order and never early; nothing is dropped.
    fn send_clocks(n: u64, period: u64) -> Vec<Duration> {
        let (out, log) = recorder();
        let clock: Arc<dyn HostClock> = Arc::new(SystemClock);
        let (mut producer, sender) = spawn_rt_sender(out, clock.clone(), 256);
        let base = clock.now_ns() + 20_000_000;
        for i in (0..n / 2).rev().chain(n / 2..n) {
            assert!(producer.push(TimedShort {
                due_ns: base + i * period,
                data: [0xF8, 0, 0],
                len: 1,
            }));
        }
        // Wait for the last due time, then poll: a loaded machine may run the sender late, so
        // the deadline is generous and only a lost message runs into it.
        std::thread::sleep(Duration::from_nanos(
            base + n * period - clock.now_ns().min(base),
        ));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let handled = |s: &RtSenderStats| s.sent() + s.late_skipped();
        while handled(sender.stats()) < n && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let got = log.lock().unwrap().clone();
        assert_eq!(handled(sender.stats()), n, "sent {}", sender.stats().sent());
        assert_eq!(got.len() as u64, sender.stats().sent());
        assert_eq!(sender.stats().dropped(), 0);
        // The sent clocks keep their due order; a skipped one leaves a gap in the due times.
        let mut previous_due = 0;
        got.iter()
            .map(|(t, _)| {
                let due = (0..n)
                    .map(|i| base + i * period)
                    .filter(|d| *d > previous_due || previous_due == 0)
                    .find(|d| *d <= *t)
                    .expect("a clock left before its first due time");
                assert!(*t >= due);
                previous_due = due;
                Duration::from_nanos(t - due)
            })
            .collect()
    }

    #[test]
    fn clocks_leave_in_order_and_never_early() {
        let lateness = send_clocks(100, 4_000_000);
        // Not a timing claim (the machine may be busy, `crates/hyperion-testkit/docs/timing.md`):
        // the
        // median only guards against a sender that ignores due times. Strict bound:
        // `perf_clock_lateness` (ignored).
        hyperion_testkit::timing::assert_percentile(&lateness, 50.0, Duration::from_millis(500));
    }

    /// Messages with one due time leave in the order they were pushed: a Song Position must
    /// arrive before the Continue that starts from it.
    #[test]
    fn messages_of_one_due_time_leave_in_push_order() {
        let (out, log) = recorder();
        let clock: Arc<dyn HostClock> = Arc::new(SystemClock);
        let (mut producer, sender) = spawn_rt_sender(out, clock.clone(), 256);
        let first = clock.now_ns() + 20_000_000;
        // The status byte only labels a message here; none is a clock, which could be skipped.
        let mut want = Vec::new();
        for block in 0..4u8 {
            for i in 0..16u8 {
                let label = 0x80 + block * 16 + i;
                want.push(label);
                assert!(producer.push(TimedShort {
                    due_ns: first + u64::from(block) * 5_000_000,
                    data: [label, 0, 0],
                    len: 1,
                }));
            }
        }
        want.retain(|b| *b != CLOCK);
        hyperion_testkit::timing::assert_eventually("every message left", || {
            sender.stats().pending() == 0
        });
        let mut got: Vec<u8> = log.lock().unwrap().iter().map(|(_, b)| *b).collect();
        got.retain(|b| *b != CLOCK);
        assert_eq!(got, want);
    }

    #[test]
    #[ignore = "perf: scheduled MIDI clock lateness (p95 < 2 ms) on an idle machine"]
    fn perf_clock_lateness() {
        let lateness = send_clocks(250, 4_000_000);
        println!("{}", hyperion_testkit::timing::Conditions::snapshot());
        hyperion_testkit::timing::assert_percentile(&lateness, 95.0, Duration::from_millis(2));
    }

    #[test]
    fn full_ring_drops_and_counts() {
        let (out, _log) = recorder();
        let clock: Arc<dyn HostClock> = Arc::new(SystemClock);
        let (mut producer, sender) = spawn_rt_sender(out, clock.clone(), 16);
        let far = clock.now_ns() + 60_000_000_000;
        let mut accepted = 0;
        for _ in 0..1000 {
            if producer.push(TimedShort {
                due_ns: far,
                data: [0xF8, 0, 0],
                len: 1,
            }) {
                accepted += 1;
            }
        }
        // Messages not yet due count against the capacity even after the thread took them.
        assert_eq!(accepted, 16);
        assert_eq!(sender.stats().dropped(), 984);
        assert_eq!(sender.stats().pending(), 16);
    }

    /// Legacy parity: a 2048-message sender; a full one
    /// drops the new message (not an old one), returns `false` and counts each drop once.
    #[test]
    fn a_full_sync_sender_holds_2048_and_counts_every_drop() {
        let (out, _log) = recorder();
        let clock: Arc<dyn HostClock> = Arc::new(SystemClock);
        let (mut producer, sender) = spawn_rt_sender(out, clock.clone(), SYNC_RING_CAPACITY);
        assert_eq!(producer.capacity(), 2048);
        let far = clock.now_ns() + 60_000_000_000;
        let accepted = (0..3000)
            .filter(|_| {
                producer.push(TimedShort {
                    due_ns: far,
                    data: [0xF8, 0, 0],
                    len: 1,
                })
            })
            .count();
        assert_eq!(accepted, 2048);
        assert_eq!(sender.stats().dropped(), 952);
        assert_eq!(sender.stats().pending(), 2048);
        assert!(!producer.push(TimedShort {
            due_ns: far,
            data: [0xFA, 0, 0],
            len: 1,
        }));
        assert_eq!(sender.stats().dropped(), 953);
        assert_eq!(sender.stats().sent(), 0);
    }

    /// Legacy parity: the sender thread runs above normal priority. The
    /// priority is read on the sender thread itself, right after its promotion.
    #[test]
    fn the_sender_thread_raises_its_own_priority() {
        let (out, _log) = recorder();
        let clock: Arc<dyn HostClock> = Arc::new(SystemClock);
        let baseline = std::thread::spawn(hyperion_rt::thread::current_thread_priority)
            .join()
            .unwrap();
        let (_producer, sender) = spawn_rt_sender(out, clock, SYNC_RING_CAPACITY);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while sender.stats().thread_priority().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        let raised = sender.stats().thread_priority();
        if cfg!(windows) {
            assert!(sender.stats().promoted(), "MMCSS promotion failed");
            let (raised, baseline) = (raised.unwrap(), baseline.unwrap());
            // MMCSS boosts into the real-time range (16-31) while the task runs and may lower it
            // briefly for system responsiveness, so only "above a plain thread" is asserted.
            assert!(
                raised > baseline,
                "priority {raised}, plain thread {baseline}"
            );
        } else if let Some(raised) = raised {
            // An RT scheduling policy was granted: its priority is in the RT range.
            assert!(
                sender.stats().promoted(),
                "RT priority {raised} without a promotion"
            );
            assert!(raised > 0, "RT priority {raised}");
        }
        // Otherwise (Linux without RLIMIT_RTPRIO or rtkit, as in WSL) the promotion may be a
        // nice step: it succeeds, but there is no RT priority to read.
    }

    #[test]
    fn room_comes_back_as_messages_leave() {
        let (out, log) = recorder();
        let clock: Arc<dyn HostClock> = Arc::new(SystemClock);
        let (mut producer, sender) = spawn_rt_sender(out, clock.clone(), 16);
        let now = clock.now_ns();
        let push = |producer: &mut RtSenderProducer| {
            producer.push(TimedShort {
                due_ns: now,
                data: [0xF8, 0, 0],
                len: 1,
            })
        };
        for _ in 0..16 {
            assert!(push(&mut producer));
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while sender.stats().pending() > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(sender.stats().pending(), 0);
        assert_eq!(
            log.lock().unwrap().len() as u64 + sender.stats().late_skipped(),
            16
        );
        assert!(push(&mut producer));
        assert_eq!(sender.stats().dropped(), 0);
    }

    /// A stalled sender does not burst: clocks found more than [`CLOCK_LATE_LIMIT_NS`] late are
    /// skipped and counted, transport messages still leave, and a clock that is on time is sent.
    #[test]
    fn after_a_stall_late_clocks_are_skipped_and_transport_still_leaves() {
        let (out, log) = recorder();
        let clock: Arc<dyn HostClock> = Arc::new(SystemClock);
        let (mut producer, sender) = spawn_rt_sender(out, clock.clone(), 256);
        let now = clock.now_ns();
        let ms = 1_000_000;
        let mut push = |due_ns: u64, status: u8| {
            assert!(producer.push(TimedShort {
                due_ns,
                data: [status, 0, 0],
                len: 1,
            }));
        };
        // What a sender held up for 300 ms finds: Start, ten clocks and Stop, all long overdue.
        push(now - 300 * ms, 0xFA);
        for i in 0..10 {
            push(now - 300 * ms + i * 10 * ms, CLOCK);
        }
        push(now - 190 * ms, 0xFC);
        // And one clock due shortly.
        push(now + 20 * ms, CLOCK);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while sender.stats().pending() > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        let statuses: Vec<u8> = log.lock().unwrap().iter().map(|(_, b)| *b).collect();
        assert_eq!(&statuses[..2], &[0xFA, 0xFC], "{statuses:02X?}");
        let clocks_sent = statuses.iter().filter(|b| **b == CLOCK).count() as u64;
        // The fresh clock is sent unless this machine held the sender 50 ms more.
        assert!(
            clocks_sent <= 1,
            "no burst of stale clocks: {statuses:02X?}"
        );
        assert_eq!(clocks_sent + sender.stats().late_skipped(), 11);
        assert!(sender.stats().late_skipped() >= 10);
        assert!(
            sender.stats().max_late_ns() >= 190 * ms,
            "the Stop was late, and left"
        );
    }

    #[test]
    fn only_clocks_go_stale() {
        let at = |status: u8| TimedShort {
            due_ns: 0,
            data: [status, 0, 0],
            len: 1,
        };
        assert!(!is_stale_clock(&at(CLOCK), CLOCK_LATE_LIMIT_NS));
        assert!(is_stale_clock(&at(CLOCK), CLOCK_LATE_LIMIT_NS + 1));
        for status in [0xFA, 0xFB, 0xFC, 0xF1, 0xF2] {
            assert!(!is_stale_clock(&at(status), u64::MAX), "{status:02X}");
        }
    }
}
