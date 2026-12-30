//! Switching between Song and Pattern mode and turning the project off and on again neither
//! allocates nor locks on the audio thread, including live MIDI dropped while the project is
//! off.

use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView, EventBody, ProcessMode};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::protocol::Command;
use hyperion_engine::session::TrackId;
use hyperion_engine::transport::{PlayMode, TransportCommand};
use hyperion_engine::{Engine, EngineConfig, LiveMidiEvent, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;

use crate::support::{self, SR};

const BLOCK: u32 = 256;

#[test]
fn play_mode_and_project_power_are_real_time_safe() {
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: BLOCK,
        mode: ProcessMode::Realtime,
        ..EngineConfig::default()
    });
    let mut live = handle.take_live_midi_sender().expect("live MIDI input");
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &support::session(2, 2),
            &support::tempo(),
            &PlanConfig::for_engine(engine.config()),
        )
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    handle
        .transport(TransportCommand::TogglePlay)
        .expect("play");
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    for round in 0..120u32 {
        match round % 40 {
            5 => handle.send(Command::SetPlayMode(PlayMode::Pattern)),
            15 => handle.send(Command::SetPlayMode(PlayMode::Song)),
            20 => handle.send(Command::SetProjectActive(false)),
            30 => handle.send(Command::SetProjectActive(true)),
            _ => Ok(()),
        }
        .expect("command");
        if round % 3 == 0 {
            let _ = live.send(LiveMidiEvent {
                track: TrackId(12),
                port: 0,
                host_time_ns: 0,
                body: EventBody::NoteOn {
                    channel: 0,
                    key: 60,
                    velocity: 0.8,
                    note_id: -1,
                    tuning: 0.0,
                },
            });
        }
        assert_rt_safe(|| {
            engine.run_device_block(
                BLOCK,
                AudioView::empty(),
                out.view_mut(),
                StreamTime::default(),
            );
        });
        handle.poll();
    }
}
