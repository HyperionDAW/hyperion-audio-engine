//! Automation of an insert slot's mix and switch (legacy lane parameters -100 and -101): the lanes
//! move the slot's wet/dry mix and switch the insert on and off while the transport rolls. The
//! track keeps its place in the mix: a switched-off latent insert is passed by its delayed dry
//! signal, and the change lands on the audio the lane points at.
#![allow(
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "test helpers; small positions"
)]

use crate::support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use hyperion_core::{
    BusLayout, PrepareInfo, ProcessContext, ProcessMode, ProcessStatus, Processor, ProcessorError,
};
use hyperion_engine::SessionCompiler;
use hyperion_engine::automation::{AutomationLane, AutomationPoint, CurveShape};
use hyperion_engine::plan::PlanConfig;
use hyperion_engine::render::{RenderOptions, RenderProgress, render_offline};
use hyperion_engine::session::{
    ClipChainDesc, InsertDesc, InsertId, InsertSlotLanesDesc, RouteDesc, SessionDesc, TrackDesc,
    TrackId, TrackKind,
};
use support::{SR, clip, source, tempo};

/// Two beats at 120 bpm.
const FRAMES: usize = 48_000;
const BEAT: usize = 24_000;
const TRACK: TrackId = TrackId(10);
const INSERT: InsertId = InsertId(1);
const LATENCY: usize = 333;
/// Gain of the test insert: its output is told apart from the dry signal.
const WET_GAIN: f32 = 2.0;
/// Frames around a lane step in which the change may still be under way.
const SETTLE: usize = 1024;

/// What the test insert did.
#[derive(Default)]
struct Probe {
    frames: AtomicUsize,
    resets: AtomicUsize,
}

/// Delays its input by a fixed number of frames (reported as latency) and doubles it.
struct LatentGain {
    ring: Vec<[f32; 2]>,
    write: usize,
    probe: Arc<Probe>,
}

impl Processor for LatentGain {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        self.probe
            .frames
            .fetch_add(ctx.main.frames(), Ordering::Relaxed);
        for i in 0..ctx.main.frames() {
            for ch in 0..ctx.main.num_channels().min(2) {
                let sample = &mut ctx.main.channel_mut(ch)[i];
                let input = *sample * WET_GAIN;
                if self.ring.is_empty() {
                    *sample = input;
                } else {
                    *sample = core::mem::replace(&mut self.ring[self.write][ch], input);
                }
            }
            if !self.ring.is_empty() {
                self.write = (self.write + 1) % self.ring.len();
            }
        }
        ProcessStatus::Continue
    }

    fn reset(&mut self) {
        self.probe.resets.fetch_add(1, Ordering::Relaxed);
        self.ring.fill([0.0; 2]);
        self.write = 0;
    }

    fn latency_frames(&self) -> u32 {
        self.ring.len() as u32
    }
}

/// A lane that steps to each value at its beat.
fn steps(points: &[(f64, f32)]) -> AutomationLane {
    AutomationLane::from_points(points.iter().map(|(beat, value)| AutomationPoint {
        beat: *beat,
        value: *value,
        curve: 0.0,
        shape: CurveShape::Step,
    }))
}

/// What a test puts on the track.
struct Slot {
    latency: usize,
    bypass: bool,
    mix: Option<AutomationLane>,
    enabled: Option<AutomationLane>,
    /// In the clip's own chain (legacy clip automation) instead of the track's chain.
    clip_chain: bool,
}

impl Slot {
    fn new(latency: usize) -> Self {
        Self {
            latency,
            bypass: false,
            mix: None,
            enabled: None,
            clip_chain: false,
        }
    }
}

/// One audio track with a clip into the master, with `slot` on it.
fn session(slot: Option<&Slot>, probe: &Arc<Probe>) -> SessionDesc {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, TrackKind::Audio, "A");
    track
        .audio_clips
        .push(clip(0.0, 2.0, source(60_000, SR, 1)));
    if let Some(slot) = slot {
        let latency = slot.latency;
        let probe = Arc::clone(probe);
        let mut insert = InsertDesc::new(
            INSERT,
            Arc::new(move || {
                Box::new(LatentGain {
                    ring: vec![[0.0; 2]; latency],
                    write: 0,
                    probe: Arc::clone(&probe),
                }) as Box<dyn Processor>
            }),
            BusLayout::stereo_effect(),
        );
        insert.bypass = slot.bypass;
        let lanes = InsertSlotLanesDesc {
            insert: INSERT,
            mix: slot.mix.clone(),
            enabled: slot.enabled.clone(),
        };
        if slot.clip_chain {
            track.clip_chains.push(ClipChainDesc {
                clip: 0,
                inserts: vec![insert],
                bypassed: false,
                mix: 1.0,
                input_gain: 1.0,
                output_gain: 1.0,
                slot_lanes: vec![lanes],
            });
        } else {
            track.inserts.push(insert);
            track.insert_slot_lanes.push(lanes);
        }
    }
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    desc
}

fn render_desc(desc: &SessionDesc, block: u32) -> Vec<f32> {
    let plan = SessionCompiler::new()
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
    let options = RenderOptions {
        start: 0,
        end: FRAMES as i64,
        block_frames: block,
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

fn render(slot: Option<&Slot>, block: u32) -> (Vec<f32>, Arc<Probe>) {
    let probe = Arc::new(Probe::default());
    let out = render_desc(&session(slot, &probe), block);
    (out, probe)
}

/// Largest difference between `got` and `dry` scaled by `gain`, over `range`.
fn error(got: &[f32], dry: &[f32], gain: f32, range: core::ops::Range<usize>) -> f32 {
    got[range.clone()]
        .iter()
        .zip(&dry[range])
        .fold(0.0f32, |acc, (g, d)| acc.max((g - d * gain).abs()))
}

/// Every frame of `range` lies between the dry signal times `low` and times `high`: a change
/// under way neither drops out nor doubles.
fn assert_between(got: &[f32], dry: &[f32], low: f32, high: f32, range: core::ops::Range<usize>) {
    for i in range {
        let (a, b) = (dry[i] * low, dry[i] * high);
        let (min, max) = (a.min(b) - 1e-5, a.max(b) + 1e-5);
        assert!(
            got[i] >= min && got[i] <= max,
            "frame {i}: {} outside {min}..{max}",
            got[i]
        );
    }
}

#[test]
fn a_mix_lane_moves_the_slot_mix_where_it_points() {
    let (dry, _) = render(None, 256);
    assert!(dry.iter().any(|s| s.abs() > 0.05));
    for latency in [LATENCY, 0] {
        for block in [256u32, 100] {
            // Fully wet for a beat, then half.
            let mut slot = Slot::new(latency);
            slot.mix = Some(steps(&[(0.0, 1.0), (1.0, 0.5)]));
            let (got, _) = render(Some(&slot), block);
            let label = format!("latency {latency}, block {block}");
            assert!(
                error(&got, &dry, WET_GAIN, 0..BEAT - SETTLE) < 1e-6,
                "{label}"
            );
            assert!(
                error(&got, &dry, 1.5, BEAT + SETTLE..FRAMES) < 1e-6,
                "{label}"
            );
            // The change is a fade between the two blends.
            assert_between(&got, &dry, 1.5, WET_GAIN, BEAT - SETTLE..BEAT + SETTLE);
            // It starts where the lane steps, not the insert's latency early.
            assert!(
                error(&got, &dry, WET_GAIN, 0..BEAT - 1) < 1e-6,
                "early: {label}"
            );
        }
    }
}

#[test]
fn a_switch_lane_takes_the_insert_out_and_back_in_place() {
    let (dry, _) = render(None, 256);
    for latency in [LATENCY, 0] {
        for block in [256u32, 100] {
            // On, off from beat 0.5, back on from beat 1.5.
            let mut slot = Slot::new(latency);
            slot.enabled = Some(steps(&[(0.0, 1.0), (0.5, 0.0), (1.5, 1.0)]));
            let (got, probe) = render(Some(&slot), block);
            let label = format!("latency {latency}, block {block}");
            let (off, on) = (BEAT / 2, BEAT * 3 / 2);
            assert!(
                error(&got, &dry, WET_GAIN, 0..off - 1) < 1e-6,
                "on: {label}"
            );
            // Off: the dry signal, at the place it has without the insert's latency moving.
            assert!(
                error(&got, &dry, 1.0, off + SETTLE..on - 1) < 1e-6,
                "off: {label}"
            );
            assert!(
                error(&got, &dry, WET_GAIN, on + SETTLE..FRAMES) < 1e-6,
                "back on: {label}"
            );
            // Both changes fade between the insert and the dry signal: no gap while the
            // insert that came back fills its latency, nothing doubled.
            assert_between(&got, &dry, 1.0, WET_GAIN, off - 1..off + SETTLE);
            assert_between(&got, &dry, 1.0, WET_GAIN, on - 1..on + SETTLE);
            // The processor rested while it was off, and was reset when it came back.
            let ran = probe.frames.load(Ordering::Relaxed);
            assert!(ran < FRAMES - BEAT + 2 * SETTLE, "ran {ran}: {label}");
            assert!(ran > FRAMES - BEAT - SETTLE, "ran {ran}: {label}");
            assert!(probe.resets.load(Ordering::Relaxed) >= 1, "{label}");
        }
    }
}

#[test]
fn a_switch_lane_decides_over_the_inserts_own_switch() {
    let (dry, _) = render(None, 256);
    // Bypassed in the session, switched on by its lane from beat 1.
    let mut slot = Slot::new(LATENCY);
    slot.bypass = true;
    slot.enabled = Some(steps(&[(0.0, 0.0), (1.0, 1.0)]));
    let (got, _) = render(Some(&slot), 256);
    assert!(error(&got, &dry, 1.0, 0..BEAT - 1) < 1e-6);
    assert!(error(&got, &dry, WET_GAIN, BEAT + SETTLE..FRAMES) < 1e-6);
    assert_between(&got, &dry, 1.0, WET_GAIN, BEAT - 1..BEAT + SETTLE);

    // Without a switch lane a bypassed insert stays out, whatever its mix lane says, and
    // never runs.
    let mut slot = Slot::new(LATENCY);
    slot.bypass = true;
    slot.mix = Some(steps(&[(0.0, 1.0)]));
    let (got, probe) = render(Some(&slot), 256);
    assert!(error(&got, &dry, 1.0, 0..FRAMES) < 1e-6);
    assert_eq!(probe.frames.load(Ordering::Relaxed), 0);

    // Both lanes together: half mix while on, dry while off.
    let mut slot = Slot::new(LATENCY);
    slot.mix = Some(steps(&[(0.0, 0.5)]));
    slot.enabled = Some(steps(&[(0.0, 1.0), (1.0, 0.0)]));
    let (got, _) = render(Some(&slot), 256);
    assert!(error(&got, &dry, 1.5, 0..BEAT - 1) < 1e-6);
    assert!(error(&got, &dry, 1.0, BEAT + SETTLE..FRAMES) < 1e-6);
}

#[test]
fn a_clip_chain_slot_follows_its_mix_and_switch_lanes() {
    // Legacy clip automation drives the slots of the clip's own chain like a track's. The
    // chain's latency is not compensated, so the insert here has none.
    let (dry, _) = render(None, 256);
    for block in [256u32, 100] {
        let label = format!("block {block}");
        let chained = |mix: Option<AutomationLane>, enabled: Option<AutomationLane>| {
            let mut slot = Slot::new(0);
            slot.clip_chain = true;
            slot.mix = mix;
            slot.enabled = enabled;
            slot
        };

        // Fully wet for a beat, then half.
        let slot = chained(Some(steps(&[(0.0, 1.0), (1.0, 0.5)])), None);
        let (got, _) = render(Some(&slot), block);
        assert!(
            error(&got, &dry, WET_GAIN, 0..BEAT - 1) < 1e-6,
            "mix: {label}"
        );
        assert!(
            error(&got, &dry, 1.5, BEAT + SETTLE..FRAMES) < 1e-6,
            "mix: {label}"
        );
        assert_between(&got, &dry, 1.5, WET_GAIN, BEAT - 1..BEAT + SETTLE);

        // On, off from beat 0.5, back on from beat 1.5; the processor rests while off.
        let slot = chained(None, Some(steps(&[(0.0, 1.0), (0.5, 0.0), (1.5, 1.0)])));
        let (got, probe) = render(Some(&slot), block);
        let (off, on) = (BEAT / 2, BEAT * 3 / 2);
        assert!(
            error(&got, &dry, WET_GAIN, 0..off - 1) < 1e-6,
            "on: {label}"
        );
        assert!(
            error(&got, &dry, 1.0, off + SETTLE..on - 1) < 1e-6,
            "off: {label}"
        );
        assert!(
            error(&got, &dry, WET_GAIN, on + SETTLE..FRAMES) < 1e-6,
            "back on: {label}"
        );
        assert_between(&got, &dry, 1.0, WET_GAIN, off - 1..off + SETTLE);
        assert_between(&got, &dry, 1.0, WET_GAIN, on - 1..on + SETTLE);
        let ran = probe.frames.load(Ordering::Relaxed);
        assert!(ran < FRAMES - BEAT + 2 * SETTLE, "ran {ran}: {label}");
        assert!(probe.resets.load(Ordering::Relaxed) >= 1, "{label}");

        // Switched off in the session, switched on by its lane from beat 1.
        let mut slot = chained(None, Some(steps(&[(0.0, 0.0), (1.0, 1.0)])));
        slot.bypass = true;
        let (got, _) = render(Some(&slot), block);
        assert!(
            error(&got, &dry, 1.0, 0..BEAT - 1) < 1e-6,
            "bypassed: {label}"
        );
        assert!(
            error(&got, &dry, WET_GAIN, BEAT + SETTLE..FRAMES) < 1e-6,
            "bypassed: {label}"
        );
    }
}

/// Plays a constant, whatever comes in.
struct Tone;

impl Processor for Tone {
    fn prepare(&mut self, _info: &PrepareInfo) -> Result<(), ProcessorError> {
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_, '_>) -> ProcessStatus {
        ctx.main.fill(0.25);
        ProcessStatus::Continue
    }
}

#[test]
fn an_instrument_follows_its_switch_lane_and_ignores_a_mix_lane() {
    let mut desc = SessionDesc::with_master();
    let mut track = TrackDesc::new(TRACK, TrackKind::Instrument, "I");
    track.inserts.push(InsertDesc::new(
        INSERT,
        Arc::new(|| Box::new(Tone) as Box<dyn Processor>),
        BusLayout::stereo_effect(),
    ));
    track.insert_slot_lanes.push(InsertSlotLanesDesc {
        insert: INSERT,
        mix: Some(steps(&[(0.0, 0.0)])),
        enabled: Some(steps(&[(0.0, 1.0), (1.0, 0.0)])),
    });
    desc.tracks.push(track);
    desc.routes.push(RouteDesc::audio(TRACK, TrackId(0)));
    let got = render_desc(&desc, 256);
    // On: the instrument alone, the mix lane at 0 changes nothing.
    assert!(got[256..BEAT - 1].iter().all(|s| (s - 0.25).abs() < 1e-6));
    // Off: nothing.
    assert!(got[BEAT + SETTLE..].iter().all(|s| s.abs() < 1e-6));
}
