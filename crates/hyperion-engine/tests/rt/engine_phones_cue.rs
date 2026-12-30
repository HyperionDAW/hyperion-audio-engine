//! The Control Room's Phones cue through the engine: with a cue mix selected the Phones pair
//! plays that mix's finished block (its gain applied) instead of the master, without
//! allocating on the audio thread; with none selected it plays the master again.

#![allow(clippy::unwrap_used, clippy::float_cmp)]

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView, TimeSignature};
use hyperion_engine::clip::AudioClipParams;
use hyperion_engine::control_room::{ControlRoomConfig, MonitorRoute};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::session::{
    AudioClipDesc, CueMixDesc, CueSendDesc, MemoryClipSource, RouteDesc, SessionDesc, TrackDesc,
    TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, SessionCompiler, TempoMap};
use hyperion_testkit::rt::assert_rt_safe;

const BLOCK: u32 = 256;

fn session() -> SessionDesc {
    let mut buffer = AudioBuffer::new(2, 400_000);
    buffer.channel_mut(0).fill(0.4);
    buffer.channel_mut(1).fill(0.4);
    let source = Arc::new(MemoryClipSource::new(Arc::new(buffer), 48_000.0));
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "Vocal");
    track.audio_clips.push(AudioClipDesc {
        params: AudioClipParams {
            start_beat: 0.0,
            length_beats: 8.0,
            ..AudioClipParams::default()
        },
        source,
    });
    track.cue_sends.push(CueSendDesc {
        mix: 0,
        level: 1.0,
        pan: 0.0,
        pre_fader: true,
    });
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    // The mix is on but writes no outputs of its own: only the Phones carry it.
    desc.cue_mixes = vec![CueMixDesc {
        enabled: true,
        gain: 0.5,
        out_left: None,
        out_right: None,
        ..CueMixDesc::default()
    }];
    desc
}

fn last(buffer: &AudioBuffer, channel: usize) -> f32 {
    buffer.channel(channel)[BLOCK as usize - 1]
}

#[test]
fn the_phones_play_the_selected_cue_mix() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        max_block_frames: BLOCK,
        ..EngineConfig::default()
    });
    let tempo = TempoMap::constant(48_000.0, 120.0, TimeSignature::COMMON);
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(&session(), &tempo, &PlanConfig::for_engine(engine.config()))
        .unwrap();
    handle.send_session(&mut compiler, plan).unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let phones = MonitorRoute {
        left: Some(2),
        right: Some(3),
        enabled: true,
        ..MonitorRoute::OFF
    };
    handle.set_control_room(ControlRoomConfig {
        phones,
        phones_cue: Some(0),
        ..ControlRoomConfig::default()
    });
    assert_eq!(handle.shared().control_room.phones_cue(), Some(0));

    let mut out = AudioBuffer::new(4, BLOCK as usize);
    assert_rt_safe(|| {
        for block in 0..8u64 {
            engine.run_device_block(
                BLOCK,
                AudioView::empty(),
                out.view_mut(),
                StreamTime {
                    sample_position: block * u64::from(BLOCK),
                    ..StreamTime::default()
                },
            );
        }
    });
    // The Phones carry the mix at its gain; Main still carries the master.
    assert!((last(&out, 2) - 0.2).abs() < 1e-5, "{}", last(&out, 2));
    assert!((last(&out, 3) - 0.2).abs() < 1e-5, "{}", last(&out, 3));
    let main = last(&out, 0);
    assert!(main > 0.0 && (main - 0.2).abs() > 1e-3, "{main}");

    // No cue: the Phones play the master again.
    handle.set_control_room(ControlRoomConfig {
        phones,
        phones_cue: None,
        ..ControlRoomConfig::default()
    });
    assert_rt_safe(|| {
        engine.run_device_block(
            BLOCK,
            AudioView::empty(),
            out.view_mut(),
            StreamTime::default(),
        );
    });
    assert!((last(&out, 2) - last(&out, 0)).abs() < 1e-6);

    // The device stopped: no route reaches an output until the next block.
    handle.reset_meters();
    assert!(!handle.shared().control_room.output_device_running());
}
