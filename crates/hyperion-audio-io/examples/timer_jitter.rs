//! Measures how late a promoted thread wakes up for periodic deadlines with different waiting
//! strategies (Windows). Used to choose the real-time null device's pacer.
//!
//! ```text
//! cargo build -p hyperion-audio-io --example timer_jitter
//! <target>/debug/examples/timer_jitter [seconds-per-strategy=5] [period-us=1333] [spin-us=250]
//! ```
#![allow(clippy::print_stdout, clippy::print_stderr)]
// Diagnostic tool: statistics are computed with lossy casts on purpose.
#![allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]

#[cfg(windows)]
fn main() {
    imp::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("timer_jitter: Windows only");
}

#[cfg(windows)]
mod imp {
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
    use windows::Win32::System::Threading::{
        AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer,
        TIMER_ALL_ACCESS, WaitForSingleObject,
    };
    use windows::core::w;

    fn arg(index: usize, default: u64) -> u64 {
        std::env::args()
            .nth(index)
            .and_then(|a| a.parse().ok())
            .unwrap_or(default)
    }

    #[derive(Clone, Copy, Debug)]
    enum Strategy {
        StdSleep,
        StdSleepTimePeriod1,
        ReusedHighResTimer,
        ReusedHighResTimerTimePeriod1,
    }

    struct Timer(HANDLE);

    impl Timer {
        fn new() -> Option<Self> {
            // SAFETY: no name, default security; the returned handle is owned by `Timer`.
            let handle = unsafe {
                CreateWaitableTimerExW(
                    None,
                    None,
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS.0,
                )
            }
            .ok()?;
            Some(Self(handle))
        }

        fn sleep(&self, duration: Duration) {
            // Relative due time in 100 ns units (negative = relative).
            let due = -i64::try_from(duration.as_nanos() / 100).unwrap_or(i64::MAX);
            // SAFETY: valid timer handle; `due` outlives the call; no completion routine.
            let set = unsafe { SetWaitableTimer(self.0, &raw const due, 0, None, None, false) };
            if set.is_ok() {
                // SAFETY: valid timer handle.
                let r = unsafe { WaitForSingleObject(self.0, INFINITE) };
                debug_assert_eq!(r, WAIT_OBJECT_0);
            }
        }
    }

    impl Drop for Timer {
        fn drop(&mut self) {
            // SAFETY: handle owned by this value, closed once.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    fn percentile(sorted: &[u64], p: f64) -> f64 {
        if sorted.is_empty() {
            return 0.0;
        }
        let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
        sorted[idx] as f64 / 1000.0
    }

    fn run(strategy: Strategy, seconds: u64, period: Duration, spin: Duration) {
        let use_period = matches!(
            strategy,
            Strategy::StdSleepTimePeriod1 | Strategy::ReusedHighResTimerTimePeriod1
        );
        if use_period {
            // SAFETY: plain winmm call, matched by timeEndPeriod below.
            unsafe { timeBeginPeriod(1) };
        }
        let timer = Timer::new();
        let start = Instant::now();
        let periods = (seconds as f64 / period.as_secs_f64()) as u64;
        let mut late = Vec::with_capacity(periods as usize);
        let mut over_period = 0u64;
        for k in 1..=periods {
            let target = start + period * u32::try_from(k).unwrap_or(u32::MAX);
            let sleep_until = target - spin;
            let now = Instant::now();
            if sleep_until > now {
                let d = sleep_until - now;
                match (strategy, &timer) {
                    (
                        Strategy::ReusedHighResTimer | Strategy::ReusedHighResTimerTimePeriod1,
                        Some(t),
                    ) => t.sleep(d),
                    _ => std::thread::sleep(d),
                }
            }
            while Instant::now() < target {
                std::hint::spin_loop();
            }
            let l = (Instant::now() - target).as_nanos() as u64;
            if l > period.as_nanos() as u64 {
                over_period += 1;
            }
            late.push(l);
        }
        if use_period {
            // SAFETY: matches timeBeginPeriod above.
            unsafe { timeEndPeriod(1) };
        }
        late.sort_unstable();
        println!(
            "{strategy:?}: n={} late_us p50={:.1} p99={:.1} p99.9={:.1} max={:.1} over_period={}",
            late.len(),
            percentile(&late, 0.5),
            percentile(&late, 0.99),
            percentile(&late, 0.999),
            percentile(&late, 1.0),
            over_period
        );
    }

    pub(super) fn main() {
        let seconds = arg(1, 5);
        let period = Duration::from_micros(arg(2, 1333));
        let spin = Duration::from_micros(arg(3, 250));
        std::thread::spawn(move || {
            let mut task = 0u32;
            // SAFETY: static NUL-terminated task name, valid out pointer.
            let mmcss = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &raw mut task) };
            println!("MMCSS: {}", mmcss.is_ok());
            println!("period {period:?}, spin {spin:?}, {seconds} s per strategy");
            for s in [
                Strategy::StdSleep,
                Strategy::StdSleepTimePeriod1,
                Strategy::ReusedHighResTimer,
                Strategy::ReusedHighResTimerTimePeriod1,
            ] {
                run(s, seconds, period, spin);
            }
            if let Ok(h) = mmcss {
                // SAFETY: handle from AvSetMmThreadCharacteristicsW on this thread.
                let _ = unsafe { AvRevertMmThreadCharacteristics(h) };
            }
        })
        .join()
        .ok();
    }
}
