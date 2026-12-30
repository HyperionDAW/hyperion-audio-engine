//! Null backend behaviour on its device thread: pacing, stop/start, panics, DSP load.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use hyperion_rt::HostTime;
use hyperion_testkit::timing;

use hyperion_audio_io::{
    AudioBackend, AudioIo, AudioIoError, AudioStream, CallbackFn, NullBackend, Pacing, StreamEvent,
    StreamEventHandler,
};

fn events() -> (StreamEventHandler, mpsc::Receiver<StreamEvent>) {
    let (tx, rx) = mpsc::channel();
    (
        Box::new(move |event| {
            let _ = tx.send(event);
        }),
        rx,
    )
}

/// Continuity probe shared with the callback (atomics only: the callback must not allocate).
#[derive(Default)]
struct Probe {
    calls: AtomicU64,
    next_position: AtomicU64,
    gaps: AtomicU64,
    discontinuities: AtomicU64,
    last_host_ns: AtomicU64,
    host_regressions: AtomicU64,
}

impl Probe {
    fn observe(&self, io: &AudioIo<'_>) {
        let expected = self.next_position.load(Ordering::Relaxed);
        if io.time.sample_position != expected {
            self.gaps.fetch_add(1, Ordering::Relaxed);
        }
        if io.time.discontinuity {
            self.discontinuities.fetch_add(1, Ordering::Relaxed);
        }
        let last = self
            .last_host_ns
            .swap(io.time.host_time_ns, Ordering::Relaxed);
        if io.time.host_time_ns <= last && self.calls.load(Ordering::Relaxed) > 0 {
            self.host_regressions.fetch_add(1, Ordering::Relaxed);
        }
        self.next_position.store(
            io.time.sample_position + u64::from(io.frames),
            Ordering::Relaxed,
        );
        self.calls.fetch_add(1, Ordering::Relaxed);
    }
}

/// Per-callback timings, recorded with atomics into slots allocated before the stream starts.
struct Timings {
    late_ns: Vec<AtomicU64>,
    work_ns: Vec<AtomicU64>,
    count: AtomicU64,
    /// `HostTime` of the first callback (0 until then).
    first_wake_ns: AtomicU64,
}

impl Timings {
    fn new(capacity: usize) -> Self {
        Self {
            late_ns: (0..capacity).map(|_| AtomicU64::new(0)).collect(),
            work_ns: (0..capacity).map(|_| AtomicU64::new(0)).collect(),
            count: AtomicU64::new(0),
            first_wake_ns: AtomicU64::new(0),
        }
    }

    fn record(&self, late_ns: u64, work_ns: u64) {
        let index = self.count.fetch_add(1, Ordering::Relaxed);
        if let Ok(index) = usize::try_from(index)
            && index < self.late_ns.len()
        {
            self.late_ns[index].store(late_ns, Ordering::Relaxed);
            self.work_ns[index].store(work_ns, Ordering::Relaxed);
        }
    }

    fn samples(values: &[AtomicU64], count: u64) -> Vec<u64> {
        let n = usize::try_from(count).unwrap().min(values.len());
        values[..n]
            .iter()
            .map(|v| v.load(Ordering::Relaxed))
            .collect()
    }
}

struct SoakRun {
    stats: hyperion_audio_io::StreamStats,
    xrun_count: Option<u64>,
    elapsed: f64,
    /// (callbacks + periods the device dropped) / periods in the wall time from the first
    /// callback to the stop request.
    ratio: f64,
    /// Callback start minus the period's scheduled start (`StreamTime::host_time_ns`).
    late_ns: Vec<u64>,
    /// Callback duration.
    work_ns: Vec<u64>,
}

/// Runs the real-time null device (64 frames, 48 kHz) for `seconds` with a trivial callback that
/// checks the timeline and records its wake-up lateness and duration.
fn realtime_soak(seconds: u64) -> SoakRun {
    let backend = NullBackend::new();
    let probe = Arc::new(Probe::default());
    let cb_probe = Arc::clone(&probe);
    // ~750 periods per second, with headroom.
    let timings = Arc::new(Timings::new(usize::try_from(seconds * 800 + 100).unwrap()));
    let cb_timings = Arc::clone(&timings);
    let (handler, _rx) = events();
    let mut stream = backend
        .open(
            &backend.config(48_000, 64),
            Box::new(CallbackFn(move |io: &mut AudioIo<'_>| {
                let start = HostTime::now();
                let _ = cb_timings.first_wake_ns.compare_exchange(
                    0,
                    start.as_nanos(),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
                cb_probe.observe(io);
                io.output.clear();
                let late = start.as_nanos().saturating_sub(io.time.host_time_ns);
                let work = u64::try_from(HostTime::now().nanos_since(start)).unwrap_or(0);
                cb_timings.record(late, work);
            })),
            handler,
        )
        .unwrap();
    let wall = Instant::now();
    stream.start().unwrap();
    std::thread::sleep(Duration::from_secs(seconds));
    let stop_requested = HostTime::now();
    let promoted = stream.handle().is_thread_promoted();
    stream.stop().unwrap();
    if cfg!(windows) {
        assert!(promoted, "device thread not promoted");
    }
    let elapsed = wall.elapsed().as_secs_f64();
    let stats = stream.stats();

    // Logical properties are exact on any machine.
    assert_eq!(probe.calls.load(Ordering::Relaxed), stats.periods);
    assert_eq!(probe.host_regressions.load(Ordering::Relaxed), 0);
    // Every position jump is an xrun the callback was told about.
    assert_eq!(
        probe.gaps.load(Ordering::Relaxed),
        probe.discontinuities.load(Ordering::Relaxed)
    );
    // Audio time (callbacks + periods the device dropped) against wall time, measured from the
    // first callback (a loaded machine may start the device thread late) to the stop request.
    let first = timings.first_wake_ns.load(Ordering::Relaxed);
    assert_ne!(first, 0, "no callback ran");
    let running_s = stop_requested.as_nanos().saturating_sub(first) as f64 / 1e9;
    let ratio = (stats.periods + stats.skipped_periods) as f64 / (running_s * 48_000.0 / 64.0);
    let count = timings.count.load(Ordering::Relaxed);
    SoakRun {
        xrun_count: stream.xrun_count(),
        stats,
        elapsed,
        ratio,
        late_ns: Timings::samples(&timings.late_ns, count),
        work_ns: Timings::samples(&timings.work_ns, count),
    }
}

/// 64 frames at 48 kHz: one period is 1.33 ms.
const PERIOD_NS: u64 = 1_333_333;

#[test]
fn realtime_pacing_64_frames_48k_short_soak() {
    let run = realtime_soak(3);
    assert_eq!(run.xrun_count, Some(run.stats.xruns));
    // Wall-clock properties as percentiles and counts (`crates/hyperion-testkit/docs/timing.md`):
    // on a shared
    // machine the OS sometimes schedules the promoted device thread late (multi-millisecond
    // stalls were measured with `examples/timer_jitter.rs`; 6 xruns in 3 s at 92 % CPU). Stalls
    // stay rare: at most one in 10 periods wakes a full period late or turns into an xrun, while a
    // pacing bug drops a fixed share of every period or drifts (the ratio check above). The
    // strict zero-xrun requirement is
    // `perf_realtime_pacing_zero_xruns` (ignored) and the one-hour `examples/null_soak.rs`.
    // Audio time follows wall time. A loaded shared machine (CPU 80-90 %) lost up to 3.4 % of
    // the periods without the device noticing (thread stalls longer than its skip detection), so
    // the default gate only catches gross pacing bugs; the 2 % bound is
    // `perf_realtime_pacing_zero_xruns` (ignored).
    // Only gross pacing bugs fail here (sweep): no device can produce more audio than
    // real time, and a half-speed device is a bug on any machine.
    assert!(
        (0.5..=1.02).contains(&run.ratio),
        "audio/wall time ratio {:.4}: {:?}",
        run.ratio,
        run.stats
    );
    let n = run.late_ns.len();
    assert!(n > 1000, "{n} callbacks recorded");
    // Percentiles only on an unloaded machine; counts with a one-in-ten share always (30 xruns
    // in 2221 periods were seen at 80-90 % CPU).
    let loaded = timing::Conditions::sample(timing::CONDITIONS_WINDOW).is_loaded();
    if !loaded {
        timing::assert_percentile(&run.late_ns, 50.0, PERIOD_NS / 4);
    }
    timing::assert_count_above(&run.late_ns, PERIOD_NS, n / 10);
    assert!(
        usize::try_from(run.stats.xruns).unwrap() <= n / 10,
        "{} xrun incident(s) in {:.1} s: {:?}",
        run.stats.xruns,
        run.elapsed,
        run.stats
    );
    // The trivial callback itself takes microseconds of the period.
    if !loaded {
        timing::assert_percentile(&run.work_ns, 99.0, PERIOD_NS / 4);
    }
    timing::assert_count_above(&run.work_ns, PERIOD_NS, n / 10);
}

#[test]
#[ignore = "perf: zero xruns of the real-time null device (64 frames, 48 kHz) over 10 s; idle machine"]
fn perf_realtime_pacing_zero_xruns() {
    let run = realtime_soak(10);
    let conditions = timing::Conditions::sample(timing::CONDITIONS_WINDOW);
    let late = |p| timing::percentile(&run.late_ns, p).unwrap_or(0);
    println!(
        "null realtime 64/48k, {:.1} s: {} periods, {} xruns, {} skipped; wake late p50 {} ns,          p99.9 {} ns, max {} ns
  conditions: {conditions}",
        run.elapsed,
        run.stats.periods,
        run.stats.xruns,
        run.stats.skipped_periods,
        late(50.0),
        late(99.9),
        run.late_ns.iter().copied().max().unwrap_or(0),
    );
    assert_eq!(run.stats.xruns, 0, "{:?}", run.stats);
    assert!(
        (0.98..=1.01).contains(&run.ratio),
        "audio/wall time ratio {:.4}: {:?}",
        run.ratio,
        run.stats
    );
}

#[test]
fn free_running_is_faster_than_real_time() {
    let backend = NullBackend::free_running();
    let probe = Arc::new(Probe::default());
    let cb_probe = Arc::clone(&probe);
    let (handler, _rx) = events();
    let mut stream = backend
        .open(
            &backend.config(48_000, 512),
            Box::new(CallbackFn(move |io: &mut AudioIo<'_>| {
                cb_probe.observe(io);
                io.output.clear();
            })),
            handler,
        )
        .unwrap();
    let handle = stream.handle();
    let wall = Instant::now();
    stream.start().unwrap();
    // 2000 periods = 21.3 s of audio.
    assert!(handle.wait_for_periods(2000, Duration::from_secs(60)));
    stream.stop().unwrap();
    // 2000 x 512 frames is 21.3 s of audio: finishing under 20 s shows it is not paced.
    assert!(wall.elapsed() < Duration::from_secs(20));
    assert_eq!(probe.gaps.load(Ordering::Relaxed), 0);
    assert_eq!(probe.host_regressions.load(Ordering::Relaxed), 0);
}

#[test]
fn stop_waits_for_the_last_callback_and_restart_is_discontinuous() {
    // Free-running: stop/restart semantics do not depend on wall-clock pacing, so a loaded
    // machine (a real-time device skipping late periods) cannot fail this test.
    let backend = NullBackend::with_pacing(Pacing::FreeRun);
    let probe = Arc::new(Probe::default());
    let in_callback = Arc::new(AtomicBool::new(false));
    let cb_probe = Arc::clone(&probe);
    let cb_flag = Arc::clone(&in_callback);
    let (handler, _rx) = events();
    let mut stream = backend
        .open(
            &backend.config(48_000, 128),
            Box::new(CallbackFn(move |io: &mut AudioIo<'_>| {
                cb_flag.store(true, Ordering::SeqCst);
                cb_probe.observe(io);
                io.output.clear();
                cb_flag.store(false, Ordering::SeqCst);
            })),
            handler,
        )
        .unwrap();
    let handle = stream.handle();
    stream.start().unwrap();
    assert!(stream.is_running());
    assert!(handle.wait_for_periods(20, Duration::from_secs(30)));
    stream.stop().unwrap();
    assert!(!stream.is_running());
    assert!(!in_callback.load(Ordering::SeqCst));
    let calls = probe.calls.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(probe.calls.load(Ordering::SeqCst), calls);
    assert_eq!(probe.discontinuities.load(Ordering::SeqCst), 0);

    stream.start().unwrap();
    assert!(handle.wait_for_periods(calls + 5, Duration::from_secs(30)));
    stream.stop().unwrap();
    // Position keeps counting across the restart; the first period after it is flagged.
    assert_eq!(probe.gaps.load(Ordering::SeqCst), 0);
    assert_eq!(probe.discontinuities.load(Ordering::SeqCst), 1);
    // Stopping twice is fine.
    stream.stop().unwrap();
}

#[test]
fn panicking_callback_invalidates_the_stream() {
    let backend = NullBackend::with_pacing(Pacing::Manual);
    let (handler, rx) = events();
    let mut calls = 0;
    let mut stream = backend
        .open(
            &backend.config(48_000, 64),
            Box::new(CallbackFn(move |io: &mut AudioIo<'_>| {
                calls += 1;
                io.output.clear();
                assert!(calls < 3, "deliberate test panic");
            })),
            handler,
        )
        .unwrap();
    let handle = stream.handle();
    stream.start().unwrap();
    handle.step(10);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(30)).unwrap(),
        StreamEvent::CallbackPanicked
    );
    timing::assert_eventually("stream stopped after the panic", || !stream.is_running());
    assert!(handle.is_invalidated());
    assert_eq!(handle.stats().periods, 3);
    assert_eq!(stream.start(), Err(AudioIoError::StreamInvalidated));
}

#[test]
fn dsp_load_tracks_callback_cost() {
    let backend = NullBackend::new();
    let (handler, _rx) = events();
    // 256 frames at 48 kHz = 5.33 ms; burn ~2 ms per callback (~37 %).
    let mut stream = backend
        .open(
            &backend.config(48_000, 256),
            Box::new(CallbackFn(|io: &mut AudioIo<'_>| {
                let start = Instant::now();
                while start.elapsed() < Duration::from_millis(2) {
                    std::hint::spin_loop();
                }
                io.output.clear();
            })),
            handler,
        )
        .unwrap();
    stream.start().unwrap();
    std::thread::sleep(Duration::from_millis(700));
    let load = stream.dsp_load();
    stream.stop().unwrap();
    // ~0.37; a preempted callback only inflates it, so the upper bound is loose.
    assert!((0.3..1.5).contains(&load), "load {load}");
}

#[test]
fn trait_object_round_trip() {
    let backend: Box<dyn AudioBackend> = Box::new(NullBackend::new());
    let devices = backend.devices().unwrap();
    let config = NullBackend::new().config(48_000, 256);
    let (handler, _rx) = events();
    let mut stream = backend
        .open_stream(
            &config,
            Box::new(CallbackFn(|io: &mut AudioIo<'_>| io.output.clear())),
            handler,
        )
        .unwrap();
    assert_eq!(devices[0].name, "Null Audio Device");
    assert_eq!(stream.info().buffer_frames, 256);
    stream.start().unwrap();
    std::thread::sleep(Duration::from_millis(30));
    assert!(stream.is_running());
    drop(stream);
}
