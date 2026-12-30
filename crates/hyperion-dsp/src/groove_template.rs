//! Groove templates for the Groove Library (Tools > Groove Library): micro-timing, accent and swing
//! per instrument (kick, snare, hat, other) and per 16th of the bar. Built from hits measured in
//! audio (three band onset detectors) or MIDI (General MIDI drum notes pick the lane), or made as
//! classic swing; applied to MIDI notes. Plain data and DSP: no UI, no audio thread.

#![allow(
    clippy::cast_possible_truncation,
    reason = "frame indices, grid slots and f32 levels of bounded DSP maths"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Instrument lanes of a groove.
pub const KICK: usize = 0;
/// Snare, clap and rim.
pub const SNARE: usize = 1;
/// Hats, rides, shakers and cymbals.
pub const HAT: usize = 2;
/// Everything else (melodic notes too).
pub const OTHER: usize = 3;
/// Number of lanes.
pub const LANES: usize = 4;

/// Hits within this many beats of a 16th count for it (1/8 beat).
const NEAR_GRID: f64 = 0.125;

/// The display name of a lane.
pub fn lane_name(lane: usize) -> &'static str {
    ["Kick", "Snare", "Hat", "Other"][lane.min(LANES - 1)]
}

/// The lane of a General MIDI drum note; melodic notes are [`OTHER`].
pub fn lane_for_gm_note(note: u8) -> usize {
    match note {
        35 | 36 => KICK,
        37..=40 => SNARE,
        42 | 44 | 46 | 49 | 51 | 54 | 70 | 82 => HAT,
        _ => OTHER,
    }
}

/// The lane of a pattern lane or sound name ("Kick", "Snare", "Hi-Hat", "808" ...).
pub fn lane_for_name(name: &str) -> usize {
    let name = name.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| name.contains(w));
    if has(&["kick", "bd", "808", "bass drum"]) {
        KICK
    } else if has(&["snare", "clap", "sd", "rim"]) {
        SNARE
    } else if has(&["hat", "hh", "ride", "shaker", "cymbal", "tamb"]) {
        HAT
    } else {
        OTHER
    }
}

/// One 16th of a lane.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Step {
    /// Where hits on this 16th land, in beats from the grid.
    pub offset_beats: f64,
    /// 0..1, relative to the lane's loudest hit.
    pub velocity: f32,
    /// Hits measured here (0: inherited or unplayed).
    pub evidence: u32,
}

/// A groove template.
#[derive(Debug, Clone, PartialEq)]
pub struct Groove {
    /// Display name (factory names are also their keys).
    pub name: String,
    /// "factory", "audio", "midi", "pattern" or "user".
    pub source: String,
    /// The tempo it was measured at (for ms readouts); 0 when unknown.
    pub tempo_bpm: f64,
    /// Steps per lane: one bar of 16ths (32 = two bars).
    pub steps: usize,
    /// Per instrument lane.
    pub lanes: [Vec<Step>; LANES],
    /// Every instrument together.
    pub all: Vec<Step>,
    /// Swing of the off 16ths per lane (50 straight, 66.7 triplet feel).
    pub swing16: [f32; LANES],
    /// Swing of the off 8ths per lane.
    pub swing8: [f32; LANES],
    /// Swing of the off 16ths of the "all" lane.
    pub swing16_all: f32,
    /// Swing of the off 8ths of the "all" lane.
    pub swing8_all: f32,
}

impl Default for Groove {
    fn default() -> Self {
        Self::with_steps(16)
    }
}

impl Groove {
    /// An empty, straight groove of `steps` 16ths (4..=64).
    pub fn with_steps(steps: usize) -> Self {
        let steps = steps.clamp(4, 64);
        Self {
            name: String::new(),
            source: String::new(),
            tempo_bpm: 0.0,
            steps,
            lanes: std::array::from_fn(|_| vec![Step::default(); steps]),
            all: vec![Step::default(); steps],
            swing16: [50.0; LANES],
            swing8: [50.0; LANES],
            swing16_all: 50.0,
            swing8_all: 50.0,
        }
    }

    /// Hits measured across the bar.
    pub fn total_evidence(&self) -> u32 {
        self.all.iter().map(|s| s.evidence).sum()
    }

    /// The step a lane plays at `slot`: its own when measured, else the "all" lane's. A straight
    /// step without a velocity when the groove has none there.
    pub fn step_for(&self, lane: usize, slot: i64) -> &Step {
        const STRAIGHT: Step = Step {
            offset_beats: 0.0,
            velocity: 0.0,
            evidence: 0,
        };
        self.step_at(Some(lane), slot).unwrap_or(&STRAIGHT)
    }

    /// The step at `slot` of `lane` when measured there, else (and for no lane) of "all". `None`
    /// when the groove has no such step: `steps`, `lanes` and `all` are public and need not agree.
    fn step_at(&self, lane: Option<usize>, slot: i64) -> Option<&Step> {
        let steps = i64::try_from(self.steps).ok().filter(|n| *n > 0)?;
        let index = slot.rem_euclid(steps) as usize;
        lane.and_then(|lane| self.lanes.get(lane)?.get(index))
            .filter(|step| step.evidence > 0)
            .or_else(|| self.all.get(index))
    }

    /// Whether `lane` has measured steps of its own.
    pub fn lane_is_own(&self, lane: usize) -> bool {
        self.lanes
            .get(lane)
            .is_some_and(|steps| steps.iter().any(|s| s.evidence > 0))
    }
}

/// A measured hit: beats on the grid (beat 0 = a downbeat), velocity 0..1 and its lane.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hit {
    /// Beat position.
    pub beat: f64,
    /// 0..1.
    pub velocity: f32,
    /// Lane index.
    pub lane: usize,
}

/// The 16th grid point nearest `beat` and the slot it falls in, or `None` when `beat` is
/// more than 1/8 beat away from it or there are no `steps`.
fn grid_slot(beat: f64, steps: usize) -> Option<(f64, usize)> {
    let steps = i64::try_from(steps).ok().filter(|n| *n > 0)?;
    let grid = (beat * 4.0).round() / 4.0;
    if (beat - grid).abs() > NEAR_GRID {
        return None;
    }
    let slot = ((grid * 4.0).round() as i64).rem_euclid(steps) as usize;
    Some((grid, slot))
}

/// The median (the mean of the two middle values for an even count).
fn median(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        0.5 * (values[mid - 1] + values[mid])
    }
}

/// Swing from measured offsets: the off 16th inside its 8th, the off 8th inside its beat.
fn swing_of(lane: &[Step]) -> (f32, f32) {
    let (mut on, mut on_w, mut off, mut off_w) = (0.0, 0.0, 0.0, 0.0);
    let (mut beat, mut beat_w, mut and, mut and_w) = (0.0, 0.0, 0.0, 0.0);
    for (i, step) in lane.iter().enumerate() {
        if step.evidence == 0 {
            continue;
        }
        let w = f64::from(step.evidence);
        let in_beat = i % 4;
        if in_beat % 2 == 0 {
            on += step.offset_beats * w;
            on_w += w;
        } else {
            off += step.offset_beats * w;
            off_w += w;
        }
        if in_beat == 0 {
            beat += step.offset_beats * w;
            beat_w += w;
        }
        if in_beat == 2 {
            and += step.offset_beats * w;
            and_w += w;
        }
    }
    let mean = |sum: f64, w: f64| if w > 0.0 { sum / w } else { 0.0 };
    let swing16 = if off_w > 0.0 {
        (100.0 * (0.25 + mean(off, off_w) - mean(on, on_w)) / 0.5).clamp(25.0, 80.0) as f32
    } else {
        50.0
    };
    let swing8 = if and_w > 0.0 {
        (100.0 * (0.5 + mean(and, and_w) - mean(beat, beat_w))).clamp(25.0, 80.0) as f32
    } else {
        50.0
    };
    (swing16, swing8)
}

/// Fills one lane from its measured offsets and summed velocities: median offset, mean
/// velocity normalised to the loudest step, unplayed steps copy the step half a bar away.
fn fill(out: &mut [Step], measured: &mut [Vec<f64>], velocity: &[f64]) {
    let mut loudest = 0.0f32;
    for (slot, step) in out.iter_mut().enumerate() {
        step.evidence = measured[slot].len() as u32;
        if step.evidence == 0 {
            continue;
        }
        step.offset_beats = median(&mut measured[slot]);
        step.velocity = (velocity[slot] / f64::from(step.evidence)) as f32;
        loudest = loudest.max(step.velocity);
    }
    if loudest > 0.0 {
        for step in out.iter_mut().filter(|s| s.evidence > 0) {
            step.velocity /= loudest;
        }
    }
    let half = out.len() / 2;
    for slot in 0..out.len() {
        if out[slot].evidence == 0 {
            let sibling = out[(slot + half) % out.len()];
            if sibling.evidence > 0 {
                out[slot].offset_beats = sibling.offset_beats;
                out[slot].velocity = sibling.velocity;
            }
        }
    }
}

/// A note or pattern hit to measure: beats (beat 0 = a downbeat), velocity 0..127, lane.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Event {
    /// Beat position.
    pub beat: f64,
    /// 0..127.
    pub velocity: f32,
    /// Lane index.
    pub lane: usize,
}

/// A one-bar groove from MIDI or pattern events at `tempo_bpm`.
pub fn from_events(events: &[Event], tempo_bpm: f64) -> Groove {
    let hits: Vec<Hit> = events
        .iter()
        .map(|e| Hit {
            beat: e.beat,
            velocity: (e.velocity / 127.0).clamp(0.0, 1.0),
            lane: e.lane,
        })
        .collect();
    build(&hits, 16, tempo_bpm)
}

/// A groove from hits. A hit counts for the nearest 16th within 1/8 beat; unplayed steps
/// inherit the same position half a bar away, then the "all" lane; unplayed off 16ths of the
/// "all" lane follow the measured swing.
pub fn build(hits: &[Hit], steps: usize, tempo_bpm: f64) -> Groove {
    let mut groove = Groove::with_steps(steps);
    groove.tempo_bpm = tempo_bpm;
    let n = groove.steps;
    let mut offsets: [Vec<Vec<f64>>; LANES] = std::array::from_fn(|_| vec![Vec::new(); n]);
    let mut velocity: [Vec<f64>; LANES] = std::array::from_fn(|_| vec![0.0; n]);
    let mut all_offsets = vec![Vec::new(); n];
    let mut all_velocity = vec![0.0; n];
    for hit in hits.iter().filter(|h| h.beat.is_finite()) {
        let Some((grid, slot)) = grid_slot(hit.beat, n) else {
            continue;
        };
        let offset = hit.beat - grid;
        let lane = hit.lane.min(LANES - 1);
        let v = f64::from(hit.velocity.clamp(0.0, 1.0));
        offsets[lane][slot].push(offset);
        velocity[lane][slot] += v;
        all_offsets[slot].push(offset);
        all_velocity[slot] += v;
    }
    for lane in 0..LANES {
        fill(&mut groove.lanes[lane], &mut offsets[lane], &velocity[lane]);
        (groove.swing16[lane], groove.swing8[lane]) = swing_of(&groove.lanes[lane]);
    }
    fill(&mut groove.all, &mut all_offsets, &all_velocity);
    (groove.swing16_all, groove.swing8_all) = swing_of(&groove.all);
    let swung = (f64::from(groove.swing16_all) - 50.0) / 100.0 * 0.5;
    for (slot, step) in groove.all.iter_mut().enumerate() {
        if step.evidence == 0 && step.offset_beats == 0.0 && slot % 2 == 1 {
            step.offset_beats = swung;
        }
    }
    groove
}

/// Classic swing as a template: an MPC-style percentage on the odd 16ths and the off 8ths.
pub fn swing(name: &str, swing16: f32, swing8: f32) -> Groove {
    let mut groove = Groove::with_steps(16);
    groove.name = name.to_owned();
    groove.source = "factory".to_owned();
    for (slot, step) in groove.all.iter_mut().enumerate() {
        let in_beat = slot % 4;
        let s16 = (f64::from(swing16) - 50.0) / 100.0;
        let s8 = (f64::from(swing8) - 50.0) / 100.0;
        let mut offset = 0.0;
        if in_beat % 2 == 1 {
            offset += s16 * 0.5;
        }
        if in_beat == 2 {
            offset += s8;
        }
        if in_beat == 3 {
            offset += s8 * 0.5;
        }
        step.offset_beats = offset;
        step.velocity = match in_beat {
            0 => 1.0,
            2 => 0.85,
            _ => 0.7,
        };
        step.evidence = 1;
    }
    groove.swing16_all = swing16;
    groove.swing8_all = swing8;
    groove
}

/// How a groove is applied.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ApplyOptions {
    /// 0..1 of the way toward the groove's timing.
    pub amount: f64,
    /// 0..1 of the way toward the groove's accents.
    pub velocity_amount: f64,
    /// Move notes.
    pub timing: bool,
    /// Scale velocities.
    pub velocity: bool,
    /// Lanes from each note; `false` uses the "all" lane.
    pub per_instrument: bool,
}

impl Default for ApplyOptions {
    fn default() -> Self {
        Self {
            amount: 1.0,
            velocity_amount: 1.0,
            timing: true,
            velocity: true,
            per_instrument: true,
        }
    }
}

/// Where a hit at `beat` goes and its velocity factor, or `None` when it is not near a 16th
/// or the groove has no step there (left alone).
pub fn target(
    groove: &Groove,
    beat: f64,
    lane: usize,
    options: &ApplyOptions,
) -> Option<(f64, f32)> {
    let (grid, slot) = grid_slot(beat, groove.steps)?;
    let step = groove.step_at(options.per_instrument.then_some(lane), slot as i64)?;
    let mut new_beat = beat;
    if options.timing {
        new_beat = beat + (grid + step.offset_beats - beat) * options.amount.clamp(0.0, 1.0);
    }
    let mut scale = 1.0f32;
    if options.velocity && step.velocity > 0.0 {
        let source = match groove.lanes.get(lane) {
            Some(steps) if options.per_instrument => steps,
            _ => &groove.all,
        };
        let played: Vec<f64> = source
            .iter()
            .filter(|s| s.velocity > 0.0)
            .map(|s| f64::from(s.velocity))
            .collect();
        let mean = if played.is_empty() {
            1.0
        } else {
            played.iter().sum::<f64>() / played.len() as f64
        };
        let ratio = if mean > 0.0 {
            f64::from(step.velocity) / mean
        } else {
            1.0
        };
        scale =
            (1.0 + (ratio.clamp(0.3, 1.6) - 1.0) * options.velocity_amount.clamp(0.0, 1.0)) as f32;
    }
    Some((new_beat, scale))
}

// ---- Audio analysis -----------------------------------------------------------------

/// Audio analysis settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioOptions {
    /// Tempo of the material.
    pub bpm: f64,
    /// Time of a downbeat (beat 0) in the audio, in seconds.
    pub grid_offset_seconds: f64,
    /// 0: strong hits only .. 1: quiet ghost notes too.
    pub sensitivity: f32,
}

impl Default for AudioOptions {
    fn default() -> Self {
        Self {
            bpm: 120.0,
            grid_offset_seconds: 0.0,
            sensitivity: 0.5,
        }
    }
}

/// Whether a cancel flag was raised.
fn cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Relaxed))
}

/// A two-pole RBJ filter (direct form I), run in place.
#[derive(Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

/// Biquad kinds.
#[derive(Clone, Copy)]
enum Kind {
    Low,
    High,
}

impl Biquad {
    fn new(kind: Kind, hz: f64, q: f64, rate: f64) -> Self {
        let w = std::f64::consts::TAU * hz.clamp(10.0, rate * 0.45) / rate;
        let (c, alpha) = (w.cos(), w.sin() / (2.0 * q));
        let (b0, b1, b2) = match kind {
            Kind::Low => ((1.0 - c) / 2.0, 1.0 - c, (1.0 - c) / 2.0),
            Kind::High => ((1.0 + c) / 2.0, -(1.0 + c), (1.0 + c) / 2.0),
        };
        let a0 = 1.0 + alpha;
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: -2.0 * c / a0,
            a2: (1.0 - alpha) / a0,
        }
    }

    fn run(&self, x: &mut [f32]) {
        let (mut x1, mut x2, mut y1, mut y2) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        for sample in x {
            let input = f64::from(*sample);
            let out = self.b0 * input + self.b1 * x1 + self.b2 * x2 - self.a1 * y1 - self.a2 * y2;
            (x2, x1, y2, y1) = (x1, input, y1, out);
            *sample = out as f32;
        }
    }

    /// Runs the filter twice (a steeper skirt).
    fn run_twice(&self, x: &mut [f32]) {
        self.run(x);
        self.run(x);
    }
}

/// Gain to dB with a -120 dB floor.
fn to_db(gain: f32) -> f32 {
    if gain > 1.0e-6 {
        20.0 * gain.log10()
    } else {
        -120.0
    }
}

/// Onsets of one band as (seconds, peak level): a 1 ms envelope with a fast-attack,
/// slow-release follower, a rise of 9 dB over 10 ms above an adaptive floor, 45 ms minimum
/// spacing (a clearly louder attack replaces the earlier one), and the time refined to where
/// the envelope crosses half of its rise.
fn band_onsets(
    band: &[f32],
    rate: f64,
    sensitivity: f32,
    cancel: Option<&Arc<AtomicBool>>,
) -> Vec<(f64, f32)> {
    let mut onsets: Vec<(f64, f32)> = Vec::new();
    let hop = ((rate * 0.001).round() as usize).max(8);
    let hops = band.len() / hop;
    if hops < 16 {
        return onsets;
    }
    let mut envelope: Vec<f32> = band
        .chunks_exact(hop)
        .map(|c| c.iter().fold(0.0f32, |m, s| m.max(s.abs())))
        .collect();
    let mut db = vec![-120.0f32; hops];
    let (mut follow, mut loudest) = (0.0f32, 0.0f32);
    for (h, value) in envelope.iter_mut().enumerate() {
        follow = if *value > follow {
            *value
        } else {
            follow * 0.985 + *value * 0.015
        };
        *value = follow;
        loudest = loudest.max(follow);
        db[h] = to_db(follow);
    }
    if loudest <= 1.0e-6 {
        return onsets;
    }
    let floor_db = to_db(loudest) - (14.0 + 20.0 * sensitivity.clamp(0.0, 1.0));
    const LOOK: usize = 10;
    const GAP: i64 = 45;
    let mut last_onset = -GAP;
    let mut h = LOOK;
    while h + 1 < hops {
        if h & 4095 == 0 && cancelled(cancel) {
            return Vec::new();
        }
        if db[h] - db[h - LOOK] < 9.0 || db[h] < floor_db {
            h += 1;
            continue;
        }
        let mut top = h;
        while top + 1 < hops && top < h + 30 && envelope[top + 1] >= envelope[top] {
            top += 1;
        }
        let base = envelope[h - LOOK];
        let half = base + 0.5 * (envelope[top] - base);
        let mut cross = top;
        while cross > h - LOOK && envelope[cross - 1] >= half {
            cross -= 1;
        }
        let mut seconds = (cross * hop) as f64 / rate;
        if cross > 0 {
            let to = band.len().min((cross + 1) * hop);
            if let Some(i) = ((cross - 1) * hop..to).find(|&i| band[i].abs() >= half) {
                seconds = i as f64 / rate;
            }
        }
        if (h as i64) - last_onset < GAP {
            match onsets.last() {
                Some(&(_, level)) if envelope[top] >= 2.0 * level => {
                    onsets.pop();
                }
                _ => {
                    h = top + 1;
                    continue;
                }
            }
        }
        onsets.push((seconds, envelope[top]));
        last_onset = top as i64;
        h = top + 1;
    }
    onsets
}

/// Moves each band onset to where the full-band signal starts rising (0.25 ms envelope) when
/// that rise is clear, else takes a nominal per-band latency off.
fn refine(list: &mut [(f64, f32)], mono: &[f32], rate: f64, nominal: f64, reach: f64) {
    let hop = ((rate * 0.00025).round() as i64).max(1);
    let len = mono.len() as i64;
    let envelope_at = |from: i64| {
        (from..from + hop)
            .filter(|&i| i >= 0 && i < len)
            .fold(0.0f32, |m, i| m.max(mono[i as usize].abs()))
    };
    for item in list.iter_mut() {
        let at = (item.0 * rate).round() as i64;
        let start = at - (reach * rate) as i64;
        let end = at + (0.004 * rate) as i64;
        let base = (start - (0.012 * rate) as i64..start)
            .step_by(hop as usize)
            .fold(0.0f32, |m, i| m.max(envelope_at(i)));
        let peak = (start..end)
            .step_by(hop as usize)
            .fold(0.0f32, |m, i| m.max(envelope_at(i)));
        let mut refined = item.0 - nominal;
        if peak >= base * 1.6 && peak > 1.0e-5 {
            let half = base + 0.5 * (peak - base);
            if let Some(i) = (start..end)
                .step_by(hop as usize)
                .find(|&i| envelope_at(i) >= half)
            {
                refined = i as f64 / rate;
            }
        }
        item.0 = refined.clamp(item.0 - reach, item.0 + 0.002);
    }
}

/// Drum hits of a mono signal, by band: low (< 120 Hz) kick, mid (1-4.5 kHz) snare, high
/// (> 7 kHz) hat, with cross-band checks (a snare's low tone is no kick, a hat's leak into
/// the mid band is no snare, a snare's top is no hat). Sorted by beat.
pub fn hits_from_audio(
    mono: &[f32],
    rate: f64,
    options: &AudioOptions,
    cancel: Option<&Arc<AtomicBool>>,
) -> Vec<Hit> {
    let mut hits = Vec::new();
    if mono.len() < 1024 || rate < 8000.0 || options.bpm.is_nan() || options.bpm <= 0.0 {
        return hits;
    }
    let (mut low, mut mid, mut high) = (mono.to_vec(), mono.to_vec(), mono.to_vec());
    Biquad::new(Kind::Low, 120.0, 0.707, rate).run_twice(&mut low);
    Biquad::new(Kind::High, 1000.0, 0.707, rate).run_twice(&mut mid);
    Biquad::new(Kind::Low, 4500.0f64.min(rate * 0.4), 0.707, rate).run_twice(&mut mid);
    Biquad::new(Kind::High, 7000.0f64.min(rate * 0.35), 0.707, rate).run_twice(&mut high);
    if cancelled(cancel) {
        return hits;
    }
    let mut kicks = band_onsets(&low, rate, options.sensitivity, cancel);
    let mut snares = band_onsets(&mid, rate, options.sensitivity, cancel);
    let mut hats = band_onsets(&high, rate, options.sensitivity, cancel);
    refine(&mut kicks, mono, rate, 0.003, 0.010);
    refine(&mut snares, mono, rate, 0.001, 0.006);
    refine(&mut hats, mono, rate, 0.0005, 0.004);
    let per_second = options.bpm / 60.0;
    let to_beat = |seconds: f64| (seconds - options.grid_offset_seconds) * per_second;
    let near = |list: &[(f64, f32)], at: f64, within: f64| {
        list.iter().find(|i| (i.0 - at).abs() <= within).copied()
    };
    let loudest = |list: &[(f64, f32)]| {
        let v = list.iter().fold(0.0f32, |m, i| m.max(i.1));
        if v > 0.0 { v } else { 1.0 }
    };
    let (kick_max, snare_max, hat_max) = (loudest(&kicks), loudest(&snares), loudest(&hats));
    let real_snares: Vec<(f64, f32)> = snares
        .iter()
        .copied()
        .filter(|&(at, level)| {
            !near(&hats, at, 0.004).is_some_and(|h| level < 0.5 * h.1)
                && !(near(&kicks, at, 0.012).is_some() && level / snare_max < 0.35)
        })
        .collect();
    for &(at, level) in &kicks {
        if near(&real_snares, at, 0.020).is_some() && level / kick_max < 0.3 {
            continue;
        }
        hits.push(Hit {
            beat: to_beat(at),
            velocity: level / kick_max,
            lane: KICK,
        });
    }
    for &(at, level) in &real_snares {
        hits.push(Hit {
            beat: to_beat(at),
            velocity: level / snare_max,
            lane: SNARE,
        });
    }
    for &(at, level) in &hats {
        if near(&real_snares, at, 0.004).is_some_and(|s| s.1 >= 0.6 * level) {
            continue;
        }
        hits.push(Hit {
            beat: to_beat(at),
            velocity: level / hat_max,
            lane: HAT,
        });
    }
    hits.sort_by(|a, b| a.beat.total_cmp(&b.beat));
    hits
}

/// The downbeat time (seconds) of audio with a known tempo whose hits were measured with the
/// grid at 0: the phase that puts the kicks (else every hit) closest to the 8th grid, then
/// the 8th of the bar where kicks favour beats 1 and 3 and snares 2 and 4. 0 below 1 BPM: the
/// search goes over a whole 8th, which has no end there.
pub fn estimate_grid_offset(hits_at_zero: &[Hit], bpm: f64) -> f64 {
    if hits_at_zero.is_empty() || bpm.is_nan() || bpm < 1.0 {
        return 0.0;
    }
    let beat_seconds = 60.0 / bpm;
    let mut anchor: Vec<f64> = hits_at_zero
        .iter()
        .filter(|h| h.lane == KICK)
        .map(|h| h.beat * beat_seconds)
        .collect();
    if anchor.len() < 2 {
        anchor.extend(hits_at_zero.iter().map(|h| h.beat * beat_seconds));
    }
    let eighth = beat_seconds * 0.5;
    let (mut best_phase, mut best_score) = (0.0, -1.0);
    let mut phase = 0.0;
    while phase < eighth {
        let score: f64 = anchor
            .iter()
            .map(|&t| {
                let x = (t - phase) / eighth;
                let d = (x - x.round()) * eighth;
                (-(d * d) / (2.0 * 0.006 * 0.006)).exp()
            })
            .sum();
        if score > best_score {
            (best_score, best_phase) = (score, phase);
        }
        phase += 0.0005;
    }
    let (mut best_offset, mut best_bar) = (best_phase, f64::NEG_INFINITY);
    for k in 0..8 {
        let offset = best_phase + f64::from(k) * eighth;
        let score: f64 = hits_at_zero
            .iter()
            .map(|hit| {
                let beat = (hit.beat * beat_seconds - offset) / beat_seconds;
                let slot = ((beat * 4.0).round() as i64).rem_euclid(16);
                match hit.lane {
                    KICK => match slot {
                        0 => 3.0,
                        8 => 1.5,
                        s if s % 4 == 0 => 0.0,
                        _ => -0.25,
                    },
                    SNARE => match slot {
                        4 | 12 => 2.0,
                        0 => -1.0,
                        _ => 0.0,
                    },
                    _ => 0.0,
                }
            })
            .sum();
        if score > best_bar {
            (best_bar, best_offset) = (score, offset);
        }
    }
    best_offset
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swing_moves_the_off_sixteenths_and_a_full_apply_lands_on_them() {
        let g = swing("Swing 16th 66%", 66.0, 50.0);
        assert!((g.all[1].offset_beats - 0.08).abs() < 1e-9);
        assert!(g.all[2].offset_beats.abs() < 1e-12);
        let options = ApplyOptions::default();
        let (beat, _) = target(&g, 4.25, OTHER, &options).unwrap_or_default();
        assert!((beat - 4.33).abs() < 1e-9);
        let half = ApplyOptions {
            amount: 0.5,
            ..options
        };
        let (beat, _) = target(&g, 4.25, OTHER, &half).unwrap_or_default();
        assert!((beat - 4.29).abs() < 1e-9);
        // 16ths are a quarter beat apart and the reach is an eighth: a hit
        // between two goes to the nearer one, here the even 16th at 4.5.
        let (beat, _) = target(&g, 4.4, OTHER, &options).unwrap_or_default();
        assert!((beat - 4.5).abs() < 1e-9);
    }

    #[test]
    fn hits_build_a_lane_and_its_swing() {
        let mut hits = Vec::new();
        for bar in 0..4 {
            for s in 0..16 {
                let base = f64::from(bar * 16 + s) * 0.25;
                let late = if s % 2 == 1 { 0.05 } else { 0.0 };
                hits.push(Hit {
                    beat: base + late,
                    velocity: if s % 4 == 0 { 1.0 } else { 0.5 },
                    lane: HAT,
                });
            }
        }
        let g = build(&hits, 16, 100.0);
        assert_eq!(g.total_evidence(), 64);
        assert!((g.lanes[HAT][3].offset_beats - 0.05).abs() < 1e-9);
        assert!((g.swing16[HAT] - 60.0).abs() < 1e-3);
        assert_eq!(g.lanes[KICK][0].evidence, 0);
        assert!((g.step_for(KICK, 3).offset_beats - 0.05).abs() < 1e-9);
        assert!((g.lanes[HAT][4].velocity - 1.0).abs() < 1e-6);
        assert!((g.lanes[HAT][1].velocity - 0.5).abs() < 1e-6);
    }

    #[test]
    fn drum_names_and_notes_find_their_lanes() {
        assert_eq!(lane_for_gm_note(36), KICK);
        assert_eq!(lane_for_gm_note(38), SNARE);
        assert_eq!(lane_for_gm_note(42), HAT);
        assert_eq!(lane_for_gm_note(60), OTHER);
        assert_eq!(lane_for_name("Hi-Hat"), HAT);
        assert_eq!(lane_for_name("808"), KICK);
        assert_eq!(lane_for_name("Clap"), SNARE);
        assert_eq!(lane_for_name("Pad"), OTHER);
    }

    #[test]
    fn clicks_on_a_late_grid_are_found_late() {
        let rate = 44_100.0;
        let bpm = 120.0;
        let mut mono = vec![0.0f32; (rate * 4.0) as usize];
        // Kick-like low thumps on every beat, 20 ms after the grid.
        for beat in 0..8 {
            let at = ((f64::from(beat) * 0.5 + 0.02) * rate) as usize;
            for i in 0..4000 {
                let t = i as f64 / rate;
                if let Some(s) = mono.get_mut(at + i) {
                    *s += ((std::f64::consts::TAU * 60.0 * t).sin() * (-t * 30.0).exp()) as f32;
                }
            }
        }
        let options = AudioOptions {
            bpm,
            ..AudioOptions::default()
        };
        let hits = hits_from_audio(&mono, rate, &options, None);
        let kicks: Vec<&Hit> = hits.iter().filter(|h| h.lane == KICK).collect();
        assert!(kicks.len() >= 7, "{hits:?}");
        for k in kicks {
            let off = (k.beat - k.beat.round()) * 0.5;
            assert!((off - 0.02).abs() < 0.008, "{off}");
        }
    }

    /// As in HyperION 1.x: a template measured from audio clicks puts the
    /// off-beat 8th 1/24 beat late and keeps the downbeat straight.
    #[test]
    fn a_template_from_late_off_beat_clicks_measures_them_late() {
        let rate = 48_000.0;
        let bpm = 120.0;
        let mut mono = vec![0.0f32; (rate * 4.5) as usize];
        // 16 8ths at 120 bpm: 180 Hz clicks, 30 ms decay, gain 0.9, off-beats 1/24 beat late.
        for eighth in 0..16 {
            let late = if eighth % 2 == 1 { 1.0 / 24.0 } else { 0.0 };
            let beat = f64::from(eighth) * 0.5 + late;
            let at = (beat * 60.0 / bpm * rate).round() as usize;
            for i in 0..(0.2 * rate) as usize {
                let t = i as f64 / rate;
                if let Some(s) = mono.get_mut(at + i) {
                    *s += (0.9 * (std::f64::consts::TAU * 180.0 * t).sin() * (-t / 0.03).exp())
                        as f32;
                }
            }
        }
        let options = AudioOptions {
            bpm,
            ..AudioOptions::default()
        };
        let hits = hits_from_audio(&mono, rate, &options, None);
        assert!(hits.len() >= 14, "{hits:?}");
        let g = build(&hits, 16, bpm);
        // Slot 2 is the off-beat 8th, slot 0 the downbeat.
        assert!(g.all[2].evidence > 0 && g.all[0].evidence > 0, "{g:?}");
        let late = g.all[2].offset_beats;
        let straight = g.all[0].offset_beats;
        assert!((late - 1.0 / 24.0).abs() < 0.02, "{late}");
        assert!(straight.abs() < 0.02, "{straight}");
    }

    #[test]
    fn a_groove_without_steps_leaves_every_hit_alone() {
        let empty = Groove {
            steps: 0,
            lanes: std::array::from_fn(|_| Vec::new()),
            all: Vec::new(),
            ..Groove::default()
        };
        assert_eq!(empty.step_for(KICK, 3), &Step::default());
        assert_eq!(target(&empty, 1.02, KICK, &ApplyOptions::default()), None);
    }

    #[test]
    fn a_groove_with_fewer_steps_than_it_says_leaves_the_missing_ones_alone() {
        let mut short = swing("Short", 66.0, 50.0);
        short.all.truncate(3);
        short.lanes[KICK].clear();
        assert_eq!(short.step_for(KICK, 1), &short.all[1]);
        assert_eq!(short.step_for(KICK, 7), &Step::default());
        for per_instrument in [true, false] {
            let options = ApplyOptions {
                per_instrument,
                ..ApplyOptions::default()
            };
            assert!(target(&short, 0.25, KICK, &options).is_some());
            assert_eq!(target(&short, 1.75, KICK, &options), None);
        }
    }

    #[test]
    fn a_tempo_near_zero_has_no_grid_offset() {
        let hit = [Hit {
            beat: 0.25,
            velocity: 1.0,
            lane: KICK,
        }];
        // The first tempo takes 600 000 trials without the limit, the others never end.
        for bpm in [0.1, 1.0e-9, f64::MIN_POSITIVE, 0.0, -120.0, f64::NAN] {
            assert_eq!(estimate_grid_offset(&hit, bpm), 0.0, "{bpm}");
        }
        assert!(estimate_grid_offset(&hit, 120.0) > 0.1);
    }
}
