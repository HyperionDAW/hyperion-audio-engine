//! 1.x ("Audio stays under half the block budget with no
//! dropout"): while Play is on and the editing tools change the project, the audio thread's block
//! time
//! keeps its p99 under half the block budget and no block goes over the budget.
//!
//! 2.0: an edit (clip envelope, automation curve, fader/pan, clip move) reaches the engine as
//! a recompiled session swapped in while it plays. The audio thread runs paced blocks of 512
//! frames at 48 kHz (budget 10.67 ms, half 5.33 ms) on its own thread under the RT guard; the
//! main thread compiles and sends an edited session every 5 ms.

use crate::support;

use hyperion_audio_io::StreamTime;
use hyperion_core::AudioBuffer;
use hyperion_engine::automation::{AutomationLane, AutomationPoint};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, SessionCompiler};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const FRAMES: u32 = 512;
const RATE: f64 = 48_000.0;
const BLOCKS: usize = 600;

#[test]
#[ignore = "perf: audio block time while edits are swapped in during playback (512 frames at 48 kHz)"]
#[allow(clippy::print_stderr, reason = "the measurement is the output")]
fn perf_the_audio_block_stays_under_half_its_budget_while_edits_play() {
    use hyperion_testkit::timing::{assert_count_above, assert_percentile, percentile};

    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: FRAMES,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let config = PlanConfig::for_engine(engine.config());
    let mut desc = support::session(8, 4);
    let plan = compiler.compile(&desc, &support::tempo(), &config).unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    handle
        .transport(TransportCommand::SetLoop {
            start_beats: 0.0,
            end_beats: 8.0,
        })
        .unwrap();
    handle
        .transport(TransportCommand::SetLoopEnabled(true))
        .unwrap();
    handle.transport(TransportCommand::Play).unwrap();

    let budget = Duration::from_secs_f64(f64::from(FRAMES) / RATE);
    let done = Arc::new(AtomicBool::new(false));
    let audio_done = Arc::clone(&done);
    let audio = std::thread::spawn(move || {
        // Like a device's audio thread (MMCSS "Pro Audio" on Windows); unpromoted if refused.
        let _promotion = hyperion_rt::thread::promote_current_thread(
            &hyperion_rt::thread::PromoteOptions::default(),
        );
        let input = AudioBuffer::new(2, FRAMES as usize);
        let mut out = AudioBuffer::new(2, FRAMES as usize);
        let mut samples = Vec::with_capacity(BLOCKS);
        let start = Instant::now();
        for b in 0..BLOCKS + 20 {
            let t = Instant::now();
            hyperion_testkit::rt::assert_rt_safe(|| {
                engine.run_device_block(
                    FRAMES,
                    input.view(),
                    out.view_mut(),
                    StreamTime::default(),
                );
            });
            if b >= 20 {
                samples.push(t.elapsed());
            }
            // Paced like a device: the next block is due one budget after this one.
            let due = start + budget * u32::try_from(b + 1).unwrap_or(u32::MAX);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
        }
        audio_done.store(true, Ordering::Release);
        (engine, samples)
    });

    // The edits: each moves a fader, a pan, an automation point and a clip, alternately.
    let mut edits = 0u32;
    while !done.load(Ordering::Acquire) {
        let n = edits as usize;
        let tracks = desc.tracks.len();
        let track = &mut desc.tracks[3 + n % (tracks - 3)];
        let step = u8::try_from(edits % 16).unwrap_or(0);
        let f = f64::from(step) / 16.0;
        let f32_step = f32::from(step) / 16.0;
        match edits % 4 {
            0 => track.volume = 0.4 + 0.5 * f32_step,
            1 => track.pan = -0.5 + f32_step,
            2 => {
                track.volume_lane = Some(AutomationLane::from_points([
                    AutomationPoint::new(0.0, 0.2),
                    AutomationPoint::new(2.0 + 4.0 * f, 1.0),
                    AutomationPoint::new(8.0, 0.5),
                ]));
            }
            _ => {
                if let Some(clip) = track.audio_clips.first_mut() {
                    clip.params.start_beat = 0.25 * f64::from(edits % 8);
                }
            }
        }
        let plan = compiler.compile(&desc, &support::tempo(), &config).unwrap();
        handle.send_session(&mut compiler, plan).unwrap();
        handle.poll();
        edits += 1;
        std::thread::sleep(Duration::from_millis(5));
    }
    let (engine, samples) = audio.join().unwrap();
    drop(engine);
    handle.collect_garbage();
    assert!(edits > 100, "only {edits} edits were swapped in");

    let half = budget / 2;
    let us = |p: f64| percentile(&samples, p).map_or(0.0, |d| d.as_secs_f64() * 1e6);
    eprintln!(
        "edits while playing ({edits} sessions swapped in), {FRAMES} frames: p50 {:.1} us, \
         p99 {:.1} us, max {:.1} us (budget {:.0} us, half {:.0} us)",
        us(50.0),
        us(99.0),
        us(100.0),
        budget.as_secs_f64() * 1e6,
        half.as_secs_f64() * 1e6,
    );
    assert_percentile(&samples, 99.0, half);
    assert_count_above(&samples, budget, 0);
}

/// 1.x ("audio stays under half the block budget with no dropout while the UI is driven"): the UI
/// thread runs 60 frames a second, each frame reading every track meter, moving faders and
/// pans live (`Command::SetTrack`), draining telemetry and garbage and painting for 8 ms (the
/// 1.x paint ceiling); every half second it seeks. Two more threads keep the CPU busy as the
/// app's render threads do. The paced audio thread keeps its p99 under half the block budget
/// and no block goes over the budget.
#[test]
#[ignore = "perf: audio block time while a UI thread drives the engine at 60 Hz (512 frames at 48 kHz)"]
#[allow(clippy::print_stderr, reason = "the measurement is the output")]
fn perf_the_audio_block_stays_under_half_its_budget_while_the_ui_is_driven() {
    use hyperion_engine::plan::TrackChange;
    use hyperion_engine::protocol::Command;
    use hyperion_testkit::timing::{assert_count_above, assert_percentile, percentile};

    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: FRAMES,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let config = PlanConfig::for_engine(engine.config());
    let desc = support::session(8, 4);
    let plan = compiler.compile(&desc, &support::tempo(), &config).unwrap();
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).unwrap();
    handle
        .transport(TransportCommand::SetLoop {
            start_beats: 0.0,
            end_beats: 8.0,
        })
        .unwrap();
    handle
        .transport(TransportCommand::SetLoopEnabled(true))
        .unwrap();
    handle.transport(TransportCommand::Play).unwrap();

    let budget = Duration::from_secs_f64(f64::from(FRAMES) / RATE);
    let done = Arc::new(AtomicBool::new(false));
    // The app's other busy threads (waveform and browser renders).
    let busy: Vec<_> = (0..2)
        .map(|_| {
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                let mut x = 1.0f64;
                while !done.load(Ordering::Relaxed) {
                    for _ in 0..10_000 {
                        x = std::hint::black_box(x.mul_add(1.000_000_1, 1e-9));
                    }
                }
                x
            })
        })
        .collect();
    let audio_done = Arc::clone(&done);
    let audio = std::thread::spawn(move || {
        let _promotion = hyperion_rt::thread::promote_current_thread(
            &hyperion_rt::thread::PromoteOptions::default(),
        );
        let input = AudioBuffer::new(2, FRAMES as usize);
        let mut out = AudioBuffer::new(2, FRAMES as usize);
        let mut samples = Vec::with_capacity(BLOCKS);
        let start = Instant::now();
        for b in 0..BLOCKS + 20 {
            let t = Instant::now();
            hyperion_testkit::rt::assert_rt_safe(|| {
                engine.run_device_block(
                    FRAMES,
                    input.view(),
                    out.view_mut(),
                    StreamTime::default(),
                );
            });
            if b >= 20 {
                samples.push(t.elapsed());
            }
            let due = start + budget * u32::try_from(b + 1).unwrap_or(u32::MAX);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
        }
        audio_done.store(true, Ordering::Release);
        (engine, samples)
    });

    let frame = Duration::from_micros(16_667);
    let paint = Duration::from_millis(8);
    let ids: Vec<_> = desc.tracks.iter().map(|t| t.id).collect();
    let (mut frames, mut changes, mut lit) = (0u32, 0u32, 0u32);
    let ui_start = Instant::now();
    while !done.load(Ordering::Acquire) {
        let started = Instant::now();
        // The mixer's meters.
        for id in &ids {
            if meters.level(*id).is_some_and(|l| l[0] > 0.0 || l[1] > 0.0) {
                lit += 1;
            }
        }
        // A fader drag and a pan knob turn on two tracks.
        let step = f32::from(u8::try_from(frames % 32).unwrap_or(0)) / 32.0;
        for (k, id) in ids.iter().skip(3).enumerate().take(2) {
            let change = if k == 0 {
                TrackChange::Volume(0.3 + 0.6 * step)
            } else {
                TrackChange::Pan(-0.8 + 1.6 * step)
            };
            if handle
                .send(Command::SetTrack { track: *id, change })
                .is_ok()
            {
                changes += 1;
            }
        }
        // A click on the ruler twice a second.
        if frames % 30 == 29 {
            let to = i64::from(frames % 7) * 12_000;
            handle.transport(TransportCommand::Locate(to)).unwrap();
        }
        handle.poll();
        handle.collect_garbage();
        // The paint.
        let mut x = 1.0f64;
        while started.elapsed() < paint {
            x = std::hint::black_box(x.mul_add(1.000_000_1, 1e-9));
        }
        frames += 1;
        let due = ui_start + frame * frames;
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    }
    let (engine, samples) = audio.join().unwrap();
    for t in busy {
        let _ = t.join();
    }
    drop(engine);
    handle.collect_garbage();
    assert!(frames > 300, "the UI drew only {frames} frames");
    assert!(changes > 600, "only {changes} live changes were sent");
    assert!(lit > 0, "the meters never moved");

    let half = budget / 2;
    let us = |p: f64| percentile(&samples, p).map_or(0.0, |d| d.as_secs_f64() * 1e6);
    eprintln!(
        "UI driven ({frames} frames, {changes} live changes), {FRAMES} frames: p50 {:.1} us, \
         p99 {:.1} us, max {:.1} us (budget {:.0} us, half {:.0} us)",
        us(50.0),
        us(99.0),
        us(100.0),
        budget.as_secs_f64() * 1e6,
        half.as_secs_f64() * 1e6,
    );
    assert_percentile(&samples, 99.0, half);
    assert_count_above(&samples, budget, 0);
}

/// 1.x ("audio block under half the budget while pads play, no dropouts"): with the
/// six-audio-track project playing, the UI thread at 60 Hz presses a chord pad every ten frames
/// and lets it go two frames before the next, the arpeggio on (each chord note a sixteenth
/// apart through the engine's delayed live queue, the rest cancelled on release), polling,
/// collecting garbage and painting for 8 ms each frame. The paced audio thread keeps its p99
/// under half the block budget and no block goes over the budget.
#[test]
#[ignore = "perf: audio block time while chord pads are pressed live with the arpeggio on (512 frames at 48 kHz)"]
#[allow(clippy::print_stderr, reason = "the measurement is the output")]
fn perf_the_audio_block_stays_under_half_its_budget_while_chord_pads_play() {
    use hyperion_core::EventBody;
    use hyperion_engine::LiveMidiEvent;
    use hyperion_engine::session::TrackId;
    use hyperion_testkit::timing::{assert_count_above, assert_percentile, percentile};

    const AUDIO_TRACKS: usize = 6;
    // support::session numbers the tracks from 10; the instrument follows the audio tracks.
    const PADS: TrackId = TrackId(10 + AUDIO_TRACKS as u64);
    // A sixteenth at 120 BPM, 48 kHz.
    const ARP_STEP: u32 = 6_000;

    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: FRAMES,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let config = PlanConfig::for_engine(engine.config());
    let desc = support::session(AUDIO_TRACKS, 1);
    assert!(desc.tracks.iter().any(|t| t.id == PADS));
    let plan = compiler.compile(&desc, &support::tempo(), &config).unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    let mut pads = handle.take_live_midi_sender().unwrap();
    handle
        .transport(TransportCommand::SetLoop {
            start_beats: 0.0,
            end_beats: 8.0,
        })
        .unwrap();
    handle
        .transport(TransportCommand::SetLoopEnabled(true))
        .unwrap();
    handle.transport(TransportCommand::Play).unwrap();

    let budget = Duration::from_secs_f64(f64::from(FRAMES) / RATE);
    let done = Arc::new(AtomicBool::new(false));
    let audio_done = Arc::clone(&done);
    let audio = std::thread::spawn(move || {
        let _promotion = hyperion_rt::thread::promote_current_thread(
            &hyperion_rt::thread::PromoteOptions::default(),
        );
        let input = AudioBuffer::new(2, FRAMES as usize);
        let mut out = AudioBuffer::new(2, FRAMES as usize);
        let mut samples = Vec::with_capacity(BLOCKS);
        let start = Instant::now();
        for b in 0..BLOCKS + 20 {
            let t = Instant::now();
            hyperion_testkit::rt::assert_rt_safe(|| {
                engine.run_device_block(
                    FRAMES,
                    input.view(),
                    out.view_mut(),
                    StreamTime::default(),
                );
            });
            if b >= 20 {
                samples.push(t.elapsed());
            }
            let due = start + budget * u32::try_from(b + 1).unwrap_or(u32::MAX);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
        }
        audio_done.store(true, Ordering::Release);
        (engine, samples)
    });

    let note = |on: bool, key: u8| LiveMidiEvent {
        track: PADS,
        port: 0,
        host_time_ns: 0,
        body: if on {
            EventBody::NoteOn {
                channel: 0,
                key,
                velocity: 0.8,
                note_id: -1,
                tuning: 0.0,
            }
        } else {
            EventBody::NoteOff {
                channel: 0,
                key,
                velocity: 0.0,
                note_id: -1,
            }
        },
    };
    // Eight pads: i, VI, III, VII and their inversions in A minor.
    let chords: [[u8; 3]; 8] = [
        [57, 60, 64],
        [53, 57, 60],
        [48, 52, 55],
        [55, 59, 62],
        [60, 64, 69],
        [57, 60, 65],
        [52, 55, 60],
        [59, 62, 67],
    ];
    let frame = Duration::from_micros(16_667);
    let paint = Duration::from_millis(8);
    let (mut frames, mut presses, mut sent) = (0u32, 0u32, 0u32);
    let mut held: Option<(u32, [u8; 3])> = None;
    let ui_start = Instant::now();
    while !done.load(Ordering::Acquire) {
        let started = Instant::now();
        if frames % 10 == 0 {
            let pad = (frames / 10) % 8;
            let chord = chords[pad as usize];
            // The arpeggio: each chord note a sixteenth after the last, held for most of it.
            for (k, key) in (0u32..).zip(chord) {
                sent += u32::from(pads.send_delayed(note(true, key), k * ARP_STEP, pad));
                sent += u32::from(pads.send_delayed(
                    note(false, key),
                    k * ARP_STEP + ARP_STEP * 3 / 4,
                    pad,
                ));
            }
            held = Some((pad, chord));
            presses += 1;
        }
        if frames % 10 == 8
            && let Some((pad, chord)) = held.take()
        {
            sent += u32::from(pads.cancel_delayed(PADS, pad));
            for key in chord {
                sent += u32::from(pads.send(note(false, key)));
            }
        }
        handle.poll();
        handle.collect_garbage();
        let mut x = 1.0f64;
        while started.elapsed() < paint {
            x = std::hint::black_box(x.mul_add(1.000_000_1, 1e-9));
        }
        frames += 1;
        let due = ui_start + frame * frames;
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    }
    let (engine, samples) = audio.join().unwrap();
    drop(engine);
    handle.collect_garbage();
    assert!(frames > 300, "the UI drew only {frames} frames");
    assert!(presses > 30, "only {presses} pads were pressed");
    assert!(sent > 200, "only {sent} pad events were queued");

    let half = budget / 2;
    let us = |p: f64| percentile(&samples, p).map_or(0.0, |d| d.as_secs_f64() * 1e6);
    eprintln!(
        "chord pads ({presses} presses, {sent} events, {frames} UI frames), {FRAMES} frames: \
         p50 {:.1} us, p99 {:.1} us, max {:.1} us (budget {:.0} us, half {:.0} us)",
        us(50.0),
        us(99.0),
        us(100.0),
        budget.as_secs_f64() * 1e6,
        half.as_secs_f64() * 1e6,
    );
    assert_percentile(&samples, 99.0, half);
    assert_count_above(&samples, budget, 0);
}
