//! Experimental transport behind the off-by-default feature `sandbox-m2`, which is never in the
//! application's feature set. It is chosen at run time by an environment variable read once, when the sandbox audio
//! thread is set up (never on the audio thread). The adaptive spin (`sandbox::spin`) is
//! the default; this one stays bench-only (it costs about 12 % of a core per
//! instance at 128 frames).
//!
//! * [`PREWAKE_ENV`] = `<lead µs>`: **pre-wake on the sandbox side (H1).** After answering, the
//!   sandbox audio thread sleeps on a high-resolution waitable timer (or the request, whichever
//!   comes first) until `lead` before the next request is expected, then spins on `request_seq`
//!   until `lead` after it, then falls back to the event wait.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use hyperion_rt::clock::HostTime;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CancelWaitableTimer, CreateWaitableTimerExW,
    SetWaitableTimer, TIMER_ALL_ACCESS, WaitForMultipleObjects,
};

use super::shm::WinEvent;

/// Sandbox-side pre-wake: the lead in µs.
pub const PREWAKE_ENV: &str = "HYP_SANDBOX_M2_PREWAKE";

/// Arrival gaps above this are pauses, not the block period.
const MAX_PERIOD_NS: u64 = 50_000_000;
/// No timer is armed for less than this; the thread spins instead.
const MIN_SLEEP_NS: u64 = 50_000;

/// The lead from the environment in ns, clamped to 1..=2000 µs.
fn env_ns(name: &str) -> Option<u64> {
    let us: u64 = std::env::var(name).ok()?.trim().parse().ok()?;
    Some(us.clamp(1, 2000) * 1000)
}

/// The sandbox audio thread's wait for the next request.
#[derive(Debug)]
pub(crate) struct PreWake {
    lead_ns: u64,
    timer: HANDLE,
    last_arrival: u64,
    period_ns: u64,
    /// The last request was seen by spinning, so its (auto-reset) event is still signalled.
    stale: bool,
    stats: PreWakeStats,
}

/// How the pre-wake waits ended (printed when the sandbox audio thread stops).
#[derive(Debug, Default, Clone, Copy)]
struct PreWakeStats {
    /// No period known yet: plain wait.
    unlearned: u64,
    /// The request (or the 20 ms timeout) came before the timer.
    request_first: u64,
    /// The timer fired and the spin saw the request.
    caught: u64,
    /// The timer fired, the spin window passed without a request.
    window_missed: u64,
    /// Too close to the expected time to arm the timer: spun directly.
    spun_only: u64,
    /// Sum of how late the timer fired against its target (ns), over the timer wake-ups.
    timer_late_ns: u64,
    /// Time spent spinning in the window (ns), and the requests seen.
    spin_ns: u64,
    arrivals: u64,
}

// SAFETY: the timer handle is a process-wide kernel handle owned by this value; it is used only
// by the thread that owns the value.
unsafe impl Send for PreWake {}

impl PreWake {
    /// The candidate when [`PREWAKE_ENV`] is set and a high-resolution timer can be created
    /// (thread setup only, not RT).
    pub(crate) fn from_env() -> Option<Self> {
        env_ns(PREWAKE_ENV).and_then(Self::with_lead)
    }

    /// The candidate with `lead_ns`, `None` when no high-resolution timer is available.
    pub(crate) fn with_lead(lead_ns: u64) -> Option<Self> {
        // SAFETY: no name, default security; the returned handle is checked and owned by `Self`.
        let timer = unsafe {
            CreateWaitableTimerExW(
                core::ptr::null(),
                core::ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        };
        if timer.is_null() {
            return None;
        }
        Some(Self {
            lead_ns,
            timer,
            last_arrival: 0,
            period_ns: 0,
            stale: false,
            stats: PreWakeStats::default(),
        })
    }

    /// A request was seen at `now`: updates the period estimate.
    pub(crate) fn arrived(&mut self, now: u64) {
        self.stats.arrivals += 1;
        let gap = now.saturating_sub(self.last_arrival);
        if self.last_arrival != 0 && gap > 0 && gap < MAX_PERIOD_NS {
            self.period_ns = if self.period_ns == 0 {
                gap
            } else {
                (self.period_ns * 7 + gap) / 8
            };
        }
        self.last_arrival = now;
    }

    /// Waits for the next request: returns when one may be there (the caller checks
    /// `request_seq`), on `stop`, or after about 20 ms, like the plain event wait.
    pub(crate) fn wait(
        &mut self,
        request: &WinEvent,
        request_seq: &AtomicU64,
        seen: u64,
        stop: &AtomicBool,
    ) {
        if self.stale {
            // Consume the signal of the request the spin already saw, so the next wait does not
            // return at once; a newer request is caught by the check that follows.
            self.stale = false;
            request.wait(0);
            if request_seq.load(Ordering::Acquire) != seen {
                return;
            }
        }
        if self.period_ns == 0 {
            self.stats.unlearned += 1;
            request.wait(20);
            return;
        }
        let expected = self.last_arrival + self.period_ns;
        let wake_at = expected.saturating_sub(self.lead_ns);
        let now = HostTime::now().as_nanos();
        let armed_timer = wake_at > now + MIN_SLEEP_NS;
        if armed_timer {
            // Relative due time in 100 ns units (negative = relative).
            let due = -i64::try_from((wake_at - now) / 100).unwrap_or(i64::MAX);
            let handles = [request.handle(), self.timer];
            // SAFETY: our timer; `due` outlives the call; no completion routine.
            let armed =
                unsafe { SetWaitableTimer(self.timer, &due, 0, None, core::ptr::null(), 0) } != 0;
            if !armed {
                request.wait(20);
                return;
            }
            // SAFETY: two valid handles owned by this process for the whole call.
            let woke = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, 20) };
            if woke != WAIT_OBJECT_0 + 1 {
                // The request (or the 20 ms timeout) came first: no pre-wake this time.
                // SAFETY: our timer.
                unsafe { CancelWaitableTimer(self.timer) };
                self.stats.request_first += 1;
                return;
            }
            self.stats.timer_late_ns += HostTime::now().as_nanos().saturating_sub(wake_at);
        } else {
            self.stats.spun_only += 1;
        }
        let spin_from = HostTime::now().as_nanos();
        let until = expected.max(spin_from) + self.lead_ns;
        let _spun = SpinClock {
            from: spin_from,
            total: &mut self.stats.spin_ns,
        };
        while HostTime::now().as_nanos() < until {
            if request_seq.load(Ordering::Acquire) != seen || stop.load(Ordering::Acquire) {
                self.stale = true;
                if armed_timer {
                    self.stats.caught += 1;
                }
                return;
            }
            core::hint::spin_loop();
        }
        if armed_timer {
            self.stats.window_missed += 1;
        }
        // Not there in the window: the plain wait.
        request.wait(20);
    }
}

/// Adds the time since `from` to `total` when the spin ends, on every exit path.
struct SpinClock<'a> {
    from: u64,
    total: &'a mut u64,
}

impl Drop for SpinClock<'_> {
    fn drop(&mut self) {
        *self.total += HostTime::now().as_nanos().saturating_sub(self.from);
    }
}

impl Drop for PreWake {
    fn drop(&mut self) {
        // Thread end, off the audio path: the bench reads this from the worker's stderr.
        let s = self.stats;
        let timer_wakes = s.caught + s.window_missed;
        #[allow(clippy::print_stderr, reason = "bench-only diagnostics")]
        {
            eprintln!(
                "m2 pre-wake: period {} ns, unlearned {}, request first {}, caught {}, window missed {}, spun only {}, timer late avg {} ns, spin {} ns per request",
                self.period_ns,
                s.unlearned,
                s.request_first,
                s.caught,
                s.window_missed,
                s.spun_only,
                s.timer_late_ns.checked_div(timer_wakes).unwrap_or(0),
                s.spin_ns.checked_div(s.arrivals).unwrap_or(0)
            );
        }
        // SAFETY: the timer handle we own.
        unsafe { CloseHandle(self.timer) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_wake_learns_the_period_and_ignores_pauses() {
        let Some(mut wake) = PreWake::with_lead(150_000) else {
            return;
        };
        wake.arrived(1_000_000);
        assert_eq!(wake.period_ns, 0);
        wake.arrived(3_666_000);
        assert_eq!(wake.period_ns, 2_666_000);
        wake.arrived(3_666_000 + 2_666_000);
        assert_eq!(wake.period_ns, 2_666_000);
        // A transport stop of a second is not a period.
        wake.arrived(2_000_000_000);
        assert_eq!(wake.period_ns, 2_666_000);
    }

    /// Both waits end. The limits are far above the 20 ms fallback, so a loaded machine that takes
    /// the processor away from the test does not fail it; that the request ends the first wait,
    /// not the fallback, is read from the state instead of the clock.
    #[test]
    fn pre_wake_returns_on_a_request_and_on_stop() {
        const LIMIT: std::time::Duration = std::time::Duration::from_secs(5);
        const TRIES: usize = 100;
        let request = WinEvent::new().unwrap();
        let seq = AtomicU64::new(0);
        let stop = AtomicBool::new(false);
        // A request already published: the spin sees it. A thread that loses the processor for
        // the whole 150 us window goes on to the fallback, hence the tries.
        seq.store(1, Ordering::Release);
        let mut seen_by_spin = None;
        for _ in 0..TRIES {
            let Some(mut wake) = PreWake::with_lead(150_000) else {
                return;
            };
            // Learn a 2 ms period ending now.
            let now = HostTime::now().as_nanos();
            wake.arrived(now - 2_000_000);
            wake.arrived(now);
            let began = std::time::Instant::now();
            wake.wait(&request, &seq, 0, &stop);
            assert!(began.elapsed() < LIMIT);
            if wake.stale {
                seen_by_spin = Some(wake);
                break;
            }
        }
        let mut wake = seen_by_spin.expect("the spin never saw the published request");
        // Nothing comes: the window plus the 20 ms fallback end the wait.
        let began = std::time::Instant::now();
        wake.wait(&request, &seq, 1, &stop);
        assert!(began.elapsed() < LIMIT);
        assert!(!wake.stale, "no new request was there to see");
    }
}
