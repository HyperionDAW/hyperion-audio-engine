//! Live graph: edits on a control thread, glitch-free plan swaps on the audio thread.
//!
//! [`graph`] returns a [`GraphController`] (control thread: owns the [`GraphModel`], prepares
//! processors, compiles plans) and a [`GraphRuntime`] (audio thread: owns the
//! [`Executor`] and the node arena). [`GraphController::commit`] compiles the edited model and
//! sends one update (new plan, processors to add, ids to remove, a larger arena when needed)
//! through a wait-free SPSC queue. At the start of the next block the runtime applies every
//! queued update in order: it moves the arena into the larger storage, takes removed processors
//! out, inserts new ones, and swaps the plan, carrying delay-line history of source buses that
//! exist in both plans (unchanged paths continue without a click). Nothing is allocated or freed
//! on the audio thread.
//!
//! The applied update (now holding the replaced plan, the old arena storage and the removed
//! processors) goes back to the controller on a second queue. [`GraphController::collect`] hands
//! the removed processors to the caller (still prepared: release them or keep them for undo) and
//! retires the rest to the [`hyperion_rt::collector`].
//!
//! # Threads
//! Processors are prepared, released and dropped only on the controller's thread — the main
//! thread when the graph hosts plugins (VST3 requires `setupProcessing`, `setActive` and
//! `terminate` there). The collector never receives a processor. After the audio device has
//! stopped, move the runtime back and call [`GraphController::shutdown`]: it returns every
//! processor still in the arena or in flight.
//!
//! Latency changes reported by a processor's owner ([`LatencyCell`]) or set with
//! [`GraphController::set_latency`] are picked up by the next commit, which recompiles PDC.

use core::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use hyperion_core::{PrepareInfo, ProcessMode, Processor, ProcessorError};
use hyperion_rt::collector::{Handle, Owned};
use hyperion_rt::spsc;

use crate::compile::{CompileError, CompileOptions, compile, compile_after};
use crate::exec::{ExecCounters, Executor, GraphIo};
use crate::model::{AudioConnection, EdgeId, GraphModel, ModelError, NodeId, NodeKind, NodeSpec};
use crate::node::{NodeEntry, NodeStore};
use crate::parallel::{ParallelConfig, WorkerPool};
use crate::plan::{GraphPlan, LatencyReport, RouteHistory};
use crate::profile::NodeTimings;

/// Configuration of a live graph.
#[derive(Debug, Clone)]
pub struct GraphConfig {
    /// Sample rate given to [`Processor::prepare`].
    pub sample_rate: f64,
    /// Processing mode given to [`Processor::prepare`].
    pub mode: ProcessMode,
    /// Compiler options; `compile.max_block` is the largest block the runtime accepts.
    pub compile: CompileOptions,
    /// Updates that may be in flight at once (committed but not yet collected). Default 16.
    pub queue_capacity: usize,
    /// Initial node-arena slots; the arena grows by doubling through an update. Default 256.
    pub node_capacity: usize,
}

impl GraphConfig {
    /// Real-time configuration for `sample_rate` and blocks of at most `max_block` frames.
    pub fn new(sample_rate: f64, max_block: u32) -> Self {
        Self {
            sample_rate,
            mode: ProcessMode::Realtime,
            compile: CompileOptions::new(max_block),
            queue_capacity: 16,
            node_capacity: 256,
        }
    }

    /// Sets the processing mode.
    #[must_use]
    pub fn with_mode(mut self, mode: ProcessMode) -> Self {
        self.mode = mode;
        self
    }
}

/// Latency in frames published by a processor's owner (for example a plugin adapter reacting to
/// a latency-change notification) from any thread. Cheap to clone; all clones share one value.
#[derive(Debug, Clone, Default)]
pub struct LatencyCell(Arc<AtomicU32>);

impl LatencyCell {
    /// A cell holding `frames`.
    pub fn new(frames: u32) -> Self {
        Self(Arc::new(AtomicU32::new(frames)))
    }

    /// Publishes a new latency. Real-time safe.
    pub fn set(&self, frames: u32) {
        self.0.store(frames, Ordering::Relaxed);
    }

    /// The published latency.
    pub fn get(&self) -> u32 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Error from a [`GraphController`] edit.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum GraphError {
    /// The model rejected the edit.
    Model(ModelError),
    /// The connection would close a cycle.
    WouldCycle {
        /// Source of the rejected connection.
        from: NodeId,
        /// Destination of the rejected connection.
        to: NodeId,
    },
    /// [`Processor::prepare`] failed; the processor was dropped.
    Prepare(ProcessorError),
}

impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Model(e) => write!(f, "{e}"),
            Self::WouldCycle { from, to } => {
                write!(f, "connecting {from} to {to} would create a cycle")
            }
            Self::Prepare(e) => write!(f, "prepare failed: {e}"),
        }
    }
}

impl std::error::Error for GraphError {}

impl From<ModelError> for GraphError {
    fn from(e: ModelError) -> Self {
        Self::Model(e)
    }
}

/// Error from [`GraphController::commit`]. The edits stay pending in both cases.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CommitError {
    /// `queue_capacity` updates are in flight: the audio thread has not caught up (or is not
    /// running). Retry after it processed a block.
    Busy,
    /// The model does not compile.
    Compile(CompileError),
}

impl fmt::Display for CommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => f.write_str("too many graph updates in flight"),
            Self::Compile(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CommitError {}

/// A processor removed from the running graph, handed back by [`GraphController::collect`].
pub type RemovedNode = (NodeId, Box<dyn Processor>);

/// One plan change travelling to the audio thread and back.
struct Update {
    /// New plan on the way in; the replaced plan on the way back.
    plan: Option<Box<GraphPlan>>,
    /// Larger arena storage on the way in; the old (empty) storage on the way back.
    storage: Option<Vec<Option<NodeEntry>>>,
    /// Processors to take out of the arena (applied before `adds`).
    removes: Vec<NodeId>,
    /// Processors to insert.
    adds: Vec<Option<RemovedNode>>,
    /// Filled by the audio thread with the removed (or, defensively, displaced or unplaceable)
    /// processors. One slot per remove and add, so the audio thread never allocates.
    removed: Vec<Option<RemovedNode>>,
}

/// Creates a live graph: an empty model on the controller side, an empty plan on the runtime
/// side. Garbage (replaced plans, old arena storage) is retired to `collector`.
///
/// # Errors
/// [`CompileError::ZeroBlock`] when `config.compile.max_block` is zero.
pub fn graph(
    config: GraphConfig,
    collector: &Handle,
) -> Result<(GraphController, GraphRuntime), CompileError> {
    let model = GraphModel::new();
    let plan = compile(&model, &config.compile)?;
    let latency = plan.latency().clone();
    let history = plan.route_history();
    let timings = plan.timings();
    let capacity = config.queue_capacity.max(1);
    let (to_rt, from_ctl) = spsc::channel(capacity);
    let (to_ctl, from_rt) = spsc::channel(capacity);
    let arena = config.node_capacity.max(1);
    let runtime = GraphRuntime {
        exec: Executor::new(plan, NodeStore::with_capacity(arena)),
        from_ctl,
        to_ctl,
        stash: Vec::with_capacity(capacity),
        applied: 0,
    };
    let controller = GraphController {
        latency,
        model,
        config,
        handle: collector.clone(),
        to_rt,
        from_rt,
        capacity,
        in_flight: 0,
        arena,
        adds: Vec::new(),
        removes: Vec::new(),
        dirty: false,
        watches: Vec::new(),
        retired: Vec::new(),
        commits: 0,
        history,
        timings,
    };
    Ok((controller, runtime))
}

/// Control-thread side of a live graph. Edits change the model immediately and reach the audio
/// thread on [`commit`](Self::commit).
///
/// When the graph hosts plugins the controller lives on the main thread: processors are
/// prepared there ([`add_processor`](Self::add_processor)) and come back there for release and
/// drop ([`collect`](Self::collect), [`remove_node`](Self::remove_node),
/// [`shutdown`](Self::shutdown)).
pub struct GraphController {
    model: GraphModel,
    config: GraphConfig,
    handle: Handle,
    to_rt: spsc::Producer<Owned<Update>>,
    from_rt: spsc::Consumer<Owned<Update>>,
    capacity: usize,
    in_flight: usize,
    /// Arena slots the runtime has once every sent update is applied.
    arena: usize,
    adds: Vec<RemovedNode>,
    removes: Vec<NodeId>,
    dirty: bool,
    /// Route delays of the last committed plan (lines the next plan keeps for cross-fades).
    history: RouteHistory,
    /// Timing slots of the last committed plan.
    timings: NodeTimings,
    watches: Vec<(NodeId, LatencyCell)>,
    retired: Vec<RemovedNode>,
    latency: LatencyReport,
    commits: u64,
}

impl fmt::Debug for GraphController {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GraphController")
            .field("nodes", &self.model.len())
            .field("in_flight", &self.in_flight)
            .field("arena", &self.arena)
            .field("dirty", &self.dirty)
            .field("commits", &self.commits)
            .finish_non_exhaustive()
    }
}

impl GraphController {
    /// The edited model (ahead of the audio thread until the next commit is applied).
    pub fn model(&self) -> &GraphModel {
        &self.model
    }

    /// The configuration.
    pub fn config(&self) -> &GraphConfig {
        &self.config
    }

    /// Prepares `processor` for `spec.layout` and adds it as a node. Its reported
    /// [`latency_frames`](Processor::latency_frames) replaces `spec.latency`.
    ///
    /// # Errors
    /// [`GraphError::Prepare`] (the processor is dropped) or a model error.
    pub fn add_processor(
        &mut self,
        spec: NodeSpec,
        mut processor: Box<dyn Processor>,
    ) -> Result<NodeId, GraphError> {
        let info = PrepareInfo {
            sample_rate: self.config.sample_rate,
            max_block_frames: self.config.compile.max_block,
            mode: self.config.mode,
            layout: spec.layout.clone(),
        };
        processor.prepare(&info).map_err(GraphError::Prepare)?;
        let latency = processor.latency_frames();
        let id = self.model.add_node(spec.with_latency(latency))?;
        self.adds.push((id, processor));
        self.dirty = true;
        Ok(id)
    }

    /// Adds a graph audio input port (see [`GraphModel::add_audio_input`]).
    ///
    /// # Errors
    /// A model error.
    pub fn add_audio_input(&mut self, port: u32, channels: u16) -> Result<NodeId, GraphError> {
        let id = self.model.add_audio_input(port, channels)?;
        self.dirty = true;
        Ok(id)
    }

    /// Adds a graph audio output port (see [`GraphModel::add_audio_output`]).
    ///
    /// # Errors
    /// A model error.
    pub fn add_audio_output(&mut self, port: u32, channels: u16) -> Result<NodeId, GraphError> {
        let id = self.model.add_audio_output(port, channels)?;
        self.dirty = true;
        Ok(id)
    }

    /// Adds a graph event input port.
    ///
    /// # Errors
    /// A model error.
    pub fn add_event_input(&mut self, port: u32) -> Result<NodeId, GraphError> {
        let id = self.model.add_event_input(port)?;
        self.dirty = true;
        Ok(id)
    }

    /// Adds a graph event output port.
    ///
    /// # Errors
    /// A model error.
    pub fn add_event_output(&mut self, port: u32) -> Result<NodeId, GraphError> {
        let id = self.model.add_event_output(port)?;
        self.dirty = true;
        Ok(id)
    }

    /// Removes a node and its connections. A processor that never reached the audio thread is
    /// returned at once; otherwise it comes back through [`collect`](Self::collect) after the
    /// audio thread let go of it.
    ///
    /// # Errors
    /// [`ModelError::UnknownNode`].
    pub fn remove_node(&mut self, id: NodeId) -> Result<Option<Box<dyn Processor>>, GraphError> {
        let info = self.model.remove_node(id)?;
        self.watches.retain(|(n, _)| *n != id);
        self.dirty = true;
        if let Some(pos) = self.adds.iter().position(|(n, _)| *n == id) {
            return Ok(Some(self.adds.swap_remove(pos).1));
        }
        if info.kind == NodeKind::Processor {
            self.removes.push(id);
        }
        Ok(None)
    }

    /// Connects audio; rejects connections that would close a cycle.
    ///
    /// # Errors
    /// [`GraphError::WouldCycle`] or a model error.
    pub fn connect(&mut self, conn: AudioConnection) -> Result<EdgeId, GraphError> {
        if conn.from != conn.to && self.model.reaches(conn.to, conn.from) {
            return Err(GraphError::WouldCycle {
                from: conn.from,
                to: conn.to,
            });
        }
        let id = self.model.connect(conn)?;
        self.dirty = true;
        Ok(id)
    }

    /// Connects events; rejects connections that would close a cycle.
    ///
    /// # Errors
    /// [`GraphError::WouldCycle`] or a model error.
    pub fn connect_events(&mut self, from: NodeId, to: NodeId) -> Result<EdgeId, GraphError> {
        if from != to && self.model.reaches(to, from) {
            return Err(GraphError::WouldCycle { from, to });
        }
        let id = self.model.connect_events(from, to)?;
        self.dirty = true;
        Ok(id)
    }

    /// Removes a connection.
    ///
    /// # Errors
    /// [`ModelError::UnknownConnection`].
    pub fn disconnect(&mut self, id: EdgeId) -> Result<(), GraphError> {
        self.model.disconnect(id)?;
        self.dirty = true;
        Ok(())
    }

    /// Changes a connection's gain (takes effect with the next plan, without ramp).
    ///
    /// # Errors
    /// A model error.
    pub fn set_gain(&mut self, id: EdgeId, gain: f32) -> Result<(), GraphError> {
        self.model.set_gain(id, gain)?;
        self.dirty = true;
        Ok(())
    }

    /// Switches plug-in delay compensation of an audio connection (live monitoring); the next
    /// commit cross-fades the route from its old to its new delay. Returns `true` if it changed.
    ///
    /// # Errors
    /// [`ModelError::UnknownConnection`].
    pub fn set_compensated(&mut self, id: EdgeId, compensate: bool) -> Result<bool, GraphError> {
        let changed = self.model.set_compensated(id, compensate)?;
        self.dirty |= changed;
        Ok(changed)
    }

    /// Sets a node's latency (PDC is recompiled on the next commit). Returns `true` if it
    /// changed.
    ///
    /// # Errors
    /// [`ModelError::UnknownNode`].
    pub fn set_latency(&mut self, id: NodeId, frames: u32) -> Result<bool, GraphError> {
        let changed = self.model.set_latency(id, frames)?;
        self.dirty |= changed;
        Ok(changed)
    }

    /// Sets a node's scheduling cost hint ([`GraphModel::set_cost`]); the next commit reorders
    /// the schedule. Returns `true` if it changed.
    ///
    /// # Errors
    /// [`ModelError::UnknownNode`].
    pub fn set_cost(&mut self, id: NodeId, cost_ns: u32) -> Result<bool, GraphError> {
        let changed = self.model.set_cost(id, cost_ns)?;
        self.dirty |= changed;
        Ok(changed)
    }

    /// Copies the measured mean block time of every node of the running plan
    /// ([`timings`](Self::timings), so profiling must be on) into its cost hint, where the hint
    /// is unset or differs from the measurement by more than `tolerance` (a fraction, for
    /// example `0.25`). Nodes not timed yet keep their hint. Returns how many hints changed;
    /// [`commit`](Self::commit) applies them (critical path first, see
    /// [`GraphModel::set_cost`]). Control thread only.
    pub fn apply_measured_costs(&mut self, tolerance: f64) -> usize {
        let mut changed = 0;
        for t in self.timings.iter() {
            if t.calls == 0 {
                continue;
            }
            let Some(old) = self.model.cost(t.node) else {
                continue;
            };
            let new = u32::try_from(t.mean_ns()).unwrap_or(u32::MAX).max(1);
            let differs = old == 0
                || (f64::from(new) - f64::from(old)).abs() > tolerance.max(0.0) * f64::from(old);
            if differs && self.model.set_cost(t.node, new).unwrap_or(false) {
                changed += 1;
            }
        }
        self.dirty |= changed > 0;
        changed
    }

    /// Follows `cell` as the latency of `id` from now on (replacing an earlier watch). Changes
    /// are picked up by [`poll_latency`](Self::poll_latency) and [`commit`](Self::commit).
    ///
    /// # Errors
    /// [`ModelError::UnknownNode`].
    pub fn watch_latency(&mut self, id: NodeId, cell: LatencyCell) -> Result<(), GraphError> {
        if !self.model.contains(id) {
            return Err(ModelError::UnknownNode(id).into());
        }
        self.watches.retain(|(n, _)| *n != id);
        self.watches.push((id, cell));
        Ok(())
    }

    /// Copies watched latencies into the model. Returns `true` if any changed.
    pub fn poll_latency(&mut self) -> bool {
        let mut changed = false;
        for (id, cell) in &self.watches {
            if let Ok(c) = self.model.set_latency(*id, cell.get()) {
                changed |= c;
            }
        }
        self.dirty |= changed;
        changed
    }

    /// `true` if there are edits the audio thread has not been sent yet.
    pub fn has_pending(&self) -> bool {
        self.dirty
    }

    /// Updates sent but not yet collected.
    pub fn in_flight(&self) -> usize {
        self.in_flight
    }

    /// Successful commits so far.
    pub fn commits(&self) -> u64 {
        self.commits
    }

    /// Latency report of the last committed plan.
    pub fn latency(&self) -> &LatencyReport {
        &self.latency
    }

    /// Per-node timing of the last committed plan (filled once the runtime applies it and
    /// profiles, see [`GraphRuntime::set_profiling`]). Readable from this thread while the audio
    /// thread runs.
    pub fn timings(&self) -> NodeTimings {
        self.timings.clone()
    }

    /// Compiles the model and sends the update to the audio thread. Returns `Ok(false)` when
    /// there was nothing to send. Polls watched latencies and reclaims applied updates first.
    ///
    /// # Errors
    /// [`CommitError::Busy`] or [`CommitError::Compile`]; edits stay pending.
    pub fn commit(&mut self) -> Result<bool, CommitError> {
        self.reclaim();
        self.poll_latency();
        if !self.dirty {
            return Ok(false);
        }
        if self.in_flight >= self.capacity {
            return Err(CommitError::Busy);
        }
        let plan = compile_after(&self.model, &self.config.compile, &self.history)
            .map_err(CommitError::Compile)?;
        let history = plan.route_history();
        let timings = plan.timings();
        let needed = self.model.slot_count();
        let storage = (needed > self.arena).then(|| {
            let slots = needed.max(self.arena.saturating_mul(2));
            NodeStore::storage_with_capacity(slots)
        });
        let latency = plan.latency().clone();
        let slots = self.removes.len() + self.adds.len();
        let mut removed = Vec::with_capacity(slots);
        removed.resize_with(slots, || None);
        let update = Update {
            plan: Some(Box::new(plan)),
            storage,
            removes: core::mem::take(&mut self.removes),
            adds: self.adds.drain(..).map(Some).collect(),
            removed,
        };
        let new_arena = update.storage.as_ref().map(Vec::capacity);
        match self.to_rt.push(Owned::new(&self.handle, update)) {
            Ok(()) => {}
            Err(mut update) => {
                // Unreachable while `in_flight < capacity`; keep the edits pending anyway.
                self.removes = core::mem::take(&mut update.removes);
                self.adds = update.adds.drain(..).flatten().collect();
                return Err(CommitError::Busy);
            }
        }
        if let Some(slots) = new_arena {
            self.arena = slots;
        }
        self.in_flight += 1;
        self.dirty = false;
        self.commits += 1;
        self.latency = latency;
        self.history = history;
        self.timings = timings;
        Ok(true)
    }

    /// Reclaims applied updates and returns the processors removed from the running graph
    /// (still prepared: call [`Processor::release`] before dropping, or keep them for undo).
    /// Replaced plans and arena storage are retired to the collector. Call regularly.
    pub fn collect(&mut self) -> Vec<RemovedNode> {
        self.reclaim();
        core::mem::take(&mut self.retired)
    }

    /// Ends the graph after the audio device has stopped: applies updates still queued for
    /// `runtime`, then returns every processor — removed ones not yet collected, the whole
    /// arena, and additions never committed — to this (main) thread for release and drop. Call
    /// on the controller's thread with the runtime moved back from the audio thread.
    pub fn shutdown(mut self, mut runtime: GraphRuntime) -> Vec<RemovedNode> {
        runtime.apply_updates();
        self.reclaim();
        for mut update in runtime.stash.drain(..) {
            self.in_flight = self.in_flight.saturating_sub(1);
            take_processors(&mut update, &mut self.retired);
        }
        let mut all = core::mem::take(&mut self.retired);
        all.extend(runtime.exec.nodes_mut().take_all());
        all.append(&mut self.adds);
        all
    }

    fn reclaim(&mut self) {
        while let Some(mut update) = self.from_rt.pop() {
            self.in_flight = self.in_flight.saturating_sub(1);
            take_processors(&mut update, &mut self.retired);
            // Plan, storage and the update itself (now without processors) are freed by the
            // collector.
            drop(update);
        }
    }
}

/// Moves every processor out of an update (removed ones, and additions it still carries).
fn take_processors(update: &mut Update, out: &mut Vec<RemovedNode>) {
    out.extend(update.removed.drain(..).flatten());
    out.extend(update.adds.drain(..).flatten());
}

/// Audio-thread side of a live graph.
///
/// Dropping a runtime drops the processors still in its arena on the dropping thread; with
/// hosted plugins, hand it back to the main thread and call [`GraphController::shutdown`].
pub struct GraphRuntime {
    exec: Executor,
    from_ctl: spsc::Consumer<Owned<Update>>,
    to_ctl: spsc::Producer<Owned<Update>>,
    /// Applied updates the way back had no room for (unreachable by construction: both queues
    /// have the same capacity and the controller keeps at most that many in flight). Kept here
    /// (preallocated) so their processors still reach the main thread via `shutdown`.
    stash: Vec<Owned<Update>>,
    applied: u64,
}

impl fmt::Debug for GraphRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GraphRuntime")
            .field("exec", &self.exec)
            .field("applied", &self.applied)
            .finish_non_exhaustive()
    }
}

impl GraphRuntime {
    /// Applies queued updates, then processes one block. Real-time safe.
    pub fn process(&mut self, io: &mut GraphIo<'_, '_>) {
        self.apply_updates();
        self.exec.process(io);
    }

    /// Applies every queued update in commit order. Real-time safe. Returns how many.
    pub fn apply_updates(&mut self) -> usize {
        let mut n = 0;
        while let Some(mut update) = self.from_ctl.pop() {
            self.apply(&mut update);
            self.applied += 1;
            n += 1;
            if let Err(update) = self.to_ctl.push(update) {
                if self.stash.len() < self.stash.capacity() {
                    self.stash.push(update);
                } else {
                    // Unreachable (see `stash`); never free on the audio thread.
                    core::mem::forget(update);
                }
            }
        }
        n
    }

    fn apply(&mut self, u: &mut Update) {
        let nodes = self.exec.nodes_mut();
        if let Some(storage) = u.storage.take() {
            u.storage = Some(nodes.migrate_into(storage));
        }
        let mut out = u.removed.iter_mut();
        let mut give_back = |entry: RemovedNode| {
            if let Some(slot) = out.next() {
                *slot = Some(entry);
            } else {
                // One slot per remove and add exists by construction; never dropped here.
                core::mem::forget(entry);
            }
        };
        for &id in &u.removes {
            if let Some(p) = nodes.remove(id) {
                give_back((id, p));
            }
        }
        for add in &mut u.adds {
            if let Some((id, p)) = add.take() {
                match nodes.insert_no_alloc(id, p) {
                    Ok(None) => {}
                    Ok(Some(displaced)) => give_back((id, displaced)),
                    Err(p) => give_back((id, p)),
                }
            }
        }
        if let Some(plan) = u.plan.take() {
            u.plan = Some(self.exec.swap_plan(plan));
        }
    }

    /// The executor (active plan, node arena, clock).
    pub fn executor(&self) -> &Executor {
        &self.exec
    }

    /// Turns per-node timing on or off (see [`Executor::set_profiling`]). Real-time safe; read
    /// the figures with [`GraphController::timings`].
    pub fn set_profiling(&mut self, on: bool) {
        self.exec.set_profiling(on);
    }

    /// Runs blocks on `pool` from now on (see [`Executor::set_pool`]). Allocates: call before
    /// moving the runtime to the audio thread.
    pub fn set_pool(&mut self, pool: Option<Arc<dyn WorkerPool>>, config: ParallelConfig) {
        self.exec.set_pool(pool, config);
    }

    /// Execution counters.
    pub fn counters(&self) -> ExecCounters {
        self.exec.counters()
    }

    /// Updates applied so far.
    pub fn applied(&self) -> u64 {
        self.applied
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use hyperion_core::{BusLayout, ProcessContext, ProcessStatus};
    use hyperion_rt::collector::Collector;

    struct Nop(u32);
    impl Processor for Nop {
        fn prepare(&mut self, _: &PrepareInfo) -> Result<(), ProcessorError> {
            Ok(())
        }
        fn process(&mut self, _: &mut ProcessContext<'_, '_>) -> ProcessStatus {
            ProcessStatus::Continue
        }
        fn latency_frames(&self) -> u32 {
            self.0
        }
    }

    fn fx() -> NodeSpec {
        NodeSpec::new("fx", BusLayout::stereo_effect())
    }

    #[test]
    fn cycles_are_rejected_eagerly() {
        let collector = Collector::new();
        let (mut ctl, _rt) = graph(GraphConfig::new(48_000.0, 64), &collector.handle()).unwrap();
        let a = ctl.add_processor(fx(), Box::new(Nop(0))).unwrap();
        let b = ctl.add_processor(fx(), Box::new(Nop(0))).unwrap();
        ctl.connect(AudioConnection::main(a, b)).unwrap();
        assert_eq!(
            ctl.connect(AudioConnection::main(b, a)),
            Err(GraphError::WouldCycle { from: b, to: a })
        );
        assert!(matches!(
            ctl.connect_events(b, a),
            Err(GraphError::WouldCycle { .. }) | Err(GraphError::Model(_))
        ));
        assert!(ctl.commit().unwrap());
    }

    #[test]
    fn updates_flow_and_processors_come_back() {
        let mut collector = Collector::new();
        let mut config = GraphConfig::new(48_000.0, 64);
        config.queue_capacity = 2;
        config.node_capacity = 1;
        let (mut ctl, mut rt) = graph(config, &collector.handle()).unwrap();
        let a = ctl.add_processor(fx(), Box::new(Nop(7))).unwrap();
        assert_eq!(ctl.model().node(a).unwrap().spec.latency, 7);
        assert!(ctl.commit().unwrap());
        assert!(!ctl.commit().unwrap(), "nothing new to send");
        let b = ctl.add_processor(fx(), Box::new(Nop(0))).unwrap();
        assert!(ctl.commit().unwrap());
        ctl.add_processor(fx(), Box::new(Nop(0))).unwrap();
        assert_eq!(ctl.commit(), Err(CommitError::Busy));
        assert_eq!(rt.apply_updates(), 2);
        assert_eq!(rt.executor().nodes().len(), 2);
        assert!(rt.executor().nodes().capacity() >= 2, "arena grew");
        assert!(ctl.commit().unwrap());
        rt.apply_updates();
        assert_eq!(rt.executor().nodes().len(), 3);

        // Removal: the processor comes back once the audio thread applied the update.
        assert!(ctl.remove_node(b).unwrap().is_none());
        ctl.commit().unwrap();
        assert!(ctl.collect().is_empty());
        rt.apply_updates();
        let back = ctl.collect();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].0, b);
        assert!(!rt.executor().nodes().contains(b));
        assert!(
            collector.collect() > 0,
            "old plans were retired to the collector"
        );

        // A processor removed before its first commit comes back directly.
        let c = ctl.add_processor(fx(), Box::new(Nop(0))).unwrap();
        assert!(ctl.remove_node(c).unwrap().is_some());
    }

    #[test]
    fn watched_latency_triggers_a_new_plan() {
        let collector = Collector::new();
        let (mut ctl, mut rt) = graph(GraphConfig::new(48_000.0, 64), &collector.handle()).unwrap();
        let a = ctl.add_processor(fx(), Box::new(Nop(0))).unwrap();
        let out = ctl.add_audio_output(0, 2).unwrap();
        ctl.connect(AudioConnection::main(a, out)).unwrap();
        let cell = LatencyCell::new(0);
        ctl.watch_latency(a, cell.clone()).unwrap();
        ctl.commit().unwrap();
        assert!(!ctl.commit().unwrap());
        cell.set(64);
        assert!(ctl.commit().unwrap());
        assert_eq!(ctl.latency().total, 64);
        rt.apply_updates();
        assert_eq!(rt.executor().plan().total_latency(), 64);
    }
}
