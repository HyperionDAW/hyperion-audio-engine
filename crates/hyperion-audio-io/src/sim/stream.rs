//! Threaded simulated stream: a device thread paced by a software clock (or free-running, or
//! stepped by a test) that runs [`PeriodEngine`] periods and reports xruns.
//!
//! Real-time discipline of the device thread: the loop body allocates nothing, takes no locks
//! and only waits *between* periods (sleep + short spin to the next period boundary in real-time
//! pacing, `park` in manual pacing) — the simulated equivalent of waiting for the driver's period
//! event. Locks are taken only when the thread starts and exits.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use super::engine::{CapturedAudio, PeriodEngine, PeriodOutcome};
use crate::events::{EventDispatcher, EventHub, lock};
use crate::rt_support::Waiter;
use crate::{
    AudioCallback, AudioIoError, AudioStream, DeviceId, LatencyRule, StreamEvent, StreamInfo,
    rt_support,
};
use hyperion_rt::{HostTime, RtScope};

/// How a simulated device paces its periods.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Pacing {
    /// One period per period duration of a software clock (scaled by the clock speed, see
    /// [`SimStreamHandle::set_clock_speed`]). Late periods are dropped like a real device does
    /// (xrun) and counted.
    #[default]
    RealTime,
    /// As fast as the callback allows; host time is derived from the frame position.
    FreeRun,
    /// A period runs only when granted by [`SimStreamHandle::step`]; host time is derived from
    /// the frame position. Deterministic tests use this.
    Manual,
}

/// Counters of a simulated stream since it was opened.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct StreamStats {
    /// Callbacks completed.
    pub periods: u64,
    /// Frames delivered to the callback.
    pub frames: u64,
    /// Periods the device let pass without calling the callback (xruns, stalls).
    pub skipped_periods: u64,
    /// Xruns: skip incidents plus deadline misses.
    pub xruns: u64,
    /// Callbacks that finished after the start of the next period (real-time pacing only).
    pub deadline_misses: u64,
    /// Longest callback (ns), including the simulated device's own per-period work.
    pub max_callback_ns: u64,
    /// Largest delay between a period boundary and the device thread waking up (ns, real-time
    /// pacing only).
    pub max_wake_late_ns: u64,
    /// Output samples the callback did not write (only counted with output poisoning).
    pub unwritten_samples: u64,
    /// Non-finite output samples.
    pub non_finite_samples: u64,
    /// Largest absolute finite output sample.
    pub output_peak: f32,
    /// Smoothed callback duration / period duration.
    pub dsp_load: f32,
}

/// DSP-load smoothing time constant. Time-based (not per-callback) so the meter behaves the
/// same at every buffer size (a 1.x defect).
const LOAD_TIME_CONSTANT_S: f64 = 0.1;

/// Default spin window before each period boundary in real-time pacing. Measured on Windows 11
/// with MMCSS (`examples/timer_jitter.rs`): timer wake-ups overshoot by ~300 us (median) and
/// ~500-700 us (p99.9); a 500 us spin makes the median wake-up exact.
pub(crate) const DEFAULT_SPIN: Duration = Duration::from_micros(500);

/// Longest single sleep, so `stop` is noticed quickly even during long waits.
const MAX_SLEEP_NS: u64 = 5_000_000;

/// State the device thread owns while running and parks in [`StreamShared`] while stopped.
pub(crate) struct RtState {
    pub(crate) engine: PeriodEngine,
    pub(crate) callback: Box<dyn AudioCallback>,
    pub(crate) starts: u64,
}

/// Static description of a stream, fixed at open.
#[derive(Debug, Clone)]
pub(crate) struct StreamSetup {
    pub(crate) input_device: Option<DeviceId>,
    pub(crate) output_device: Option<DeviceId>,
    pub(crate) pacing: Pacing,
    pub(crate) sample_rate: u32,
    pub(crate) frames: u32,
    pub(crate) has_input: bool,
    pub(crate) has_output: bool,
    pub(crate) spin: Duration,
}

/// State shared between the stream object, its handles and the device thread.
pub(crate) struct StreamShared {
    pub(crate) setup: StreamSetup,
    stop: AtomicBool,
    running: AtomicBool,
    promoted: AtomicBool,
    invalidated: AtomicBool,
    pending_xruns: AtomicU32,
    stall_until_ns: AtomicU64,
    speed_bits: AtomicU64,
    credits: AtomicU64,
    pub(crate) extra_input_latency: AtomicU32,
    pub(crate) extra_output_latency: AtomicU32,
    latency_rule: LatencyRule,
    periods: AtomicU64,
    frames_done: AtomicU64,
    skipped: AtomicU64,
    xruns: AtomicU64,
    deadline_misses: AtomicU64,
    max_callback_ns: AtomicU64,
    max_wake_late_ns: AtomicU64,
    unwritten: AtomicU64,
    non_finite: AtomicU64,
    peak_bits: AtomicU32,
    load_bits: AtomicU32,
    pub(crate) events: Arc<EventHub>,
    parked: Mutex<Option<Box<RtState>>>,
    device_thread: Mutex<Option<Thread>>,
}

impl StreamShared {
    pub(crate) fn new(
        setup: StreamSetup,
        state: RtState,
        events: Arc<EventHub>,
        extra_latency: (u32, u32),
        latency_rule: LatencyRule,
    ) -> Self {
        Self {
            setup,
            stop: AtomicBool::new(false),
            running: AtomicBool::new(false),
            promoted: AtomicBool::new(false),
            invalidated: AtomicBool::new(false),
            pending_xruns: AtomicU32::new(0),
            stall_until_ns: AtomicU64::new(0),
            speed_bits: AtomicU64::new(1.0f64.to_bits()),
            credits: AtomicU64::new(0),
            extra_input_latency: AtomicU32::new(extra_latency.0),
            extra_output_latency: AtomicU32::new(extra_latency.1),
            latency_rule,
            periods: AtomicU64::new(0),
            frames_done: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            xruns: AtomicU64::new(0),
            deadline_misses: AtomicU64::new(0),
            max_callback_ns: AtomicU64::new(0),
            max_wake_late_ns: AtomicU64::new(0),
            unwritten: AtomicU64::new(0),
            non_finite: AtomicU64::new(0),
            peak_bits: AtomicU32::new(0),
            load_bits: AtomicU32::new(0),
            events,
            parked: Mutex::new(Some(Box::new(state))),
            device_thread: Mutex::new(None),
        }
    }

    fn should_exit(&self) -> bool {
        self.stop.load(Ordering::Acquire) || self.invalidated.load(Ordering::Acquire)
    }

    fn speed(&self) -> f64 {
        f64::from_bits(self.speed_bits.load(Ordering::Acquire))
    }

    fn nominal_period_ns(&self) -> f64 {
        f64::from(self.setup.frames) * 1e9 / f64::from(self.setup.sample_rate)
    }

    fn take_pending_xrun(&self) -> bool {
        self.pending_xruns
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .is_ok()
    }

    fn take_credit(&self) -> bool {
        self.credits
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .is_ok()
    }

    fn wake_device_thread(&self) {
        if let Some(thread) = lock(&self.device_thread).as_ref() {
            thread.unpark();
        }
    }

    /// Records an xrun: `periods` periods were lost (both directions) or, with `periods == 0`,
    /// the callback missed its deadline (output underrun, or input overrun on input-only streams).
    fn record_xrun(&self, periods: u64) {
        let (input, output) = if periods > 0 {
            self.skipped.fetch_add(periods, Ordering::Relaxed);
            (self.setup.has_input, self.setup.has_output)
        } else {
            self.deadline_misses.fetch_add(1, Ordering::Relaxed);
            if self.setup.has_output {
                (false, true)
            } else {
                (self.setup.has_input, false)
            }
        };
        self.xruns.fetch_add(1, Ordering::Relaxed);
        self.events.rt_xrun(input, output);
    }

    fn record_period(&self, outcome: &PeriodOutcome, callback_ns: u64, period_ns: f64, alpha: f64) {
        self.periods.fetch_add(1, Ordering::Relaxed);
        self.frames_done
            .fetch_add(u64::from(self.setup.frames), Ordering::Relaxed);
        if outcome.unwritten > 0 {
            self.unwritten
                .fetch_add(outcome.unwritten, Ordering::Relaxed);
        }
        if outcome.non_finite > 0 {
            self.non_finite
                .fetch_add(outcome.non_finite, Ordering::Relaxed);
        }
        // Non-negative IEEE floats order like their bit patterns, so `fetch_max` on the bits is
        // a float max.
        self.peak_bits
            .fetch_max(outcome.peak.to_bits(), Ordering::Relaxed);
        self.max_callback_ns
            .fetch_max(callback_ns, Ordering::Relaxed);
        // Single writer: plain load/store is enough.
        let previous = f64::from(f32::from_bits(self.load_bits.load(Ordering::Relaxed)));
        let instant = callback_ns as f64 / period_ns;
        let smoothed = previous + alpha * (instant - previous);
        self.load_bits
            .store(narrow(smoothed).to_bits(), Ordering::Relaxed);
    }

    pub(crate) fn stats(&self) -> StreamStats {
        StreamStats {
            periods: self.periods.load(Ordering::Acquire),
            frames: self.frames_done.load(Ordering::Acquire),
            skipped_periods: self.skipped.load(Ordering::Acquire),
            xruns: self.xruns.load(Ordering::Acquire),
            deadline_misses: self.deadline_misses.load(Ordering::Acquire),
            max_callback_ns: self.max_callback_ns.load(Ordering::Acquire),
            max_wake_late_ns: self.max_wake_late_ns.load(Ordering::Acquire),
            unwritten_samples: self.unwritten.load(Ordering::Acquire),
            non_finite_samples: self.non_finite.load(Ordering::Acquire),
            output_peak: f32::from_bits(self.peak_bits.load(Ordering::Acquire)),
            dsp_load: f32::from_bits(self.load_bits.load(Ordering::Acquire)),
        }
    }

    /// Marks the stream unusable, posts `event` and lets the device thread exit.
    pub(crate) fn invalidate(&self, event: StreamEvent) {
        self.invalidated.store(true, Ordering::Release);
        self.events.post(event);
        self.wake_device_thread();
    }
}

/// `f64` → `f32` for meter values (always small and finite).
#[allow(clippy::cast_possible_truncation)]
fn narrow(value: f64) -> f32 {
    value as f32
}

/// Nanoseconds as an integer (saturating; negative values become 0).
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn to_ns(value: f64) -> u64 {
    value as u64
}

/// One-pole coefficient for a period of `period_ns`.
fn load_alpha(period_ns: f64) -> f64 {
    1.0 - (-(period_ns * 1e-9) / LOAD_TIME_CONSTANT_S).exp()
}

/// A stream on a simulated device ([`NullBackend`](crate::NullBackend),
/// [`FakeBackend`](crate::FakeBackend)). Dropping it stops the device and joins its threads.
pub struct SimStream {
    info: StreamInfo,
    shared: Arc<StreamShared>,
    thread: Option<JoinHandle<()>>,
    _events: EventDispatcher,
}

impl SimStream {
    pub(crate) fn new(
        info: StreamInfo,
        shared: Arc<StreamShared>,
        events: EventDispatcher,
    ) -> Self {
        Self {
            info,
            shared,
            thread: None,
            _events: events,
        }
    }

    /// Handle for statistics, capture and fault injection; stays valid after the stream is dropped.
    pub fn handle(&self) -> SimStreamHandle {
        SimStreamHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Counters since the stream was opened.
    pub fn stats(&self) -> StreamStats {
        self.shared.stats()
    }

    fn join_thread(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        *lock(&self.shared.device_thread) = None;
        self.shared.running.store(false, Ordering::Release);
        if lock(&self.shared.parked).is_none() {
            // The device thread died without returning its state (cannot happen unless the loop
            // itself panicked); the stream cannot run again.
            self.shared.invalidated.store(true, Ordering::Release);
        }
    }
}

impl core::fmt::Debug for SimStream {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SimStream")
            .field("info", &self.info)
            .field("running", &self.is_running())
            .finish_non_exhaustive()
    }
}

impl AudioStream for SimStream {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn start(&mut self) -> Result<(), AudioIoError> {
        if self.thread.is_some() && self.shared.running.load(Ordering::Acquire) {
            return Ok(());
        }
        self.join_thread();
        if self.shared.invalidated.load(Ordering::Acquire) {
            return Err(AudioIoError::StreamInvalidated);
        }
        let Some(mut state) = lock(&self.shared.parked).take() else {
            return Err(AudioIoError::StreamInvalidated);
        };
        if state.starts > 0 {
            state.engine.mark_discontinuity();
        }
        state.starts += 1;
        self.shared.stop.store(false, Ordering::Release);
        self.shared.running.store(true, Ordering::Release);
        let shared = Arc::clone(&self.shared);
        let spawned = thread::Builder::new()
            .name("hyperion-sim-audio".into())
            .spawn(move || device_thread(&shared, state));
        match spawned {
            Ok(handle) => {
                *lock(&self.shared.device_thread) = Some(handle.thread().clone());
                self.thread = Some(handle);
                Ok(())
            }
            Err(err) => {
                // The state moved into the failed closure and is gone.
                self.shared.running.store(false, Ordering::Release);
                self.shared.invalidated.store(true, Ordering::Release);
                Err(AudioIoError::Backend {
                    code: i64::from(err.raw_os_error().unwrap_or(-1)),
                    message: format!("cannot start the audio device thread: {err}"),
                })
            }
        }
    }

    fn stop(&mut self) -> Result<(), AudioIoError> {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.wake_device_thread();
        self.join_thread();
        self.shared.stop.store(false, Ordering::Release);
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::Acquire)
    }

    fn dsp_load(&self) -> f32 {
        f32::from_bits(self.shared.load_bits.load(Ordering::Acquire))
    }

    fn xrun_count(&self) -> Option<u64> {
        Some(self.shared.xruns.load(Ordering::Acquire))
    }

    fn refresh_info(&mut self) -> Result<(), AudioIoError> {
        let frames = self.info.buffer_frames;
        let rule = self.shared.latency_rule;
        if self.shared.setup.input_device.is_some() {
            self.info.input_latency_frames = rule.total(
                self.shared.extra_input_latency.load(Ordering::Acquire),
                frames,
            );
        }
        if self.shared.setup.output_device.is_some() {
            self.info.output_latency_frames = rule.total(
                self.shared.extra_output_latency.load(Ordering::Acquire),
                frames,
            );
        }
        Ok(())
    }
}

impl Drop for SimStream {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Cloneable handle to a simulated stream: statistics, captured output and fault injection.
///
/// Fault injection mirrors what real drivers do; events are delivered to the stream's handler on
/// its event thread.
#[derive(Clone)]
pub struct SimStreamHandle {
    pub(crate) shared: Arc<StreamShared>,
}

impl core::fmt::Debug for SimStreamHandle {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SimStreamHandle")
            .field("setup", &self.shared.setup)
            .field("running", &self.is_running())
            .finish_non_exhaustive()
    }
}

impl SimStreamHandle {
    /// Counters since the stream was opened.
    pub fn stats(&self) -> StreamStats {
        self.shared.stats()
    }

    /// `true` while the device thread runs.
    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::Acquire)
    }

    /// `true` if the device thread runs with elevated real-time scheduling (real-time
    /// pacing only, and only when the system granted it).
    pub fn is_thread_promoted(&self) -> bool {
        self.shared.promoted.load(Ordering::Acquire)
    }

    /// `true` once the stream can no longer run (device lost, format change, callback panic).
    pub fn is_invalidated(&self) -> bool {
        self.shared.invalidated.load(Ordering::Acquire)
    }

    /// Input device the stream was opened on.
    pub fn input_device(&self) -> Option<&DeviceId> {
        self.shared.setup.input_device.as_ref()
    }

    /// Output device the stream was opened on.
    pub fn output_device(&self) -> Option<&DeviceId> {
        self.shared.setup.output_device.as_ref()
    }

    /// Captured output (see [`CapturedAudio`]); `None` while the device thread runs.
    pub fn captured_output(&self) -> Option<CapturedAudio> {
        lock(&self.shared.parked)
            .as_ref()
            .map(|state| state.engine.captured())
    }

    /// Grants `periods` more periods to a [`Pacing::Manual`] stream (ignored by other pacings).
    pub fn step(&self, periods: u64) {
        self.shared.credits.fetch_add(periods, Ordering::AcqRel);
        self.shared.wake_device_thread();
    }

    /// Waits until at least `periods` callbacks have completed in total. Returns `false` on
    /// timeout or when the device thread stopped first.
    pub fn wait_for_periods(&self, periods: u64, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.shared.periods.load(Ordering::Acquire) >= periods {
                return true;
            }
            if !self.is_running() || Instant::now() >= deadline {
                return self.shared.periods.load(Ordering::Acquire) >= periods;
            }
            thread::sleep(Duration::from_micros(200));
        }
    }

    /// [`step`](Self::step) followed by [`wait_for_periods`](Self::wait_for_periods) for the
    /// granted periods.
    pub fn step_and_wait(&self, periods: u64, timeout: Duration) -> bool {
        let target = self.shared.periods.load(Ordering::Acquire) + periods;
        self.step(periods);
        self.wait_for_periods(target, timeout)
    }

    /// The device drops one period (input overrun + output underrun): the next callback sees a
    /// position jump and `discontinuity`, and an [`StreamEvent::Xrun`] is reported.
    pub fn inject_xrun(&self) {
        self.shared.pending_xruns.fetch_add(1, Ordering::AcqRel);
        self.shared.wake_device_thread();
    }

    /// The device stops calling back for `duration` while staying "running" (real-time pacing):
    /// afterwards the lost periods are skipped and reported as one xrun, like a stalled driver.
    pub fn stall(&self, duration: Duration) {
        let until = now_ns().saturating_add(u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX));
        self.shared.stall_until_ns.store(until, Ordering::Release);
    }

    /// Scales the device clock (real-time pacing): 2.0 calls back twice as often as nominal
    /// ("runaway"), 0.5 half as often.
    pub fn set_clock_speed(&self, speed: f64) {
        let speed = if speed.is_finite() && speed > 0.0 {
            speed
        } else {
            1.0
        };
        self.shared
            .speed_bits
            .store(speed.to_bits(), Ordering::Release);
    }

    /// The device disappears: [`StreamEvent::DeviceLost`], the device thread exits and the stream
    /// is invalidated.
    pub fn disconnect(&self) {
        self.shared.invalidate(StreamEvent::DeviceLost);
    }

    /// The driver switches to `sample_rate`: [`StreamEvent::SampleRateChanged`] and the stream is
    /// invalidated (it has to be reopened at the new or the old rate).
    pub fn change_sample_rate(&self, sample_rate: u32) {
        self.shared
            .invalidate(StreamEvent::SampleRateChanged { sample_rate });
    }

    /// The driver switches to `frames` per period: [`StreamEvent::BufferSizeChanged`] and the
    /// stream is invalidated.
    pub fn change_buffer_size(&self, frames: u32) {
        self.shared
            .invalidate(StreamEvent::BufferSizeChanged { frames });
    }

    /// The driver reports new stream latencies (combined with the period by the device's
    /// [`LatencyRule`](crate::LatencyRule)): [`StreamEvent::LatencyChanged`];
    /// [`AudioStream::refresh_info`] picks the values up. The stream keeps running.
    pub fn change_latency(&self, extra_input: u32, extra_output: u32) {
        self.shared
            .extra_input_latency
            .store(extra_input, Ordering::Release);
        self.shared
            .extra_output_latency
            .store(extra_output, Ordering::Release);
        self.shared.events.post(StreamEvent::LatencyChanged);
    }

    /// The driver asks for a reset ([`StreamEvent::ResetRequested`]); the stream keeps running
    /// until the host reopens it.
    pub fn request_reset(&self) {
        self.shared.events.post(StreamEvent::ResetRequested);
    }

    /// Posts an arbitrary event to the stream's handler (for example `DevicesChanged`).
    pub fn post_event(&self, event: StreamEvent) {
        self.shared.events.post(event);
    }
}

/// Body of the device thread.
fn device_thread(shared: &Arc<StreamShared>, mut state: Box<RtState>) {
    let promotion = rt_support::DeviceThread::enter(
        to_ns(shared.nominal_period_ns()),
        shared.setup.pacing == Pacing::RealTime,
    );
    shared.promoted.store(promotion.promoted, Ordering::Release);
    let waiter = Waiter::new();
    {
        let _rt = RtScope::enter();
        match shared.setup.pacing {
            Pacing::RealTime => run_realtime(shared, &mut state, &waiter),
            Pacing::FreeRun => run_free(shared, &mut state, false),
            Pacing::Manual => run_free(shared, &mut state, true),
        }
    }
    *lock(&shared.parked) = Some(state);
    shared.running.store(false, Ordering::Release);
}

/// Runs one period and books its statistics. Returns the measured duration.
fn process(
    shared: &StreamShared,
    state: &mut RtState,
    host_ns: u64,
    period_ns: f64,
    alpha: f64,
) -> u64 {
    let begin = now_ns();
    let outcome = state.engine.run(&mut *state.callback, host_ns);
    let elapsed = now_ns().saturating_sub(begin);
    shared.record_period(&outcome, elapsed, period_ns, alpha);
    if outcome.panicked {
        shared.invalidated.store(true, Ordering::Release);
        shared.events.rt_panicked();
    }
    elapsed
}

/// Sleeps (then spins for the last `spin` ns) until `target`. Returns `false` if the stream
/// should exit first.
fn wait_until(shared: &StreamShared, waiter: &Waiter, target: u64, spin: u64) -> bool {
    loop {
        if shared.should_exit() {
            return false;
        }
        let now = now_ns();
        if now >= target {
            return true;
        }
        let remaining = target - now;
        if remaining > spin {
            waiter.sleep(Duration::from_nanos((remaining - spin).min(MAX_SLEEP_NS)));
        } else {
            core::hint::spin_loop();
        }
    }
}

fn run_realtime(shared: &StreamShared, state: &mut RtState, waiter: &Waiter) {
    let frames = u64::from(state.engine.frames());
    let nominal = shared.nominal_period_ns();
    let spin = u64::try_from(shared.setup.spin.as_nanos()).unwrap_or(u64::MAX);
    let mut speed = shared.speed();
    let mut period = nominal / speed;
    let mut alpha = load_alpha(period);
    let mut base = now_ns();
    // Period index relative to `base`.
    let mut n: u64 = 0;
    loop {
        if shared.should_exit() {
            return;
        }
        let new_speed = shared.speed();
        if new_speed.to_bits() != speed.to_bits() {
            speed = new_speed;
            period = nominal / speed;
            alpha = load_alpha(period);
            base = now_ns();
            n = 0;
        }
        let stall_until = shared.stall_until_ns.load(Ordering::Acquire);
        if stall_until > now_ns() && !wait_until(shared, waiter, stall_until, 0) {
            return;
        }
        let start = base + to_ns(n as f64 * period);
        if !wait_until(shared, waiter, start, spin) {
            return;
        }
        let woke = now_ns();
        let lost = to_ns(woke.saturating_sub(start) as f64 / period);
        if lost > 0 {
            state.engine.skip(lost * frames);
            n += lost;
            shared.record_xrun(lost);
        }
        if shared.take_pending_xrun() {
            state.engine.skip(frames);
            n += 1;
            shared.record_xrun(1);
        }
        let host = base + to_ns(n as f64 * period);
        shared
            .max_wake_late_ns
            .fetch_max(woke.saturating_sub(host), Ordering::Relaxed);
        let elapsed = process(shared, state, host, period, alpha);
        let deadline = base + to_ns((n + 1) as f64 * period);
        if woke + elapsed > deadline {
            shared.record_xrun(0);
        }
        n += 1;
    }
}

fn run_free(shared: &StreamShared, state: &mut RtState, manual: bool) {
    let frames = u64::from(state.engine.frames());
    let rate = f64::from(state.engine.sample_rate());
    let period = shared.nominal_period_ns();
    let alpha = load_alpha(period);
    let origin = state.engine.position();
    let base = now_ns();
    loop {
        if manual {
            loop {
                if shared.should_exit() {
                    return;
                }
                if shared.take_credit() {
                    break;
                }
                thread::park_timeout(Duration::from_millis(2));
            }
        } else if shared.should_exit() {
            return;
        }
        if shared.take_pending_xrun() {
            state.engine.skip(frames);
            shared.record_xrun(1);
        }
        let offset = (state.engine.position() - origin) as f64 * 1e9 / rate;
        let host = base + to_ns(offset);
        process(shared, state, host, period, alpha);
        if shared.should_exit() {
            return;
        }
    }
}

/// Host clock in nanoseconds (`hyperion_rt::clock`, QPC on Windows). RT-safe.
#[inline]
fn now_ns() -> u64 {
    HostTime::now().as_nanos()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_alpha_is_time_based() {
        // 10 ms of callbacks moves the meter by the same amount at any period size.
        let small = 1.0 - (1.0 - load_alpha(1e9 * 64.0 / 48_000.0)).powf(7.5);
        let large = 1.0 - (1.0 - load_alpha(1e9 * 480.0 / 48_000.0)).powf(1.0);
        assert!((small - large).abs() < 1e-9);
        assert!(load_alpha(1e9) > 0.99);
    }

    #[test]
    fn conversions_saturate() {
        assert_eq!(to_ns(-5.0), 0);
        assert_eq!(to_ns(1.9), 1);
        assert_eq!(to_ns(f64::INFINITY), u64::MAX);
    }
}
