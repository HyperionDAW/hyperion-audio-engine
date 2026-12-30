//! As in 1.x: while six chord tracks play sustained pads, the audio block keeps its p99 under half
//! the
//! block budget and no block goes over the budget. 512 frames at 48 kHz: budget 10.67 ms,
//! half 5.33 ms. The callback runs under the RT guard as well.

use crate::support;

use hyperion_audio_io::StreamTime;
use hyperion_core::AudioBuffer;
use hyperion_engine::midi_clip::{MidiClipDesc, MidiNoteDesc};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, SessionCompiler};
use std::time::Duration;

const FRAMES: u32 = 512;
const RATE: f64 = 48_000.0;
const TRACKS: usize = 6;

/// Four-note pads, one chord per bar, each track on its own voicing of the same progression.
fn pad_clip(id: u64, track: u8) -> MidiClipDesc {
    // i - VI - III - VII in A minor, as in the 1.x pad project.
    let roots = [57u8, 53, 48, 55];
    let shapes: [[u8; 4]; 4] = [[0, 3, 7, 12], [0, 4, 7, 12], [0, 4, 7, 11], [0, 4, 7, 10]];
    let lift = (track % 3) * 12;
    let notes = (0..16u8)
        .flat_map(|bar| {
            let root = roots[usize::from(bar) % roots.len()];
            let shape = shapes[usize::from(bar) % shapes.len()];
            shape.into_iter().map(move |step| MidiNoteDesc {
                start_beats: f64::from(bar) * 4.0,
                length_beats: 3.9,
                key: 24 + root % 12 + lift + step,
                velocity: 90,
                ..MidiNoteDesc::default()
            })
        })
        .collect();
    MidiClipDesc {
        id,
        start_beats: 0.0,
        length_beats: 64.0,
        notes,
        ..MidiClipDesc::default()
    }
}

#[test]
#[ignore = "perf: block time while six chord tracks play pads (512 frames at 48 kHz)"]
#[allow(clippy::print_stderr, reason = "the measurement is the output")]
fn perf_six_chord_tracks_keep_the_block_under_half_its_budget() {
    use hyperion_testkit::timing::{assert_count_above, assert_percentile, measure, percentile};

    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: FRAMES,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let config = PlanConfig::for_engine(engine.config());
    let mut desc = support::session(0, TRACKS);
    let mut chord_tracks = 0;
    for (track, i) in desc
        .tracks
        .iter_mut()
        .filter(|t| !t.midi_clips.is_empty())
        .zip(0u8..)
    {
        let id = track.midi_clips[0].id;
        track.midi_clips = vec![pad_clip(id, i)];
        chord_tracks += 1;
    }
    assert_eq!(chord_tracks, TRACKS, "the project has six chord tracks");
    let plan = compiler.compile(&desc, &support::tempo(), &config).unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    handle
        .transport(TransportCommand::SetLoop {
            start_beats: 0.0,
            end_beats: 64.0,
        })
        .unwrap();
    handle
        .transport(TransportCommand::SetLoopEnabled(true))
        .unwrap();
    handle.transport(TransportCommand::Play).unwrap();

    // Like a device's audio thread (MMCSS "Pro Audio" on Windows); unpromoted if refused.
    let _promotion = hyperion_rt::thread::promote_current_thread(
        &hyperion_rt::thread::PromoteOptions::default(),
    );
    let input = AudioBuffer::new(2, FRAMES as usize);
    let mut out = AudioBuffer::new(2, FRAMES as usize);
    // Warm up: the session swap and the first voices.
    for _ in 0..50 {
        engine.run_device_block(FRAMES, input.view(), out.view_mut(), StreamTime::default());
        handle.poll();
    }
    let mut heard = false;
    let samples = measure(4_000, || {
        hyperion_testkit::rt::assert_rt_safe(|| {
            engine.run_device_block(FRAMES, input.view(), out.view_mut(), StreamTime::default());
        });
        heard |= out.channel(0).iter().any(|s| s.abs() > 1e-4);
        handle.poll();
    });
    assert!(heard, "the pads never sounded");

    let budget = Duration::from_secs_f64(f64::from(FRAMES) / RATE);
    let half = budget / 2;
    let us = |p: f64| percentile(&samples, p).map_or(0.0, |d| d.as_secs_f64() * 1e6);
    eprintln!(
        "six chord tracks, {FRAMES} frames ({} profile): p50 {:.1} us, p99 {:.1} us, max {:.1} us \
         (budget {:.0} us, half {:.0} us)",
        if cfg!(debug_assertions) {
            "dev"
        } else {
            "release"
        },
        us(50.0),
        us(99.0),
        us(100.0),
        budget.as_secs_f64() * 1e6,
        half.as_secs_f64() * 1e6,
    );
    assert_percentile(&samples, 99.0, half);
    assert_count_above(&samples, budget, 0);
}
