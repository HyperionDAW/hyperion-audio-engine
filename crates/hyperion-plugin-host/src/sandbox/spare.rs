//! Spare workers: sandbox processes started ahead of time.
//!
//! Starting a process is most of what a sandboxed instantiate costs, so a few processes are
//! launched on helper threads and wait, idle, on their control pipes. An instantiate with the
//! same worker and environment takes one, only pays for opening the plugin, and a replacement is
//! started at once. One spare is kept by default ([`set_spare_workers`]); a project about to
//! open several plug-ins asks for more for as long as it loads ([`reserve_spare_workers`]).
//!
//! The pool is process-wide (the application makes a new [`super::SandboxedFormat`] per
//! instance) and holds spares for one worker and environment at a time. Spares belong to the
//! kill-on-exit job like every sandbox process and also end by themselves when the application's
//! end of their pipe closes.

use std::ffi::OsString;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;

use super::host::{NO_JOB_ENV, PARENT_ENV, SANDBOX_FLAG};
use super::proxy::{SandboxConfig, job};

/// What makes two worker processes interchangeable before a plugin is opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Key {
    worker: PathBuf,
    env: Vec<(OsString, OsString)>,
}

impl Key {
    /// The worker and the extra environment `config` starts it with.
    pub(super) fn of(config: &SandboxConfig) -> Self {
        // The sandbox remembers CLAP preset lists in the application's folder.
        let mut env: Vec<(OsString, OsString)> = crate::clap::preset_cache_folder()
            .map(|folder| (crate::clap::PRESET_CACHE_ENV.into(), folder.into()))
            .into_iter()
            .collect();
        env.extend(config.env.iter().cloned());
        Self {
            worker: config.worker.clone(),
            env,
        }
    }
}

/// Most spares kept at any time, whatever is asked for.
pub const MAX_SPARE_WORKERS: usize = 4;

struct Pool {
    /// What the spares were started for.
    key: Option<Key>,
    ready: Vec<Child>,
    /// Helper threads still starting a process for `key`.
    starting: usize,
    /// Bumped whenever the spares on their way are no longer wanted.
    generation: u64,
    /// Spares kept all the time.
    standing: usize,
    /// Spares asked for by live [`SpareReservation`]s, and how many of those there are.
    reserved: usize,
    reservations: usize,
    /// The helper threads; finished ones are joined at the next top-up and by
    /// [`set_spare_workers`] with 0.
    helpers: Vec<JoinHandle<()>>,
    /// Set by [`shut_down`]: no spare is kept or started any more, whatever is asked.
    closed: bool,
}

impl Pool {
    fn target(&self) -> usize {
        if self.closed {
            return 0;
        }
        self.standing.max(self.reserved).min(MAX_SPARE_WORKERS)
    }

    /// Takes out what the pool no longer wants: every spare when the target is 0 (those on
    /// their way are disowned too), else the ready ones beyond the target.
    fn trim(&mut self) -> Vec<Child> {
        let target = self.target();
        if target == 0 {
            return self.clear();
        }
        let keep = target.min(self.ready.len());
        self.ready.drain(keep..).collect()
    }

    /// Forgets every spare, ready or on its way; returns the ready ones.
    fn clear(&mut self) -> Vec<Child> {
        self.generation += 1;
        self.starting = 0;
        std::mem::take(&mut self.ready)
    }
}

static POOL: Mutex<Pool> = Mutex::new(Pool {
    key: None,
    ready: Vec::new(),
    starting: 0,
    generation: 0,
    standing: 1,
    reserved: 0,
    reservations: 0,
    helpers: Vec::new(),
    closed: false,
});
static CHANGED: Condvar = Condvar::new();

/// How long an instantiate waits for a spare that is still starting before it starts its own.
const STARTING_WAIT: Duration = Duration::from_secs(2);

fn pool() -> MutexGuard<'static, Pool> {
    POOL.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn discard(children: Vec<Child>) {
    for mut child in children {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// How many spare workers are kept all the time, for the whole process: 1 by default, at most
/// [`MAX_SPARE_WORKERS`]. With 0 every sandboxed instantiate starts its own process (unless a
/// [`SpareReservation`] is alive). Spares beyond the new count are ended. With 0 the helper
/// threads are also waited for: call it so when the application exits.
pub fn set_spare_workers(count: usize) {
    let mut pool = pool();
    pool.standing = count.min(MAX_SPARE_WORKERS);
    let gone = pool.trim();
    let helpers = if count == 0 {
        std::mem::take(&mut pool.helpers)
    } else {
        Vec::new()
    };
    drop(pool);
    CHANGED.notify_all();
    discard(gone);
    // Each helper starts one process and returns.
    for helper in helpers {
        let _ = helper.join();
    }
}

/// Closes the pool for good when the application exits: every spare ends, ready or on its way,
/// even while a [`SpareReservation`] is still alive (a project still loading when the window
/// closed), and none is started afterwards. Waits for the helper threads.
pub(super) fn shut_down() {
    let mut pool = pool();
    pool.closed = true;
    let gone = pool.clear();
    let helpers = std::mem::take(&mut pool.helpers);
    drop(pool);
    CHANGED.notify_all();
    discard(gone);
    // Each helper starts one process and returns; the pool disowned it, so the helper ends it.
    for helper in helpers {
        let _ = helper.join();
    }
}

/// [`set_spare_workers`] with 1 (on) or 0 (off).
pub fn set_spare_worker(enabled: bool) {
    set_spare_workers(usize::from(enabled));
}

/// Process ids of the spare workers that are ready to be taken; the last one is taken first.
#[must_use]
pub fn spare_worker_ids() -> Vec<u32> {
    pool().ready.iter().map(Child::id).collect()
}

/// Keeps up to `count` spares (at most [`MAX_SPARE_WORKERS`]) for the worker of `config` while
/// the returned value lives, and starts them now. For a load that opens several sandboxed
/// plug-ins in a row: reserve first, instantiate, then drop the reservation; the pool goes back
/// to its standing count and ends the spares it no longer wants.
#[must_use = "the spares are only kept while the reservation lives"]
pub fn reserve_spare_workers(config: &SandboxConfig, count: usize) -> SpareReservation {
    let mut pool = pool();
    pool.reservations += 1;
    pool.reserved = pool.reserved.max(count.min(MAX_SPARE_WORKERS));
    drop(pool);
    top_up(&Key::of(config));
    SpareReservation(())
}

/// See [`reserve_spare_workers`].
#[derive(Debug)]
pub struct SpareReservation(());

impl Drop for SpareReservation {
    fn drop(&mut self) {
        let mut pool = pool();
        pool.reservations = pool.reservations.saturating_sub(1);
        if pool.reservations == 0 {
            pool.reserved = 0;
        }
        let gone = pool.trim();
        drop(pool);
        CHANGED.notify_all();
        discard(gone);
    }
}

/// Starts a worker process for `key` with piped control channels, inside the kill-on-exit job
/// when it can join it, and told the application's process id either way.
pub(super) fn spawn(key: &Key) -> std::io::Result<Child> {
    let mut command = Command::new(&key.worker);
    command
        .arg(SANDBOX_FLAG)
        .envs(key.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .env(PARENT_ENV, std::process::id().to_string());
    // The worker may be a console program: without CREATE_NO_WINDOW it opens a console
    // window of its own when the application has none. Pipes and the job are unaffected.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let child = command.spawn()?;
    // The job is the first line; a worker outside it (the job could not be made or joined,
    // e.g. an application started inside a restrictive job) still serves and ends itself when
    // the application ends ([`PARENT_ENV`]).
    let disabled = std::env::var_os(NO_JOB_ENV).is_some_and(|v| !v.is_empty());
    let joined = !disabled
        && job().is_some_and(|job| {
            // SAFETY: valid job and process handles.
            unsafe { AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) != 0 }
        });
    if !joined {
        let error = std::io::Error::last_os_error();
        static TOLD: AtomicBool = AtomicBool::new(false);
        if !TOLD.swap(true, Ordering::Relaxed) {
            let why = if disabled {
                format!("{NO_JOB_ENV} is set")
            } else {
                error.to_string()
            };
            #[allow(
                clippy::print_stderr,
                reason = "one line per run on the application's error output; the crate has no log facade"
            )]
            {
                eprintln!(
                    "sandbox: processes run outside the kill-on-exit job ({why}); each ends when \
                     the application does"
                );
            }
        }
    }
    Ok(child)
}

/// A live spare for `key`, if the pool has one. A spare still starting is waited for: that is
/// never slower than starting another process.
pub(super) fn take(key: &Key) -> Option<Child> {
    let deadline = Instant::now() + STARTING_WAIT;
    let mut pool = pool();
    loop {
        if pool.key.as_ref() != Some(key) {
            return None;
        }
        if let Some(mut child) = pool.ready.pop() {
            if matches!(child.try_wait(), Ok(None)) {
                return Some(child);
            }
            // It died while waiting.
            drop(pool);
            discard(vec![child]);
            pool = self::pool();
            continue;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if pool.starting == 0 || left.is_zero() {
            return None;
        }
        pool = CHANGED
            .wait_timeout(pool, left)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
    }
}

/// Starts as many spares for `key` as the pool is short of, each on its own helper thread.
/// Spares for another worker or environment are ended first.
pub(super) fn top_up(key: &Key) {
    let mut pool = pool();
    let target = pool.target();
    if target == 0 {
        return;
    }
    let stale = if pool.key.as_ref() == Some(key) {
        Vec::new()
    } else {
        pool.key = Some(key.clone());
        pool.clear()
    };
    let short = target.saturating_sub(pool.ready.len() + pool.starting);
    pool.starting += short;
    let generation = pool.generation;
    let (finished, running): (Vec<_>, Vec<_>) = std::mem::take(&mut pool.helpers)
        .into_iter()
        .partition(JoinHandle::is_finished);
    pool.helpers = running;
    drop(pool);
    CHANGED.notify_all();
    discard(stale);
    for helper in finished {
        let _ = helper.join();
    }
    for _ in 0..short {
        let wanted = key.clone();
        let started = std::thread::Builder::new()
            .name("hyperion sandbox spare".to_owned())
            .spawn(move || {
                let child = spawn(&wanted).ok();
                let mut pool = self::pool();
                let mut unwanted = Vec::new();
                if pool.generation == generation {
                    pool.starting = pool.starting.saturating_sub(1);
                    match child {
                        Some(child) if pool.ready.len() < pool.target() => pool.ready.push(child),
                        child => unwanted.extend(child),
                    }
                } else {
                    unwanted.extend(child);
                }
                drop(pool);
                CHANGED.notify_all();
                discard(unwanted);
            });
        let mut pool = self::pool();
        match started {
            Ok(helper) => pool.helpers.push(helper),
            Err(_) => {
                if pool.generation == generation {
                    pool.starting = pool.starting.saturating_sub(1);
                }
                drop(pool);
                CHANGED.notify_all();
            }
        }
    }
}
