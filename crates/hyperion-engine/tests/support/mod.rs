//! Shared helpers for the integration tests: deterministic test processors and session builders.
#![allow(dead_code, reason = "each test binary uses a subset")]
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "test signals and positions"
)]

use std::sync::Arc;

use hyperion_core::{
    AudioBuffer, BusLayout, EventBody, PrepareInfo, ProcessContext, ProcessStatus, Processor,
    ProcessorError, TimeSignature,
};
use hyperion_engine::TempoMap;
use hyperion_engine::automation::{AutomationLane, AutomationPoint};
use hyperion_engine::clip::AudioClipParams;
use hyperion_engine::midi_clip::{MidiClipDesc, MidiNoteDesc};
use hyperion_engine::session::{
    AudioClipDesc, ClipSource, InsertDesc, InsertId, InsertSource, MemoryClipSource, RouteDesc,
    SendPoint, SessionDesc, TrackDesc, TrackId, TrackKind,
};

/// Sample rate of every test session.
pub const SR: f64 = 48_000.0;

/// 120 bpm, 4/4 at [`SR`].
pub fn tempo() -> TempoMap {
    TempoMap::constant(SR, 120.0, TimeSignature::COMMON)
}

/// Adds a constant to every sample.
pub struct Offset(pub f32);

impl Processor for Offset {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for ch in 0..ctx.main.num_channels() {
            for s in ctx.main.channel_mut(ch).iter_mut() {
                *s += self.0;
            }
        }
        ProcessStatus::Continue
    }
}

/// Outputs `0.1 * velocity` while a note is held (sample accurate).
#[derive(Default)]
pub struct GateSynth {
    level: f32,
}

impl Processor for GateSynth {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let frames = ctx.frames as usize;
        let mut start = 0usize;
        let mut index = 0usize;
        loop {
            while let Some(e) = ctx
                .events_in
                .get(index)
                .filter(|e| e.frame as usize <= start)
            {
                match e.body {
                    EventBody::NoteOn { velocity, .. } => self.level = 0.1 * velocity,
                    EventBody::NoteOff { .. } => self.level = 0.0,
                    _ => {}
                }
                index += 1;
            }
            if start >= frames {
                break;
            }
            let end = ctx
                .events_in
                .get(index)
                .map_or(frames, |e| (e.frame as usize).min(frames));
            for ch in 0..ctx.main.num_channels() {
                for s in &mut ctx.main.channel_mut(ch)[start..end] {
                    *s += self.level;
                }
            }
            start = end;
        }
        ProcessStatus::Continue
    }
}

/// A stereo source of `frames` frames at `rate` Hz with a deterministic signal.
pub fn source(frames: usize, rate: f64, seed: usize) -> Arc<dyn ClipSource> {
    let mut buffer = AudioBuffer::new(2, frames);
    for ch in 0..2 {
        for (i, s) in buffer.channel_mut(ch).iter_mut().enumerate() {
            let x = (i * (ch + 3 + seed)) as f32;
            *s = (x * 0.011).sin() * 0.3 + (x * 0.0009).cos() * 0.1;
        }
    }
    Arc::new(MemoryClipSource::new(Arc::new(buffer), rate))
}

/// An audio clip.
pub fn clip(start_beat: f64, length_beats: f64, source: Arc<dyn ClipSource>) -> AudioClipDesc {
    AudioClipDesc {
        params: AudioClipParams {
            start_beat,
            length_beats,
            ..AudioClipParams::default()
        },
        source,
    }
}

/// A session with `audio` audio tracks (clips, automation, an insert on every other track),
/// `instruments` instrument tracks (gate synth + MIDI clip), a pre-fader aux and a group bus.
/// Track ids: master 0, bus 1, aux 2, then the tracks from 10.
pub fn session(audio: usize, instruments: usize) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    desc.tracks
        .push(TrackDesc::new(TrackId(1), TrackKind::Bus, "Bus"));
    desc.tracks
        .push(TrackDesc::new(TrackId(2), TrackKind::Aux, "Aux"));
    desc.routes.push(RouteDesc::audio(TrackId(1), TrackId(0)));
    desc.routes.push(RouteDesc::audio(TrackId(2), TrackId(0)));
    let shared = source(400_000, 44_100.0, 0);
    let mut next_insert = 1u64;
    for i in 0..audio {
        let id = TrackId(10 + i as u64);
        let mut t = TrackDesc::new(id, TrackKind::Audio, format!("Audio {i}"));
        for k in 0..4u32 {
            let src = if k % 2 == 0 {
                Arc::clone(&shared)
            } else {
                source(200_000, 48_000.0, i + k as usize)
            };
            t.audio_clips.push(clip(f64::from(k) * 2.0, 2.5, src));
        }
        t.volume = 0.7;
        t.pan = if i % 2 == 0 { -0.3 } else { 0.3 };
        if i % 3 == 0 {
            t.volume_lane = Some(AutomationLane::from_points([
                AutomationPoint::new(0.0, 0.2),
                AutomationPoint::new(4.0, 1.0),
                AutomationPoint::new(8.0, 0.5),
            ]));
        }
        if i % 2 == 1 {
            t.inserts.push(InsertDesc {
                id: InsertId(next_insert),
                source: InsertSource::Factory(Arc::new(|| Box::new(Offset(0.0)))),
                layout: BusLayout::stereo_effect(),
                bypass: false,
                param_lanes: Vec::new(),
                mix: 1.0,
                midi_channel: 0,
                midi_out: false,
                idle: hyperion_engine::session::IdleSkip::NEVER,
            });
            next_insert += 1;
        }
        desc.tracks.push(t);
        let out = if i % 4 == 0 { TrackId(0) } else { TrackId(1) };
        desc.routes.push(RouteDesc::audio(id, out));
        if i % 5 == 0 {
            desc.routes.push(RouteDesc {
                point: SendPoint::Pre,
                gain: 0.5,
                ..RouteDesc::audio(id, TrackId(2))
            });
        }
    }
    for i in 0..instruments {
        let id = TrackId(10 + (audio + i) as u64);
        let mut t = TrackDesc::new(id, TrackKind::Instrument, format!("Inst {i}"));
        t.inserts.push(InsertDesc {
            id: InsertId(1000 + i as u64),
            source: InsertSource::Factory(Arc::new(|| Box::new(GateSynth::default()))),
            layout: BusLayout::stereo_instrument(),
            bypass: false,
            param_lanes: Vec::new(),
            mix: 1.0,
            midi_channel: 0,
            midi_out: false,
            idle: hyperion_engine::session::IdleSkip::NEVER,
        });
        t.midi_clips.push(MidiClipDesc {
            id: id.0,
            start_beats: 0.0,
            length_beats: 64.0,
            notes: (0..128u32)
                .map(|n| MidiNoteDesc {
                    start_beats: f64::from(n) * 0.5,
                    length_beats: 0.3,
                    key: 36 + (n % 48) as u8,
                    velocity: 40 + (n % 80) as u8,
                    ..MidiNoteDesc::default()
                })
                .collect(),
            ..MidiClipDesc::default()
        });
        desc.tracks.push(t);
        desc.routes.push(RouteDesc::audio(id, TrackId(0)));
    }
    desc
}
