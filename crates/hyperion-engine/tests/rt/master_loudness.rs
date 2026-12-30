//! The master loudness meter of a running engine (`EngineHandle::master_loudness`): it measures
//! the master while the transport rolls, not while it stops, a reset empties the reading and
//! the meter starts over. Every block runs under the real-time guard.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::float_cmp,
    reason = "test code"
)]

use crate::support;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView, ProcessMode};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::protocol::Command;
use hyperion_engine::session::{RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{
    AuditionParams, AuditionSource, Engine, EngineConfig, EngineHandle, SessionCompiler,
};
use hyperion_testkit::rt::assert_rt_safe;
use support::{SR, clip, source, tempo};

const BLOCK: u32 = 480;
const TRACK: TrackId = TrackId(10);

fn engine() -> (Engine, EngineHandle) {
    let (engine, mut handle) = Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: BLOCK,
        mode: ProcessMode::Realtime,
        ..EngineConfig::default()
    });
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, TrackKind::Audio, "Clip");
    track
        .audio_clips
        .push(clip(0.0, 32.0, source(16 * 48_000, SR, 1)));
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    (engine, handle)
}

fn run(engine: &mut Engine, blocks: usize) {
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    for _ in 0..blocks {
        assert_rt_safe(|| {
            engine.run_device_block(
                BLOCK,
                AudioView::empty(),
                out.view_mut(),
                StreamTime::default(),
            );
        });
    }
}

#[test]
fn the_master_is_measured_while_the_transport_rolls() {
    let (mut engine, mut handle) = engine();
    let loudness = std::sync::Arc::clone(handle.master_loudness());
    // Stopped: nothing is measured.
    run(&mut engine, 20);
    let stopped = loudness.snapshot();
    assert_eq!(stopped.seconds, 0.0);
    assert_eq!(stopped.momentary, None);

    // One second of playback: every window but the short-term one is known.
    handle.transport(TransportCommand::Play).unwrap();
    run(&mut engine, 100);
    let playing = loudness.snapshot();
    assert!(
        playing.seconds > 0.9 && playing.seconds <= 1.0,
        "{}",
        playing.seconds
    );
    let momentary = playing.momentary.expect("momentary");
    assert!(momentary > -40.0 && momentary < 0.0, "{momentary}");
    assert!(playing.integrated.is_some());
    assert_eq!(playing.short_term, None);
    assert!(playing.true_peak_db.unwrap() >= playing.sample_peak_db.unwrap() - 0.01);
    assert!(playing.valid);

    // Stopped again: the reading holds.
    handle.transport(TransportCommand::Stop).unwrap();
    run(&mut engine, 20);
    assert_eq!(loudness.snapshot().seconds, playing.seconds);

    // A reset empties the reading at once; the next rolling block measures from zero.
    loudness.reset();
    assert_eq!(loudness.snapshot().integrated, None);
    handle.transport(TransportCommand::Play).unwrap();
    run(&mut engine, 10);
    let fresh = loudness.snapshot();
    assert!(
        fresh.seconds > 0.0 && fresh.seconds <= 0.1,
        "{}",
        fresh.seconds
    );
    assert_eq!(fresh.momentary, None);
}

/// The top bar's held dBFS peak clears on every start from
/// Stop and is kept on Stop, loop wraps, seeks while playing and a frozen meter; Reset still
/// clears it. The master gain makes each playback's level tell which audio the peak holds.
#[test]
fn the_play_peak_clears_on_each_start_from_stop_and_holds_otherwise() {
    let (mut engine, mut handle) = engine();
    let loudness = std::sync::Arc::clone(handle.master_loudness());
    let peak = || loudness.play_peak_db().expect("a play peak");
    run(&mut engine, 10);
    assert_eq!(loudness.play_peak_db(), None, "nothing played yet");

    handle.transport(TransportCommand::Play).unwrap();
    run(&mut engine, 50);
    let loud = peak();
    assert!(loud > -20.0 && loud < 0.0, "{loud}");
    // Stop keeps it.
    handle.transport(TransportCommand::Stop).unwrap();
    run(&mut engine, 10);
    assert_eq!(peak(), loud);

    // 12 dB quieter, then Play from Stop: the peak starts over at the quieter level, while
    // the meter's own sample peak (held since its reset) keeps the loud one.
    handle.send(Command::SetMasterGain(0.25)).unwrap();
    run(&mut engine, 5);
    handle.transport(TransportCommand::Play).unwrap();
    run(&mut engine, 50);
    let quiet = peak();
    assert!((quiet - (loud - 12.04)).abs() < 1.0, "{quiet} after {loud}");
    assert!(loudness.snapshot().sample_peak_db.unwrap() >= loud - 0.01);

    // Still quieter while playing: a seek and loop wraps keep the held peak.
    handle.send(Command::SetMasterGain(0.05)).unwrap();
    handle
        .transport(TransportCommand::Locate(4 * 48_000))
        .unwrap();
    run(&mut engine, 20);
    assert_eq!(peak(), quiet, "seek while playing");
    handle
        .transport(TransportCommand::SetLoop {
            start_beats: 0.0,
            end_beats: 1.0,
        })
        .unwrap();
    handle
        .transport(TransportCommand::SetLoopEnabled(true))
        .unwrap();
    handle
        .transport(TransportCommand::LocateBeats(0.0))
        .unwrap();
    // One beat is 50 blocks at 120 bpm: four wraps.
    run(&mut engine, 200);
    assert_eq!(peak(), quiet, "loop wraps");

    // A frozen meter keeps it through Stop and a new Play.
    loudness.set_paused(true);
    handle.transport(TransportCommand::Stop).unwrap();
    run(&mut engine, 5);
    handle.send(Command::SetMasterGain(1.0)).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    run(&mut engine, 30);
    assert_eq!(peak(), quiet, "frozen meter");
    loudness.set_paused(false);

    // Reset clears it at once; the rolling blocks after it measure the loud level again.
    loudness.reset();
    assert_eq!(loudness.play_peak_db(), None);
    run(&mut engine, 50);
    let again = peak();
    assert!((again - loud).abs() < 1.0, "{again} vs {loud}");
}

#[test]
fn the_metronome_click_is_not_measured() {
    let (mut engine, mut handle) = engine();
    // The clip track is muted out of the master: only the click is heard.
    handle
        .send(Command::SetTrack {
            track: TRACK,
            change: hyperion_engine::plan::TrackChange::Mute(true),
        })
        .unwrap();
    handle
        .send(Command::SetMetronome {
            enabled: true,
            gain: 1.0,
        })
        .unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    run(&mut engine, 100);
    let s = handle.master_loudness().snapshot();
    assert!(s.seconds > 0.9, "{}", s.seconds);
    assert_eq!(s.sample_peak_db, None);
    assert_eq!(s.momentary, None);
}

/// 1.x: the song loudness is measured on what leaves
/// the master, its gain included: half the gain reads 6.02 dB lower.
#[test]
fn the_song_loudness_is_measured_with_the_master_gain() {
    let integrated = |gain: Option<f32>| {
        let (mut engine, mut handle) = engine();
        if let Some(gain) = gain {
            handle.send(Command::SetMasterGain(gain)).unwrap();
            run(&mut engine, 2);
        }
        handle.transport(TransportCommand::Play).unwrap();
        run(&mut engine, 340);
        handle
            .master_loudness()
            .snapshot()
            .integrated
            .expect("integrated")
    };
    let full = integrated(None);
    let half = integrated(Some(0.5));
    assert!(full > -40.0 && full < 0.0, "{full}");
    assert!(((half - full) + 6.0206).abs() < 0.08, "{full} then {half}");
}

/// 1.x: a browser preview playing over the song is not
/// part of the programme loudness (integrated, short-term and momentary read as for the song
/// alone), while the master meter shows it.
#[test]
#[allow(
    clippy::cast_possible_truncation,
    reason = "a test sine computed in f64, stored as f32 samples"
)]
fn a_preview_is_metered_on_the_master_but_not_measured_as_programme() {
    let measure = |preview: bool| {
        let (mut engine, mut handle) = engine();
        if preview {
            // A 3 kHz sine at 0.9 for four seconds, longer than the run.
            let sine: Vec<f32> = (0..4 * 48_000)
                .map(|i| {
                    let t = f64::from(i) / 48_000.0;
                    (0.9 * (std::f64::consts::TAU * 3000.0 * t).sin()) as f32
                })
                .collect();
            let source = AuditionSource::new(vec![sine.clone(), sine], 48_000.0).unwrap();
            handle
                .start_audition(std::sync::Arc::new(source), &AuditionParams::default())
                .unwrap();
        }
        handle.transport(TransportCommand::Play).unwrap();
        run(&mut engine, 340);
        let peak = handle.shared().master_peak[0]
            .load(core::sync::atomic::Ordering::Relaxed)
            .max(handle.shared().master_peak[1].load(core::sync::atomic::Ordering::Relaxed));
        (handle.master_loudness().snapshot(), peak)
    };
    let (song, song_peak) = measure(false);
    let (with, with_peak) = measure(true);
    let close = |a: Option<f32>, b: Option<f32>, what: &str| {
        let (a, b) = (a.expect(what), b.expect(what));
        assert!(
            (a - b).abs() < 0.01,
            "{what}: {a} with the preview, {b} without"
        );
    };
    close(with.integrated, song.integrated, "integrated");
    close(with.short_term, song.short_term, "short-term");
    close(with.momentary, song.momentary, "momentary");
    // The song peaks at 0.4; with the 0.9 preview on top the master meter reads above 0.5.
    assert!(song_peak > 0.1 && song_peak <= 0.41, "{song_peak}");
    assert!(
        with_peak > 0.5 && with_peak > song_peak * 1.25,
        "{with_peak} vs {song_peak}"
    );
}
