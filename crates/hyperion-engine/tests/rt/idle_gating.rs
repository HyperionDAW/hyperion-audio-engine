//! Idle gating: a stopped, idle engine whose outputs stayed silent rests its session graph,
//! without allocating or locking, and wakes on the very block something happens.

#![allow(
    clippy::expect_used,
    clippy::float_cmp,
    reason = "test set-up; an exact zero is silence"
)]
use hyperion_audio_io::StreamTime;
use hyperion_core::{AudioBuffer, AudioView, EventBody, ProcessMode};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::protocol::Command;
use hyperion_engine::session::TrackId;
use hyperion_engine::{
    Engine, EngineConfig, EngineHandle, IDLE_AFTER_SECONDS, LiveMidiEvent, LiveMidiSender,
    SessionCompiler,
};
use hyperion_testkit::rt::assert_rt_safe;

use crate::support::{self, SR};

const BLOCK: u32 = 256;

/// The instrument track of `support::session(0, 1)`.
const INSTRUMENT: TrackId = TrackId(10);

fn engine(audio: usize, instruments: usize) -> (Engine, EngineHandle, LiveMidiSender) {
    let (engine, mut handle) = Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: BLOCK,
        mode: ProcessMode::Realtime,
        ..EngineConfig::default()
    });
    let live = handle.take_live_midi_sender().expect("live MIDI input");
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &support::session(audio, instruments),
            &support::tempo(),
            &PlanConfig::for_engine(engine.config()),
        )
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    (engine, handle, live)
}

/// One block; returns its output peak.
fn block(engine: &mut Engine, handle: &mut EngineHandle, out: &mut AudioBuffer) -> f32 {
    assert_rt_safe(|| {
        engine.run_device_block(
            BLOCK,
            AudioView::empty(),
            out.view_mut(),
            StreamTime::default(),
        );
    });
    handle.poll();
    (0..2)
        .map(|ch| out.channel(ch).iter().fold(0.0f32, |a, s| a.max(s.abs())))
        .fold(0.0, f32::max)
}

/// Blocks a little longer than the silence the engine waits for.
fn past_the_wait() -> u32 {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a few hundred blocks"
    )]
    let blocks = (IDLE_AFTER_SECONDS * SR / f64::from(BLOCK)).ceil() as u32;
    blocks + 4
}

fn note(on: bool) -> LiveMidiEvent {
    LiveMidiEvent {
        track: INSTRUMENT,
        port: 0,
        host_time_ns: 0,
        body: if on {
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
        },
    }
}

#[test]
fn a_silent_stopped_engine_rests_and_a_note_wakes_it_on_the_same_block() {
    let (mut engine, mut handle, mut live) = engine(0, 1);
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let shared = std::sync::Arc::clone(handle.shared());
    let wait = past_the_wait();
    for _ in 0..wait {
        assert_eq!(block(&mut engine, &mut handle, &mut out), 0.0);
    }
    assert!(
        shared.is_idle(),
        "stopped and silent for longer than the wait"
    );

    // A key pressed while the graph rests sounds in the block that receives it.
    assert!(live.send(note(true)), "note on");
    let peak = block(&mut engine, &mut handle, &mut out);
    assert!(peak > 0.01, "the note is heard at once: {peak}");
    assert!(!shared.is_idle());

    // A held note keeps the graph awake however long it sounds.
    for _ in 0..wait {
        assert!(block(&mut engine, &mut handle, &mut out) > 0.01);
    }
    assert!(!shared.is_idle());

    assert!(live.send(note(false)), "note off");
    for _ in 0..wait + 4 {
        block(&mut engine, &mut handle, &mut out);
    }
    assert!(
        shared.is_idle(),
        "silent again for the wait after the release"
    );
    // Resting, the outputs are exact silence, not the last (sub -100 dBFS) tail block held.
    for _ in 0..8 {
        assert_eq!(block(&mut engine, &mut handle, &mut out), 0.0);
        assert!(
            (0..out.num_channels()).all(|ch| out.channel(ch).iter().all(|s| *s == 0.0)),
            "every output sample of a resting block is zero"
        );
    }
}

#[test]
fn a_held_note_keeps_the_graph_awake_while_it_is_silent() {
    let (mut engine, mut handle, mut live) = engine(0, 1);
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let shared = std::sync::Arc::clone(handle.shared());
    let wait = past_the_wait();
    // A muted master: the held note makes no sound at the outputs (a slow attack or a gated
    // patch looks the same to the gate).
    handle.send(Command::SetMasterMute(true)).expect("mute");
    assert!(live.send(note(true)), "note on");
    for _ in 0..wait * 2 {
        assert_eq!(block(&mut engine, &mut handle, &mut out), 0.0);
    }
    assert!(!shared.is_idle(), "a held note never rests the graph");
    assert!(live.send(note(false)), "note off");
    for _ in 0..wait + 4 {
        block(&mut engine, &mut handle, &mut out);
    }
    assert!(shared.is_idle(), "released, the silent engine rests");
    // An all-notes-off clears a note whose note-off was lost.
    assert!(live.send(note(true)), "note on");
    let mut all_off = note(true);
    all_off.body = EventBody::ControlChange {
        channel: 0,
        controller: 123,
        value: 0,
    };
    for _ in 0..wait {
        block(&mut engine, &mut handle, &mut out);
    }
    assert!(!shared.is_idle());
    assert!(live.send(all_off), "all notes off");
    for _ in 0..wait + 4 {
        block(&mut engine, &mut handle, &mut out);
    }
    assert!(shared.is_idle(), "all notes off ends the hold");
}

#[test]
fn a_lost_note_off_is_forgotten_by_a_panic_or_an_input_change() {
    let (mut engine, mut handle, mut live) = engine(0, 1);
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let shared = std::sync::Arc::clone(handle.shared());
    let wait = past_the_wait();
    handle.send(Command::SetMasterMute(true)).expect("mute");
    let mut rest = |engine: &mut Engine, handle: &mut EngineHandle| {
        for _ in 0..wait + 4 {
            block(engine, handle, &mut out);
        }
    };
    // The MIDI input set changed (a device unplugged mid-note): the note is forgotten.
    assert!(live.send(note(true)), "note on");
    rest(&mut engine, &mut handle);
    assert!(!shared.is_idle(), "held");
    shared.forget_held_notes();
    rest(&mut engine, &mut handle);
    assert!(shared.is_idle(), "forgotten after an input change");
    // A Stop while stopped (the panic gesture) does the same.
    assert!(live.send(note(true)), "note on");
    rest(&mut engine, &mut handle);
    assert!(!shared.is_idle(), "held");
    handle
        .transport(hyperion_engine::transport::TransportCommand::Stop)
        .expect("stop");
    rest(&mut engine, &mut handle);
    assert!(shared.is_idle(), "forgotten after a Stop while stopped");
}

/// The epoch guard of 1.x: a checked note of a
/// project that was closed never reaches the track that reuses its id, is never held, and
/// pending delayed notes and held notes go with the old project. Matches HyperION 1.x
/// behaviour, plus the race where the project changes between the send and the audio thread
/// taking the note.
#[test]
fn a_checked_note_of_a_closed_project_never_reaches_a_track_that_reuses_its_id() {
    let (mut engine, mut handle, mut live) = engine(0, 1);
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let shared = std::sync::Arc::clone(handle.shared());
    let wait = past_the_wait();
    let rest = |engine: &mut Engine, handle: &mut EngineHandle, out: &mut AudioBuffer| {
        for _ in 0..wait + 4 {
            block(engine, handle, out);
        }
    };

    // The open project's epoch: a checked note plays like any live note.
    let first = shared.project_epoch();
    assert_eq!(first, 1, "the first project's epoch");
    assert!(live.send_checked(note(true), first), "accepted");
    assert!(block(&mut engine, &mut handle, &mut out) > 0.01, "heard");
    assert!(live.send_checked(note(false), first), "accepted");
    rest(&mut engine, &mut handle, &mut out);
    assert!(shared.is_idle(), "released and silent");

    // The project is closed; the same track id lives on (a new project reusing it).
    let second = shared.begin_project();
    assert_eq!(second, 2);
    assert_eq!(shared.project_epoch(), second);
    assert!(
        !live.send_checked(note(true), first),
        "a stale note is refused"
    );
    // The sender tells a refusal for the closed project from a full queue.
    assert!(!live.is_current(first) && live.is_current(second) && live.is_current(0));
    for _ in 0..8 {
        assert_eq!(block(&mut engine, &mut handle, &mut out), 0.0);
    }
    assert!(shared.is_idle(), "a refused note wakes nothing");

    // Queued under the open project, taken by the audio thread after it closed: dropped.
    assert!(live.send_checked(note(true), second), "queued");
    let third = shared.begin_project();
    for _ in 0..8 {
        assert_eq!(block(&mut engine, &mut handle, &mut out), 0.0);
    }
    assert!(shared.is_idle(), "a dropped note is not held");

    // A delayed note pending when the project closes never sounds.
    assert!(
        live.send_delayed_checked(note(true), BLOCK * 4, 7, third),
        "queued ahead"
    );
    assert_eq!(
        block(&mut engine, &mut handle, &mut out),
        0.0,
        "not due yet"
    );
    let fourth = shared.begin_project();
    for _ in 0..8 {
        assert_eq!(block(&mut engine, &mut handle, &mut out), 0.0);
    }

    // A note held when the project closes no longer keeps the graph awake.
    handle.send(Command::SetMasterMute(true)).expect("mute");
    assert!(live.send_checked(note(true), fourth), "held");
    rest(&mut engine, &mut handle, &mut out);
    assert!(!shared.is_idle(), "held");
    shared.begin_project();
    rest(&mut engine, &mut handle, &mut out);
    assert!(
        shared.is_idle(),
        "the closed project's held note is forgotten"
    );

    // Epoch 0 is not checked: the plain path keeps working across projects.
    handle.send(Command::SetMasterMute(false)).expect("unmute");
    assert!(live.send_checked(note(true), 0), "unchecked");
    assert!(block(&mut engine, &mut handle, &mut out) > 0.01, "heard");
}

#[test]
fn a_command_or_a_wake_request_runs_the_graph_on_the_next_block() {
    let (mut engine, mut handle, _live) = engine(0, 1);
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let shared = std::sync::Arc::clone(handle.shared());
    let wait = past_the_wait();
    for _ in 0..wait {
        block(&mut engine, &mut handle, &mut out);
    }
    assert!(shared.is_idle());
    handle.send(Command::SetMasterGain(0.5)).expect("gain");
    block(&mut engine, &mut handle, &mut out);
    assert!(!shared.is_idle(), "a command wakes the graph for its block");
    for _ in 0..wait {
        block(&mut engine, &mut handle, &mut out);
    }
    assert!(shared.is_idle());
    // A plug-in editor moved a parameter: the host asks for one pass.
    shared.wake();
    block(&mut engine, &mut handle, &mut out);
    assert!(!shared.is_idle(), "a wake request runs the graph once");
}

/// A hosted plug-in's host edit flag (`SessionDesc::host_edit_wakes`, raised by a parameter
/// set while the engine rests) runs the resting graph on the next block, real-time safe,
/// clears the flag, and only nudges: the graph rests again after the short hold, not after
/// the full wait.
#[test]
fn a_host_edit_flag_nudges_a_resting_engine_on_the_next_block() {
    use hyperion_engine::engine::{IDLE_NUDGE_SECONDS, wake_source};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: BLOCK,
        mode: ProcessMode::Realtime,
        ..EngineConfig::default()
    });
    let edit = Arc::new(AtomicBool::new(false));
    let mut desc = support::session(0, 1);
    desc.host_edit_wakes.push(Arc::clone(&edit));
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &desc,
            &support::tempo(),
            &PlanConfig::for_engine(engine.config()),
        )
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    let shared = Arc::clone(handle.shared());
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    for _ in 0..past_the_wait() {
        block(&mut engine, &mut handle, &mut out);
    }
    assert!(shared.is_idle(), "stopped and silent: the engine rests");
    let nodes = shared.graph_nodes_processed.load(Ordering::Relaxed);
    block(&mut engine, &mut handle, &mut out);
    assert_eq!(
        shared.graph_nodes_processed.load(Ordering::Relaxed),
        nodes,
        "nothing raised: the graph keeps resting"
    );

    edit.store(true, Ordering::Relaxed);
    block(&mut engine, &mut handle, &mut out);
    assert!(
        shared.graph_nodes_processed.load(Ordering::Relaxed) > nodes,
        "the edit runs the graph on the next block"
    );
    assert_eq!(
        shared.wake_sources.load(Ordering::Relaxed) & wake_source::HOST_EDIT,
        wake_source::HOST_EDIT
    );
    assert!(!edit.load(Ordering::Relaxed), "the engine took the flag");
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a few blocks"
    )]
    let hold = (IDLE_NUDGE_SECONDS * SR / f64::from(BLOCK)).ceil() as u32 + 2;
    for _ in 0..hold {
        block(&mut engine, &mut handle, &mut out);
    }
    assert!(
        shared.is_idle(),
        "a nudge: the graph rests again after the short hold"
    );
}

#[test]
fn a_rolling_transport_never_rests() {
    let (mut engine, mut handle, _live) = engine(0, 0);
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let shared = std::sync::Arc::clone(handle.shared());
    handle
        .transport(hyperion_engine::transport::TransportCommand::TogglePlay)
        .expect("play");
    for _ in 0..past_the_wait() {
        block(&mut engine, &mut handle, &mut out);
        assert!(!shared.is_idle(), "an empty project that plays is not idle");
    }
}

/// Block cost of a stopped project after its tail, awake (graph run) against resting. Run with
/// `--release -- --ignored --nocapture`.
#[test]
#[ignore = "a timing measurement"]
fn measure_idle_block_cost() {
    let (mut engine, mut handle, _live) = engine(24, 8);
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let shared = std::sync::Arc::clone(handle.shared());
    let mut time = |engine: &mut Engine, handle: &mut EngineHandle, blocks: u32| {
        let started = std::time::Instant::now();
        for _ in 0..blocks {
            engine.run_device_block(
                BLOCK,
                AudioView::empty(),
                out.view_mut(),
                StreamTime::default(),
            );
            handle.poll();
        }
        started.elapsed().as_secs_f64() * 1e6 / f64::from(blocks)
    };
    let wait = past_the_wait();
    // Awake: each block is woken by a wake request, so the graph runs on the stopped project.
    let mut awake = 0.0;
    for _ in 0..wait {
        shared.wake();
        awake += time(&mut engine, &mut handle, 1);
    }
    awake /= f64::from(wait);
    time(&mut engine, &mut handle, wait);
    assert!(shared.is_idle());
    let resting = time(&mut engine, &mut handle, 2000);
    println!(
        "stopped, 24 audio + 8 instrument tracks, {BLOCK} frames: awake {awake:.2} us/block, \
         resting {resting:.2} us/block"
    );
}

#[test]
fn a_live_note_sounds_while_the_transport_rolls() {
    let (mut engine, mut handle, mut live) = engine(0, 1);
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    // Past the instrument's clip (64 beats), so what sounds is the played key alone.
    handle
        .transport(hyperion_engine::transport::TransportCommand::LocateBeats(
            80.0,
        ))
        .expect("locate");
    handle
        .transport(hyperion_engine::transport::TransportCommand::Play)
        .expect("play");
    for _ in 0..4 {
        assert_eq!(block(&mut engine, &mut handle, &mut out), 0.0);
    }
    assert!(live.send(note(true)), "note on");
    let peak = block(&mut engine, &mut handle, &mut out);
    assert!(
        peak > 0.01,
        "the note is heard at once while playing: {peak}"
    );
    assert!(live.send(note(false)), "note off");
}

/// An instrument whose editor queues a pad hit: the note waits in `queued` until a process
/// call plays it (then the instrument holds 0.25), and `wake` is the editor's wake flag.
struct PadSynth {
    queued: std::sync::Arc<std::sync::atomic::AtomicBool>,
    level: f32,
}

impl hyperion_core::Processor for PadSynth {
    fn prepare(
        &mut self,
        _info: &hyperion_core::PrepareInfo,
    ) -> Result<(), hyperion_core::ProcessorError> {
        Ok(())
    }

    fn process(
        &mut self,
        ctx: &mut hyperion_core::ProcessContext<'_, '_>,
    ) -> hyperion_core::ProcessStatus {
        if self
            .queued
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            self.level = 0.25;
        }
        for ch in 0..ctx.main.num_channels() {
            ctx.main.channel_mut(ch).fill(self.level);
        }
        hyperion_core::ProcessStatus::Continue
    }
}

#[test]
fn an_editor_pad_wakes_a_resting_engine_on_the_next_block() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let (mut engine, mut handle) = Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: BLOCK,
        mode: ProcessMode::Realtime,
        ..EngineConfig::default()
    });
    let queued = Arc::new(AtomicBool::new(false));
    let wake = Arc::new(AtomicBool::new(false));
    let mut desc = support::session(0, 1);
    if let Some(track) = desc.tracks.iter_mut().find(|t| t.id == INSTRUMENT) {
        track.midi_clips.clear();
        let q = Arc::clone(&queued);
        if let Some(insert) = track.inserts.first_mut() {
            insert.source = hyperion_engine::session::InsertSource::Factory(Arc::new(move || {
                Box::new(PadSynth {
                    queued: Arc::clone(&q),
                    level: 0.0,
                })
            }));
        }
        let w = Arc::clone(&wake);
        track
            .editor_wakes
            .push(hyperion_engine::session::EditorWake(Arc::new(move || {
                Some(Arc::clone(&w))
            })));
    }
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &desc,
            &support::tempo(),
            &PlanConfig::for_engine(engine.config()),
        )
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    let shared = std::sync::Arc::clone(handle.shared());
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    for _ in 0..past_the_wait() {
        block(&mut engine, &mut handle, &mut out);
    }
    assert!(shared.is_idle(), "stopped and silent: the engine rests");
    // The editor queues a pad hit and raises its wake flag.
    queued.store(true, Ordering::Relaxed);
    wake.store(true, Ordering::Relaxed);
    let peak = block(&mut engine, &mut handle, &mut out);
    assert!(peak > 0.2, "the pad sounds on the next block: {peak}");
    assert!(
        !wake.load(Ordering::Relaxed),
        "the engine took the track's flag"
    );
    // It keeps sounding while the instrument holds its level.
    let peak = block(&mut engine, &mut handle, &mut out);
    assert!(peak > 0.2, "{peak}");
}
