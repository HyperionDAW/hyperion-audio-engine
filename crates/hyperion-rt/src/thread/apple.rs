//! macOS / iOS promotion: audio threads get the Mach time-constraint policy
//! (or keep the one their owner, e.g. a CoreAudio IOProc, already set); streaming threads get
//! QoS user-interactive. Audio threads given an [`AudioWorkgroup`] also join it.

use super::workgroup::Membership;
use super::{AudioWorkgroup, PromoteError, PromoteOptions, Promotion, PromotionReport, RtClass};
use crate::sched_plan::{PromotionClass, Timebase, time_constraint};
use core::marker::PhantomData;
use libc::{c_int, qos_class_t};

/// `mach_timebase_info` layout (declared here: the `libc` binding is deprecated in favour of
/// the `mach2` crate, which this one call does not justify).
#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

// SAFETY: signature from <mach/mach_time.h>; the function only writes to `info`.
unsafe extern "C" {
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> c_int;
}

/// What a promotion changed, undone on drop (workgroup first, then the policy).
#[derive(Debug, Default)]
pub(super) struct Restore {
    /// Workgroup joined by us.
    workgroup: Option<Membership>,
    /// The time-constraint policy was set by us: go back to the standard policy.
    time_constraint: bool,
    /// QoS class and relative priority before a QoS raise.
    qos: Option<(qos_class_t, c_int)>,
}

fn thread_port() -> libc::mach_port_t {
    // SAFETY: `pthread_self` is always valid; the returned port is not a new right (nothing to
    // deallocate).
    unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) }
}

/// `true` when the calling thread already runs under a time-constraint policy.
fn has_time_constraint() -> bool {
    let mut policy = libc::thread_time_constraint_policy {
        period: 0,
        computation: 0,
        constraint: 0,
        preemptible: 0,
    };
    let mut count = libc::THREAD_TIME_CONSTRAINT_POLICY_COUNT;
    let mut get_default: libc::boolean_t = 0;
    // SAFETY: `policy` and `count` describe a correctly sized time-constraint buffer;
    // `get_default` is a valid out pointer.
    let kr = unsafe {
        libc::thread_policy_get(
            thread_port(),
            libc::THREAD_TIME_CONSTRAINT_POLICY.cast_unsigned(),
            (&raw mut policy).cast::<libc::integer_t>(),
            &raw mut count,
            &raw mut get_default,
        )
    };
    kr == libc::KERN_SUCCESS && get_default == 0
}

fn timebase() -> Option<Timebase> {
    let mut info = MachTimebaseInfo { numer: 0, denom: 0 };
    // SAFETY: valid out pointer.
    let kr = unsafe { mach_timebase_info(&raw mut info) };
    (kr == libc::KERN_SUCCESS).then_some(Timebase {
        numer: info.numer,
        denom: info.denom,
    })
}

fn set_time_constraint(options: &PromoteOptions) -> Result<(), PromoteError> {
    let tc = timebase()
        .and_then(|tb| time_constraint(options.period, tb))
        .ok_or(PromoteError::Os {
            call: "mach_timebase_info",
            code: libc::EINVAL,
        })?;
    let mut policy = libc::thread_time_constraint_policy {
        period: tc.period,
        computation: tc.computation,
        constraint: tc.constraint,
        preemptible: libc::boolean_t::from(tc.preemptible),
    };
    // SAFETY: `policy` is a time-constraint policy of the stated count.
    let kr = unsafe {
        libc::thread_policy_set(
            thread_port(),
            libc::THREAD_TIME_CONSTRAINT_POLICY.cast_unsigned(),
            (&raw mut policy).cast::<libc::integer_t>(),
            libc::THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        )
    };
    if kr == libc::KERN_SUCCESS {
        Ok(())
    } else {
        Err(PromoteError::Os {
            call: "thread_policy_set",
            code: kr,
        })
    }
}

fn set_qos_user_interactive() -> Result<(qos_class_t, c_int), PromoteError> {
    let mut class = qos_class_t::QOS_CLASS_UNSPECIFIED;
    let mut relative: c_int = 0;
    // SAFETY: `pthread_self` is valid; both out pointers are valid.
    unsafe {
        libc::pthread_get_qos_class_np(libc::pthread_self(), &raw mut class, &raw mut relative)
    };
    // SAFETY: no preconditions.
    let rc =
        unsafe { libc::pthread_set_qos_class_self_np(qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0) };
    if rc == 0 {
        Ok((class, relative))
    } else {
        Err(PromoteError::Os {
            call: "pthread_set_qos_class_self_np",
            code: rc,
        })
    }
}

/// Joins `workgroup` after the policy is set. A failure keeps the policy:
/// cancelled (device gone), already a member (an IOProc thread) or any other error leaves the
/// thread outside our group, reported as `workgroup_joined = false`.
fn join(workgroup: Option<&AudioWorkgroup>) -> Option<Membership> {
    workgroup?.join().ok()
}

pub(super) fn promote(
    options: &PromoteOptions,
    workgroup: Option<&AudioWorkgroup>,
) -> Result<Promotion, PromoteError> {
    let (class, adopted, mut restore) = match options.class() {
        RtClass::Audio if has_time_constraint() => {
            (PromotionClass::TimeConstraint, true, Restore::default())
        }
        RtClass::Audio => {
            set_time_constraint(options)?;
            let restore = Restore {
                workgroup: None,
                time_constraint: true,
                qos: None,
            };
            (PromotionClass::TimeConstraint, false, restore)
        }
        RtClass::Streaming => {
            let before = set_qos_user_interactive()?;
            let restore = Restore {
                workgroup: None,
                time_constraint: false,
                qos: Some(before),
            };
            (PromotionClass::Qos, false, restore)
        }
    };
    // Streaming threads (disk I/O) stay out of the device's deadline group.
    if class == PromotionClass::TimeConstraint {
        restore.workgroup = join(workgroup);
    }
    Ok(Promotion {
        report: PromotionReport {
            class,
            adopted,
            workgroup_joined: restore.workgroup.is_some(),
            os_priority: current_priority(),
            ..PromotionReport::default()
        },
        restore,
        _not_send: PhantomData,
    })
}

pub(super) fn revert(restore: &mut Restore) {
    drop(restore.workgroup.take());
    // Failures leave the thread promoted, which is harmless at teardown.
    if restore.time_constraint {
        let mut no_data: libc::integer_t = 0;
        // SAFETY: the standard policy carries no data (count 0); the pointer is valid anyway.
        unsafe {
            libc::thread_policy_set(
                thread_port(),
                libc::THREAD_STANDARD_POLICY.cast_unsigned(),
                &raw mut no_data,
                0,
            )
        };
    }
    if let Some((class, relative)) = restore.qos {
        let class = if matches!(class, qos_class_t::QOS_CLASS_UNSPECIFIED) {
            qos_class_t::QOS_CLASS_DEFAULT
        } else {
            class
        };
        // SAFETY: no preconditions.
        unsafe { libc::pthread_set_qos_class_self_np(class, relative) };
    }
}

pub(super) fn configure_process() -> Result<(), PromoteError> {
    Ok(())
}

/// Scheduling priority of the calling thread as `pthread_getschedparam` reports it.
pub(super) fn current_priority() -> Option<i32> {
    let mut policy: c_int = 0;
    // SAFETY: an all-zero `sched_param` is valid (plain integers).
    let mut param: libc::sched_param = unsafe { core::mem::zeroed() };
    // SAFETY: `pthread_self` is valid; both out pointers are valid.
    let rc = unsafe {
        libc::pthread_getschedparam(libc::pthread_self(), &raw mut policy, &raw mut param)
    };
    (rc == 0).then_some(param.sched_priority)
}
