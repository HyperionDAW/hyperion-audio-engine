//! Plan execution (audio thread).
//!
//! [`run_step`] performs one node's work for a block: the consumer sums its inputs in the plan's
//! fixed order, merges events, skips the processor when it sleeps on silent input, calls
//! [`Processor::process`](hyperion_core::Processor::process) and records delayed outputs. The
//! [`Executor`] walks the steps in topological order, or, with a [`WorkerPool`], runs the same
//! function from several threads ordered by dependency counters ([`crate::parallel`]).
//!
//! Nothing here allocates, locks or blocks.

use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use hyperion_core::{
    AudioView, AudioViewMut, Event, EventBody, EventBuffer, ProcessContext, ProcessStatus,
    TransportInfo,
};

use crate::buffers::{BufRef, MixTarget, sanitize};
use crate::model::MAX_AUX_BUSES;
use crate::node::NodeStore;
use crate::parallel::{BlockTelemetry, ParallelConfig, ScratchSet, WorkerPool, run_block};
use crate::plan::{FADE_FRAMES, FADE_TAPS, Fade, GraphPlan, Mix, MixSrc, Span, Step, StepKind};
use hyperion_rt::clock::HostTime;
use hyperion_rt::denormal::DenormalGuard;

/// External audio and events for one block.
///
/// Port `p` of each list belongs to the graph I/O node created with port `p`
/// ([`GraphModel::add_audio_input`](crate::GraphModel::add_audio_input) and friends). Missing
/// input ports read as silence; output ports without a node are left untouched.
#[derive(Debug)]
pub struct GraphIo<'a, 'b> {
    /// Frames in this block (`<= plan.max_block()`).
    pub frames: u32,
    /// Audio inputs by port.
    pub audio_in: &'a [AudioView<'b>],
    /// Audio outputs by port; fully overwritten by their output node.
    pub audio_out: &'a mut [AudioViewMut<'b>],
    /// Events by input port, ordered by frame.
    pub events_in: &'a [&'a [Event]],
    /// Event outputs by port; cleared and refilled by their output node.
    pub events_out: &'a mut [EventBuffer],
    /// Transport at the first frame (handed to every processor).
    pub transport: &'a TransportInfo,
}

/// Executor counters (monotonic; read them from the audio thread or after processing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExecCounters {
    /// Blocks processed.
    pub blocks: u64,
    /// Processor calls.
    pub processed: u64,
    /// Processor calls skipped because the node sleeps on silent input.
    pub skipped: u64,
    /// Blocks in which a processor returned `ProcessStatus::Error`.
    pub errors: u64,
    /// Steps whose processor was missing from the node store.
    pub missing: u64,
    /// Events dropped (full buffers or queues, SysEx across connections).
    pub events_dropped: u64,
    /// Blocks rejected because `frames > max_block` (outputs silenced).
    pub oversized: u64,
    /// Blocks run on the worker pool.
    pub parallel_blocks: u64,
    /// Helper participations summed over parallel blocks.
    pub helper_joins: u64,
    /// Parallel blocks where the deadline cut-over made the callback thread finish inline.
    pub inline_cutovers: u64,
    /// Helpers admitted mid-block by staged waking, summed over parallel blocks.
    pub staged_wakes: u64,
    /// Callback-thread idle time (no ready step while others still ran), nanoseconds summed
    /// over parallel blocks.
    pub callback_idle_ns: u64,
    /// Helper idle time (looking for work), nanoseconds summed over helpers and parallel
    /// blocks.
    pub helper_idle_ns: u64,
    /// Steps run by helpers, summed over parallel blocks.
    pub helper_steps: u64,
    /// Ready continuations helpers handed to the idle callback thread
    /// ([`ParallelConfig::handoff`](crate::ParallelConfig::handoff)), summed over parallel blocks.
    pub handoffs: u64,
    /// What the participants of the most recent parallel block reported.
    pub last_block: BlockTelemetry,
}

#[derive(Debug, Default)]
pub(crate) struct Counters {
    blocks: AtomicU64,
    processed: AtomicU64,
    skipped: AtomicU64,
    errors: AtomicU64,
    missing: AtomicU64,
    events_dropped: AtomicU64,
    oversized: AtomicU64,
    parallel_blocks: AtomicU64,
    helper_joins: AtomicU64,
    inline_cutovers: AtomicU64,
    staged_wakes: AtomicU64,
    callback_idle_ns: AtomicU64,
    helper_idle_ns: AtomicU64,
    helper_steps: AtomicU64,
    handoffs: AtomicU64,
    /// `last_block` fields in `BlockTelemetry` order.
    last: [AtomicU64; 7],
}

impl Counters {
    fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> ExecCounters {
        let r = |c: &AtomicU64| c.load(Ordering::Relaxed);
        ExecCounters {
            blocks: r(&self.blocks),
            processed: r(&self.processed),
            skipped: r(&self.skipped),
            errors: r(&self.errors),
            missing: r(&self.missing),
            events_dropped: r(&self.events_dropped),
            oversized: r(&self.oversized),
            parallel_blocks: r(&self.parallel_blocks),
            helper_joins: r(&self.helper_joins),
            inline_cutovers: r(&self.inline_cutovers),
            staged_wakes: r(&self.staged_wakes),
            callback_idle_ns: r(&self.callback_idle_ns),
            helper_idle_ns: r(&self.helper_idle_ns),
            helper_steps: r(&self.helper_steps),
            handoffs: r(&self.handoffs),
            last_block: BlockTelemetry {
                callback_idle_ns: r(&self.last[0]),
                helper_idle_ns: r(&self.last[1]),
                helper_steps: r(&self.last[2]),
                helpers_working: r(&self.last[3]),
                helper_first_step_max_ns: r(&self.last[4]),
                helper_first_step_ns: r(&self.last[5]),
                handoffs: r(&self.last[6]),
            },
        }
    }

    pub fn block(&self) {
        Self::bump(&self.blocks);
    }

    pub fn oversized(&self) {
        Self::bump(&self.oversized);
    }

    fn parallel(&self, joined: usize, cutover: bool, staged: usize, t: BlockTelemetry) {
        Self::bump(&self.parallel_blocks);
        let add = |c: &AtomicU64, v: u64| c.fetch_add(v, Ordering::Relaxed);
        add(&self.callback_idle_ns, t.callback_idle_ns);
        add(&self.helper_idle_ns, t.helper_idle_ns);
        add(&self.helper_steps, t.helper_steps);
        add(&self.handoffs, t.handoffs);
        for (cell, v) in self.last.iter().zip([
            t.callback_idle_ns,
            t.helper_idle_ns,
            t.helper_steps,
            t.helpers_working,
            t.helper_first_step_max_ns,
            t.helper_first_step_ns,
            t.handoffs,
        ]) {
            cell.store(v, Ordering::Relaxed);
        }
        self.staged_wakes
            .fetch_add(staged as u64, Ordering::Relaxed);
        self.helper_joins
            .fetch_add(joined as u64, Ordering::Relaxed);
        if cutover {
            Self::bump(&self.inline_cutovers);
        }
    }
}

/// Per-thread scratch used while running steps.
#[derive(Debug)]
pub(crate) struct Scratch {
    /// Receives events of processors whose events nobody consumes.
    discard: EventBuffer,
}

impl Scratch {
    pub fn new() -> Self {
        Self {
            discard: EventBuffer::with_capacity(256),
        }
    }
}

/// Raw access to the block's external I/O. Each port is touched by exactly one step.
pub(crate) struct IoRaw<'a, 'b> {
    audio_in: &'a [AudioView<'b>],
    audio_out: *mut AudioViewMut<'b>,
    audio_out_len: usize,
    events_in: &'a [&'a [Event]],
    events_out: *mut EventBuffer,
    events_out_len: usize,
    _marker: PhantomData<&'a mut ()>,
}

// SAFETY: shared parts are `Sync`; the mutable port arrays are only accessed per port, and each
// port belongs to exactly one step (the model rejects duplicate ports).
unsafe impl Sync for IoRaw<'_, '_> {}

impl<'a, 'b> IoRaw<'a, 'b> {
    pub fn new(io: &'a mut GraphIo<'_, 'b>) -> (Self, &'a TransportInfo) {
        let raw = Self {
            audio_in: io.audio_in,
            audio_out: io.audio_out.as_mut_ptr(),
            audio_out_len: io.audio_out.len(),
            events_in: io.events_in,
            events_out: io.events_out.as_mut_ptr(),
            events_out_len: io.events_out.len(),
            _marker: PhantomData,
        };
        (raw, io.transport)
    }

    /// # Safety
    /// Only the step owning `port` may call this, once per block.
    #[allow(
        clippy::mut_from_ref,
        reason = "per-port exclusivity is a schedule invariant"
    )]
    unsafe fn audio_out(&self, port: u32) -> Option<&mut AudioViewMut<'b>> {
        let port = port as usize;
        // SAFETY: in bounds; exclusivity per port per the caller contract.
        (port < self.audio_out_len).then(|| unsafe { &mut *self.audio_out.add(port) })
    }

    /// # Safety
    /// Only the step owning `port` may call this, once per block.
    #[allow(
        clippy::mut_from_ref,
        reason = "per-port exclusivity is a schedule invariant"
    )]
    unsafe fn events_out(&self, port: u32) -> Option<&mut EventBuffer> {
        let port = port as usize;
        // SAFETY: in bounds; exclusivity per port per the caller contract.
        (port < self.events_out_len).then(|| unsafe { &mut *self.events_out.add(port) })
    }
}

/// Everything a step needs for one block.
pub(crate) struct BlockCtx<'p, 'a, 'b> {
    pub plan: &'p GraphPlan,
    pub nodes: &'p NodeStore,
    pub io: &'p IoRaw<'a, 'b>,
    pub transport: &'p TransportInfo,
    pub frames: usize,
    /// Absolute frame position of the block start (event delay time base).
    pub clock: u64,
    pub counters: &'p Counters,
    /// Time every step into `plan.timing`.
    pub profile: bool,
}

/// Runs step `index`.
///
/// # Safety
/// The caller guarantees the schedule: every predecessor of the step has completed (with
/// happens-before), no other thread runs a step that may conflict (the compile-time buffer
/// assignment guarantees that only dependent steps share buffers), and the step runs once per
/// block.
#[inline]
pub(crate) unsafe fn run_step(ctx: &BlockCtx<'_, '_, '_>, index: usize, scratch: &mut Scratch) {
    if ctx.profile {
        let start = HostTime::now();
        // SAFETY: forwarded caller contract.
        unsafe { step_work(ctx, index, scratch) };
        ctx.plan.timing.record(index, start);
    } else {
        // SAFETY: forwarded caller contract.
        unsafe { step_work(ctx, index, scratch) };
    }
}

/// The work of [`run_step`] (same contract).
unsafe fn step_work(ctx: &BlockCtx<'_, '_, '_>, index: usize, scratch: &mut Scratch) {
    let plan = ctx.plan;
    let Some(step) = plan.steps.get(index) else {
        return;
    };
    // SAFETY: forwarded caller contract (schedule invariants of `run_step`).
    unsafe {
        match step.kind {
            StepKind::Processor => run_processor(ctx, step, scratch),
            StepKind::AudioInput { port } => run_audio_input(ctx, step, port),
            StepKind::AudioOutput { port, .. } => {
                if let Some(dst) = ctx.io.audio_out(port) {
                    let frames = ctx.frames.min(dst.frames());
                    let mut dst = dst.slice_mut(0..frames);
                    if !mix_into(ctx, step.main_mixes, &mut dst) {
                        dst.clear();
                    }
                }
            }
            StepKind::EventInput { port } => {
                if let Some(e) = step.ev_out {
                    let dst = &mut *plan.ev_bufs[e as usize].get();
                    dst.clear();
                    if let Some(src) = ctx.io.events_in.get(port as usize) {
                        for ev in *src {
                            push_event(ctx, dst, *ev);
                        }
                    }
                    dst.sort_by_frame();
                }
            }
            StepKind::EventOutput { port } => match ctx.io.events_out(port) {
                Some(dst) => merge_events(ctx, step.ev_mixes, dst),
                None => merge_events(ctx, step.ev_mixes, &mut scratch.discard),
            },
        }
        record_pushes(ctx, step);
    }
}

/// Clamps an event into the block and appends it (dropping SysEx, whose arena is not routed).
fn push_event(ctx: &BlockCtx<'_, '_, '_>, dst: &mut EventBuffer, mut ev: Event) {
    if matches!(ev.body, EventBody::SysEx { .. }) {
        Counters::bump(&ctx.counters.events_dropped);
        return;
    }
    let last = u32::try_from(ctx.frames.saturating_sub(1)).unwrap_or(u32::MAX);
    ev.frame = ev.frame.min(last);
    if dst.push(ev).is_err() {
        Counters::bump(&ctx.counters.events_dropped);
    }
}

/// Merges the event contributions of `span` into `dst` (cleared first), frame ordered.
unsafe fn merge_events(ctx: &BlockCtx<'_, '_, '_>, span: Span, dst: &mut EventBuffer) {
    let plan = ctx.plan;
    dst.clear();
    let block_end = ctx.clock + ctx.frames as u64;
    for m in &plan.ev_mixes[span.range()] {
        // SAFETY: the source buffer belongs to a predecessor step that has completed; it is only
        // read here.
        let src = unsafe { &*plan.ev_bufs[m.src as usize].get() };
        match m.delay {
            None => {
                for ev in src.as_slice() {
                    push_event(ctx, dst, *ev);
                }
            }
            Some((line, delay)) => {
                // SAFETY: each event delay queue belongs to exactly one consumer step.
                let q = unsafe { &mut *plan.ev_lines[line as usize].get() };
                for ev in src.as_slice() {
                    let due = ctx.clock + u64::from(ev.frame) + u64::from(delay);
                    if !q.push(due, *ev) {
                        Counters::bump(&ctx.counters.events_dropped);
                    }
                }
                while let Some((due, mut ev)) = q.pop_due(block_end) {
                    ev.frame = u32::try_from(due.saturating_sub(ctx.clock)).unwrap_or(u32::MAX);
                    push_event(ctx, dst, ev);
                }
            }
        }
    }
    dst.sort_by_frame();
}

/// Sums the contributions of `span` into `dst`. Returns `false` if every contribution was silent
/// (then `dst` is untouched).
unsafe fn mix_into(ctx: &BlockCtx<'_, '_, '_>, span: Span, dst: &mut AudioViewMut<'_>) -> bool {
    let plan = ctx.plan;
    let frames = ctx.frames;
    let mut target = MixTarget::new(dst);
    for index in span.range() {
        let m = &plan.mixes[index];
        // SAFETY: a mix entry belongs to exactly one consumer step; only that step (running
        // now) touches its fade state.
        let fade = unsafe { &mut *plan.fades[index].get() };
        if fade.active() {
            // SAFETY: as for the plain mix below.
            unsafe { mix_fading(ctx, m, fade, &mut target) };
            continue;
        }
        match m.src {
            MixSrc::Buffer(r) => {
                if plan.buffers.is_silent(r.buf) {
                    continue;
                }
                // SAFETY: the source value was produced by a completed predecessor and is not
                // written until all its readers (including this step) are done.
                let view = unsafe { plan.buffers.view(r, frames) };
                target.add(m.map, m.gain, |ch| {
                    view.get_channel(ch).map(|c| (c, &[][..]))
                });
            }
            MixSrc::Delay {
                line,
                frames: delay,
            } => {
                // SAFETY: the line is written only by its (completed) source step.
                let line = unsafe { &*plan.lines[line as usize].get() };
                let Some(start) = line.tap(delay as usize, frames) else {
                    continue;
                };
                target.add(m.map, m.gain, |ch| line.parts(ch, start, frames));
            }
        }
    }
    target.written()
}

/// Mixes one route while it cross-fades from its old taps to its current delay.
///
/// # Safety
/// As [`mix_into`]: the source step completed and the fade belongs to the running step.
unsafe fn mix_fading(
    ctx: &BlockCtx<'_, '_, '_>,
    m: &Mix,
    fade: &mut Fade,
    target: &mut MixTarget<'_, '_>,
) {
    let plan = ctx.plan;
    let frames = ctx.frames;
    let pos = fade.pos;
    let new_weight =
        move |i: usize| Fade::progress(pos.saturating_add(u32::try_from(i).unwrap_or(u32::MAX)));
    // New tap, fading in.
    match m.src {
        MixSrc::Buffer(r) => {
            if !plan.buffers.is_silent(r.buf) {
                // SAFETY: produced by a completed predecessor; read only.
                let view = unsafe { plan.buffers.view(r, frames) };
                target.add_weighted(m.map, m.gain, new_weight, |ch| {
                    view.get_channel(ch).map(|c| (c, &[][..]))
                });
            }
        }
        MixSrc::Delay {
            line,
            frames: delay,
        } => {
            // SAFETY: the line is written only by its (completed) source step.
            let line = unsafe { &*plan.lines[line as usize].get() };
            if let Some(start) = line.tap(delay as usize, frames) {
                target.add_weighted(m.map, m.gain, new_weight, |ch| {
                    line.parts(ch, start, frames)
                });
            }
        }
    }
    // Old taps, fading out (only taps the line can serve were kept at the swap).
    if let Some(line) = m.line {
        // SAFETY: as above.
        let line = unsafe { &*plan.lines[line as usize].get() };
        for &(delay, w) in fade.taps() {
            if let Some(start) = line.tap(delay as usize, frames) {
                target.add_weighted(
                    m.map,
                    m.gain,
                    |i| w * (1.0 - new_weight(i)),
                    |ch| line.parts(ch, start, frames),
                );
            }
        }
    }
    fade.pos = pos.saturating_add(u32::try_from(frames).unwrap_or(u32::MAX));
    if fade.pos >= FADE_FRAMES {
        *fade = Fade::default();
    }
}

unsafe fn record_pushes(ctx: &BlockCtx<'_, '_, '_>, step: &Step) {
    let plan = ctx.plan;
    for p in &plan.pushes[step.pushes.range()] {
        // SAFETY: the line is written only by this step; its readers run after it.
        let line = unsafe { &mut *plan.lines[p.line as usize].get() };
        if plan.buffers.is_silent(p.src.buf) {
            line.push(None, ctx.frames);
        } else {
            // SAFETY: the buffer holds this step's output; nobody writes it during this read.
            let view = unsafe { plan.buffers.view(p.src, ctx.frames) };
            line.push(Some(&view), ctx.frames);
        }
    }
}

unsafe fn run_audio_input(ctx: &BlockCtx<'_, '_, '_>, step: &Step, port: u32) {
    let Some(buf) = step.main else {
        return;
    };
    let bufs = &ctx.plan.buffers;
    match ctx.io.audio_in.get(port as usize) {
        Some(src) if !src.is_empty() => {
            // SAFETY: the step owns its output buffer while running.
            let mut dst = unsafe { bufs.view_mut(buf, ctx.frames) };
            let mut loud = false;
            for ch in 0..dst.num_channels() {
                let d = dst.channel_mut(ch);
                match src.get_channel(ch) {
                    Some(s) => {
                        let n = d.len().min(s.len());
                        d[..n].copy_from_slice(&s[..n]);
                        d[n..].fill(0.0);
                        // Exact digital silence lets downstream sleeping nodes stay asleep.
                        loud = loud || d.iter().any(|x| *x != 0.0);
                    }
                    None => d.fill(0.0),
                }
            }
            bufs.set_silent(buf.buf, !loud);
        }
        _ => bufs.set_silent(buf.buf, true),
    }
}

fn set_outputs_silent(plan: &GraphPlan, step: &Step, silent: bool) {
    if let Some(main) = step.main {
        plan.buffers.set_silent(main.buf, silent);
    }
    for out in &plan.aux_outs[step.aux_out.range()] {
        plan.buffers.set_silent(out.buf, silent);
    }
}

unsafe fn run_processor(ctx: &BlockCtx<'_, '_, '_>, step: &Step, scratch: &mut Scratch) {
    let plan = ctx.plan;
    let bufs = &plan.buffers;
    let frames = ctx.frames;
    // SAFETY: the step exclusively owns its main, aux-in and aux-out buffers, its event buffers
    // and its node state while it runs (schedule invariant, see `run_step`).
    unsafe {
        // 1. Inputs (the consumer sums, in the plan's fixed order).
        let mut main_silent = true;
        if let Some(main) = step.main {
            if step.inplace {
                main_silent = bufs.is_silent(main.buf);
            } else if step.main_in_channels > 0 {
                let r = BufRef {
                    buf: main.buf,
                    channels: step.main_in_channels,
                };
                let mut dst = bufs.view_mut(r, frames);
                main_silent = !mix_into(ctx, step.main_mixes, &mut dst);
            }
        }
        let aux_ins = &plan.aux_ins[step.aux_in.range()];
        let mut aux_silent = true;
        for ai in aux_ins {
            let mut dst = bufs.view_mut(ai.buf, frames);
            let silent = !mix_into(ctx, ai.mixes, &mut dst);
            bufs.set_silent(ai.buf.buf, silent);
            aux_silent &= silent;
        }
        let events: &[Event] = match step.ev_in {
            Some(e) => {
                let buf = &mut *plan.ev_bufs[e as usize].get();
                merge_events(ctx, step.ev_mixes, buf);
                buf.as_slice()
            }
            None => &[],
        };
        let events_out: &mut EventBuffer = match step.ev_out {
            Some(e) => &mut *plan.ev_bufs[e as usize].get(),
            None => &mut scratch.discard,
        };
        events_out.clear();

        // 2. Node lookup and sleep check.
        let Some(state) = ctx.nodes.state_ptr(step.node) else {
            Counters::bump(&ctx.counters.missing);
            set_outputs_silent(plan, step, true);
            return;
        };
        let state = &mut *state;
        if state.asleep && main_silent && aux_silent && events.is_empty() {
            Counters::bump(&ctx.counters.skipped);
            set_outputs_silent(plan, step, true);
            return;
        }

        // 3. Materialize lazily cleared buffers.
        let main_view = match step.main {
            Some(main) => {
                let mut v = bufs.view_mut(main, frames);
                if main_silent {
                    v.clear();
                } else {
                    for ch in usize::from(step.main_in_channels)..v.num_channels() {
                        v.channel_mut(ch).fill(0.0);
                    }
                }
                v
            }
            None => AudioViewMut::empty(),
        };
        let aux_outs = &plan.aux_outs[step.aux_out.range()];
        let n_in = aux_ins.len().min(MAX_AUX_BUSES);
        let n_out = aux_outs.len().min(MAX_AUX_BUSES);
        let mut in_store: [MaybeUninit<AudioView<'_>>; MAX_AUX_BUSES] =
            [const { MaybeUninit::uninit() }; MAX_AUX_BUSES];
        let mut out_store: [MaybeUninit<AudioViewMut<'_>>; MAX_AUX_BUSES] =
            [const { MaybeUninit::uninit() }; MAX_AUX_BUSES];
        for (slot, ai) in in_store.iter_mut().zip(aux_ins) {
            if bufs.is_silent(ai.buf.buf) {
                bufs.view_mut(ai.buf, frames).clear();
            }
            slot.write(bufs.view(ai.buf, frames));
        }
        for (slot, out) in out_store.iter_mut().zip(aux_outs) {
            let mut v = bufs.view_mut(*out, frames);
            v.clear();
            slot.write(v);
        }
        // SAFETY: the first `n_in` / `n_out` elements were initialized above; the views have no
        // drop glue, so leaving the arrays as `MaybeUninit` leaks nothing.
        let aux_inputs: &[AudioView<'_>] =
            core::slice::from_raw_parts(in_store.as_ptr().cast(), n_in);
        let aux_outputs: &mut [AudioViewMut<'_>] =
            core::slice::from_raw_parts_mut(out_store.as_mut_ptr().cast(), n_out);

        // 4. Process.
        let mut pctx = ProcessContext {
            frames: u32::try_from(frames).unwrap_or(u32::MAX),
            main: main_view,
            aux_inputs,
            aux_outputs,
            events_in: events,
            events_out,
            sysex_in: &[],
            transport: ctx.transport,
        };
        let status = state.processor.process(&mut pctx);
        Counters::bump(&ctx.counters.processed);
        state.asleep = status == ProcessStatus::Sleep;
        if status == ProcessStatus::Error {
            Counters::bump(&ctx.counters.errors);
        }
        let silent = status == ProcessStatus::Sleep;
        set_outputs_silent(plan, step, silent);

        // 5. Containment.
        if step.sanitize && !silent {
            if let Some(main) = step.main {
                let r = BufRef {
                    buf: main.buf,
                    channels: step.main_out_channels,
                };
                sanitize(&mut bufs.view_mut(r, frames));
            }
            for out in aux_outs {
                sanitize(&mut bufs.view_mut(*out, frames));
            }
        }
    }
}

/// Clears every external output (used when a block cannot be processed).
pub(crate) fn silence_io(io: &mut GraphIo<'_, '_>) {
    for out in io.audio_out.iter_mut() {
        out.clear();
    }
    for out in io.events_out.iter_mut() {
        out.clear();
    }
}

/// Plan executor: owns the active plan and the node store; runs on the audio thread, serially
/// or with the help of a [`WorkerPool`].
///
/// Dropping an executor drops its processors on the dropping thread. Per the `Processor`
/// thread rule that must be the control (main) thread: stop processing, move the executor
/// back and drop it there, or take the processors out with [`into_parts`](Self::into_parts).
pub struct Executor {
    plan: Box<GraphPlan>,
    nodes: NodeStore,
    clock: u64,
    scratch: ScratchSet,
    counters: Counters,
    pool: Option<Arc<dyn WorkerPool>>,
    parallel: ParallelConfig,
    profiling: bool,
}

impl core::fmt::Debug for Executor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Executor")
            .field("plan", &self.plan)
            .field("nodes", &self.nodes)
            .field("clock", &self.clock)
            .field("pool", &self.pool)
            .finish()
    }
}

impl Executor {
    /// An executor for `plan` with the processors in `nodes` (allocates scratch; control thread).
    pub fn new(plan: GraphPlan, nodes: NodeStore) -> Self {
        Self::from_boxed(Box::new(plan), nodes)
    }

    /// Like [`new`](Self::new) with an already boxed plan.
    pub fn from_boxed(plan: Box<GraphPlan>, nodes: NodeStore) -> Self {
        Self {
            plan,
            nodes,
            clock: 0,
            scratch: ScratchSet::new(1),
            counters: Counters::default(),
            pool: None,
            parallel: ParallelConfig::new(48_000.0),
            profiling: false,
        }
    }

    /// Turns per-node timing on or off (see [`NodeTimings`](crate::NodeTimings)): while on,
    /// every step reads the host clock twice per block and updates its plan's atomic slot.
    /// Real-time safe; takes effect at the next block.
    pub fn set_profiling(&mut self, on: bool) {
        self.profiling = on;
    }

    /// `true` while per-node timing is on.
    pub fn profiling(&self) -> bool {
        self.profiling
    }

    /// The active plan's timing slots (see [`GraphPlan::timings`]).
    pub fn timings(&self) -> crate::NodeTimings {
        self.plan.timings()
    }

    /// Runs blocks on `pool` (the calling thread participates) whenever the plan has at least
    /// `config.min_steps` steps and more than one step per level; `None` returns to serial
    /// execution. Allocates per-thread scratch: call off the audio thread.
    pub fn set_pool(&mut self, pool: Option<Arc<dyn WorkerPool>>, config: ParallelConfig) {
        let participants = pool.as_ref().map_or(1, |p| p.num_workers() + 1);
        self.scratch = ScratchSet::new(participants);
        self.pool = pool;
        self.parallel = config;
    }

    /// The worker pool, if any.
    pub fn pool(&self) -> Option<&Arc<dyn WorkerPool>> {
        self.pool.as_ref()
    }

    /// Helpers to wake for the active plan (0 = serial).
    fn helpers(&self) -> usize {
        let Some(pool) = &self.pool else {
            return 0;
        };
        if self.plan.steps.len() < self.parallel.min_steps.max(2) {
            return 0;
        }
        pool.num_workers()
            .min(self.parallel.helper_limit())
            .min((self.plan.width as usize).saturating_sub(1))
            .min((self.plan.parallelism as usize).saturating_sub(1))
            .min(self.scratch.len() - 1)
    }

    /// Processes one block. Real-time safe.
    pub fn process(&mut self, io: &mut GraphIo<'_, '_>) {
        let frames = io.frames as usize;
        if frames == 0 {
            return;
        }
        if frames > self.plan.max_block as usize {
            self.counters.oversized();
            silence_io(io);
            return;
        }
        // Same floating-point mode on every thread (helpers set it too): results do not depend on
        // which thread ran a step, or on the caller's mode.
        let _ftz = DenormalGuard::new();
        let (raw, transport) = IoRaw::new(io);
        let ctx = BlockCtx {
            plan: &self.plan,
            nodes: &self.nodes,
            io: &raw,
            transport,
            frames,
            clock: self.clock,
            counters: &self.counters,
            profile: self.profiling,
        };
        let helpers = self.helpers();
        match &self.pool {
            Some(pool) if helpers > 0 => {
                // SAFETY: this executor runs one block at a time (`&mut self`) and owns the scratch
                // set. By the contract of `WorkerPool`, no participant is left when the call returns,
                // so the next block and the serial path never meet one.
                let run =
                    unsafe { run_block(&ctx, &**pool, helpers, &self.parallel, &self.scratch) };
                let cutover = self.plan.sched.cut_over();
                let staged = self.plan.sched.staged();
                let telemetry = self.plan.sched.telemetry();
                self.counters
                    .parallel(run.joined, cutover, staged, telemetry);
            }
            _ => {
                let scratch = self.scratch.first();
                for index in 0..self.plan.steps.len() {
                    // SAFETY: single thread, topological order: every predecessor already ran
                    // in this block and no two steps run concurrently.
                    unsafe { run_step(&ctx, index, scratch) };
                }
            }
        }
        self.counters.block();
        self.clock += frames as u64;
    }

    /// The active plan.
    pub fn plan(&self) -> &GraphPlan {
        &self.plan
    }

    /// The processors.
    pub fn nodes(&self) -> &NodeStore {
        &self.nodes
    }

    /// The processors, mutably (for example to add or remove nodes between blocks).
    pub fn nodes_mut(&mut self) -> &mut NodeStore {
        &mut self.nodes
    }

    /// Frames processed so far.
    pub fn clock(&self) -> u64 {
        self.clock
    }

    /// Counter snapshot.
    pub fn counters(&self) -> ExecCounters {
        self.counters.snapshot()
    }

    /// Installs `plan`, carrying delay-line history (and pending delayed events) of source buses
    /// that exist in both plans. Every route whose delay differs between the plans (latency
    /// change, compensation bypass) cross-fades from its old to its new delay over 256 frames;
    /// a swap during a fade starts from the fade's current mix (at most three old taps; more
    /// are folded into the nearest). Old taps need history in `plan`: compile it with
    /// [`compile_after`](crate::compile_after). Returns the previous plan; drop it off the
    /// audio thread. Real-time safe apart from the history copy when a line changes shape
    /// (bounded by the line capacity).
    pub fn swap_plan(&mut self, plan: Box<GraphPlan>) -> Box<GraphPlan> {
        let mut old = core::mem::replace(&mut self.plan, plan);
        carry_state(&mut self.plan, &mut old);
        old
    }

    /// Takes over the delay history of `old`'s plan (see [`GraphPlan::adopt_history`]) and moves
    /// its pending delayed events onto this executor's clock, so a plan replacement that builds a
    /// new executor stays click-free on unchanged paths. Call between blocks of both executors.
    /// Real-time safe.
    pub fn adopt_history(&mut self, old: &mut Executor) {
        let delta = self.clock.wrapping_sub(old.clock);
        if delta != 0 {
            for line in &mut old.plan.ev_lines {
                line.get_mut().rebase(delta);
            }
        }
        carry_state(&mut self.plan, &mut old.plan);
    }

    /// Flushes delay lines and pending delayed events of the active plan (see
    /// [`GraphPlan::reset_delays`]). Processor state is untouched. Real-time safe.
    pub fn reset_delays(&mut self) {
        self.plan.reset_delays();
    }

    /// Splits the executor into its plan and node store.
    pub fn into_parts(self) -> (Box<GraphPlan>, NodeStore) {
        (self.plan, self.nodes)
    }
}

/// Moves delay history from `old` into matching lines of `new` (both sorted by key) and starts
/// a cross-fade on every route whose delay changed.
/// Real-time safe: merge walks over sorted key arrays, swaps or bounded copies.
pub(crate) fn carry_state(new: &mut GraphPlan, old: &mut GraphPlan) {
    let (mut i, mut j) = (0, 0);
    while i < new.line_keys.len() && j < old.line_keys.len() {
        match new.line_keys[i].cmp(&old.line_keys[j]) {
            core::cmp::Ordering::Less => i += 1,
            core::cmp::Ordering::Greater => j += 1,
            core::cmp::Ordering::Equal => {
                new.lines[i].get_mut().adopt(old.lines[j].get_mut());
                i += 1;
                j += 1;
            }
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < new.ev_line_keys.len() && j < old.ev_line_keys.len() {
        match new.ev_line_keys[i].cmp(&old.ev_line_keys[j]) {
            core::cmp::Ordering::Less => i += 1,
            core::cmp::Ordering::Greater => j += 1,
            core::cmp::Ordering::Equal => {
                new.ev_lines[i].get_mut().adopt(old.ev_lines[j].get_mut());
                i += 1;
                j += 1;
            }
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < new.mix_keys.len() && j < old.mix_keys.len() {
        let (nk, ni) = new.mix_keys[i];
        let (ok, oi) = old.mix_keys[j];
        match nk.cmp(&ok) {
            core::cmp::Ordering::Less => i += 1,
            core::cmp::Ordering::Greater => j += 1,
            core::cmp::Ordering::Equal => {
                let old_mix = old.mixes[oi as usize];
                let old_fade = *old.fades[oi as usize].get_mut();
                let fade = start_fade(new, ni as usize, &old_mix, &old_fade);
                *new.fades[ni as usize].get_mut() = fade;
                i += 1;
                j += 1;
            }
        }
    }
}

/// The cross-fade route `index` of `new` starts with when it replaces `old_mix` (whose fade
/// state is `old_fade`): the old route's current output, as weighted taps, fading into the new
/// delay. Taps the new plan's history line cannot serve are dropped (their weight goes to the
/// others); with no servable tap, or no change, there is no fade.
fn start_fade(new: &GraphPlan, index: usize, old_mix: &Mix, old_fade: &Fade) -> Fade {
    let mix = &new.mixes[index];
    let target = mix.delay();
    // The old route's output right now, as (delay, weight) taps.
    let mut taps = [(0u32, 0f32); FADE_TAPS + 1];
    let mut len = 0;
    if old_fade.active() {
        let h = Fade::progress(old_fade.pos);
        for &(d, w) in old_fade.taps() {
            taps[len] = (d, w * (1.0 - h));
            len += 1;
        }
        taps[len] = (old_mix.delay(), h);
        len += 1;
    } else {
        taps[0] = (old_mix.delay(), 1.0);
        len = 1;
    }
    // The new delay itself is not an old tap: its weight is simply carried by the fade-in.
    // Keep taps the history line can serve; merge equal delays.
    let capacity = mix.line.map_or(0, |l| {
        // SAFETY: `new` is not executing (plan swap between blocks); reading the shape only.
        unsafe { &*new.lines[l as usize].get() }.capacity()
    });
    let max_block = new.max_block as usize;
    let mut out = [(0u32, 0f32); FADE_TAPS + 1];
    let mut n = 0;
    for &(d, w) in &taps[..len] {
        if w <= 0.0 || d as usize + max_block > capacity {
            continue;
        }
        if let Some(t) = out[..n].iter_mut().find(|t| t.0 == d) {
            t.1 += w;
        } else {
            out[n] = (d, w);
            n += 1;
        }
    }
    // Nothing to fade from, or already exactly at the target.
    if n == 0 || (n == 1 && out[0].0 == target && !old_fade.active()) {
        return Fade::default();
    }
    // Too many taps: fold the lightest into the tap with the closest delay.
    while n > FADE_TAPS {
        let (light, _) = out[..n]
            .iter()
            .enumerate()
            .min_by(|a, b| a.1.1.total_cmp(&b.1.1))
            .unwrap_or((0, &(0, 0.0)));
        let (ld, lw) = out[light];
        let near = out[..n]
            .iter()
            .enumerate()
            .filter(|(k, _)| *k != light)
            .min_by_key(|(_, t)| t.0.abs_diff(ld))
            .map_or(0, |(k, _)| k);
        out[near].1 += lw;
        out[light] = out[n - 1];
        n -= 1;
    }
    let total: f32 = out[..n].iter().map(|t| t.1).sum();
    let mut fade = Fade::default();
    for (k, &(d, w)) in out[..n].iter().enumerate() {
        fade.taps[k] = (d, w / total);
    }
    fade.len = u8::try_from(n).unwrap_or(0);
    fade
}
