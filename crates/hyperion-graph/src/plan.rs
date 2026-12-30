//! Compiled, immutable schedule plus the runtime resources it owns (buffers, delay lines, event
//! buffers). Produced by [`compile`](crate::compile) off the audio thread; executed by
//! [`Executor`](crate::Executor).
//!
//! Everything is addressed by index; the audio thread never searches, hashes or allocates.
//! Steps are stored in topological order, so the serial executor simply walks them.

use core::cell::UnsafeCell;
use core::fmt;

use hyperion_core::EventBuffer;

use crate::buffers::{BufRef, BufferPool, ResolvedMap};
use crate::delay::{AudioDelay, EventDelay};
use crate::model::NodeId;
use crate::parallel::Sched;

/// Half-open index range into one of the plan's side tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Span {
    pub start: u32,
    pub len: u32,
}

impl Span {
    pub fn range(self) -> core::ops::Range<usize> {
        self.start as usize..(self.start + self.len) as usize
    }
}

/// What a step does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepKind {
    Processor,
    AudioInput { port: u32 },
    AudioOutput { port: u32, channels: u16 },
    EventInput { port: u32 },
    EventOutput { port: u32 },
}

/// One node's work for a block.
#[derive(Debug, Clone)]
pub(crate) struct Step {
    pub node: NodeId,
    pub kind: StepKind,
    /// Processor: in-place main buffer (`main_channels` wide). Audio input: its buffer.
    pub main: Option<BufRef>,
    pub main_in_channels: u16,
    pub main_out_channels: u16,
    /// The main buffer already holds the (single) main input: no mixing needed.
    pub inplace: bool,
    /// Contributions to the main input (processor) or to the external output (audio output).
    pub main_mixes: Span,
    /// Auxiliary inputs (`plan.aux_ins`).
    pub aux_in: Span,
    /// Auxiliary outputs (`plan.aux_outs`).
    pub aux_out: Span,
    /// Event input buffer (merged from `ev_mixes`).
    pub ev_in: Option<u32>,
    pub ev_mixes: Span,
    /// Event output buffer (only when some node consumes this node's events).
    pub ev_out: Option<u32>,
    /// Delay lines fed by this step's outputs (`plan.pushes`).
    pub pushes: Span,
    /// Dependent steps (`plan.succs`).
    pub succs: Span,
    /// Number of distinct predecessor steps.
    pub indegree: u32,
    pub sanitize: bool,
}

/// One summed contribution.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Mix {
    pub src: MixSrc,
    pub gain: f32,
    pub map: ResolvedMap,
    /// History line of the source bus, if this plan has one (cross-fades read old taps there).
    pub line: Option<u32>,
}

impl Mix {
    /// Delay of the route in frames (0 = read the source buffer directly).
    pub fn delay(&self) -> u32 {
        match self.src {
            MixSrc::Buffer(_) => 0,
            MixSrc::Delay { frames, .. } => frames,
        }
    }
}

/// Identity of a route across plans: source bus, destination bus and the ordinal among
/// identical routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct MixKey {
    pub from: NodeId,
    pub from_bus: u16,
    pub to: NodeId,
    pub to_bus: u16,
    pub ord: u32,
}

/// Length of a route cross-fade when a plan swap changes the route's delay.
pub(crate) const FADE_FRAMES: u32 = 256;

/// Most source taps a cross-fade blends (a fade interrupted by another plan swap starts from
/// its current mix of taps).
pub(crate) const FADE_TAPS: usize = 3;

/// Cross-fade state of one route: the old output as weighted taps (`taps[..len]`, weights sum
/// to 1) fading into the route's current delay over [`FADE_FRAMES`]. Inactive when `len == 0`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Fade {
    pub taps: [(u32, f32); FADE_TAPS],
    pub len: u8,
    /// Frames of the fade already played.
    pub pos: u32,
}

impl Fade {
    pub fn active(&self) -> bool {
        self.len > 0
    }

    pub fn taps(&self) -> &[(u32, f32)] {
        &self.taps[..usize::from(self.len)]
    }

    /// Weight of the new delay after `frames` frames of the fade.
    pub fn progress(pos: u32) -> f32 {
        pos.min(FADE_FRAMES) as f32 / FADE_FRAMES as f32
    }
}

/// Route delays of a compiled plan: which source buses had delayed routes and how long.
/// Pass it to [`compile_after`](crate::compile_after) for the next plan of the same graph so
/// that plan keeps those histories and can cross-fade routes whose delay changes (even to 0).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RouteHistory {
    pub(crate) lines: Vec<(LineKey, u32)>,
}

impl RouteHistory {
    /// No previous plan.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of source buses with delayed routes.
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// `true` if no route was delayed.
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum MixSrc {
    /// Read the source value's buffer directly.
    Buffer(BufRef),
    /// Read a tap of a delay line.
    Delay { line: u32, frames: u32 },
}

/// An auxiliary input: its buffer and contributions.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AuxIn {
    pub buf: BufRef,
    pub mixes: Span,
}

/// After a step, record one of its output buses into a delay line.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Push {
    pub line: u32,
    pub src: BufRef,
}

/// One event contribution.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EvMix {
    pub src: u32,
    pub delay: Option<(u32, u32)>,
}

/// Identity of a delay line across plans: the source bus it records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct LineKey {
    pub node: NodeId,
    pub bus: u16,
}

/// Identity of an event delay across plans.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct EvLineKey {
    pub from: NodeId,
    pub to: NodeId,
}

/// Latency of one node after compensation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeLatency {
    /// Node.
    pub id: NodeId,
    /// Accumulated latency of the signal arriving at the node's inputs (after alignment).
    pub input: u32,
    /// Accumulated latency at the node's outputs (`input + own latency`).
    pub output: u32,
}

/// Plugin-delay-compensation result of a compile.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LatencyReport {
    /// Total graph latency: the (aligned) latency at the graph outputs, in frames. The engine
    /// reports this to the device / shifts the transport by it.
    pub total: u32,
    /// `true` if some delay was truncated by the per-route or total budget (alignment is then
    /// not exact on those routes).
    pub limited: bool,
    /// Per-node latencies, in slot order.
    pub nodes: Vec<NodeLatency>,
}

impl LatencyReport {
    /// Latency of node `id`.
    pub fn node(&self, id: NodeId) -> Option<NodeLatency> {
        self.nodes.iter().copied().find(|n| n.id == id)
    }
}

/// Size figures of a compiled plan (diagnostics and tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PlanStats {
    /// Steps (nodes).
    pub steps: usize,
    /// Scratch audio buffers after lifetime-based reuse.
    pub buffers: usize,
    /// PDC delay lines.
    pub delay_lines: usize,
    /// Samples held by all delay lines (frames × channels).
    pub delay_samples: usize,
    /// Event delay queues.
    pub event_delays: usize,
    /// Steps without predecessors.
    pub roots: usize,
    /// Largest number of processor steps on one dependency level (how many threads can help
    /// at most).
    pub width: usize,
    /// Average parallelism: processor steps divided by the processor steps on the critical
    /// path, rounded up. The automatic helper limit keeps participants at or below it.
    pub parallelism: usize,
    /// Estimated cost of the critical path in nanoseconds: the costliest chain of processor
    /// steps by their cost hints ([`GraphModel::set_cost`](crate::GraphModel::set_cost), else
    /// [`DEFAULT_COST_NS`](crate::DEFAULT_COST_NS) each). No parallel schedule finishes a
    /// block faster than this.
    pub critical_path_ns: u64,
}

/// A compiled graph: schedule plus its runtime resources.
///
/// Built off the audio thread; executed by one [`Executor`](crate::Executor) at a time. All
/// runtime state is reached through `&self` with the schedule guaranteeing exclusive access.
pub struct GraphPlan {
    pub(crate) steps: Box<[Step]>,
    pub(crate) mixes: Box<[Mix]>,
    pub(crate) aux_ins: Box<[AuxIn]>,
    pub(crate) aux_outs: Box<[BufRef]>,
    pub(crate) pushes: Box<[Push]>,
    pub(crate) ev_mixes: Box<[EvMix]>,
    pub(crate) succs: Box<[u32]>,
    pub(crate) roots: Box<[u32]>,
    pub(crate) buffers: BufferPool,
    pub(crate) lines: Box<[UnsafeCell<AudioDelay>]>,
    pub(crate) line_keys: Box<[LineKey]>,
    /// Longest route delay read from each line in this plan (0: kept only for cross-fades or
    /// uncompensated routes).
    pub(crate) line_delays: Box<[u32]>,
    /// Cross-fade state per entry of `mixes`.
    pub(crate) fades: Box<[UnsafeCell<Fade>]>,
    /// Route identities sorted by key, with their index into `mixes`.
    pub(crate) mix_keys: Box<[(MixKey, u32)]>,
    pub(crate) ev_bufs: Box<[UnsafeCell<EventBuffer>]>,
    pub(crate) ev_lines: Box<[UnsafeCell<EventDelay>]>,
    pub(crate) ev_line_keys: Box<[EvLineKey]>,
    /// Dependency counters and ready queue of the parallel scheduler.
    pub(crate) sched: Sched,
    /// Largest number of processor steps on one dependency level (parallelism estimate).
    pub(crate) width: u32,
    /// Average parallelism (processor steps / critical-path processor steps, rounded up).
    pub(crate) parallelism: u32,
    /// Estimated critical-path cost in nanoseconds (bottom level of the first root).
    pub(crate) critical_ns: u64,
    pub(crate) max_block: u32,
    pub(crate) report: LatencyReport,
    /// Per-step timing slots (written only while profiling is on).
    pub(crate) timing: crate::profile::NodeTimings,
}

// SAFETY: the plan owns all memory it points to. `UnsafeCell` contents (delay lines, event buffers)
// are only accessed by the step that the compile-time schedule assigns them to, and steps that
// may run concurrently never share one; ordering between dependent steps is established by the
// executor (program order serially, acquire/release dependency counters in parallel, and the
// contract of `WorkerPool` that no participant is left when a block ends).
unsafe impl Sync for GraphPlan {}
// SAFETY: all fields are owned data; moving the plan between threads moves ownership.
unsafe impl Send for GraphPlan {}

impl GraphPlan {
    /// Largest block (frames) this plan can process.
    pub fn max_block(&self) -> u32 {
        self.max_block
    }

    /// Latency compensation result.
    pub fn latency(&self) -> &LatencyReport {
        &self.report
    }

    /// Total graph latency in frames.
    pub fn total_latency(&self) -> u32 {
        self.report.total
    }

    /// Size figures.
    pub fn stats(&self) -> PlanStats {
        PlanStats {
            steps: self.steps.len(),
            buffers: self.buffers.len(),
            delay_lines: self.lines.len(),
            delay_samples: self
                .lines
                .iter()
                .map(|l| {
                    // SAFETY: `&self` here is off the audio thread or between blocks; reading
                    // the immutable shape fields does not race with the schedule.
                    let l = unsafe { &*l.get() };
                    l.capacity() * l.channels()
                })
                .sum(),
            event_delays: self.ev_lines.len(),
            roots: self.roots.len(),
            width: self.width as usize,
            parallelism: self.parallelism as usize,
            critical_path_ns: self.critical_ns,
        }
    }

    /// Node ids in execution (topological) order.
    pub fn order(&self) -> impl ExactSizeIterator<Item = NodeId> + '_ {
        self.steps.iter().map(|s| s.node)
    }

    /// Takes over the delay-line history and pending delayed events of `old` for every source bus
    /// (and event connection) present in both plans; lines only in `old` keep their state, lines
    /// only in `self` are untouched. Use it to hand history to a plan that another executor will
    /// run ([`Executor::swap_plan`](crate::Executor::swap_plan) does this itself). Pending event
    /// positions are frames of the clock of the executor that ran `old`: if the new executor's
    /// clock differs, use [`Executor::adopt_history`](crate::Executor::adopt_history), which
    /// rebases them. Real-time safe (swaps, or a copy bounded by the line capacity when a line
    /// changed shape); neither plan may be executing.
    pub fn adopt_history(&mut self, old: &mut GraphPlan) {
        crate::exec::carry_state(self, old);
    }

    /// Route delays of this plan, for [`compile_after`](crate::compile_after).
    pub fn route_history(&self) -> RouteHistory {
        RouteHistory {
            lines: self
                .line_keys
                .iter()
                .zip(self.line_delays.iter())
                .filter(|(_, d)| **d > 0)
                .map(|(k, d)| (*k, *d))
                .collect(),
        }
    }

    /// Flushes every delay line to silence and drops pending delayed events and route
    /// cross-fades, for example on a transport locate, so compensated paths do not replay audio
    /// from the old position. Real-time safe: no allocation; zeroes lines that hold sound (at
    /// most [`PlanStats::delay_samples`] samples). The plan must not be executing.
    pub fn reset_delays(&mut self) {
        for line in &mut self.lines {
            line.get_mut().clear();
        }
        for fade in &mut self.fades {
            *fade.get_mut() = Fade::default();
        }
        for line in &mut self.ev_lines {
            line.get_mut().clear();
        }
    }

    /// Shared handle to this plan's per-node timing slots (filled while the executor profiles,
    /// see [`Executor::set_profiling`](crate::Executor::set_profiling)).
    pub fn timings(&self) -> crate::profile::NodeTimings {
        self.timing.clone()
    }

    /// Ids of the processor nodes this plan calls.
    pub fn processor_nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.steps
            .iter()
            .filter(|s| s.kind == StepKind::Processor)
            .map(|s| s.node)
    }
}

impl fmt::Debug for GraphPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GraphPlan")
            .field("stats", &self.stats())
            .field("total_latency", &self.report.total)
            .finish()
    }
}
