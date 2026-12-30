//! Tails and latency of clip effect chains in an offline render.
//!
//! Legacy behaviour (reference only): the chain of an audio clip keeps processing silence for
//! six seconds after its clip ended and each such block joins the track only when its peak is
//! above 1e-4; the chain of a MIDI clip that ended last keeps
//! processing the track for six seconds while no chained clip plays, without a threshold;
//! a clip chain runs inline in the clip's path, its
//! latency is not compensated.
//!
//! The chains here add a constant to whatever they process, so "the chain ran on this frame"
//! is visible as that constant in the master.
#![allow(
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "test helpers; small positions"
)]

use crate::support;

use std::sync::Arc;

use hyperion_core::{
    BusLayout, PrepareInfo, ProcessContext, ProcessMode, ProcessStatus, Processor, ProcessorError,
};
use hyperion_engine::SessionCompiler;
use hyperion_engine::midi_clip::{MidiClipDesc, MidiNoteDesc};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::render::{RenderOptions, RenderProgress, render_offline};
use hyperion_engine::session::{
    ClipChainDesc, InsertDesc, InsertId, RouteDesc, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use support::{GateSynth, Offset, SR, clip, source, tempo};

const TRACK: TrackId = TrackId(10);
/// One beat at 120 bpm: where every clip of this file ends.
const CLIP_END: usize = 24_000;
/// Six seconds behind the clip end.
const TAIL_END: usize = CLIP_END + 288_000;
const BLOCK: usize = 256;
/// The render runs one more beat past the tail.
const FRAMES: usize = TAIL_END + 24_000;
/// What the audible chains add.
const MARK: f32 = 0.01;

fn chain(insert: InsertDesc) -> ClipChainDesc {
    ClipChainDesc {
        clip: 0,
        inserts: vec![insert],
        bypassed: false,
        mix: 1.0,
        input_gain: 1.0,
        output_gain: 1.0,
        slot_lanes: Vec::new(),
    }
}

fn offset_chain(offset: f32) -> ClipChainDesc {
    chain(InsertDesc::new(
        InsertId(1),
        Arc::new(move || Box::new(Offset(offset))),
        BusLayout::stereo_effect(),
    ))
}

/// An audio track with a one-beat clip, optionally with a chain on it.
fn audio_session(chain: Option<ClipChainDesc>) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, TrackKind::Audio, "A");
    track
        .audio_clips
        .push(clip(0.0, 1.0, source(60_000, SR, 1)));
    track.clip_chains.extend(chain);
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    desc
}

/// An instrument track with a one-beat MIDI clip (a note in its first half) and a chain that
/// adds [`MARK`] on that clip.
fn midi_session() -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, TrackKind::Instrument, "I");
    track.inserts.push(InsertDesc::new(
        InsertId(2),
        Arc::new(|| Box::new(GateSynth::default())),
        BusLayout::stereo_instrument(),
    ));
    track.midi_clips.push(MidiClipDesc {
        id: 1,
        start_beats: 0.0,
        length_beats: 1.0,
        notes: vec![MidiNoteDesc {
            start_beats: 0.0,
            length_beats: 0.5,
            key: 60,
            velocity: 127,
            ..MidiNoteDesc::default()
        }],
        ..MidiClipDesc::default()
    });
    track.midi_clip_chains.push(offset_chain(MARK));
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    desc
}

/// The left master channel of an offline render of [`FRAMES`] frames.
fn render(desc: &SessionDesc) -> Vec<f32> {
    let plan = SessionCompiler::new()
        .compile(
            desc,
            &tempo(),
            &PlanConfig {
                sample_rate: SR,
                max_block_frames: BLOCK as u32,
                mode: ProcessMode::Offline,
            },
        )
        .expect("compile");
    let options = RenderOptions {
        start: 0,
        end: FRAMES as i64,
        block_frames: BLOCK as u32,
        ..RenderOptions::default()
    };
    let mut out = Vec::new();
    render_offline(plan, &options, &RenderProgress::new(), |b| {
        out.extend_from_slice(b.channel(0));
        Ok::<(), ()>(())
    })
    .expect("render");
    assert_eq!(out.len(), FRAMES);
    out
}

fn all_near(samples: &[f32], value: f32) -> bool {
    samples.iter().all(|s| (s - value).abs() < 1e-6)
}

/// The tail region, one block clear of both of its ends (the legacy code decides per block).
fn tail(out: &[f32]) -> &[f32] {
    &out[CLIP_END + BLOCK..TAIL_END - BLOCK]
}

fn after_tail(out: &[f32]) -> &[f32] {
    &out[TAIL_END + BLOCK..]
}

#[test]
fn a_midi_clip_chain_runs_six_seconds_past_its_clip_in_an_offline_render() {
    let out = render(&midi_session());
    // While the clip plays: the note (first half beat) and the chain's mark.
    assert!(all_near(&out[BLOCK..12_000 - BLOCK], 0.1 + MARK));
    assert!(all_near(&out[12_000 + BLOCK..CLIP_END], MARK));
    // The chain keeps processing the silent track for six seconds, then stops.
    assert!(all_near(tail(&out), MARK));
    assert!(all_near(after_tail(&out), 0.0));
}

#[test]
fn an_audio_clip_chain_processes_its_clip() {
    let dry = render(&audio_session(None));
    let wet = render(&audio_session(Some(offset_chain(MARK))));
    assert!(dry[..CLIP_END].iter().any(|s| s.abs() > 0.05));
    assert!(
        wet[..CLIP_END]
            .iter()
            .zip(&dry[..CLIP_END])
            .all(|(w, d)| (w - d - MARK).abs() < 1e-6)
    );
    assert!(all_near(&dry[CLIP_END..], 0.0));
}

/// What the engine does today, where it differs from the legacy code: the chain of an audio
/// clip stops with its clip. Delete this test when the two ignored ones below are enabled.
#[test]
fn an_audio_clip_chain_runs_six_seconds_past_its_clip() {
    let wet = render(&audio_session(Some(offset_chain(MARK))));
    // The chain processes silence behind the clip: its mark alone, for six seconds.
    assert!(all_near(tail(&wet), MARK));
    assert!(all_near(after_tail(&wet), 0.0));
}

#[test]
fn an_audio_clip_chain_tail_below_the_threshold_is_dropped() {
    // Just above the threshold: heard.
    let above = render(&audio_session(Some(offset_chain(2.0e-4))));
    assert!(all_near(tail(&above), 2.0e-4));
    // Below it: the tail blocks are not added at all, the track is exactly silent.
    let below = render(&audio_session(Some(offset_chain(5.0e-5))));
    assert!(below[CLIP_END..].iter().all(|s| s.to_bits() == 0));
}

const LATENCY: usize = 211;

/// Delays its input by [`LATENCY`] frames and reports that as its latency.
struct Latent {
    ring: Vec<[f32; 2]>,
    write: usize,
}

impl Processor for Latent {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for i in 0..ctx.main.frames() {
            for ch in 0..ctx.main.num_channels().min(2) {
                let sample = &mut ctx.main.channel_mut(ch)[i];
                *sample = core::mem::replace(&mut self.ring[self.write][ch], *sample);
            }
            self.write = (self.write + 1) % self.ring.len();
        }
        ProcessStatus::Continue
    }

    fn latency_frames(&self) -> u32 {
        self.ring.len() as u32
    }
}

#[test]
fn a_clip_chains_latency_is_not_compensated_against_other_tracks() {
    // The same clip on a second track without a chain: the reference the delay shows against.
    let other = TrackId(11);
    let reference = |desc: &mut SessionDesc| {
        let mut track = TrackDesc::new(other, TrackKind::Audio, "B");
        track
            .audio_clips
            .push(clip(0.0, 1.0, source(60_000, SR, 1)));
        desc.tracks.push(track);
        desc.routes.push(RouteDesc::audio(other, TrackId(0)));
    };
    let dry = render(&audio_session(None));
    let mut desc = audio_session(Some(chain(InsertDesc::new(
        InsertId(1),
        Arc::new(|| {
            Box::new(Latent {
                ring: vec![[0.0; 2]; LATENCY],
                write: 0,
            })
        }),
        BusLayout::stereo_effect(),
    ))));
    reference(&mut desc);
    let both = render(&desc);
    // Like the legacy code: the chained clip is late by the chain's latency, the other track
    // is not moved to meet it. (The part of the chained clip behind the clip end is cut,
    // today's audio chains have no tail.)
    for i in LATENCY..CLIP_END {
        let expected = dry[i] + dry[i - LATENCY];
        assert!((both[i] - expected).abs() < 1e-6, "frame {i}");
    }
    assert!(
        both[..LATENCY]
            .iter()
            .zip(&dry)
            .all(|(b, d)| (b - d).abs() < 1e-6)
    );
}
