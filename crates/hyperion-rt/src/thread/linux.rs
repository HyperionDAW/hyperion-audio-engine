//! Linux promotion: collect [`LinuxProbes`], build the
//! [`linux_plan`] ladder and try its steps in order until one succeeds.
//!
//! rtkit is asked only when the ladder cannot start with an adopted or self-set FIFO policy (or
//! that step fails): connecting to the system bus costs a socket, a thread and a few round trips.

mod rtkit;

use super::{AudioWorkgroup, PromoteError, PromoteOptions, Promotion, PromotionReport};
use crate::sched_plan::{LinuxProbes, LinuxStep, PromotionClass, linux_plan};
use core::marker::PhantomData;
use libc::c_int;
use rtkit::Rtkit;

/// What a promotion changed, undone on drop.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Restore {
    /// Policy and priority before a FIFO step.
    sched: Option<(c_int, c_int)>,
    /// Nice value before a nice step.
    nice: Option<c_int>,
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn os_error(call: &'static str) -> PromoteError {
    PromoteError::Os {
        call,
        code: errno(),
    }
}

/// Policy (without `SCHED_RESET_ON_FORK`) and priority of the calling thread.
fn current_sched() -> Option<(c_int, c_int)> {
    // SAFETY: pid 0 is the calling thread; no other preconditions.
    let policy = unsafe { libc::sched_getscheduler(0) };
    if policy < 0 {
        return None;
    }
    // SAFETY: an all-zero `sched_param` is valid (plain integers).
    let mut param: libc::sched_param = unsafe { core::mem::zeroed() };
    // SAFETY: pid 0 is the calling thread; `param` is a valid out pointer.
    if unsafe { libc::sched_getparam(0, &raw mut param) } != 0 {
        return None;
    }
    Some((policy & !libc::SCHED_RESET_ON_FORK, param.sched_priority))
}

fn set_sched(policy: c_int, priority: c_int) -> Result<(), PromoteError> {
    // SAFETY: as in `current_sched`.
    let mut param: libc::sched_param = unsafe { core::mem::zeroed() };
    param.sched_priority = priority;
    // SAFETY: pid 0 is the calling thread; `param` is a valid pointer.
    if unsafe { libc::sched_setscheduler(0, policy, &raw const param) } == 0 {
        Ok(())
    } else {
        Err(os_error("sched_setscheduler"))
    }
}

fn is_rt_policy(policy: c_int) -> bool {
    policy == libc::SCHED_FIFO || policy == libc::SCHED_RR
}

/// Soft limit read by `get`; `None` = `RLIM_INFINITY`, `Some(0)` when it cannot be read.
#[allow(clippy::useless_conversion)] // `rlim_t` is `u32` on some 32-bit targets
fn soft_limit(get: impl FnOnce(*mut libc::rlimit) -> c_int) -> Option<u64> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if get(&raw mut limit) != 0 {
        return Some(0);
    }
    (limit.rlim_cur != libc::RLIM_INFINITY).then(|| u64::from(limit.rlim_cur))
}

fn probes() -> LinuxProbes {
    let already_rt = current_sched()
        .filter(|&(policy, _)| is_rt_policy(policy))
        .and_then(|(_, priority)| u8::try_from(priority).ok());
    // SAFETY: no preconditions.
    let fifo_max = unsafe { libc::sched_get_priority_max(libc::SCHED_FIFO) };
    // SAFETY: valid resource constant and out pointer.
    let rlimit_rtprio = soft_limit(|l| unsafe { libc::getrlimit(libc::RLIMIT_RTPRIO, l) });
    // SAFETY: as above.
    let rlimit_nice = soft_limit(|l| unsafe { libc::getrlimit(libc::RLIMIT_NICE, l) });
    // Root only: probing CAP_SYS_NICE needs libcap. A capable non-root thread is still tried
    // with FIFO when its RLIMIT_RTPRIO allows it.
    // SAFETY: no preconditions.
    let privileged = unsafe { libc::geteuid() } == 0;
    LinuxProbes {
        already_rt,
        fifo_max,
        rlimit_rtprio,
        rlimit_nice,
        privileged,
        rtkit: None,
    }
}

fn gettid() -> libc::pid_t {
    // SAFETY: no preconditions.
    unsafe { libc::gettid() }
}

/// Clears `errno` so a `-1` from `getpriority` can be told from an error.
fn clear_errno() {
    // SAFETY: `__errno_location` returns the calling thread's errno slot.
    unsafe { *libc::__errno_location() = 0 };
}

/// Nice value of the calling thread.
fn current_nice() -> Result<c_int, PromoteError> {
    clear_errno();
    // SAFETY: on Linux `PRIO_PROCESS` with a thread id addresses that one thread.
    let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, gettid().cast_unsigned()) };
    if nice == -1 && errno() != 0 {
        Err(os_error("getpriority"))
    } else {
        Ok(nice)
    }
}

/// Lowers the calling thread's nice value to `nice` (never raises it). Returns the nice value
/// achieved and the value to restore.
fn apply_nice(nice: i8) -> Result<(i8, Option<c_int>), PromoteError> {
    let tid = gettid().cast_unsigned();
    let before = current_nice()?;
    if before <= c_int::from(nice) {
        return Ok((i8::try_from(before).unwrap_or(nice), None));
    }
    // SAFETY: as above.
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, tid, c_int::from(nice)) } == 0 {
        Ok((nice, Some(before)))
    } else {
        Err(os_error("setpriority"))
    }
}

/// Lowers the process's `RLIMIT_RTTIME` (soft and hard) to at most `usec`: rtkit refuses a
/// process whose hard limit is unlimited or above its `RTTimeUSecMax`. A FIFO thread that runs
/// that long without blocking gets `SIGXCPU`, then `SIGKILL`; audio threads block every period.
/// Lowering a hard limit cannot be undone without privileges, so it is never restored.
fn limit_rttime(usec: u64) -> Result<(), PromoteError> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: valid resource constant and out pointer.
    if unsafe { libc::getrlimit(libc::RLIMIT_RTTIME, &raw mut limit) } != 0 {
        return Err(os_error("getrlimit"));
    }
    let want = libc::rlim_t::try_from(usec).unwrap_or(libc::rlim_t::MAX);
    if limit.rlim_max != libc::RLIM_INFINITY && limit.rlim_max <= want {
        return Ok(());
    }
    let wanted = libc::rlimit {
        rlim_cur: if limit.rlim_cur == libc::RLIM_INFINITY {
            want
        } else {
            limit.rlim_cur.min(want)
        },
        rlim_max: want,
    };
    // SAFETY: valid resource constant and pointer.
    if unsafe { libc::setrlimit(libc::RLIMIT_RTTIME, &raw const wanted) } == 0 {
        Ok(())
    } else {
        Err(os_error("setrlimit"))
    }
}

fn rtkit_error(code: i32) -> PromoteError {
    PromoteError::Os {
        call: "rtkit",
        code,
    }
}

/// Runs one ladder step: the class achieved and what to undo. `rtkit` is `Some` whenever the
/// plan contains rtkit steps (they come from its limits).
fn apply(
    step: LinuxStep,
    before: Option<(c_int, c_int)>,
    rtkit: Option<&Rtkit>,
) -> Result<(PromotionClass, Restore), PromoteError> {
    let undo_sched = Restore {
        sched: Some(before.unwrap_or((libc::SCHED_OTHER, 0))),
        nice: None,
    };
    match step {
        LinuxStep::Adopt { .. } => Ok((step.class(), Restore::default())),
        LinuxStep::Fifo { priority } => {
            set_sched(
                libc::SCHED_FIFO | libc::SCHED_RESET_ON_FORK,
                c_int::from(priority),
            )?;
            Ok((step.class(), undo_sched))
        }
        LinuxStep::Rtkit {
            priority,
            rttime_usec,
        } => {
            let rtkit = rtkit.ok_or(rtkit_error(libc::ENOSYS))?;
            limit_rttime(rttime_usec)?;
            let tid = u64::from(gettid().cast_unsigned());
            rtkit
                .make_thread_realtime(tid, u32::from(priority))
                .map_err(rtkit_error)?;
            Ok((step.class(), undo_sched))
        }
        LinuxStep::RtkitNice { nice } => {
            let rtkit = rtkit.ok_or(rtkit_error(libc::ENOSYS))?;
            let before = current_nice()?;
            if before <= c_int::from(nice) {
                return Ok((
                    PromotionClass::Nice {
                        nice: i8::try_from(before).unwrap_or(nice),
                    },
                    Restore::default(),
                ));
            }
            let tid = u64::from(gettid().cast_unsigned());
            rtkit
                .make_thread_high_priority(tid, c_int::from(nice))
                .map_err(rtkit_error)?;
            Ok((
                step.class(),
                Restore {
                    sched: None,
                    nice: Some(before),
                },
            ))
        }
        LinuxStep::Nice { nice } => {
            let (achieved, restore) = apply_nice(nice)?;
            Ok((
                PromotionClass::Nice { nice: achieved },
                Restore {
                    sched: None,
                    nice: restore,
                },
            ))
        }
    }
}

/// `_workgroup` has no Linux counterpart (it cannot be created here).
pub(super) fn promote(
    options: &PromoteOptions,
    _workgroup: Option<&AudioWorkgroup>,
) -> Result<Promotion, PromoteError> {
    let before = current_sched();
    let mut probes = probes();
    let mut last = PromoteError::Os {
        call: "linux_plan",
        code: libc::EPERM,
    };
    // Without rtkit first: an adopted or self-set FIFO policy needs no system bus.
    let first = linux_plan(options.class(), options.fifo_priority, &probes)
        .steps()
        .next()
        .filter(|step| matches!(step, LinuxStep::Adopt { .. } | LinuxStep::Fifo { .. }));
    if let Some(step) = first {
        match apply(step, before, None) {
            Ok((class, restore)) => return Ok(promotion(step, class, restore)),
            Err(e) => last = e,
        }
    }
    let rtkit = Rtkit::connect();
    probes.rtkit = rtkit.as_ref().and_then(Rtkit::limits);
    let plan = linux_plan(options.class(), options.fifo_priority, &probes);
    for step in plan.steps().filter(|&step| Some(step) != first) {
        match apply(step, before, rtkit.as_ref()) {
            Ok((class, restore)) => return Ok(promotion(step, class, restore)),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn promotion(step: LinuxStep, class: PromotionClass, restore: Restore) -> Promotion {
    Promotion {
        report: PromotionReport {
            class,
            adopted: matches!(step, LinuxStep::Adopt { .. }),
            os_priority: current_priority(),
            ..PromotionReport::default()
        },
        restore,
        _not_send: PhantomData,
    }
}

pub(super) fn revert(restore: &mut Restore) {
    // Lowering priority back is always permitted; a failure leaves the thread promoted, which
    // is harmless at teardown.
    if let Some((policy, priority)) = restore.sched {
        let _ = set_sched(policy, priority);
    }
    if let Some(nice) = restore.nice {
        // SAFETY: as in `current_nice`.
        unsafe { libc::setpriority(libc::PRIO_PROCESS, gettid().cast_unsigned(), nice) };
    }
}

pub(super) fn configure_process() -> Result<(), PromoteError> {
    Ok(())
}

/// `SCHED_FIFO`/`SCHED_RR` priority of the calling thread; `None` under normal scheduling.
pub(super) fn current_priority() -> Option<i32> {
    current_sched()
        .filter(|&(policy, _)| is_rt_policy(policy))
        .map(|(_, priority)| priority)
}
