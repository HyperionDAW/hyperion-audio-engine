//! Sidechain keys in offline renders: plug-in delay compensation keeps the key on the same
//! sample as the keyed track's main input, whichever path is latent, and a freeze of a keyed
//! track bakes the key in, so the frozen track plays what the live one did (also with a key
//! that comes from a bus fed by other tracks).
#![allow(
    clippy::float_cmp,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "test helpers; signals compare exact renders"
)]

use crate::support;

use std::sync::Arc;

use hyperion_core::{
    AudioBuffer, BusLayout, PrepareInfo, ProcessContext, ProcessMode, ProcessStatus, Processor,
    ProcessorError,
};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::render::{RenderOptions, RenderProgress, render_offline};
use hyperion_engine::session::{
    FrozenTrack, InsertDesc, InsertId, MemoryClipSource, RouteDesc, RouteKind, SessionDesc,
    TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::{RenderTarget, SessionCompiler};
use support::{SR, clip, source, tempo};

const FRAMES: i64 = 72_000;
const MASTER: TrackId = TrackId(0);
/// The track that keys.
const KEY: TrackId = TrackId(10);
/// The keyed track.
const KEYED: TrackId = TrackId(11);
/// A bus the key comes from.
const KEY_BUS: TrackId = TrackId(12);
/// A track feeding [`KEY_BUS`].
const FEED: TrackId = TrackId(13);

/// Plays its main input minus its key: silence when the key is the main input, sample for
/// sample.
struct KeyMinus;

impl Processor for KeyMinus {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let Some(key) = ctx.aux_inputs.first() else {
            return ProcessStatus::Continue;
        };
        let channels = key.num_channels().min(ctx.main.num_channels());
        for ch in 0..channels {
            let from = key.channel(ch);
            for (s, k) in ctx.main.channel_mut(ch).iter_mut().zip(from) {
                *s -= *k;
            }
        }
        ProcessStatus::Continue
    }
}

/// Delays its input by a fixed number of frames and reports that as its latency.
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
            let mut delayed = self.ring[self.write];
            for (ch, d) in delayed.iter_mut().enumerate() {
                if ch < ctx.main.num_channels() {
                    core::mem::swap(d, &mut ctx.main.channel_mut(ch)[i]);
                }
            }
            self.ring[self.write] = delayed;
            self.write = (self.write + 1) % self.ring.len();
        }
        ProcessStatus::Continue
    }

    fn latency_frames(&self) -> u32 {
        self.ring.len() as u32
    }
}

fn latent(id: u64, frames: usize) -> InsertDesc {
    InsertDesc::new(
        InsertId(id),
        Arc::new(move || {
            Box::new(Latent {
                ring: vec![[0.0; 2]; frames],
                write: 0,
            })
        }),
        BusLayout::stereo_effect(),
    )
}

fn key_minus(id: u64) -> InsertDesc {
    InsertDesc::new(
        InsertId(id),
        Arc::new(|| Box::new(KeyMinus)),
        BusLayout::stereo_effect_with_sidechain(),
    )
}

fn sidechain(source: TrackId, destination: TrackId) -> RouteDesc {
    RouteDesc {
        kind: RouteKind::Sidechain,
        ..RouteDesc::audio(source, destination)
    }
}

/// The key track and the keyed track play the same clip; the key reaches the keyed track's
/// `KeyMinus` only. `key_latency` frames sit on the key track, `main_latency` on the keyed
/// track in front of `KeyMinus`.
fn aligned_pair(key_latency: usize, main_latency: usize) -> SessionDesc {
    let audio = source(140_000, 48_000.0, 1);
    let mut desc = SessionDesc::with_master();
    let mut key = TrackDesc::new(KEY, TrackKind::Audio, "Key");
    key.audio_clips.push(clip(0.0, 2.5, Arc::clone(&audio)));
    if key_latency > 0 {
        key.inserts.push(latent(1, key_latency));
    }
    desc.tracks.push(key);
    let mut keyed = TrackDesc::new(KEYED, TrackKind::Audio, "Keyed");
    keyed.audio_clips.push(clip(0.0, 2.5, audio));
    if main_latency > 0 {
        keyed.inserts.push(latent(2, main_latency));
    }
    keyed.inserts.push(key_minus(3));
    desc.tracks.push(keyed);
    desc.routes.push(sidechain(KEY, KEYED));
    desc.routes.push(RouteDesc::audio(KEYED, MASTER));
    desc
}

/// Renders `0..FRAMES` of `target`.
fn render(desc: &SessionDesc, target: RenderTarget) -> [Vec<f32>; 2] {
    let mut plan = SessionCompiler::new()
        .compile(
            desc,
            &tempo(),
            &PlanConfig {
                sample_rate: SR,
                max_block_frames: 256,
                mode: ProcessMode::Offline,
            },
        )
        .expect("compile");
    plan.set_render_target(target).expect("target");
    let options = RenderOptions {
        start: 0,
        end: FRAMES,
        block_frames: 256,
        ..RenderOptions::default()
    };
    let mut out = [Vec::new(), Vec::new()];
    render_offline(plan, &options, &RenderProgress::new(), |b| {
        out[0].extend_from_slice(b.channel(0));
        out[1].extend_from_slice(b.channel(1));
        Ok::<(), ()>(())
    })
    .expect("render");
    out
}

fn peak(out: &[Vec<f32>; 2]) -> f32 {
    out.iter().flatten().fold(0.0_f32, |m, s| m.max(s.abs()))
}

fn largest_difference(a: &[Vec<f32>; 2], b: &[Vec<f32>; 2]) -> f32 {
    a.iter()
        .zip(b)
        .flat_map(|(x, y)| x.iter().zip(y))
        .fold(0.0_f32, |m, (x, y)| m.max((x - y).abs()))
}

#[test]
fn the_key_stays_on_the_main_inputs_sample_whichever_path_is_latent() {
    // Unlatent: main minus key is silence.
    assert_eq!(
        peak(&render(&aligned_pair(0, 0), RenderTarget::Master)),
        0.0
    );
    for (key_latency, main_latency) in [(64, 0), (777, 0), (0, 64), (0, 777), (64, 777)] {
        let pair = aligned_pair(key_latency, main_latency);
        for target in [RenderTarget::Master, RenderTarget::Stem(KEYED)] {
            let out = render(&pair, target);
            assert_eq!(
                peak(&out),
                0.0,
                "key {key_latency} / main {main_latency} frames late ({target:?})"
            );
        }
    }
    // The check itself hears a misaligned key: the same clip one frame later is not silence.
    let mut late = aligned_pair(0, 0);
    late.tracks[1].audio_clips[0].params.start_beat = 1.0 / 24_000.0;
    assert!(peak(&render(&late, RenderTarget::Master)) > 0.01);
}

/// As [`aligned_pair`], with `KeyMinus` on the master: the keyed track plays into the master
/// and [`KEY`] reaches the master's sidechain input only. `track_latency` frames sit on the
/// keyed track, `master_latency` on the master in front of `KeyMinus`.
fn aligned_master(key_latency: usize, track_latency: usize, master_latency: usize) -> SessionDesc {
    let mut desc = aligned_pair(key_latency, track_latency);
    desc.routes.clear();
    desc.routes.push(sidechain(KEY, MASTER));
    desc.routes.push(RouteDesc::audio(KEYED, MASTER));
    for track in &mut desc.tracks {
        if track.id == KEYED {
            track.inserts.retain(|i| i.id != InsertId(3));
        } else if track.id == MASTER {
            if master_latency > 0 {
                track.inserts.push(latent(4, master_latency));
            }
            track.inserts.push(key_minus(3));
        }
    }
    desc
}

#[test]
fn a_key_on_the_masters_insert_stays_on_the_masters_input_sample() {
    for (key, track, master) in [
        (0, 0, 0),
        (64, 0, 0),
        (0, 777, 0),
        (0, 0, 64),
        (777, 64, 0),
        (64, 777, 100),
    ] {
        let out = render(&aligned_master(key, track, master), RenderTarget::Master);
        assert_eq!(
            peak(&out),
            0.0,
            "key {key} / track {track} / master {master} frames late"
        );
    }
    // The check itself hears a missing key and a key one frame off.
    let mut unkeyed = aligned_master(0, 0, 0);
    unkeyed.routes.retain(|r| r.kind != RouteKind::Sidechain);
    assert!(peak(&render(&unkeyed, RenderTarget::Master)) > 0.01);
    let mut late = aligned_master(0, 0, 0);
    late.tracks[1].audio_clips[0].params.start_beat = 1.0 / 24_000.0;
    assert!(peak(&render(&late, RenderTarget::Master)) > 0.01);
}

/// The keyed track ducks its own clip with a key from [`KEY`] (`from_bus`: from [`KEY_BUS`],
/// which [`FEED`] feeds); the key sources play to the master as well.
fn keyed_mix(from_bus: bool) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut keyed = TrackDesc::new(KEYED, TrackKind::Audio, "Keyed");
    keyed
        .audio_clips
        .push(clip(0.0, 2.5, source(140_000, 48_000.0, 1)));
    keyed.volume = 0.7;
    keyed.inserts.push(key_minus(3));
    desc.tracks.push(keyed);
    desc.routes.push(RouteDesc::audio(KEYED, MASTER));
    if from_bus {
        desc.tracks
            .push(TrackDesc::new(KEY_BUS, TrackKind::Bus, "Key bus"));
        let mut feed = TrackDesc::new(FEED, TrackKind::Audio, "Feed");
        feed.audio_clips
            .push(clip(0.25, 2.0, source(140_000, 44_100.0, 2)));
        feed.inserts.push(latent(4, 100));
        desc.tracks.push(feed);
        desc.routes.push(RouteDesc::audio(FEED, KEY_BUS));
        desc.routes.push(RouteDesc::audio(KEY_BUS, MASTER));
        desc.routes.push(sidechain(KEY_BUS, KEYED));
    } else {
        let mut key = TrackDesc::new(KEY, TrackKind::Audio, "Key");
        key.audio_clips
            .push(clip(0.25, 2.0, source(140_000, 44_100.0, 2)));
        desc.tracks.push(key);
        desc.routes.push(RouteDesc::audio(KEY, MASTER));
        desc.routes.push(sidechain(KEY, KEYED));
    }
    desc
}

#[test]
fn a_frozen_keyed_track_plays_what_it_played_with_its_live_key() {
    for from_bus in [false, true] {
        let live = keyed_mix(from_bus);
        let frozen_render = render(&live, RenderTarget::Freeze(KEYED));
        // The freeze holds the key: without it the keyed track would play its clip alone.
        let mut unkeyed = live.clone();
        unkeyed.routes.retain(|r| r.kind != RouteKind::Sidechain);
        let plain_render = render(&unkeyed, RenderTarget::Freeze(KEYED));
        assert!(
            largest_difference(&frozen_render, &plain_render) > 0.01,
            "the freeze left the key out (from bus: {from_bus})"
        );

        let mut buffer = AudioBuffer::new(2, FRAMES as usize);
        for (ch, samples) in frozen_render.iter().enumerate() {
            buffer.channel_mut(ch).copy_from_slice(samples);
        }
        let mut frozen = live.clone();
        frozen.tracks[0].frozen = Some(FrozenTrack {
            source: Arc::new(MemoryClipSource::new(Arc::new(buffer), SR)),
        });
        let played_live = render(&live, RenderTarget::Master);
        let played_frozen = render(&frozen, RenderTarget::Master);
        let difference = largest_difference(&played_live, &played_frozen);
        assert!(
            difference < 1.0e-6,
            "frozen differs from live by {difference} (from bus: {from_bus})"
        );
    }
}
