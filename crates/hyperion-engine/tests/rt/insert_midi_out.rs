//! An insert's MIDI output reaching the inserts behind it
//! neither allocates nor locks: the events go through the track's preallocated chain buffer. The
//! same holds for a plug-in's MIDI output that plays another track (`TrackDesc::midi_port`).

use std::sync::Arc;

use hyperion_audio_io::StreamTime;
use hyperion_core::{
    AudioBuffer, AudioView, BusLayout, Event, EventBody, PrepareInfo, ProcessContext, ProcessMode,
    ProcessStatus, Processor, ProcessorError,
};
use hyperion_engine::midi_clip::{MidiClipDesc, MidiNoteDesc};
use hyperion_engine::plan::{PlanConfig, TrackChange};
use hyperion_engine::protocol::Command;
use hyperion_engine::session::{
    InsertDesc, InsertId, MidiPortDesc, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, SessionCompiler};
use hyperion_testkit::rt::assert_rt_safe;

use crate::support::{SR, tempo};

const BLOCK: u32 = 256;

/// A MIDI effect: every note it hears leaves it an octave up.
struct OctaveUp;

impl Processor for OctaveUp {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for event in ctx.events_in {
            let mut out: Event = *event;
            if let EventBody::NoteOn { key, .. } | EventBody::NoteOff { key, .. } = &mut out.body {
                *key = key.saturating_add(12).min(127);
            }
            let _ = ctx.events_out.push(out);
        }
        ProcessStatus::Continue
    }
}

/// Plays a constant while it holds a note above middle C.
struct HighGate {
    held: bool,
}

impl Processor for HighGate {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for event in ctx.events_in {
            match event.body {
                EventBody::NoteOn { key, .. } if key > 60 => self.held = true,
                EventBody::NoteOff { key, .. } if key > 60 => self.held = false,
                _ => {}
            }
        }
        if self.held {
            ctx.main.fill(0.25);
        }
        ProcessStatus::Continue
    }
}

#[test]
fn an_insert_midi_output_reaches_the_inserts_behind_it_in_real_time() {
    let mut track = TrackDesc::new(TrackId(1), TrackKind::Instrument, "Keys");
    let mut octave = InsertDesc::new(
        InsertId(1),
        Arc::new(|| -> Box<dyn Processor> { Box::new(OctaveUp) }),
        BusLayout::stereo_effect(),
    );
    octave.midi_out = true;
    track.inserts.push(octave);
    track.inserts.push(InsertDesc::new(
        InsertId(2),
        Arc::new(|| -> Box<dyn Processor> { Box::new(HighGate { held: false }) }),
        BusLayout::stereo_effect(),
    ));
    // Middle C, held through the first beats: only the octave above opens the gate.
    track.midi_clips.push(MidiClipDesc {
        id: 1,
        start_beats: 0.0,
        length_beats: 16.0,
        notes: (0..8)
            .map(|i| MidiNoteDesc {
                start_beats: f64::from(i),
                length_beats: 0.5,
                key: 60,
                velocity: 100,
                ..MidiNoteDesc::default()
            })
            .collect(),
        ..MidiClipDesc::default()
    });
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(1), TrackId(0)));

    let (mut engine, mut handle) = Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: BLOCK,
        mode: ProcessMode::Realtime,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    handle
        .transport(TransportCommand::TogglePlay)
        .expect("play");
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let mut heard = false;
    for _ in 0..400 {
        assert_rt_safe(|| {
            engine.run_device_block(
                BLOCK,
                AudioView::empty(),
                out.view_mut(),
                StreamTime::default(),
            );
        });
        heard |= out.channel(0).iter().any(|s| *s > 0.1);
        handle.poll();
    }
    assert!(heard, "the gate behind heard the octave");
}

#[test]
fn an_insert_midi_output_plays_another_track_in_real_time() {
    let mut track = TrackDesc::new(TrackId(1), TrackKind::Instrument, "Keys");
    let mut octave = InsertDesc::new(
        InsertId(1),
        Arc::new(|| -> Box<dyn Processor> { Box::new(OctaveUp) }),
        BusLayout::stereo_effect(),
    );
    octave.midi_out = true;
    track.inserts.push(octave);
    // Track 2 has no notes of its own: only the octave above opens its gate.
    track.midi_port = Some(MidiPortDesc {
        insert: InsertId(1),
        track: TrackId(2),
    });
    let mut target = TrackDesc::new(TrackId(2), TrackKind::Instrument, "Gate");
    target.inserts.push(InsertDesc::new(
        InsertId(2),
        Arc::new(|| -> Box<dyn Processor> { Box::new(HighGate { held: false }) }),
        BusLayout::stereo_instrument(),
    ));
    track.midi_clips.push(MidiClipDesc {
        id: 1,
        start_beats: 0.0,
        length_beats: 16.0,
        notes: (0..8)
            .map(|i| MidiNoteDesc {
                start_beats: f64::from(i),
                length_beats: 0.5,
                key: 60,
                velocity: 100,
                ..MidiNoteDesc::default()
            })
            .collect(),
        ..MidiClipDesc::default()
    });
    let mut desc = SessionDesc::with_master();
    desc.tracks.push(track);
    desc.tracks.push(target);
    desc.routes.push(RouteDesc::audio(TrackId(1), TrackId(0)));
    desc.routes.push(RouteDesc::audio(TrackId(2), TrackId(0)));

    let (mut engine, mut handle) = Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: BLOCK,
        mode: ProcessMode::Realtime,
        ..EngineConfig::default()
    });
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(&desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
    handle
        .transport(TransportCommand::TogglePlay)
        .expect("play");
    let mut out = AudioBuffer::new(2, BLOCK as usize);
    let mut heard = false;
    for block in 0..400 {
        // The plug-in is taken out of the path and put back while it holds a note: the target
        // is let go on the audio thread.
        if block % 50 == 20 || block % 50 == 30 {
            handle
                .send(Command::SetTrack {
                    track: TrackId(1),
                    change: TrackChange::InsertSuspend {
                        insert: InsertId(1),
                        suspended: block % 50 == 20,
                    },
                })
                .expect("suspend");
        }
        assert_rt_safe(|| {
            engine.run_device_block(
                BLOCK,
                AudioView::empty(),
                out.view_mut(),
                StreamTime::default(),
            );
        });
        heard |= out.channel(0).iter().any(|s| *s > 0.1);
        handle.poll();
    }
    assert!(heard, "the other track heard the octave");
}
