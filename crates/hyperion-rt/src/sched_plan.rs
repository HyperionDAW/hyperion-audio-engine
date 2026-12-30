//! Platform-neutral scheduling decisions behind RT promotion on macOS and Linux.
//!
//! The `cfg`
//! code in [`crate::thread`] only gathers OS facts ([`LinuxProbes`], a mach timebase, an
//! `os_workgroup_join` result) and executes what the functions here decide, so every decision
//! and every failure combination is unit tested on any host, including Windows.
//!
//! Nothing here makes a system call or allocates: promotion may run on a driver's callback thread.

use core::time::Duration;

/// Scheduling class a thread asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RtClass {
    /// Audio callback and graph workers: MMCSS "Pro Audio" / time-constraint + workgroup /
    /// `SCHED_FIFO`.
    #[default]
    Audio,
    /// Deadline-bound helpers that do I/O (disk streaming): MMCSS "Audio" / QoS
    /// user-interactive / nice. Never time-constraint or FIFO.
    Streaming,
}

/// What a promotion achieved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PromotionClass {
    /// Scheduling unchanged.
    #[default]
    None,
    /// Windows MMCSS task.
    Mmcss,
    /// macOS time-constraint policy.
    TimeConstraint,
    /// macOS QoS class user-interactive (streaming threads).
    Qos,
    /// Linux `SCHED_FIFO`, set by this process.
    Fifo {
        /// FIFO priority (1–99).
        priority: u8,
    },
    /// Linux `SCHED_FIFO`, granted by rtkit.
    Rtkit {
        /// FIFO priority (1–99).
        priority: u8,
    },
    /// Linux nice value (streaming threads, or the fallback when RT was refused).
    Nice {
        /// Nice value (−20–19).
        nice: i8,
    },
}

impl PromotionClass {
    /// `true` for the classes that give real-time scheduling.
    pub fn is_realtime(self) -> bool {
        matches!(
            self,
            Self::Mmcss | Self::TimeConstraint | Self::Fifo { .. } | Self::Rtkit { .. }
        )
    }
}

// ---------------------------------------------------------------------------------------------
// macOS: time-constraint policy

/// Callback period assumed without a hint: 128 frames at 48 kHz.
pub const DEFAULT_PERIOD: Duration = Duration::from_nanos(2_666_667);
/// Smallest `computation` requested.
pub const MIN_COMPUTATION: Duration = Duration::from_micros(50);
/// Largest `computation` requested (the kernel rejects values above 50 ms and demotes long
/// computations; workers do bounded chunks).
pub const MAX_COMPUTATION: Duration = Duration::from_millis(5);
/// Largest period accepted; longer hints are clamped (the kernel limit is 50 ms for
/// `computation`, and a period far above any audio buffer is a caller bug).
pub const MAX_PERIOD: Duration = Duration::from_millis(50);

/// `thread_time_constraint_policy` values, in mach absolute time units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeConstraint {
    /// Nominal interval between the starts of two work periods.
    pub period: u32,
    /// CPU time needed per period.
    pub computation: u32,
    /// Maximum wall time from period start to the end of the computation.
    pub constraint: u32,
    /// Whether the computation may be interrupted.
    pub preemptible: bool,
}

/// Mach timebase (`mach_timebase_info`): absolute units × `numer` / `denom` = nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timebase {
    /// Numerator.
    pub numer: u32,
    /// Denominator.
    pub denom: u32,
}

impl Timebase {
    /// Intel Macs and Rosetta: 1 unit = 1 ns.
    pub const NANOS: Self = Self { numer: 1, denom: 1 };

    /// `d` in mach absolute units, rounded down, saturating at `u32::MAX`; `None` for a
    /// zero numerator or denominator (invalid timebase).
    pub fn to_abs(self, d: Duration) -> Option<u32> {
        if self.numer == 0 || self.denom == 0 {
            return None;
        }
        let abs = d.as_nanos() * u128::from(self.denom) / u128::from(self.numer);
        Some(u32::try_from(abs).unwrap_or(u32::MAX))
    }
}

/// Time-constraint values for a thread with callback period `period` (`None`:
/// [`DEFAULT_PERIOD`]). `computation` is half the period clamped to
/// [`MIN_COMPUTATION`]..=[`MAX_COMPUTATION`] and never above the period; `constraint` is the
/// period. `None` for an invalid timebase or a zero period.
pub fn time_constraint(period: Option<Duration>, timebase: Timebase) -> Option<TimeConstraint> {
    let period = period.unwrap_or(DEFAULT_PERIOD).min(MAX_PERIOD);
    if period.is_zero() {
        return None;
    }
    let computation = (period / 2)
        .clamp(MIN_COMPUTATION, MAX_COMPUTATION)
        .min(period);
    let period_abs = timebase.to_abs(period)?;
    let computation_abs = timebase.to_abs(computation)?.max(1);
    Some(TimeConstraint {
        period: period_abs,
        computation: computation_abs,
        constraint: period_abs.max(computation_abs),
        preemptible: true,
    })
}

/// Result of `os_workgroup_join`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinOutcome {
    /// Joined; the token must be used to leave on this thread.
    Joined,
    /// The workgroup was cancelled (device gone). Keep the time-constraint policy.
    Cancelled,
    /// The thread is already in a workgroup: leave it first.
    AlreadyMember,
    /// Any other error code.
    Failed(i32),
}

/// Darwin `EINVAL`.
const DARWIN_EINVAL: i32 = 22;
/// Darwin `EALREADY` (differs from Linux's 114).
const DARWIN_EALREADY: i32 = 37;

/// Maps the return value of `os_workgroup_join` (0 or a Darwin errno).
pub fn workgroup_join_outcome(code: i32) -> JoinOutcome {
    match code {
        0 => JoinOutcome::Joined,
        DARWIN_EINVAL => JoinOutcome::Cancelled,
        DARWIN_EALREADY => JoinOutcome::AlreadyMember,
        other => JoinOutcome::Failed(other),
    }
}

// ---------------------------------------------------------------------------------------------
// Linux: SCHED_FIFO → rtkit → nice ladder

/// rtkit limits read from its D-Bus properties.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtkitLimits {
    /// `MaxRealtimePriority` (often 20).
    pub max_realtime_priority: u32,
    /// `MinNiceLevel` (often −15).
    pub min_nice_level: i32,
    /// `RTTimeUSecMax` (often 200 000).
    pub rttime_usec_max: u64,
}

/// What the Linux promotion found out before deciding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinuxProbes {
    /// Current policy is `SCHED_FIFO`/`SCHED_RR`: its priority (the thread's owner made it RT).
    pub already_rt: Option<u8>,
    /// `sched_get_priority_max(SCHED_FIFO)` (99 on Linux).
    pub fifo_max: i32,
    /// `RLIMIT_RTPRIO` soft limit; `None` = `RLIM_INFINITY`.
    pub rlimit_rtprio: Option<u64>,
    /// `RLIMIT_NICE` soft limit (allowed nice = 20 − limit); `None` = `RLIM_INFINITY`.
    pub rlimit_nice: Option<u64>,
    /// Privileged (`CAP_SYS_NICE` or root): rlimits do not apply.
    pub privileged: bool,
    /// rtkit is reachable on the system bus.
    pub rtkit: Option<RtkitLimits>,
}

/// Default `RLIMIT_RTTIME` set before asking rtkit when it does not report a maximum.
pub const DEFAULT_RTTIME_USEC: u64 = 200_000;
/// Nice value for the audio fallback without RT.
pub const AUDIO_FALLBACK_NICE: i8 = -11;
/// Nice value for streaming threads.
pub const STREAMING_NICE: i8 = -10;
/// Nice value asked from rtkit's `MakeThreadHighPriority`.
pub const RTKIT_HIGH_PRIORITY_NICE: i8 = -15;

/// One step of the Linux ladder, tried in order until one succeeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxStep {
    /// Keep the RT policy the thread already has; do not revert it.
    Adopt {
        /// Existing FIFO/RR priority.
        priority: u8,
    },
    /// `pthread_setschedparam(SCHED_FIFO | SCHED_RESET_ON_FORK, priority)`.
    Fifo {
        /// FIFO priority.
        priority: u8,
    },
    /// Set `RLIMIT_RTTIME` to `rttime_usec`, then rtkit `MakeThreadRealtime(tid, priority)`.
    Rtkit {
        /// FIFO priority (≤ rtkit's maximum).
        priority: u8,
        /// `RLIMIT_RTTIME` to set first, µs.
        rttime_usec: u64,
    },
    /// rtkit `MakeThreadHighPriority(tid, nice)`.
    RtkitNice {
        /// Nice value (≥ rtkit's minimum).
        nice: i8,
    },
    /// `setpriority(PRIO_PROCESS, tid, nice)`.
    Nice {
        /// Nice value (within `RLIMIT_NICE`).
        nice: i8,
    },
}

impl LinuxStep {
    /// The [`PromotionClass`] this step achieves when it succeeds.
    pub fn class(self) -> PromotionClass {
        match self {
            Self::Adopt { priority } | Self::Fifo { priority } => PromotionClass::Fifo { priority },
            Self::Rtkit { priority, .. } => PromotionClass::Rtkit { priority },
            Self::RtkitNice { nice } | Self::Nice { nice } => PromotionClass::Nice { nice },
        }
    }
}

/// Ordered steps to try, at most [`LinuxPlan::CAPACITY`]; allocation-free.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LinuxPlan {
    steps: [Option<LinuxStep>; Self::CAPACITY],
}

impl LinuxPlan {
    /// Maximum number of steps.
    pub const CAPACITY: usize = 4;

    fn push(&mut self, step: LinuxStep) {
        if let Some(slot) = self.steps.iter_mut().find(|s| s.is_none()) {
            *slot = Some(step);
        }
    }

    /// The steps in order.
    pub fn steps(&self) -> impl Iterator<Item = LinuxStep> + '_ {
        self.steps.iter().map_while(|s| *s)
    }

    /// `true` when nothing can be tried (the thread stays at normal scheduling).
    pub fn is_empty(&self) -> bool {
        self.steps[0].is_none()
    }
}

/// FIFO priority to request: `requested` clamped to `1..=fifo_max`, then to the `RLIMIT_RTPRIO`
/// soft limit (unprivileged, finite limit) and to rtkit's maximum when given. `None` when the
/// result would be 0 (RT not allowed).
pub fn clamp_fifo_priority(
    requested: u8,
    fifo_max: i32,
    rlimit_rtprio: Option<u64>,
    rtkit_max: Option<u32>,
) -> Option<u8> {
    let mut p = i64::from(requested).min(i64::from(fifo_max));
    if let Some(limit) = rlimit_rtprio {
        p = p.min(i64::try_from(limit).unwrap_or(i64::MAX));
    }
    if let Some(max) = rtkit_max {
        p = p.min(i64::from(max));
    }
    u8::try_from(p).ok().filter(|&p| p >= 1)
}

/// Lowest nice value `RLIMIT_NICE` allows (`20 − limit`), not below −20; `None` when it allows
/// nothing below 0 (no raise possible).
fn lowest_allowed_nice(rlimit_nice: Option<u64>, privileged: bool) -> Option<i8> {
    let lowest = match (privileged, rlimit_nice) {
        (true, _) | (false, None) => -20,
        (false, Some(limit)) => 20 - i64::try_from(limit.min(40)).unwrap_or(40),
    };
    (lowest < 0).then(|| i8::try_from(lowest).unwrap_or(-20))
}

/// The Linux ladder for `class`: adopt an existing RT policy; else direct FIFO
/// when the rlimit or privileges allow; else rtkit; else a nice raise (rtkit, then
/// `setpriority`). Streaming threads only ever get a nice raise.
pub fn linux_plan(class: RtClass, requested_fifo: u8, probes: &LinuxProbes) -> LinuxPlan {
    let mut plan = LinuxPlan::default();
    let nice_target = match class {
        RtClass::Audio => AUDIO_FALLBACK_NICE,
        RtClass::Streaming => STREAMING_NICE,
    };
    if class == RtClass::Audio {
        if let Some(priority) = probes.already_rt {
            plan.push(LinuxStep::Adopt { priority });
            return plan;
        }
        // Privileged threads and an infinite RLIMIT_RTPRIO have no limit on the direct call.
        let direct_limit = if probes.privileged {
            None
        } else {
            probes.rlimit_rtprio
        };
        if let Some(priority) =
            clamp_fifo_priority(requested_fifo, probes.fifo_max, direct_limit, None)
        {
            plan.push(LinuxStep::Fifo { priority });
        }
        if let Some(rtkit) = probes.rtkit
            && let Some(priority) = clamp_fifo_priority(
                requested_fifo,
                probes.fifo_max,
                None,
                Some(rtkit.max_realtime_priority),
            )
        {
            let rttime_usec = if rtkit.rttime_usec_max == 0 {
                DEFAULT_RTTIME_USEC
            } else {
                rtkit.rttime_usec_max.min(DEFAULT_RTTIME_USEC)
            };
            plan.push(LinuxStep::Rtkit {
                priority,
                rttime_usec,
            });
        }
    }
    if let Some(rtkit) = probes.rtkit {
        let floor = i8::try_from(rtkit.min_nice_level.clamp(-20, 19)).unwrap_or(0);
        let wanted = match class {
            RtClass::Audio => RTKIT_HIGH_PRIORITY_NICE,
            RtClass::Streaming => STREAMING_NICE,
        };
        let nice = wanted.max(floor);
        if nice < 0 {
            plan.push(LinuxStep::RtkitNice { nice });
        }
    }
    if let Some(lowest) = lowest_allowed_nice(probes.rlimit_nice, probes.privileged) {
        plan.push(LinuxStep::Nice {
            nice: nice_target.max(lowest),
        });
    }
    plan
}

#[cfg(all(test, not(feature = "loom")))]
mod tests {
    use super::*;

    const PLAIN_USER: LinuxProbes = LinuxProbes {
        already_rt: None,
        fifo_max: 99,
        rlimit_rtprio: Some(0),
        rlimit_nice: Some(0),
        privileged: false,
        rtkit: None,
    };
    const RTKIT: RtkitLimits = RtkitLimits {
        max_realtime_priority: 20,
        min_nice_level: -15,
        rttime_usec_max: 200_000,
    };

    fn steps(plan: &LinuxPlan) -> Vec<LinuxStep> {
        plan.steps().collect()
    }

    #[test]
    fn timebase_conversion() {
        assert_eq!(
            Timebase::NANOS.to_abs(Duration::from_micros(3)),
            Some(3_000)
        );
        // Apple Silicon: 125/3 (24 MHz ticks).
        let tb = Timebase {
            numer: 125,
            denom: 3,
        };
        assert_eq!(tb.to_abs(Duration::from_millis(1)), Some(24_000));
        assert_eq!(tb.to_abs(Duration::from_secs(1_000_000)), Some(u32::MAX));
        assert_eq!(Timebase { numer: 0, denom: 1 }.to_abs(Duration::ZERO), None);
    }

    #[test]
    fn time_constraint_values() {
        let tc = time_constraint(None, Timebase::NANOS).expect("valid");
        assert_eq!(tc.period, 2_666_667);
        assert_eq!(tc.computation, 1_333_333);
        assert_eq!(tc.constraint, tc.period);
        assert!(tc.preemptible);

        // 32 frames at 96 kHz: half the period is below the minimum computation.
        let short =
            time_constraint(Some(Duration::from_nanos(333_333)), Timebase::NANOS).expect("valid");
        assert_eq!(short.computation, 166_666);
        let tiny =
            time_constraint(Some(Duration::from_micros(40)), Timebase::NANOS).expect("valid");
        assert_eq!(tiny.computation, 40_000, "never above the period");

        // Long periods: computation capped, period capped.
        let long =
            time_constraint(Some(Duration::from_millis(100)), Timebase::NANOS).expect("valid");
        assert_eq!(long.computation, 5_000_000);
        assert_eq!(long.period, 50_000_000);

        assert_eq!(time_constraint(Some(Duration::ZERO), Timebase::NANOS), None);
        assert_eq!(time_constraint(None, Timebase { numer: 1, denom: 0 }), None);
    }

    #[test]
    fn join_outcomes() {
        assert_eq!(workgroup_join_outcome(0), JoinOutcome::Joined);
        assert_eq!(workgroup_join_outcome(22), JoinOutcome::Cancelled);
        assert_eq!(workgroup_join_outcome(37), JoinOutcome::AlreadyMember);
        assert_eq!(workgroup_join_outcome(1), JoinOutcome::Failed(1));
    }

    #[test]
    fn fifo_priority_clamping() {
        assert_eq!(clamp_fifo_priority(80, 99, None, None), Some(80));
        assert_eq!(clamp_fifo_priority(120, 99, None, None), Some(99));
        assert_eq!(clamp_fifo_priority(80, 99, Some(95), None), Some(80));
        assert_eq!(clamp_fifo_priority(80, 99, Some(70), None), Some(70));
        assert_eq!(clamp_fifo_priority(80, 99, Some(0), None), None);
        assert_eq!(clamp_fifo_priority(80, 99, None, Some(20)), Some(20));
        assert_eq!(clamp_fifo_priority(0, 99, None, None), None);
        assert_eq!(clamp_fifo_priority(80, 0, None, None), None);
    }

    #[test]
    fn adopts_existing_rt_thread() {
        let probes = LinuxProbes {
            already_rt: Some(88),
            ..PLAIN_USER
        };
        let plan = linux_plan(RtClass::Audio, 80, &probes);
        assert_eq!(steps(&plan), [LinuxStep::Adopt { priority: 88 }]);
        assert_eq!(
            LinuxStep::Adopt { priority: 88 }.class(),
            PromotionClass::Fifo { priority: 88 }
        );
    }

    #[test]
    fn audio_group_user_gets_direct_fifo() {
        let probes = LinuxProbes {
            rlimit_rtprio: Some(95),
            rlimit_nice: Some(40),
            ..PLAIN_USER
        };
        let plan = linux_plan(RtClass::Audio, 80, &probes);
        assert_eq!(
            steps(&plan),
            [
                LinuxStep::Fifo { priority: 80 },
                LinuxStep::Nice {
                    nice: AUDIO_FALLBACK_NICE
                }
            ]
        );
    }

    #[test]
    fn privileged_and_infinite_rlimit_try_fifo_first() {
        for probes in [
            LinuxProbes {
                privileged: true,
                ..PLAIN_USER
            },
            LinuxProbes {
                rlimit_rtprio: None,
                ..PLAIN_USER
            },
        ] {
            let plan = linux_plan(RtClass::Audio, 80, &probes);
            assert_eq!(plan.steps().next(), Some(LinuxStep::Fifo { priority: 80 }));
        }
    }

    #[test]
    fn plain_user_with_rtkit_falls_back_in_order() {
        let probes = LinuxProbes {
            rtkit: Some(RTKIT),
            ..PLAIN_USER
        };
        let plan = linux_plan(RtClass::Audio, 80, &probes);
        assert_eq!(
            steps(&plan),
            [
                LinuxStep::Rtkit {
                    priority: 20,
                    rttime_usec: 200_000
                },
                LinuxStep::RtkitNice { nice: -15 },
            ],
            "RLIMIT_NICE 0 allows no direct nice raise"
        );
    }

    #[test]
    fn rtkit_rttime_is_bounded() {
        let mut rtkit = RTKIT;
        rtkit.rttime_usec_max = 1_000_000;
        let probes = LinuxProbes {
            rtkit: Some(rtkit),
            ..PLAIN_USER
        };
        let first = linux_plan(RtClass::Audio, 80, &probes).steps().next();
        assert_eq!(
            first,
            Some(LinuxStep::Rtkit {
                priority: 20,
                rttime_usec: DEFAULT_RTTIME_USEC
            })
        );
        rtkit.rttime_usec_max = 50_000;
        let probes = LinuxProbes {
            rtkit: Some(rtkit),
            ..PLAIN_USER
        };
        let first = linux_plan(RtClass::Audio, 80, &probes).steps().next();
        assert_eq!(
            first,
            Some(LinuxStep::Rtkit {
                priority: 20,
                rttime_usec: 50_000
            })
        );
    }

    #[test]
    fn nice_respects_rlimit() {
        // RLIMIT_NICE 25 → lowest nice −5.
        let probes = LinuxProbes {
            rlimit_nice: Some(25),
            ..PLAIN_USER
        };
        let plan = linux_plan(RtClass::Audio, 80, &probes);
        assert_eq!(steps(&plan), [LinuxStep::Nice { nice: -5 }]);
        assert_eq!(
            LinuxStep::Nice { nice: -5 }.class(),
            PromotionClass::Nice { nice: -5 }
        );
    }

    #[test]
    fn nothing_possible_is_empty() {
        let plan = linux_plan(RtClass::Audio, 80, &PLAIN_USER);
        assert!(plan.is_empty());
        assert_eq!(plan.steps().count(), 0);
    }

    #[test]
    fn streaming_never_gets_rt() {
        let probes = LinuxProbes {
            privileged: true,
            already_rt: Some(50),
            rtkit: Some(RTKIT),
            ..PLAIN_USER
        };
        let plan = linux_plan(RtClass::Streaming, 80, &probes);
        assert_eq!(
            steps(&plan),
            [
                LinuxStep::RtkitNice {
                    nice: STREAMING_NICE
                },
                LinuxStep::Nice {
                    nice: STREAMING_NICE
                }
            ]
        );
        assert!(plan.steps().all(|s| !s.class().is_realtime()));
    }

    #[test]
    fn rtkit_nice_floor_and_disabled_rtkit_realtime() {
        let rtkit = RtkitLimits {
            max_realtime_priority: 0,
            min_nice_level: -5,
            rttime_usec_max: 0,
        };
        let probes = LinuxProbes {
            rtkit: Some(rtkit),
            ..PLAIN_USER
        };
        let plan = linux_plan(RtClass::Audio, 80, &probes);
        assert_eq!(steps(&plan), [LinuxStep::RtkitNice { nice: -5 }]);
    }

    #[test]
    fn realtime_classes() {
        assert!(PromotionClass::Mmcss.is_realtime());
        assert!(PromotionClass::TimeConstraint.is_realtime());
        assert!(PromotionClass::Rtkit { priority: 20 }.is_realtime());
        assert!(!PromotionClass::Qos.is_realtime());
        assert!(!PromotionClass::Nice { nice: -11 }.is_realtime());
        assert!(!PromotionClass::None.is_realtime());
    }
}
