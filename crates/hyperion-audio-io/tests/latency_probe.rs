//! Latency probe over the simulated loopback (`SimInput::Loopback`): the measured round trip is
//! the loopback delay to the frame, the comparison with the reported latency, the buffer sweep,
//! glitch detection and the real-time rules of the probe callback.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use hyperion_audio_io::latency::{
    LatencyProbe, ProbeError, ProbeOptions, SWEEP_SIZES, analyse, lowest_stable, matching_rule,
    run_probe, sweep,
};
use hyperion_audio_io::{AudioStream, FakeBackend, LatencyRule, Pacing, SimDevice, SimInput};
use hyperion_testkit::rt::GlobalRtWatch;

hyperion_testkit::install_rt_guard!();

const RATE: u32 = 48_000;

/// Short runs: an order-12 MLS (4095 frames) and 40 ms of search window.
fn options() -> ProbeOptions {
    ProbeOptions {
        order: 12,
        bursts: 3,
        lead_in: Duration::from_millis(20),
        max_latency: Duration::from_millis(40),
        ..ProbeOptions::default()
    }
}

fn loopback_backend(latency: u32, extra_in: u32, extra_out: u32) -> FakeBackend {
    FakeBackend::new().with_pacing(Pacing::FreeRun).with_device(
        SimDevice::new("dev", "Loopback")
            .with_extra_latency(extra_in, extra_out)
            .with_input_signal(SimInput::Loopback { latency }),
    )
}

#[test]
fn measures_the_loopback_delay_and_matches_the_report() {
    // The simulated driver reports one period plus the extra latency each way.
    let frames = 64;
    let (extra_in, extra_out) = (20, 45);
    let reported = 2 * frames + extra_in + extra_out;
    let backend = loopback_backend(reported, extra_in, extra_out);
    let report = run_probe(&backend, &backend.config("dev", RATE, frames), &options()).unwrap();

    assert_eq!(report.reported_frames(), u64::from(reported));
    assert_eq!(report.latency_frames(), Some(u64::from(reported)));
    assert_eq!(report.excess_frames(), Some(0));
    assert!(report.is_stable(), "{report:?}");
    for burst in &report.bursts {
        let peak = burst.peak.unwrap();
        assert!(!peak.inverted);
        assert!(peak.peak_to_noise_db > 30.0, "{peak:?}");
    }
}

#[test]
fn reports_latency_beyond_the_driver_report() {
    // One extra period the driver does not report.
    let frames = 128;
    let backend = loopback_backend(3 * frames, 0, 0);
    let report = run_probe(&backend, &backend.config("dev", RATE, frames), &options()).unwrap();
    assert_eq!(report.latency_frames(), Some(u64::from(3 * frames)));
    assert_eq!(report.excess_frames(), Some(i64::from(frames)));
    let ms = report.latency_ms().unwrap();
    assert!((ms - 8.0).abs() < 1e-9, "{ms}");
}

/// A device modelled on the measured WASAPI exclusive stream: the driver's stream latency is
/// one period each way, and the signal really takes `round_trip(frames)` frames.
fn wasapi_like(
    frames: u32,
    round_trip: u32,
    rule: Option<LatencyRule>,
) -> (FakeBackend, hyperion_audio_io::StreamConfig) {
    let mut device = SimDevice::new("dev", "Exclusive-like")
        .with_extra_latency(frames, frames)
        .with_input_signal(SimInput::Loopback {
            latency: round_trip,
        });
    if let Some(rule) = rule {
        device = device.with_latency_rule(rule);
    }
    let backend = FakeBackend::new()
        .with_pacing(Pacing::FreeRun)
        .with_device(device);
    let config = backend.config("dev", RATE, frames);
    (backend, config)
}

#[test]
fn the_default_rule_reports_stream_latency_plus_one_period() {
    // Pins the default: a stream latency of one period reports two periods each way.
    let frames = 128;
    let (backend, config) = wasapi_like(frames, 2 * frames, None);
    let report = run_probe(&backend, &config, &options()).unwrap();
    assert_eq!(report.info.input_latency_frames, 2 * frames);
    assert_eq!(report.info.output_latency_frames, 2 * frames);
    assert_eq!(report.reported_frames(), u64::from(4 * frames));

    let (backend, config) = wasapi_like(frames, 2 * frames, Some(LatencyRule::StreamLatencyOnly));
    let report = run_probe(&backend, &config, &options()).unwrap();
    assert_eq!(report.info.input_latency_frames, frames);
    assert_eq!(report.info.output_latency_frames, frames);
}

#[test]
fn the_probe_settles_which_rule_matches() {
    // Hardware where GetStreamLatency already holds the period (an earlier finding): the default
    // rule over-reports by one period per direction, so recordings would land two periods early.
    let converter = 37; // unreported converter delay, small and positive
    let applied = LatencyRule::default();
    let entries: Vec<_> = [64u32, 256]
        .into_iter()
        .map(|frames| {
            let (backend, config) = wasapi_like(frames, 2 * frames + converter, None);
            let report = run_probe(&backend, &config, &options()).unwrap();
            assert!(report.is_stable(), "{report:?}");
            let two_periods = 2 * i64::from(frames);
            assert_eq!(
                report.excess_frames(),
                Some(i64::from(converter) - two_periods)
            );
            assert_eq!(
                report.excess_frames_under(applied, LatencyRule::StreamLatencyPlusPeriod),
                report.excess_frames()
            );
            assert_eq!(
                report.excess_frames_under(applied, LatencyRule::StreamLatencyOnly),
                Some(i64::from(converter))
            );
            assert_eq!(
                report.matching_rule(applied),
                Some(LatencyRule::StreamLatencyOnly)
            );
            hyperion_audio_io::latency::SweepEntry {
                requested: frames,
                result: Ok(report),
            }
        })
        .collect();
    assert_eq!(
        matching_rule(&entries, applied),
        Some(LatencyRule::StreamLatencyOnly)
    );

    // Hardware where the period comes on top (the legacy assumption): the default matches, also
    // when the streams were opened with the other rule.
    let frames = 128;
    let (backend, config) = wasapi_like(
        frames,
        4 * frames + converter,
        Some(LatencyRule::StreamLatencyOnly),
    );
    let report = run_probe(&backend, &config, &options()).unwrap();
    assert_eq!(
        report.matching_rule(LatencyRule::StreamLatencyOnly),
        Some(LatencyRule::StreamLatencyPlusPeriod)
    );
    assert_eq!(
        report.excess_frames_under(
            LatencyRule::StreamLatencyOnly,
            LatencyRule::StreamLatencyPlusPeriod
        ),
        Some(i64::from(converter))
    );
}

#[test]
fn sweep_measures_every_size_and_picks_the_lowest_stable() {
    let backend = loopback_backend(700, 0, 0);
    let config = backend.config("dev", RATE, 0);
    let entries = sweep(&backend, &config, &SWEEP_SIZES, &options());
    assert_eq!(entries.len(), SWEEP_SIZES.len());
    for (entry, size) in entries.iter().zip(SWEEP_SIZES) {
        assert_eq!(entry.requested, size);
        let report = entry.result.as_ref().unwrap();
        assert_eq!(report.info.buffer_frames, size);
        assert_eq!(report.latency_frames(), Some(700));
    }
    assert_eq!(lowest_stable(&entries).unwrap().info.buffer_frames, 32);
}

#[test]
fn a_device_without_inputs_is_refused() {
    let backend = FakeBackend::new()
        .with_pacing(Pacing::FreeRun)
        .with_device(SimDevice::new("dev", "Output only").with_channels(0, 2));
    let err = run_probe(&backend, &backend.config("dev", RATE, 64), &options()).unwrap_err();
    assert_eq!(err, ProbeError::NoInput);
}

#[test]
fn silence_measures_nothing() {
    let backend = FakeBackend::new()
        .with_pacing(Pacing::FreeRun)
        .with_device(SimDevice::new("dev", "Not wired"));
    let report = run_probe(&backend, &backend.config("dev", RATE, 64), &options()).unwrap();
    assert_eq!(report.latency_frames(), None);
    assert!(!report.is_stable());
}

#[test]
fn runs_longer_than_five_seconds_are_refused() {
    let backend = loopback_backend(256, 0, 0);
    let long = ProbeOptions {
        bursts: 20,
        ..ProbeOptions::default()
    };
    let err = run_probe(&backend, &backend.config("dev", RATE, 64), &long).unwrap_err();
    assert!(matches!(err, ProbeError::InvalidOptions(_)), "{err:?}");
}

#[test]
fn an_xrun_invalidates_its_burst_and_the_callback_stays_real_time_safe() {
    let frames = 64u32;
    let backend = FakeBackend::new().with_pacing(Pacing::Manual).with_device(
        SimDevice::new("dev", "Loopback").with_input_signal(SimInput::Loopback { latency: 300 }),
    );
    let options = options();
    let (probe, capture, stimulus, plan) = LatencyProbe::new(&options, RATE).unwrap();
    let mut stream = backend
        .open(
            &backend.config("dev", RATE, frames),
            Box::new(probe),
            Box::new(|_| {}),
        )
        .unwrap();
    let handle = stream.handle();
    stream.start().unwrap();

    let periods_to = |frame: u64| frame.div_ceil(u64::from(frames));
    let timeout = Duration::from_secs(30);
    let watch = GlobalRtWatch::start();
    // Into the middle of the second burst, drop one period, then run to the end.
    let middle = plan.burst_start(1) + plan.burst_frames / 2;
    assert!(handle.step_and_wait(periods_to(middle), timeout));
    handle.inject_xrun();
    assert!(handle.step_and_wait(periods_to(plan.total_frames()) + 2, timeout));
    watch.assert_clean();
    stream.stop().unwrap();

    assert!(capture.is_complete());
    assert_eq!(capture.gap_count(), 1);
    let results = analyse(
        stimulus.samples(),
        &plan,
        &capture.samples(),
        &capture.gaps(),
    );
    assert_eq!(results[0].latency_frames(), Some(300));
    assert!(results[1].glitched);
    assert_eq!(results[1].latency_frames(), None);
    assert_eq!(results[2].latency_frames(), Some(300));
}
