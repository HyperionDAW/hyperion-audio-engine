//! Parallel scheduling: worker-pool abstraction, the per-plan ready queue and the work loop.
//!
//! Every block, the callback thread resets the plan's dependency counters, queues the root
//! steps and asks the [`WorkerPool`] to run the work loop on itself (participant 0) and helpers:
//! with [`ParallelConfig::staged_wake`] only as many as the roots can feed, and more (up to
//! `width - 1`) as finished steps release successors into the ready queue
//! ([`PoolCtx::wake_helpers`]); otherwise all `width - 1` at once. A participant pops a ready step, runs it, and decrements the counters of
//! its successors; a successor whose counter reaches zero is run next by the same participant
//! (work-first) or pushed to the lock-free ready queue. Helpers that find no work for
//! [`ParallelConfig::helper_spin`] leave the block (the pool parks them); the callback thread
//! stays until every step is done. When [`ParallelConfig::inline_after`] of the block's
//! real-time budget has elapsed, helpers stop taking steps and the callback finishes the rest
//! inline.
//!
//! Ready steps are taken critical path first: roots and successor lists are ordered by their
//! bottom level (`compile`, cost hints from [`GraphModel::set_cost`](crate::GraphModel::set_cost))
//! and the queue hands them out in push order, so the costliest chains start earliest.
//!
//! The callback thread is the one participant that never leaves the block early and runs at the
//! callback's priority, so with [`ParallelConfig::handoff`] a helper whose finished step made a
//! successor ready hands that successor to the callback when the callback is idle (waiting on
//! the helper's chain) instead of running it itself: a helper that the OS delays between steps
//! then no longer stalls the rest of the chain. One slot holds `EMPTY`, `WAITING` (the callback
//! is idle) or the handed step; helpers only fill a `WAITING` slot.
//!
//! Each participant counts its idle time, the steps it ran and (helpers) when it took its first
//! step, in locals, and adds them to the plan's [`BlockTelemetry`] once when it leaves the block:
//! a few relaxed atomic adds per participant and block, two clock reads per idle stretch.
//!
//! Under the crate's `loom` feature the scheduler's atomics are loom types and `loom_model`
//! model-checks the ready queue, the dependency counters and the handoff slot with the callback
//! and two helpers (`cargo test -p hyperion-graph --features loom --lib loom_model`).
//!
//! Results do not depend on the number of threads or the interleaving: every consumer sums its
//! inputs in the plan's fixed order and each step's work only depends on its predecessors.

use core::cell::UnsafeCell;
use core::fmt;
#[cfg(not(feature = "loom"))]
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize};
use core::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "loom")]
use loom::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize};
use std::time::Duration;

use hyperion_rt::clock::HostTime;
use hyperion_rt::denormal::DenormalGuard;
use hyperion_rt::no_alloc::RtScope;
use hyperion_rt::pool::{RtJobCtx, RtWorkerPool};

use crate::exec::{BlockCtx, Scratch, run_step};
use crate::plan::Step;

/// A job run by a [`WorkerPool`]: called once per participant.
pub type PoolJob<'a> = dyn Fn(&PoolCtx<'_>) + Sync + 'a;

/// What a [`PoolJob`] knows about its participation in one [`WorkerPool::run`].
pub struct PoolCtx<'a> {
    participant: usize,
    waker: Option<&'a dyn Fn(usize) -> usize>,
}

impl<'a> PoolCtx<'a> {
    /// Context of participant `participant` (0 = the calling thread, `1..` = helpers);
    /// `waker(n)` admits up to `n` more helpers to the run and returns how many parked ones it
    /// woke (`None`: the pool cannot add helpers).
    pub fn new(participant: usize, waker: Option<&'a dyn Fn(usize) -> usize>) -> Self {
        Self { participant, waker }
    }

    /// Participant index: 0 for the calling thread, `1..=num_workers` for helpers.
    pub fn participant(&self) -> usize {
        self.participant
    }

    /// Admits up to `n` more helpers to the current run (bounded by the pool size) and wakes
    /// parked ones; returns the number woken (spinning helpers may join too). Real-time safe.
    pub fn wake_helpers(&self, n: usize) -> usize {
        match self.waker {
            Some(wake) if n > 0 => wake(n),
            _ => 0,
        }
    }
}

impl fmt::Debug for PoolCtx<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PoolCtx")
            .field("participant", &self.participant)
            .field("can_wake", &self.waker.is_some())
            .finish()
    }
}

/// Outcome of [`WorkerPool::run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PoolRun {
    /// Helpers that ran the job (besides the calling thread).
    pub joined: usize,
}

/// Threads that help the audio callback. Implemented for [`RtWorkerPool`] (promoted RT threads,
/// spin then park); other implementations can serve tests or offline rendering.
///
/// # Safety
/// The executor gives every participant index its own scratch memory and lets the participants
/// write the audio buffers and the node states of the block through raw pointers. An
/// implementation of [`run`](Self::run) must therefore guarantee that:
///
/// * within one run, each participant index is used for at most one call of the job, so no
///   index is ever active on two threads at once;
/// * participant 0 is called exactly once, on the thread that called `run`;
/// * `run` returns (or unwinds) only after every participant has returned from the job, and the
///   job is not called again after that;
/// * everything a participant did happens before `run` returns (the leave and the wait for it
///   synchronise, as with an acquire/release pair or a thread join).
///
/// Running fewer helpers than asked for is always allowed.
pub unsafe trait WorkerPool: Send + Sync {
    /// Helper threads available.
    fn num_workers(&self) -> usize;

    /// Runs `job` as participant 0 on the calling thread and as participants `1..` on pool
    /// threads, each at most once: `helpers` are admitted at the start and every
    /// [`PoolCtx::wake_helpers`] call admits more (never beyond `num_workers`). Returns after
    /// every participant returned. Real-time safe on the calling thread apart from waking parked
    /// helpers. A pool that cannot help (busy, shutting down) runs participant 0 alone.
    fn run(&self, job: &PoolJob<'_>, helpers: usize) -> PoolRun;
}

impl fmt::Debug for dyn WorkerPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerPool")
            .field("workers", &self.num_workers())
            .finish()
    }
}

/// Helper limit of [`ParallelConfig::max_helpers`] `None` ("automatic"). Measured on an
/// 8-core / 16-thread machine (one run): beyond 7 helpers
/// the mean block time stops falling and the 99th percentile grows.
pub const AUTO_MAX_HELPERS: usize = 7;

/// Scheduling knobs of the parallel executor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParallelConfig {
    /// Sample rate (converts block length into the real-time budget).
    pub sample_rate: f64,
    /// Plans with fewer steps run serially (waking helpers costs more). Default 8.
    pub min_steps: usize,
    /// How long an idle helper keeps looking for work before it leaves the block. Default 50 µs.
    pub helper_spin: Duration,
    /// Fraction of the block's real-time duration after which helpers stop taking steps and the
    /// callback thread finishes the block inline. `None` (offline rendering) never cuts over.
    /// Default `Some(0.75)`.
    pub inline_after: Option<f64>,
    /// Wake helpers in stages: at the start only as many as the root steps can keep busy, then
    /// more whenever finished steps push ready successors, so narrow stretches of a plan do not
    /// wake threads that would only spin and leave. `false` wakes every helper at the start.
    /// Default `true`.
    pub staged_wake: bool,
    /// Most helpers one block may use; pool threads beyond it stay parked. `None` (default,
    /// "automatic") uses [`AUTO_MAX_HELPERS`]. Either way a block never uses more helpers than
    /// the pool has, than the plan's [`width`](crate::PlanStats::width) − 1 or its average
    /// [`parallelism`](crate::PlanStats::parallelism) − 1.
    pub max_helpers: Option<usize>,
    /// Hand a helper's ready continuation to the callback thread when the callback is idle
    /// (see the module documentation). Default `true`.
    pub handoff: bool,
}

impl ParallelConfig {
    /// Defaults for `sample_rate`.
    pub fn new(sample_rate: f64) -> Self {
        Self {
            sample_rate,
            min_steps: 8,
            helper_spin: Duration::from_micros(50),
            inline_after: Some(0.75),
            staged_wake: true,
            max_helpers: None,
            handoff: true,
        }
    }

    /// The helper limit in effect: `max_helpers`, or [`AUTO_MAX_HELPERS`] when automatic.
    pub fn helper_limit(&self) -> usize {
        self.max_helpers.unwrap_or(AUTO_MAX_HELPERS)
    }

    /// Offline rendering: no deadline cut-over.
    #[must_use]
    pub fn offline(mut self) -> Self {
        self.inline_after = None;
        self
    }
}

/// Cache-line padding against false sharing between the hot counters.
#[repr(align(64))]
#[derive(Debug, Default)]
struct Padded<T>(T);

/// What the participants of one parallel block reported (see [`ExecCounters`]).
///
/// [`ExecCounters`]: crate::ExecCounters
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BlockTelemetry {
    /// Nanoseconds the callback thread spent with no ready step while steps were still running
    /// elsewhere (waiting on the critical path or on a helper's chain).
    pub callback_idle_ns: u64,
    /// Nanoseconds helpers spent looking for work, summed over helpers (includes the final
    /// [`ParallelConfig::helper_spin`] before leaving).
    pub helper_idle_ns: u64,
    /// Steps run by helpers (the callback ran the rest).
    pub helper_steps: u64,
    /// Helpers that ran at least one step.
    pub helpers_working: u64,
    /// Latest first step of a helper, in nanoseconds after the block started (wake-up latency
    /// plus staged admission; 0 when no helper ran a step).
    pub helper_first_step_max_ns: u64,
    /// First-step delays summed over helpers that ran a step.
    pub helper_first_step_ns: u64,
    /// Ready continuations helpers handed to the idle callback thread.
    pub handoffs: u64,
}

#[derive(Debug, Default)]
struct TelemetryCells {
    callback_idle_ns: AtomicU64,
    helper_idle_ns: AtomicU64,
    helper_steps: AtomicU64,
    helpers_working: AtomicU64,
    helper_first_step_max_ns: AtomicU64,
    helper_first_step_ns: AtomicU64,
    handoffs: AtomicU64,
}

impl TelemetryCells {
    fn reset(&self) {
        for c in [
            &self.callback_idle_ns,
            &self.helper_idle_ns,
            &self.helper_steps,
            &self.helpers_working,
            &self.helper_first_step_max_ns,
            &self.helper_first_step_ns,
            &self.handoffs,
        ] {
            c.store(0, Ordering::Relaxed);
        }
    }

    fn snapshot(&self) -> BlockTelemetry {
        let r = |c: &AtomicU64| c.load(Ordering::Relaxed);
        BlockTelemetry {
            callback_idle_ns: r(&self.callback_idle_ns),
            helper_idle_ns: r(&self.helper_idle_ns),
            helper_steps: r(&self.helper_steps),
            helpers_working: r(&self.helpers_working),
            helper_first_step_max_ns: r(&self.helper_first_step_max_ns),
            helper_first_step_ns: r(&self.helper_first_step_ns),
            handoffs: r(&self.handoffs),
        }
    }
}

/// Per-plan scheduling state: dependency counters and a ready queue. Each step is pushed at most
/// once per block, so the queue is a bump array: `tail` claims a slot, the slot holds
/// `step + 1` (0 = not yet written), `head` hands out slots in order.
#[derive(Debug)]
pub(crate) struct Sched {
    pending: Box<[AtomicU32]>,
    ready: Box<[AtomicU32]>,
    head: Padded<AtomicUsize>,
    tail: Padded<AtomicUsize>,
    remaining: Padded<AtomicUsize>,
    inline: Padded<AtomicBool>,
    /// Helpers admitted to the current block (staged waking).
    admitted: Padded<AtomicUsize>,
    /// Helpers admitted after the start of the current block.
    staged: AtomicUsize,
    /// The callback thread's handoff slot: [`EMPTY`], [`WAITING`] or a step handed to it.
    handoff: Padded<AtomicU32>,
    /// Participants' reports for the current block (written once per participant on exit).
    telemetry: Padded<TelemetryCells>,
    /// Handed steps the callback pushed back to the queue (loom model coverage; not modelled).
    #[cfg(all(test, feature = "loom"))]
    pushed_back: std::sync::atomic::AtomicUsize,
}

/// Handoff slot: nothing offered, callback busy.
const EMPTY: u32 = u32::MAX;
/// Handoff slot: the callback thread is idle and takes a step.
const WAITING: u32 = u32::MAX - 1;

impl Sched {
    pub fn new(steps: usize) -> Self {
        Self {
            pending: (0..steps).map(|_| AtomicU32::new(0)).collect(),
            ready: (0..steps).map(|_| AtomicU32::new(0)).collect(),
            head: Padded(AtomicUsize::new(0)),
            tail: Padded(AtomicUsize::new(0)),
            remaining: Padded(AtomicUsize::new(0)),
            inline: Padded(AtomicBool::new(false)),
            admitted: Padded(AtomicUsize::new(0)),
            staged: AtomicUsize::new(0),
            handoff: Padded(AtomicU32::new(EMPTY)),
            telemetry: Padded::default(),
            #[cfg(all(test, feature = "loom"))]
            pushed_back: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Prepares a block with `admitted` helpers. Called by the callback thread before the pool
    /// publishes the job.
    fn reset(&self, steps: &[Step], roots: &[u32], admitted: usize) {
        for (p, s) in self.pending.iter().zip(steps) {
            p.store(s.indegree, Ordering::Relaxed);
        }
        for r in self.ready.iter() {
            r.store(0, Ordering::Relaxed);
        }
        self.head.0.store(0, Ordering::Relaxed);
        self.tail.0.store(0, Ordering::Relaxed);
        self.remaining.0.store(steps.len(), Ordering::Relaxed);
        self.inline.0.store(false, Ordering::Relaxed);
        self.admitted.0.store(admitted, Ordering::Relaxed);
        self.staged.store(0, Ordering::Relaxed);
        self.handoff.0.store(EMPTY, Ordering::Relaxed);
        self.telemetry.0.reset();
        for &r in roots {
            self.push(r);
        }
    }

    /// `true` if the last block cut over to inline execution.
    pub fn cut_over(&self) -> bool {
        self.inline.0.load(Ordering::Relaxed)
    }

    /// Helpers admitted after the start of the last block.
    pub fn staged(&self) -> usize {
        self.staged.load(Ordering::Relaxed)
    }

    /// What the participants of the last parallel block reported.
    pub fn telemetry(&self) -> BlockTelemetry {
        self.telemetry.0.snapshot()
    }

    /// Ready steps not yet taken.
    fn backlog(&self) -> usize {
        let tail = self.tail.0.load(Ordering::Relaxed);
        tail.saturating_sub(self.head.0.load(Ordering::Relaxed))
    }

    /// Admits helpers for the current backlog (at most `max` in total); returns how many more.
    fn admit(&self, max: usize) -> usize {
        let backlog = self.backlog();
        if backlog == 0 {
            return 0;
        }
        match self
            .admitted
            .0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |a| {
                (a < max).then(|| (a + backlog).min(max))
            }) {
            Ok(before) => {
                let more = (before + backlog).min(max) - before;
                self.staged.fetch_add(more, Ordering::Relaxed);
                more
            }
            Err(_) => 0,
        }
    }

    fn push(&self, step: u32) {
        let t = self.tail.0.fetch_add(1, Ordering::AcqRel);
        if let Some(slot) = self.ready.get(t) {
            slot.store(step + 1, Ordering::Release);
        }
    }

    fn pop(&self) -> Option<u32> {
        loop {
            let h = self.head.0.load(Ordering::Acquire);
            if h >= self.tail.0.load(Ordering::Acquire) {
                return None;
            }
            if self
                .head
                .0
                .compare_exchange_weak(h, h + 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                let slot = self.ready.get(h)?;
                // The pusher claimed the slot before writing it; wait for the write.
                loop {
                    let v = slot.load(Ordering::Acquire);
                    if v != 0 {
                        return Some(v - 1);
                    }
                    spin_wait();
                }
            }
        }
    }

    /// Callback thread, idle: marks the slot `WAITING` unless a step is already in it.
    fn wait_for_handoff(&self) {
        let _ =
            self.handoff
                .0
                .compare_exchange(EMPTY, WAITING, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// Callback thread: takes a handed step, if any (the slot becomes `EMPTY`).
    fn take_handoff(&self) -> Option<u32> {
        let v = self.handoff.0.load(Ordering::Relaxed);
        if v == EMPTY || v == WAITING {
            return None;
        }
        // Acquire pairs with the helper's release: the step's predecessors' writes are visible.
        let v = self.handoff.0.swap(EMPTY, Ordering::Acquire);
        (v != EMPTY && v != WAITING).then_some(v)
    }

    /// Callback thread, found work elsewhere: clears `WAITING`. A step a helper handed in the
    /// meantime goes back to the ready queue (it was never queued: helpers only hand their
    /// work-first continuation), so idle helpers can take it.
    fn stop_waiting(&self) {
        if self.handoff.0.load(Ordering::Relaxed) == EMPTY {
            return;
        }
        let v = self.handoff.0.swap(EMPTY, Ordering::Acquire);
        if v != EMPTY && v != WAITING {
            self.push(v);
            #[cfg(all(test, feature = "loom"))]
            self.pushed_back.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Callback thread without a continuation: a handed step first, then the ready queue.
    fn callback_take(&self) -> Option<u32> {
        if let Some(s) = self.take_handoff() {
            return Some(s);
        }
        let s = self.pop();
        if s.is_some() {
            self.stop_waiting();
        }
        s
    }

    /// Helper after a finished step: hands its continuation `next` to the idle callback thread
    /// (with `handoff`); returns the continuation it keeps and whether it handed one.
    fn helper_keep(&self, next: Option<u32>, handoff: bool) -> (Option<u32>, bool) {
        match next {
            Some(s) if handoff && self.offer(s) => (None, true),
            n => (n, false),
        }
    }

    /// Helper: hands `step` to the callback thread if it is idle; `false` keeps it.
    fn offer(&self, step: u32) -> bool {
        self.handoff.0.load(Ordering::Relaxed) == WAITING
            && self
                .handoff
                .0
                .compare_exchange(WAITING, step, Ordering::Release, Ordering::Relaxed)
                .is_ok()
    }

    /// Releases the successors of a finished step; returns one that became ready (to run next
    /// on the same thread), pushing the others, and whether it pushed any.
    fn release(&self, succs: &[u32]) -> (Option<u32>, bool) {
        let mut next = None;
        let mut pushed = false;
        for &s in succs {
            let Some(p) = self.pending.get(s as usize) else {
                continue;
            };
            if p.fetch_sub(1, Ordering::AcqRel) == 1 {
                if next.is_none() {
                    next = Some(s);
                } else {
                    self.push(s);
                    pushed = true;
                }
            }
        }
        (next, pushed)
    }
}

/// Busy-wait hint (a scheduling point under loom).
#[inline]
fn spin_wait() {
    #[cfg(feature = "loom")]
    loom::thread::yield_now();
    #[cfg(not(feature = "loom"))]
    core::hint::spin_loop();
}

/// Per-participant scratch, indexed by participant.
pub(crate) struct ScratchSet(Box<[UnsafeCell<Scratch>]>);

// SAFETY: participant `i` is the only user of entry `i` during a block (the contract of
// `WorkerPool`: a run uses each index for at most one call of the job, and returns only after
// every participant has returned) and the executor uses entry 0 only between runs.
unsafe impl Sync for ScratchSet {}

impl ScratchSet {
    pub fn new(participants: usize) -> Self {
        Self(
            (0..participants.max(1))
                .map(|_| UnsafeCell::new(Scratch::new()))
                .collect(),
        )
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    fn get(&self, participant: usize) -> Option<&UnsafeCell<Scratch>> {
        self.0.get(participant)
    }

    /// Entry 0 for serial execution.
    pub fn first(&mut self) -> &mut Scratch {
        self.0[0].get_mut()
    }
}

impl fmt::Debug for ScratchSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ScratchSet").field(&self.0.len()).finish()
    }
}

/// Runs one block on `pool` with up to `helpers` helpers. Real-time safe (no allocation).
///
/// # Safety
/// `ctx` describes a block that no other thread is executing; `scratch` is not in use. What
/// happens inside the block relies on the contract of [`WorkerPool`], which `pool` promises.
pub(crate) unsafe fn run_block(
    ctx: &BlockCtx<'_, '_, '_>,
    pool: &dyn WorkerPool,
    helpers: usize,
    config: &ParallelConfig,
    scratch: &ScratchSet,
) -> PoolRun {
    let plan = ctx.plan;
    let sched = &plan.sched;
    // Staged: start with the helpers the roots can feed (the caller takes one root).
    let initial = if config.staged_wake {
        helpers.min(plan.roots.len().saturating_sub(1))
    } else {
        helpers
    };
    sched.reset(&plan.steps, &plan.roots, initial);
    let start = HostTime::now();
    let budget = config.inline_after.map(|f| {
        let secs = ctx.frames as f64 / config.sample_rate.max(1.0) * f.max(0.0);
        Duration::try_from_secs_f64(secs).map_or(i64::MAX, |d| {
            i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)
        })
    });
    let spin = i64::try_from(config.helper_spin.as_nanos()).unwrap_or(i64::MAX);
    let job = |pc: &PoolCtx<'_>| {
        let participant = pc.participant();
        let Some(cell) = scratch.get(participant) else {
            return; // more helpers than scratch entries: stay out
        };
        // Every participant runs RT code (allocation checks in debug tools and tests) with the
        // same floating-point mode, so results do not depend on which thread ran a step.
        let _rt = RtScope::enter();
        let _ftz = DenormalGuard::new();
        // SAFETY: entry `participant` belongs to this thread for the run, because the contract
        // of `WorkerPool` uses each index for at most one call of the job per run and ends the
        // run only after every participant has returned. No other thread executes this block
        // (`run_block`), and the dependency counters uphold the schedule rules of `run_step`.
        unsafe {
            work(
                ctx,
                sched,
                &mut *cell.get(),
                pc,
                Limits {
                    start,
                    budget,
                    spin,
                    max_helpers: if config.staged_wake { helpers } else { 0 },
                    handoff: config.handoff,
                },
            )
        };
    };
    pool.run(&job, initial)
}

/// Timing and waking limits of one block.
#[derive(Clone, Copy)]
struct Limits {
    start: HostTime,
    /// Nanoseconds after `start` at which the callback cuts over to inline execution.
    budget: Option<i64>,
    /// Nanoseconds an idle helper keeps looking for work.
    spin: i64,
    /// Helpers that staged waking may admit in total (0: no staged waking).
    max_helpers: usize,
    /// Helpers hand ready continuations to the idle callback thread.
    handoff: bool,
}

/// The work loop of one participant.
///
/// # Safety
/// See [`run_block`]; `scratch` is exclusive to this participant.
unsafe fn work(
    ctx: &BlockCtx<'_, '_, '_>,
    sched: &Sched,
    scratch: &mut Scratch,
    pc: &PoolCtx<'_>,
    limits: Limits,
) {
    let Limits {
        start,
        budget,
        spin,
        max_helpers,
        handoff,
    } = limits;
    let plan = ctx.plan;
    let helper = pc.participant() != 0;
    let mut next: Option<u32> = None;
    let mut idle_since: Option<HostTime> = None;
    // Telemetry, kept in locals and published once on exit.
    let mut idle_ns: i64 = 0;
    let mut steps_run: u64 = 0;
    let mut first_step_ns: Option<i64> = None;
    let mut handed: u64 = 0;
    loop {
        let step = match next.take() {
            Some(s) if helper && sched.inline.0.load(Ordering::Relaxed) => {
                // Cut over: hand the chain back to the callback thread.
                sched.push(s);
                break;
            }
            Some(s) => s,
            None => {
                if helper {
                    if sched.inline.0.load(Ordering::Relaxed) {
                        break;
                    }
                } else if let Some(b) = budget
                    && !sched.inline.0.load(Ordering::Relaxed)
                    && HostTime::now().nanos_since(start) >= b
                {
                    // Deadline in danger: helpers stop taking steps, the callback finishes.
                    sched.inline.0.store(true, Ordering::Relaxed);
                }
                let got = if helper {
                    sched.pop()
                } else {
                    sched.callback_take()
                };
                if let Some(s) = got {
                    if let Some(since) = idle_since.take() {
                        idle_ns += HostTime::now().nanos_since(since).max(0);
                    }
                    s
                } else {
                    if sched.remaining.0.load(Ordering::Acquire) == 0 {
                        break;
                    }
                    if !helper && handoff {
                        sched.wait_for_handoff();
                    }
                    let now = HostTime::now();
                    let since = *idle_since.get_or_insert(now);
                    if helper && now.nanos_since(since) > spin {
                        break;
                    }
                    spin_wait();
                    continue;
                }
            }
        };
        if helper && first_step_ns.is_none() {
            first_step_ns = Some(HostTime::now().nanos_since(start).max(0));
        }
        // SAFETY: the step's predecessors finished (its counter reached zero with acquire
        // ordering, or it is a root) and it was handed to exactly one participant. `scratch` is
        // this participant's own. `WorkerPool::run` waits for this call before it returns, so
        // the block behind `ctx` is still there.
        unsafe { run_step(ctx, step as usize, scratch) };
        steps_run += 1;
        if let Some(st) = plan.steps.get(step as usize) {
            let succs = plan.succs.get(st.succs.range()).unwrap_or(&[]);
            let pushed;
            (next, pushed) = sched.release(succs);
            if helper {
                let gave;
                (next, gave) = sched.helper_keep(next, handoff);
                handed += u64::from(gave);
            }
            if pushed && max_helpers > 0 && !sched.inline.0.load(Ordering::Relaxed) {
                let more = sched.admit(max_helpers);
                if more > 0 {
                    pc.wake_helpers(more);
                }
            }
        }
        sched.remaining.0.fetch_sub(1, Ordering::AcqRel);
    }
    if let Some(since) = idle_since {
        idle_ns += HostTime::now().nanos_since(since).max(0);
    }
    let idle_ns = u64::try_from(idle_ns).unwrap_or(0);
    let t = &sched.telemetry.0;
    if helper {
        t.helper_idle_ns.fetch_add(idle_ns, Ordering::Relaxed);
        t.helper_steps.fetch_add(steps_run, Ordering::Relaxed);
        if handed > 0 {
            t.handoffs.fetch_add(handed, Ordering::Relaxed);
        }
        if let Some(first) = first_step_ns {
            let first = u64::try_from(first).unwrap_or(0);
            t.helpers_working.fetch_add(1, Ordering::Relaxed);
            t.helper_first_step_ns.fetch_add(first, Ordering::Relaxed);
            t.helper_first_step_max_ns
                .fetch_max(first, Ordering::Relaxed);
        }
    } else {
        t.callback_idle_ns.fetch_add(idle_ns, Ordering::Relaxed);
    }
}

// SAFETY: `RtWorkerPool::run` calls the job as participant 0 on the calling thread, once. A
// worker calls it under its own fixed index (1 and up) after joining the run through the gate
// word; it remembers the run it served, so it joins each run at most once. Before it returns,
// and also when the caller's own call panics, `run` closes the gate and waits until every joined
// worker has left; leaving and waiting synchronise through the gate word. After that nobody
// touches the job.
unsafe impl WorkerPool for RtWorkerPool {
    fn num_workers(&self) -> usize {
        RtWorkerPool::num_workers(self)
    }

    fn run(&self, job: &PoolJob<'_>, helpers: usize) -> PoolRun {
        let rt_job = |ctx: &RtJobCtx<'_>| {
            let wake = |n: usize| ctx.wake_helpers(n);
            job(&PoolCtx::new(ctx.worker_index(), Some(&wake)));
        };
        let report = RtWorkerPool::run(self, &rt_job, helpers);
        PoolRun {
            joined: report.joined,
        }
    }
}

#[cfg(all(test, feature = "loom"))]
mod loom_model {
    //! Models of one parallel block: the callback thread (participant 0) and helpers run the
    //! same decisions as [`work`] (`pop`, `release`, `callback_take`, `helper_keep`,
    //! `wait_for_handoff`, the cut-over push) on small plans, without clocks: helpers leave the
    //! first time they find nothing (the shortest `helper_spin`), the callback waits until every
    //! step is done. Each step reads its predecessors' outputs and writes its own through loom
    //! cells, so a step that runs before its inputs are visible is a reported data race.

    use super::*;
    use loom::cell::UnsafeCell;
    use loom::sync::Arc;
    use loom::thread;
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize as StdAtomicUsize, Ordering as StdOrdering};

    /// A plan: successors and predecessors per step (indices in topological order), roots in
    /// queue order.
    struct Graph {
        succs: &'static [&'static [u32]],
        preds: &'static [&'static [usize]],
        roots: &'static [u32],
    }

    /// Roots 0, 1, 2; step 2 releases two successors at once (one kept, one queued while the
    /// callback may be waiting); step 5 joins 3 and 4.
    const WIDE: Graph = Graph {
        succs: &[&[], &[3], &[4, 3], &[5], &[5], &[]],
        preds: &[&[], &[], &[], &[1, 2], &[2], &[3, 4]],
        roots: &[0, 1, 2],
    };

    /// Roots 0, 1; step 1 releases 2 (kept, offered to the callback) and 3 (queued): the
    /// callback can pop 3 after it marked the slot `WAITING` and before the offer lands.
    const FORK: Graph = Graph {
        succs: &[&[], &[2, 3], &[], &[]],
        preds: &[&[], &[], &[1], &[1]],
        roots: &[0, 1],
    };

    /// What one model explored, summed over its executions (plain atomics, outside the model):
    /// proves that this model, not another test, reached the handoff paths.
    #[derive(Default)]
    struct Explored {
        /// Steps a helper handed to the callback.
        handed: StdAtomicUsize,
        /// Handed steps the callback pushed back to the queue (`Sched::stop_waiting`).
        pushed_back: StdAtomicUsize,
    }

    struct Block {
        graph: &'static Graph,
        sched: Sched,
        out: Vec<UnsafeCell<u32>>,
        runs: Vec<AtomicUsize>,
        /// Steps helpers handed to the callback in this execution (not modelled).
        handed: StdAtomicUsize,
    }

    impl Block {
        fn new(graph: &'static Graph) -> Self {
            let n = graph.succs.len();
            let sched = Sched::new(n);
            for (step, preds) in graph.preds.iter().enumerate() {
                let indegree = u32::try_from(preds.len()).unwrap_or(u32::MAX);
                sched.pending[step].store(indegree, Ordering::Relaxed);
            }
            sched.remaining.0.store(n, Ordering::Relaxed);
            for &r in graph.roots {
                sched.push(r);
            }
            Self {
                graph,
                sched,
                out: (0..n).map(|_| UnsafeCell::new(0)).collect(),
                runs: (0..n).map(|_| AtomicUsize::new(0)).collect(),
                handed: StdAtomicUsize::new(0),
            }
        }

        /// Runs `step`: reads the inputs, writes the output (1 + sum of inputs).
        fn run(&self, step: u32) {
            let i = step as usize;
            self.runs[i].fetch_add(1, Ordering::Relaxed);
            let input: u32 = self.graph.preds[i]
                .iter()
                // SAFETY: loom checks that this read is ordered after the predecessor's write
                // (a data race fails the model).
                .map(|&p| self.out[p].with(|v| unsafe { *v }))
                .sum();
            // SAFETY: each step runs once (asserted); loom checks the ordering against readers.
            self.out[i].with_mut(|v| unsafe { *v = input + 1 });
        }

        /// Runs `step`, releases its successors and counts it done; returns the continuation.
        fn finish(&self, step: u32) -> Option<u32> {
            self.run(step);
            let (next, _) = self.sched.release(self.graph.succs[step as usize]);
            self.sched.remaining.0.fetch_sub(1, Ordering::AcqRel);
            next
        }

        fn check(&self) {
            let n = self.graph.succs.len();
            for (i, r) in self.runs.iter().enumerate() {
                assert_eq!(r.load(Ordering::Relaxed), 1, "step {i} ran {r:?} times");
            }
            // One push per step at most: the bump array never overflowed.
            assert!(self.sched.tail.0.load(Ordering::Relaxed) <= n);
            let slot = self.sched.handoff.0.load(Ordering::Relaxed);
            assert!(
                slot == EMPTY || slot == WAITING,
                "step {slot} left in the handoff slot"
            );
            // Every step saw all of its inputs.
            let mut want = vec![0u32; n];
            for i in 0..n {
                want[i] = 1 + self.graph.preds[i].iter().map(|&p| want[p]).sum::<u32>();
                // SAFETY: every participant has been joined.
                self.out[i].with(|v| assert_eq!(unsafe { *v }, want[i], "step {i}"));
            }
        }
    }

    fn callback(b: &Block, cut_over: bool) {
        let mut next = None;
        loop {
            let step = match next.take() {
                Some(s) => s,
                None => match b.sched.callback_take() {
                    Some(s) => s,
                    None => {
                        if b.sched.remaining.0.load(Ordering::Acquire) == 0 {
                            break;
                        }
                        b.sched.wait_for_handoff();
                        spin_wait();
                        continue;
                    }
                },
            };
            next = b.finish(step);
            if cut_over {
                b.sched.inline.0.store(true, Ordering::Relaxed);
            }
        }
    }

    fn helper(b: &Block) {
        let mut next = None;
        loop {
            let step = match next.take() {
                Some(s) if b.sched.inline.0.load(Ordering::Relaxed) => {
                    b.sched.push(s);
                    return;
                }
                Some(s) => s,
                None => {
                    if b.sched.inline.0.load(Ordering::Relaxed) {
                        return;
                    }
                    match b.sched.pop() {
                        Some(s) => s,
                        None => return,
                    }
                }
            };
            let kept = b.finish(step);
            let gave;
            (next, gave) = b.sched.helper_keep(kept, true);
            if gave {
                b.handed.fetch_add(1, StdOrdering::Relaxed);
            }
        }
    }

    /// Explores `graph` with the callback and `helpers` helpers; returns what it explored.
    fn model(
        graph: &'static Graph,
        helpers: usize,
        preemptions: usize,
        cut_over: bool,
    ) -> StdArc<Explored> {
        let explored = StdArc::new(Explored::default());
        let seen = StdArc::clone(&explored);
        let mut builder = loom::model::Builder::new();
        // Spin-waits (callback idle, a pop waiting for the pusher's slot write) add a branch per
        // turn.
        builder.preemption_bound = Some(preemptions);
        builder.max_branches = 100_000;
        builder.check(move || {
            let b = Arc::new(Block::new(graph));
            let threads: Vec<_> = (0..helpers)
                .map(|_| {
                    let b = Arc::clone(&b);
                    thread::spawn(move || helper(&b))
                })
                .collect();
            callback(&b, cut_over);
            for t in threads {
                assert!(t.join().is_ok(), "helper panicked");
            }
            b.check();
            let handed = b.handed.load(StdOrdering::Relaxed);
            let pushed_back = b.sched.pushed_back.load(StdOrdering::Relaxed);
            seen.handed.fetch_add(handed, StdOrdering::Relaxed);
            seen.pushed_back
                .fetch_add(pushed_back, StdOrdering::Relaxed);
        });
        explored
    }

    /// Two helpers: every step runs exactly once after its inputs; handed steps are never lost
    /// or run twice.
    #[test]
    fn handoff_runs_every_step_once() {
        let e = model(&WIDE, 2, 2, false);
        assert!(
            e.handed.load(StdOrdering::Relaxed) > 0,
            "no handoff explored"
        );
    }

    /// The same with the deadline cut-over: helpers push their continuation and leave.
    #[test]
    fn handoff_with_cut_over_runs_every_step_once() {
        let e = model(&WIDE, 2, 2, true);
        assert!(
            e.handed.load(StdOrdering::Relaxed) > 0,
            "no handoff explored"
        );
    }

    /// One helper, more preemptions: the callback finds queued work after marking the slot
    /// `WAITING` while the helper's offer lands; the handed step goes back to the queue and
    /// still runs exactly once.
    #[test]
    fn handed_step_pushed_back_runs_once() {
        let e = model(&FORK, 1, 4, false);
        assert!(
            e.handed.load(StdOrdering::Relaxed) > 0,
            "no handoff explored"
        );
        assert!(
            e.pushed_back.load(StdOrdering::Relaxed) > 0,
            "no push-back explored"
        );
    }
}
