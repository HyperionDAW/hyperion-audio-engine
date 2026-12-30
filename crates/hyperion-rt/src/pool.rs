//! RT worker pool: a fixed set of promoted threads that help the audio callback run a job.
//!
//! The pool only provides threads, RT promotion, FTZ/DAZ, bounded spin-then-park and a safe
//! join/leave protocol. Scheduling (dependency counters, ready queue, deadlines) belongs to the
//! job (`hyperion-graph`). API agreed with the graph crate.
//!
//! ```
//! use hyperion_rt::pool::{RtJobCtx, RtWorkerPool, RtWorkerPoolConfig};
//! use std::sync::atomic::{AtomicUsize, Ordering};
//!
//! let pool = RtWorkerPool::new(RtWorkerPoolConfig { workers: 2, ..Default::default() }).unwrap();
//! let next = AtomicUsize::new(0);
//! let job = |_ctx: &RtJobCtx<'_>| {
//!     // Pull work until none is left, then return.
//!     while next.fetch_add(1, Ordering::Relaxed) < 100 {}
//! };
//! let report = pool.run(&job, 2);
//! assert!(report.joined <= 2);
//! assert!(next.load(Ordering::Relaxed) >= 100);
//! ```
//!
//! # Protocol
//! A single 64-bit gate word holds `{epoch, open, joined-this-run, active}`. [`RtWorkerPool::run`]
//! publishes the job, opens the gate with a new epoch, wakes up to `helpers` parked workers and
//! runs the job itself as participant 0. A worker joins with a CAS that checks the gate is open,
//! the epoch matches and fewer than the allowed helpers joined; it runs the job once and leaves
//! with a decrement. When the caller's own `run` returns, the gate closes (late wakers no longer
//! join) and the caller waits until every participant has left — spinning for the configured
//! time, then parking until the last one wakes it. After `run` returns nobody touches the job.
//!
//! Idle workers spin for [`RtWorkerPoolConfig::spin`] checking the gate, then park on their own
//! slot (`WaitOnAddress` / futex / ulock). There is no unbounded spin anywhere.
//!
//! # Telemetry
//! [`RtWorkerPool::telemetry`] returns counters (runs, joins, parks, wakes) and two latency
//! histograms: *wake latency* (a parked worker is woken → it runs again) and *join latency*
//! (the gate opens → a worker joins). Recording is a few relaxed atomic adds per event, RT-safe.
//!
//! # Audio group changes
//! [`RtWorkerPool::set_audio_group`] (non-RT, rare: stream open, device or buffer-size change)
//! stores the new workgroup and period, bumps a generation counter and wakes every worker. Each
//! worker applies it between jobs, outside its RT scope, then acknowledges; the caller blocks
//! until all have. On Apple a worker drops its promotion (leaving the old workgroup) and promotes
//! again with the new period and workgroup; elsewhere the promotion depends on neither and is
//! kept.

use crate::clock::HostTime;
use crate::denormal::DenormalGuard;
use crate::no_alloc::RtScope;
use crate::thread::{
    AudioWorkgroup, PromoteError, PromoteOptions, Promotion, PromotionReport,
    promote_current_thread_in,
};
use crate::wait;
use core::cell::UnsafeCell;
use core::fmt;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

/// Pool configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtWorkerPoolConfig {
    /// Helper threads (the caller of [`RtWorkerPool::run`] is an extra participant, index 0).
    pub workers: usize,
    /// Thread name prefix; threads are named `"{name}-{index}"`.
    pub name: String,
    /// How long an idle worker spins before parking, and how long the caller spins waiting for
    /// participants before parking.
    pub spin: Duration,
    /// RT promotion for every worker. The first worker creates the MMCSS task (or joins
    /// `mmcss_task_index`); the others join it.
    pub promote: PromoteOptions,
}

impl Default for RtWorkerPoolConfig {
    /// `cores − 2` workers (at least 0, at most [`MAX_WORKERS`]), 50 µs spin, default promotion.
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        Self {
            workers: cores.saturating_sub(2).min(MAX_WORKERS),
            name: "hyperion-rt-worker".to_owned(),
            spin: Duration::from_micros(50),
            promote: PromoteOptions::default(),
        }
    }
}

/// Upper bound on [`RtWorkerPoolConfig::workers`].
pub const MAX_WORKERS: usize = 256;

/// A job run by every participant of one [`RtWorkerPool::run`]. `run` is called at most once per
/// participant and must return when no work is left for it; it must follow the real-time rules.
pub trait RtJob: Sync {
    /// Does work as participant `ctx.worker_index()`.
    fn run(&self, ctx: &RtJobCtx<'_>);
}

impl<F: Fn(&RtJobCtx<'_>) + Sync> RtJob for F {
    #[inline]
    fn run(&self, ctx: &RtJobCtx<'_>) {
        self(ctx);
    }
}

/// Per-participant context passed to [`RtJob::run`].
pub struct RtJobCtx<'a> {
    index: usize,
    pool: Option<&'a PoolShared>,
}

impl RtJobCtx<'_> {
    /// 0 for the thread that called [`RtWorkerPool::run`], `1..=num_workers` for pool threads
    /// (fixed per thread for the pool's lifetime, so per-index scratch stays cache-warm). Two
    /// concurrent `run` calls (one falls back to inline) can both see index 0.
    #[inline]
    pub fn worker_index(&self) -> usize {
        self.index
    }

    /// RT-safe: allows up to `n` more workers to join this run and wakes up to `n` parked ones.
    /// Returns the number of parked workers woken (spinning workers may also join).
    #[inline]
    pub fn wake_helpers(&self, n: usize) -> usize {
        match self.pool {
            Some(pool) if n > 0 => {
                pool.allow_more(n);
                pool.wake_parked(n)
            }
            _ => 0,
        }
    }
}

impl fmt::Debug for RtJobCtx<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtJobCtx")
            .field("worker_index", &self.index)
            .finish()
    }
}

/// Outcome of one [`RtWorkerPool::run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RunReport {
    /// Workers that joined (excluding the caller).
    pub joined: usize,
    /// The pool was busy with a concurrent `run`, so the job ran on the caller alone.
    pub inline_only: bool,
    /// A worker's `RtJob::run` panicked (caught; the worker keeps serving).
    pub worker_panicked: bool,
}

/// Pool creation failure.
#[derive(Debug)]
pub enum RtPoolError {
    /// `workers` exceeds [`MAX_WORKERS`].
    TooManyWorkers(usize),
    /// A worker thread could not be spawned.
    Spawn(std::io::Error),
}

impl fmt::Display for RtPoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyWorkers(n) => write!(f, "{n} workers requested, at most {MAX_WORKERS}"),
            Self::Spawn(e) => write!(f, "failed to spawn RT worker thread: {e}"),
        }
    }
}

impl std::error::Error for RtPoolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn(e) => Some(e),
            Self::TooManyWorkers(_) => None,
        }
    }
}

// Gate word layout.
const ACTIVE_ONE: u64 = 1;
const ACTIVE_MASK: u64 = 0xFFFF;
const JOINED_SHIFT: u32 = 16;
const JOINED_ONE: u64 = 1 << JOINED_SHIFT;
const JOINED_MASK: u64 = 0xFFFF << JOINED_SHIFT;
const OPEN: u64 = 1 << 32;
const EPOCH_SHIFT: u32 = 33;

#[inline]
fn epoch_of(gate: u64) -> u64 {
    gate >> EPOCH_SHIFT
}

#[inline]
fn joined_of(gate: u64) -> usize {
    ((gate & JOINED_MASK) >> JOINED_SHIFT) as usize
}

// Worker slot states.
const AWAKE: u32 = 0;
const PARKED: u32 = 1;

/// One worker's park word, on its own cache line.
#[repr(align(128))]
struct Slot {
    state: AtomicU32,
    /// [`HostTime`] nanoseconds of the wake that unparked this worker (0: none). Written by the
    /// waker before its `PARKED → AWAKE` CAS, cleared by the worker before it parks.
    woken_at: AtomicU64,
}

/// Upper bounds (µs) of the latency histogram buckets; one more bucket counts the rest.
pub const LATENCY_BUCKETS_US: [u64; 8] = [10, 25, 50, 100, 250, 500, 1_000, 2_000];
const BUCKETS: usize = LATENCY_BUCKETS_US.len() + 1;

/// Latency distribution snapshot ([`PoolTelemetry`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LatencyStats {
    /// Samples.
    pub count: u64,
    /// Sum of all samples, ns.
    pub sum_ns: u64,
    /// Largest sample, ns.
    pub max_ns: u64,
    /// Samples per bucket: `histogram[i]` counts samples ≤ [`LATENCY_BUCKETS_US`]`[i]` µs (and
    /// above the previous bound); the last entry counts samples above the largest bound.
    pub histogram: [u64; BUCKETS],
}

impl LatencyStats {
    /// Mean sample, ns (0 without samples).
    pub fn mean_ns(&self) -> u64 {
        self.sum_ns.checked_div(self.count).unwrap_or(0)
    }

    /// Upper bound (µs) of the bucket holding quantile `q` (`0..=1`); `None` without samples or
    /// when it falls in the open last bucket (see [`max_ns`](Self::max_ns)).
    pub fn quantile_bound_us(&self, q: f64) -> Option<u64> {
        if self.count == 0 {
            return None;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // clamped, rounded up
        #[allow(clippy::cast_precision_loss)] // counts far below 2^52
        let rank = ((q.clamp(0.0, 1.0) * self.count as f64).ceil() as u64).max(1);
        let mut seen = 0;
        for (i, n) in self.histogram.iter().enumerate() {
            seen += n;
            if seen >= rank {
                return LATENCY_BUCKETS_US.get(i).copied();
            }
        }
        None
    }
}

/// Pool counters since creation or the last [`RtWorkerPool::reset_telemetry`]. Fields are read
/// one by one, so a snapshot taken during a run may be slightly inconsistent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PoolTelemetry {
    /// [`RtWorkerPool::run`] calls that used the workers (not inline-only, not zero workers).
    pub runs: u64,
    /// `run` calls that ran inline only because another `run` was active.
    pub inline_runs: u64,
    /// Worker joins.
    pub joins: u64,
    /// Times a worker parked after its idle spin.
    pub parks: u64,
    /// Parked workers woken by `run` or [`RtJobCtx::wake_helpers`].
    pub wakes: u64,
    /// Times the runner parked waiting for participants to leave.
    pub runner_parks: u64,
    /// Woken (parked) worker: wake call → the worker runs again.
    pub wake_latency: LatencyStats,
    /// Gate opened by `run` → a worker joined (spinning or woken).
    pub join_latency: LatencyStats,
}

/// Atomic accumulator behind [`LatencyStats`].
#[derive(Default)]
struct LatencyCounters {
    count: AtomicU64,
    sum_ns: AtomicU64,
    max_ns: AtomicU64,
    histogram: [AtomicU64; BUCKETS],
}

impl LatencyCounters {
    /// RT-safe: relaxed atomic adds.
    fn record(&self, ns: u64) {
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_ns.fetch_add(ns, Ordering::Relaxed);
        self.max_ns.fetch_max(ns, Ordering::Relaxed);
        let us = ns / 1_000;
        let bucket = LATENCY_BUCKETS_US
            .iter()
            .position(|&b| us < b || (us == b && ns.is_multiple_of(1_000)))
            .unwrap_or(BUCKETS - 1);
        self.histogram[bucket].fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> LatencyStats {
        LatencyStats {
            count: self.count.load(Ordering::Relaxed),
            sum_ns: self.sum_ns.load(Ordering::Relaxed),
            max_ns: self.max_ns.load(Ordering::Relaxed),
            histogram: core::array::from_fn(|i| self.histogram[i].load(Ordering::Relaxed)),
        }
    }

    fn reset(&self) {
        self.count.store(0, Ordering::Relaxed);
        self.sum_ns.store(0, Ordering::Relaxed);
        self.max_ns.store(0, Ordering::Relaxed);
        for h in &self.histogram {
            h.store(0, Ordering::Relaxed);
        }
    }
}

/// Pool counters, on their own cache lines (away from the gate).
#[derive(Default)]
#[repr(align(128))]
struct Telemetry {
    runs: AtomicU64,
    inline_runs: AtomicU64,
    joins: AtomicU64,
    parks: AtomicU64,
    wakes: AtomicU64,
    runner_parks: AtomicU64,
    /// [`HostTime`] nanoseconds when the current run opened the gate.
    opened_at: AtomicU64,
    wake_latency: LatencyCounters,
    join_latency: LatencyCounters,
}

impl Telemetry {
    fn snapshot(&self) -> PoolTelemetry {
        PoolTelemetry {
            runs: self.runs.load(Ordering::Relaxed),
            inline_runs: self.inline_runs.load(Ordering::Relaxed),
            joins: self.joins.load(Ordering::Relaxed),
            parks: self.parks.load(Ordering::Relaxed),
            wakes: self.wakes.load(Ordering::Relaxed),
            runner_parks: self.runner_parks.load(Ordering::Relaxed),
            wake_latency: self.wake_latency.snapshot(),
            join_latency: self.join_latency.snapshot(),
        }
    }

    fn reset(&self) {
        for c in [
            &self.runs,
            &self.inline_runs,
            &self.joins,
            &self.parks,
            &self.wakes,
            &self.runner_parks,
        ] {
            c.store(0, Ordering::Relaxed);
        }
        self.wake_latency.reset();
        self.join_latency.reset();
    }
}

/// Nanoseconds from `earlier` (HostTime nanoseconds) to now, 0 if the clock went backwards.
#[inline]
fn since(earlier: u64) -> u64 {
    HostTime::now().as_nanos().saturating_sub(earlier)
}

type JobPtr = NonNull<dyn RtJob + 'static>;

struct PoolShared {
    gate: AtomicU64,
    /// Workers allowed to join the current run.
    allowed: AtomicUsize,
    /// Job of the current run. Written only by the runner while the gate is closed and no
    /// participant is active; read by participants after a successful join.
    job: UnsafeCell<Option<JobPtr>>,
    /// Single-runner flag.
    running: AtomicBool,
    /// 1 while the runner is parked waiting for participants to leave.
    runner_waiting: AtomicU32,
    panicked: AtomicBool,
    stop: AtomicBool,
    slots: Box<[Slot]>,
    spin: Duration,
    telemetry: Telemetry,
    /// Mirror of `group.generation` for the workers' cheap idle-loop check.
    group_generation: AtomicU64,
    group: Mutex<GroupState>,
    group_acked: Condvar,
}

/// Promotion settings shared by the workers, changed by [`RtWorkerPool::set_audio_group`].
struct GroupState {
    generation: u64,
    options: PromoteOptions,
    workgroup: Option<AudioWorkgroup>,
    /// Workers that applied `generation`.
    acks: usize,
    /// Per-worker promotion result, index `i` for worker `i + 1`.
    reports: Vec<Result<PromotionReport, PromoteError>>,
}

// SAFETY: all fields are atomics or `Sync` std types except `job`, whose accesses are ordered by the gate protocol
// (runner writes before opening / after the last leave; participants read between join and
// leave). The job itself is `Sync`.
unsafe impl Sync for PoolShared {}
// SAFETY: the raw job pointer is only dereferenced under the protocol above.
unsafe impl Send for PoolShared {}

impl PoolShared {
    fn workers(&self) -> usize {
        self.slots.len()
    }

    /// Raises the number of workers allowed to join the current run by `n` (capped).
    fn allow_more(&self, n: usize) {
        let max = self.workers();
        let _ = self
            .allowed
            // SeqCst: pairs with parking workers (Dekker on `allowed` and their slot state).
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |a| {
                Some(a.saturating_add(n).min(max))
            });
    }

    /// Wakes up to `n` parked workers, lowest index first. RT-safe.
    fn wake_parked(&self, n: usize) -> usize {
        let mut woken = 0;
        let mut now = 0u64;
        for slot in self.slots.iter() {
            if woken == n {
                break;
            }
            if slot.state.load(Ordering::Relaxed) != PARKED {
                continue;
            }
            if now == 0 {
                now = HostTime::now().as_nanos().max(1);
            }
            // Published to the worker by the SeqCst CAS below. A failed CAS leaves a stale
            // value that the worker clears before it parks next.
            slot.woken_at.store(now, Ordering::Relaxed);
            if slot
                .state
                .compare_exchange(PARKED, AWAKE, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                wait::wake_one(&slot.state);
                woken += 1;
            }
        }
        if woken > 0 {
            self.telemetry
                .wakes
                .fetch_add(woken as u64, Ordering::Relaxed);
        }
        woken
    }

    /// Tries to join the run identified by `epoch`. Returns `false` if the gate closed, the epoch
    /// changed or enough workers joined.
    fn try_join(&self, epoch: u64) -> bool {
        let mut gate = self.gate.load(Ordering::Acquire);
        loop {
            if gate & OPEN == 0 || epoch_of(gate) != epoch {
                return false;
            }
            if joined_of(gate) >= self.allowed.load(Ordering::Acquire) {
                return false;
            }
            match self.gate.compare_exchange_weak(
                gate,
                gate + ACTIVE_ONE + JOINED_ONE,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(current) => gate = current,
            }
        }
    }

    /// Leaves the current run; the last participant after close wakes a parked runner.
    fn leave(&self) {
        let previous = self.gate.fetch_sub(ACTIVE_ONE, Ordering::SeqCst);
        if previous & ACTIVE_MASK == ACTIVE_ONE
            && previous & OPEN == 0
            && self.runner_waiting.swap(0, Ordering::SeqCst) == 1
        {
            wait::wake_one(&self.runner_waiting);
        }
    }

    /// Closes the gate and waits (spin, then park) until no participant is active. Returns the
    /// number of workers that joined.
    fn close_and_wait(&self) -> usize {
        let previous = self.gate.fetch_and(!OPEN, Ordering::SeqCst);
        let joined = joined_of(previous);
        if previous & ACTIVE_MASK == 0 {
            return joined;
        }
        let start = HostTime::now();
        let mut spins = 0u32;
        loop {
            if self.gate.load(Ordering::Acquire) & ACTIVE_MASK == 0 {
                return joined;
            }
            core::hint::spin_loop();
            spins = spins.wrapping_add(1);
            if spins.is_multiple_of(64) && start.elapsed() >= self.spin {
                break;
            }
        }
        self.telemetry.runner_parks.fetch_add(1, Ordering::Relaxed);
        loop {
            self.runner_waiting.store(1, Ordering::SeqCst);
            if self.gate.load(Ordering::SeqCst) & ACTIVE_MASK == 0 {
                self.runner_waiting.store(0, Ordering::Relaxed);
                return joined;
            }
            wait::wait(&self.runner_waiting, 1);
        }
    }

    fn group(&self) -> MutexGuard<'_, GroupState> {
        // A panic while holding the lock leaves plain data behind; keep going.
        self.group.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Worker side of [`RtWorkerPool::set_audio_group`]: re-promotes worker `index` if the
    /// platform needs it, records the report and acknowledges. Not RT-safe (lock, system calls).
    fn apply_group(
        &self,
        index: usize,
        promotion: Result<Promotion, PromoteError>,
    ) -> (u64, Result<Promotion, PromoteError>) {
        let (generation, options, workgroup) = {
            let g = self.group();
            (g.generation, g.options, g.workgroup.clone())
        };
        let promotion = if cfg!(all(target_vendor = "apple", not(miri))) {
            // Leave the old workgroup and policy before joining the new one.
            drop(promotion);
            promote_current_thread_in(&options, workgroup.as_ref())
        } else {
            promotion
        };
        let mut g = self.group();
        g.reports[index - 1] = promotion.as_ref().map(|p| *p.report()).map_err(|e| *e);
        if g.generation == generation {
            g.acks += 1;
        }
        drop(g);
        self.group_acked.notify_all();
        (generation, promotion)
    }

    /// Ends the current run: close, wait for participants, clear the job, release the runner
    /// flag. Returns `(joined, worker_panicked)`.
    fn finish(&self) -> (usize, bool) {
        let joined = self.close_and_wait();
        // SAFETY: the gate is closed and no participant is active.
        unsafe { *self.job.get() = None };
        let panicked = self.panicked.load(Ordering::Relaxed);
        self.running.store(false, Ordering::Release);
        (joined, panicked)
    }
}

/// Fixed pool of RT worker threads. Create and drop off the audio thread.
pub struct RtWorkerPool {
    shared: Arc<PoolShared>,
    threads: Vec<JoinHandle<()>>,
}

impl RtWorkerPool {
    /// Spawns and promotes the workers. Not RT-safe; blocks until every worker has started.
    pub fn new(config: RtWorkerPoolConfig) -> Result<Self, RtPoolError> {
        crate::no_alloc::note_blocking_call();
        if config.workers > MAX_WORKERS {
            return Err(RtPoolError::TooManyWorkers(config.workers));
        }
        let shared = Arc::new(PoolShared {
            gate: AtomicU64::new(0),
            allowed: AtomicUsize::new(0),
            job: UnsafeCell::new(None),
            running: AtomicBool::new(false),
            runner_waiting: AtomicU32::new(0),
            panicked: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            slots: (0..config.workers)
                .map(|_| Slot {
                    state: AtomicU32::new(AWAKE),
                    woken_at: AtomicU64::new(0),
                })
                .collect(),
            spin: config.spin,
            telemetry: Telemetry::default(),
            group_generation: AtomicU64::new(0),
            group: Mutex::new(GroupState {
                generation: 0,
                options: config.promote,
                workgroup: None,
                acks: 0,
                reports: Vec::with_capacity(config.workers),
            }),
            group_acked: Condvar::new(),
        });
        let mut pool = Self {
            shared: shared.clone(),
            threads: Vec::with_capacity(config.workers),
        };
        let mut options = config.promote;
        for index in 1..=config.workers {
            let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
            let worker_shared = shared.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("{}-{index}", config.name))
                .spawn(move || worker_main(&worker_shared, index, &options, &started_tx));
            match spawned {
                Ok(handle) => pool.threads.push(handle),
                // Dropping `pool` stops the workers spawned so far.
                Err(e) => return Err(RtPoolError::Spawn(e)),
            }
            let report = started_rx.recv().unwrap_or(Err(PromoteError::Unsupported));
            if let Ok(r) = &report {
                // Later workers join the first worker's MMCSS task.
                options.mmcss_task_index = options.mmcss_task_index.or(r.mmcss_task_index);
            }
            shared.group().reports.push(report);
        }
        shared.group().options = options;
        Ok(pool)
    }

    /// Number of worker threads (participant indices are `0..=num_workers()`).
    #[inline]
    pub fn num_workers(&self) -> usize {
        self.shared.workers()
    }

    /// Per-worker promotion result, index `i` for worker `i + 1` (updated by
    /// [`set_audio_group`](Self::set_audio_group)). Not RT-safe (lock, allocation).
    pub fn promotion_status(&self) -> Vec<Result<PromotionReport, PromoteError>> {
        self.shared.group().reports.clone()
    }

    /// Moves the workers into the audio device's workgroup `workgroup` (Apple; `None` leaves it)
    /// with the time-constraint `period` of the new buffer size (`None`: the default), as when a
    /// stream opens or the device or buffer size changes. Non-RT; blocks until every worker has
    /// applied it between jobs, so never call it from inside an [`RtJob`] of this pool. Elsewhere
    /// the workers' promotion depends on neither and is kept; the call still synchronises.
    /// Results: [`promotion_status`](Self::promotion_status).
    pub fn set_audio_group(&self, workgroup: Option<AudioWorkgroup>, period: Option<Duration>) {
        crate::no_alloc::note_blocking_call();
        let shared = &*self.shared;
        let mut g = shared.group();
        g.generation += 1;
        g.options.period = period;
        g.workgroup = workgroup;
        g.acks = 0;
        let generation = g.generation;
        // SeqCst: pairs with parking workers (Dekker on the generation and their slot state).
        shared.group_generation.store(generation, Ordering::SeqCst);
        for slot in shared.slots.iter() {
            if slot
                .state
                .compare_exchange(PARKED, AWAKE, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                wait::wake_one(&slot.state);
            }
        }
        // A newer call takes over the wait for its own generation.
        while g.acks < shared.workers() && g.generation == generation {
            g = shared
                .group_acked
                .wait(g)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Counters and wake/join latency histograms (see the module docs).
    pub fn telemetry(&self) -> PoolTelemetry {
        self.shared.telemetry.snapshot()
    }

    /// Zeroes the [`telemetry`](Self::telemetry) counters. Call between runs (a concurrent run
    /// may record into the old and the new period).
    pub fn reset_telemetry(&self) {
        self.shared.telemetry.reset();
    }

    /// MMCSS task index shared by the workers (Windows); pass it to the audio callback's
    /// [`PromoteOptions::mmcss_task_index`] so callback and workers form one task. Not RT-safe
    /// (lock).
    pub fn mmcss_task_index(&self) -> Option<u32> {
        self.shared
            .group()
            .reports
            .iter()
            .find_map(|p| p.as_ref().ok().and_then(|r| r.mmcss_task_index))
    }

    /// Runs `job` on the caller (index 0) plus up to `helpers` workers, and returns once every
    /// participant has returned from [`RtJob::run`]. RT-safe: no allocation, no lock; may park
    /// on the pool's wait address while helpers finish. Callable from non-RT threads (offline).
    ///
    /// If another thread is inside `run` on this pool, the job runs on the caller only and the
    /// report says `inline_only`. A panic in the caller's own `RtJob::run` propagates after all
    /// participants have left.
    pub fn run(&self, job: &dyn RtJob, helpers: usize) -> RunReport {
        let shared = &*self.shared;
        if shared.running.swap(true, Ordering::Acquire) {
            shared.telemetry.inline_runs.fetch_add(1, Ordering::Relaxed);
            job.run(&RtJobCtx {
                index: 0,
                pool: None,
            });
            return RunReport {
                inline_only: true,
                ..RunReport::default()
            };
        }
        if shared.workers() == 0 {
            /// Releases the runner flag, also when the job panics.
            struct Release<'a>(&'a AtomicBool);
            impl Drop for Release<'_> {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _release = Release(&shared.running);
            job.run(&RtJobCtx {
                index: 0,
                pool: None,
            });
            return RunReport::default();
        }

        let erased: NonNull<dyn RtJob + '_> = NonNull::from(job);
        // SAFETY: only the lifetime is erased. The pointer is used by participants strictly
        // between their join and leave, and `finish` (also on unwind, via `Finish`) returns only
        // after every participant has left and clears the slot before `run` returns.
        let erased: JobPtr = unsafe { core::mem::transmute(erased) };
        // SAFETY: `running` gives exclusive runner rights, the gate is closed and no participant
        // is active (invariant between runs), so nobody else accesses the slot.
        unsafe { *shared.job.get() = Some(erased) };
        shared.panicked.store(false, Ordering::Relaxed);
        shared
            .allowed
            .store(helpers.min(shared.workers()), Ordering::Relaxed);
        let epoch = epoch_of(shared.gate.load(Ordering::Relaxed)).wrapping_add(1);
        shared.telemetry.runs.fetch_add(1, Ordering::Relaxed);
        // Released to joiners by the SeqCst gate store below.
        shared
            .telemetry
            .opened_at
            .store(HostTime::now().as_nanos(), Ordering::Relaxed);
        // SeqCst: publishes the job (release) and pairs with parking workers (Dekker on the gate
        // and their slot state).
        shared
            .gate
            .store((epoch << EPOCH_SHIFT) | OPEN, Ordering::SeqCst);
        shared.wake_parked(helpers);

        /// Closes the run on every exit path, including a panic in the caller's `RtJob::run`.
        struct Finish<'a> {
            shared: &'a PoolShared,
            armed: bool,
        }
        impl Drop for Finish<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.shared.finish();
                }
            }
        }

        let mut guard = Finish {
            shared,
            armed: true,
        };
        job.run(&RtJobCtx {
            index: 0,
            pool: Some(shared),
        });
        guard.armed = false;
        let (joined, worker_panicked) = shared.finish();
        RunReport {
            joined,
            inline_only: false,
            worker_panicked,
        }
    }
}

fn worker_main(
    shared: &PoolShared,
    index: usize,
    options: &PromoteOptions,
    started: &std::sync::mpsc::SyncSender<Result<PromotionReport, PromoteError>>,
) {
    let _ftz = DenormalGuard::new();
    let mut promotion = promote_current_thread_in(options, None);
    let _ = started.send(promotion.as_ref().map(|p| *p.report()).map_err(|e| *e));
    let mut seen_group = 0u64;
    let mut rt = Some(RtScope::enter());
    let slot = &shared.slots[index - 1];
    let ctx = RtJobCtx {
        index,
        pool: Some(shared),
    };
    let mut seen_epoch = 0u64;

    // Returns the epoch of an open run this worker has not served yet.
    let pending = |seen: u64| {
        let gate = shared.gate.load(Ordering::Acquire);
        (gate & OPEN != 0 && epoch_of(gate) != seen).then(|| epoch_of(gate))
    };

    'outer: loop {
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        if shared.group_generation.load(Ordering::Acquire) != seen_group {
            // Rare and between jobs: leave the RT scope for the lock and system calls.
            drop(rt.take());
            (seen_group, promotion) = shared.apply_group(index, promotion);
            rt = Some(RtScope::enter());
            continue;
        }
        // Not admitted (yet) falls through to spinning: `wake_helpers` may raise the limit.
        if let Some(epoch) = pending(seen_epoch)
            && shared.try_join(epoch)
        {
            seen_epoch = epoch;
            let telemetry = &shared.telemetry;
            telemetry.joins.fetch_add(1, Ordering::Relaxed);
            telemetry
                .join_latency
                .record(since(telemetry.opened_at.load(Ordering::Relaxed)));
            // SAFETY: joined → the runner published the job before opening the gate (we acquired
            // it through the gate) and keeps it alive until we leave.
            let job = unsafe { (*shared.job.get()).map(|p| &*p.as_ptr()) };
            let panicked =
                job.is_some_and(|job| catch_unwind(AssertUnwindSafe(|| job.run(&ctx))).is_err());
            if panicked {
                shared.panicked.store(true, Ordering::Relaxed);
            }
            shared.leave();
            continue;
        }

        // Idle: bounded spin.
        let start = HostTime::now();
        let mut spins = 0u32;
        loop {
            core::hint::spin_loop();
            spins = spins.wrapping_add(1);
            if spins.is_multiple_of(32) {
                if shared.stop.load(Ordering::Relaxed) {
                    break 'outer;
                }
                if shared.group_generation.load(Ordering::Relaxed) != seen_group {
                    continue 'outer;
                }
                if pending(seen_epoch).is_some_and(|_| {
                    joined_of(shared.gate.load(Ordering::Relaxed))
                        < shared.allowed.load(Ordering::Relaxed)
                }) {
                    continue 'outer;
                }
                if start.elapsed() >= shared.spin {
                    break;
                }
            }
        }

        // Park. SeqCst store + load pairs with the runner's gate store + slot CAS.
        slot.woken_at.store(0, Ordering::Relaxed);
        slot.state.store(PARKED, Ordering::SeqCst);
        let gate = shared.gate.load(Ordering::SeqCst);
        let admissible = gate & OPEN != 0
            && epoch_of(gate) != seen_epoch
            && joined_of(gate) < shared.allowed.load(Ordering::SeqCst);
        if admissible
            || shared.stop.load(Ordering::SeqCst)
            || shared.group_generation.load(Ordering::SeqCst) != seen_group
        {
            slot.state.store(AWAKE, Ordering::Relaxed);
            continue;
        }
        shared.telemetry.parks.fetch_add(1, Ordering::Relaxed);
        while slot.state.load(Ordering::Acquire) == PARKED {
            wait::wait(&slot.state, PARKED);
        }
        let woken_at = slot.woken_at.load(Ordering::Relaxed);
        if woken_at != 0 {
            shared.telemetry.wake_latency.record(since(woken_at));
        }
    }
    drop(rt);
    drop(promotion);
}

impl Drop for RtWorkerPool {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        for slot in self.shared.slots.iter() {
            slot.state.store(AWAKE, Ordering::SeqCst);
            wait::wake_one(&slot.state);
        }
        for t in self.threads.drain(..) {
            // A panicking worker already reported through the panic hook.
            let _ = t.join();
        }
    }
}

impl fmt::Debug for RtWorkerPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtWorkerPool")
            .field("workers", &self.num_workers())
            .field("mmcss_task_index", &self.mmcss_task_index())
            .finish()
    }
}

#[cfg(all(test, not(feature = "loom")))]
#[allow(clippy::expect_used, clippy::unwrap_used)] // test helpers
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::Mutex;
    use std::sync::mpsc;

    fn pool(workers: usize) -> RtWorkerPool {
        RtWorkerPool::new(RtWorkerPoolConfig {
            workers,
            name: "test-pool".into(),
            ..RtWorkerPoolConfig::default()
        })
        .expect("pool")
    }

    /// Runs `f` on a thread and fails (instead of hanging) if it does not finish in time.
    fn with_timeout<T: Send + 'static>(secs: u64, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        // Under Miri with `-Zmiri-disable-isolation` the clock is the host's wall clock, and on a
        // loaded machine the interpreter alone can use up 30 s; a hang still fails, just later.
        let secs = if cfg!(miri) { secs * 20 } else { secs };
        rx.recv_timeout(Duration::from_secs(secs))
            .expect("pool operation hung")
    }

    #[test]
    fn work_is_done_exactly_once_and_indices_are_valid() {
        with_timeout(30, || {
            let pool = pool(3);
            assert_eq!(pool.num_workers(), 3);
            // Miri interprets ~1000× slower and its virtual clock runs out the timeout.
            let rounds = if cfg!(miri) { 12 } else { 200 };
            for round in 0..rounds {
                let next = AtomicUsize::new(0);
                let done: Vec<AtomicUsize> = (0..64).map(|_| AtomicUsize::new(0)).collect();
                let seen = Mutex::new(Vec::new());
                let job = |ctx: &RtJobCtx<'_>| {
                    seen.lock().unwrap().push(ctx.worker_index());
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= done.len() {
                            break;
                        }
                        done[i].fetch_add(1, Ordering::Relaxed);
                        std::hint::black_box((0..200).sum::<u32>());
                    }
                };
                let helpers = round % 4;
                let report = pool.run(&job, helpers);
                assert!(!report.inline_only);
                assert!(report.joined <= helpers, "{report:?} helpers {helpers}");
                assert!(done.iter().all(|d| d.load(Ordering::Relaxed) == 1));
                let seen = seen.into_inner().unwrap();
                assert_eq!(seen.len(), report.joined + 1);
                assert!(seen.contains(&0));
                assert!(seen.iter().all(|&i| i <= 3));
                assert_eq!(seen.iter().collect::<HashSet<_>>().len(), seen.len());
            }
        });
    }

    #[test]
    fn helpers_join_when_work_is_long() {
        with_timeout(30, || {
            let pool = pool(2);
            let joined_any = (0..50).any(|_| {
                let job = |_: &RtJobCtx<'_>| std::thread::sleep(Duration::from_millis(2));
                pool.run(&job, 2).joined > 0
            });
            assert!(joined_any, "parked workers must be woken and join");
        });
    }

    #[test]
    fn wake_helpers_from_inside_the_job() {
        with_timeout(30, || {
            let pool = pool(2);
            let arrived = AtomicUsize::new(0);
            let job = |ctx: &RtJobCtx<'_>| {
                if ctx.worker_index() == 0 {
                    std::thread::sleep(Duration::from_millis(5)); // let workers park
                    ctx.wake_helpers(2);
                    let start = HostTime::now();
                    while arrived.load(Ordering::Acquire) == 0
                        && start.elapsed() < Duration::from_secs(5)
                    {
                        std::hint::spin_loop();
                    }
                } else {
                    arrived.fetch_add(1, Ordering::Release);
                }
            };
            let report = pool.run(&job, 0);
            assert!(report.joined >= 1, "{report:?}");
            assert!(arrived.load(Ordering::Relaxed) >= 1);
        });
    }

    #[test]
    fn concurrent_run_falls_back_to_inline() {
        with_timeout(30, || {
            let pool = Arc::new(pool(1));
            let inside = Arc::new(AtomicBool::new(false));
            let release = Arc::new(AtomicBool::new(false));
            let p = pool.clone();
            let (i2, r2) = (inside.clone(), release.clone());
            let first = std::thread::spawn(move || {
                let job = |ctx: &RtJobCtx<'_>| {
                    if ctx.worker_index() == 0 {
                        i2.store(true, Ordering::Release);
                        while !r2.load(Ordering::Acquire) {
                            std::thread::yield_now();
                        }
                    }
                };
                p.run(&job, 0)
            });
            while !inside.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            let ran = AtomicBool::new(false);
            let report = pool.run(
                &|ctx: &RtJobCtx<'_>| {
                    assert_eq!(ctx.worker_index(), 0);
                    assert_eq!(ctx.wake_helpers(1), 0);
                    ran.store(true, Ordering::Relaxed);
                },
                1,
            );
            assert!(report.inline_only);
            assert!(ran.load(Ordering::Relaxed));
            release.store(true, Ordering::Release);
            assert!(!first.join().unwrap().inline_only);
        });
    }

    #[test]
    fn worker_panic_is_contained() {
        with_timeout(30, || {
            let pool = pool(2);
            let mut panicked = false;
            for _ in 0..50 {
                let job = |ctx: &RtJobCtx<'_>| {
                    if ctx.worker_index() == 0 {
                        std::thread::sleep(Duration::from_millis(2));
                    } else {
                        panic!("injected worker panic");
                    }
                };
                let report = pool.run(&job, 2);
                panicked |= report.worker_panicked;
                assert_eq!(report.worker_panicked, report.joined > 0);
            }
            assert!(panicked);
            // Still serves jobs afterwards.
            let count = AtomicUsize::new(0);
            pool.run(
                &|_: &RtJobCtx<'_>| {
                    count.fetch_add(1, Ordering::Relaxed);
                },
                2,
            );
            assert!(count.load(Ordering::Relaxed) >= 1);
        });
    }

    #[test]
    fn caller_panic_waits_for_participants() {
        with_timeout(30, || {
            let pool = pool(2);
            let leaving = AtomicUsize::new(0);
            let result = catch_unwind(AssertUnwindSafe(|| {
                pool.run(
                    &|ctx: &RtJobCtx<'_>| {
                        if ctx.worker_index() == 0 {
                            std::thread::sleep(Duration::from_millis(2));
                            panic!("caller panic");
                        }
                        leaving.fetch_add(1, Ordering::Relaxed);
                    },
                    2,
                )
            }));
            assert!(result.is_err());
            // The pool is usable again: the runner flag was released by the unwind guard.
            assert!(!pool.run(&|_: &RtJobCtx<'_>| {}, 1).inline_only);
        });
    }

    #[test]
    fn a_panicking_job_releases_a_pool_without_workers() {
        with_timeout(30, || {
            let pool = pool(0);
            let result = catch_unwind(AssertUnwindSafe(|| {
                pool.run(&|_: &RtJobCtx<'_>| panic!("job panic"), 0)
            }));
            assert!(result.is_err());
            assert!(!pool.run(&|_: &RtJobCtx<'_>| {}, 0).inline_only);
        });
    }

    #[test]
    fn zero_workers_and_drop_with_parked_workers() {
        with_timeout(30, || {
            let empty = pool(0);
            let ran = AtomicBool::new(false);
            let r = empty.run(
                &|ctx: &RtJobCtx<'_>| {
                    assert_eq!(ctx.wake_helpers(3), 0);
                    ran.store(true, Ordering::Relaxed);
                },
                3,
            );
            assert_eq!(r, RunReport::default());
            assert!(ran.load(Ordering::Relaxed));

            let p = pool(4);
            std::thread::sleep(Duration::from_millis(5)); // workers park
            drop(p);
        });
    }

    #[test]
    fn latency_buckets_and_quantiles() {
        let c = LatencyCounters::default();
        for ns in [5_000, 10_000, 10_001, 30_000, 3_000_000] {
            c.record(ns);
        }
        let s = c.snapshot();
        assert_eq!(s.count, 5);
        assert_eq!(s.max_ns, 3_000_000);
        assert_eq!(s.mean_ns(), 3_055_001 / 5);
        // 5 µs and exactly 10 µs → ≤10; 10.001 µs → ≤25; 30 µs → ≤50; 3 ms → open bucket.
        assert_eq!(s.histogram[0], 2);
        assert_eq!(s.histogram[1], 1);
        assert_eq!(s.histogram[2], 1);
        assert_eq!(s.histogram[BUCKETS - 1], 1);
        assert_eq!(s.quantile_bound_us(0.4), Some(10));
        assert_eq!(s.quantile_bound_us(0.8), Some(50));
        assert_eq!(s.quantile_bound_us(1.0), None);
        assert_eq!(LatencyStats::default().quantile_bound_us(0.5), None);
        c.reset();
        assert_eq!(c.snapshot(), LatencyStats::default());
    }

    #[test]
    fn telemetry_counts_parks_wakes_and_joins() {
        with_timeout(30, || {
            let pool = pool(2);
            // Let both workers finish their idle spin and park. No wall-clock assert:
            // `with_timeout` bounds the wait.
            while pool.telemetry().parks < 2 {
                std::thread::sleep(Duration::from_millis(1));
            }
            pool.reset_telemetry();
            let job = |_ctx: &RtJobCtx<'_>| std::thread::sleep(Duration::from_millis(20));
            let joined = pool.run(&job, 2).joined;
            let t = pool.telemetry();
            // Counts only, no timing: whether a woken worker joins in time depends on load.
            assert_eq!(t.runs, 1, "{t:?}");
            assert_eq!(t.inline_runs, 0);
            assert!(t.wakes >= 1, "both workers were parked: {t:?}");
            assert!(joined <= 2);
            assert_eq!(t.join_latency.count, t.joins, "{t:?}");
            assert!(t.wake_latency.count <= t.wakes, "{t:?}");
            assert_eq!(
                t.wake_latency.histogram.iter().sum::<u64>(),
                t.wake_latency.count
            );
            pool.reset_telemetry();
            assert_eq!(pool.telemetry(), PoolTelemetry::default());
        });
    }

    #[test]
    fn set_audio_group_reaches_parked_and_busy_workers() {
        with_timeout(30, || {
            let pool = Arc::new(pool(3));
            let before = pool.promotion_status();
            std::thread::sleep(Duration::from_millis(5)); // let workers park
            pool.set_audio_group(None, Some(Duration::from_millis(5)));
            pool.set_audio_group(None, None);

            // A worker inside a long job acknowledges once the job returns.
            let release = Arc::new(AtomicBool::new(false));
            let runner = {
                let (pool, release) = (pool.clone(), release.clone());
                std::thread::spawn(move || {
                    let job = |ctx: &RtJobCtx<'_>| {
                        if ctx.worker_index() == 0 {
                            ctx.wake_helpers(3);
                        }
                        while !release.load(Ordering::Acquire) {
                            core::hint::spin_loop();
                        }
                    };
                    pool.run(&job, 3)
                })
            };
            let setter = {
                let pool = pool.clone();
                std::thread::spawn(move || pool.set_audio_group(None, None))
            };
            std::thread::sleep(Duration::from_millis(20));
            release.store(true, Ordering::Release);
            let report = runner.join().expect("runner");
            setter.join().expect("setter");
            assert!(!report.worker_panicked);

            // Still serves runs; off Apple the promotions are kept as they were.
            let counter = AtomicUsize::new(0);
            let job = |_ctx: &RtJobCtx<'_>| {
                counter.fetch_add(1, Ordering::Relaxed);
            };
            let report = pool.run(&job, 3);
            assert_eq!(counter.load(Ordering::Relaxed), report.joined + 1);
            let after = pool.promotion_status();
            assert_eq!(after.len(), 3);
            if !cfg!(target_vendor = "apple") {
                assert_eq!(before, after);
            }
        });
    }

    #[test]
    fn rejects_too_many_workers() {
        let err = RtWorkerPool::new(RtWorkerPoolConfig {
            workers: MAX_WORKERS + 1,
            ..RtWorkerPoolConfig::default()
        })
        .expect_err("too many");
        assert!(err.to_string().contains("at most"));
    }

    #[test]
    #[cfg(all(windows, not(miri)))]
    fn workers_share_one_mmcss_task() {
        let pool = pool(3);
        let index = pool.mmcss_task_index().expect("MMCSS task");
        for status in pool.promotion_status() {
            let report = status.as_ref().expect("promoted");
            assert_eq!(report.mmcss_task_index, Some(index));
            assert!(report.os_priority.expect("priority") >= 16);
        }
    }
}
