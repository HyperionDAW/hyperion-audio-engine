//! The sound of a pattern lane card (`EngineHandle::preview_pattern_lane`): the lane's root note
//! plays on a stopped transport and the engine
//! ends it `LANE_PREVIEW_RELEASE_MS` later; a second press before then moves the release.
//! Every block runs under the testkit allocation guard.
#![allow(
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "test helpers"
)]

use crate::support;

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView, EventBody};
use hyperion_engine::engine::{LANE_PREVIEW_RELEASE_MS, LiveLaneNote};
use hyperion_engine::pattern::{
    BuildOptions, LaneDesc, LaneSourceDesc, PatternClipRef, PatternDesc, PatternSetDesc,
    PatternSetSnapshot,
};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::protocol::Command;
use hyperion_engine::session::{RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind};
use hyperion_engine::{Engine, EngineConfig, EngineHandle, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;

const BLOCK: usize = 240; // 5 ms at 48 kHz
const SR: f64 = 48_000.0;

/// A stopped engine with one pattern of one synth lane (no notes) on an audio track.
fn rig() -> (Engine, EngineHandle) {
    let desc = PatternSetDesc {
        patterns: vec![PatternDesc {
            length_steps: 16,
            lanes: vec![LaneDesc {
                source: LaneSourceDesc::Synth,
                ..LaneDesc::default()
            }],
            ..PatternDesc::default()
        }],
    };
    let set = Arc::new(PatternSetSnapshot::build(&desc, &BuildOptions::default()).0);
    let (engine, mut handle) = Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: BLOCK as u32,
        ..EngineConfig::default()
    });
    let mut session = SessionDesc::with_master();
    session.patterns = Some(set);
    let mut track = TrackDesc::new(TrackId(1), TrackKind::Audio, "Pattern");
    track.pattern_clips.push(PatternClipRef {
        clip_id: 1,
        pattern: 0,
        start_beats: 0.0,
        length_beats: 64.0,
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

/// Peak of each 5 ms block over `blocks` blocks.
fn run(engine: &mut Engine, handle: &mut EngineHandle, blocks: usize) -> Vec<f32> {
    let mut out = AudioBuffer::new(2, BLOCK);
    (0..blocks)
        .map(|_| {
            assert_rt_safe(|| {
                engine.run_device_block(
                    BLOCK as u32,
                    AudioView::empty(),
                    out.view_mut(),
                    StreamTime::default(),
                );
            });
            handle.poll();
            out.channel(0).iter().fold(0.0f32, |a, s| a.max(s.abs()))
        })
        .collect()
}

/// Block index (5 ms each) at which a preview queued before block 0 is released.
fn release_block() -> usize {
    (f64::from(LANE_PREVIEW_RELEASE_MS) * 1e-3 * SR) as usize / BLOCK
}

#[test]
fn a_lane_preview_sounds_and_ends_on_its_own() {
    let (mut engine, mut handle) = rig();
    run(&mut engine, &mut handle, 2);
    assert!(handle.preview_pattern_lane(0, 0, 60, 100));
    let peaks = run(&mut engine, &mut handle, 400); // 2 s
    let release = release_block();
    // It sounds right away, on a stopped transport, and holds until the release.
    assert!(peaks[2] > 0.01, "{:?}", &peaks[..4]);
    assert!(peaks[release - 2] > 0.01, "{}", peaks[release - 2]);
    // Then it fades out: silent long before the 2 s are over.
    let tail = peaks[300..].iter().fold(0.0f32, |a, p| a.max(*p));
    assert!(tail < 1e-4, "still sounding after 1.5 s: {tail}");

    // The same note sent without a release keeps sounding: the engine ended the preview.
    let (mut engine, mut handle) = rig();
    run(&mut engine, &mut handle, 2);
    let mut sender = handle.live_midi_sender();
    let held = LiveLaneNote {
        pattern: 0,
        lane: 0,
        body: EventBody::NoteOn {
            channel: 0,
            key: 60,
            velocity: 100.0 / 127.0,
            note_id: -1,
            tuning: 0.0,
        },
        host_time_ns: 0,
    };
    assert!(sender.send_lane(held, 0));
    let peaks = run(&mut engine, &mut handle, 400);
    assert!(
        peaks[399] > 0.01,
        "a held note died by itself: {}",
        peaks[399]
    );
}

/// A lane note let go while the project is off ends when the project comes back.
#[test]
fn a_lane_note_let_go_while_the_project_is_off_ends_on_return() {
    let (mut engine, mut handle) = rig();
    run(&mut engine, &mut handle, 2);
    let mut sender = handle.live_midi_sender();
    let note = |body: EventBody| LiveLaneNote {
        pattern: 0,
        lane: 0,
        body,
        host_time_ns: 0,
    };
    let on = EventBody::NoteOn {
        channel: 0,
        key: 60,
        velocity: 0.8,
        note_id: -1,
        tuning: 0.0,
    };
    assert!(sender.send_lane(note(on), 0));
    assert!(run(&mut engine, &mut handle, 10)[9] > 0.01);
    handle.send(Command::SetProjectActive(false)).unwrap();
    run(&mut engine, &mut handle, 4);
    let off = EventBody::NoteOff {
        channel: 0,
        key: 60,
        velocity: 0.0,
        note_id: -1,
    };
    assert!(sender.send_lane(note(off), 0));
    run(&mut engine, &mut handle, 4);
    handle.send(Command::SetProjectActive(true)).unwrap();
    let peaks = run(&mut engine, &mut handle, 400);
    let tail = peaks[300..].iter().fold(0.0f32, |a, p| a.max(*p));
    assert!(tail < 1e-4, "the note hangs: {tail}");
}

/// The same lane note pressed again as the project comes back sounds on.
#[test]
fn a_lane_note_pressed_again_on_return_is_not_ended_by_its_old_release() {
    let (mut engine, mut handle) = rig();
    run(&mut engine, &mut handle, 2);
    let mut sender = handle.live_midi_sender();
    let mut send = |on: bool| {
        let body = if on {
            EventBody::NoteOn {
                channel: 0,
                key: 60,
                velocity: 0.8,
                note_id: -1,
                tuning: 0.0,
            }
        } else {
            EventBody::NoteOff {
                channel: 0,
                key: 60,
                velocity: 0.0,
                note_id: -1,
            }
        };
        assert!(sender.send_lane(
            LiveLaneNote {
                pattern: 0,
                lane: 0,
                body,
                host_time_ns: 0,
            },
            0
        ));
    };
    send(true);
    run(&mut engine, &mut handle, 10);
    handle.send(Command::SetProjectActive(false)).unwrap();
    run(&mut engine, &mut handle, 4);
    send(false);
    run(&mut engine, &mut handle, 4);
    handle.send(Command::SetProjectActive(true)).unwrap();
    send(true);
    let peaks = run(&mut engine, &mut handle, 400);
    let tail = peaks[300..].iter().fold(0.0f32, |a, p| a.max(*p));
    assert!(tail > 0.01, "the new note was ended: {tail}");
}

#[test]
fn a_second_press_moves_the_release() {
    let (mut engine, mut handle) = rig();
    run(&mut engine, &mut handle, 2);
    let release = release_block();
    assert!(handle.preview_pattern_lane(0, 0, 60, 100));
    // Pressed again 150 ms later: the note must still sound past the first deadline.
    let first = run(&mut engine, &mut handle, 30);
    assert!(first[29] > 0.01);
    assert!(handle.preview_pattern_lane(0, 0, 60, 100));
    let peaks = run(&mut engine, &mut handle, 370);
    // 30 blocks in: the first release would have fallen at `release`, i.e. block
    // `release - 30` here; the moved one falls `release` blocks after the second press.
    assert!(
        peaks[release - 30 + 4] > 0.01,
        "released at the first deadline: {}",
        peaks[release - 30 + 4]
    );
    let tail = peaks[300..].iter().fold(0.0f32, |a, p| a.max(*p));
    assert!(tail < 1e-4, "never released: {tail}");
}

#[test]
fn a_preview_for_a_closed_project_is_refused() {
    let (_engine, mut handle) = rig();
    let mut sender = handle.live_midi_sender();
    let stale = handle.shared().project_epoch().wrapping_add(7);
    assert!(!sender.preview_lane(0, 0, 60, 0.8, stale));
    assert!(handle.preview_pattern_lane(0, 0, 60, 100));
}

/// 1.x: a rapid repeat pad hit is accepted. Two presses before one
/// block are both taken; the note sounds and the engine still ends it.
#[test]
fn two_presses_in_one_block_are_both_accepted() {
    let (mut engine, mut handle) = rig();
    run(&mut engine, &mut handle, 2);
    assert!(handle.preview_pattern_lane(0, 0, 60, 100));
    assert!(
        handle.preview_pattern_lane(0, 0, 60, 110),
        "the rapid repeat press was refused"
    );
    let peaks = run(&mut engine, &mut handle, 400);
    assert!(peaks[2] > 0.01, "{:?}", &peaks[..4]);
    let tail = peaks[300..].iter().fold(0.0f32, |a, p| a.max(*p));
    assert!(tail < 1e-4, "a repeat press left the note held: {tail}");
}
