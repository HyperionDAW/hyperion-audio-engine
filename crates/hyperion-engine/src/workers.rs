//! The engine's shared worker threads: one pool for the live engine and one for offline
//! renders (export, freeze, bounce), created on first use and kept for the life of the process.
//!
//! A [`SessionCompiler`](crate::SessionCompiler) that was not given a pool with
//! [`set_worker_pool`](crate::SessionCompiler::set_worker_pool) attaches one of these by the
//! plan's [`ProcessMode`]: [`live_pool`] for [`ProcessMode::Realtime`], [`offline_pool`] for
//! [`ProcessMode::Offline`]. So every engine start and every export runs independent tracks on
//! several threads without the caller doing anything; the output does not depend on the thread
//! count.
//!
//! # Worker count
//! [`default_workers`]: one fewer than the physical cores ([`hyperion_rt::cpu::physical_cores`]:
//! the real core count from the OS, the performance cores on Apple silicon; logical processors
//! / 2 only when the OS does not say), at most [`MAX_DEFAULT_WORKERS`]. The environment variable
//! `HYPERION_AUDIO_WORKERS` overrides it (`0` turns the pools off: every plan runs on the calling
//! thread, as before). Read once, at the first plan.
//!
//! # Threads
//! The live workers are promoted like the audio callback (MMCSS "Pro Audio" / time constraint /
//! `SCHED_FIFO`, FTZ/DAZ) and spin briefly before they park, so a block wakes them in a few
//! microseconds. The offline workers run in the lower "Audio" class so a long export does not
//! compete with a playing engine. Creating a pool allocates and spawns threads; that happens on
//! the control thread, inside the first compile. Running a block on a pool does not allocate or
//! lock (`hyperion_rt::pool::RtWorkerPool::run`).

use std::sync::{Arc, OnceLock};

use hyperion_core::ProcessMode;
use hyperion_rt::pool::{RtWorkerPool, RtWorkerPoolConfig};
use hyperion_rt::thread::{MmcssPriority, MmcssTask, PromoteOptions};

use crate::plan::WorkerPool;

/// Most workers [`default_workers`] picks: beyond about 7 helpers the block time of a session
/// stops falling (`hyperion_graph::AUTO_MAX_HELPERS`, measured on an 8-core machine).
pub const MAX_DEFAULT_WORKERS: usize = 8;

/// Environment variable that sets the worker count of both pools (`0` = no pool).
pub const WORKERS_ENV: &str = "HYPERION_AUDIO_WORKERS";

/// The physical core count to plan with: the OS answer `physical` when it has one (at least 1),
/// else `logical / 2` (two logical processors per core), at least 1.
#[must_use]
pub fn cores_or_fallback(physical: Option<usize>, logical: usize) -> usize {
    physical.filter(|&n| n > 0).unwrap_or(logical / 2).max(1)
}

/// The default worker count for a machine with `cores` physical cores: `cores - 1` (the audio
/// thread takes the last core), between 0 and [`MAX_DEFAULT_WORKERS`]. A machine with two or
/// more cores gets at least one worker; a single core gets none (the pools stay off).
#[must_use]
pub fn default_workers_for(cores: usize) -> usize {
    cores.saturating_sub(1).min(MAX_DEFAULT_WORKERS)
}

/// The worker count from its inputs: `env` (the `HYPERION_AUDIO_WORKERS` value) when it holds a
/// number, capped at [`hyperion_rt::pool::MAX_WORKERS`]; else [`default_workers_for`] the
/// [`cores_or_fallback`] of `physical` and `logical`.
#[must_use]
pub fn workers_from(env: Option<&str>, physical: Option<usize>, logical: usize) -> usize {
    if let Some(n) = env.and_then(|v| v.trim().parse::<usize>().ok()) {
        return n.min(hyperion_rt::pool::MAX_WORKERS);
    }
    default_workers_for(cores_or_fallback(physical, logical))
}

/// The worker count of the shared pools on this machine: [`workers_from`] the environment, the
/// OS core count and the logical processor count. Control thread (asks the OS).
#[must_use]
pub fn default_workers() -> usize {
    let env = std::env::var(WORKERS_ENV).ok();
    let logical = std::thread::available_parallelism().map_or(1, usize::from);
    workers_from(env.as_deref(), hyperion_rt::cpu::physical_cores(), logical)
}

#[expect(
    clippy::print_stderr,
    reason = "once per process, no logger in the engine"
)]
fn make_pool(name: &str, promote: PromoteOptions) -> Option<Arc<dyn WorkerPool>> {
    let workers = default_workers();
    if workers == 0 {
        return None;
    }
    let config = RtWorkerPoolConfig {
        workers,
        name: name.to_owned(),
        promote,
        ..RtWorkerPoolConfig::default()
    };
    match RtWorkerPool::new(config) {
        Ok(pool) => Some(Arc::new(pool)),
        Err(e) => {
            // Control thread, once per process: the plans run on one thread as before.
            eprintln!("{name}: worker pool not started ({e}); processing on one thread");
            None
        }
    }
}

/// The live engine's pool (`None` when the worker count is 0 or the threads could not start).
/// Created on the first call; control thread only (the first call spawns threads).
pub fn live_pool() -> Option<Arc<dyn WorkerPool>> {
    static POOL: OnceLock<Option<Arc<dyn WorkerPool>>> = OnceLock::new();
    POOL.get_or_init(|| make_pool("hyperion-audio-worker", PromoteOptions::default()))
        .clone()
}

/// The offline renders' pool, separate from [`live_pool`] so an export never takes the live
/// engine's threads (two runs on one pool would leave the second on one thread). Created on
/// the first call.
pub fn offline_pool() -> Option<Arc<dyn WorkerPool>> {
    static POOL: OnceLock<Option<Arc<dyn WorkerPool>>> = OnceLock::new();
    POOL.get_or_init(|| {
        make_pool(
            "hyperion-render-worker",
            PromoteOptions {
                mmcss_task: MmcssTask::Audio,
                mmcss_priority: MmcssPriority::Normal,
                fifo_priority: 10,
                ..PromoteOptions::default()
            },
        )
    })
    .clone()
}

/// The shared pool for plans of `mode`: the live pool for [`ProcessMode::Realtime`], the
/// offline pool otherwise (a prefetch runs beside the live engine, so it must not take the live
/// threads either).
pub fn pool_for(mode: ProcessMode) -> Option<Arc<dyn WorkerPool>> {
    match mode {
        ProcessMode::Realtime => live_pool(),
        ProcessMode::Prefetch | ProcessMode::Offline => offline_pool(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_physical_cores_minus_one_capped() {
        assert_eq!(default_workers_for(1), 0);
        assert_eq!(default_workers_for(2), 1);
        assert_eq!(default_workers_for(4), 3);
        assert_eq!(default_workers_for(8), 7);
        assert_eq!(default_workers_for(9), MAX_DEFAULT_WORKERS);
        assert_eq!(default_workers_for(64), MAX_DEFAULT_WORKERS);
    }

    #[test]
    fn the_os_core_count_wins_over_half_the_logical_processors() {
        // 8 cores without SMT: 8 logical, OS says 8 -> 7 workers (logical / 2 gave 3).
        assert_eq!(workers_from(None, Some(8), 8), 7);
        // 8 cores with SMT: 16 logical, OS says 8 -> 7.
        assert_eq!(workers_from(None, Some(8), 16), 7);
        // Apple M2 Pro: 8 P cores of 12 -> 7.
        assert_eq!(workers_from(None, Some(8), 12), 7);
        // Two 16-core sockets: capped at 8.
        assert_eq!(workers_from(None, Some(32), 64), MAX_DEFAULT_WORKERS);
        // No OS answer (or 0): logical / 2, at least one core.
        assert_eq!(cores_or_fallback(None, 16), 8);
        assert_eq!(cores_or_fallback(Some(0), 16), 8);
        assert_eq!(cores_or_fallback(None, 1), 1);
        assert_eq!(workers_from(None, None, 16), 7);
        assert_eq!(workers_from(None, None, 1), 0);
        // Two cores: at least one worker.
        assert_eq!(workers_from(None, Some(2), 2), 1);
    }

    #[test]
    fn the_environment_overrides_the_core_count() {
        assert_eq!(workers_from(Some("3"), Some(8), 16), 3);
        assert_eq!(workers_from(Some(" 0 "), Some(8), 16), 0);
        assert_eq!(
            workers_from(Some("100000"), Some(8), 16),
            hyperion_rt::pool::MAX_WORKERS
        );
        // Not a number: the core count decides.
        assert_eq!(workers_from(Some("many"), Some(8), 16), 7);
        assert_eq!(workers_from(Some(""), Some(4), 8), 3);
    }

    #[test]
    fn this_machine_gets_physical_cores_minus_one() {
        let physical = hyperion_rt::cpu::physical_cores();
        let logical = std::thread::available_parallelism().map_or(1, usize::from);
        let workers = workers_from(None, physical, logical);
        println!("physical_cores = {physical:?}, logical = {logical}, default workers = {workers}");
        assert!(workers <= MAX_DEFAULT_WORKERS);
    }
}
