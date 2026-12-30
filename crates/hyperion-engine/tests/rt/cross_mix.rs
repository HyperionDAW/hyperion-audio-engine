//! Keys and sends between the pattern mixers and the track mixer neither allocate nor lock on
//! the audio thread: while they play, when the pattern set or the session is swapped, when the
//! mixers' values move, and when Song and Pattern mode take turns.

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView};
use hyperion_engine::console::ConsoleDesc;
use hyperion_engine::pattern::{
    BuildOptions, LaneDesc, LaneSourceDesc, MixerChannelDesc, NoteDesc, PatternClipRef,
    PatternDesc, PatternSetDesc, PatternSetSnapshot,
};
use hyperion_engine::plan::{ParallelConfig, PlanConfig};
use hyperion_engine::protocol::Command;
use hyperion_engine::session::{
    CrossKeyDesc, CrossSendDesc, KeyTarget, MixPoint, PatternChannelRef, PatternConsoleDesc,
    RouteDesc, SendPoint, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::{PlayMode, TransportCommand};
use hyperion_engine::{Engine, EngineConfig, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;

use crate::support;

const PLAIN: TrackId = TrackId(3);
const BUS: TrackId = TrackId(4);

/// Two patterns with a synth lane on channels 1 and 2 each; the notes start `shift` steps late
/// and channel 1 has the fader `volume`.
fn set(shift: u32, volume: f32) -> Arc<PatternSetSnapshot> {
    let lane = |channel: i32| LaneDesc {
        source: LaneSourceDesc::Synth,
        mixer_channel: channel,
        notes: (0..8u32)
            .map(|i| NoteDesc {
                id: i + 1,
                beat: f64::from((i * 2 + shift) % 16) / 4.0,
                length: 0.4,
                midi: 48 + 7 * channel,
                ..NoteDesc::default()
            })
            .collect(),
        ..LaneDesc::default()
    };
    let mut mixer = vec![MixerChannelDesc::default(); 4];
    mixer[1].volume = volume;
    let pattern = PatternDesc {
        length_steps: 16,
        lanes: vec![lane(1), lane(2)],
        mixer,
        ..PatternDesc::default()
    };
    let desc = PatternSetDesc {
        patterns: vec![pattern.clone(), pattern],
    };
    Arc::new(PatternSetSnapshot::build(&desc, &BuildOptions::default()).0)
}

fn keyed_console() -> ConsoleDesc {
    let mut console = ConsoleDesc::default();
    console.dynamics.comp.on = true;
    console.dynamics.comp.keyed = true;
    console.dynamics.comp.threshold_db = -30.0;
    console
}

fn channel(pattern: u16, channel: u8) -> PatternChannelRef {
    PatternChannelRef { pattern, channel }
}

/// Pattern 0 on track 1 and pattern 1 on track 2 (`hosts` lets pattern 0 play on track 5 as
/// well), keys and sends in every direction with the send level `gain`.
fn session(gain: f32, hosts: usize) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    desc.patterns = Some(set(0, 1.0));
    desc.pattern_target = Some(TrackId(1));
    for (id, pattern) in [(1, 0), (2, 1), (5, 0)].into_iter().take(1 + hosts) {
        let mut host = TrackDesc::new(TrackId(id), TrackKind::Audio, "Host");
        host.pattern_clips.push(PatternClipRef {
            clip_id: id,
            pattern,
            start_beats: 0.0,
            length_beats: 64.0,
            source_offset_beats: 0.0,
            gain: 1.0,
            muted: false,
        });
        desc.tracks.push(host);
        desc.routes.push(RouteDesc::audio(TrackId(id), TrackId(0)));
    }
    desc.tracks[2].pattern_consoles.push(PatternConsoleDesc {
        pattern: 1,
        channel: 1,
        console: keyed_console(),
        volume_gate: None,
    });
    let mut plain = TrackDesc::new(PLAIN, TrackKind::Audio, "Plain");
    plain.audio_clips.push(support::clip(
        0.0,
        64.0,
        support::source(400_000, 48_000.0, 0),
    ));
    desc.tracks.push(plain);
    let mut ducked = TrackDesc::new(BUS, TrackKind::Bus, "Bus");
    ducked.console = Some(keyed_console());
    desc.tracks.push(ducked);
    desc.routes.push(RouteDesc::audio(PLAIN, TrackId(0)));
    desc.routes.push(RouteDesc::audio(BUS, TrackId(0)));
    let console = KeyTarget::PatternConsole(channel(1, 1));
    desc.cross_keys = [
        (MixPoint::PatternChannel(channel(0, 1)), console),
        (MixPoint::Track(PLAIN), console),
        (
            MixPoint::PatternChannel(channel(0, 2)),
            KeyTarget::Track(BUS),
        ),
    ]
    .map(|(source, target)| CrossKeyDesc { source, target })
    .to_vec();
    desc.cross_sends = [
        (
            MixPoint::Track(PLAIN),
            MixPoint::PatternChannel(channel(0, 1)),
        ),
        (
            MixPoint::PatternChannel(channel(0, 1)),
            MixPoint::PatternChannel(channel(1, 2)),
        ),
        (
            MixPoint::PatternChannel(channel(1, 2)),
            MixPoint::Track(BUS),
        ),
    ]
    .map(|(source, destination)| CrossSendDesc {
        source,
        destination,
        gain,
        pan: 0.2,
        point: SendPoint::Post,
        enabled: true,
    })
    .to_vec();
    desc
}

#[test]
fn connected_mixers_never_allocate() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: 256,
        ..EngineConfig::default()
    });
    // One thread: the guard sees every node.
    let mut compiler = SessionCompiler::new();
    compiler.set_worker_pool(None, ParallelConfig::new(48_000.0));
    let config = PlanConfig::for_engine(engine.config());
    let mut send = |handle: &mut hyperion_engine::EngineHandle, desc: &SessionDesc| {
        let plan = compiler
            .compile(desc, &support::tempo(), &config)
            .expect("compile");
        handle.send_session(&mut compiler, plan).expect("send");
    };
    // Same connections with other levels, and with the pattern on one track more.
    // The last has no connection: its patterns move back into the tracks while they play.
    let mut apart = session(0.5, 1);
    apart.cross_keys.clear();
    apart.cross_sends.clear();
    let sessions = [session(0.5, 1), session(0.2, 1), session(0.5, 2), apart];
    send(&mut handle, &sessions[0]);
    let sets = [set(0, 1.0), set(1, 0.4), set(2, 1.0)];
    handle.transport(TransportCommand::Play).expect("play");
    let mut out = AudioBuffer::new(2, 1024);
    let sizes = [1u32, 7, 32, 64, 127, 256, 512, 1000, 1024];
    let mut heard = [false; 2];
    let mut pattern_mode = false;
    for round in 0..300usize {
        if round % 6 == 3 {
            let set = Arc::clone(&sets[round / 6 % sets.len()]);
            handle.send_patterns(set).expect("patterns");
        }
        if round % 40 == 20 {
            send(&mut handle, &sessions[round / 40 % sessions.len()]);
        }
        if round % 50 == 30 {
            pattern_mode = !pattern_mode;
            let mode = if pattern_mode {
                PlayMode::Pattern
            } else {
                PlayMode::Song
            };
            handle.send(Command::SetPlayMode(mode)).expect("mode");
        }
        let frames = sizes[round % sizes.len()];
        assert_rt_safe(|| {
            engine.run_device_block(
                frames,
                AudioView::empty(),
                out.view_mut(),
                StreamTime::default(),
            );
        });
        heard[usize::from(pattern_mode)] |= out
            .channel(0)
            .iter()
            .take(frames as usize)
            .any(|s| s.abs() > 1e-4);
        handle.poll();
    }
    assert_eq!(heard, [true; 2], "Song and Pattern mode play");
}
