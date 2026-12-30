//! Legacy regression sweeps: the engine-owned checks of the 1.x regression
//! suites that had no Rust test measuring the same behaviour. Each test names the legacy lines it
//! stands for and asserts measured numbers (levels, steps, latencies, event counts, file bytes).
//!
//! Run with `cargo test -p hyperion-engine --test legacy_sweeps_a`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    reason = "test helpers; small positions and exact expected values"
)]

#[path = "support/mod.rs"]
mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use hyperion_audio_io::StreamTime;
use hyperion_core::{
    AudioBuffer, AudioView, BusLayout, EventBody, EventBuffer, PrepareInfo, ProcessContext,
    ProcessMode, ProcessStatus, Processor, ProcessorError,
};
use hyperion_engine::engine::LiveMidiEvent;
use hyperion_engine::midi_clip::{
    MidiClipDesc, MidiClipPlayer, MidiNoteDesc, NoteExpressionDesc, compile,
};
use hyperion_engine::plan::{PlanConfig, TrackChange};
use hyperion_engine::protocol::Command;
use hyperion_engine::render::{RenderOptions, RenderProgress, render_offline};
use hyperion_engine::session::{
    AudioClipDesc, ClipChainDesc, IdleSkip, InsertDesc, InsertId, MemoryClipSource, RouteDesc,
    RouteKind, SessionDesc, TrackDesc, TrackId, TrackKind,
};
use hyperion_engine::transport::TransportCommand;
use hyperion_engine::{Engine, EngineConfig, EngineHandle, SessionCompiler};
use support::{SR, clip, tempo};

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

/// A stereo clip source holding `value` on every sample.
fn dc_source(value: f32, frames: usize) -> Arc<MemoryClipSource> {
    let mut buffer = AudioBuffer::new(2, frames);
    for ch in 0..2 {
        buffer.channel_mut(ch).fill(value);
    }
    Arc::new(MemoryClipSource::new(Arc::new(buffer), SR))
}

/// A stereo clip source with one sample of `value` at `at`, silent elsewhere.
fn impulse_source(at: usize, value: f32, frames: usize) -> Arc<MemoryClipSource> {
    let mut buffer = AudioBuffer::new(2, frames);
    for ch in 0..2 {
        buffer.channel_mut(ch)[at] = value;
    }
    Arc::new(MemoryClipSource::new(Arc::new(buffer), SR))
}

fn dc_clip(start: f64, length: f64, value: f32) -> AudioClipDesc {
    clip(start, length, dc_source(value, 48_000 * 20))
}

/// Delays its input by `ring.len()` frames (reported as latency) and multiplies it by `gain`.
struct LatentGain {
    ring: Vec<[f32; 2]>,
    write: usize,
    gain: f32,
}

impl LatentGain {
    fn factory(latency: usize, gain: f32) -> hyperion_engine::session::ProcessorFactory {
        Arc::new(move || {
            Box::new(LatentGain {
                ring: vec![[0.0; 2]; latency],
                write: 0,
                gain,
            })
        })
    }
}

impl Processor for LatentGain {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn reset(&mut self) {
        for frame in &mut self.ring {
            *frame = [0.0; 2];
        }
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for i in 0..ctx.main.frames() {
            for ch in 0..ctx.main.num_channels().min(2) {
                let sample = &mut ctx.main.channel_mut(ch)[i];
                let input = *sample * self.gain;
                *sample = if self.ring.is_empty() {
                    input
                } else {
                    core::mem::replace(&mut self.ring[self.write][ch], input)
                };
            }
            if !self.ring.is_empty() {
                self.write = (self.write + 1) % self.ring.len();
            }
        }
        ProcessStatus::Continue
    }

    fn latency_frames(&self) -> u32 {
        self.ring.len() as u32
    }
}

fn engine(max_block: u32) -> (Engine, EngineHandle) {
    Engine::new(EngineConfig {
        sample_rate: SR,
        max_block_frames: max_block,
        ..EngineConfig::default()
    })
}

fn send(handle: &mut EngineHandle, engine: &Engine, desc: &SessionDesc) {
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    handle.send_session(&mut compiler, plan).expect("send");
}

/// Runs one block of `frames` frames and returns its two output channels.
fn block(engine: &mut Engine, out: &mut AudioBuffer, frames: u32) -> [Vec<f32>; 2] {
    let mut view = out.view_mut();
    engine.run_device_block(
        frames,
        AudioView::empty(),
        view.slice_mut(0..frames as usize),
        StreamTime::default(),
    );
    [
        out.channel(0)[..frames as usize].to_vec(),
        out.channel(1)[..frames as usize].to_vec(),
    ]
}

// ---------------------------------------------------------------------------------------------
// Bypassing an unrelated insert keeps a latent slot's dry history
// ---------------------------------------------------------------------------------------------

/// Track 10: DC 0.25 clip -> slot 1 (128 frames latent, gain 2, MIX 0.5) -> slot 2 (unity).
fn latent_chain_session(slot_two_bypassed: bool) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "Latent");
    track.audio_clips.push(dc_clip(0.0, 32.0, 0.25));
    let mut latent = InsertDesc::new(
        InsertId(1),
        LatentGain::factory(128, 2.0),
        BusLayout::stereo_effect(),
    );
    latent.mix = 0.5;
    track.inserts.push(latent);
    let mut unity = InsertDesc::new(
        InsertId(2),
        LatentGain::factory(0, 1.0),
        BusLayout::stereo_effect(),
    );
    unity.bypass = slot_two_bypassed;
    track.inserts.push(unity);
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    desc
}

#[test]
fn bypassing_an_unrelated_insert_keeps_the_dry_history_of_a_latent_slot() {
    let (mut engine, mut handle) = engine(256);
    send(&mut handle, &engine, &latent_chain_session(false));
    handle.transport(TransportCommand::Play).unwrap();
    let mut out = AudioBuffer::new(2, 256);
    for _ in 0..40 {
        block(&mut engine, &mut out, 256);
    }
    let steady = block(&mut engine, &mut out, 256);
    let level = steady[0][255];
    // Half wet (2x) and half dry (1x): 1.5 x the clip level behind the track gains.
    assert!(level > 0.1, "steady level {level}");
    assert!(steady[0].iter().all(|s| (s - level).abs() < 1e-6));

    // Live PWR off on slot 2: slot 1's delayed dry path must not restart from silence.
    handle
        .send(Command::SetTrack {
            track: TrackId(10),
            change: TrackChange::InsertBypass {
                insert: InsertId(2),
                bypass: true,
            },
        })
        .unwrap();
    let mut worst = 0.0f32;
    for _ in 0..12 {
        let b = block(&mut engine, &mut out, 256);
        for ch in &b {
            for s in ch {
                worst = worst.max((s - level).abs());
            }
        }
    }
    assert!(
        worst < 1e-5,
        "the output left {level} by {worst} after an unrelated bypass"
    );
}

// ---------------------------------------------------------------------------------------------
// PWR off removes a slot's latency, PWR on restores it
// ---------------------------------------------------------------------------------------------

fn impulse_session(bypass: bool) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "Click");
    track
        .audio_clips
        .push(clip(0.0, 4.0, impulse_source(1_000, 0.5, 96_000)));
    let mut latent = InsertDesc::new(
        InsertId(1),
        LatentGain::factory(128, 2.0),
        BusLayout::stereo_effect(),
    );
    latent.bypass = bypass;
    track.inserts.push(latent);
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    desc
}

/// `(plan latency, index of the output peak, peak)` of an offline render of 4000 frames.
fn render_impulse(bypass: bool) -> (u32, usize, f32) {
    let plan = SessionCompiler::new()
        .compile(
            &impulse_session(bypass),
            &tempo(),
            &PlanConfig {
                sample_rate: SR,
                max_block_frames: 256,
                mode: ProcessMode::Offline,
            },
        )
        .expect("compile");
    let latency = plan.latency_frames();
    let options = RenderOptions {
        start: 0,
        end: 4_000,
        block_frames: 256,
        ..RenderOptions::default()
    };
    let mut out = Vec::new();
    render_offline(plan, &options, &RenderProgress::new(), |b| {
        out.extend_from_slice(b.channel(0));
        Ok::<(), ()>(())
    })
    .expect("render");
    let (index, peak) = out
        .iter()
        .enumerate()
        .fold((0, 0.0f32), |(bi, bp), (i, s)| {
            if s.abs() > bp { (i, s.abs()) } else { (bi, bp) }
        });
    (latency, index, peak)
}

#[test]
fn power_off_removes_the_latency_of_a_slot_and_power_on_restores_it() {
    let (on_latency, on_index, on_peak) = render_impulse(false);
    let (off_latency, off_index, off_peak) = render_impulse(true);
    let (again_latency, again_index, again_peak) = render_impulse(false);
    assert_eq!(on_latency, 128, "PWR on: the slot's 128 frames");
    assert_eq!(off_latency, 0, "PWR off left stale insert latency");
    assert_eq!(again_latency, 128, "PWR re-enable lost the slot's delay");
    // The compensated click lands on its own frame either way; only the gain differs.
    assert_eq!((on_index, off_index, again_index), (1_000, 1_000, 1_000));
    assert!(off_peak > 0.1, "{off_peak}");
    assert!(
        (on_peak / off_peak - 2.0).abs() < 1e-5,
        "{on_peak} {off_peak}"
    );
    assert_eq!(on_peak, again_peak);
}

// ---------------------------------------------------------------------------------------------
// Smart idle and a sidechain key
// ---------------------------------------------------------------------------------------------

/// Counts its calls and keeps the first key sample it saw last; passes the main signal.
struct KeyProbe {
    calls: Arc<AtomicUsize>,
    key: Arc<AtomicU32>,
}

impl Processor for KeyProbe {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let key = ctx
            .aux_inputs
            .first()
            .filter(|v| v.num_channels() > 0 && v.frames() > 0)
            .map_or(0.0, |v| v.channel(0)[0]);
        self.key.store(key.to_bits(), Ordering::Relaxed);
        ProcessStatus::Continue
    }
}

struct KeyRig {
    calls: Arc<AtomicUsize>,
    key: Arc<AtomicU32>,
}

impl KeyRig {
    /// Track 10 (silent, the probe with a key input) and track 11 (DC 0.4, keyed into 10 when
    /// `connected`).
    fn session(&self, idle: IdleSkip, connected: bool) -> SessionDesc {
        let mut desc = SessionDesc::with_master();
        let mut keyed = TrackDesc::new(TrackId(10), TrackKind::Audio, "Keyed");
        let (calls, key) = (Arc::clone(&self.calls), Arc::clone(&self.key));
        let mut probe = InsertDesc::new(
            InsertId(1),
            Arc::new(move || {
                Box::new(KeyProbe {
                    calls: Arc::clone(&calls),
                    key: Arc::clone(&key),
                })
            }),
            BusLayout::stereo_effect_with_sidechain(),
        );
        probe.idle = idle;
        keyed.inserts.push(probe);
        desc.tracks.push(keyed);
        let mut source = TrackDesc::new(TrackId(11), TrackKind::Audio, "Key");
        source.audio_clips.push(dc_clip(0.0, 64.0, 0.4));
        desc.tracks.push(source);
        desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
        desc.routes.push(RouteDesc::audio(TrackId(11), TrackId(0)));
        if connected {
            desc.routes.push(RouteDesc {
                kind: RouteKind::Sidechain,
                ..RouteDesc::audio(TrackId(11), TrackId(10))
            });
        }
        desc
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }

    fn key(&self) -> f32 {
        f32::from_bits(self.key.load(Ordering::Relaxed))
    }
}

#[test]
fn a_hot_sidechain_keeps_a_quiet_effect_awake_and_wakes_a_sleeping_one() {
    let rig = KeyRig {
        calls: Arc::new(AtomicUsize::new(0)),
        key: Arc::new(AtomicU32::new(0)),
    };
    let (mut engine, mut handle) = engine(128);
    let mut out = AudioBuffer::new(2, 128);
    let run = |engine: &mut Engine, out: &mut AudioBuffer, blocks: usize| {
        for _ in 0..blocks {
            block(engine, out, 127);
        }
    };
    send(&mut handle, &engine, &rig.session(IdleSkip::LEGACY, true));
    handle.transport(TransportCommand::Play).unwrap();
    run(&mut engine, &mut out, 4);
    let key = rig.key();
    assert!(key > 0.1, "the key never reached the insert: {key}");

    // Silent main input, hot key, smart idle on: every one of 100 blocks is processed (the
    // legacy limit is 64 quiet blocks).
    let before = rig.calls();
    run(&mut engine, &mut out, 100);
    assert_eq!(
        rig.calls() - before,
        100,
        "smart idle slept through a hot key"
    );
    assert!((rig.key() - key).abs() < 1e-6);

    // "Process inactive inputs" off: the hot key still counts as input.
    let inactive = IdleSkip {
        smart_idle: true,
        process_inactive_inputs: false,
    };
    send(&mut handle, &engine, &rig.session(inactive, true));
    run(&mut engine, &mut out, 1);
    let before = rig.calls();
    run(&mut engine, &mut out, 8);
    assert_eq!(
        rig.calls() - before,
        8,
        "a hot key was classified as silence"
    );

    // The key route removed: silent input lets the slot sleep (after more than 2 blocks).
    send(&mut handle, &engine, &rig.session(inactive, false));
    run(&mut engine, &mut out, 8);
    let sleeping = rig.calls();
    run(&mut engine, &mut out, 4);
    assert_eq!(
        rig.calls(),
        sleeping,
        "a disconnected detector kept the slot awake"
    );

    // Key back: the very next block wakes it and it hears the key.
    send(&mut handle, &engine, &rig.session(inactive, true));
    run(&mut engine, &mut out, 1);
    assert_eq!(
        rig.calls(),
        sleeping + 1,
        "a hot key did not wake the idle slot"
    );
    assert!((rig.key() - key).abs() < 1e-6, "{} {key}", rig.key());

    // Bypassed: the key does not call it.
    handle
        .send(Command::SetTrack {
            track: TrackId(10),
            change: TrackChange::InsertBypass {
                insert: InsertId(1),
                bypass: true,
            },
        })
        .unwrap();
    run(&mut engine, &mut out, 1);
    let bypassed = rig.calls();
    run(&mut engine, &mut out, 6);
    assert_eq!(
        rig.calls(),
        bypassed,
        "a bypassed keyed insert was still processed"
    );
}

// ---------------------------------------------------------------------------------------------
// Song loop with ragged device blocks
// ---------------------------------------------------------------------------------------------

/// Device block sizes of the legacy fixture (`512, 17, 495, 512, 1, 511, 512`).
const RAGGED: [u32; 7] = [512, 17, 495, 512, 1, 511, 512];

/// Loops `[start, end)` beats and plays `frames` output frames in [`RAGGED`] blocks.
fn play_ragged(desc: &SessionDesc, start: f64, end: f64, frames: usize) -> Vec<Vec<f32>> {
    let (mut engine, mut handle) = engine(512);
    send(&mut handle, &engine, desc);
    handle
        .transport(TransportCommand::SetLoop {
            start_beats: start,
            end_beats: end,
        })
        .unwrap();
    handle
        .transport(TransportCommand::SetLoopEnabled(true))
        .unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut out = AudioBuffer::new(2, 512);
    let mut blocks = Vec::new();
    let mut total = 0usize;
    let mut i = 0usize;
    while total < frames {
        let size = RAGGED[i % RAGGED.len()];
        let b = block(&mut engine, &mut out, size);
        total += size as usize;
        blocks.push(b[0].clone());
        i += 1;
    }
    blocks
}

#[test]
fn arrangement_audio_keeps_playing_through_short_loop_segments() {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "Audio");
    track.audio_clips.push(dc_clip(0.0, 4.0, 0.2));
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    // A one-beat loop (24000 frames): 8 wraps in 200000 frames, landing on every block size.
    let blocks = play_ragged(&desc, 0.0, 1.0, 200_000);
    let quietest = blocks
        .iter()
        .skip(2)
        .map(|b| b.iter().fold(0.0f32, |a, s| a.max(s.abs())))
        .fold(f32::MAX, f32::min);
    assert!(
        quietest > 0.01,
        "a loop segment became silent: block peak {quietest}"
    );
}

/// Replaces the signal with a ramp of the timeline position: -0.75 at frame 24000 rising to
/// +0.75 at frame 36000 (the loop end), so a wrap is a 1.5 step and the signal is smooth
/// elsewhere.
struct LoopRamp;

impl Processor for LoopRamp {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        let position = ctx.transport.position.0;
        for ch in 0..ctx.main.num_channels() {
            for (i, s) in ctx.main.channel_mut(ch).iter_mut().enumerate() {
                let t = ((position + i as i64) as f32 - 24_000.0) / 12_000.0;
                *s = -0.75 + 1.5 * t.clamp(0.0, 1.0);
            }
        }
        ProcessStatus::Continue
    }
}

#[test]
fn the_loop_bridge_removes_the_wrap_step_with_ragged_blocks() {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "Ramp");
    track.audio_clips.push(dc_clip(0.0, 8.0, 0.0));
    track.inserts.push(InsertDesc::new(
        InsertId(1),
        Arc::new(|| Box::new(LoopRamp)),
        BusLayout::stereo_effect(),
    ));
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    // Loop beats 1..1.5 = frames 24000..36000; wraps at output frames 36000, 48000, 60000.
    let output: Vec<f32> = play_ragged(&desc, 1.0, 1.5, 64_000).concat();
    let gain = output[35_999] / 0.75;
    assert!(gain > 0.3, "track gain {gain}");
    for wrap in [36_000usize, 48_000, 60_000] {
        // Unbridged, the output would fall by 1.5 x gain in one frame.
        let before = output[wrap - 1];
        let after = output[wrap + 200];
        assert!(
            before - after > 1.4 * gain,
            "wrap {wrap}: {before} -> {after}"
        );
        let step = (wrap - 2..wrap + 200)
            .map(|n| (output[n + 1] - output[n]).abs())
            .fold(0.0f32, f32::max);
        assert!(step < 0.04, "wrap {wrap}: largest step {step}");
    }
}

// ---------------------------------------------------------------------------------------------
// Rapid live note-on/off/on reaches the instrument uncoalesced
// ---------------------------------------------------------------------------------------------

/// Records the note events it receives: count and the order (2 bits each: 1 on, 2 off).
struct NoteProbe {
    notes: Arc<AtomicUsize>,
    order: Arc<AtomicU32>,
    frames: Arc<AtomicU32>,
}

impl Processor for NoteProbe {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for e in ctx.events_in {
            let code = match e.body {
                EventBody::NoteOn { key: 60, .. } => 1,
                EventBody::NoteOff { key: 60, .. } => 2,
                _ => continue,
            };
            self.notes.fetch_add(1, Ordering::Relaxed);
            let order = self.order.load(Ordering::Relaxed);
            self.order.store((order << 2) | code, Ordering::Relaxed);
        }
        self.frames.store(ctx.frames, Ordering::Relaxed);
        ProcessStatus::Continue
    }
}

#[test]
fn rapid_live_note_on_off_on_reaches_the_instrument_in_order() {
    let notes = Arc::new(AtomicUsize::new(0));
    let order = Arc::new(AtomicU32::new(0));
    let frames = Arc::new(AtomicU32::new(0));
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Instrument, "Pads");
    let (n, o, f) = (Arc::clone(&notes), Arc::clone(&order), Arc::clone(&frames));
    track.inserts.push(InsertDesc::new(
        InsertId(1),
        Arc::new(move || {
            Box::new(NoteProbe {
                notes: Arc::clone(&n),
                order: Arc::clone(&o),
                frames: Arc::clone(&f),
            })
        }),
        BusLayout::stereo_instrument(),
    ));
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    let (mut engine, mut handle) = engine(1024);
    send(&mut handle, &engine, &desc);
    handle.transport(TransportCommand::Play).unwrap();
    let mut out = AudioBuffer::new(2, 1024);
    block(&mut engine, &mut out, 127);
    let mut sender = handle.live_midi_sender();
    let event = |body| LiveMidiEvent {
        track: TrackId(10),
        body,
        host_time_ns: 0,
        port: 0,
    };
    let on = |velocity| EventBody::NoteOn {
        channel: 0,
        key: 60,
        velocity,
        note_id: -1,
        tuning: 0.0,
    };
    assert!(sender.send(event(on(100.0 / 127.0))));
    assert!(sender.send(event(EventBody::NoteOff {
        channel: 0,
        key: 60,
        velocity: 0.0,
        note_id: -1,
    })));
    assert!(sender.send(event(on(110.0 / 127.0))));
    block(&mut engine, &mut out, 127);
    assert_eq!(
        notes.load(Ordering::Relaxed),
        3,
        "rapid note-on/off/on was coalesced or lost"
    );
    assert_eq!(
        order.load(Ordering::Relaxed),
        0b01_10_01,
        "events reordered"
    );
    assert_eq!(
        frames.load(Ordering::Relaxed),
        127,
        "instrument got the wrong block length"
    );
    // Short per-call blocks reach the instrument at their own length.
    for size in [1u32, 512, 13, 256] {
        block(&mut engine, &mut out, size);
        assert_eq!(frames.load(Ordering::Relaxed), size);
    }
}

// ---------------------------------------------------------------------------------------------
// A multi-output instrument gets its buses at the block's length
// ---------------------------------------------------------------------------------------------

/// A multi-output instrument (stereo main 0.1, stereo aux 0.25, mono aux 0.5) that records what
/// its last call gave it: `[block length, main channels, main frames, aux buses, aux 1
/// channels, aux 1 frames, aux 2 channels, aux 2 frames]`.
struct MultiOutProbe {
    seen: Arc<[AtomicU32; 8]>,
}

impl Processor for MultiOutProbe {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        ctx.main.fill(0.1);
        let mut values = [
            ctx.frames,
            ctx.main.num_channels() as u32,
            ctx.main.frames() as u32,
            ctx.aux_outputs.len() as u32,
            0,
            0,
            0,
            0,
        ];
        for (k, (bus, level)) in ctx.aux_outputs.iter_mut().zip([0.25, 0.5]).enumerate() {
            bus.fill(level);
            values[4 + 2 * k] = bus.num_channels() as u32;
            values[5 + 2 * k] = bus.frames() as u32;
        }
        for (slot, value) in self.seen.iter().zip(values) {
            slot.store(value, Ordering::Relaxed);
        }
        ProcessStatus::Continue
    }
}

/// 1.x (a 4-channel instrument gets 4 channels and the call's block
/// length). Rust has no 4-channel main bus: a multi-output instrument has a stereo main output
/// and auxiliary output buses. On every call it gets the stereo main buffer and each of its
/// auxiliary buses at its own channel count (stereo, mono), all at the block length of the
/// call, and what it writes there reaches the master (its own track plus a track tapping the
/// stereo auxiliary bus: 0.1 + 0.25).
#[test]
fn a_multi_output_instrument_gets_its_buses_at_their_channel_counts_and_the_calls_block_length() {
    use hyperion_core::{BusInfo, ChannelLayout};
    let seen: Arc<[AtomicU32; 8]> = Arc::new(Default::default());
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Instrument, "Multi");
    let probe = Arc::clone(&seen);
    track.inserts.push(InsertDesc::new(
        InsertId(1),
        Arc::new(move || {
            Box::new(MultiOutProbe {
                seen: Arc::clone(&probe),
            })
        }),
        BusLayout {
            inputs: Vec::new(),
            outputs: vec![
                BusInfo::main("Output", ChannelLayout::Stereo),
                BusInfo::aux("Out 2", ChannelLayout::Stereo),
                BusInfo::aux("Out 3", ChannelLayout::Mono),
            ],
        },
    ));
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    let mut tap = TrackDesc::new(TrackId(11), TrackKind::Bus, "Out 2");
    tap.aux_output_tap = Some(hyperion_engine::session::AuxOutputTap {
        source: TrackId(10),
        bus: 1,
    });
    desc.tracks.push(tap);
    desc.routes.push(RouteDesc::audio(TrackId(11), TrackId(0)));
    let (mut engine, mut handle) = engine(1024);
    send(&mut handle, &engine, &desc);
    handle.transport(TransportCommand::Play).unwrap();
    let mut out = AudioBuffer::new(2, 1024);
    for _ in 0..4 {
        block(&mut engine, &mut out, 256);
    }
    for size in [127u32, 1, 512, 13, 1024, 256] {
        let [left, right] = block(&mut engine, &mut out, size);
        let got: Vec<u32> = seen.iter().map(|v| v.load(Ordering::Relaxed)).collect();
        assert_eq!(
            got,
            [size, 2, size, 2, 2, size, 1, size],
            "block of {size} frames"
        );
        for (side, samples) in [left, right].iter().enumerate() {
            assert!(
                samples.iter().all(|s| (s - 0.35).abs() < 1e-5),
                "block of {size} frames, side {side}: {:?}",
                &samples[..samples.len().min(4)]
            );
        }
    }
}

/// Records the length of every call; an instrument (`level`) writes that level, an effect
/// passes its input.
struct FrameProbe {
    level: Option<f32>,
    /// Last call: `ctx.frames`, the main buffer's frames, and the number of calls.
    seen: Arc<[AtomicU32; 3]>,
}

impl Processor for FrameProbe {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        if let Some(level) = self.level {
            ctx.main.fill(level);
        }
        self.seen[0].store(ctx.frames, Ordering::Relaxed);
        self.seen[1].store(ctx.main.frames() as u32, Ordering::Relaxed);
        self.seen[2].fetch_add(1, Ordering::Relaxed);
        ProcessStatus::Continue
    }
}

fn frame_probe(id: u64, level: Option<f32>, seen: &Arc<[AtomicU32; 3]>) -> InsertDesc {
    let seen = Arc::clone(seen);
    InsertDesc::new(
        InsertId(id),
        Arc::new(move || {
            Box::new(FrameProbe {
                level,
                seen: Arc::clone(&seen),
            })
        }),
        if level.is_some() {
            BusLayout::stereo_instrument()
        } else {
            BusLayout::stereo_effect()
        },
    )
}

/// A delay effect that holds a two-second stereo line from `prepare` on and accounts for the
/// bytes it holds in `live` until it is dropped.
struct DelayLine {
    line: Vec<f32>,
    live: Arc<AtomicUsize>,
}

impl Processor for DelayLine {
    fn prepare(&mut self, info: &PrepareInfo) -> Result<(), ProcessorError> {
        self.live
            .fetch_sub(self.line.len() * size_of::<f32>(), Ordering::Relaxed);
        self.line = vec![0.0; 2 * 2 * info.sample_rate as usize];
        self.live
            .fetch_add(self.line.len() * size_of::<f32>(), Ordering::Relaxed);
        Ok(())
    }

    fn process(&mut self, _ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        ProcessStatus::Continue
    }
}

impl Drop for DelayLine {
    fn drop(&mut self) {
        self.live
            .fetch_sub(self.line.len() * size_of::<f32>(), Ordering::Relaxed);
    }
}

/// 1.x: an empty chain holds no delay memory, a Delay slot
/// prepares its line (2 * 96 000 * 4 bytes) and removing it frees it again. 2.0 has no
/// built-in slot types with their own memory ledger: an insert's memory is its processor's, so
/// what the engine must do is prepare the processor once and free it with the slot. A delay
/// holding 768 000 bytes is prepared off the audio thread when the session with it is sent;
/// a session without it hands the instance back, and once the engine's garbage is collected
/// nothing is held.
#[test]
fn a_removed_delay_slot_frees_its_line() {
    let live = Arc::new(AtomicUsize::new(0));
    let session = |with_delay: bool| {
        let mut desc = SessionDesc::with_master();
        let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "Delay");
        track.audio_clips.push(dc_clip(0.0, 64.0, 0.25));
        if with_delay {
            let live = Arc::clone(&live);
            track.inserts.push(InsertDesc::new(
                InsertId(1),
                Arc::new(move || {
                    Box::new(DelayLine {
                        line: Vec::new(),
                        live: Arc::clone(&live),
                    })
                }),
                BusLayout::stereo_effect(),
            ));
        }
        desc.tracks.push(track);
        desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
        desc
    };
    let (mut engine, mut handle) = engine(256);
    let mut out = AudioBuffer::new(2, 256);
    send(&mut handle, &engine, &session(false));
    handle.transport(TransportCommand::Play).unwrap();
    for _ in 0..4 {
        block(&mut engine, &mut out, 256);
    }
    assert_eq!(live.load(Ordering::Relaxed), 0, "empty chain");

    send(&mut handle, &engine, &session(true));
    for _ in 0..4 {
        block(&mut engine, &mut out, 256);
    }
    handle.collect_garbage();
    assert_eq!(live.load(Ordering::Relaxed), 2 * 96_000 * 4, "delay slot");

    send(&mut handle, &engine, &session(false));
    for _ in 0..4 {
        block(&mut engine, &mut out, 256);
    }
    handle.collect_garbage();
    assert_eq!(live.load(Ordering::Relaxed), 0, "slot removed");
}

/// 1.x: the per-clip render of an instrument (for a clip's own effects) honours every call's block
/// length (1, 512, 13, 256). In 2.0 a MIDI
/// clip's chain processes what the track's instrument plays for that clip: while the clip
/// plays, the instrument and the clip's chain slot are each called once per block with the
/// block's exact length, and the instrument's level reaches the master on every frame.
#[test]
fn a_midi_clip_chain_and_its_instrument_get_every_calls_block_length() {
    let instrument: Arc<[AtomicU32; 3]> = Arc::new(Default::default());
    let slot: Arc<[AtomicU32; 3]> = Arc::new(Default::default());
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Instrument, "Clip FX");
    track.inserts.push(frame_probe(1, Some(0.25), &instrument));
    track.midi_clips.push(MidiClipDesc {
        id: 1,
        start_beats: 0.0,
        length_beats: 64.0,
        ..MidiClipDesc::default()
    });
    track.midi_clip_chains.push(ClipChainDesc {
        clip: 0,
        inserts: vec![frame_probe(2, None, &slot)],
        bypassed: false,
        mix: 1.0,
        input_gain: 1.0,
        output_gain: 1.0,
        slot_lanes: Vec::new(),
    });
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    let (mut engine, mut handle) = engine(1024);
    send(&mut handle, &engine, &desc);
    handle.transport(TransportCommand::Play).unwrap();
    let mut out = AudioBuffer::new(2, 1024);
    for _ in 0..4 {
        block(&mut engine, &mut out, 256);
    }
    let calls = |probe: &Arc<[AtomicU32; 3]>| probe[2].load(Ordering::Relaxed);
    for size in [1u32, 512, 13, 256, 1, 512, 13, 256] {
        let before = (calls(&instrument), calls(&slot));
        let [left, right] = block(&mut engine, &mut out, size);
        for (name, probe, earlier) in [
            ("instrument", &instrument, before.0),
            ("clip chain slot", &slot, before.1),
        ] {
            assert_eq!(calls(probe), earlier + 1, "{name}, block of {size}");
            assert_eq!(
                [
                    probe[0].load(Ordering::Relaxed),
                    probe[1].load(Ordering::Relaxed)
                ],
                [size, size],
                "{name}, block of {size}"
            );
        }
        for samples in [left, right] {
            assert!(
                samples.iter().all(|s| (s - 0.25).abs() < 1e-6),
                "block of {size}: {:?}",
                &samples[..samples.len().min(4)]
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// MIDI clip MPE member exhaustion is contained
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct AllocNote {
    start: f64,
    length: f64,
    key: u8,
    channel: u8,
    expressive: bool,
    suppressed: bool,
}

impl hyperion_midi::mpe::MpeAllocNote for AllocNote {
    fn start_beat(&self) -> f64 {
        self.start
    }
    fn length_beats(&self) -> f64 {
        self.length
    }
    fn pitch(&self) -> u8 {
        self.key
    }
    fn channel(&self) -> u8 {
        self.channel
    }
    fn has_expression(&self) -> bool {
        self.expressive
    }
    fn set_channel(&mut self, channel: u8) {
        self.channel = channel;
    }
    fn set_expression_suppressed(&mut self, suppressed: bool) {
        self.suppressed = suppressed;
    }
}

#[test]
fn seventeen_overlapping_expressive_notes_suppress_four_without_stealing_a_channel() {
    // 17 expressive notes at once (legacy channel 2 = wire 1), one ordinary note on legacy
    // channel 3 (wire 2): 14 members minus the ordinary one leave 13, so 4 overflow.
    let mut notes: Vec<AllocNote> = (0..17u8)
        .map(|i| AllocNote {
            start: 0.0,
            length: 0.5,
            key: 48 + i,
            channel: 1,
            expressive: true,
            suppressed: false,
        })
        .collect();
    notes.push(AllocNote {
        start: 0.0,
        length: 0.5,
        key: 40,
        channel: 2,
        expressive: false,
        suppressed: false,
    });
    hyperion_midi::mpe::allocate_member_channels(&mut notes);
    let mut used = [false; 16];
    let mut suppressed = 0;
    for note in &notes[..17] {
        if note.suppressed {
            suppressed += 1;
            assert_eq!(note.channel, 0, "overflow left its safe master channel");
            continue;
        }
        let ch = usize::from(note.channel);
        assert!(
            (1..16).contains(&ch) && ch != 2 && ch != 9 && !used[ch],
            "member {ch} stole the ordinary/drum channel or a busy member"
        );
        used[ch] = true;
    }
    assert_eq!(suppressed, 4, "member exhaustion was not contained");
    assert!(used[15], "legacy channel 16 was not used");
    assert_eq!(notes[17].channel, 2, "the ordinary note was moved");
    assert!(!notes[17].suppressed);
}

// ---------------------------------------------------------------------------------------------
// A suppressed MPE note sounds without bending anything
// ---------------------------------------------------------------------------------------------

/// Note-ons and expression events (bend, controllers, pressure) of a one-note clip on legacy
/// channel `channel`, `expressive` as the allocator left it, with or without an expression entry
/// (a static bend and pressure).
fn expression_events(expressive: bool, channel: u8, entry: bool) -> (usize, Vec<EventBody>) {
    let mut clip = MidiClipDesc {
        id: 1,
        start_beats: 0.0,
        length_beats: 1.0,
        notes: vec![MidiNoteDesc {
            start_beats: 0.0,
            length_beats: 0.5,
            key: 64,
            channel,
            expressive,
            ..MidiNoteDesc::default()
        }],
        ..MidiClipDesc::default()
    };
    if entry {
        clip.expressions.push(NoteExpressionDesc {
            note: 0,
            pitch_bend: 0.5,
            pressure: 0.7,
            ..NoteExpressionDesc::default()
        });
    }
    let compiled = compile(&tempo(), &[clip]);
    let mut player = MidiClipPlayer::new();
    let mut out = EventBuffer::with_capacity(4096);
    let mut onsets = 0;
    let mut expression = Vec::new();
    let mut position = 0i64;
    while position < 48_000 {
        out.clear();
        player.render(&compiled, position, 512, 0, position == 0, &mut out);
        for e in out.as_slice() {
            match e.body {
                EventBody::NoteOn { .. } => onsets += 1,
                EventBody::PitchBend { .. }
                | EventBody::ControlChange { .. }
                | EventBody::ChannelPressure { .. }
                | EventBody::NoteExpression { .. } => expression.push(e.body),
                _ => {}
            }
        }
        position += 512;
    }
    (onsets, expression)
}

#[test]
fn a_suppressed_mpe_note_sounds_without_bending_the_ordinary_channel() {
    // What the player sends for a plain note without any expression (its own housekeeping).
    let (onsets, plain) = expression_events(false, 1, false);
    assert_eq!(onsets, 1);
    // Reference: the note on a member channel plays its expression on top of that.
    let (onsets, member) = expression_events(true, 2, true);
    assert_eq!(onsets, 1);
    let bends = |events: &[EventBody]| {
        events
            .iter()
            .filter(|b| {
                matches!(
                    b,
                    EventBody::PitchBend { .. } | EventBody::ChannelPressure { .. }
                )
            })
            .count()
    };
    assert!(
        bends(&member) > bends(&plain),
        "the expressive reference sent no expression: {member:?}"
    );
    // Overflow (suppressed: back on the master channel, not expressive, curves kept): audible,
    // and nothing beyond the plain note's events reaches the channel.
    let (onsets, overflow) = expression_events(false, 1, true);
    assert_eq!(onsets, 1, "MPE overflow muted the note");
    assert_eq!(overflow, plain, "MPE overflow modulated an ordinary voice");
}

// ---------------------------------------------------------------------------------------------
// Whole-project MIDI export
// ---------------------------------------------------------------------------------------------

#[test]
fn whole_project_midi_export_round_trips_and_never_replaces_a_file_on_failure() {
    use hyperion_midi::interchange::{
        ExportError, ExportSnapshot, Note, NoteTrack, import_bytes, write_project_file,
    };
    use hyperion_midi::project_bundle::{ClipNote, append_clip};
    use hyperion_midi::smf::{Division, MidiFile};

    let cn = |beat, length, key, velocity, channel| ClipNote {
        beat,
        length,
        key,
        velocity,
        channel,
    };
    let mut count = 0usize;
    let mut melody = NoteTrack {
        name: "Melody / verse".into(),
        channel: 2,
        ..NoteTrack::default()
    };
    append_clip(
        &mut melody,
        &[cn(-0.5, 1.0, 60, 90, 2), cn(2.0, 3.0, 67, 80, 2)],
        12.0,
        4.0,
        0.0,
        0.0,
        &mut count,
    )
    .unwrap();
    let spans: Vec<(f64, f64)> = melody.notes.iter().map(|n| (n.beat, n.length)).collect();
    assert_eq!(
        spans,
        [(12.0, 0.5), (14.0, 2.0)],
        "crop lost pickup/final note"
    );

    let mut drums = NoteTrack {
        name: "Drum pattern".into(),
        channel: 10,
        ..NoteTrack::default()
    };
    append_clip(
        &mut drums,
        &[cn(0.0, 0.25, 36, 100, 10), cn(1.0, 0.25, 38, 75, 10)],
        20.0,
        5.0,
        2.0,
        0.5,
        &mut count,
    )
    .unwrap();
    let beats: Vec<f64> = drums.notes.iter().map(|n| n.beat).collect();
    assert_eq!(
        beats,
        [21.5, 23.5, 20.5, 22.5, 24.5],
        "pattern cycles misplaced"
    );
    assert_eq!(count, 7);

    let snapshot = ExportSnapshot {
        bpm: 94.0,
        numerator: 7,
        denominator: 8,
        tracks: vec![melody, drums],
    };
    let dir = std::env::temp_dir().join(format!("hyperion-legacy-sweeps-a-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("project.mid");
    write_project_file(&snapshot, &path, &|| false, true).unwrap();
    let bytes = std::fs::read(&path).unwrap();

    let read = import_bytes(&bytes, "project").unwrap();
    assert_eq!(read.len(), 2, "tracks did not reopen separately");
    assert_eq!(read[0].name, "Melody / verse");
    assert_eq!((read[0].channel, read[1].channel), (2, 10));
    assert_eq!((read[0].notes.len(), read[1].notes.len()), (2, 5));
    let mut drum_beats: Vec<f64> = read[1].notes.iter().map(|n| n.beat).collect();
    drum_beats.sort_by(f64::total_cmp);
    assert_eq!(
        drum_beats,
        [20.5, 21.5, 22.5, 23.5, 24.5],
        "tempo rescaled beats"
    );

    let file = MidiFile::read(&bytes).unwrap();
    assert_eq!(file.division, Division::Ppq(960));
    let tempo_us = file.tracks[0]
        .events
        .iter()
        .find_map(|e| e.kind.as_tempo())
        .unwrap();
    assert!(
        (f64::from(tempo_us) * 1e-6 - 60.0 / 94.0).abs() < 1e-6,
        "{tempo_us}"
    );
    let meter = file.tracks[0]
        .events
        .iter()
        .find_map(|e| e.kind.as_time_signature())
        .unwrap();
    assert_eq!(meter, (7, 8));

    // Failures leave the existing file byte for byte.
    let mut invalid = snapshot.clone();
    invalid.tracks[0].notes[0].length = f64::NAN;
    assert_eq!(
        write_project_file(&invalid, &path, &|| false, true).unwrap_err(),
        ExportError::InvalidData
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert_eq!(
        write_project_file(&snapshot, &path, &|| true, true).unwrap_err(),
        ExportError::Cancelled
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let empty = ExportSnapshot {
        tracks: Vec::new(),
        ..snapshot.clone()
    };
    assert_eq!(
        write_project_file(&empty, &path, &|| false, true).unwrap_err(),
        ExportError::NothingToExport
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);

    // Overlapping same-pitch notes and a 1-millibeat retrigger export.
    let mut overlap = snapshot.clone();
    let n = |beat, length, velocity| Note {
        beat,
        length,
        key: 60,
        velocity,
        channel: 2,
    };
    overlap.tracks[0].notes = vec![n(0.0, 4.0, 100), n(1.0, 1.0, 80), n(4.0, 0.001, 75)];
    write_project_file(&overlap, &path, &|| false, true).unwrap();
    let file = MidiFile::read(&std::fs::read(&path).unwrap()).unwrap();
    let onsets = file.tracks[1]
        .events
        .iter()
        .filter(|e| {
            matches!(
                e.kind,
                hyperion_midi::smf::TrackEventKind::Midi {
                    status: 0x91,
                    data2: 1..,
                    ..
                }
            )
        })
        .count();
    assert_eq!(onsets, 3, "an overlapping or retriggered note was dropped");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------------------------
// Failing inserts, their replacements and the dry fallback
// ---------------------------------------------------------------------------------------------

/// Multiplies its input by `gain`; while `failing` is on it silences its output and reports
/// an error (a crashed plug-in). An instrument (`gain` 0) outputs `level` instead.
struct FlakyGain {
    gain: f32,
    level: f32,
    failing: Arc<AtomicBool>,
}

impl Processor for FlakyGain {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        if self.failing.load(Ordering::Relaxed) {
            ctx.main.clear();
            return ProcessStatus::Error;
        }
        for ch in 0..ctx.main.num_channels() {
            for s in ctx.main.channel_mut(ch).iter_mut() {
                *s = *s * self.gain + self.level;
            }
        }
        ProcessStatus::Continue
    }
}

fn flaky_insert(id: u64, gain: f32, level: f32, failing: &Arc<AtomicBool>) -> InsertDesc {
    let switch = Arc::clone(failing);
    let layout = if gain == 0.0 {
        BusLayout::stereo_instrument()
    } else {
        BusLayout::stereo_effect()
    };
    InsertDesc::new(
        InsertId(id),
        Arc::new(move || {
            Box::new(FlakyGain {
                gain,
                level,
                failing: Arc::clone(&switch),
            })
        }),
        layout,
    )
}

/// Refuses its configuration (a replacement that fails to prepare).
struct RefusesToPrepare;

impl Processor for RefusesToPrepare {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Err(ProcessorError::Other("cannot activate".into()))
    }

    fn process(&mut self, _ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        ProcessStatus::Continue
    }
}

/// Track 10 with a DC 0.25 clip and `insert`, either on the track or in the clip's chain.
fn dc_insert_session(insert: InsertDesc, in_clip_chain: bool) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "Faulty");
    track.audio_clips.push(dc_clip(0.0, 64.0, 0.25));
    if in_clip_chain {
        track.clip_chains.push(ClipChainDesc {
            clip: 0,
            inserts: vec![insert],
            bypassed: false,
            mix: 1.0,
            input_gain: 1.0,
            output_gain: 1.0,
            slot_lanes: Vec::new(),
        });
    } else {
        track.inserts.push(insert);
    }
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    desc
}

/// Sends `desc` and returns its plan's meters.
fn send_metered(
    handle: &mut EngineHandle,
    engine: &Engine,
    desc: &SessionDesc,
) -> Arc<hyperion_engine::plan::MeterBank> {
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(desc, &tempo(), &PlanConfig::for_engine(engine.config()))
        .expect("compile");
    let meters = plan.meters();
    handle.send_session(&mut compiler, plan).expect("send");
    meters
}

/// Left channel of `blocks` blocks of 256 frames, appended to `signal`.
fn play_into(engine: &mut Engine, out: &mut AudioBuffer, blocks: usize, signal: &mut Vec<f32>) {
    for _ in 0..blocks {
        signal.extend_from_slice(&block(engine, out, 256)[0]);
    }
}

/// Largest step between neighbouring samples of `signal`.
fn largest_step(signal: &[f32]) -> f32 {
    signal
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0f32, f32::max)
}

/// Plays `desc` 20 blocks, fails insert 1 for 4 and returns the left channel and the insert's
/// error count.
fn failing_run(desc: &SessionDesc, failing: &AtomicBool) -> (Vec<f32>, Option<u64>) {
    let (mut engine, mut handle) = engine(256);
    let meters = send_metered(&mut handle, &engine, desc);
    handle.transport(TransportCommand::Play).unwrap();
    let mut out = AudioBuffer::new(2, 256);
    let mut signal = Vec::new();
    play_into(&mut engine, &mut out, 20, &mut signal);
    failing.store(true, Ordering::Relaxed);
    play_into(&mut engine, &mut out, 4, &mut signal);
    failing.store(false, Ordering::Relaxed);
    (signal, meters.insert_errors(InsertId(1)))
}

/// As in 1.x, with MIX 0, 0.25 and 1: a working insert at
/// mix `m` plays `dry * (1 + m)` (it doubles its input); when it fails the slot falls back to
/// the dry signal at every mix, on a track insert and on a clip chain slot. At mix 0 the dry
/// signal never even dips; at the other mixes the failed block crosses over without a click.
#[test]
fn a_failing_insert_falls_back_to_the_dry_signal_at_every_mix() {
    for in_clip_chain in [false, true] {
        let bypassed = {
            let mut insert = flaky_insert(1, 2.0, 0.0, &Arc::new(AtomicBool::new(false)));
            insert.bypass = true;
            failing_run(
                &dc_insert_session(insert, in_clip_chain),
                &AtomicBool::new(false),
            )
            .0
        };
        let dry = bypassed[20 * 256 - 1];
        assert!(dry > 0.1, "dry level {dry}");
        for mix in [0.0f32, 0.25, 1.0] {
            let label = format!("mix {mix}, clip chain {in_clip_chain}");
            let failing = Arc::new(AtomicBool::new(false));
            let mut insert = flaky_insert(1, 2.0, 0.0, &failing);
            insert.mix = mix;
            let (signal, errors) = failing_run(&dc_insert_session(insert, in_clip_chain), &failing);
            let block = |n: usize| &signal[n * 256..(n + 1) * 256];
            let steady = signal[20 * 256 - 1];
            assert!(
                (steady - dry * (1.0 + mix)).abs() < 1e-5,
                "{label}: working level {steady}, dry {dry}"
            );
            assert_eq!(errors, Some(4), "{label}");
            // Dry from the end of the first failed block's successor on.
            assert!(
                (block(21)[255] - dry).abs() < 1e-5,
                "{label}: {}",
                block(21)[255]
            );
            assert!(
                block(22)
                    .iter()
                    .chain(block(23))
                    .all(|s| (s - dry).abs() < 1e-5),
                "{label}: the failing slot did not pass the dry signal"
            );
            if mix == 0.0 {
                assert!(
                    signal[20 * 256..].iter().all(|s| (s - dry).abs() < 1e-5),
                    "{label}: a failure of a slot at mix 0 changed the dry signal"
                );
            }
            let step = largest_step(&signal[20 * 256 - 1..]);
            assert!(
                step <= steady / 96.0 + 1e-5,
                "{label}: step {step} across the failure"
            );
        }
    }
}

/// 1.x (instrument route): a failing instrument fades to silence and
/// stays silent while it keeps failing.
#[test]
fn a_failing_instrument_goes_silent_and_stays_silent() {
    let failing = Arc::new(AtomicBool::new(false));
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Instrument, "Synth");
    track.inserts.push(flaky_insert(1, 0.0, 0.2, &failing));
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    let (mut engine, mut handle) = engine(256);
    let meters = send_metered(&mut handle, &engine, &desc);
    handle.transport(TransportCommand::Play).unwrap();
    let mut out = AudioBuffer::new(2, 256);
    let mut signal = Vec::new();
    play_into(&mut engine, &mut out, 20, &mut signal);
    let level = signal[20 * 256 - 1];
    assert!(level > 0.1, "{level}");
    failing.store(true, Ordering::Relaxed);
    play_into(&mut engine, &mut out, 12, &mut signal);
    // The first failed block fades out within it, then nothing.
    assert_eq!(signal[21 * 256 - 1], 0.0);
    assert!(
        signal[21 * 256..].iter().all(|s| *s == 0.0),
        "a failing instrument passed something"
    );
    assert_eq!(meters.insert_errors(InsertId(1)), Some(12));
    assert!(largest_step(&signal[20 * 256 - 1..]) <= level / 96.0 + 1e-5);
}

/// As in 1.x: while one track's instrument fails every
/// block, the other tracks keep playing in time. A failing instrument track and a 0.1 audio
/// track: the master plays exactly the audio track's own level on every frame after the
/// failure's fade block, every block is processed, and 400 blocks of 256 frames (2.1 s of
/// audio) take well under their real-time length.
#[test]
fn other_tracks_keep_playing_in_time_while_an_instrument_fails() {
    let failing = Arc::new(AtomicBool::new(false));
    let session = |with_synth: bool| {
        let mut desc = SessionDesc::with_master();
        if with_synth {
            let mut synth = TrackDesc::new(TrackId(10), TrackKind::Instrument, "Synth");
            synth.inserts.push(flaky_insert(1, 0.0, 0.2, &failing));
            desc.tracks.push(synth);
            desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
        }
        let mut audio = TrackDesc::new(TrackId(11), TrackKind::Audio, "Audio");
        audio.audio_clips.push(dc_clip(0.0, 64.0, 0.1));
        desc.tracks.push(audio);
        desc.routes.push(RouteDesc::audio(TrackId(11), TrackId(0)));
        desc
    };
    let (mut engine, mut handle) = engine(256);
    let mut out = AudioBuffer::new(2, 256);
    let mut signal = Vec::new();
    // The audio track alone.
    send(&mut handle, &engine, &session(false));
    handle.transport(TransportCommand::Play).unwrap();
    play_into(&mut engine, &mut out, 8, &mut signal);
    let alone = signal[8 * 256 - 1];
    assert!(alone > 0.05, "{alone}");

    let meters = send_metered(&mut handle, &engine, &session(true));
    play_into(&mut engine, &mut out, 8, &mut signal);
    assert!(signal[16 * 256 - 1] > alone + 0.1, "the synth plays");
    failing.store(true, Ordering::Relaxed);
    let started = std::time::Instant::now();
    play_into(&mut engine, &mut out, 400, &mut signal);
    let took = started.elapsed();
    // The first failed block fades the synth out; from the next one on, the audio track alone.
    assert_eq!(signal.len(), 416 * 256, "every block was processed");
    assert!(
        signal[17 * 256..].iter().all(|s| (s - alone).abs() < 1e-6),
        "the audio track's level changed while the synth failed"
    );
    assert_eq!(meters.insert_errors(InsertId(1)), Some(400));
    let real_time = std::time::Duration::from_secs_f64(400.0 * 256.0 / SR);
    assert!(took < real_time / 2, "{took:?} for {real_time:?} of audio");
}

/// 1.x: a faulted insert is replaced. A replacement that fails to
/// prepare is skipped and named and its slot passes the dry signal; a fresh replacement (a new
/// insert in the same slot) starts without the old one's error count and plays its own output
/// instead of staying bypassed; when it fails it is counted on its own.
#[test]
fn a_replacement_of_a_faulted_insert_starts_clean_and_plays() {
    let failing = Arc::new(AtomicBool::new(false));
    let (mut engine, mut handle) = engine(256);
    let meters = send_metered(
        &mut handle,
        &engine,
        &dc_insert_session(flaky_insert(1, 2.0, 0.0, &failing), false),
    );
    handle.transport(TransportCommand::Play).unwrap();
    let mut out = AudioBuffer::new(2, 256);
    let mut signal = Vec::new();
    play_into(&mut engine, &mut out, 20, &mut signal);
    let doubled = signal[20 * 256 - 1];
    failing.store(true, Ordering::Relaxed);
    play_into(&mut engine, &mut out, 4, &mut signal);
    let dry = signal[24 * 256 - 1];
    assert!((dry * 2.0 - doubled).abs() < 1e-5, "{dry} {doubled}");
    assert_eq!(meters.insert_errors(InsertId(1)), Some(4));

    // A replacement whose prepare fails: skipped, named, and the slot stays dry.
    let refusing = InsertDesc::new(
        InsertId(3),
        Arc::new(|| Box::new(RefusesToPrepare)),
        BusLayout::stereo_effect(),
    );
    let mut compiler = SessionCompiler::new();
    let plan = compiler
        .compile(
            &dc_insert_session(refusing, false),
            &tempo(),
            &PlanConfig::for_engine(engine.config()),
        )
        .expect("compile");
    let skipped: Vec<(TrackId, InsertId)> = plan
        .skipped_inserts()
        .iter()
        .map(|s| (s.track, s.insert))
        .collect();
    assert_eq!(skipped, [(TrackId(10), InsertId(3))]);
    let refused_meters = plan.meters();
    handle.send_session(&mut compiler, plan).expect("send");
    play_into(&mut engine, &mut out, 8, &mut signal);
    assert!(
        signal[28 * 256..].iter().all(|s| (s - dry).abs() < 1e-5),
        "the slot of a refused replacement did not pass the dry signal"
    );
    // The refused replacement is never installed. 2.0 reports it through
    // the plan's skipped list (above) instead of keeping the old insert's fault flag: the
    // running plan keeps the slot's id but runs nothing in it, so it never counts an error
    // (meters belong to their plan; the old plan's bank no longer moves).
    assert_eq!(refused_meters.insert_errors(InsertId(3)), Some(0));
    assert!(refused_meters.failed_inserts().is_empty());
    assert_eq!(
        meters.insert_errors(InsertId(1)),
        Some(4),
        "the old record is kept as it was"
    );

    // A fresh replacement: no inherited errors, its own (doubled) output.
    let fresh_failing = Arc::new(AtomicBool::new(false));
    let meters = send_metered(
        &mut handle,
        &engine,
        &dc_insert_session(flaky_insert(2, 2.0, 0.0, &fresh_failing), false),
    );
    play_into(&mut engine, &mut out, 8, &mut signal);
    assert_eq!(meters.insert_errors(InsertId(2)), Some(0));
    assert!(meters.failed_inserts().is_empty());
    assert!(
        signal[32 * 256..]
            .iter()
            .all(|s| (s - doubled).abs() < 1e-5),
        "the replacement stayed bypassed: {}",
        signal[signal.len() - 1]
    );
    fresh_failing.store(true, Ordering::Relaxed);
    play_into(&mut engine, &mut out, 2, &mut signal);
    assert_eq!(meters.insert_errors(InsertId(2)), Some(2));
    // No click from the failures (the session swaps themselves change the slot at once).
    assert!(largest_step(&signal[20 * 256 - 1..32 * 256]) <= doubled / 96.0 + 1e-5);
    assert!(largest_step(&signal[32 * 256..]) <= doubled / 96.0 + 1e-5);
}

/// 1.x: clearing the slot of a failing insert drops its fault
/// record and its meter readings. The insert (keyed by a 0.4 track) fails; once a session
/// without it is playing, its plan has no error count, no failed insert, no key peak and no
/// key bus for it, and the track plays its dry input (within 1e-6).
#[test]
fn clearing_the_slot_of_a_failing_insert_drops_its_fault_record_and_meters() {
    let failing = Arc::new(AtomicBool::new(false));
    let session = |with_insert: bool| {
        let mut desc = SessionDesc::with_master();
        let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "Faulty");
        track.audio_clips.push(dc_clip(0.0, 64.0, 0.25));
        if with_insert {
            let mut insert = flaky_insert(1, 2.0, 0.0, &failing);
            insert.layout = BusLayout::stereo_effect_with_sidechain();
            track.inserts.push(insert);
        }
        desc.tracks.push(track);
        let mut key = TrackDesc::new(TrackId(11), TrackKind::Audio, "Key");
        key.audio_clips.push(dc_clip(0.0, 64.0, 0.4));
        desc.tracks.push(key);
        desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
        desc.routes.push(RouteDesc {
            kind: RouteKind::Sidechain,
            ..RouteDesc::audio(TrackId(11), TrackId(10))
        });
        desc
    };
    let (mut engine, mut handle) = engine(256);
    let mut out = AudioBuffer::new(2, 256);
    let mut signal = Vec::new();
    // The dry level of the track, without the insert.
    send(&mut handle, &engine, &session(false));
    handle.transport(TransportCommand::Play).unwrap();
    play_into(&mut engine, &mut out, 8, &mut signal);
    let dry = signal[8 * 256 - 1];
    assert!(dry > 0.1, "{dry}");

    let meters = send_metered(&mut handle, &engine, &session(true));
    play_into(&mut engine, &mut out, 8, &mut signal);
    assert!((signal[16 * 256 - 1] - 2.0 * dry).abs() < 1e-5);
    failing.store(true, Ordering::Relaxed);
    play_into(&mut engine, &mut out, 3, &mut signal);
    assert_eq!(meters.insert_errors(InsertId(1)), Some(3));
    assert_eq!(meters.failed_inserts(), [(InsertId(1), 3)]);
    assert!(meters.take_insert_key_peak(InsertId(1)).unwrap() > 0.1);
    assert_eq!(meters.insert_key_channels(InsertId(1)), Some(2));

    // The slot cleared.
    let meters = send_metered(&mut handle, &engine, &session(false));
    play_into(&mut engine, &mut out, 4, &mut signal);
    assert_eq!(meters.insert_errors(InsertId(1)), None);
    assert!(meters.failed_inserts().is_empty());
    assert_eq!(meters.take_insert_key_peak(InsertId(1)), None);
    assert_eq!(meters.insert_key_channels(InsertId(1)), None);
    assert!(
        signal[signal.len() - 3 * 256..]
            .iter()
            .all(|s| (s - dry).abs() < 1e-6),
        "the cleared slot left something behind: {}",
        signal[signal.len() - 1]
    );
}

/// Stores the tempo of every block it processes; fails (silent output, error) when `fail`.
struct TempoProbe {
    bpm: Arc<AtomicU64>,
    fail: bool,
}

impl Processor for TempoProbe {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        self.bpm
            .store(ctx.transport.tempo_bpm.to_bits(), Ordering::Relaxed);
        if self.fail {
            ctx.main.clear();
            ProcessStatus::Error
        } else {
            ProcessStatus::Continue
        }
    }
}

/// 1.x: every insert sees the block's tempo (137 bpm): a plain
/// insert, one with a sidechain bus and one that fails in that block.
#[test]
fn plain_keyed_and_failing_inserts_see_the_project_tempo() {
    let probes: Vec<Arc<AtomicU64>> = (0..3).map(|_| Arc::new(AtomicU64::new(0))).collect();
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Audio, "Clocked");
    track.audio_clips.push(dc_clip(0.0, 64.0, 0.25));
    for (i, layout) in [
        BusLayout::stereo_effect(),
        BusLayout::stereo_effect_with_sidechain(),
        BusLayout::stereo_effect(),
    ]
    .into_iter()
    .enumerate()
    {
        let bpm = Arc::clone(&probes[i]);
        track.inserts.push(InsertDesc::new(
            InsertId(i as u64 + 1),
            Arc::new(move || {
                Box::new(TempoProbe {
                    bpm: Arc::clone(&bpm),
                    fail: i == 2,
                })
            }),
            layout,
        ));
    }
    desc.tracks.push(track);
    let mut key = TrackDesc::new(TrackId(11), TrackKind::Audio, "Key");
    key.audio_clips.push(dc_clip(0.0, 64.0, 0.4));
    desc.tracks.push(key);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    desc.routes.push(RouteDesc::audio(TrackId(11), TrackId(0)));
    desc.routes.push(RouteDesc {
        kind: RouteKind::Sidechain,
        ..RouteDesc::audio(TrackId(11), TrackId(10))
    });
    let (mut engine, mut handle) = engine(256);
    send(&mut handle, &engine, &desc);
    handle
        .send(Command::SetTempoMap(Box::new(
            hyperion_engine::TempoMap::constant(SR, 137.0, hyperion_core::TimeSignature::COMMON),
        )))
        .unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut out = AudioBuffer::new(2, 256);
    for _ in 0..4 {
        block(&mut engine, &mut out, 256);
    }
    for (name, probe) in ["plain", "keyed", "failing"].iter().zip(&probes) {
        let bpm = f64::from_bits(probe.load(Ordering::Relaxed));
        assert_eq!(bpm, 137.0, "the {name} insert saw {bpm} bpm");
    }
}

/// Counts the "All notes off" controllers (sustain, all sound off, all notes off) it hears.
struct PanicCounter {
    controllers: Arc<AtomicUsize>,
}

impl Processor for PanicCounter {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for e in ctx.events_in {
            if let EventBody::ControlChange { controller, .. } = e.body
                && matches!(controller, 64 | 120 | 123)
            {
                self.controllers.fetch_add(1, Ordering::Relaxed);
            }
        }
        ProcessStatus::Continue
    }
}

/// 1.x: "All notes off" on a track with three inserts puts one
/// panic (3 controllers x 16 channels) on the chain's stream, not one per insert: every insert
/// hears exactly 48 controllers.
#[test]
fn all_notes_off_sends_one_panic_per_chain_not_per_insert() {
    let counters: Vec<Arc<AtomicUsize>> = (0..3).map(|_| Arc::new(AtomicUsize::new(0))).collect();
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Instrument, "Chain");
    for (i, counter) in counters.iter().enumerate() {
        let counter = Arc::clone(counter);
        track.inserts.push(InsertDesc::new(
            InsertId(i as u64 + 1),
            Arc::new(move || {
                Box::new(PanicCounter {
                    controllers: Arc::clone(&counter),
                })
            }),
            if i == 0 {
                BusLayout::stereo_instrument()
            } else {
                BusLayout::stereo_effect()
            },
        ));
    }
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    let (mut engine, mut handle) = engine(256);
    send(&mut handle, &engine, &desc);
    handle.transport(TransportCommand::Play).unwrap();
    let mut out = AudioBuffer::new(2, 256);
    block(&mut engine, &mut out, 256);
    handle
        .send(Command::SetTrack {
            track: TrackId(10),
            change: TrackChange::AllNotesOff,
        })
        .unwrap();
    for _ in 0..4 {
        block(&mut engine, &mut out, 256);
    }
    for (i, counter) in counters.iter().enumerate() {
        assert_eq!(
            counter.load(Ordering::Relaxed),
            48,
            "insert {i} heard the panic duplicated or partly"
        );
    }
}

/// Counts note-ons and releases (note-off, note-on at velocity 0, choke) of key 60.
struct KeyCounter {
    ons: Arc<AtomicUsize>,
    offs: Arc<AtomicUsize>,
}

impl Processor for KeyCounter {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        for e in ctx.events_in {
            match e.body {
                EventBody::NoteOn {
                    key: 60, velocity, ..
                } if velocity > 0.0 => {
                    self.ons.fetch_add(1, Ordering::Relaxed);
                }
                EventBody::NoteOn { key: 60, .. }
                | EventBody::NoteOff { key: 60, .. }
                | EventBody::NoteChoke { key: 60, .. } => {
                    self.offs.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
        }
        ProcessStatus::Continue
    }
}

/// 1.x: a clip note that fills a 4-beat loop is released exactly
/// once per wrap (three wraps, ragged device blocks) and starts again each time.
#[test]
fn every_loop_wrap_releases_the_clip_note_exactly_once() {
    let (ons, offs) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TrackId(10), TrackKind::Instrument, "Loop");
    let (o, f) = (Arc::clone(&ons), Arc::clone(&offs));
    track.inserts.push(InsertDesc::new(
        InsertId(1),
        Arc::new(move || {
            Box::new(KeyCounter {
                ons: Arc::clone(&o),
                offs: Arc::clone(&f),
            })
        }),
        BusLayout::stereo_instrument(),
    ));
    track.midi_clips.push(MidiClipDesc {
        id: 1,
        start_beats: 0.0,
        length_beats: 16.0,
        notes: vec![MidiNoteDesc {
            start_beats: 0.0,
            length_beats: 4.0,
            key: 60,
            velocity: 100,
            ..MidiNoteDesc::default()
        }],
        ..MidiClipDesc::default()
    });
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    let (mut engine, mut handle) = engine(512);
    send(&mut handle, &engine, &desc);
    handle
        .transport(TransportCommand::SetLoop {
            start_beats: 0.0,
            end_beats: 4.0,
        })
        .unwrap();
    handle
        .transport(TransportCommand::SetLoopEnabled(true))
        .unwrap();
    handle.transport(TransportCommand::Play).unwrap();
    let mut out = AudioBuffer::new(2, 512);
    let mut played = 0usize;
    let mut i = 0usize;
    let mut wraps_seen = Vec::new();
    // Three wraps at output frames 96 000, 192 000 and 288 000; stop at 14 beats.
    while played < 14 * 24_000 {
        let size = RAGGED[i % RAGGED.len()];
        block(&mut engine, &mut out, size);
        played += size as usize;
        i += 1;
        wraps_seen.push((played, offs.load(Ordering::Relaxed)));
    }
    assert_eq!(
        ons.load(Ordering::Relaxed),
        4,
        "the note did not restart at each wrap"
    );
    assert_eq!(
        offs.load(Ordering::Relaxed),
        3,
        "releases per wrap: {wraps_seen:?}"
    );
    // One release per pass: never two before a wrap frame.
    for (played, offs) in wraps_seen {
        assert!(
            offs <= played / 96_000,
            "{offs} releases after {played} frames"
        );
    }
}

/// Stores the block length, the key bus length and the key's first and last samples.
struct KeySegmentProbe {
    frames: Arc<AtomicU32>,
    key_frames: Arc<AtomicU32>,
    first: Arc<AtomicU32>,
    last: Arc<AtomicU32>,
}

impl Processor for KeySegmentProbe {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        self.frames.store(ctx.frames, Ordering::Relaxed);
        let (frames, first, last) = ctx
            .aux_inputs
            .first()
            .filter(|v| v.num_channels() > 0 && v.frames() > 0)
            .map_or((0, 0.0, 0.0), |v| {
                let key = v.channel(0);
                (v.frames(), key[0], key[key.len() - 1])
            });
        self.key_frames.store(frames as u32, Ordering::Relaxed);
        self.first.store(first.to_bits(), Ordering::Relaxed);
        self.last.store(last.to_bits(), Ordering::Relaxed);
        ProcessStatus::Continue
    }
}

/// 1.x: the sidechain key of each block is the current block's
/// segment (31, 512, 1, 127 frames), copied from its source from the segment's first frame.
#[test]
fn the_sidechain_key_follows_every_block_length() {
    let atoms: Vec<Arc<AtomicU32>> = (0..4).map(|_| Arc::new(AtomicU32::new(0))).collect();
    let mut desc = SessionDesc::with_master();
    let mut keyed = TrackDesc::new(TrackId(10), TrackKind::Audio, "Keyed");
    let shared = atoms.clone();
    keyed.inserts.push(InsertDesc::new(
        InsertId(1),
        Arc::new(move || {
            Box::new(KeySegmentProbe {
                frames: Arc::clone(&shared[0]),
                key_frames: Arc::clone(&shared[1]),
                first: Arc::clone(&shared[2]),
                last: Arc::clone(&shared[3]),
            })
        }),
        BusLayout::stereo_effect_with_sidechain(),
    ));
    desc.tracks.push(keyed);
    let mut source = TrackDesc::new(TrackId(11), TrackKind::Audio, "Key");
    source.audio_clips.push(dc_clip(0.0, 64.0, 0.4));
    desc.tracks.push(source);
    desc.routes.push(RouteDesc::audio(TrackId(10), TrackId(0)));
    desc.routes.push(RouteDesc::audio(TrackId(11), TrackId(0)));
    desc.routes.push(RouteDesc {
        kind: RouteKind::Sidechain,
        ..RouteDesc::audio(TrackId(11), TrackId(10))
    });
    let (mut engine, mut handle) = engine(512);
    send(&mut handle, &engine, &desc);
    handle.transport(TransportCommand::Play).unwrap();
    let mut out = AudioBuffer::new(2, 512);
    for _ in 0..8 {
        block(&mut engine, &mut out, 512);
    }
    let read = |i: usize| atoms[i].load(Ordering::Relaxed);
    let key = f32::from_bits(read(2));
    assert!(key > 0.1, "no key: {key}");
    for _ in 0..3 {
        for size in [31u32, 512, 1, 127] {
            block(&mut engine, &mut out, size);
            assert_eq!(read(0), size, "the insert got the wrong block length");
            assert_eq!(read(1), size, "the key is not the {size}-frame segment");
            for (what, sample) in [("first", read(2)), ("last", read(3))] {
                let sample = f32::from_bits(sample);
                assert!(
                    (sample - key).abs() < 1e-6,
                    "{size}-frame block: {what} key sample {sample}, expected {key}"
                );
            }
        }
    }
}
