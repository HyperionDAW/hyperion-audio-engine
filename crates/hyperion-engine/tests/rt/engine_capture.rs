//! The shared input capture on the engine: a session attached through the handle records the
//! raw device input against the arrangement, counts the callbacks the engine skipped and comes
//! back to the control thread when detached; the audio thread neither allocates nor frees.
//! The 1.x recorder's start / stop / cancel run on
//! the engine with the same transport and monitoring results.

#![allow(clippy::unwrap_used, clippy::float_cmp, clippy::cast_precision_loss)]

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{
    AudioBuffer, BusLayout, PrepareInfo, ProcessContext, ProcessStatus, Processor, ProcessorError,
};
use hyperion_engine::engine::DEFAULT_BPM;
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::protocol::{Command, Garbage};
use hyperion_engine::record::capture::{
    CaptureError, CaptureLatency, CaptureOptions, CaptureState, MonitoringMode, TransportFacts,
    build, plan_capture,
};
use hyperion_engine::session::{
    InsertDesc, InsertId, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::{PlayState, TransportCommand};
use hyperion_engine::{Engine, EngineConfig, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;

const BLOCK: u32 = 512;

#[test]
fn a_capture_session_records_the_device_input_in_real_time() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    let tempo = engine.tempo_map().clone();
    let options = CaptureOptions {
        metronome: false,
        monitoring: MonitoringMode::Off,
        max_seconds: 4.0,
        start_beat: Some(0.0),
        ..CaptureOptions::default()
    };
    let facts = TransportFacts {
        playing: false,
        beat: 0.0,
        bpm: tempo.bpm_at_beats(0.0),
        beats_per_bar: 4,
        loop_beats: None,
    };
    let (session, plan) = plan_capture(
        &options,
        &CaptureLatency::default(),
        &facts,
        Some(2),
        |beat| tempo.beats_to_samples(beat),
    )
    .unwrap();
    assert!(plan.start_transport);
    handle.attach_capture(Arc::clone(&session)).unwrap();
    // A second session while one is attached comes back.
    let (other, _) = plan_capture(
        &options,
        &CaptureLatency::default(),
        &facts,
        Some(2),
        |beat| tempo.beats_to_samples(beat),
    )
    .unwrap();
    handle.attach_capture(other).unwrap();

    let mut input = AudioBuffer::new(2, BLOCK as usize);
    for i in 0..BLOCK as usize {
        input.channel_mut(0)[i] = 0.25;
        input.channel_mut(1)[i] = -0.25;
    }
    let mut output = AudioBuffer::new(2, BLOCK as usize);
    let time = |block: u64| StreamTime {
        sample_position: block * u64::from(BLOCK),
        host_time_ns: 0,
        discontinuity: false,
    };
    assert_rt_safe(|| {
        // Attached, the arrangement stands still: the session waits.
        engine.run_device_block(BLOCK, input.view(), output.view_mut(), time(0));
    });
    assert_eq!(session.state(), CaptureState::Waiting);
    let mut rejected = 0;
    while let Some(garbage) = handle.take_garbage() {
        rejected += usize::from(matches!(
            garbage,
            Garbage::Rejected(Command::AttachCapture(_))
        ));
    }
    assert_eq!(rejected, 1);

    handle.transport(TransportCommand::Play).unwrap();
    assert_rt_safe(|| {
        for block in 1..=20 {
            engine.run_device_block(BLOCK, input.view(), output.view_mut(), time(block));
        }
        // A callback the engine could not render is missed, not recorded.
        engine.process_dropout(output.view_mut());
        for block in 21..=30 {
            engine.run_device_block(BLOCK, input.view(), output.view_mut(), time(block));
        }
    });
    assert_eq!(session.state(), CaptureState::Recording);
    assert_eq!(session.written(), 30 * BLOCK as usize);
    assert_eq!(session.missed_blocks(), 1);

    handle.detach_capture().unwrap();
    assert_rt_safe(|| {
        engine.run_device_block(BLOCK, input.view(), output.view_mut(), time(31));
    });
    let mut returned = 0;
    while let Some(garbage) = handle.take_garbage() {
        returned += usize::from(matches!(garbage, Garbage::Capture(_)));
    }
    assert_eq!(returned, 1);
    assert_eq!(session.written(), 30 * BLOCK as usize);

    let audio = build(&session, &plan).unwrap();
    assert_eq!(audio.start_sample, Some(0));
    assert_eq!(audio.missed_blocks, 1);
    assert_eq!(audio.channels.len(), 2);
    assert!(audio.channels[0].len() > 20 * BLOCK as usize);
    assert!(audio.channels[0].iter().all(|s| *s == 0.25));
    assert!(audio.channels[1].iter().all(|s| *s == -0.25));
}

/// The probe's 1.x recorder (`start` / `finish`) on the engine:
/// attach, monitoring as planned, and the transport started with a count-in when the plan
/// says so. Returns the session and plan.
fn start_recording(
    engine: &Engine,
    handle: &mut hyperion_engine::EngineHandle,
    count_in_bars: u32,
    monitoring: MonitoringMode,
) -> (
    Arc<hyperion_engine::record::capture::CaptureSession>,
    hyperion_engine::record::capture::CapturePlan,
) {
    let tempo = engine.tempo_map().clone();
    let options = CaptureOptions {
        metronome: false,
        count_in_bars,
        monitoring,
        max_seconds: 4.0,
        start_beat: Some(0.0),
        ..CaptureOptions::default()
    };
    let facts = TransportFacts {
        playing: engine.transport().play_state() != PlayState::Stopped,
        beat: 0.0,
        bpm: tempo.bpm_at_beats(0.0),
        beats_per_bar: 4,
        loop_beats: None,
    };
    let (session, plan) = plan_capture(
        &options,
        &CaptureLatency::default(),
        &facts,
        Some(2),
        |beat| tempo.beats_to_samples(beat),
    )
    .unwrap();
    handle.attach_capture(Arc::clone(&session)).unwrap();
    handle
        .capture_monitor()
        .set(plan.monitoring, plan.monitor_gain, 0, Some(1));
    if plan.start_transport {
        handle
            .transport(TransportCommand::LocateBeats(plan.start_beat))
            .unwrap();
        handle
            .transport(TransportCommand::SetCountIn(f64::from(plan.count_in_beats)))
            .unwrap();
        handle.transport(TransportCommand::Play).unwrap();
    }
    (session, plan)
}

/// The 1.x recorder's `finish`: detach, and stop the transport the recording started.
fn finish_recording(
    handle: &mut hyperion_engine::EngineHandle,
    plan: &hyperion_engine::record::capture::CapturePlan,
) {
    handle.detach_capture().unwrap();
    if plan.start_transport {
        handle.transport(TransportCommand::Stop).unwrap();
        handle.transport(TransportCommand::SetCountIn(0.0)).unwrap();
    }
}

fn blocks(
    engine: &mut Engine,
    input: &AudioBuffer,
    output: &mut AudioBuffer,
    from: u64,
    count: u64,
) {
    for block in from..from + count {
        let time = StreamTime {
            sample_position: block * u64::from(BLOCK),
            host_time_ns: 0,
            discontinuity: false,
        };
        engine.run_device_block(BLOCK, input.view(), output.view_mut(), time);
    }
}

/// Frames of a one-bar count-in at the engine's default tempo, as the transport counts them.
#[allow(clippy::cast_possible_truncation, reason = "a count-in of frames")]
fn one_bar_count_in() -> u64 {
    (48_000.0 * 60.0 / DEFAULT_BPM * 4.0) as u64
}

fn returned_sessions(handle: &mut hyperion_engine::EngineHandle) -> usize {
    let mut returned = 0;
    while let Some(garbage) = handle.take_garbage() {
        returned += usize::from(matches!(garbage, Garbage::Capture(_)));
    }
    returned
}

/// 1.x: cancelling during the count-in gives nothing back, stops the
/// transport the recording started and ends its count-in; monitoring goes Off.
#[test]
fn cancelling_during_the_count_in_records_nothing_and_stops_the_transport() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    let mut input = AudioBuffer::new(2, BLOCK as usize);
    input.channel_mut(0).fill(0.5);
    input.channel_mut(1).fill(0.5);
    let mut output = AudioBuffer::new(2, BLOCK as usize);
    let (session, plan) = start_recording(&engine, &mut handle, 1, MonitoringMode::Auto);
    assert!(plan.start_transport);
    assert_eq!(plan.count_in_beats, 4);
    // 30 blocks of 512 frames: well inside the 92903-frame count-in.
    assert_rt_safe(|| {
        blocks(&mut engine, &input, &mut output, 0, 30);
    });
    assert_eq!(engine.transport().play_state(), PlayState::CountIn);
    assert!(engine.transport().state().count_in_remaining > 0);
    assert_eq!(session.state(), CaptureState::CountIn);
    assert_eq!(session.written(), 0);
    assert!(handle.capture_monitor().is_audible());

    finish_recording(&mut handle, &plan);
    assert_eq!(handle.capture_monitor().mode(), MonitoringMode::Off);
    blocks(&mut engine, &input, &mut output, 30, 2);
    assert_eq!(engine.transport().play_state(), PlayState::Stopped);
    assert_eq!(engine.transport().state().count_in_remaining, 0);
    assert_eq!(engine.transport().position(), 0);
    assert_eq!(returned_sessions(&mut handle), 1);
    assert_eq!(session.written(), 0);
    assert_eq!(build(&session, &plan), Err(CaptureError::NothingRecorded));
    // The monitor ramped out in the first block; the second is silent.
    assert!(output.channel(0).iter().all(|s| *s == 0.0));
    assert!(!handle.capture_monitor().is_audible());
}

/// 1.x: stopping a recording that started the
/// transport returns the take from its start beat, stops that transport and switches the
/// monitoring Off; a recording that joined a playing arrangement leaves it playing.
#[test]
fn stopping_a_recording_stops_the_transport_it_started() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    let mut input = AudioBuffer::new(2, BLOCK as usize);
    input.channel_mut(0).fill(0.5);
    input.channel_mut(1).fill(-0.5);
    let mut output = AudioBuffer::new(2, BLOCK as usize);
    let (session, plan) = start_recording(&engine, &mut handle, 1, MonitoringMode::On);
    // The count-in ends inside callback 181; 230 callbacks record about 48 more.
    blocks(&mut engine, &input, &mut output, 0, 230);
    assert_eq!(engine.transport().play_state(), PlayState::Playing);
    assert_eq!(session.state(), CaptureState::Recording);
    finish_recording(&mut handle, &plan);
    assert_eq!(handle.capture_monitor().mode(), MonitoringMode::Off);
    blocks(&mut engine, &input, &mut output, 230, 1);
    assert_eq!(engine.transport().play_state(), PlayState::Stopped);
    assert_eq!(returned_sessions(&mut handle), 1);
    let audio = build(&session, &plan).unwrap();
    assert_eq!(audio.start_sample, Some(0));
    // The callback the count-in ends in is written whole; its count-in part is dropped.
    let count_in = one_bar_count_in();
    assert_ne!(count_in % u64::from(BLOCK), 0);
    assert_eq!(
        audio.channels[0].len() as u64,
        session.written() as u64 - count_in % u64::from(BLOCK)
    );
    assert!(audio.channels[0].len() >= 20 * BLOCK as usize);
    assert!(audio.channels[0].iter().all(|s| *s == 0.5));

    // Joining a running arrangement: the transport is the user's and keeps playing.
    handle.transport(TransportCommand::Play).unwrap();
    blocks(&mut engine, &input, &mut output, 231, 4);
    let (session, plan) = start_recording(&engine, &mut handle, 1, MonitoringMode::Auto);
    assert!(!plan.start_transport);
    blocks(&mut engine, &input, &mut output, 235, 8);
    assert_eq!(session.state(), CaptureState::Recording);
    finish_recording(&mut handle, &plan);
    blocks(&mut engine, &input, &mut output, 243, 1);
    assert_eq!(engine.transport().play_state(), PlayState::Playing);
    assert_eq!(handle.capture_monitor().mode(), MonitoringMode::Off);
    assert!(build(&session, &plan).is_ok());
}

/// Delays its input by `LATENCY` frames and reports it: plug-in delay on the way into the master.
struct LatentInsert {
    ring: Vec<[f32; 2]>,
    write: usize,
}

const LATENCY: usize = 128;

impl Processor for LatentInsert {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for i in 0..ctx.main.frames() {
            for ch in 0..ctx.main.num_channels().min(2) {
                let sample = &mut ctx.main.channel_mut(ch)[i];
                *sample = core::mem::replace(&mut self.ring[self.write][ch], *sample);
            }
            self.write = (self.write + 1) % self.ring.len();
        }
        ProcessStatus::Continue
    }

    fn latency_frames(&self) -> u32 {
        u32::try_from(self.ring.len()).unwrap()
    }
}

/// 1.x: with a plug-in delaying the arrangement by 128 frames,
/// monitoring On still plays the input in the same callback at the same frame, at full level.
#[test]
fn monitoring_skips_the_plug_in_delay() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "Clicks");
    track.inserts.push(InsertDesc::new(
        InsertId(1),
        Arc::new(|| {
            Box::new(LatentInsert {
                ring: vec![[0.0; 2]; LATENCY],
                write: 0,
            })
        }),
        BusLayout::stereo_effect(),
    ));
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &desc,
            &engine.tempo_map().clone(),
            &PlanConfig::for_engine(engine.config()),
        )
        .unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    let silent = AudioBuffer::new(2, BLOCK as usize);
    let mut output = AudioBuffer::new(2, BLOCK as usize);
    blocks(&mut engine, &silent, &mut output, 0, 2);
    assert_eq!(
        handle.master_input_latency(),
        u32::try_from(LATENCY).unwrap()
    );

    handle
        .capture_monitor()
        .set(MonitoringMode::On, 1.0, 0, Some(1));
    // The gain ramp settles.
    blocks(&mut engine, &silent, &mut output, 2, 2);
    let mut impulse = AudioBuffer::new(2, BLOCK as usize);
    impulse.channel_mut(0)[37] = 1.0;
    impulse.channel_mut(1)[37] = 1.0;
    assert_rt_safe(|| {
        engine.run_device_block(
            BLOCK,
            impulse.view(),
            output.view_mut(),
            StreamTime {
                sample_position: 4 * u64::from(BLOCK),
                host_time_ns: 0,
                discontinuity: false,
            },
        );
    });
    for ch in 0..2 {
        let heard = output.channel(ch);
        let (at, top) = heard.iter().enumerate().fold((0, 0.0f32), |best, (i, s)| {
            if s.abs() > best.1 { (i, s.abs()) } else { best }
        });
        assert_eq!(at, 37, "channel {ch}: no extra delay");
        assert!((top - 1.0).abs() < 1e-6, "channel {ch}: level {top}");
    }
}

/// 1.x probe on the engine: the one-bar count-in (92903 frames at
/// the default 124 bpm) ends in the middle of a 512-frame callback; the take still starts exactly at the
/// input frame the arrangement played its start beat at (the legacy count-in ends on a
/// callback boundary, so it never had a partial callback).
#[test]
fn a_count_in_ending_inside_a_callback_keeps_the_take_aligned() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    let (session, plan) = start_recording(&engine, &mut handle, 1, MonitoringMode::Off);
    let mut input = AudioBuffer::new(2, BLOCK as usize);
    let mut output = AudioBuffer::new(2, BLOCK as usize);
    for block in 0..200u64 {
        for i in 0..BLOCK as usize {
            // The input counts stream frames.
            let frame = block as f32 * BLOCK as f32 + i as f32;
            input.channel_mut(0)[i] = frame;
            input.channel_mut(1)[i] = frame;
        }
        let time = StreamTime {
            sample_position: block * u64::from(BLOCK),
            host_time_ns: 0,
            discontinuity: false,
        };
        engine.run_device_block(BLOCK, input.view(), output.view_mut(), time);
    }
    assert_eq!(engine.transport().play_state(), PlayState::Playing);
    finish_recording(&mut handle, &plan);
    blocks(
        &mut engine,
        &AudioBuffer::new(2, BLOCK as usize),
        &mut output,
        200,
        1,
    );
    let audio = build(&session, &plan).unwrap();
    assert_eq!(audio.start_sample, Some(0));
    // Stream frame 96000 is where beat 0 played; 200 callbacks hold 102400 frames.
    let count_in = one_bar_count_in();
    assert_ne!(count_in % u64::from(BLOCK), 0);
    assert_eq!(audio.channels[0][0], count_in as f32);
    assert_eq!(audio.channels[0].len() as u64, 102_400 - count_in);
    assert_eq!(*audio.channels[1].last().unwrap(), 102_399.0);
}
