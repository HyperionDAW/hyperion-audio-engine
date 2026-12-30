//! Shared input capture on the real-time side: writing a session, the session's own click and
//! monitoring neither allocate nor lock, and the take comes back shifted by the latency.

use std::sync::Arc;

use hyperion_core::AudioBuffer;
use hyperion_engine::record::capture::{
    CaptureBlock, CaptureLatency, CaptureMonitor, CaptureOptions, CaptureState, CaptureTap,
    MonitoringMode, TransportFacts, build, plan_capture,
};
use hyperion_testkit::rt::assert_rt_safe;

#[test]
fn capturing_and_monitoring_are_real_time_safe() {
    const RATE: f64 = 48_000.0;
    let latency = CaptureLatency {
        device_input: 96,
        device_output: 160,
        ..CaptureLatency::default()
    };
    let facts = TransportFacts {
        playing: false,
        beat: 0.0,
        bpm: 120.0,
        beats_per_bar: 4,
        loop_beats: None,
    };
    let options = CaptureOptions {
        max_seconds: 2.0,
        ..CaptureOptions::default()
    };
    #[allow(clippy::cast_possible_truncation, reason = "small test values")]
    let frames = |beat: f64| (beat * 24_000.0).round() as i64;
    let planned = plan_capture(&options, &latency, &facts, Some(2), frames);
    assert!(planned.is_ok());
    let Ok((session, plan)) = planned else {
        return;
    };
    // The session's own clock with its click, for the second half of the run.
    let own = plan_capture(
        &CaptureOptions {
            play_arrangement: false,
            count_in_bars: 1,
            ..options
        },
        &latency,
        &facts,
        Some(2),
        frames,
    );
    assert!(own.is_ok());
    let Ok((own_session, _)) = own else {
        return;
    };

    let monitor = Arc::new(CaptureMonitor::default());
    monitor.set(MonitoringMode::Auto, 0.5, 0, Some(1));
    monitor.set_tone(0.5);
    let mut tap = CaptureTap::new(monitor.clone());
    let mut input = AudioBuffer::new(2, 256);
    let mut output = AudioBuffer::new(2, 256);
    input.channel_mut(0).fill(0.25);
    input.channel_mut(1).fill(-0.25);

    let mut returned = Vec::with_capacity(2);
    let mut heard = 0.0f32;
    assert_rt_safe(|| {
        let _ = tap.attach(session.clone());
        for block in 0..100i64 {
            output.clear();
            tap.process(
                &input.view(),
                &mut output.view_mut(),
                &CaptureBlock {
                    playhead: block * 256,
                    rolling: block >= 10,
                    counting_in: block < 10,
                    sample_rate: RATE,
                    rendered: block != 50,
                },
            );
            heard = heard.max(output.channel(0)[255].abs());
        }
        // Handing the session back does not free it: the test still holds it.
        if let Some(done) = tap.detach() {
            returned.push(done);
        }
        let _ = tap.attach(own_session.clone());
        for _ in 0..100 {
            output.clear();
            tap.process(
                &input.view(),
                &mut output.view_mut(),
                &CaptureBlock {
                    playhead: 0,
                    rolling: false,
                    counting_in: false,
                    sample_rate: RATE,
                    rendered: true,
                },
            );
        }
        if let Some(done) = tap.detach() {
            returned.push(done);
        }
    });

    assert_eq!(returned.len(), 2);
    assert!(heard > 0.1, "the input was monitored");
    assert!(monitor.is_audible());
    // 89 rendered rolling blocks were written; one skipped block was counted.
    assert_eq!(session.state(), CaptureState::Recording);
    assert_eq!(session.written(), 89 * 256);
    assert_eq!(session.missed_blocks(), 1);
    let audio = build(&session, &plan).unwrap_or_default();
    assert_eq!(audio.channels.len(), 2);
    // The plan starts at frame 0 but the arrangement first rolled at 2560: the front is
    // padded, and the 256 frames of latency are dropped from the stream.
    assert_eq!(audio.start_sample, Some(0));
    assert_eq!(audio.channels[0].len(), 89 * 256 + 2560 - 256);
    assert!(audio.channels[0][..2304].iter().all(|s| s.abs() < 1e-9));
    assert!(
        audio.channels[0][2304..]
            .iter()
            .all(|s| (s - 0.25).abs() < 1e-9)
    );
    assert!(
        audio.channels[1][2304..]
            .iter()
            .all(|s| (s + 0.25).abs() < 1e-9)
    );
    // The own clock: 100 blocks are inside the one bar count-in (96000 frames).
    assert_eq!(own_session.state(), CaptureState::CountIn);
    assert_eq!(own_session.written(), 25_600);
}
