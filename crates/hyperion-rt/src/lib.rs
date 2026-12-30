//! Real-time infrastructure. Everything here is usable from audio threads unless a
//! function says otherwise; constructors that allocate are documented as such.
//!
//! * [`clock`] — monotonic host clock in nanoseconds shared by audio and MIDI backends
//!   (QPC on Windows, `mach_absolute_time` on macOS, `CLOCK_MONOTONIC` on Linux) and host time ↔
//!   sample conversion.
//! * [`spsc`] — bounded wait-free single-producer/single-consumer queue (commands, MIDI,
//!   telemetry).
//! * [`triple`] — triple buffer for latest-value state (meters, playhead, analyzer frames).
//! * [`atomic`] — [`AtomicF32`] / [`AtomicF64`].
//! * [`collector`] — deferred deallocation: the audio thread drops, a non-RT thread frees.
//! * [`no_alloc`] — RT scope marking, the allocation-checking global allocator and blocking-call
//!   counting ([`no_alloc::note_blocking_call`], [`no_alloc::CheckedMutex`]).
//! * [`denormal`] — FTZ/DAZ scope guard for x86-64 and AArch64.
//! * [`thread`] — RT promotion (MMCSS "Pro Audio" on Windows; macOS and Linux as [`sched_plan`] decides), RT
//!   spawning.
//! * [`sched_plan`] — platform-neutral promotion decisions for macOS/Linux (time-constraint
//!   values, `SCHED_FIFO` → rtkit → nice ladder), unit tested on every host.
//! * [`pool`] — [`RtWorkerPool`]: promoted helper threads with bounded
//!   spin-then-park for the parallel graph scheduler.
//! * [`wait`] — address-based wait/wake (`WaitOnAddress` / futex / ulock).
//! * [`log`] — RT log ring: fixed-size records from RT threads, formatted off-thread.
//! * [`prefault`] — touch buffers and stack in `prepare` so RT code takes no page faults.
//! * [`load`] — CPU load of a periodic callback (busy time / block time) for telemetry.
//! * [`task`] — not real-time: [`TaskManager`](task::TaskManager), the general background task
//!   pool (`clamp(cores − 1, 1, 12)` workers, progress, cancellation).
//! * [`disposal`] — not real-time: [`DisposalQueue`](disposal::DisposalQueue), destruction
//!   deferred to the control thread.
//!
//! Every RT path follows the real-time rules: no allocation, lock or blocking call.

pub mod atomic;
pub mod clock;
pub mod collector;
pub mod cpu;
pub mod denormal;
pub mod disposal;
pub mod load;
pub mod log;
pub mod no_alloc;
pub mod pool;
pub mod prefault;
pub mod profiler;
pub mod sched_plan;
pub mod spsc;
mod sync;
pub mod task;
pub mod thread;
pub mod triple;
pub mod wait;

pub use atomic::{AtomicF32, AtomicF64};
pub use clock::{Clock, ClockAnchor, HostTime, SystemClock};
pub use collector::{Collector, Owned, Shared};
pub use denormal::DenormalGuard;
pub use load::{LoadMeter, LoadMonitor};
pub use no_alloc::RtScope;
pub use pool::{PoolTelemetry, RtJob, RtJobCtx, RtWorkerPool, RtWorkerPoolConfig};
