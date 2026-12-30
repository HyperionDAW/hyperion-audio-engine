//! Lowest stable buffer tool on the fake device: every size measured, sizes the device does not
//! offer left unopened, lost periods caught, silence on the output and the real-time rules of the
//! callback.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use hyperion_audio_io::floor::{
    FLOOR_SIZES, FloorCallback, FloorError, MIN_CALLBACKS, find_floor, lowest_stable_buffer,
    measure_buffer,
};
use hyperion_audio_io::{AudioIoError, AudioStream, BufferSizes, FakeBackend, Pacing, SimDevice};
use hyperion_testkit::rt::GlobalRtWatch;

hyperion_testkit::install_rt_guard!();

const RATE: u32 = 48_000;
const RUN: Duration = Duration::from_millis(40);
const TIMEOUT: Duration = Duration::from_secs(30);

fn backend(pacing: Pacing) -> FakeBackend {
    FakeBackend::new()
        .with_pacing(pacing)
        .with_device(SimDevice::new("dev", "Interface").with_capture(1 << 16))
}

#[test]
fn every_size_runs_silent_and_the_smallest_stable_one_wins() {
    let backend = backend(Pacing::FreeRun);
    let config = backend.config("dev", RATE, 0);
    let steps = find_floor(&backend, &config, &FLOOR_SIZES, None, RUN);
    assert_eq!(steps.len(), FLOOR_SIZES.len());
    for (step, size) in steps.iter().zip(FLOOR_SIZES) {
        assert_eq!(step.requested, size);
        let report = step.result.as_ref().unwrap();
        assert_eq!(report.info.buffer_frames, size);
        assert!(report.callbacks >= MIN_CALLBACKS, "{report:?}");
        assert!(report.is_stable(), "{report:?}");
        assert!(report.run >= RUN);
    }
    assert_eq!(lowest_stable_buffer(&steps).unwrap().info.buffer_frames, 32);
    let controller = backend.controller();
    assert_eq!(controller.open_count(), 4);
    for stream in controller.streams() {
        let stats = stream.stats();
        assert!(stats.output_peak.abs() < f32::EPSILON, "{stats:?}");
        assert_eq!(stats.non_finite_samples, 0);
    }
}

#[test]
fn a_late_device_thread_is_waited_for_instead_of_judged_on_the_clock() {
    // Manual pacing: no period runs until granted, like a device thread starved on a loaded
    // machine. The periods arrive only after the run time is over; the measurement waits.
    let backend = backend(Pacing::Manual);
    let controller = backend.controller();
    let late = Duration::from_millis(100);
    let stepper = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + TIMEOUT;
        while std::time::Instant::now() < deadline {
            if let Some(stream) = controller.last_stream()
                && stream.is_running()
            {
                // The run time passes with no period at all.
                std::thread::sleep(late);
                return stream.step_and_wait(MIN_CALLBACKS, TIMEOUT);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        false
    });
    let report = measure_buffer(&backend, &backend.config("dev", RATE, 64), RUN).unwrap();
    assert!(stepper.join().unwrap(), "no stream to step");
    assert!(report.callbacks >= MIN_CALLBACKS, "{report:?}");
    assert!(report.run >= late, "{report:?}");
    assert!(report.is_stable(), "{report:?}");
}

#[test]
fn sizes_the_device_does_not_offer_are_not_opened() {
    let sizes = BufferSizes::List(vec![64, 128, 256]);
    let backend = FakeBackend::new()
        .with_pacing(Pacing::FreeRun)
        .with_device(SimDevice::new("dev", "Interface").with_buffer_sizes(sizes.clone()));
    let config = backend.config("dev", RATE, 0);
    let steps = find_floor(&backend, &config, &FLOOR_SIZES, Some(&sizes), RUN);
    let not_offered: Vec<u32> = steps
        .iter()
        .filter(|s| s.result == Err(FloorError::NotOffered))
        .map(|s| s.requested)
        .collect();
    assert_eq!(not_offered, vec![32, 96]);
    assert_eq!(backend.controller().open_count(), 2);
    assert_eq!(lowest_stable_buffer(&steps).unwrap().info.buffer_frames, 64);
}

#[test]
fn an_open_failure_is_reported_for_that_size() {
    let backend = backend(Pacing::FreeRun);
    backend
        .controller()
        .set_open_error("dev", Some(AudioIoError::DeviceBusy("dev".into())));
    let config = backend.config("dev", RATE, 0);
    let steps = find_floor(&backend, &config, &[64], None, RUN);
    assert!(matches!(steps[0].result, Err(FloorError::Io(_))));
    assert!(lowest_stable_buffer(&steps).is_none());
}

#[test]
fn lost_periods_are_counted_and_the_callback_stays_real_time_safe() {
    let backend = backend(Pacing::Manual);
    let (callback, counters) = FloorCallback::new();
    FloorCallback::set_sample_rate(&counters, RATE);
    let mut stream = backend
        .open(
            &backend.config("dev", RATE, 64),
            Box::new(callback),
            Box::new(|_| {}),
        )
        .unwrap();
    let handle = stream.handle();
    stream.start().unwrap();
    assert!(handle.step_and_wait(2, TIMEOUT));
    let watch = GlobalRtWatch::start();
    assert!(handle.step_and_wait(20, TIMEOUT));
    handle.inject_xrun();
    assert!(handle.step_and_wait(20, TIMEOUT));
    watch.assert_clean();
    stream.stop().unwrap();

    assert_eq!(counters.callbacks(), 42);
    let skipped = handle.stats().skipped_periods;
    assert!(skipped >= 1);
    assert_eq!(counters.missed_periods(), skipped);
    assert_eq!(counters.discontinuities(), 0);
    assert_eq!(stream.xrun_count(), Some(1));
}

#[test]
fn a_size_with_an_xrun_is_not_stable() {
    let backend = backend(Pacing::FreeRun);
    let controller = backend.controller();
    let injector = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + TIMEOUT;
        while std::time::Instant::now() < deadline {
            if let Some(stream) = controller.last_stream()
                && stream.stats().periods > 10
            {
                stream.inject_xrun();
                return true;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        false
    });
    let report = measure_buffer(
        &backend,
        &backend.config("dev", RATE, 64),
        Duration::from_millis(300),
    )
    .unwrap();
    assert!(injector.join().unwrap(), "no stream to disturb");
    assert!(report.missed_periods >= 1, "{report:?}");
    assert!(report.xruns.unwrap() >= 1);
    assert!(!report.is_stable());
}
