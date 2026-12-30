//! Engine-level pattern tests: parity values, block-partition invariance, seek and
//! chase, plug-in lane MIDI.

#![allow(
    clippy::unwrap_used,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::too_many_arguments,
    reason = "tests"
)]

use std::f32::consts::FRAC_PI_2;
use std::sync::Arc;

use hyperion_core::event::scale::{up7, up14};
use hyperion_core::{AudioBuffer, Event, EventBody, EventBuffer, TimeSignature};

use super::expr::{AutoShape, ExprMode, ExprPoint, ExprShape, ExprTarget};
use super::midi::slide_bend;
use super::player::PREVIEW_OWNER;
use super::voice::{Bank, LaneCtx, NoteStart, RateConsts, Voice, tone};
use super::*;
use crate::tempo::{TempoMap, TempoPoint, TempoShape};

const SR: f64 = 48_000.0;
/// `(100 * 100 / 127) / 127 * 1 * 0.8`.
const DEFAULT_VOLUME: f32 = 0.496_001;

// ---------------------------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------------------------

fn constant_tempo(bpm: f64) -> TempoMap {
    TempoMap::constant(SR, bpm, TimeSignature::COMMON)
}

/// Deterministic stereo material: two sines plus a little noise.
fn stereo_sample(frames: usize, rate: f64) -> Arc<SampleData> {
    let mut state = 0x2545_f491_u32;
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    for i in 0..frames {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let noise = (state >> 8) as f32 / 16_777_216.0 - 0.5;
        let x = i as f32;
        left.push(0.6 * (x * 0.031).sin() + 0.1 * noise);
        right.push(0.5 * (x * 0.047).sin() - 0.1 * noise);
    }
    Arc::new(SampleData::new(vec![left, right], rate))
}

fn mono_sample(values: Vec<f32>, rate: f64) -> Arc<SampleData> {
    Arc::new(SampleData::new(vec![values], rate))
}

fn constant_sample(frames: usize, value: f32) -> Arc<SampleData> {
    mono_sample(vec![value; frames], SR)
}

fn note(id: u32, beat: f64, length: f64, midi: i32) -> NoteDesc {
    NoteDesc {
        id,
        beat,
        length,
        midi,
        ..NoteDesc::default()
    }
}

fn step(id: u32, index: i32) -> NoteDesc {
    NoteDesc {
        id,
        beat: f64::from(index) / 4.0,
        length: 0.25,
        source: NoteSource::Step { index },
        ..NoteDesc::default()
    }
}

fn legato(from: u32, to: u32) -> ConnectionDesc {
    ConnectionDesc {
        from,
        to,
        ..ConnectionDesc::default()
    }
}

fn sample_lane(data: Arc<SampleData>, params: SamplerParams, notes: Vec<NoteDesc>) -> LaneDesc {
    LaneDesc {
        source: LaneSourceDesc::Sample { data, params },
        notes,
        ..LaneDesc::default()
    }
}

fn plugin_lane(generator: u16, notes: Vec<NoteDesc>) -> LaneDesc {
    LaneDesc {
        source: LaneSourceDesc::Plugin { generator },
        notes,
        ..LaneDesc::default()
    }
}

fn synth_lane(notes: Vec<NoteDesc>) -> LaneDesc {
    LaneDesc {
        source: LaneSourceDesc::Synth,
        notes,
        ..LaneDesc::default()
    }
}

/// Every channel at unity with the EQ bypassed: the master output is the exact voice sum.
fn flat_mixer() -> Vec<MixerChannelDesc> {
    (0..MIXER_CHANNELS)
        .map(|_| MixerChannelDesc {
            eq: EqParams {
                bypass: true,
                ..EqParams::default()
            },
            ..MixerChannelDesc::default()
        })
        .collect()
}

fn pattern(length_steps: u32, lanes: Vec<LaneDesc>) -> PatternDesc {
    PatternDesc {
        length_steps,
        lanes,
        mixer: flat_mixer(),
        groove: Groove::default(),
    }
}

fn build(patterns: Vec<PatternDesc>) -> PatternSetSnapshot {
    PatternSetSnapshot::build(&PatternSetDesc { patterns }, &BuildOptions::default()).0
}

fn first_lane(set: &PatternSetSnapshot) -> &LaneSnapshot {
    &set.pattern(0).unwrap().lanes()[0]
}

fn clip(clip_id: u64, pattern: u8, start: f64, length: f64, offset: f64) -> PatternClipRef {
    PatternClipRef {
        clip_id,
        pattern,
        start_beats: start,
        length_beats: length,
        source_offset_beats: offset,
        gain: 1.0,
        muted: false,
    }
}

/// Two patterns using every feature: sample lanes with envelope, LFO, filter, loop, rolls,
/// slice overrides, groove, nudge and probability; a mono lane with fat and ping-pong echo layers;
/// a synth lane with vibrato, an expression curve, legato links and a native slide; a portamento
/// lane; plug-in lanes with rolls, a slide and a legato link; a muted lane; mixers with EQ, sends,
/// pans, phase invert and swap.
fn rich_set() -> PatternSetSnapshot {
    let material = stereo_sample(30_000, 44_100.0);
    let tone_sample = mono_sample(
        (0..20_000)
            .map(|i| (i as f32 * 0.013).sin() * 0.7)
            .collect(),
        SR,
    );

    let mut lane0 = sample_lane(
        Arc::clone(&material),
        SamplerParams {
            envelope_enabled: true,
            env_attack: 0.01,
            env_hold: 0.05,
            env_decay: 0.1,
            env_sustain: 0.6,
            env_release: 0.08,
            lfo_enabled: true,
            lfo_target: LfoTarget::Pitch,
            lfo_amount: 0.2,
            lfo_speed: 3.0,
            filter_enabled: true,
            filter_cutoff: 0.35,
            filter_resonance: 0.3,
            loop_enabled: true,
            loop_start: 0.2,
            loop_end: 0.6,
            start_offset: 0.05,
            ..SamplerParams::default()
        },
        vec![
            step(1, 0),
            step(2, 4),
            step(3, 9),
            step(4, 14),
            NoteDesc {
                nudge_beats: 0.03,
                ..note(10, 2.1, 0.7, 64)
            },
            note(11, 3.5, 1.2, 57),
            NoteDesc {
                probability: 0.5,
                ..note(12, 1.3, 0.4, 69)
            },
            NoteDesc {
                probability: 0.5,
                ..note(13, 2.8, 0.4, 71)
            },
        ],
    );
    lane0.mixer_channel = 1;
    lane0.step_rolls = vec![1, 1, 1, 1, 3];
    lane0.step_pitches = vec![0.0; 16];
    lane0.step_pitches[9] = -3.0;
    lane0.slice_overrides = vec![SliceOverride {
        step: 4,
        slice: 1,
        pan: Some(-0.6),
        velocity: Some(90.0),
    }];

    let mut lane1 = sample_lane(
        Arc::clone(&material),
        SamplerParams {
            mono: true,
            fat_mode: true,
            echo_count: 2,
            echo_time_seconds: 0.05,
            echo_feedback: 0.4,
            echo_ping_pong: true,
            ..SamplerParams::default()
        },
        vec![
            note(1, 0.0, 1.5, 60),
            note(2, 1.0, 1.0, 67),
            note(3, 2.25, 2.0, 55),
            note(4, 3.75, 0.2, 72),
        ],
    );
    lane1.mixer_channel = 2;
    lane1.pan = -0.3;

    let vibrato = VibratoDesc {
        rate_hz: 6.0,
        delay_beats: 0.1,
        drift: 0.3,
        depth_points: vec![(0.0, 20.0), (1.0, 50.0)],
    };
    let wave = ExpressionDesc {
        mode: ExprMode::AutoShape,
        auto: AutoShape {
            shape: ExprShape::Wave,
            depth: 0.5,
            frequency: 2.0,
            ..AutoShape::default()
        },
        ..ExpressionDesc::default()
    };
    let mut lane2 = synth_lane(vec![
        NoteDesc {
            vibrato: Some(vibrato),
            ..note(1, 0.5, 1.0, 60)
        },
        NoteDesc {
            expression: wave,
            ..note(2, 1.5, 0.5, 64)
        },
        NoteDesc {
            slide: true,
            ..note(3, 1.75, 0.5, 67)
        },
        note(4, 2.5, 0.75, 57),
        note(5, 3.25, 0.5, 62),
    ]);
    lane2.mixer_channel = 3;
    lane2.connections = vec![legato(1, 2), legato(4, 5)];

    let lane3 = sample_lane(
        tone_sample,
        SamplerParams {
            mono: true,
            portamento: true,
            portamento_seconds: 0.03,
            ..SamplerParams::default()
        },
        vec![
            note(1, 0.0, 0.6, 60),
            note(2, 0.5, 0.6, 65),
            note(3, 2.0, 0.3, 58),
        ],
    );

    let mut lane4 = plugin_lane(
        7,
        vec![
            step(1, 2),
            note(20, 1.0, 1.0, 50),
            NoteDesc {
                slide: true,
                ..note(21, 1.5, 0.25, 55)
            },
            note(22, 2.5, 0.6, 60),
            note(23, 3.0, 0.75, 62),
            note(24, 3.9, 0.3, 48),
        ],
    );
    lane4.midi_channel = 2;
    lane4.connections = vec![legato(22, 23)];
    lane4.step_rolls = vec![1, 1, 4];

    let lane5 = LaneDesc {
        mute: true,
        ..sample_lane(
            Arc::clone(&material),
            SamplerParams::default(),
            vec![note(1, 0.0, 4.0, 60)],
        )
    };

    let mut mixer0 = flat_mixer();
    mixer0[0].eq.bypass = false;
    mixer0[1] = MixerChannelDesc {
        pan: 0.3,
        sends: vec![(2, 0.5), (0, 1.0)],
        eq: EqParams {
            low_gain_db: 4.0,
            ..EqParams::default()
        },
        ..MixerChannelDesc::default()
    };
    mixer0[2] = MixerChannelDesc {
        volume: 0.7,
        pan: -0.2,
        eq: EqParams {
            mid_gain_db: 3.0,
            ..EqParams::default()
        },
        ..MixerChannelDesc::default()
    };
    mixer0[3].phase_invert = true;
    mixer0[3].swap_channels = true;
    let p0 = PatternDesc {
        length_steps: 16,
        lanes: vec![lane0, lane1, lane2, lane3, lane4, lane5],
        mixer: mixer0,
        groove: Groove {
            swing8: 0.02,
            swing16: 0.04,
        },
    };

    let mut b0 = sample_lane(
        material,
        SamplerParams {
            fade_out_seconds: 0.01,
            ..SamplerParams::default()
        },
        vec![
            note(1, 0.0, 0.3, 60),
            note(2, 0.5, 0.3, 62),
            note(3, 1.25, 0.3, 55),
        ],
    );
    b0.mixer_channel = 1;
    let mut b1 = plugin_lane(9, vec![note(1, 0.0, 0.5, 40), note(2, 1.0, 1.5, 43)]);
    b1.midi_channel = 1;
    let b2 = synth_lane(vec![note(1, 0.25, 1.0, 72)]);
    let mut mixer1 = flat_mixer();
    mixer1[1].eq = EqParams {
        high_gain_db: -6.0,
        ..EqParams::default()
    };
    let p1 = PatternDesc {
        length_steps: 8,
        lanes: vec![b0, b1, b2],
        mixer: mixer1,
        groove: Groove::default(),
    };
    build(vec![p0, p1])
}

/// Song clips over the rich set (240 bpm: 6 beats = 72 000 samples): pattern 0 looping, pattern 1
/// trimmed, a second overlapping clip of pattern 0 and a muted clip.
fn rich_clips() -> Vec<PatternClipRef> {
    vec![
        clip(1, 0, 0.0, 5.5, 0.0),
        PatternClipRef {
            muted: true,
            ..clip(5, 1, 0.0, 6.0, 0.0)
        },
        clip(2, 1, 0.75, 3.0, 0.5),
        clip(3, 0, 2.0, 2.25, 1.0),
        clip(4, 1, 4.5, 1.5, 0.0),
    ]
}

// ---------------------------------------------------------------------------------------------
// Render driver
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum Run<'a> {
    Song(&'a [PatternClipRef]),
    Pattern(u8, Option<PatternLoop>),
}

#[derive(Debug, Default)]
struct Capture {
    left: Vec<f32>,
    right: Vec<f32>,
    /// MIDI with frames relative to the start of the capture.
    midi: Vec<Event>,
    stats: PlayerStats,
}

impl Capture {
    fn notes_on(&self) -> Vec<(u32, u8)> {
        self.midi
            .iter()
            .filter_map(|e| match e.body {
                EventBody::NoteOn { key, .. } => Some((e.frame, key)),
                _ => None,
            })
            .collect()
    }

    fn notes_off(&self) -> Vec<(u32, u8)> {
        self.midi
            .iter()
            .filter_map(|e| match e.body {
                EventBody::NoteOff { key, .. } => Some((e.frame, key)),
                _ => None,
            })
            .collect()
    }
}

/// Renders `total` frames from `start` in calls of `blocks` (cycled) into `cap`; returns the
/// position after the last call. The first call is a discontinuity when `seek` is set.
fn render_with(
    player: &mut PatternPlayer,
    set: &PatternSetSnapshot,
    run: Run<'_>,
    tempo: &TempoMap,
    start: i64,
    total: usize,
    blocks: &[usize],
    seek: bool,
    cap: &mut Capture,
) -> i64 {
    let largest = blocks
        .iter()
        .copied()
        .max()
        .unwrap_or(1)
        .clamp(1, total.max(1));
    let mut buf = AudioBuffer::new(2, largest);
    let mut midi = EventBuffer::with_capacity(16_384);
    let base = cap.left.len();
    let mut pos = start;
    let mut done = 0usize;
    let mut call = 0usize;
    while done < total {
        let n = blocks[call % blocks.len()].min(total - done).min(largest);
        call += 1;
        buf.clear();
        midi.clear();
        {
            let mut view = buf.view_mut();
            let mut out = view.slice_mut(0..n);
            let discontinuity = seek && done == 0;
            match run {
                Run::Song(clips) => {
                    player.render_clips(
                        set,
                        clips,
                        pos,
                        n,
                        discontinuity,
                        true,
                        tempo,
                        &mut out,
                        &mut midi,
                    );
                    pos += n as i64;
                }
                Run::Pattern(p, range) => {
                    pos = player.render_pattern(
                        set,
                        p,
                        range,
                        pos,
                        n,
                        discontinuity,
                        true,
                        tempo,
                        &mut out,
                        &mut midi,
                    );
                }
            }
        }
        cap.left.extend_from_slice(&buf.channel(0)[..n]);
        cap.right.extend_from_slice(&buf.channel(1)[..n]);
        for e in midi.as_slice() {
            cap.midi.push(Event {
                frame: (base + done) as u32 + e.frame,
                ..*e
            });
        }
        done += n;
    }
    cap.stats = player.stats();
    pos
}

fn render(
    set: &PatternSetSnapshot,
    run: Run<'_>,
    tempo: &TempoMap,
    start: i64,
    total: usize,
    blocks: &[usize],
    max_block: usize,
) -> Capture {
    let mut player = PatternPlayer::new(SR, max_block);
    let mut cap = Capture::default();
    render_with(
        &mut player,
        set,
        run,
        tempo,
        start,
        total,
        blocks,
        true,
        &mut cap,
    );
    cap
}

fn assert_same(reference: &Capture, got: &Capture, label: &str) {
    assert_eq!(reference.left.len(), got.left.len(), "{label}: length");
    for (ch, (a, b)) in [(&reference.left, &got.left), (&reference.right, &got.right)]
        .into_iter()
        .enumerate()
    {
        if let Some(i) = a
            .iter()
            .zip(b)
            .position(|(x, y)| x.to_bits() != y.to_bits())
        {
            panic!(
                "{label}: channel {ch} differs first at frame {i}: {} vs {}",
                a[i], b[i]
            );
        }
    }
    let ra: Vec<String> = reference.midi.iter().map(|e| format!("{e:?}")).collect();
    let rb: Vec<String> = got.midi.iter().map(|e| format!("{e:?}")).collect();
    if ra != rb {
        let i = ra
            .iter()
            .zip(&rb)
            .position(|(x, y)| x != y)
            .unwrap_or(ra.len().min(rb.len()));
        panic!(
            "{label}: MIDI differs at event {i} ({} vs {} events): {:?} vs {:?}",
            ra.len(),
            rb.len(),
            ra.get(i),
            rb.get(i)
        );
    }
    assert_eq!(reference.stats, got.stats, "{label}: stats");
}

/// Block partitions (the whole-stretch reference is added by
/// [`check_partitions`]).
const PARTITIONS: [&[usize]; 6] = [
    &[1],
    &[7],
    &[32],
    &[64],
    &[512],
    &[3, 61, 512, 17, 1000, 1, 255, 64],
];

/// Renders one stretch in a single call (one chunk) and in every partition; all must be
/// bit-identical. Returns the reference.
fn check_partitions(
    set: &PatternSetSnapshot,
    run: Run<'_>,
    tempo: &TempoMap,
    start: i64,
    total: usize,
) -> Capture {
    let reference = render(set, run, tempo, start, total, &[total], total);
    for blocks in PARTITIONS {
        let got = render(set, run, tempo, start, total, blocks, 512);
        assert_same(&reference, &got, &format!("partition {blocks:?}"));
    }
    reference
}

fn assert_rich(c: &Capture) {
    let energy: f64 = c
        .left
        .iter()
        .chain(&c.right)
        .map(|x| f64::from(*x) * f64::from(*x))
        .sum();
    assert!(energy > 1.0, "render is (nearly) silent: {energy}");
    assert!(c.left.iter().chain(&c.right).all(|x| x.is_finite()));
    assert!(c.midi.windows(2).all(|w| w[0].frame <= w[1].frame));
    let bends = c
        .midi
        .iter()
        .filter(|e| matches!(e.body, EventBody::PitchBend { .. }))
        .count();
    let ccs = c
        .midi
        .iter()
        .filter(|e| matches!(e.body, EventBody::ControlChange { .. }))
        .count();
    assert!(c.notes_on().len() > 5, "{} note-ons", c.notes_on().len());
    assert!(bends > 0 && ccs > 0, "bends {bends}, controllers {ccs}");
    let s = c.stats;
    assert_eq!(
        s.events_dropped
            + s.voices_dropped
            + s.midi_dropped
            + s.ledger_full
            + s.slides_dropped
            + s.instances_dropped
            + s.voice_repairs
            + s.channel_repairs,
        0,
        "{s:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// Block-partition invariance
// ---------------------------------------------------------------------------------------------

#[test]
fn partition_invariance_song() {
    let set = rich_set();
    let clips = rich_clips();
    let tempo = constant_tempo(240.0);
    let c = check_partitions(&set, Run::Song(&clips), &tempo, 0, 76_000);
    assert_rich(&c);
    // Every clip has ended: every note-on got its note-off.
    assert_eq!(c.notes_on().len(), c.notes_off().len());
}

#[test]
fn partition_invariance_song_after_seek() {
    let set = rich_set();
    let clips = rich_clips();
    let tempo = constant_tempo(240.0);
    let c = check_partitions(&set, Run::Song(&clips), &tempo, 30_123, 46_000);
    assert_rich(&c);
    assert_eq!(c.notes_on().len(), c.notes_off().len());
}

#[test]
fn partition_invariance_song_with_tempo_ramp() {
    let set = rich_set();
    let clips = rich_clips();
    let tempo = TempoMap::build(
        SR,
        240.0,
        TimeSignature::COMMON,
        &[
            TempoPoint {
                beat: 0.0,
                bpm: 240.0,
                shape: TempoShape::Ramp,
            },
            TempoPoint {
                beat: 3.0,
                bpm: 190.0,
                shape: TempoShape::Step,
            },
        ],
        &[],
    );
    assert!(tempo.has_tempo_changes());
    let c = check_partitions(&set, Run::Song(&clips), &tempo, 0, 86_000);
    assert_rich(&c);
    assert_eq!(c.notes_on().len(), c.notes_off().len());
}

#[test]
fn partition_invariance_pattern_selection_loop() {
    let set = rich_set();
    let tempo = constant_tempo(240.0);
    let range = Some(PatternLoop {
        start_beats: 0.75,
        end_beats: 3.25,
    });
    let c = check_partitions(&set, Run::Pattern(0, range), &tempo, 0, 76_000);
    assert_rich(&c);
}

#[test]
fn partition_invariance_pattern_wrap() {
    let set = rich_set();
    let tempo = constant_tempo(240.0);
    let c = check_partitions(&set, Run::Pattern(0, None), &tempo, 40_000, 60_000);
    assert_rich(&c);
}

#[test]
fn e8_render_is_deterministic_and_reset_restores_the_start_state() {
    let set = rich_set();
    let clips = rich_clips();
    let tempo = constant_tempo(240.0);
    let a = render(&set, Run::Song(&clips), &tempo, 0, 40_000, &[256], 512);
    let mut player = PatternPlayer::new(SR, 512);
    let mut first = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Song(&clips),
        &tempo,
        0,
        40_000,
        &[256],
        true,
        &mut first,
    );
    player.reset();
    player.reset_stats();
    let mut second = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Song(&clips),
        &tempo,
        0,
        40_000,
        &[256],
        true,
        &mut second,
    );
    assert_same(&a, &first, "second player");
    assert_same(&a, &second, "after reset");
}

// ---------------------------------------------------------------------------------------------
// Timing (engine level)
// ---------------------------------------------------------------------------------------------

#[test]
fn t13_pattern_wrap_fires_the_beat_zero_note_at_its_offset() {
    let tempo = constant_tempo(120.0);
    let set = build(vec![pattern(
        16,
        vec![
            plugin_lane(1, vec![note(1, 0.0, 0.5, 60)]),
            synth_lane(vec![note(1, 0.0, 0.5, 60)]),
        ],
    )]);
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    let next = render_with(
        &mut player,
        &set,
        Run::Pattern(0, None),
        &tempo,
        95_744,
        512,
        &[512],
        true,
        &mut cap,
    );
    assert_eq!(next, 256);
    assert_eq!(cap.notes_on(), vec![(256, 60)]);
    // The synth starts at phase 0: silent up to and including the onset sample.
    assert!(cap.left[..=256].iter().all(|x| *x == 0.0));
    assert!(cap.left[257] != 0.0);
}

#[test]
fn t14_song_clip_region_and_clip_end() {
    let tempo = constant_tempo(120.0);
    let set = build(vec![pattern(
        16,
        vec![plugin_lane(
            1,
            vec![note(1, 0.0, 0.5, 60), note(2, 0.0, 4.0, 64)],
        )],
    )]);
    let clips = [clip(1, 0, 4.0, 2.0, 0.0)];
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Song(&clips),
        &tempo,
        95_900,
        48_600,
        &[512],
        true,
        &mut cap,
    );
    assert_eq!(cap.notes_on(), vec![(100, 60), (100, 64)]);
    // Note end (0.5 beat) and clip end (48 100 samples after the block start).
    assert_eq!(cap.notes_off(), vec![(12_100, 60), (48_100, 64)]);
    assert_eq!(player.held_midi_notes(), 0);
}

#[test]
fn t15_chase_after_a_seek_in_pattern_mode() {
    let tempo = constant_tempo(120.0);
    let set = build(vec![pattern(
        16,
        vec![sample_lane(
            constant_sample(60_000, 0.25),
            SamplerParams::default(),
            vec![note(1, 0.0, 1.0, 60)],
        )],
    )]);
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Pattern(0, None),
        &tempo,
        12_000,
        1,
        &[1],
        true,
        &mut cap,
    );
    let voices: Vec<&Voice> = player.voices().collect();
    assert_eq!(voices.len(), 1);
    let v = voices[0];
    // Triggered at offset 0 with age 12 000, then one sample rendered.
    assert_eq!(v.age, 12_001);
    assert!((v.pos - 12_001.0).abs() < 1e-9, "{}", v.pos);
    assert_eq!(v.release_in, 11_999);
    assert!(
        (cap.left[0] - 0.25 * DEFAULT_VOLUME).abs() < 1e-6,
        "{}",
        cap.left[0]
    );
}

/// 1.x pattern playback: `trigger && !transport.isScrubbing()`; on
/// release the play start revision moves and the notes under the playhead are chased.
#[test]
fn no_lane_note_starts_while_the_playhead_is_dragged_and_the_release_chases() {
    let tempo = constant_tempo(120.0);
    let set = build(vec![pattern(
        16,
        vec![
            sample_lane(
                constant_sample(200_000, 0.25),
                SamplerParams::default(),
                vec![note(1, 1.0, 2.0, 60)],
            ),
            plugin_lane(3, vec![note(2, 1.0, 2.0, 64)]),
        ],
    )]);
    let clips = [clip(1, 0, 0.0, 16.0, 0.0)];
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    // Dragged over the onsets at beat 1 (24 000 frames): nothing starts.
    player.set_scrubbing(true);
    let pos = render_with(
        &mut player,
        &set,
        Run::Song(&clips),
        &tempo,
        0,
        36_000,
        &[512],
        true,
        &mut cap,
    );
    assert_eq!(player.active_voices(), 0);
    assert!(cap.notes_on().is_empty(), "{:?}", cap.notes_on());
    assert!(cap.left.iter().all(|&v| v == 0.0));
    // Released inside the notes: both are chased at the next frame.
    player.set_scrubbing(false);
    let mut after = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Song(&clips),
        &tempo,
        pos,
        512,
        &[512],
        false,
        &mut after,
    );
    assert_eq!(player.active_voices(), 1);
    assert_eq!(after.notes_on(), vec![(0, 64)]);
    assert!(after.left.iter().skip(64).any(|&v| v != 0.0));
    // A plain continuation does not chase again.
    let mut more = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Song(&clips),
        &tempo,
        pos + 512,
        512,
        &[512],
        false,
        &mut more,
    );
    assert!(more.notes_on().is_empty());
}

#[test]
fn t17_note_off_precedes_the_restart_at_the_wrap() {
    let tempo = constant_tempo(120.0);
    let set = build(vec![pattern(
        16,
        vec![plugin_lane(1, vec![note(1, 0.0, 4.0, 60)])],
    )]);
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Pattern(0, None),
        &tempo,
        0,
        96_512,
        &[512],
        true,
        &mut cap,
    );
    let at_wrap: Vec<&EventBody> = cap
        .midi
        .iter()
        .filter(|e| e.frame == 96_000)
        .map(|e| &e.body)
        .collect();
    assert_eq!(at_wrap.len(), 2);
    assert!(matches!(at_wrap[0], EventBody::NoteOff { key: 60, .. }));
    assert!(matches!(at_wrap[1], EventBody::NoteOn { key: 60, .. }));
    assert_eq!(cap.notes_on(), vec![(0, 60), (96_000, 60)]);
}

#[test]
fn song_chase_only_at_seek_or_region_start() {
    let tempo = constant_tempo(120.0);
    let set = build(vec![pattern(
        16,
        vec![plugin_lane(1, vec![note(1, 0.0, 2.0, 60)])],
    )]);
    let clips = [clip(1, 0, 0.0, 8.0, 0.0)];
    // Seek into the note: chased once at offset 0.
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Song(&clips),
        &tempo,
        10_000,
        2048,
        &[512],
        true,
        &mut cap,
    );
    assert_eq!(cap.notes_on(), vec![(0, 60)]);
    // Without a discontinuity the same position is not chased.
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Song(&clips),
        &tempo,
        10_000,
        2048,
        &[512],
        false,
        &mut cap,
    );
    assert!(cap.notes_on().is_empty());
    // A clip starting inside a note's span (left trim) chases at the clip start.
    let trimmed = [clip(1, 0, 1.0, 4.0, 0.5)];
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Song(&trimmed),
        &tempo,
        0,
        61_000,
        &[512],
        false,
        &mut cap,
    );
    assert_eq!(cap.notes_on(), vec![(24_000, 60)]);
    assert_eq!(cap.notes_off(), vec![(24_000 + 36_000, 60)]);
}

// ---------------------------------------------------------------------------------------------
// Voice DSP (engine level)
// ---------------------------------------------------------------------------------------------

#[test]
fn d1_to_d4_trigger_values() {
    let at48 = constant_sample(100, 0.5);
    let set = build(vec![pattern(
        16,
        vec![sample_lane(
            Arc::clone(&at48),
            SamplerParams::default(),
            vec![],
        )],
    )]);
    let t = tone(first_lane(&set), SR, 60, 100.0, 0.0).unwrap();
    assert!((t.volume - DEFAULT_VOLUME).abs() < 1e-6, "D1 {}", t.volume);
    assert!((t.ratio - 1.0).abs() < 1e-12);

    let loud = LaneDesc {
        velocity: 127.0,
        volume: 1.0,
        ..sample_lane(
            at48,
            SamplerParams {
                gain: 2.0,
                ..SamplerParams::default()
            },
            vec![],
        )
    };
    let set = build(vec![pattern(16, vec![loud])]);
    let t = tone(first_lane(&set), SR, 60, 127.0, 0.0).unwrap();
    assert_eq!(t.volume, MAX_SAMPLE_GAIN, "D2");

    let at441 = mono_sample(vec![0.5; 100], 44_100.0);
    let set = build(vec![pattern(
        16,
        vec![sample_lane(at441, SamplerParams::default(), vec![])],
    )]);
    let t = tone(first_lane(&set), SR, 62, 100.0, 0.0).unwrap();
    assert!((t.ratio - 1.031_262_0).abs() < 1e-6, "D3 {}", t.ratio);

    let set = build(vec![pattern(16, vec![synth_lane(vec![])])]);
    let a = tone(first_lane(&set), SR, 69, 100.0, 0.0).unwrap();
    let c = tone(first_lane(&set), SR, 60, 100.0, 0.0).unwrap();
    assert!((a.synth_freq - 440.0).abs() < 1e-9, "D4");
    assert!(
        (c.synth_freq - 261.625_57).abs() < 1e-4,
        "D4 {}",
        c.synth_freq
    );
}

/// Microtuning (2.0): the sample player and the lane synth play a key at its pitch in the
/// lane's scale, a slide ends on the target's, and a key without a note stays silent.
#[test]
fn a_scale_moves_sample_and_synth_lanes_and_their_slides() {
    use hyperion_midi::scale::TuningTable;

    // Five equal steps an octave; the map leaves out every second key from key 61 on.
    let five = "five\n5\n240.\n480.\n720.\n960.\n2/1\n";
    let table = Arc::new(TuningTable::from_texts(five, None).unwrap());
    let gaps = "2\n0\n127\n60\n60\n261.625565\n0\n0\nx\n";
    let gaps = Arc::new(TuningTable::from_texts(five, Some(gaps)).unwrap());
    let tuned = |lane: LaneDesc, table: &Arc<TuningTable>| LaneDesc {
        tuning: Some(Arc::clone(table)),
        ..lane
    };
    let lane = |notes| {
        sample_lane(
            constant_sample(60_000, 0.5),
            SamplerParams::default(),
            notes,
        )
    };
    let set = |lane| build(vec![pattern(16, vec![lane])]);
    let sample = set(tuned(lane(vec![]), &table));
    let synth = set(tuned(synth_lane(vec![]), &table));
    let at = |set: &PatternSetSnapshot, key| tone(first_lane(set), SR, key, 100.0, 0.0);
    for key in [55_i32, 60, 62, 65, 70] {
        let pitch = 2f64.powf(f64::from(key - 60) / 5.0);
        let ratio = at(&sample, key).unwrap().ratio;
        assert!((ratio / pitch - 1.0).abs() < 1e-5, "{key}: {ratio}");
        let hz = at(&synth, key).unwrap().synth_freq;
        assert!(
            (hz / (261.625_565 * pitch) - 1.0).abs() < 1e-5,
            "{key}: {hz}"
        );
    }
    let gapped = set(tuned(lane(vec![]), &gaps));
    assert!(at(&gapped, 60).is_some() && at(&gapped, 61).is_none());

    // From key 60 to key 65: one octave in this scale.
    let slide = vec![
        note(1, 0.0, 1.0, 60),
        NoteDesc {
            slide: true,
            ..note(2, 0.25, 0.25, 65)
        },
    ];
    let (player, _) = render_single_lane(tuned(lane(slide), &table), 14_000);
    let voice = player.voices().next().unwrap();
    assert!(
        (voice.effective_ratio - 2.0).abs() < 1e-4,
        "{}",
        voice.effective_ratio
    );
}

fn render_single_lane(lane: LaneDesc, frames: usize) -> (PatternPlayer, Capture) {
    let tempo = constant_tempo(120.0);
    let set = build(vec![pattern(16, vec![lane])]);
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Pattern(0, None),
        &tempo,
        0,
        frames,
        &[512],
        true,
        &mut cap,
    );
    (player, cap)
}

#[test]
fn d5_voice_pan_law() {
    for (pan, gl, gr) in [(0.5f32, 0.5f32, 1.0f32), (-0.25, 1.0, 0.75)] {
        let (_, cap) = render_single_lane(
            sample_lane(
                constant_sample(4000, 0.5),
                SamplerParams::default(),
                vec![NoteDesc {
                    pan,
                    ..note(1, 0.0, 1.0, 60)
                }],
            ),
            2000,
        );
        let (l, r) = (cap.left[1000], cap.right[1000]);
        assert!(
            (l - 0.5 * DEFAULT_VOLUME * gl).abs() < 1e-6,
            "pan {pan}: L {l}"
        );
        assert!(
            (r - 0.5 * DEFAULT_VOLUME * gr).abs() < 1e-6,
            "pan {pan}: R {r}"
        );
    }
}

#[test]
fn d6_safety_attack_and_fades() {
    let k = RateConsts::new(SR);
    assert_eq!((k.safety, k.min_fade), (12, 9));
    let ramp: Vec<f32> = (0..1000).map(|i| (i + 1) as f32 / 1000.0).collect();
    let lane = sample_lane(
        mono_sample(ramp, SR),
        SamplerParams::default(),
        vec![note(1, 0.0, 0.25, 60)],
    );
    let set = build(vec![pattern(16, vec![lane.clone()])]);
    assert_eq!(LaneCtx::fades(first_lane(&set), &k), (144, 240));
    let (_, cap) = render_single_lane(lane, 4);
    assert_eq!(cap.left[0], 0.0);
    let expected = 0.002 * (2.0 / 12.0) * (1.0 / 144.0) * DEFAULT_VOLUME;
    assert!(
        (cap.left[1] - expected).abs() < 1e-9,
        "{} vs {expected}",
        cap.left[1]
    );
}

#[test]
fn d8_mono_choke_ends_exactly_at_the_next_onset() {
    let params = SamplerParams {
        mono: true,
        ..SamplerParams::default()
    };
    let data = constant_sample(10_000, 0.5);
    let next = 1000.0 / 24_000.0;
    let (_, one) = render_single_lane(
        sample_lane(Arc::clone(&data), params, vec![note(1, 0.0, 1.0, 60)]),
        1200,
    );
    let (player, two) = render_single_lane(
        sample_lane(
            data,
            params,
            vec![note(1, 0.0, 1.0, 60), note(2, next, 1.0, 60)],
        ),
        1200,
    );
    for f in 0..616 {
        assert_eq!(two.left[f].to_bits(), one.left[f].to_bits(), "frame {f}");
    }
    for f in 616..1000 {
        let j = (f - 616) as f32;
        let expected = one.left[f] * ((384.0 - j) / 384.0 * FRAC_PI_2).sin();
        assert!(
            (two.left[f] - expected).abs() < 1e-6,
            "frame {f}: {} vs {expected}",
            two.left[f]
        );
    }
    // The new voice starts from silence (safety attack) and is the only one left.
    assert_eq!(two.left[1000], 0.0);
    assert_eq!(player.active_voices(), 1);
}

#[test]
fn d10_one_shot_without_envelope_plays_to_the_trim_end() {
    let lane = |loop_enabled: bool| {
        sample_lane(
            constant_sample(6000, 0.5),
            SamplerParams {
                loop_enabled,
                ..SamplerParams::default()
            },
            vec![note(1, 0.0, 0.05, 60)],
        )
    };
    let (player, cap) = render_single_lane(lane(false), 5000);
    assert_eq!(player.active_voices(), 1);
    assert!((cap.left[3000] - 0.5 * DEFAULT_VOLUME).abs() < 1e-6);
    let (player, cap) = render_single_lane(lane(false), 7000);
    assert_eq!(player.active_voices(), 0);
    assert!(cap.left[6000..].iter().all(|x| *x == 0.0));
    // A looped sample has no end: its note-off releases it (see the next test).
    let (player, _) = render_single_lane(lane(true), 30_000);
    assert_eq!(player.active_voices(), 0);
}

#[test]
fn a_looped_sample_without_envelope_ends_with_the_lanes_release_after_its_note_off() {
    // A looped lane sample with its envelope off once kept sounding until Stop.
    // A 0.05-beat note (1200 frames at 120 bpm) on a looped constant sample: full level up to
    // the note-off, a linear fade over the lane's release, then silence and no voice.
    let lane = |release: f32| {
        sample_lane(
            constant_sample(6000, 0.5),
            SamplerParams {
                loop_enabled: true,
                loop_start: 0.2,
                loop_end: 0.8,
                env_release: release,
                ..SamplerParams::default()
            },
            vec![note(1, 0.0, 0.05, 60)],
        )
    };
    let full = 0.5 * DEFAULT_VOLUME;
    let off = 1200;
    for (release, fade) in [(0.3f32, 14_400usize), (0.0, 2400)] {
        // `fade` frames: the release, or the 50 ms floor for a release of 0.
        let (player, cap) = render_single_lane(lane(release), 48_000);
        assert!(
            (cap.left[off - 10] - full).abs() < 1e-6,
            "release {release}"
        );
        let half = cap.left[off + fade / 2];
        assert!(
            (half - full * 0.5).abs() < full * 0.01,
            "release {release}: {half}"
        );
        assert!(
            cap.left[off + fade + 2..].iter().all(|x| *x == 0.0),
            "release {release}"
        );
        assert!(
            cap.left[off + 1..off + fade]
                .windows(2)
                .all(|w| w[1] <= w[0])
        );
        assert_eq!(player.active_voices(), 0, "release {release}");
    }
}

#[test]
fn d15_non_finite_sample_ends_the_voice() {
    let mut values = vec![0.5f32; 4000];
    values[1000] = f32::NAN;
    let (player, cap) = render_single_lane(
        sample_lane(
            mono_sample(values, SR),
            SamplerParams::default(),
            vec![note(1, 0.0, 1.0, 60)],
        ),
        3000,
    );
    assert_eq!(player.stats().voice_repairs, 1);
    assert_eq!(player.stats().channel_repairs, 0);
    assert_eq!(player.active_voices(), 0);
    assert!(cap.left.iter().chain(&cap.right).all(|x| x.is_finite()));
}

#[test]
fn d16_echo_layers() {
    let set = build(vec![pattern(
        16,
        vec![sample_lane(
            constant_sample(100, 0.5),
            SamplerParams {
                echo_count: 2,
                echo_feedback: 0.35,
                echo_time_seconds: 0.25,
                echo_ping_pong: true,
                ..SamplerParams::default()
            },
            vec![],
        )],
    )]);
    let mut bank = Bank::default();
    let mut stats = PlayerStats::default();
    bank.trigger(
        first_lane(&set),
        &RateConsts::new(SR),
        &NoteStart {
            owner: 1,
            note_id: 1,
            repeat: 0,
            midi: 60,
            velocity: 100.0,
            pan: 0.0,
            elapsed: 0,
            release_in: 1000,
            clip_end_in: -1,
            vibrato: None,
            note_seconds: 0.5,
            seconds_per_beat: 0.5,
            has_curve: false,
            gain: 1.0,
            beat: 0.0,
            length: 1.0,
            start_delay: 0,
        },
        &mut stats,
    );
    let active: Vec<&Voice> = bank.voices.iter().filter(|v| v.active).collect();
    assert_eq!(active.len(), 3);
    let (main, e1, e2) = (active[0], active[1], active[2]);
    assert!(!main.layer && e1.layer && e2.layer);
    assert_eq!((e1.start_delay, e2.start_delay), (12_000, 24_000));
    assert_eq!((e1.release_in, e2.release_in), (13_000, 25_000));
    assert!((e1.target_volume - main.target_volume * 0.35).abs() < 1e-6);
    assert!((e2.target_volume - main.target_volume * 0.1225).abs() < 1e-6);
    assert_eq!((e1.pan, e2.pan), (0.55, -0.55));
}

#[test]
fn d17_legato_transfer_keeps_the_voice() {
    let mut lane = sample_lane(
        constant_sample(60_000, 0.5),
        SamplerParams::default(),
        vec![note(1, 0.0, 0.5, 60), note(2, 0.5, 0.5, 67)],
    );
    lane.connections = vec![legato(1, 2)];
    let (player, _) = render_single_lane(lane.clone(), 11_999);
    let v: Vec<&Voice> = player.voices().collect();
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].note_id, 1);
    let (player, cap) = render_single_lane(lane, 12_001);
    let v: Vec<&Voice> = player.voices().collect();
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].note_id, 2);
    assert_eq!(v[0].age, 12_001, "same voice, no restart");
    assert!((v[0].effective_ratio - 2f64.powf(7.0 / 12.0)).abs() < 1e-9);
    assert!((v[0].target_volume - DEFAULT_VOLUME).abs() < 1e-6, "B4");
    // No release, no restart: the output stays at full level across the transfer.
    assert!(
        cap.left[11_990..]
            .iter()
            .all(|x| (x - 0.5 * DEFAULT_VOLUME).abs() < 1e-6)
    );
}

/// d17 on a source whose onset is delayed to frame 37 (inside a callback of the ragged 1.x
/// sizes), linked by `link` (when given) to `target`, on a ramp sample.
fn delayed_legato_set(
    target: NoteDesc,
    params: SamplerParams,
    link: Option<ConnectionDesc>,
) -> PatternSetSnapshot {
    let ramp = mono_sample(
        (0..60_000)
            .map(|i| 0.1 + 0.8 * i as f32 / 60_000.0)
            .collect(),
        SR,
    );
    let mut lane = sample_lane(
        ramp,
        params,
        vec![note(1, 37.0 / 24_000.0, 0.5, 60), target],
    );
    lane.connections = link.into_iter().collect();
    build(vec![pattern(16, vec![lane])])
}

/// 1.x: a deferred legato leaves the source's delayed onset alone
/// (silence up to frame 37, the voice's age counted from it) and keeps the target's tuning and
/// gain out of every sample before the target's onset (37 + 12 000). Without a glide window the
/// output up to there is the unlinked source's, sample for sample, and the voice keeps the
/// source's ratio and gain. With the default window (the source's own pitch glide over its last
/// 0.2 beats, ending on the target's onset) the samples before the window are the unlinked
/// source's, the gain stays the source's and the pitch stays short of the target's until its
/// onset.
#[test]
fn a_deferred_legato_keeps_the_delayed_source_onset_and_no_target_value_leaks_before_its_onset() {
    let (onset, target) = (37usize, 37usize + 12_000);
    let quiet = |id: u32| NoteDesc {
        velocity: 50.0,
        ..note(id, 37.0 / 24_000.0 + 0.5, 0.5, 67)
    };
    let no_glide = ConnectionDesc {
        glide_beats: 0.0,
        ..legato(1, 2)
    };
    let linked = delayed_legato_set(quiet(2), SamplerParams::default(), Some(no_glide));
    let gliding = delayed_legato_set(quiet(2), SamplerParams::default(), Some(legato(1, 2)));
    // The same source alone (the other note has an id nothing links).
    let alone = delayed_legato_set(quiet(3), SamplerParams::default(), None);
    let source_tone = tone(first_lane(&linked), SR, 60, 100.0, 0.0).unwrap();
    let target_tone = tone(first_lane(&linked), SR, 67, 50.0, 0.0).unwrap();
    assert!(target_tone.volume < source_tone.volume * 0.9);
    let tempo = constant_tempo(120.0);
    let run = Run::Pattern(0, None);
    for blocks in [&GATE_BLOCKS[..], &[512], &[30, 512]] {
        let reference = render(&alone, run, &tempo, 0, target + 200, blocks, 512);
        let got = render(&linked, run, &tempo, 0, target + 200, blocks, 512);
        // The source starts on its own frame (its first sample is the start fade's 0).
        assert!(
            got.left[..=onset].iter().all(|x| *x == 0.0),
            "{blocks:?}: sound before the source's onset"
        );
        assert!(got.left[onset + 1] > 0.0, "{blocks:?}: no source onset");
        // Nothing of the target before its onset frame, on either side.
        for f in 0..target {
            assert_eq!(
                (got.left[f].to_bits(), got.right[f].to_bits()),
                (reference.left[f].to_bits(), reference.right[f].to_bits()),
                "{blocks:?}: frame {f} differs from the source alone"
            );
        }
        // The target's gain applies on its onset frame.
        assert!(
            got.left[target] < reference.left[target] * 0.9,
            "{blocks:?}: {} vs {}",
            got.left[target],
            reference.left[target]
        );
        for frames in [onset, onset + 1, onset + 5, target - 1, target, target + 1] {
            let player = player_after(&linked, frames, blocks);
            let v: Vec<&Voice> = player.voices().collect();
            if frames <= onset {
                assert!(v.is_empty(), "{blocks:?}: a voice before frame {onset}");
                continue;
            }
            assert_eq!(v.len(), 1, "{blocks:?} after {frames} frames");
            assert_eq!(
                v[0].age,
                (frames - onset) as i64,
                "{blocks:?}: the voice's age counts from the source's onset"
            );
            let (id, expected) = if frames <= target {
                (1, &source_tone)
            } else {
                (2, &target_tone)
            };
            assert_eq!(v[0].note_id, id, "{blocks:?} after {frames} frames");
            assert_eq!(
                v[0].effective_ratio, expected.ratio,
                "{blocks:?} after {frames} frames"
            );
            assert!(
                (v[0].target_volume - expected.volume).abs() < 1e-7,
                "{blocks:?} after {frames} frames: gain {}",
                v[0].target_volume
            );
        }

        // The default glide window starts 0.2 beats (4 800 frames) before the target's onset.
        let glided = render(&gliding, run, &tempo, 0, target + 200, blocks, 512);
        for f in 0..target - 4_800 {
            assert_eq!(
                glided.left[f].to_bits(),
                reference.left[f].to_bits(),
                "{blocks:?}: frame {f} before the glide window"
            );
        }
        assert!(glided.left[target] < reference.left[target] * 0.9);
        let player = player_after(&gliding, target, blocks);
        let v: Vec<&Voice> = player.voices().collect();
        assert_eq!((v.len(), v[0].note_id), (1, 1), "{blocks:?}");
        assert!(
            v[0].effective_ratio > source_tone.ratio && v[0].effective_ratio < target_tone.ratio,
            "{blocks:?}: ratio {} on the last frame before the onset",
            v[0].effective_ratio
        );
        assert!((v[0].target_volume - source_tone.volume).abs() < 1e-7);
    }
}

/// 1.x: a legato target whose gate (7 frames) is shorter than a
/// callback releases the transferred sampler voice on the target's own end frame. The voice
/// output matches the long-target render up to that frame, then falls along the lane's release
/// (10 ms = 480 frames) to silence and the voice ends.
#[test]
fn a_short_legato_target_releases_the_transferred_sampler_voice_at_its_own_end() {
    let (target, gate, release) = (37usize + 12_000, 7usize, 480usize);
    let params = SamplerParams {
        envelope_enabled: true,
        env_delay: 0.0,
        env_attack: 0.001,
        env_hold: 0.0,
        env_decay: 0.0,
        env_sustain: 0.8,
        env_release: 0.01,
        ..SamplerParams::default()
    };
    let target_note = |length: f64| note(2, 37.0 / 24_000.0 + 0.5, length, 67);
    let short = delayed_legato_set(
        target_note(gate as f64 / 24_000.0),
        params,
        Some(legato(1, 2)),
    );
    let long = delayed_legato_set(target_note(0.5), params, Some(legato(1, 2)));
    let tempo = constant_tempo(120.0);
    let run = Run::Pattern(0, None);
    let end = target + gate;
    for blocks in [&GATE_BLOCKS[..], &[512]] {
        for frames in target - 1..=end + 3 {
            let player = player_after(&short, frames, blocks);
            let v: Vec<&Voice> = player.voices().collect();
            assert_eq!(v.len(), 1, "{blocks:?} after {frames} frames");
            assert_eq!(
                v[0].note_id,
                if frames > target { 2 } else { 1 },
                "{blocks:?} after {frames} frames"
            );
            assert_eq!(
                v[0].releasing,
                frames > end,
                "{blocks:?}: releasing after {frames} frames"
            );
        }
        let got = render(&short, run, &tempo, 0, end + 1_000, blocks, 512);
        let reference = render(&long, run, &tempo, 0, end + 1_000, blocks, 512);
        for f in 0..=end {
            assert_eq!(
                got.left[f].to_bits(),
                reference.left[f].to_bits(),
                "{blocks:?}: frame {f}"
            );
        }
        assert!(got.left[end + 1] < reference.left[end + 1], "{blocks:?}");
        assert!(
            got.left[end..end + release].windows(2).all(|w| w[1] < w[0]),
            "{blocks:?}: the release does not fall"
        );
        assert!(
            got.left[end + release..].iter().all(|x| *x == 0.0),
            "{blocks:?}: sound after the release"
        );
        assert_eq!(player_after(&short, end + 1_000, blocks).active_voices(), 0);
    }
}

/// 1.x: the legato target's expression starts over at the transfer. The
/// voice keeps its age (d17: no restart) but its expression origin moves to the transfer frame
/// (`Voice::expr_origin`): on the first frame rendered after the transfer, age - origin is 1,
/// and the target's pitch curve (0 to +4 semitones over the note) begins at its start, not where
/// the age since the source's onset (a whole note length) would put it.
#[test]
fn the_legato_targets_expression_starts_over_at_the_transfer() {
    let mut target = note(2, 0.5, 0.5, 67);
    target.expression = ExpressionDesc {
        mode: ExprMode::ManualPoints,
        target: ExprTarget::Pitch,
        points: vec![
            ExprPoint {
                time: 0.0,
                value: 0.0,
                ..ExprPoint::default()
            },
            ExprPoint {
                time: 1.0,
                value: 1.0,
                ..ExprPoint::default()
            },
        ],
        ..ExpressionDesc::default()
    };
    let mut lane = sample_lane(
        constant_sample(60_000, 0.5),
        SamplerParams::default(),
        vec![note(1, 0.0, 0.5, 60), target],
    );
    lane.connections = vec![legato(1, 2)];
    let set = build(vec![pattern(16, vec![lane])]);
    let onset = 12_000usize;
    let semitones = |v: &Voice| 12.0 * (v.effective_ratio / v.base_ratio).log2();
    for blocks in [&GATE_BLOCKS[..], &[512]] {
        let player = player_after(&set, onset + 1, blocks);
        let v: Vec<&Voice> = player.voices().collect();
        assert_eq!(v.len(), 1);
        assert_eq!(
            (v[0].note_id, v[0].age),
            (2, onset as i64 + 1),
            "{blocks:?}"
        );
        assert_eq!(v[0].age - v[0].expr_origin, 1, "{blocks:?}");
        assert!(
            semitones(v[0]).abs() < 1e-6,
            "{blocks:?}: the curve starts at {} semitones",
            semitones(v[0])
        );
        // Half-way through the target the curve is about half-way up.
        let player = player_after(&set, onset + 6_001, blocks);
        let v: Vec<&Voice> = player.voices().collect();
        assert_eq!(v[0].age - v[0].expr_origin, 6_001, "{blocks:?}");
        let half = semitones(v[0]);
        assert!(half > 1.0 && half < 3.0, "{blocks:?}: {half}");
    }
}

/// 1.x: the 1.x sampler queued pending legato transfers, at most
/// 8 per callback; a ninth was refused, the old chain released at its onset and a fresh voice
/// played it. 2.0 has no such queue (each target takes the voice on its own frame from the
/// event table), so nothing can be refused: a chain of ten transfers two frames apart, all in
/// one callback, hands one voice on ten times, never sounds a second voice, never restarts it,
/// and releases at the end of the eleventh note. Also with the ragged 1.x callbacks.
#[test]
fn ten_legato_transfers_in_one_callback_all_take_the_voice() {
    let frame = |f: f64| f / 24_000.0;
    let keys: [i32; 11] = core::array::from_fn(|i| 60 + i32::try_from(i).unwrap());
    let notes = keys
        .iter()
        .zip(0u32..)
        .map(|(&key, i)| note(i + 1, frame(3.0 + 2.0 * f64::from(i)), frame(2.0), key))
        .collect();
    let mut lane = sample_lane(
        constant_sample(60_000, 0.5),
        SamplerParams::default(),
        notes,
    );
    lane.connections = (1..11u32)
        .map(|from| ConnectionDesc {
            glide_beats: 0.0,
            ..legato(from, from + 1)
        })
        .collect();
    let set = build(vec![pattern(16, vec![lane])]);
    let tones = keys.map(|key| tone(first_lane(&set), SR, key, 100.0, 0.0).unwrap());
    let (onset, end) = (3usize, 25usize);
    for blocks in [&[512usize][..], &[5, 2, 1, 16]] {
        for frames in 0..=end + 3 {
            let player = player_after(&set, frames, blocks);
            let v: Vec<&Voice> = player.voices().collect();
            if frames <= onset {
                assert!(v.is_empty(), "{blocks:?}: a voice before frame {onset}");
                continue;
            }
            let label = format!("{blocks:?} after {frames} frames");
            assert_eq!(v.len(), 1, "{label}");
            let index = ((frames - 4) / 2).min(10);
            assert_eq!(v[0].note_id, index as u32 + 1, "{label}");
            assert_eq!(v[0].age, (frames - onset) as i64, "{label}: restarted");
            assert_eq!(v[0].effective_ratio, tones[index].ratio, "{label}");
            assert_eq!(v[0].releasing, frames > end, "{label}");
        }
    }
}

/// 1.x: a legato chain inside one short stretch: note 1 (key 60)
/// starts on frame 3, note 2 (key 64) takes its voice on frame 9 and note 3 (key 67, a 3-frame
/// gate) takes it over again on frame 11, two frames later. With the 1.x callbacks (5, 2, 1, 16)
/// and with one callback: one voice throughout, never restarted; its identity, pitch and gain
/// switch exactly on frames 9 and 11; its expression starts over at both transfers; and it
/// releases on frame 14, the end of the last target.
#[test]
fn a_legato_chain_switches_on_each_targets_frame_and_releases_at_the_last_targets_end() {
    let frame = |f: f64| f / 24_000.0;
    let mut lane = sample_lane(
        constant_sample(60_000, 0.5),
        SamplerParams::default(),
        vec![
            note(1, frame(3.0), frame(6.0), 60),
            note(2, frame(9.0), frame(2.0), 64),
            note(3, frame(11.0), frame(3.0), 67),
        ],
    );
    let no_glide = |from: u32, to: u32| ConnectionDesc {
        glide_beats: 0.0,
        ..legato(from, to)
    };
    lane.connections = vec![no_glide(1, 2), no_glide(2, 3)];
    let set = build(vec![pattern(16, vec![lane])]);
    let tones = [60, 64, 67].map(|key| tone(first_lane(&set), SR, key, 100.0, 0.0).unwrap());
    let (onset, end) = (3usize, 14usize);
    for blocks in [&[5usize, 2, 1, 16][..], &[512]] {
        for frames in 0..=end + 3 {
            let player = player_after(&set, frames, blocks);
            let v: Vec<&Voice> = player.voices().collect();
            if frames <= onset {
                assert!(v.is_empty(), "{blocks:?}: a voice before frame {onset}");
                continue;
            }
            assert_eq!(v.len(), 1, "{blocks:?} after {frames} frames");
            let index = match frames {
                0..=9 => 0,
                10..=11 => 1,
                _ => 2,
            };
            let label = format!("{blocks:?} after {frames} frames");
            assert_eq!(v[0].note_id, index as u32 + 1, "{label}");
            assert_eq!(v[0].age, (frames - onset) as i64, "{label}: restarted");
            assert_eq!(v[0].effective_ratio, tones[index].ratio, "{label}");
            assert!(
                (v[0].target_volume - tones[index].volume).abs() < 1e-7,
                "{label}: gain {}",
                v[0].target_volume
            );
            assert_eq!(v[0].releasing, frames > end, "{label}");
            if frames == 10 || frames == 12 {
                assert_eq!(
                    v[0].age - v[0].expr_origin,
                    1,
                    "{label}: the target's expression kept the source's lifetime"
                );
            }
        }
    }
}

/// 1.x: a transport stop between a legato source's onset and its
/// target's onset ends the voice for good. 2.0 keeps no queue of pending transfers (the target
/// takes the voice on its own frame while the timeline plays), so stopped blocks that cross the
/// target's frame neither revive the source's voice nor start the target. Both for the
/// transport stop (the first stopped block fades the voice out) and for a panic.
#[test]
fn a_stop_before_a_legato_target_leaves_nothing_to_revive() {
    let mut lane = sample_lane(
        constant_sample(60_000, 0.5),
        SamplerParams::default(),
        vec![note(1, 0.0, 0.5, 60), note(2, 0.5, 0.5, 64)],
    );
    lane.connections = vec![legato(1, 2)];
    let set = build(vec![pattern(16, vec![lane])]);
    let tempo = constant_tempo(120.0);
    let clips = [clip(1, 0, 0.0, 8.0, 0.0)];
    for panic in [false, true] {
        let mut player = PatternPlayer::new(SR, 512);
        let mut cap = Capture::default();
        let mut pos = render_with(
            &mut player,
            &set,
            Run::Song(&clips),
            &tempo,
            0,
            6_000,
            &[512],
            true,
            &mut cap,
        );
        assert_eq!(
            player.active_voices(),
            1,
            "the source sounds before the stop"
        );
        if panic {
            player.stop();
        }
        let mut buf = AudioBuffer::new(2, 512);
        let mut midi = EventBuffer::with_capacity(64);
        // Stopped blocks from 6 000 to past the target's frame 12 000.
        let mut first = true;
        while pos < 14_000 {
            buf.clear();
            {
                let mut view = buf.view_mut();
                player.render_clips(
                    &set, &clips, pos, 512, false, false, &tempo, &mut view, &mut midi,
                );
            }
            pos += 512;
            if core::mem::take(&mut first) && !panic {
                continue;
            }
            assert_eq!(
                player.active_voices(),
                0,
                "panic {panic}: a voice came back at {pos}"
            );
            assert!(
                buf.channel(0)
                    .iter()
                    .chain(buf.channel(1))
                    .all(|s| *s == 0.0),
                "panic {panic}: sound after the stop at {pos}"
            );
        }
    }
}

#[test]
fn d18_native_slide_on_sample_and_plugin_lanes() {
    let notes = vec![
        note(1, 0.0, 1.0, 60),
        NoteDesc {
            slide: true,
            ..note(2, 0.25, 0.5, 72)
        },
    ];
    let lanes = vec![
        sample_lane(
            constant_sample(60_000, 0.5),
            SamplerParams::default(),
            notes.clone(),
        ),
        plugin_lane(4, notes),
    ];
    let tempo = constant_tempo(120.0);
    let set = build(vec![pattern(16, lanes)]);
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    let pos = render_with(
        &mut player,
        &set,
        Run::Pattern(0, None),
        &tempo,
        0,
        12_000,
        &[500],
        true,
        &mut cap,
    );
    let v: Vec<&Voice> = player.voices().collect();
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].glide_remaining, 6000);
    assert!(
        (v[0].effective_ratio - 1.5).abs() < 1e-9,
        "{}",
        v[0].effective_ratio
    );
    render_with(
        &mut player,
        &set,
        Run::Pattern(0, None),
        &tempo,
        pos,
        14_000,
        &[500],
        false,
        &mut cap,
    );

    // Range RPN at the slide onset, then bends every 32 samples, then the reset after the
    // source's note-off.
    let rpn: Vec<(u8, u32)> = cap
        .midi
        .iter()
        .filter_map(|e| match e.body {
            EventBody::ControlChange {
                controller, value, ..
            } if e.frame == 6000 => Some((controller, value)),
            _ => None,
        })
        .collect();
    let expected: Vec<(u8, u32)> = [(101, 0), (100, 0), (6, 48), (38, 0), (101, 127), (100, 127)]
        .into_iter()
        .map(|(c, v)| (c, up7(v)))
        .collect();
    assert_eq!(rpn, expected);
    let bends: Vec<(u32, u32)> = cap
        .midi
        .iter()
        .filter_map(|e| match e.body {
            EventBody::PitchBend { value, .. } => Some((e.frame, value)),
            _ => None,
        })
        .collect();
    assert_eq!(
        bends.len(),
        375 + 1,
        "{:?} ... {:?}",
        &bends[..3],
        &bends[bends.len() - 4..]
    );
    for (j, (frame, value)) in bends[..375].iter().enumerate() {
        let elapsed = 32 * j as i64;
        assert_eq!(*frame, 6000 + elapsed as u32);
        assert_eq!(*value, up14(slide_bend(elapsed, 12_000, 12.0)));
    }
    assert_eq!(bends[375], (24_000, up14(8192)));
    assert_eq!(slide_bend(6000, 12_000, 12.0), 9216);
    let off = cap
        .midi
        .iter()
        .position(|e| matches!(e.body, EventBody::NoteOff { .. }))
        .unwrap();
    assert!(matches!(
        cap.midi[off + 1].body,
        EventBody::PitchBend { .. }
    ));
}

// ---------------------------------------------------------------------------------------------
// Engine level
// ---------------------------------------------------------------------------------------------

#[test]
fn e4_retired_instance_releases_only_its_notes() {
    let tempo = constant_tempo(120.0);
    let set = build(vec![
        pattern(16, vec![plugin_lane(5, vec![note(1, 0.0, 4.0, 60)])]),
        pattern(16, vec![plugin_lane(5, vec![note(1, 0.0, 4.0, 64)])]),
    ]);
    let both = [clip(1, 0, 0.0, 8.0, 0.0), clip(2, 1, 0.0, 8.0, 0.0)];
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Song(&both),
        &tempo,
        0,
        1000,
        &[500],
        true,
        &mut cap,
    );
    assert_eq!(player.held_midi_notes(), 2);
    let mut after = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Song(&both[1..]),
        &tempo,
        1000,
        512,
        &[512],
        false,
        &mut after,
    );
    assert_eq!(after.notes_off(), vec![(0, 60)]);
    assert!(after.notes_on().is_empty());
    assert_eq!(player.held_midi_notes(), 1);
}

#[test]
fn e5_overlapping_clips_of_one_pattern_play_independently() {
    let tempo = constant_tempo(120.0);
    let set = build(vec![pattern(
        16,
        vec![
            sample_lane(
                constant_sample(60_000, 0.5),
                SamplerParams::default(),
                vec![note(1, 0.0, 1.0, 60)],
            ),
            plugin_lane(3, vec![note(1, 0.0, 1.0, 60)]),
        ],
    )]);
    let clips = [clip(1, 0, 0.0, 4.0, 0.0), clip(2, 0, 0.5, 4.0, 0.0)];
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    let pos = render_with(
        &mut player,
        &set,
        Run::Song(&clips),
        &tempo,
        0,
        13_000,
        &[512],
        true,
        &mut cap,
    );
    let mut owners: Vec<Option<u64>> = player.voices().map(|v| v.owner).collect();
    owners.sort_unstable();
    assert_eq!(owners, vec![Some(1), Some(2)]);
    render_with(
        &mut player,
        &set,
        Run::Song(&clips),
        &tempo,
        pos,
        27_000,
        &[512],
        false,
        &mut cap,
    );
    assert_eq!(cap.notes_on(), vec![(0, 60), (12_000, 60)]);
    assert_eq!(cap.notes_off(), vec![(24_000, 60), (36_000, 60)]);
    assert!(cap.midi.iter().all(|e| e.port == 3));
}

#[test]
fn e6_seek_resets_and_chases_every_note_once() {
    let tempo = constant_tempo(120.0);
    let data = constant_sample(200_000, 0.5);
    let set = build(vec![
        pattern(
            16,
            vec![
                sample_lane(
                    Arc::clone(&data),
                    SamplerParams::default(),
                    vec![note(1, 0.0, 4.0, 60)],
                ),
                plugin_lane(1, vec![note(1, 0.0, 4.0, 60)]),
            ],
        ),
        pattern(
            16,
            vec![
                sample_lane(data, SamplerParams::default(), vec![note(1, 0.0, 2.0, 64)]),
                plugin_lane(2, vec![note(1, 0.0, 2.0, 64)]),
            ],
        ),
    ]);
    let clips = [clip(1, 0, 0.0, 8.0, 0.0), clip(2, 1, 0.0, 8.0, 0.0)];
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Song(&clips),
        &tempo,
        0,
        10_000,
        &[512],
        true,
        &mut cap,
    );
    assert_eq!(player.active_voices(), 2);
    let mut seek = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Song(&clips),
        &tempo,
        30_000,
        512,
        &[512],
        true,
        &mut seek,
    );
    // Old voices faded out over 8 ms; one chased voice per sounding note.
    assert_eq!(player.active_voices(), 2);
    let mut ages: Vec<i64> = player.voices().map(|v| v.age).collect();
    ages.sort_unstable();
    assert_eq!(ages, vec![30_512, 30_512]);
    let mut offs = seek.notes_off();
    offs.sort_unstable();
    let mut ons = seek.notes_on();
    ons.sort_unstable();
    assert_eq!(offs, vec![(0, 60), (0, 64)]);
    assert_eq!(ons, vec![(0, 60), (0, 64)]);
    let first_on = seek
        .midi
        .iter()
        .position(|e| matches!(e.body, EventBody::NoteOn { .. }))
        .unwrap();
    assert!(
        seek.midi[first_on..]
            .iter()
            .all(|e| !matches!(e.body, EventBody::NoteOff { .. }))
    );
}

#[test]
fn stop_cuts_voices_and_ends_held_notes() {
    let tempo = constant_tempo(120.0);
    let set = build(vec![pattern(
        16,
        vec![
            sample_lane(
                constant_sample(60_000, 0.5),
                SamplerParams::default(),
                vec![note(1, 0.0, 2.0, 60)],
            ),
            plugin_lane(1, vec![note(1, 0.0, 2.0, 60)]),
        ],
    )]);
    let clips = [clip(1, 0, 0.0, 8.0, 0.0)];
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Song(&clips),
        &tempo,
        0,
        5000,
        &[512],
        true,
        &mut cap,
    );
    player.stop();
    assert_eq!(player.active_voices(), 0);
    // Transport stopped: nothing new starts, the held note ends at frame 0.
    let mut buf = AudioBuffer::new(2, 256);
    let mut midi = EventBuffer::with_capacity(64);
    let mut view = buf.view_mut();
    player.render_clips(
        &set, &clips, 5000, 256, false, false, &tempo, &mut view, &mut midi,
    );
    assert_eq!(midi.len(), 1);
    assert!(matches!(
        midi.as_slice()[0].body,
        EventBody::NoteOff { key: 60, .. }
    ));
    assert_eq!(midi.as_slice()[0].frame, 0);
    assert_eq!(player.held_midi_notes(), 0);
    assert!(view.channel_mut(0).iter().all(|x| *x == 0.0));
}

#[test]
fn transport_stop_lets_voices_ring_out() {
    let tempo = constant_tempo(120.0);
    let set = build(vec![pattern(
        16,
        vec![sample_lane(
            constant_sample(60_000, 0.5),
            SamplerParams {
                envelope_enabled: true,
                env_attack: 0.0,
                env_release: 0.01,
                ..SamplerParams::default()
            },
            vec![note(1, 0.0, 2.0, 60)],
        )],
    )]);
    let clips = [clip(1, 0, 0.0, 8.0, 0.0)];
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Song(&clips),
        &tempo,
        0,
        5000,
        &[512],
        true,
        &mut cap,
    );
    let mut buf = AudioBuffer::new(2, 512);
    let mut midi = EventBuffer::with_capacity(64);
    let mut view = buf.view_mut();
    player.render_clips(
        &set, &clips, 5000, 256, false, false, &tempo, &mut view, &mut midi,
    );
    // Releasing over 480 samples, still sounding.
    assert_eq!(player.active_voices(), 1);
    assert!(view.channel_mut(0)[0] > 0.0);
    player.render_clips(
        &set, &clips, 5256, 512, false, false, &tempo, &mut view, &mut midi,
    );
    assert_eq!(player.active_voices(), 0);
}

#[test]
fn a_stop_ends_sample_voices_that_have_no_envelope_to_release() {
    // A looping sample with its envelope off used to keep sounding after Stop (its "release"
    // holds gain 1 and the loop never runs out), as did a long one-shot. Each case: a note held
    // at the stop, a looping note that already ended (its voice still loops), a long one-shot.
    let looping = SamplerParams {
        loop_enabled: true,
        loop_start: 0.2,
        loop_end: 0.8,
        ..SamplerParams::default()
    };
    let cases = [
        (constant_sample(10_000, 0.5), looping, 4.0),
        (constant_sample(10_000, 0.5), looping, 0.1),
        (constant_sample(600_000, 0.5), SamplerParams::default(), 4.0),
    ];
    for (k, (data, params, length)) in cases.into_iter().enumerate() {
        let tempo = constant_tempo(120.0);
        let set = build(vec![pattern(
            16,
            vec![sample_lane(data, params, vec![note(1, 0.0, length, 60)])],
        )]);
        let clips = [clip(1, 0, 0.0, 8.0, 0.0)];
        let mut player = PatternPlayer::new(SR, 512);
        let mut cap = Capture::default();
        render_with(
            &mut player,
            &set,
            Run::Song(&clips),
            &tempo,
            0,
            5000,
            &[512],
            true,
            &mut cap,
        );
        assert_eq!(
            player.active_voices(),
            1,
            "case {k}: sounding before the stop"
        );
        let mut buf = AudioBuffer::new(2, 512);
        let mut midi = EventBuffer::with_capacity(64);
        let mut view = buf.view_mut();
        // The first stopped block fades out (8 ms), the next is silent.
        player.render_clips(
            &set, &clips, 5000, 512, false, false, &tempo, &mut view, &mut midi,
        );
        assert!(view.channel_mut(0)[0] > 0.0, "case {k}: fades, no click");
        let mut buf = AudioBuffer::new(2, 512);
        let mut view = buf.view_mut();
        player.render_clips(
            &set, &clips, 5000, 512, false, false, &tempo, &mut view, &mut midi,
        );
        assert_eq!(player.active_voices(), 0, "case {k}");
        assert!(view.channel_mut(0).iter().all(|x| *x == 0.0), "case {k}");
    }
}

#[test]
fn a_choke_group_ends_the_other_lanes_of_the_group() {
    // An "open" lane with a long sound from beat 0 and a "closed" lane that plays at beat 1
    // (24 000 frames at 120 bpm).
    let set = |open_group: u8, closed_group: u8, closed_mute: bool| {
        let open = LaneDesc {
            choke_group: open_group,
            ..sample_lane(
                constant_sample(96_000, 0.5),
                SamplerParams::default(),
                vec![note(1, 0.0, 4.0, 60), note(2, 0.5, 3.0, 60)],
            )
        };
        let closed = LaneDesc {
            choke_group: closed_group,
            mute: closed_mute,
            ..sample_lane(
                constant_sample(8, 0.0),
                SamplerParams::default(),
                vec![note(1, 1.0, 0.25, 60)],
            )
        };
        build(vec![pattern(16, vec![open, closed])])
    };
    let play = |set: &PatternSetSnapshot| {
        render(
            set,
            Run::Pattern(0, None),
            &constant_tempo(120.0),
            0,
            40_000,
            &[512],
            512,
        )
    };
    let free = play(&set(0, 0, false));
    assert!(free.left[30_000].abs() > 1e-3, "the open lane is silent");

    // Same group: the open lane's voices fade out within 8 ms of the closed lane's note.
    let choked = play(&set(3, 3, false));
    assert_eq!(choked.left[..24_000], free.left[..24_000]);
    assert!(choked.left[24_100].abs() < free.left[24_100].abs());
    assert!(choked.left[24_500..].iter().all(|s| *s == 0.0));

    // Different groups, a group of one (the lane's own notes), or a muted lane: nothing ends.
    for other in [set(3, 4, false), set(3, 0, false), set(3, 3, true)] {
        assert_eq!(play(&other).left, free.left);
    }
}

#[test]
fn a_rebuild_gives_the_snapshot_of_a_full_build() {
    let sample = constant_sample(4_000, 0.5);
    let lanes = |extra: f64| {
        vec![
            sample_lane(
                Arc::clone(&sample),
                SamplerParams::default(),
                vec![step(1, 0), step(2, 4), note(3, extra, 0.5, 62)],
            ),
            synth_lane(vec![note(1, 0.0, 1.0, 60), note(2, 2.0, 1.0, 64)]),
            plugin_lane(7, vec![note(1, 1.0, 0.5, 48)]),
        ]
    };
    let base = PatternSetDesc {
        patterns: vec![pattern(16, lanes(1.0)), pattern(32, lanes(2.0))],
    };
    let options = BuildOptions::default();
    let (first, _) = PatternSetSnapshot::build(&base, &options);
    let check = |edited: &PatternSetDesc, label: &str| {
        let (fresh, _) = PatternSetSnapshot::build(edited, &options);
        let (again, _) = PatternSetSnapshot::rebuild(&first, &base, edited, &options);
        assert_eq!(format!("{again:?}"), format!("{fresh:?}"), "{label}");
    };

    check(&base, "nothing changed");
    let mut edited = base.clone();
    edited.patterns[0].lanes[0].notes.push(step(9, 8));
    check(&edited, "a step added");
    // What the edit did not touch is the old snapshot's data, not a copy of it.
    let (again, _) = PatternSetSnapshot::rebuild(&first, &base, &edited, &options);
    let events = |set: &PatternSetSnapshot, p: usize, l: usize| {
        set.pattern(p).unwrap().lanes()[l].events().as_ptr()
    };
    assert_ne!(events(&again, 0, 0), events(&first, 0, 0));
    assert_eq!(events(&again, 0, 1), events(&first, 0, 1));
    assert!(std::ptr::eq(
        again.pattern(1).unwrap(),
        first.pattern(1).unwrap()
    ));
    assert!(std::ptr::eq(
        again.pattern(40).unwrap(),
        first.pattern(40).unwrap()
    ));
    let mut edited = base.clone();
    edited.patterns[1].lanes[1].volume = 0.3;
    edited.patterns[1].lanes.remove(2);
    check(&edited, "a lane setting changed and a lane removed");
    let mut edited = base.clone();
    edited.patterns[0].length_steps = 24;
    edited.patterns[0].lanes[0].choke_group = 2;
    check(&edited, "the length and a choke group changed");
    let mut edited = base.clone();
    edited.patterns[1].mixer[0].volume = 0.25;
    edited.patterns.push(pattern(16, lanes(3.0)));
    check(&edited, "a mixer channel changed and a pattern added");
    let mut edited = base.clone();
    edited.patterns.truncate(1);
    check(&edited, "a pattern removed");
    // The same audio in another allocation is another sample: the lane is built again.
    let mut edited = base.clone();
    edited.patterns[0].lanes[0].source = LaneSourceDesc::Sample {
        data: constant_sample(4_000, 0.5),
        params: SamplerParams::default(),
    };
    assert_ne!(edited.patterns[0].lanes[0], base.patterns[0].lanes[0]);
    check(&edited, "the sample replaced");
}

// ---------------------------------------------------------------------------------------------
// Member channels and expression MIDI of plug-in lanes
// ---------------------------------------------------------------------------------------------

/// `(frame, channel, value)` of the events `pick` selects.
fn channel_events(
    cap: &Capture,
    pick: impl Fn(&EventBody) -> Option<(u8, u32)>,
) -> Vec<(u32, u8, u32)> {
    cap.midi
        .iter()
        .filter_map(|e| pick(&e.body).map(|(channel, value)| (e.frame, channel, value)))
        .collect()
}

fn bends(cap: &Capture) -> Vec<(u32, u8, u32)> {
    channel_events(cap, |body| match *body {
        EventBody::PitchBend { channel, value } => Some((channel, value)),
        _ => None,
    })
}

fn pressures(cap: &Capture) -> Vec<(u32, u8, u32)> {
    channel_events(cap, |body| match *body {
        EventBody::ChannelPressure { channel, value } => Some((channel, value)),
        _ => None,
    })
}

/// A plug-in lane with a pressure-curve note (id 1, half a beat) and a plain note (id 2).
fn pressure_set() -> PatternSetSnapshot {
    let mut curved = note(1, 0.0, 0.5, 60);
    curved.expression = ExpressionDesc {
        mode: ExprMode::ManualPoints,
        target: ExprTarget::Pressure,
        points: vec![
            ExprPoint {
                time: 0.0,
                value: -1.0,
                ..ExprPoint::default()
            },
            ExprPoint {
                time: 1.0,
                value: 1.0,
                ..ExprPoint::default()
            },
        ],
        ..ExpressionDesc::default()
    };
    build(vec![pattern(
        16,
        vec![plugin_lane(5, vec![curved, note(2, 0.0, 0.5, 64)])],
    )])
}

/// 1.x: the curve drives the target of the point it is at
/// (the last one at or before it), not only the note's own.
#[test]
fn a_points_own_target_takes_the_curve_from_that_point_on() {
    let mut curved = note(1, 0.0, 0.5, 60);
    curved.expression = ExpressionDesc {
        mode: ExprMode::ManualPoints,
        target: ExprTarget::Pressure,
        points: vec![
            ExprPoint {
                time: 0.0,
                value: -1.0,
                ..ExprPoint::default()
            },
            ExprPoint {
                time: 0.5,
                value: 0.0,
                target: Some(ExprTarget::Timbre),
                ..ExprPoint::default()
            },
            ExprPoint {
                time: 1.0,
                value: 1.0,
                target: Some(ExprTarget::Timbre),
                ..ExprPoint::default()
            },
        ],
        ..ExpressionDesc::default()
    };
    let set = build(vec![pattern(16, vec![plugin_lane(5, vec![curved])])]);
    let tempo = constant_tempo(120.0);
    let cap = render(&set, Run::Pattern(0, None), &tempo, 0, 16_000, &[512], 512);
    // The note lasts 12 000 frames; the Timbre point is at 6 000.
    let pressure: Vec<u32> = cap
        .midi
        .iter()
        .filter_map(|e| match e.body {
            EventBody::ChannelPressure { channel: 1, .. } if e.frame > 0 && e.frame < 12_000 => {
                Some(e.frame)
            }
            _ => None,
        })
        .collect();
    let timbre: Vec<(u32, u32)> = cap
        .midi
        .iter()
        .filter_map(|e| match e.body {
            EventBody::ControlChange {
                channel: 1,
                controller: 74,
                value,
            } if e.frame > 0 && e.frame < 12_000 => Some((e.frame, value)),
            _ => None,
        })
        .collect();
    assert!(!pressure.is_empty());
    assert!(pressure.iter().all(|&f| f < 6_000), "{pressure:?}");
    assert!(timbre.len() > 20, "{}", timbre.len());
    assert!(timbre.iter().all(|&(f, _)| f >= 6_000), "{timbre:?}");
    // Rising from the middle (0.0) to the top.
    assert!(timbre.windows(2).all(|w| w[0].1 < w[1].1));
    assert!(timbre.last().unwrap().1 >= up7(125));
    // Both moved targets are reset at the note-off.
    assert!(cap.midi.iter().any(|e| e.frame == 12_000
        && e.body
            == EventBody::ControlChange {
                channel: 1,
                controller: 74,
                value: up7(64),
            }));
}

#[test]
fn an_expressive_note_plays_on_a_member_channel_with_setup_stream_and_reset() {
    let set = pressure_set();
    let lane = first_lane(&set);
    assert!(lane.has_mpe);
    assert_eq!(lane.note(1).unwrap().mpe_channel, 2);
    assert_eq!(lane.note(2).unwrap().mpe_channel, 0);

    let tempo = constant_tempo(120.0);
    let cap = render(&set, Run::Pattern(0, None), &tempo, 0, 16_000, &[512], 512);
    // Frame 0: the zone on channel 1, then the member channel setup, then the note-ons.
    let at_zero: Vec<&Event> = cap.midi.iter().filter(|e| e.frame == 0).collect();
    let cc = |channel: u8, controller: u8, value: u8| EventBody::ControlChange {
        channel,
        controller,
        value: up7(value),
    };
    let expected = [
        cc(0, 101, 0),
        cc(0, 100, 6),
        cc(0, 6, 15),
        cc(0, 101, 127),
        cc(0, 100, 127),
        cc(1, 101, 0),
        cc(1, 100, 0),
        cc(1, 6, 48),
        cc(1, 38, 0),
        cc(1, 101, 127),
        cc(1, 100, 127),
        EventBody::PitchBend {
            channel: 1,
            value: up14(8192),
        },
        EventBody::ChannelPressure {
            channel: 1,
            value: up7(0),
        },
        cc(1, 74, 64),
        cc(1, 11, 127),
        cc(1, 1, 0),
        // The curve starts at -1: pressure 0.
        EventBody::ChannelPressure {
            channel: 1,
            value: up7(0),
        },
    ];
    assert_eq!(at_zero.len(), expected.len() + 2, "{at_zero:?}");
    for (event, body) in at_zero.iter().zip(&expected) {
        assert_eq!(event.body, *body);
        assert_eq!(event.port, 5);
    }
    let ons: Vec<(u8, u8)> = cap
        .midi
        .iter()
        .filter_map(|e| match e.body {
            EventBody::NoteOn { channel, key, .. } => Some((channel, key)),
            _ => None,
        })
        .collect();
    assert_eq!(ons.len(), 2);
    assert!(ons.contains(&(1, 60)) && ons.contains(&(0, 64)));

    // The curve as channel pressure on the member channel: every 32 samples from the note
    // start, only when the value moved, rising to the top, then back to 0 at the note-off.
    let stream = pressures(&cap);
    let (reset, stream) = stream[2..].split_last().unwrap();
    assert!(
        stream.len() > 100 && stream.len() <= 127,
        "{}",
        stream.len()
    );
    assert!(stream.iter().all(|(frame, channel, _)| {
        *channel == 1 && frame % 32 == 0 && *frame > 0 && *frame < 12_000
    }));
    assert!(
        stream
            .windows(2)
            .all(|w| w[0].2 < w[1].2 && w[0].0 < w[1].0)
    );
    assert!(stream.last().unwrap().2 >= up7(125));
    assert_eq!(*reset, (12_000, 1, up7(0)));
    // Only the pressure was moved: no other controller is reset, the wheel stays alone.
    assert_eq!(bends(&cap).len(), 1);
    let off = cap
        .midi
        .iter()
        .position(|e| {
            matches!(
                e.body,
                EventBody::NoteOff {
                    channel: 1,
                    key: 60,
                    ..
                }
            )
        })
        .unwrap();
    assert_eq!(cap.midi[off].frame, 12_000);
    assert!(matches!(
        cap.midi[off + 1].body,
        EventBody::ChannelPressure { channel: 1, .. }
    ));
    assert_eq!(cap.stats.midi_dropped, 0);
}

#[test]
fn expression_midi_does_not_depend_on_the_block_partition() {
    let set = pressure_set();
    let tempo = constant_tempo(120.0);
    let reference = render(&set, Run::Pattern(0, None), &tempo, 0, 30_000, &[512], 512);
    for blocks in [&[64usize, 100, 7][..], &[1, 31, 33], &[480]] {
        let got = render(&set, Run::Pattern(0, None), &tempo, 0, 30_000, blocks, 512);
        assert_eq!(reference.midi, got.midi, "{blocks:?}");
    }
}

#[test]
fn a_legato_glide_bends_its_member_channel_and_avoids_other_lanes_channels() {
    // Lane 0 glides from C to G; lane 1 plays the same plug-in on channel 2, the member
    // channel the pattern would give the glide.
    let mut gliding = plugin_lane(5, vec![note(1, 0.0, 1.0, 60), note(2, 1.0, 1.0, 67)]);
    gliding.connections = vec![legato(1, 2)];
    let mut other = plugin_lane(5, vec![note(1, 0.0, 2.0, 40)]);
    other.midi_channel = 2;
    let set = build(vec![pattern(16, vec![gliding, other])]);
    let lane = first_lane(&set);
    assert_eq!(lane.note(1).unwrap().mpe_channel, 2);
    assert_eq!(lane.note(2).unwrap().mpe_channel, 2);

    let tempo = constant_tempo(120.0);
    let cap = render(&set, Run::Pattern(0, None), &tempo, 0, 50_000, &[512], 512);
    let ons: Vec<(u32, u8, u8)> = cap
        .midi
        .iter()
        .filter_map(|e| match e.body {
            EventBody::NoteOn { channel, key, .. } => Some((e.frame, channel, key)),
            _ => None,
        })
        .collect();
    // One voice on member channel 3 (index 2): the legato target has no note-on.
    assert_eq!(ons.len(), 2, "{ons:?}");
    assert!(ons.contains(&(0, 2, 60)) && ons.contains(&(0, 1, 40)));
    // The glide: the last 0.2 beats of the first note (4800 frames), rising towards +7
    // semitones on the 48 semitone range.
    let all = bends(&cap);
    assert!(all.iter().all(|(_, channel, _)| *channel == 2));
    assert_eq!(all[0], (0, 2, up14(8192)));
    let (reset, glide) = all[1..].split_last().unwrap();
    assert!(glide.len() > 20, "{}", glide.len());
    assert!(
        glide
            .iter()
            .all(|(frame, _, _)| { frame % 32 == 0 && *frame >= 19_200 && *frame < 24_000 })
    );
    assert!(glide.windows(2).all(|w| w[0].2 <= w[1].2));
    let top = glide.last().unwrap().2;
    assert!(top > up14(9300) && top <= up14(9387), "{top}");
    // The voice ends with the second note; the wheel goes back to the centre after it.
    assert_eq!(*reset, (48_000, 2, up14(8192)));
    let offs: Vec<(u32, u8, u8)> = cap
        .midi
        .iter()
        .filter_map(|e| match e.body {
            EventBody::NoteOff { channel, key, .. } => Some((e.frame, channel, key)),
            _ => None,
        })
        .collect();
    assert!(offs.contains(&(48_000, 2, 60)), "{offs:?}");
}

#[test]
fn vibrato_alone_bends_the_member_channel_and_is_reset() {
    let mut wobbling = note(1, 0.0, 1.0, 60);
    wobbling.vibrato = Some(VibratoDesc {
        rate_hz: 6.0,
        delay_beats: 0.0,
        drift: 0.0,
        depth_points: vec![(0.0, 50.0), (1.0, 50.0)],
    });
    let set = build(vec![pattern(16, vec![plugin_lane(5, vec![wobbling])])]);
    assert_eq!(first_lane(&set).note(1).unwrap().mpe_channel, 2);
    let tempo = constant_tempo(120.0);
    let cap = render(&set, Run::Pattern(0, None), &tempo, 0, 30_000, &[512], 512);
    let all = bends(&cap);
    assert_eq!(all[0], (0, 1, up14(8192)));
    let (reset, vibrato) = all[1..].split_last().unwrap();
    assert_eq!(*reset, (24_000, 1, up14(8192)));
    assert!(vibrato.len() > 100, "{}", vibrato.len());
    assert!(vibrato.iter().all(|(frame, channel, _)| {
        *channel == 1 && frame % 32 == 0 && *frame > 0 && *frame < 24_000
    }));
    // Half a semitone at most on the 48 semitone range, both ways.
    let (low, high) = vibrato
        .iter()
        .fold((u32::MAX, 0), |(low, high), (_, _, v)| {
            (low.min(*v), high.max(*v))
        });
    assert!(low < up14(8192 - 40) && low >= up14(8192 - 90), "{low}");
    assert!(high > up14(8192 + 40) && high <= up14(8192 + 90), "{high}");
}

/// Pattern mode after a cursor move while stopped (the step ruler's `LocatePattern`): the steps
/// after the cursor sound in the first pass, not only after the wrap (a kick on
/// step 12 stayed silent until the pattern came round).
#[test]
fn pattern_mode_plays_the_steps_after_a_moved_cursor_in_the_first_pass() {
    let set = build(vec![pattern(
        16,
        vec![sample_lane(
            constant_sample(2_000, 0.5),
            SamplerParams::default(),
            vec![step(1, 12)],
        )],
    )]);
    let tempo = constant_tempo(120.0);
    let mut player = PatternPlayer::new(SR, 512);
    let mut buf = AudioBuffer::new(2, 512);
    let mut midi = EventBuffer::with_capacity(64);
    // Stopped at the cursor: the engine renders the standing pattern too.
    for _ in 0..4 {
        let mut view = buf.view_mut();
        player.render_pattern(
            &set, 0, None, 48_000, 512, false, false, &tempo, &mut view, &mut midi,
        );
    }
    let mut cap = Capture::default();
    render_with(
        &mut player,
        &set,
        Run::Pattern(0, None),
        &tempo,
        48_000,
        48_000,
        &[512],
        true,
        &mut cap,
    );
    // Step 12 is one beat after the cursor (the voice's first sample is its attack's zero).
    let first = cap.left.iter().position(|s| *s != 0.0);
    assert!(
        first.is_some_and(|f| (24_000..24_016).contains(&f)),
        "{first:?}"
    );
}

#[test]
fn a_pattern_edit_while_playing_ends_only_the_changed_plug_in_notes() {
    let tempo = constant_tempo(120.0);
    let lane = |notes| build(vec![pattern(16, vec![plugin_lane(1, notes)])]);
    let both = lane(vec![note(1, 0.0, 4.0, 60), note(2, 0.0, 4.0, 64)]);
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    let run = Run::Pattern(0, None);
    // Two beats in.
    let pos = render_with(
        &mut player,
        &both,
        run,
        &tempo,
        0,
        48_000,
        &[512],
        true,
        &mut cap,
    );
    assert_eq!(cap.notes_on(), vec![(0, 60), (0, 64)]);

    // E4 deleted: only its note-off, at the edit; C4 goes on.
    let only_c = lane(vec![note(1, 0.0, 4.0, 60)]);
    player.pattern_set_changed();
    let pos = render_with(
        &mut player,
        &only_c,
        run,
        &tempo,
        pos,
        512,
        &[512],
        false,
        &mut cap,
    );
    assert_eq!(cap.notes_off(), vec![(48_000, 64)]);
    assert_eq!(cap.notes_on().len(), 2);

    // A note added under the playhead starts at once; C4 shortened to 2.5 beats ends there
    // instead of at the wrap, where it starts again.
    let edited = lane(vec![note(1, 0.0, 2.5, 60), note(3, 1.0, 2.0, 67)]);
    player.pattern_set_changed();
    render_with(
        &mut player,
        &edited,
        run,
        &tempo,
        pos,
        48_000,
        &[512],
        false,
        &mut cap,
    );
    assert_eq!(
        cap.notes_on(),
        vec![(0, 60), (0, 64), (48_512, 67), (96_000, 60)]
    );
    assert_eq!(
        cap.notes_off(),
        vec![(48_000, 64), (60_000, 60), (72_000, 67)]
    );
}

/// The legato pair (C4 for a beat, then E4 for a beat) on a plug-in lane, optionally without its
/// connection, muted, or with a third note the second one leads to.
fn legato_lane(connections: &[(u32, u32)], mute: bool) -> PatternSetSnapshot {
    let notes = vec![
        note(1, 0.0, 1.0, 60),
        note(2, 1.0, 1.0, 64),
        note(3, 2.0, 1.0, 67),
    ];
    build(vec![pattern(
        16,
        vec![LaneDesc {
            connections: connections.iter().map(|&(a, b)| legato(a, b)).collect(),
            mute,
            ..plugin_lane(1, notes)
        }],
    )])
}

/// Plays `before` for `first` frames, then `after` (as an edit of the set, or as a new plan
/// brings it: without a word to the player) for the rest of `total` frames.
fn played_across(
    before: &PatternSetSnapshot,
    after: &PatternSetSnapshot,
    told: bool,
    first: usize,
    total: usize,
) -> (Capture, usize) {
    let tempo = constant_tempo(120.0);
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    let run = Run::Pattern(0, None);
    let pos = render_with(
        &mut player,
        before,
        run,
        &tempo,
        0,
        first,
        &[512],
        true,
        &mut cap,
    );
    if told {
        player.pattern_set_changed();
    }
    render_with(
        &mut player,
        after,
        run,
        &tempo,
        pos,
        total - first,
        &[512],
        false,
        &mut cap,
    );
    (cap, player.held_midi_notes())
}

#[test]
fn a_legato_note_ends_by_its_length_when_its_lane_is_muted() {
    let playing = legato_lane(&[(1, 2), (2, 3)], false);
    let muted = legato_lane(&[(1, 2), (2, 3)], true);
    for told in [true, false] {
        // Half a beat into the first note: it ends after its beat, nothing starts.
        let (cap, held) = played_across(&playing, &muted, told, 12_288, 90_112);
        assert_eq!(cap.notes_on(), [(0, 60)], "told {told}");
        assert_eq!(cap.notes_off(), [(24_000, 60)], "told {told}");
        assert_eq!(held, 0);
        // In the second note of the chain, which sounds as the voice of the first.
        let (cap, held) = played_across(&playing, &muted, told, 36_864, 90_112);
        assert_eq!(cap.notes_on(), [(0, 60)], "told {told}");
        assert_eq!(cap.notes_off(), [(48_000, 60)], "told {told}");
        assert_eq!(held, 0);
    }
}

#[test]
fn a_legato_note_ends_by_its_length_when_its_connection_is_removed() {
    let linked = legato_lane(&[(1, 2), (2, 3)], false);
    let first_gone = legato_lane(&[(2, 3)], false);
    let second_gone = legato_lane(&[(1, 2)], false);
    for told in [true, false] {
        let (cap, held) = played_across(&linked, &first_gone, told, 12_288, 90_112);
        assert_eq!(cap.notes_on(), [(0, 60), (24_000, 64)], "told {told}");
        assert_eq!(cap.notes_off(), [(24_000, 60), (72_000, 64)], "told {told}");
        assert_eq!(held, 0);
        let (cap, held) = played_across(&linked, &second_gone, told, 36_864, 90_112);
        assert_eq!(cap.notes_on(), [(0, 60), (48_000, 67)], "told {told}");
        assert_eq!(cap.notes_off(), [(48_000, 60), (72_000, 67)], "told {told}");
        assert_eq!(held, 0);
        // Untouched, the chain is one voice.
        let (cap, held) = played_across(&linked, &linked, told, 36_864, 90_112);
        assert_eq!(cap.notes_on(), [(0, 60)]);
        assert_eq!(cap.notes_off(), [(72_000, 60)]);
        assert_eq!(held, 0);
    }
}

#[test]
fn a_pattern_edit_while_playing_releases_only_the_voices_of_changed_notes() {
    let tempo = constant_tempo(120.0);
    let data = constant_sample(200_000, 0.5);
    let lane = |notes| {
        build(vec![pattern(
            16,
            vec![sample_lane(
                Arc::clone(&data),
                SamplerParams::default(),
                notes,
            )],
        )])
    };
    let gated = |player: &PatternPlayer| {
        player
            .voices()
            .filter(|v| v.active && !v.releasing)
            .map(|v| v.note_midi)
            .collect::<Vec<_>>()
    };
    let both = lane(vec![note(1, 0.0, 4.0, 60), note(2, 0.0, 4.0, 64)]);
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    let run = Run::Pattern(0, None);
    let pos = render_with(
        &mut player,
        &both,
        run,
        &tempo,
        0,
        48_000,
        &[512],
        true,
        &mut cap,
    );
    let mut keys = gated(&player);
    keys.sort_unstable();
    assert_eq!(keys, vec![60, 64]);

    // E4 deleted: its voice releases, C4's goes on.
    let only_c = lane(vec![note(1, 0.0, 4.0, 60)]);
    player.pattern_set_changed();
    let pos = render_with(
        &mut player,
        &only_c,
        run,
        &tempo,
        pos,
        512,
        &[512],
        false,
        &mut cap,
    );
    assert_eq!(gated(&player), vec![60]);

    // A note added under the playhead starts; C4 shortened to 2.5 beats closes its gate there.
    let edited = lane(vec![note(1, 0.0, 2.5, 60), note(3, 1.0, 2.0, 67)]);
    player.pattern_set_changed();
    render_with(
        &mut player,
        &edited,
        run,
        &tempo,
        pos,
        512,
        &[512],
        false,
        &mut cap,
    );
    let mut keys = gated(&player);
    keys.sort_unstable();
    assert_eq!(keys, vec![60, 67]);
    let c = player
        .voices()
        .find(|v| v.active && !v.releasing && v.note_midi == 60)
        .unwrap();
    // 2.5 beats (60 000 samples) from the onset; 49 024 samples have played.
    assert!(
        (10_975..=10_977).contains(&c.release_in),
        "{}",
        c.release_in
    );
}

fn note_on(key: u8, velocity: f32) -> EventBody {
    EventBody::NoteOn {
        channel: 0,
        key,
        velocity,
        note_id: -1,
        tuning: 0.0,
    }
}

fn note_off(key: u8) -> EventBody {
    EventBody::NoteOff {
        channel: 0,
        key,
        velocity: 0.0,
        note_id: -1,
    }
}

#[test]
fn a_preview_note_plays_the_lane_voice_while_stopped_until_its_note_off() {
    let set = build(vec![pattern(
        16,
        vec![sample_lane(
            constant_sample(96_000, 0.5),
            SamplerParams::default(),
            vec![],
        )],
    )]);
    let tempo = constant_tempo(120.0);
    let mut player = PatternPlayer::new(SR, 512);
    let mut buf = AudioBuffer::new(2, 512);
    let mut midi = EventBuffer::with_capacity(64);
    let mut block = |player: &mut PatternPlayer| {
        buf.clear();
        {
            let mut view = buf.view_mut();
            player.render_pattern(
                &set, 0, None, 0, 512, false, false, &tempo, &mut view, &mut midi,
            );
        }
        buf.channel(0).iter().fold(0.0f32, |a, s| a.max(s.abs()))
    };
    let previews = |player: &PatternPlayer| {
        player
            .voices()
            .filter(|v| v.active && !v.releasing && v.owner == Some(PREVIEW_OWNER))
            .count()
    };
    assert!(player.preview_note_at(0, 0, note_on(60, 0.8), 0));
    let mut peak = 0.0;
    for _ in 0..8 {
        peak = block(&mut player);
    }
    // The stopped transport does not end it.
    assert!(peak > 0.01, "{peak}");
    assert_eq!(previews(&player), 1);

    // The note-off closes the gate.
    assert!(player.preview_note_at(0, 0, note_off(60), 0));
    block(&mut player);
    assert_eq!(previews(&player), 0);
    assert!(player.voices().any(|v| v.active && v.releasing));
    // Other events are not previews.
    assert!(!player.preview_note_at(
        0,
        0,
        EventBody::ProgramChange {
            channel: 0,
            program: 1,
            bank: None,
        },
        0
    ));
}

/// 1.x (pad preview queue): a same-note retrigger keeps the one-shot
/// before it, a hard stop leaves no queued preview to start later, and a full queue still takes
/// the note release, so no voice is left held.
#[test]
fn preview_retrigger_stop_and_a_full_queue_leave_no_stuck_voice() {
    let set = build(vec![pattern(
        16,
        vec![sample_lane(
            constant_sample(96_000, 0.5),
            SamplerParams::default(),
            vec![],
        )],
    )]);
    let tempo = constant_tempo(120.0);
    let mut player = PatternPlayer::new(SR, 512);
    let mut buf = AudioBuffer::new(2, 512);
    let mut midi = EventBuffer::with_capacity(64);
    let mut block = |player: &mut PatternPlayer| {
        buf.clear();
        let mut view = buf.view_mut();
        player.render_pattern(
            &set, 0, None, 0, 512, false, false, &tempo, &mut view, &mut midi,
        );
    };
    let sounding = |player: &PatternPlayer| player.voices().filter(|v| v.active).count();
    let held =
        |player: &PatternPlayer| player.voices().filter(|v| v.active && !v.releasing).count();

    // Same-note retrigger: the preceding one-shot keeps sounding beside the new one.
    assert!(player.preview_note_at(0, 0, note_on(60, 0.8), 0));
    block(&mut player);
    assert!(player.preview_note_at(0, 0, note_on(60, 0.85), 0));
    block(&mut player);
    assert_eq!(
        sounding(&player),
        2,
        "same-note retrigger truncated the one before"
    );

    // A queued preview does not start after a hard stop.
    assert!(player.preview_note_at(0, 0, note_on(62, 0.8), 0));
    player.stop();
    block(&mut player);
    assert_eq!(sounding(&player), 0, "the stop revived a queued preview");

    // A full queue refuses starts but takes the release.
    let mut queued = 0;
    while queued < 300 && player.preview_note_at(0, 0, note_on(60, 0.8), 0) {
        queued += 1;
    }
    assert!(queued > 0 && queued < 300, "{queued}");
    assert!(
        player.preview_note_at(0, 0, note_off(60), 0),
        "a full queue dropped the release"
    );
    block(&mut player);
    assert_eq!(held(&player), 0, "a full queue left a held voice");
}

#[test]
fn a_preview_note_reaches_the_plug_in_of_a_lane_while_the_pattern_plays() {
    let tempo = constant_tempo(120.0);
    let set = build(vec![pattern(
        16,
        vec![plugin_lane(1, vec![note(1, 0.0, 4.0, 60)])],
    )]);
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    let run = Run::Pattern(0, None);
    let pos = render_with(
        &mut player,
        &set,
        run,
        &tempo,
        0,
        4096,
        &[512],
        true,
        &mut cap,
    );
    assert!(player.preview_note_at(0, 0, note_on(72, 1.0), 0));
    let pos = render_with(
        &mut player,
        &set,
        run,
        &tempo,
        pos,
        512,
        &[512],
        false,
        &mut cap,
    );
    // A locate does not end it; the pattern's own note restarts.
    let pos = render_with(
        &mut player,
        &set,
        run,
        &tempo,
        pos + 1000,
        512,
        &[512],
        true,
        &mut cap,
    );
    assert!(player.preview_note_at(0, 0, note_off(72), 0));
    render_with(
        &mut player,
        &set,
        run,
        &tempo,
        pos,
        512,
        &[512],
        false,
        &mut cap,
    );
    assert_eq!(cap.notes_on(), vec![(0, 60), (4096, 72), (4608, 60)]);
    assert_eq!(cap.notes_off(), vec![(4608, 60), (5120, 72)]);
}

#[test]
fn clip_gain_scales_the_voices_a_clip_starts() {
    let tempo = constant_tempo(120.0);
    let set = build(vec![pattern(
        16,
        vec![sample_lane(
            constant_sample(48_000, 0.5),
            SamplerParams::default(),
            vec![note(1, 0.0, 1.0, 60)],
        )],
    )]);
    let run = |gain: f32| {
        let clips = [PatternClipRef {
            gain,
            ..clip(1, 0, 0.0, 4.0, 0.0)
        }];
        render(&set, Run::Song(&clips), &tempo, 0, 12_000, &[512], 512)
    };
    let unity = run(1.0);
    let peak = unity.left.iter().fold(0.0f32, |a, x| a.max(x.abs()));
    assert!(peak > 0.01, "the lane sounds: {peak}");
    // Above the voice gain clamp too: the clip gain comes after it (legacy: the gain of the
    // clip holding the pattern's bounce).
    for gain in [0.5f32, 2.0] {
        let scaled = run(gain);
        for (i, (a, b)) in unity.left.iter().zip(&scaled.left).enumerate() {
            assert!(
                (a * gain - b).abs() <= 1.0e-6,
                "gain {gain}, frame {i}: {a} {b}"
            );
        }
        for (a, b) in unity.right.iter().zip(&scaled.right) {
            assert!((a * gain - b).abs() <= 1.0e-6);
        }
    }
    for gain in [0.0f32, -1.0, f32::NAN] {
        let silent = run(gain);
        assert!(silent.left.iter().chain(&silent.right).all(|x| *x == 0.0));
    }
}

/// A Song-mode clip plays only the notes its lane's view shows
/// (step notes in the step view, piano-roll notes in the piano roll, both in hybrid); Pattern
/// mode plays every note.
#[test]
fn song_clips_play_only_the_notes_their_lane_view_shows() {
    let tempo = constant_tempo(120.0);
    let set_with = |view: LaneView| {
        build(vec![pattern(
            16,
            vec![LaneDesc {
                view,
                ..plugin_lane(1, vec![step(1, 0), note(2, 0.5, 0.25, 72)])
            }],
        )])
    };
    let keys = |cap: &Capture| -> Vec<u8> { cap.notes_on().iter().map(|&(_, k)| k).collect() };
    let clips = [clip(1, 0, 0.0, 4.0, 0.0)];
    let song = |view| {
        keys(&render(
            &set_with(view),
            Run::Song(&clips),
            &tempo,
            0,
            48_000,
            &[512],
            512,
        ))
    };
    assert_eq!(song(LaneView::Step), vec![60]);
    assert_eq!(song(LaneView::Midi), vec![72]);
    assert_eq!(song(LaneView::Hybrid), vec![60, 72]);
    let pattern_mode = render(
        &set_with(LaneView::Step),
        Run::Pattern(0, None),
        &tempo,
        0,
        48_000,
        &[512],
        512,
    );
    assert_eq!(keys(&pattern_mode), vec![60, 72]);

    // A sample lane: the piano-roll view hides its only (step) note in Song mode.
    let hidden = build(vec![pattern(
        16,
        vec![LaneDesc {
            view: LaneView::Midi,
            ..sample_lane(
                constant_sample(4_800, 0.5),
                SamplerParams::default(),
                vec![step(1, 0)],
            )
        }],
    )]);
    let cap = render(&hidden, Run::Song(&clips), &tempo, 0, 24_000, &[512], 512);
    assert!(cap.left.iter().all(|&s| s == 0.0));
    let cap = render(
        &hidden,
        Run::Pattern(0, None),
        &tempo,
        0,
        24_000,
        &[512],
        512,
    );
    assert!(cap.left.iter().any(|&s| s != 0.0));
    assert!(
        set_with(LaneView::Hybrid).pattern(0).unwrap().lanes()[0]
            .song_events
            .is_none()
    );
}

/// As in 1.x: a lane without a
/// sample (a "Kick" whose file is gone) starts no voice and stays silent; a plug-in lane makes
/// no internal voice, only MIDI; a panic (hard stop) clears every voice and a second one is
/// harmless.
#[test]
fn silent_and_plug_in_lanes_start_no_voice_and_a_panic_clears_everything() {
    let notes = vec![note(1, 0.0, 1.0, 36), note(2, 1.0, 1.0, 36)];
    let empty = LaneDesc {
        source: LaneSourceDesc::None,
        notes: notes.clone(),
        ..LaneDesc::default()
    };
    let (player, cap) = render_single_lane(empty, 48_000);
    assert_eq!(player.active_voices(), 0);
    assert!(cap.left.iter().chain(&cap.right).all(|s| *s == 0.0));
    assert!(cap.midi.is_empty());

    let (player, cap) = render_single_lane(plugin_lane(1, notes.clone()), 48_000);
    assert_eq!(
        player.active_voices(),
        0,
        "a plug-in lane has no internal voice"
    );
    assert!(cap.left.iter().all(|s| *s == 0.0));
    assert!(!cap.notes_on().is_empty(), "it plays through MIDI");

    let (mut player, _) = render_single_lane(synth_lane(notes), 30_000);
    assert!(player.active_voices() > 0);
    player.stop();
    assert_eq!(player.active_voices(), 0);
    player.stop();
    assert_eq!(player.active_voices(), 0, "a second panic changes nothing");
    player.reset();
    assert_eq!((player.active_voices(), player.held_midi_notes()), (0, 0));
}

/// As in 1.x: stopping the transport
/// releases the voices of the playing pattern but keeps a held editor preview sounding.
#[test]
fn a_transport_stop_releases_the_pattern_voices_and_keeps_a_held_preview() {
    let set = build(vec![pattern(
        16,
        vec![sample_lane(
            constant_sample(192_000, 0.5),
            SamplerParams::default(),
            vec![note(1, 0.0, 4.0, 60)],
        )],
    )]);
    let tempo = constant_tempo(120.0);
    let mut player = PatternPlayer::new(SR, 512);
    let mut buf = AudioBuffer::new(2, 512);
    let mut midi = EventBuffer::with_capacity(64);
    let mut pos = 0i64;
    let mut block = |player: &mut PatternPlayer, rolling: bool, pos: &mut i64| {
        buf.clear();
        let mut view = buf.view_mut();
        *pos = player.render_pattern(
            &set,
            0,
            None,
            *pos,
            512,
            *pos == 0,
            rolling,
            &tempo,
            &mut view,
            &mut midi,
        );
    };
    let sounding = |player: &PatternPlayer, preview: bool| {
        player
            .voices()
            .filter(|v| v.active && !v.releasing && (v.owner == Some(PREVIEW_OWNER)) == preview)
            .count()
    };
    block(&mut player, true, &mut pos);
    assert!(player.preview_note_at(0, 0, note_on(64, 0.8), 0));
    block(&mut player, true, &mut pos);
    assert_eq!((sounding(&player, false), sounding(&player, true)), (1, 1));
    // The transport stops: the pattern's voice releases, the held preview does not.
    block(&mut player, false, &mut pos);
    assert_eq!((sounding(&player, false), sounding(&player, true)), (0, 1));
    assert!(
        player
            .voices()
            .any(|v| v.active && v.owner == Some(PREVIEW_OWNER) && v.note_midi == 64)
    );
}

/// Keys of the note-ons and note-offs of one render.
fn on_off_keys(midi: &EventBuffer) -> (Vec<u8>, Vec<u8>) {
    let mut on = Vec::new();
    let mut off = Vec::new();
    for e in midi.as_slice() {
        match e.body {
            EventBody::NoteOn { key, .. } => on.push(key),
            EventBody::NoteOff { key, .. } => off.push(key),
            _ => {}
        }
    }
    (on, off)
}

/// As in 1.x: stopping the
/// transport releases the playback note of a plug-in lane with one note-off and keeps the held
/// live preview note on the same plug-in until its own note-off.
#[test]
fn a_transport_stop_flushes_only_the_plug_in_playback_note_and_keeps_its_preview() {
    let set = build(vec![pattern(
        16,
        vec![plugin_lane(1, vec![note(1, 0.0, 4.0, 60)])],
    )]);
    let tempo = constant_tempo(120.0);
    let mut player = PatternPlayer::new(SR, 512);
    let mut buf = AudioBuffer::new(2, 512);
    let mut midi = EventBuffer::with_capacity(64);
    let mut pos = 0i64;
    let mut block = |player: &mut PatternPlayer, rolling: bool, pos: &mut i64| {
        buf.clear();
        midi.clear();
        let mut view = buf.view_mut();
        *pos = player.render_pattern(
            &set,
            0,
            None,
            *pos,
            512,
            *pos == 0,
            rolling,
            &tempo,
            &mut view,
            &mut midi,
        );
        on_off_keys(&midi)
    };
    assert_eq!(block(&mut player, true, &mut pos), (vec![60], vec![]));
    assert!(player.preview_note_at(0, 0, note_on(64, 0.8), 0));
    assert_eq!(block(&mut player, true, &mut pos), (vec![64], vec![]));
    assert_eq!(player.held_midi_notes(), 2);
    // The transport stops: one note-off, the playback note's; the preview stays held.
    assert_eq!(block(&mut player, false, &mut pos), (vec![], vec![60]));
    assert_eq!(player.held_midi_notes(), 1);
    for _ in 0..4 {
        assert_eq!(block(&mut player, false, &mut pos), (vec![], vec![]));
    }
    assert!(player.preview_note_at(0, 0, note_off(64), 0));
    assert_eq!(block(&mut player, false, &mut pos), (vec![], vec![64]));
    assert_eq!(player.held_midi_notes(), 0);
}

/// As in 1.x: a preview queued on a plug-in lane while stopped plays in the very next block; a
/// panic (`stop`) then silences the sample and synth lanes, drops the preview note-on still
/// queued, and ends every held plug-in note in one cleanup block, after which the plug-in gets
/// nothing (1.x bounds that tail to 8 blocks).
#[test]
fn a_stopped_preview_plays_next_block_and_a_panic_leaves_one_cleanup_block_without_note_on() {
    let set = build(vec![pattern(
        16,
        vec![
            sample_lane(
                constant_sample(192_000, 0.5),
                SamplerParams::default(),
                vec![note(1, 0.0, 4.0, 36)],
            ),
            plugin_lane(1, vec![note(1, 0.0, 4.0, 60)]),
            synth_lane(vec![note(1, 0.0, 4.0, 48)]),
        ],
    )]);
    let tempo = constant_tempo(120.0);
    let mut player = PatternPlayer::new(SR, 512);
    let mut buf = AudioBuffer::new(2, 512);
    let mut midi = EventBuffer::with_capacity(64);
    let mut pos = 0i64;
    let mut block = |player: &mut PatternPlayer, rolling: bool, pos: &mut i64| {
        buf.clear();
        midi.clear();
        let peak = {
            let mut view = buf.view_mut();
            *pos = player.render_pattern(
                &set,
                0,
                None,
                *pos,
                512,
                *pos == 0,
                rolling,
                &tempo,
                &mut view,
                &mut midi,
            );
            view.channel_mut(0)
                .iter()
                .fold(0.0f32, |a, s| a.max(s.abs()))
        };
        (on_off_keys(&midi), peak)
    };
    // Stopped: a preview queued now is in the first block after it, at frame 0.
    assert!(player.preview_note_at(0, 1, note_on(67, 0.8), 0));
    assert_eq!(block(&mut player, false, &mut pos).0, (vec![67], vec![]));
    // Playing: the lanes sound and the plug-in holds its note and the preview.
    pos = 0;
    let ((on, _), peak) = block(&mut player, true, &mut pos);
    assert_eq!(on, vec![60]);
    assert!(peak > 0.01, "{peak}");
    assert!(player.active_voices() >= 2);
    assert_eq!(player.held_midi_notes(), 2);
    // A preview note-on still queued when the panic comes never plays.
    assert!(player.preview_note_at(0, 1, note_on(72, 0.8), 0));
    player.stop();
    assert_eq!(player.active_voices(), 0, "the panic left a lane voice");
    let ((on, mut off), peak) = block(&mut player, false, &mut pos);
    off.sort_unstable();
    assert_eq!((on, off), (vec![], vec![60, 67]), "the cleanup block");
    assert_eq!(peak, 0.0);
    assert_eq!(player.held_midi_notes(), 0);
    for _ in 0..8 {
        let ((on, off), peak) = block(&mut player, false, &mut pos);
        assert!(on.is_empty() && off.is_empty() && peak == 0.0);
    }
    assert_eq!(player.active_voices(), 0);
}

/// As in 1.x: a pitch link 60 -> 67 with a glide of 0.25 beats starts the target's
/// lane voice at the source pitch (-7 semitones) and settles on its own pitch.
#[test]
fn a_pitch_link_glides_the_target_voice_in_from_the_source_pitch() {
    let link = ConnectionDesc {
        from: 1,
        to: 2,
        legato: false,
        glide_beats: 0.25,
        ..ConnectionDesc::default()
    };
    let mut lane = sample_lane(
        constant_sample(96_000, 0.5),
        SamplerParams::default(),
        vec![note(1, 0.0, 1.0, 60), note(2, 1.0, 1.0, 67)],
    );
    lane.connections = vec![link];
    let semitones = |lane: &LaneDesc, frames: usize| {
        let (player, _) = render_single_lane(lane.clone(), frames);
        let v = player
            .voices()
            .find(|v| v.active && v.note_id == 2)
            .expect("the target note's voice");
        12.0 * (v.effective_ratio / v.base_ratio).log2()
    };
    // 120 BPM: the target starts at 24000 frames; the glide lasts 0.25 beats (6000 frames).
    let start = semitones(&lane, 24_001);
    assert!(
        (start + 7.0).abs() < 0.05,
        "starts at the source pitch: {start}"
    );
    let half = semitones(&lane, 24_000 + 3_000);
    assert!(half < -1.0 && half > -6.0, "on its way: {half}");
    let settled = semitones(&lane, 24_000 + 12_000);
    assert!(settled.abs() < 1e-4, "settled: {settled}");

    // At half the amount it starts half as far away.
    lane.connections[0].amount = 0.5;
    let start = semitones(&lane, 24_001);
    assert!((start + 3.5).abs() < 0.05, "{start}");
    // A legato link keeps the voice through its glide window instead (d17): no glide-in.
    lane.connections[0] = legato(1, 2);
    let set = build(vec![pattern(16, vec![lane])]);
    assert!(first_lane(&set).note(2).unwrap().glide_in.is_none());
}

// ---------------------------------------------------------------------------------------------
// 1.x sampler gates, clip ownership and member channels
// ---------------------------------------------------------------------------------------------

/// The 1.x callback sizes of the gate fixture (`5, 13, 7, 31, 17`).
const GATE_BLOCKS: [usize; 5] = [5, 13, 7, 31, 17];

/// Renders `frames` frames of pattern 0 from 0 in `blocks` and returns the player.
fn player_after(set: &PatternSetSnapshot, frames: usize, blocks: &[usize]) -> PatternPlayer {
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    render_with(
        &mut player,
        set,
        Run::Pattern(0, None),
        &constant_tempo(120.0),
        0,
        frames,
        blocks,
        true,
        &mut cap,
    );
    player
}

/// 1.x: a sampler note with a 37-frame onset delay and a 7-frame
/// gate, both inside one callback, releases on frame 44 exactly (not at a callback start),
/// for the ragged 1.x callbacks and for one callback.
#[test]
fn a_short_gate_after_a_delayed_onset_releases_on_its_own_frame() {
    let (onset, gate) = (37usize, 7usize);
    let set = build(vec![pattern(
        16,
        vec![sample_lane(
            constant_sample(4_000, 0.5),
            SamplerParams::default(),
            vec![note(1, onset as f64 / 24_000.0, gate as f64 / 24_000.0, 60)],
        )],
    )]);
    for blocks in [&GATE_BLOCKS[..], &[512]] {
        for frames in onset - 2..=onset + gate + 3 {
            let player = player_after(&set, frames, blocks);
            let voices: Vec<&Voice> = player.voices().collect();
            if frames <= onset {
                assert!(
                    voices.is_empty(),
                    "{blocks:?}: started before frame {onset}"
                );
                continue;
            }
            assert_eq!(voices.len(), 1, "{blocks:?} after {frames} frames");
            // Frames 0..frames rendered: the gate closes on frame onset + gate.
            assert_eq!(
                voices[0].releasing,
                frames > onset + gate,
                "{blocks:?}: releasing after {frames} frames"
            );
            // Without an envelope the release starts on the gate frame at
            // full gain, its counter 0 on that frame (counted once at the frame's end).
            if frames == onset + gate + 1 {
                assert!(
                    (voices[0].release_start - 1.0).abs() < 1e-9,
                    "{blocks:?}: release from {}",
                    voices[0].release_start
                );
                assert_eq!(voices[0].release_counter, 1, "{blocks:?}");
            }
        }
    }
}

/// 1.x: with the envelope on (1 ms attack = 48 frames) a gate
/// 11 frames after the onset starts the release from the envelope gain of that frame (11/48)
/// with its release counter at 0 on that frame.
#[test]
fn the_release_starts_from_the_envelope_gain_on_the_gate_frame() {
    let (onset, gate) = (37usize, 11usize);
    let params = SamplerParams {
        envelope_enabled: true,
        env_delay: 0.0,
        env_attack: 0.001,
        env_sustain: 0.5,
        env_release: 0.1,
        ..SamplerParams::default()
    };
    let set = build(vec![pattern(
        16,
        vec![sample_lane(
            constant_sample(4_000, 0.5),
            params,
            vec![note(1, onset as f64 / 24_000.0, gate as f64 / 24_000.0, 60)],
        )],
    )]);
    for blocks in [&GATE_BLOCKS[..], &[512]] {
        let player = player_after(&set, onset + gate, blocks);
        let v: Vec<&Voice> = player.voices().collect();
        assert_eq!(v.len(), 1);
        assert!(
            !v[0].releasing,
            "{blocks:?}: released before the gate frame"
        );
        assert_eq!(v[0].age, gate as i64);

        let player = player_after(&set, onset + gate + 1, blocks);
        let v: Vec<&Voice> = player.voices().collect();
        assert_eq!(v.len(), 1);
        assert!(v[0].releasing, "{blocks:?}: no release on the gate frame");
        assert!(
            (v[0].release_start - 11.0 / 48.0).abs() < 1e-6,
            "{blocks:?}: release from {} instead of 11/48",
            v[0].release_start
        );
        // Counted once, at the end of the gate frame: it was 0 on that frame.
        assert_eq!(v[0].release_counter, 1, "{blocks:?}");
    }
}

/// 1.x: a note whose gate is 0 when it starts releases on the very
/// first frame it renders.
#[test]
fn a_zero_gate_releases_on_the_first_rendered_frame() {
    let set = build(vec![pattern(
        16,
        vec![sample_lane(
            constant_sample(4_000, 0.5),
            SamplerParams::default(),
            vec![],
        )],
    )]);
    let lane = first_lane(&set);
    let k = RateConsts::new(SR);
    let tempo = constant_tempo(120.0);
    let (fade_in, fade_out) = LaneCtx::fades(lane, &k);
    let ctx = LaneCtx {
        consts: &k,
        tempo: &tempo,
        lane,
        fade_in,
        fade_out,
        clocks: &[],
        time0: 0,
        frame_offset: 0,
    };
    for (release_in, first_released) in [(0i64, 0usize), (1, 1), (5, 5)] {
        let mut bank = Bank::default();
        let mut stats = PlayerStats::default();
        bank.trigger(
            lane,
            &k,
            &NoteStart {
                owner: 1,
                note_id: 1,
                repeat: 0,
                midi: 60,
                velocity: 100.0,
                pan: 0.0,
                elapsed: 0,
                release_in,
                clip_end_in: -1,
                vibrato: None,
                note_seconds: 0.1,
                seconds_per_beat: 0.5,
                has_curve: false,
                gain: 1.0,
                beat: 0.0,
                length: 0.2,
                start_delay: 0,
            },
            &mut stats,
        );
        let (mut left, mut right) = (vec![0.0f32; 16], vec![0.0f32; 16]);
        for frame in 0..8 {
            bank.render(&ctx, frame..frame + 1, &mut left, &mut right, &mut stats);
            let v = bank.voices.iter().find(|v| v.active).unwrap();
            assert_eq!(
                v.releasing,
                frame >= first_released,
                "gate {release_in}: frame {frame}"
            );
        }
    }
}

/// 1.x: a rolled note (one note id, four repeats of 0.01 beat =
/// 240 frames from frame 12 000, each gate ending on the frame the next repeat starts) releases
/// each repeat on its own frame only. On a sampler lane the gate of repeat k never closes
/// repeat k + 1 (ragged, whole and single-frame callbacks); on a plug-in lane the note-off of
/// repeat k comes before the note-on of repeat k + 1 on their shared frame.
#[test]
fn each_repeat_of_a_rolled_note_releases_only_itself_on_its_own_frame() {
    let rolled = NoteDesc {
        repeat: 4,
        ..note(1, 0.5, 0.031_25, 60)
    };
    let set = build(vec![pattern(
        16,
        vec![sample_lane(
            constant_sample(8_000, 0.5),
            SamplerParams::default(),
            vec![rolled.clone()],
        )],
    )]);
    let repeats: Vec<(u32, u8)> = first_lane(&set)
        .events()
        .iter()
        .map(|e| (e.note_id, e.repeat))
        .collect();
    assert_eq!(repeats, [(1, 0), (1, 1), (1, 2), (1, 3)]);
    let gate = 240usize;
    let onset = |k: usize| 12_000 + gate * k;
    let mut checked: Vec<usize> = (0..4)
        .flat_map(|k| [onset(k), onset(k) + 1, onset(k) + gate, onset(k) + gate + 1])
        .collect();
    checked.sort_unstable();
    checked.dedup();
    for blocks in [&GATE_BLOCKS[..], &[512], &[1]] {
        for &frames in &checked {
            let player = player_after(&set, frames, blocks);
            let mut seen: Vec<(u8, bool)> = player
                .voices()
                .map(|v| {
                    assert_eq!(v.note_id, 1);
                    (v.repeat, v.releasing)
                })
                .collect();
            seen.sort_unstable();
            // Frames 0..frames rendered: repeat k sounds from its onset frame and its gate closes
            // on frame onset + gate.
            let expected: Vec<(u8, bool)> = (0..4)
                .filter(|&k| frames > onset(k))
                .map(|k| (k as u8, frames > onset(k) + gate))
                .collect();
            assert_eq!(seen, expected, "{blocks:?} after {frames} frames");
        }
    }

    let set = build(vec![pattern(16, vec![plugin_lane(3, vec![rolled])])]);
    for blocks in [&GATE_BLOCKS[..], &[512]] {
        let cap = render(
            &set,
            Run::Pattern(0, None),
            &constant_tempo(120.0),
            0,
            13_500,
            blocks,
            512,
        );
        let ons: Vec<(u32, u8)> = (0..4).map(|k| (onset(k) as u32, 60)).collect();
        let offs: Vec<(u32, u8)> = (0..4).map(|k| ((onset(k) + gate) as u32, 60)).collect();
        assert_eq!(cap.notes_on(), ons, "{blocks:?}");
        assert_eq!(cap.notes_off(), offs, "{blocks:?}");
        for k in 1..4 {
            let at = |on: bool| {
                cap.midi
                    .iter()
                    .position(|e| {
                        e.frame == onset(k) as u32
                            && matches!(
                                (on, e.body),
                                (true, EventBody::NoteOn { .. })
                                    | (false, EventBody::NoteOff { .. })
                            )
                    })
                    .unwrap()
            };
            assert!(
                at(false) < at(true),
                "{blocks:?}: repeat {k} starts before repeat {} ends",
                k - 1
            );
        }
    }
}

/// 1.x: on one sampler lane the gate of note 1 (key 60) closes only
/// note 1's voice: note 2 on the same key (another note id) and a held editor preview of that
/// key keep sounding; note 2's own end then leaves the preview held.
#[test]
fn a_lane_note_off_releases_neither_another_note_of_its_pitch_nor_a_held_preview() {
    let set = build(vec![pattern(
        16,
        vec![sample_lane(
            constant_sample(96_000, 0.5),
            SamplerParams::default(),
            vec![note(1, 0.0, 0.25, 60), note(2, 0.125, 1.0, 60)],
        )],
    )]);
    // (note id, releasing) of every voice, the preview as `u32::MAX`, after `frames` frames.
    let after = |frames: usize, blocks: &[usize]| {
        let mut player = PatternPlayer::new(SR, 512);
        assert!(player.preview_note_at(0, 0, note_on(60, 0.8), 0));
        let mut cap = Capture::default();
        render_with(
            &mut player,
            &set,
            Run::Pattern(0, None),
            &constant_tempo(120.0),
            0,
            frames,
            blocks,
            true,
            &mut cap,
        );
        let mut voices: Vec<(u32, bool)> = player
            .voices()
            .map(|v| {
                assert_eq!(v.note_midi, 60);
                let id = if v.owner == Some(PREVIEW_OWNER) {
                    u32::MAX
                } else {
                    v.note_id
                };
                (id, v.releasing)
            })
            .collect();
        voices.sort_unstable();
        voices
    };
    // Note 1 ends on frame 6 000, note 2 starts on 3 000 and ends on 27 000.
    for blocks in [&GATE_BLOCKS[..], &[512]] {
        assert_eq!(
            after(6_000, blocks),
            [(1, false), (2, false), (u32::MAX, false)],
            "{blocks:?}"
        );
        assert_eq!(
            after(6_001, blocks),
            [(1, true), (2, false), (u32::MAX, false)],
            "{blocks:?}: note 1's gate closed another voice of its key"
        );
        assert_eq!(
            after(27_001, blocks),
            [(1, true), (2, true), (u32::MAX, false)],
            "{blocks:?}: note 2's gate closed the preview"
        );
    }
}

/// 1.x: two song clips of one pattern hold the same note id. A
/// legato into note 2 of clip A, which has no voice of note 1, starts its own voice instead of
/// taking clip B's; clip B's own legato then keeps its voice.
#[test]
fn a_legato_never_takes_over_the_voice_of_another_clip() {
    let mut lane = sample_lane(
        constant_sample(100_000, 0.5),
        SamplerParams::default(),
        vec![note(1, 0.0, 0.5, 60), note(2, 0.5, 0.5, 67)],
    );
    lane.connections = vec![legato(1, 2)];
    let set = build(vec![pattern(16, vec![lane])]);
    let tempo = constant_tempo(120.0);
    // Clip 2 plays notes 1 and 2 from 0; clip 1 starts at 6000 inside note 2 (offset 0.5).
    let clips = [clip(2, 0, 0.0, 4.0, 0.0), clip(1, 0, 0.25, 4.0, 0.5)];
    let mut player = PatternPlayer::new(SR, 512);
    let mut cap = Capture::default();
    let pos = render_with(
        &mut player,
        &set,
        Run::Song(&clips),
        &tempo,
        0,
        6_001,
        &[512],
        true,
        &mut cap,
    );
    let voice = |player: &PatternPlayer, owner: u64| -> (u32, i64) {
        let v: Vec<&Voice> = player.voices().filter(|v| v.owner == Some(owner)).collect();
        assert_eq!(v.len(), 1, "voices of clip {owner}");
        (v[0].note_id, v[0].age)
    };
    assert_eq!(player.active_voices(), 2);
    assert_eq!(voice(&player, 2), (1, 6_001), "clip B's voice was borrowed");
    assert_eq!(
        voice(&player, 1),
        (2, 1),
        "clip A did not start its own voice"
    );
    // Clip B's own legato at 12 000 keeps its voice (no restart).
    render_with(
        &mut player,
        &set,
        Run::Song(&clips),
        &tempo,
        pos,
        6_000,
        &[512],
        false,
        &mut cap,
    );
    assert_eq!(player.active_voices(), 2);
    assert_eq!(voice(&player, 2), (2, 12_001));
    assert_eq!(voice(&player, 1), (2, 6_001));
}

/// 1.x: two overlapping clips of one pattern on a sample
/// lane, plus a held preview. Cropping clip A's end to frame 18 000 releases only clip A's
/// voice, on that frame; removing clip B releases its voice (it rings out instead of being
/// cut), and the preview keeps sounding through both.
#[test]
fn cropping_or_removing_a_clip_releases_only_its_own_voices() {
    let params = SamplerParams {
        envelope_enabled: true,
        env_delay: 0.0,
        env_attack: 0.0,
        env_sustain: 1.0,
        env_release: 0.5,
        ..SamplerParams::default()
    };
    let set = build(vec![pattern(
        16,
        vec![sample_lane(
            constant_sample(300_000, 0.5),
            params,
            vec![note(1, 0.0, 4.0, 60)],
        )],
    )]);
    let tempo = constant_tempo(120.0);
    let full = [clip(1, 0, 0.0, 4.0, 0.0), clip(2, 0, 0.5, 4.0, 0.0)];
    let cropped = [clip(1, 0, 0.0, 0.75, 0.0), clip(2, 0, 0.5, 4.0, 0.0)];
    // Plays both clips to 13 000, presses a preview, crops clip A and renders `after` frames
    // in `blocks`. Returns the player at 13 000 + `after`.
    let run = |after: usize, blocks: &[usize]| {
        let mut player = PatternPlayer::new(SR, 512);
        let mut cap = Capture::default();
        let pos = render_with(
            &mut player,
            &set,
            Run::Song(&full),
            &tempo,
            0,
            13_000,
            &[512],
            true,
            &mut cap,
        );
        assert!(player.preview_note_at(0, 0, note_on(72, 0.8), 0));
        let pos = render_with(
            &mut player,
            &set,
            Run::Song(&cropped),
            &tempo,
            pos,
            after,
            blocks,
            false,
            &mut cap,
        );
        (player, pos)
    };
    // Voices told apart by age: clip A started at 0, clip B at 12 000, the preview at 13 000.
    let state = |player: &PatternPlayer, now: i64| {
        let find = |age: i64| {
            let v: Vec<&Voice> = player.voices().filter(|v| v.age == age).collect();
            assert_eq!(v.len(), 1, "voice of age {age}");
            v[0].releasing
        };
        (find(now), find(now - 12_000), find(now - 13_000))
    };
    for blocks in [&GATE_BLOCKS[..], &[4_999, 2], &[512]] {
        let (player, now) = run(5_000, blocks);
        assert_eq!(player.active_voices(), 3);
        assert_eq!(state(&player, now), (false, false, false), "{blocks:?}");
        let (player, now) = run(5_001, blocks);
        assert_eq!(
            player.active_voices(),
            3,
            "{blocks:?}: a cropped voice was cut"
        );
        assert_eq!(
            state(&player, now),
            (true, false, false),
            "{blocks:?}: the crop released the wrong voice or missed frame 18 000"
        );
    }

    // Clip B removed: its voice releases and rings out; the preview is untouched.
    let (mut player, pos) = run(6_000, &[512]);
    let mut cap = Capture::default();
    let now = render_with(
        &mut player,
        &set,
        Run::Song(&cropped[..1]),
        &tempo,
        pos,
        512,
        &[512],
        false,
        &mut cap,
    );
    let b: Vec<&Voice> = player.voices().filter(|v| v.age == now - 12_000).collect();
    assert_eq!(
        b.len(),
        1,
        "removing the clip cut its voice instead of releasing it"
    );
    assert!(b[0].releasing, "the removed clip's voice keeps sustaining");
    let preview: Vec<&Voice> = player
        .voices()
        .filter(|v| v.owner == Some(PREVIEW_OWNER))
        .collect();
    assert_eq!(preview.len(), 1);
    assert!(
        !preview[0].releasing,
        "the clip removal released the preview"
    );
}

/// 1.x ("revived through legato"): clip A's note 1 has a legato into
/// note 2 on frame 18 000, and clip A is cropped live to end on that very frame. The crop
/// releases note 1's voice on frame 18 000 and the legato does not bring it back: the voice
/// keeps note 1 and rings out, and clip A never sounds note 2, whatever the block split.
#[test]
fn a_legato_at_the_crop_frame_does_not_revive_the_cropped_voice() {
    let params = SamplerParams {
        envelope_enabled: true,
        env_delay: 0.0,
        env_attack: 0.0,
        env_sustain: 1.0,
        env_release: 0.5,
        ..SamplerParams::default()
    };
    let mut lane = sample_lane(
        constant_sample(300_000, 0.5),
        params,
        vec![note(1, 0.0, 0.75, 60), note(2, 0.75, 1.0, 67)],
    );
    lane.connections = vec![legato(1, 2)];
    let set = build(vec![pattern(16, vec![lane])]);
    let tempo = constant_tempo(120.0);
    let full = [clip(1, 0, 0.0, 4.0, 0.0)];
    let cropped = [clip(1, 0, 0.0, 0.75, 0.0)];
    for blocks in [&GATE_BLOCKS[..], &[4_999, 2], &[512]] {
        let mut player = PatternPlayer::new(SR, 512);
        let mut cap = Capture::default();
        let pos = render_with(
            &mut player,
            &set,
            Run::Song(&full),
            &tempo,
            0,
            13_000,
            &[512],
            true,
            &mut cap,
        );
        // The lane's only voices: a released voice is detached from its clip (owner None), so
        // all voices are listed, not only clip 1's.
        let clip_a = |player: &PatternPlayer| -> Vec<(u32, bool)> {
            player.voices().map(|v| (v.note_id, v.releasing)).collect()
        };
        let pos = render_with(
            &mut player,
            &set,
            Run::Song(&cropped),
            &tempo,
            pos,
            5_000,
            blocks,
            false,
            &mut cap,
        );
        assert_eq!(clip_a(&player), [(1, false)], "{blocks:?}: before the crop");
        let pos = render_with(
            &mut player,
            &set,
            Run::Song(&cropped),
            &tempo,
            pos,
            1,
            blocks,
            false,
            &mut cap,
        );
        assert_eq!(
            clip_a(&player),
            [(1, true)],
            "{blocks:?}: the crop frame did not release note 1, or the legato took it"
        );
        // Ringing out over the next 0.2 s: still note 1, still releasing, no note 2.
        render_with(
            &mut player,
            &set,
            Run::Song(&cropped),
            &tempo,
            pos,
            9_600,
            blocks,
            false,
            &mut cap,
        );
        let voices = clip_a(&player);
        assert!(
            voices.iter().all(|&(id, releasing)| id == 1 && releasing),
            "{blocks:?}: the legato revived the cropped voice: {voices:?}"
        );
    }
}

/// 1.x: expression points entered out of order ([(1, +1),
/// (0, -1)]) are sorted when the pattern is built, so the curve is -0.5 at a quarter; the
/// editor's points stay as they were.
#[test]
fn unsorted_expression_points_give_the_sorted_curve() {
    let mut curved = note(1, 0.0, 1.0, 60);
    curved.expression = ExpressionDesc {
        mode: ExprMode::ManualPoints,
        target: ExprTarget::Pitch,
        points: vec![
            ExprPoint {
                time: 1.0,
                value: 1.0,
                ..ExprPoint::default()
            },
            ExprPoint {
                time: 0.0,
                value: -1.0,
                shape: ExprShape::Straight,
                ..ExprPoint::default()
            },
        ],
        ..ExpressionDesc::default()
    };
    let desc = pattern(16, vec![plugin_lane(5, vec![curved])]);
    let set = build(vec![desc.clone()]);
    let curve = first_lane(&set).note(1).unwrap().curve.as_ref().unwrap();
    assert!(
        (curve.value_at(0.25) + 0.5).abs() < 1e-6,
        "{}",
        curve.value_at(0.25)
    );
    assert_eq!(desc.lanes[0].notes[0].expression.points[0].time, 1.0);
}

/// A plug-in lane on plug-in 5 with one pressure-curve note (member channel 2 in its pattern).
fn expressive_pattern(key: i32, length: f64) -> PatternDesc {
    let mut curved = note(1, 0.0, length, key);
    curved.expression = ExpressionDesc {
        mode: ExprMode::ManualPoints,
        target: ExprTarget::Pressure,
        points: vec![
            ExprPoint {
                time: 0.0,
                value: -1.0,
                ..ExprPoint::default()
            },
            ExprPoint {
                time: 1.0,
                value: 1.0,
                ..ExprPoint::default()
            },
        ],
        ..ExpressionDesc::default()
    };
    pattern(16, vec![plugin_lane(5, vec![curved])])
}

/// `(frame, channel, key)` of the note-ons.
fn ons_with_channel(cap: &Capture) -> Vec<(u32, u8, u8)> {
    cap.midi
        .iter()
        .filter_map(|e| match e.body {
            EventBody::NoteOn { channel, key, .. } => Some((e.frame, channel, key)),
            _ => None,
        })
        .collect()
}

/// 1.x: two patterns (two song clips) play expressive
/// notes on one plug-in at once. Each pattern gives its note member channel 2, but they get
/// different channels on the plug-in, whether they start together or one later; the later
/// one never takes the channel the first holds, and the channels do not depend on how the
/// timeline is cut into callbacks.
#[test]
fn two_patterns_on_one_plug_in_get_different_member_channels() {
    let set = build(vec![
        expressive_pattern(60, 2.0),
        expressive_pattern(64, 2.0),
    ]);
    for pattern_index in 0..2 {
        let lane = &set.pattern(pattern_index).unwrap().lanes()[0];
        assert_eq!(lane.note(1).unwrap().mpe_channel, 2);
    }
    let tempo = constant_tempo(120.0);
    for (later, expected) in [
        (0.0, vec![(0u32, 1u8, 60u8), (0, 2, 64)]),
        (0.5, vec![(0, 1, 60), (12_000, 2, 64)]),
    ] {
        let clips = [clip(1, 0, 0.0, 4.0, 0.0), clip(2, 1, later, 4.0, 0.0)];
        let reference = render(&set, Run::Song(&clips), &tempo, 0, 72_000, &[512], 512);
        let mut ons = ons_with_channel(&reference);
        ons.sort_unstable();
        assert_eq!(ons, expected, "start {later}");
        // Each note keeps its channel to its note-off.
        let mut offs: Vec<(u8, u8)> = reference
            .midi
            .iter()
            .filter_map(|e| match e.body {
                EventBody::NoteOff { channel, key, .. } => Some((channel, key)),
                _ => None,
            })
            .collect();
        offs.sort_unstable();
        assert_eq!(offs, vec![(1, 60), (2, 64)], "start {later}");
        for blocks in [&GATE_BLOCKS[..], &[1_000, 1], &[64]] {
            let got = render(&set, Run::Song(&clips), &tempo, 0, 72_000, blocks, 512);
            assert_eq!(
                ons_with_channel(&got),
                ons_with_channel(&reference),
                "start {later}, {blocks:?}"
            );
            assert_eq!(got.midi, reference.midi, "start {later}, {blocks:?}");
        }
    }
}

/// 1.x: a copied pattern holds the same note id with the same
/// pressure curve. Played together on one plug-in, each copy gets its own member channel and
/// each channel gets the whole pressure curve: the copy's values are not dropped as
/// duplicates of the original's, and the two channels carry the same sequence.
#[test]
fn a_copied_pattern_sends_its_whole_pressure_curve_on_its_own_channel() {
    let set = build(vec![
        expressive_pattern(60, 2.0),
        expressive_pattern(60, 2.0),
    ]);
    let tempo = constant_tempo(120.0);
    let clips = [clip(1, 0, 0.0, 4.0, 0.0), clip(2, 1, 0.0, 4.0, 0.0)];
    for blocks in [&[512][..], &GATE_BLOCKS[..], &[64]] {
        let cap = render(&set, Run::Song(&clips), &tempo, 0, 72_000, blocks, 512);
        let pressure = |channel: u8| -> Vec<(u32, u32)> {
            cap.midi
                .iter()
                .filter_map(|e| match e.body {
                    EventBody::ChannelPressure { channel: c, value } if c == channel => {
                        Some((e.frame, value))
                    }
                    _ => None,
                })
                .collect()
        };
        let mut ons = ons_with_channel(&cap);
        ons.sort_unstable();
        assert_eq!(ons, [(0, 1, 60), (0, 2, 60)], "{blocks:?}");
        let (first, copy) = (pressure(1), pressure(2));
        assert!(
            first.len() > 8,
            "{blocks:?}: too few pressure values: {first:?}"
        );
        assert_eq!(
            copy, first,
            "{blocks:?}: the copy's pressure curve was cut short"
        );
        // The curve really rises up to the note-off, where pressure is reset to 0.
        let (rise, reset) = first.split_at(first.len() - 1);
        assert_eq!(
            reset[0].1, 0,
            "{blocks:?}: no pressure reset at the note-off"
        );
        assert!(rise.windows(2).all(|w| w[1].1 >= w[0].1), "{blocks:?}");
        assert!(rise.last().unwrap().1 > rise[0].1, "{blocks:?}");
    }
}

/// 1.x: a square pitch LFO (2 Hz, full amount) on a
/// lane sample plays an octave up in its first half cycle and an octave down in the second (a
/// 1 kHz sine reads 2000 Hz near frame 5000 and 500 Hz near frame 15000), and at the edge the
/// sample cursor goes on: a rising ramp keeps rising instead of jumping back.
#[test]
fn a_sample_pitch_lfo_moves_the_rendered_pitch_both_ways_without_jumping_back() {
    let params = SamplerParams {
        lfo_enabled: true,
        lfo_shape: LfoShape::Square,
        lfo_target: LfoTarget::Pitch,
        lfo_amount: 1.0,
        lfo_speed: 2.0,
        lfo_delay: 0.0,
        lfo_attack: 0.0,
        ..SamplerParams::default()
    };
    let sine: Vec<f32> = (0..96_000)
        .map(|i| (0.15 * (f64::from(i) * 1000.0 * std::f64::consts::TAU / 48_000.0).sin()) as f32)
        .collect();
    let (_, cap) = render_single_lane(
        sample_lane(mono_sample(sine, SR), params, vec![note(1, 0.0, 2.0, 60)]),
        24_000,
    );
    let frequency = |first: usize| {
        let crossings = (first + 1..first + 4000)
            .filter(|&i| cap.left[i - 1] <= 0.0 && cap.left[i] > 0.0)
            .count();
        crossings as f64 * 48_000.0 / 3999.0
    };
    let (up, down) = (frequency(5000), frequency(15_000));
    assert!((up - 2000.0).abs() < 25.0, "{up}");
    assert!((down - 500.0).abs() < 25.0, "{down}");

    let ramp: Vec<f32> = (0..96_000)
        .map(|i| 0.05 + 0.1 * i as f32 / 96_000.0)
        .collect();
    let (_, cap) = render_single_lane(
        sample_lane(mono_sample(ramp, SR), params, vec![note(1, 0.0, 2.0, 60)]),
        24_000,
    );
    let (edge, next) = (cap.left[12_000], cap.left[12_001]);
    assert!(edge > 0.001, "{edge}");
    assert!(next >= edge * 0.999, "{edge} then {next}");
}

/// 1.x: with the envelope on (no delay, attack, hold
/// or decay, sustain 1, release 0.4 s) a sample note holds its level up to its note-off at
/// 2 beats, then falls along the release (between 0.4 and 0.55 of the early level 9600
/// samples in) and is silent after it.
#[test]
fn a_sample_note_sustains_to_its_note_off_then_plays_the_release() {
    let params = SamplerParams {
        envelope_enabled: true,
        env_delay: 0.0,
        env_attack: 0.0,
        env_hold: 0.0,
        env_decay: 0.0,
        env_sustain: 1.0,
        env_release: 0.4,
        ..SamplerParams::default()
    };
    let (_, cap) = render_single_lane(
        sample_lane(
            constant_sample(96_000, 0.2),
            params,
            vec![note(1, 0.0, 2.0, 60)],
        ),
        72_000,
    );
    #[allow(clippy::cast_precision_loss, reason = "short windows")]
    let rms = |first: usize, n: usize| {
        let window = &cap.left[first..first + n];
        (window.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / n as f64).sqrt()
    };
    let (early, held, released) = (rms(6000, 2000), rms(40_800, 1000), rms(57_600, 1000));
    assert!(early > 0.001, "{early}");
    assert!(held > early * 0.98, "{held} against {early}");
    assert!(
        released < early * 0.55 && released > early * 0.4,
        "{released} against {early}"
    );
    assert!(rms(68_000, 1000) < 1.0e-6);
}

/// For plug-in lanes: after a note with a pitch-only curve, a plain note finds
/// every channel of the plug-in centred. The curved note bends its member channel, and its
/// note-off sets that wheel back to the centre before the next note-on, also when a second
/// curved note reuses the channel.
#[test]
fn a_pitch_only_curve_leaves_no_bend_for_the_next_plain_note() {
    let curved = |id: u32, beat: f64, key: i32| {
        let mut n = note(id, beat, 0.5, key);
        n.expression = ExpressionDesc {
            mode: ExprMode::ManualPoints,
            target: ExprTarget::Pitch,
            points: vec![
                ExprPoint {
                    time: 0.0,
                    value: 0.0,
                    ..ExprPoint::default()
                },
                ExprPoint {
                    time: 1.0,
                    value: 1.0,
                    ..ExprPoint::default()
                },
            ],
            ..ExpressionDesc::default()
        };
        n
    };
    let set = build(vec![pattern(
        16,
        vec![plugin_lane(
            5,
            vec![
                curved(1, 0.0, 60),
                note(2, 1.0, 0.5, 64),
                curved(3, 2.0, 62),
                note(4, 3.0, 0.5, 65),
            ],
        )],
    )]);
    let centre = up14(8192);
    let tempo = constant_tempo(120.0);
    for blocks in [&[512usize][..], &[64, 100, 7]] {
        let cap = render(&set, Run::Pattern(0, None), &tempo, 0, 96_000, blocks, 512);
        let wheels = bends(&cap);
        // The curve did bend: up to about +4 semitones on its member channel.
        assert!(
            wheels
                .iter()
                .any(|&(_, ch, v)| ch == 1 && v > up14(8192 + 600)),
            "{blocks:?}: {wheels:?}"
        );
        let mut plain = 0;
        for (index, event) in cap.midi.iter().enumerate() {
            let EventBody::NoteOn { key, .. } = event.body else {
                continue;
            };
            if key != 64 && key != 65 {
                continue;
            }
            plain += 1;
            // The last wheel each channel got before this note-on is the centre.
            let mut last = [centre; 16];
            for e in &cap.midi[..index] {
                if let EventBody::PitchBend { channel, value } = e.body {
                    last[usize::from(channel.min(15))] = value;
                }
            }
            assert!(
                last.iter().all(|&v| v == centre),
                "{blocks:?}: key {key} at {} finds {last:?}",
                event.frame
            );
        }
        assert_eq!(plain, 2, "{blocks:?}");
        assert_eq!(cap.stats.midi_dropped, 0);
    }
}

/// As in 1.x: a sample note held from beat 0 to 8 is heard at once
/// when the song starts at beat 1.5, inside the note; the chased voice reads on from where
/// the note would be after 1.5 beats.
#[test]
fn a_held_sample_note_sounds_when_the_song_starts_inside_it() {
    let tone: Vec<f32> = (0..96_000u32)
        .map(|i| 0.5 * (f64::from(i) * 0.0577).sin() as f32)
        .collect();
    let set = build(vec![pattern(
        32,
        vec![sample_lane(
            mono_sample(tone, SR),
            SamplerParams::default(),
            vec![note(1, 0.0, 8.0, 60)],
        )],
    )]);
    let clips = [clip(1, 0, 0.0, 8.0, 0.0)];
    let tempo = constant_tempo(120.0);
    for blocks in [&[512usize][..], &[64, 100, 7]] {
        let mut player = PatternPlayer::new(SR, 512);
        let mut cap = Capture::default();
        // Beat 1.5 at 120 bpm is 0.75 s.
        render_with(
            &mut player,
            &set,
            Run::Song(&clips),
            &tempo,
            36_000,
            2_400,
            blocks,
            true,
            &mut cap,
        );
        let energy: f32 = cap.left.iter().map(|x| x * x).sum();
        assert!(energy > 0.0, "{blocks:?}: silent after the start");
        let v: Vec<&Voice> = player.voices().collect();
        assert_eq!(v.len(), 1, "{blocks:?}");
        assert!(
            (v[0].pos - 38_400.0).abs() < 1e-6,
            "{blocks:?}: {}",
            v[0].pos
        );
    }
}
