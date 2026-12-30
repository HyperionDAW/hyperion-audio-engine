//! Real-time processing graph.
//!
//! * [`GraphModel`] — editable description on the control thread: processor nodes
//!   ([`hyperion_core::Processor`]), graph I/O ports, audio connections (any bus to any bus:
//!   main, sidechain, aux/send, with gain and channel map) and event connections.
//! * [`compile`] — turns a model into an immutable [`GraphPlan`]: Kahn order, cycle rejection,
//!   lifetime-based buffer reuse (main bus in place), plugin delay compensation with delay lines
//!   only at merge points, a total-latency report, fixed consumer-side summing order.
//! * [`Executor`] — runs a plan on the audio thread against a [`NodeStore`] (the node arena:
//!   processors keep their state across plan swaps). No allocation, locks or blocking.
//! * [`graph`] — the live pair: [`GraphController`] edits and compiles on a control thread,
//!   [`GraphRuntime`] swaps plans at block starts on the audio thread (SPSC hand-off, garbage
//!   back to the controller and the `hyperion_rt` collector, delay history carried).
//! * [`WorkerPool`] / [`Executor::set_pool`] — the same plan runs on several threads:
//!   dependency counters, a lock-free ready queue, the audio callback works too, helpers spin
//!   briefly then park, deadline cut-over to inline. Output is bit-identical to serial execution
//!   for any thread count.
//! * [`NodeTimings`] / [`Executor::set_profiling`] — optional per-node timing (atomic slots per
//!   step, readable from any thread; one branch per step when off).
//!
//! Silence is tracked per buffer: a node that returned
//! [`ProcessStatus::Sleep`](hyperion_core::ProcessStatus::Sleep) is skipped while its inputs are
//! silent and no events arrive, and silent sources cost nothing downstream.

mod buffers;
mod compile;
mod delay;
mod exec;
mod live;
mod model;
mod node;
mod parallel;
mod plan;
mod profile;

pub use compile::{CompileError, CompileOptions, DEFAULT_COST_NS, compile, compile_after};
pub use exec::{ExecCounters, Executor, GraphIo};
pub use live::{
    CommitError, GraphConfig, GraphController, GraphError, GraphRuntime, LatencyCell, RemovedNode,
    graph,
};
pub use model::{
    AudioConnection, ChannelMap, Connection, EdgeId, EventConnection, GraphModel, MAX_AUX_BUSES,
    ModelError, NodeId, NodeInfo, NodeKind, NodeSpec,
};
pub use node::NodeStore;
pub use parallel::{
    AUTO_MAX_HELPERS, BlockTelemetry, ParallelConfig, PoolCtx, PoolJob, PoolRun, WorkerPool,
};
pub use plan::{GraphPlan, LatencyReport, NodeLatency, PlanStats, RouteHistory};
pub use profile::{NodeTiming, NodeTimings};
