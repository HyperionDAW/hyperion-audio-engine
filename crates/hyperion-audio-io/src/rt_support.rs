//! Device-thread helpers: real-time setup through `hyperion-rt` and the simulated devices' pacer.

use std::time::Duration;

use hyperion_rt::DenormalGuard;
use hyperion_rt::thread::{PromoteOptions, Promotion, promote_current_thread};

/// Sleeps of a simulated device thread between periods.
///
/// Windows: one high-resolution waitable timer per thread, reused for every wait
/// (`std::thread::sleep` creates and destroys a kernel timer per call and showed 5 ms outliers in
/// `examples/timer_jitter.rs`). Elsewhere: `std::thread::sleep`.
#[derive(Debug)]
pub(crate) struct Waiter {
    #[cfg(windows)]
    timer: Option<windows::Win32::Foundation::HANDLE>,
}

impl Waiter {
    /// Creates the waiter on the thread that will use it. Not real-time safe.
    pub(crate) fn new() -> Self {
        #[cfg(windows)]
        {
            use windows::Win32::System::Threading::{
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, TIMER_ALL_ACCESS,
            };
            // SAFETY: unnamed timer with default security; the handle is owned by `Waiter` and
            // closed in `drop`.
            let timer = unsafe {
                CreateWaitableTimerExW(
                    None,
                    None,
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS.0,
                )
            }
            .ok();
            Self { timer }
        }
        #[cfg(not(windows))]
        Self {}
    }

    /// Blocks the calling thread for about `duration`. Allocation-free.
    pub(crate) fn sleep(&self, duration: Duration) {
        #[cfg(windows)]
        if let Some(timer) = self.timer {
            use windows::Win32::Foundation::WAIT_OBJECT_0;
            use windows::Win32::System::Threading::{
                INFINITE, SetWaitableTimer, WaitForSingleObject,
            };
            // Negative due time = relative, in 100 ns units.
            let due = -i64::try_from(duration.as_nanos() / 100).unwrap_or(i64::MAX);
            // SAFETY: `timer` is a valid waitable-timer handle owned by `self`; `due` lives across
            // the call; no completion routine is installed.
            let set = unsafe { SetWaitableTimer(timer, &raw const due, 0, None, None, false) };
            if set.is_ok() {
                // SAFETY: `timer` is a valid handle owned by `self`.
                if unsafe { WaitForSingleObject(timer, INFINITE) } == WAIT_OBJECT_0 {
                    return;
                }
            }
        }
        std::thread::sleep(duration);
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(timer) = self.timer.take() {
            use windows::Win32::Foundation::CloseHandle;
            // SAFETY: the handle is owned by this waiter and closed exactly once.
            let _ = unsafe { CloseHandle(timer) };
        }
    }
}

/// RAII scope of a device thread's real-time setup: FTZ/DAZ for the whole loop and, when asked
/// for, `hyperion_rt::thread` promotion (MMCSS "Pro Audio" on Windows). Dropping it reverts both.
/// Created and dropped on the device thread.
#[derive(Debug)]
pub(crate) struct DeviceThread {
    _promotion: Option<Promotion>,
    _denormals: DenormalGuard,
    /// Whether the thread runs with elevated scheduling.
    pub(crate) promoted: bool,
}

impl DeviceThread {
    /// Prepares the calling thread to run a device loop with the given period. With
    /// `promote == false` the thread keeps its normal priority (offline/manual pacing). Runs the
    /// real-time thread start hook (`hyperion_rt::thread::run_start_hook`: the plug-in host's
    /// crash-shield preparation) either way, before the loop.
    /// Makes system calls: call once when the loop starts.
    pub(crate) fn enter(period_ns: u64, promote: bool) -> Self {
        hyperion_rt::thread::run_start_hook();
        let promotion = if promote {
            let options = PromoteOptions {
                period: Some(Duration::from_nanos(period_ns)),
                ..PromoteOptions::default()
            };
            promote_current_thread(&options).ok()
        } else {
            None
        };
        Self {
            promoted: promotion.is_some(),
            _promotion: promotion,
            _denormals: DenormalGuard::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiter_sleeps_at_least_the_requested_time() {
        let waiter = Waiter::new();
        for micros in [0, 300, 2_000] {
            let requested = Duration::from_micros(micros);
            let start = std::time::Instant::now();
            waiter.sleep(requested);
            // Timer and clock sources may disagree by a few microseconds.
            assert!(start.elapsed() + Duration::from_micros(100) >= requested);
        }
    }

    #[test]
    fn unpromoted_scope_is_inert() {
        let scope = DeviceThread::enter(1_000_000, false);
        assert!(!scope.promoted);
    }

    #[test]
    fn device_scope_flushes_denormals() {
        let scope = DeviceThread::enter(1_000_000, false);
        assert_eq!(DenormalGuard::is_active(), DenormalGuard::is_supported());
        drop(scope);
    }

    #[cfg(windows)]
    #[test]
    fn windows_promotion_succeeds_and_reverts() {
        std::thread::spawn(|| {
            let scope = DeviceThread::enter(1_333_333, true);
            assert!(scope.promoted);
            drop(scope);
        })
        .join()
        .unwrap();
    }
}
