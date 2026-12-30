//! Pattern voices are not leaked: `EngineHandle::active_voices`, the count
//! the audio thread publishes once per block, reads above 0 while a pattern plays and back to
//! 0 after every Stop, over several Play/Stop rounds stopped at different points (mid-note,
//! during a sustained looped sample, on a step boundary). Every block runs under the testkit
//! allocation guard.
#![allow(clippy::unwrap_used, reason = "test")]

use crate::support;

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView};
use hyperion_engine::pattern::{
    BuildOptions, LaneDesc, LaneSourceDesc, NoteDesc, PatternClipRef, PatternDesc, PatternSetDesc,
    PatternSetSnapshot, SampleData, SamplerParams,
};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::session::{RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, EngineHandle, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;

const BLOCK: u32 = 256;
const SR: f64 = 48_000.0;

fn note(id: u32, beat: f64, length: f64, midi: i32) -> NoteDesc {
    NoteDesc {
        id,
        beat,
        length,
        midi,
        ..NoteDesc::default()
    }
}

/// One pattern on an audio track: a synth lane with overlapping chords on every beat and a
/// looped, long-held sample lane (a looped voice only ends when it is released).
fn rig() -> (Engine, EngineHandle) {
    #[allow(clippy::cast_precision_loss, reason = "test signal")]
    let material: Vec<f32> = (0..20_000).map(|i| (i as f32 * 0.02).sin() * 0.5).collect();
    let data = Arc::new(SampleData::new(vec![material.clone(), material], 44_100.0));
    let mut chords = Vec::new();
    for beat in 0..4u32 {
        for (k, key) in [60, 64, 67].into_iter().enumerate() {
            let id = beat * 3 + u32::try_from(k).unwrap();
            chords.push(note(id, f64::from(beat), 1.5, key));
        }
    }
    let desc = PatternSetDesc {
        patterns: vec![PatternDesc {
            length_steps: 16,
            lanes: vec![
                LaneDesc {
                    source: LaneSourceDesc::Synth,
                    notes: chords,
                    ..LaneDesc::default()
                },
                LaneDesc {
                    source: LaneSourceDesc::Sample {
                        data,
                        params: SamplerParams {
                            loop_enabled: true,
                            loop_start: 0.2,
                            loop_end: 0.8,
                            ..SamplerParams::default()
                        },
                    },
                    notes: vec![note(100, 0.0, 3.5, 48)],
                    ..LaneDesc::default()
                },
            ],
            ..PatternDesc::default()
        }],
    };
    let set = Arc::new(PatternSetSnapshot::build(&desc, &BuildOptions::default()).0);
    let (engine, mut handle) = Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    let mut session = SessionDesc::with_master();
    session.patterns = Some(set);
    let mut track = TrackDesc::new(TrackId(1), TrackKind::Audio, "Pattern");
    track.pattern_clips.push(PatternClipRef {
        clip_id: 1,
        pattern: 0,
        start_beats: 0.0,
        length_beats: 256.0,
        source_offset_beats: 0.0,
        gain: 1.0,
        muted: false,
    });
    session.tracks.push(track);
    session
        .routes
        .push(RouteDesc::audio(TrackId(1), TrackId(0)));
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &session,
            &support::tempo(),
            &PlanConfig::for_engine(engine.config()),
        )
        .unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    (engine, handle)
}

/// Runs `blocks` blocks and returns the highest voice count the handle read after each.
fn run(engine: &mut Engine, handle: &mut EngineHandle, blocks: usize) -> u32 {
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let mut most = 0;
    for _ in 0..blocks {
        assert_rt_safe(|| {
            engine.run_device_block(
                BLOCK,
                AudioView::empty(),
                out.view_mut(),
                StreamTime::default(),
            );
        });
        handle.poll();
        most = most.max(handle.active_voices());
    }
    most
}

#[test]
fn pattern_voices_return_to_zero_after_every_stop() {
    let (mut engine, mut handle) = rig();
    assert_eq!(handle.active_voices(), 0, "before the first block");
    assert_eq!(
        run(&mut engine, &mut handle, 4),
        0,
        "stopped, nothing sounds"
    );
    // Play lengths in blocks (5.3 ms each): mid-note, inside the held loop, a whole bar,
    // across the pattern's loop point and a very short start.
    for (round, play_blocks) in [37usize, 150, 375, 900, 3].into_iter().enumerate() {
        handle.transport(TransportCommand::Play).unwrap();
        let most = run(&mut engine, &mut handle, play_blocks);
        assert!(most > 0, "round {round}: nothing sounded while playing");
        handle.transport(TransportCommand::Stop).unwrap();
        // 2 s for the release tails.
        run(&mut engine, &mut handle, 375);
        assert_eq!(
            handle.active_voices(),
            0,
            "round {round}: voices leaked after Stop (played {play_blocks} blocks)"
        );
        // And it stays at 0 (nothing restarts a voice on a stopped transport).
        assert_eq!(run(&mut engine, &mut handle, 40), 0, "round {round}");
    }
}
