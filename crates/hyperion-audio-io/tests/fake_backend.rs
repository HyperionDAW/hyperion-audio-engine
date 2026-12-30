//! Fake backend fault injection on threaded streams.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use hyperion_audio_io::{
    AudioIo, AudioIoError, AudioStream, BackendKind, CallbackFn, FakeBackend, Pacing, SimDevice,
    SimInput, SimStream, StreamEvent, StreamEventHandler,
};
use hyperion_testkit::timing;

/// Liveness bound of the waits (not a timing requirement; a loaded machine must not trip it).
const TIMEOUT: Duration = Duration::from_secs(30);

fn events() -> (StreamEventHandler, mpsc::Receiver<StreamEvent>) {
    let (tx, rx) = mpsc::channel();
    (
        Box::new(move |event| {
            let _ = tx.send(event);
        }),
        rx,
    )
}

/// Waits for `wanted`, skipping other events.
fn expect_event(rx: &mpsc::Receiver<StreamEvent>, wanted: &StreamEvent) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(event) if event == *wanted => return,
            Ok(_) => {}
            Err(err) => panic!("no {wanted:?}: {err}"),
        }
    }
}

fn wait_stopped(stream: &SimStream) {
    timing::assert_eventually("stream stopped", || !stream.is_running());
}

#[derive(Default)]
struct Positions {
    last: AtomicU64,
    discontinuities: AtomicU64,
}

fn manual_backend() -> FakeBackend {
    FakeBackend::new()
        .with_pacing(Pacing::Manual)
        .with_device(SimDevice::new("dev", "Fake Device").with_capture(4096))
}

fn open_tracking(
    backend: &FakeBackend,
    frames: u32,
) -> (SimStream, Arc<Positions>, mpsc::Receiver<StreamEvent>) {
    let positions = Arc::new(Positions::default());
    let seen = Arc::clone(&positions);
    let (handler, rx) = events();
    let stream = backend
        .open(
            &backend.config("dev", 48_000, frames),
            Box::new(CallbackFn(move |io: &mut AudioIo<'_>| {
                seen.last.store(io.time.sample_position, Ordering::SeqCst);
                if io.time.discontinuity {
                    seen.discontinuities.fetch_add(1, Ordering::SeqCst);
                }
                io.output.fill(0.25);
            })),
            handler,
        )
        .unwrap();
    (stream, positions, rx)
}

#[test]
fn manual_stepping_and_capture() {
    let backend = manual_backend();
    let (mut stream, positions, _rx) = open_tracking(&backend, 64);
    let handle = stream.handle();
    stream.start().unwrap();
    assert!(handle.step_and_wait(10, TIMEOUT));
    assert_eq!(positions.last.load(Ordering::SeqCst), 9 * 64);
    // No credit, no callbacks.
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(handle.stats().periods, 10);
    assert!(
        handle.captured_output().is_none(),
        "capture is only readable while stopped"
    );
    stream.stop().unwrap();
    let captured = handle.captured_output().unwrap();
    assert_eq!(captured.frames(), 640);
    assert!(
        captured
            .channel(1)
            .iter()
            .all(|s| (*s - 0.25).abs() < f32::EPSILON)
    );
}

#[test]
fn injected_xrun_skips_a_period() {
    let backend = manual_backend();
    let (mut stream, positions, rx) = open_tracking(&backend, 64);
    let handle = stream.handle();
    stream.start().unwrap();
    assert!(handle.step_and_wait(2, TIMEOUT));
    handle.inject_xrun();
    assert!(handle.step_and_wait(1, TIMEOUT));
    expect_event(
        &rx,
        &StreamEvent::Xrun {
            input: true,
            output: true,
        },
    );
    assert_eq!(positions.last.load(Ordering::SeqCst), 3 * 64);
    assert_eq!(positions.discontinuities.load(Ordering::SeqCst), 1);
    assert_eq!(stream.xrun_count(), Some(1));
    stream.stop().unwrap();
    let captured = handle.captured_output().unwrap();
    // Lost period recorded as silence between played periods.
    assert!((captured.channel(0)[127] - 0.25).abs() < f32::EPSILON);
    assert!(captured.channel(0)[128..192].iter().all(|s| *s == 0.0));
    assert!((captured.channel(0)[192] - 0.25).abs() < f32::EPSILON);
    assert_eq!(handle.stats().skipped_periods, 1);
}

#[test]
fn device_removal_reports_lost_and_changed() {
    let backend = FakeBackend::new()
        .with_pacing(Pacing::Manual)
        .with_device(SimDevice::new("dev", "Fake Device"))
        .with_device(SimDevice::new("other", "Other"));
    let ctl = backend.controller();
    let (mut stream, _positions, rx) = open_tracking(&backend, 64);
    let (other_handler, other_rx) = events();
    let other = backend
        .open(
            &backend.config("other", 48_000, 64),
            Box::new(CallbackFn(|io: &mut AudioIo<'_>| io.output.clear())),
            other_handler,
        )
        .unwrap();
    stream.start().unwrap();
    assert!(stream.handle().step_and_wait(1, TIMEOUT));
    assert_eq!(ctl.streams().len(), 2);
    assert!(ctl.remove_device("dev"));
    expect_event(&rx, &StreamEvent::DeviceLost);
    expect_event(&rx, &StreamEvent::DevicesChanged);
    expect_event(&other_rx, &StreamEvent::DevicesChanged);
    wait_stopped(&stream);
    assert_eq!(stream.start(), Err(AudioIoError::StreamInvalidated));
    assert!(!other.handle().is_invalidated());
    // Plugging a device back in notifies live streams.
    ctl.add_device(SimDevice::new("dev", "Fake Device"));
    expect_event(&other_rx, &StreamEvent::DevicesChanged);
    drop(stream);
    assert_eq!(ctl.streams().len(), 1);
}

#[test]
fn driver_format_changes_invalidate() {
    let backend = manual_backend();
    let ctl = backend.controller();
    let (mut stream, _p, rx) = open_tracking(&backend, 64);
    stream.start().unwrap();
    ctl.change_sample_rate("dev", 44_100);
    expect_event(
        &rx,
        &StreamEvent::SampleRateChanged {
            sample_rate: 44_100,
        },
    );
    wait_stopped(&stream);
    assert_eq!(stream.start(), Err(AudioIoError::StreamInvalidated));
    assert_eq!(
        backend.devices_default_rate("dev"),
        Some(44_100),
        "enumeration reports the new rate"
    );

    let (mut stream, _p, rx) = open_tracking(&backend, 64);
    stream.start().unwrap();
    stream.handle().change_buffer_size(256);
    expect_event(&rx, &StreamEvent::BufferSizeChanged { frames: 256 });
    wait_stopped(&stream);
}

trait DefaultRate {
    fn devices_default_rate(&self, id: &str) -> Option<u32>;
}

impl DefaultRate for FakeBackend {
    fn devices_default_rate(&self, id: &str) -> Option<u32> {
        use hyperion_audio_io::AudioBackend;
        self.devices()
            .unwrap()
            .into_iter()
            .find(|d| d.id.0 == id)
            .map(|d| d.default_sample_rate)
    }
}

#[test]
fn latency_change_and_reset_keep_running() {
    let backend = FakeBackend::new()
        .with_kind(BackendKind::Jack)
        .with_pacing(Pacing::Manual)
        .with_device(SimDevice::new("dev", "Fake Device").with_extra_latency(10, 20));
    let (mut stream, _p, rx) = open_tracking(&backend, 64);
    let handle = stream.handle();
    assert_eq!(stream.info().output_latency_frames, 84);
    stream.start().unwrap();
    handle.change_latency(30, 40);
    expect_event(&rx, &StreamEvent::LatencyChanged);
    assert_eq!(
        stream.info().output_latency_frames,
        84,
        "snapshot until refreshed"
    );
    stream.refresh_info().unwrap();
    assert_eq!(stream.info().input_latency_frames, 94);
    assert_eq!(stream.info().output_latency_frames, 104);
    handle.request_reset();
    expect_event(&rx, &StreamEvent::ResetRequested);
    assert!(handle.step_and_wait(3, TIMEOUT));
    assert!(stream.is_running());
}

#[test]
fn stall_then_resume_skips_lost_periods() {
    let backend = FakeBackend::new().with_device(SimDevice::new("dev", "Fake Device"));
    let (mut stream, positions, rx) = open_tracking(&backend, 480);
    let handle = stream.handle();
    stream.start().unwrap();
    assert!(handle.wait_for_periods(5, TIMEOUT));
    // A 2 s stall: the checks below stay inside it even if this thread oversleeps by a second.
    let stall_started = Instant::now();
    handle.stall(Duration::from_secs(2));
    std::thread::sleep(Duration::from_millis(50));
    let during = handle.stats().periods;
    std::thread::sleep(Duration::from_millis(100));
    let after = handle.stats().periods;
    if stall_started.elapsed() < Duration::from_millis(1_900) {
        assert!(after <= during + 1, "no callbacks while stalled");
    }
    expect_event(
        &rx,
        &StreamEvent::Xrun {
            input: true,
            output: true,
        },
    );
    let resumed = handle.stats().periods;
    assert!(handle.wait_for_periods(resumed + 5, TIMEOUT));
    stream.stop().unwrap();
    let stats = handle.stats();
    // 2 s at 10 ms periods: ~200 periods lost (at least 150 allowing for scheduling).
    assert!(stats.skipped_periods >= 150, "{stats:?}");
    assert!(positions.discontinuities.load(Ordering::SeqCst) >= 1);
}

#[test]
fn clock_speed_runaway() {
    let backend = FakeBackend::new().with_device(SimDevice::new("dev", "Fake Device"));
    let (mut stream, _p, _rx) = open_tracking(&backend, 480);
    let handle = stream.handle();
    handle.set_clock_speed(4.0);
    let started = Instant::now();
    stream.start().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let wall = started.elapsed();
    stream.stop().unwrap();
    // At 4x a 10 ms period comes every 2.5 ms. A late device thread turns periods into skipped
    // ones and a sleepy test thread lengthens the run, so the device time (run + skipped) is
    // checked against the measured wall time: well above real time, never above 4x of it.
    let stats = handle.stats();
    let device = stats.periods + stats.skipped_periods;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let real = (wall.as_secs_f64() / 0.010) as u64;
    assert!(
        device >= real * 5 / 2,
        "{device} periods in {wall:?}: {stats:?}"
    );
    assert!(
        device <= real * 4 + 4,
        "{device} periods in {wall:?}: {stats:?}"
    );
}

#[test]
fn poisoned_output_counts_unwritten_samples() {
    let backend = FakeBackend::new().with_pacing(Pacing::Manual).with_device(
        SimDevice::new("dev", "Fake Device")
            .with_poisoned_output(true)
            .with_capture(64),
    );
    let (handler, _rx) = events();
    let mut stream = backend
        .open(
            &backend.config("dev", 48_000, 32),
            Box::new(CallbackFn(|io: &mut AudioIo<'_>| {
                // Forgets channel 1 and the last frame of channel 0.
                let frames = io.output.frames();
                io.output.channel_mut(0)[..frames - 1].fill(0.5);
            })),
            handler,
        )
        .unwrap();
    let handle = stream.handle();
    stream.start().unwrap();
    assert!(handle.step_and_wait(2, TIMEOUT));
    stream.stop().unwrap();
    let stats = handle.stats();
    assert_eq!(stats.unwritten_samples, 2 * 33);
    assert_eq!(stats.non_finite_samples, 0);
    assert!((stats.output_peak - 0.5).abs() < f32::EPSILON);
    let captured = handle.captured_output().unwrap();
    assert!(captured.channel(1).iter().all(|s| *s == 0.0));
}

#[test]
fn threaded_loopback_round_trip() {
    let latency = 100;
    let backend = FakeBackend::new().with_pacing(Pacing::Manual).with_device(
        SimDevice::new("dev", "Loopback").with_input_signal(SimInput::Loopback { latency }),
    );
    let found = Arc::new(AtomicU64::new(u64::MAX));
    let sink = Arc::clone(&found);
    let (handler, _rx) = events();
    let mut stream = backend
        .open(
            &backend.config("dev", 48_000, 64),
            Box::new(CallbackFn(move |io: &mut AudioIo<'_>| {
                let start = io.time.sample_position;
                for (i, sample) in io.input.channel(0).iter().enumerate() {
                    if *sample > 0.5 && sink.load(Ordering::SeqCst) == u64::MAX {
                        sink.store(start + i as u64, Ordering::SeqCst);
                    }
                }
                io.output.clear();
                if start == 0 {
                    io.output.channel_mut(0)[10] = 1.0;
                }
            })),
            handler,
        )
        .unwrap();
    let handle = stream.handle();
    stream.start().unwrap();
    assert!(handle.step_and_wait(4, TIMEOUT));
    stream.stop().unwrap();
    assert_eq!(found.load(Ordering::SeqCst), 10 + u64::from(latency));
}

#[test]
fn open_failures_are_counted() {
    let backend = manual_backend();
    let ctl = backend.controller();
    ctl.set_busy("dev", true);
    let (handler, _rx) = events();
    let err = backend
        .open(
            &backend.config("dev", 48_000, 64),
            Box::new(CallbackFn(|io: &mut AudioIo<'_>| io.output.clear())),
            handler,
        )
        .err();
    assert_eq!(err, Some(AudioIoError::DeviceBusy("dev".into())));
    assert_eq!(ctl.open_attempts(), 1);
    assert_eq!(ctl.open_count(), 0);
    assert!(ctl.last_stream().is_none());
}
