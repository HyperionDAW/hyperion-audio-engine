//! SmartWarp arrangement mode: re-cuts the clip into the reference's form and its hand edits.
//!
//! - **Features**: both songs are cut into units on their beat grids (reference phrases of 16
//!   beats, bars, half bars and eighths; clip half bars and eighths). Every unit has loudness,
//!   harmonic, percussive and sub-150 Hz levels, six layer levels (harmonic and percussive,
//!   each split at 150 Hz / 4 kHz), chroma, bass chroma, a chord, a 16-slot hit pattern and a
//!   hit count. Levels are compared relative to each song's own 90th percentile, so two
//!   differently mastered files compare on shape, not loudness.
//! - **Mapping**: every reference half bar gets the clip half bar that fits it best. The score
//!   is 0.35 x harmony in the reference key + 0.15 x hit pattern + 0.65 x layer levels, each
//!   layer weighted by how much the reference varies it (only the ratio of the three weights
//!   counts, they do not add up to 1). A Viterbi pass prefers playing the clip straight
//!   through and cuts where both songs change on phrase lines; going back costs a little
//!   more than going on.
//! - **Pieces**: runs of consecutive clip units become [`Piece`]s laid on the reference beats
//!   (cut 10 ms before the beat); the result has exactly the reference's length.
//! - **Layer levels** per eighth: per segment (4-bar phrases, split where the reference changes
//!   a layer by more than 10 dB) the median level difference sets a gain that only changes by
//!   more than 4 dB; stops of the whole mix, and bass drops ending on a bar line, are copied
//!   when they last at least a beat.
//! - **Sections**: Intro / Verse / Chorus / Bridge / Break / Outro from 4-bar novelty.
//! - **Level self-check**: the rendered result is measured per 4-bar phrase and layers still
//!   more than 6 dB off are corrected (at most two re-renders).
//! - **Edits** ([`PlanEdit`]): move or drop units, move section bounds, set layer levels by
//!   hand; [`apply_edit`] turns an edit back into a plan.
//!
//! Offline only; call from a worker thread.

use super::analysis::{Analysis, beat_at_time, filter_zero_phase, time_at_beat};
use super::level::{keep_level, level_result};
use super::pitch::{Chord, Chroma, best_chord, chroma_cosine, rotate_chroma};
use super::plan::{
    BarLayer, LAYERS, MatchOptions, MatchPlan, Piece, Placement, PlanError, Section, SectionKind,
    TargetGrid, beat_anchors, nearest_distance, plan_pitch, scale_step, target_grid,
};
use super::render::{
    Hooks, Layers, MatchError, MatchResult, Player, Stage, band_split, match_and_render_with,
    mix_down, render_with_timing_check_with, rms_db, separate, uncancelled,
};
use super::timemap::Anchor;

/// Relative levels of one unit: loudness, percussive, harmonic, low, then the six layers (dB).
pub type Levels = [f32; 10];

/// Features of one unit of a beat grid (source seconds).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BarFeature {
    /// Unit start, seconds.
    pub start: f64,
    /// Unit end, seconds.
    pub end: f64,
    /// Whole-mix level, dB.
    pub loudness_db: f32,
    /// Percussive layer level, dB.
    pub percussive_db: f32,
    /// Harmonic layer level, dB.
    pub harmonic_db: f32,
    /// Below 150 Hz, dB.
    pub low_db: f32,
    /// Hits that stand out by more than 0.1.
    pub hits: u32,
    /// Summed chroma.
    pub chroma: Chroma,
    /// Summed bass chroma.
    pub bass: Chroma,
    /// Best chord of the unit.
    pub chord: Chord,
    /// Clearness of the onsets per 16th slot of the unit.
    pub rhythm: [f32; 16],
    /// Harmonic low/mid/high, percussive low/mid/high levels, dB.
    pub layer_db: [f32; LAYERS],
}

impl Default for BarFeature {
    fn default() -> Self {
        Self {
            start: 0.0,
            end: 0.0,
            loudness_db: -120.0,
            percussive_db: -120.0,
            harmonic_db: -120.0,
            low_db: -120.0,
            hits: 0,
            chroma: [0.0; 12],
            bass: [0.0; 12],
            chord: Chord::default(),
            rhythm: [0.0; 16],
            layer_db: [-120.0; LAYERS],
        }
    }
}

/// Lowest gain a plan may set per layer: bass/808 and drums may go silent, music mids and highs
/// only down to -12 dB (or the bar sounds filtered).
pub fn layer_floor(layer: usize) -> f32 {
    if layer == 1 || layer == 2 { 0.25 } else { 0.0 }
}

/// Features of consecutive units on a beat grid: unit `k` spans beats
/// `[phase + k * beats_per_unit, phase + (k + 1) * beats_per_unit)`. `mono`, `harmonic` and
/// `percussive` are the analysed clip and its HPSS layers.
#[allow(clippy::too_many_arguments)]
pub fn bar_features(
    analysis: &Analysis,
    beats: &[f64],
    phase: usize,
    mono: &[f32],
    harmonic: &[f32],
    percussive: &[f32],
    rate: f64,
    beats_per_unit: f64,
) -> Vec<BarFeature> {
    let unit = beats_per_unit.max(0.25);
    let mut bars = Vec::new();
    if beats.len() < 2 || rate <= 0.0 {
        return bars;
    }
    let mut low = mono.to_vec();
    filter_zero_phase(&mut low, 150.0, rate, false);
    let phase = phase as f64;
    for b in 0..16_384u32 {
        let first = phase + unit * f64::from(b);
        let mut f = BarFeature {
            start: time_at_beat(beats, first),
            end: time_at_beat(beats, first + unit),
            ..BarFeature::default()
        };
        if f.start >= analysis.length_seconds - 0.25 * (f.end - f.start) {
            break;
        }
        f.loudness_db = rms_db(mono, rate, f.start, f.end);
        f.harmonic_db = rms_db(harmonic, rate, f.start, f.end);
        f.percussive_db = rms_db(percussive, rate, f.start, f.end);
        f.low_db = rms_db(&low, rate, f.start, f.end);
        for (&o, &clarity) in analysis.onsets.iter().zip(&analysis.onset_clarity) {
            if o < f.start - 0.03 || o >= f.end - 0.03 {
                continue;
            }
            let slot = ((beat_at_time(beats, o) - first) * 16.0 / unit)
                .round()
                .clamp(0.0, 15.0) as usize;
            f.rhythm[slot] += clarity;
            if clarity > 0.1 {
                f.hits += 1;
            }
        }
        let mut energy = 0.0f32;
        let k0 = analysis
            .chroma_frame_times
            .partition_point(|&t| t < f.start);
        for k in k0..analysis.chroma_frame_times.len() {
            if analysis.chroma_frame_times[k] >= f.end {
                break;
            }
            for ((c, b), (&fc, &fb)) in f.chroma.iter_mut().zip(f.bass.iter_mut()).zip(
                analysis.chroma_frames[k]
                    .iter()
                    .zip(&analysis.bass_frames[k]),
            ) {
                *c += fc;
                *b += fb;
                energy += fc;
            }
        }
        f.chord = best_chord(&f.chroma, &f.bass, energy, 0.0);
        bars.push(f);
    }
    for (layer, signal) in [harmonic, percussive].into_iter().enumerate() {
        let bands = band_split(signal, rate);
        for f in &mut bars {
            for (band, values) in bands.iter().enumerate() {
                f.layer_db[layer * 3 + band] = rms_db(values, rate, f.start, f.end);
            }
        }
    }
    bars
}

fn feature_db(b: &BarFeature, f: usize) -> f32 {
    match f {
        0 => b.loudness_db,
        1 => b.percussive_db,
        2 => b.harmonic_db,
        3 => b.low_db,
        _ => b.layer_db[f - 4],
    }
}

/// Every level relative to its own 90th percentile across the units, floored at -60 dB.
pub fn relative_levels(bars: &[BarFeature]) -> Vec<Levels> {
    let mut out = vec![[0.0f32; 10]; bars.len()];
    for f in 0..10 {
        let values: Vec<f32> = bars.iter().map(|b| feature_db(b, f)).collect();
        let mut sorted = values.clone();
        sorted.sort_by(f32::total_cmp);
        let top = if sorted.is_empty() {
            0.0
        } else {
            sorted[(sorted.len() - 1).min((0.9 * sorted.len() as f64) as usize)]
        };
        for (o, v) in out.iter_mut().zip(&values) {
            o[f] = (v - top).max(-60.0);
        }
    }
    out
}

/// How much the music changes between two units: chroma distance plus level steps.
pub fn bar_novelty(a: &BarFeature, b: &BarFeature, la: &Levels, lb: &Levels) -> f64 {
    let levels: f64 = la
        .iter()
        .zip(lb)
        .take(4)
        .map(|(x, y)| f64::from((x - y).abs()) / 18.0)
        .sum();
    1.0 - f64::from(chroma_cosine(&a.chroma, &b.chroma)) + levels
}

/// Song parts from bar features: boundaries on 4-bar phrases where the music changes (four bars
/// either side, so a repeating progression is no change), repeated loud material is the chorus,
/// quiet or drumless parts at the ends are intro and outro, a drumless part is a break and a
/// one-off part in the second half is the bridge. Neighbouring parts of one kind merge.
pub fn label_sections(bars: &[BarFeature]) -> Vec<Section> {
    let n = bars.len();
    let mut sections: Vec<Section> = Vec::new();
    if n == 0 {
        return sections;
    }
    let levels = relative_levels(bars);
    let mut novelty = vec![0.0f64; n];
    for (i, value) in novelty.iter_mut().enumerate().skip(1) {
        let (mut before, mut after) = ([0.0f32; 12], [0.0f32; 12]);
        let (mut lb, mut la) = ([0.0f64; 5], [0.0f64; 5]);
        let (mut nb, mut na) = (0usize, 0usize);
        for (k, (bar, level)) in bars
            .iter()
            .zip(&levels)
            .enumerate()
            .take((i + 4).min(n))
            .skip(i.saturating_sub(4))
        {
            let (c, l, count) = if k < i {
                (&mut before, &mut lb, &mut nb)
            } else {
                (&mut after, &mut la, &mut na)
            };
            for (s, v) in c.iter_mut().zip(&bar.chroma) {
                *s += v;
            }
            for (s, v) in l.iter_mut().zip(&level[..4]) {
                *s += f64::from(*v);
            }
            l[4] += f64::from(bar.hits);
            *count += 1;
        }
        for v in &mut lb {
            *v /= nb.max(1) as f64;
        }
        for v in &mut la {
            *v /= na.max(1) as f64;
        }
        let steps: f64 = la
            .iter()
            .zip(&lb)
            .take(4)
            .map(|(x, y)| (x - y).abs() / 12.0)
            .sum();
        *value = 0.5 * (1.0 - f64::from(chroma_cosine(&before, &after)))
            + steps
            + (la[4] - lb[4]).abs() / 10.0;
    }
    let mut starts = vec![0usize];
    let mut candidates: Vec<f64> = (4..n).step_by(4).map(|i| novelty[i]).collect();
    if !candidates.is_empty() {
        candidates.sort_by(f64::total_cmp);
        // Relative to the typical phrase change; a silent ending must not raise the bar for
        // every other boundary.
        let threshold = (0.55 * candidates[candidates.len() / 2]).max(0.5);
        starts.extend((4..n).step_by(4).filter(|&i| novelty[i] >= threshold));
    }

    struct Part {
        first: usize,
        count: usize,
        chroma: Chroma,
        loud: f64,
        drums: f64,
        hits: f64,
        group: Option<usize>,
    }
    let mut parts: Vec<Part> = starts
        .iter()
        .enumerate()
        .map(|(s, &first)| {
            let end = starts.get(s + 1).copied().unwrap_or(n);
            let count = end - first;
            let mut p = Part {
                first,
                count,
                chroma: [0.0; 12],
                loud: 0.0,
                drums: 0.0,
                hits: 0.0,
                group: None,
            };
            for (bar, level) in bars[first..end].iter().zip(&levels[first..end]) {
                for (s, v) in p.chroma.iter_mut().zip(&bar.chroma) {
                    *s += v;
                }
                p.loud += f64::from(level[0]);
                p.drums += f64::from(level[1]);
                p.hits += f64::from(bar.hits);
            }
            let count = count as f64;
            p.loud /= count;
            p.drums /= count;
            p.hits /= count;
            p
        })
        .collect();
    let mut groups = 0usize;
    for a in 0..parts.len() {
        if parts[a].group.is_some() {
            continue;
        }
        parts[a].group = Some(groups);
        for b in a + 1..parts.len() {
            let (pa, pb) = (&parts[a], &parts[b]);
            let same = pb.group.is_none()
                && chroma_cosine(&pa.chroma, &pb.chroma) > 0.93
                && (pa.loud - pb.loud).abs() < 3.0
                && (pa.hits - pb.hits).abs() < 0.35 * pa.hits.max(pb.hits) + 2.0;
            if same {
                parts[b].group = Some(groups);
            }
        }
        groups += 1;
    }
    let mut louds: Vec<f64> = parts.iter().map(|p| p.loud).collect();
    louds.sort_by(f64::total_cmp);
    let median = louds[louds.len() / 2];
    // Chorus: the loudest group that repeats (or a clearly loud one-off).
    let mut chorus: Option<usize> = None;
    let mut chorus_loud = -1.0e9;
    for g in 0..groups {
        let (count, sum) = parts
            .iter()
            .filter(|p| p.group == Some(g))
            .fold((0usize, 0.0), |(c, s), p| (c + 1, s + p.loud));
        let loud = sum / count.max(1) as f64;
        if (count >= 2 || loud > median + 1.5) && loud > chorus_loud && loud >= median - 0.5 {
            chorus_loud = loud;
            chorus = Some(g);
        }
    }
    // Quiet or drumless parts at the very start / end are intro / outro.
    let quiet = |p: &Part| p.loud < median - 3.0 || p.drums < -12.0;
    let mut intro_end = 0;
    while intro_end + 1 < parts.len() && quiet(&parts[intro_end]) {
        intro_end += 1;
    }
    let mut outro_start = parts.len();
    while outro_start > intro_end + 1 && quiet(&parts[outro_start - 1]) {
        outro_start -= 1;
    }
    let mut previous_group = None;
    for (k, p) in parts.iter().enumerate() {
        let repeats = parts.iter().filter(|q| q.group == p.group).count();
        let mut kind = if k < intro_end {
            SectionKind::Intro
        } else if k >= outro_start && parts.len() > 2 {
            SectionKind::Outro
        } else if chorus.is_some() && p.group == chorus {
            SectionKind::Chorus
        } else if p.drums < -15.0 {
            SectionKind::Break
        } else if repeats == 1 && k >= parts.len() / 2 && k + 1 < parts.len() && parts.len() >= 4 {
            SectionKind::Bridge
        } else {
            SectionKind::Verse
        };
        // Two different parts side by side are two sections even when their level and drums are
        // alike (a verse and the part after it): the second is the chorus of a song that has no
        // louder one, or a bridge when there is a chorus elsewhere.
        if kind == SectionKind::Verse
            && previous_group.is_some()
            && previous_group != p.group
            && sections
                .last()
                .is_some_and(|l| l.kind == SectionKind::Verse)
        {
            kind = if chorus.is_none() {
                chorus = p.group;
                SectionKind::Chorus
            } else {
                SectionKind::Bridge
            };
        }
        previous_group = p.group;
        match sections.last_mut() {
            Some(last) if last.kind == kind => last.bars += p.count,
            _ => sections.push(Section {
                kind,
                first_bar: p.first,
                bars: p.count,
                target_bar: None,
            }),
        }
    }
    sections
}

/// One song's features for arrangement matching at four resolutions.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ArrangementFeatures {
    /// 4 beats: sections.
    pub bars: Vec<BarFeature>,
    /// 2 beats: alignment and layer levels.
    pub halves: Vec<BarFeature>,
    /// Half a beat (eighths): stops.
    pub beats: Vec<BarFeature>,
    /// 16 beats: level self-check.
    pub phrases: Vec<BarFeature>,
}

impl ArrangementFeatures {
    /// All four resolutions of the reference (one slice per channel) on its own beat grid.
    pub fn of_reference(channels: &[&[f32]], rate: f64, analysis: &Analysis) -> Self {
        let mono = mono_of(channels);
        let layers = separate(&[mono.as_slice()], rate);
        let at = |unit: f64| {
            bar_features(
                analysis,
                &analysis.beats,
                analysis.downbeat_phase,
                &mono,
                &layers.harmonic[0],
                &layers.percussive[0],
                rate,
                unit,
            )
        };
        Self {
            phrases: at(16.0),
            bars: at(4.0),
            halves: at(2.0),
            beats: at(0.5),
        }
    }
}

/// Mean of the channels.
fn mono_of(channels: &[&[f32]]) -> Vec<f32> {
    let len = channels.iter().map(|c| c.len()).min().unwrap_or(0);
    let scale = 1.0 / channels.len().max(1) as f32;
    (0..len)
        .map(|i| channels.iter().map(|c| c[i]).sum::<f32>() * scale)
        .collect()
}

/// Pieces from a unit mapping (half bars): a run of consecutive clip units becomes one piece, a
/// dropped run plays nothing. Sets `pieces`, `edits` and `unit_heard`.
#[allow(clippy::too_many_arguments)]
fn lay_pieces(
    plan: &mut MatchPlan,
    mapping: &[usize],
    kept: &[bool],
    reference: &Analysis,
    ref_beats: &[f64],
    target: &Analysis,
    grid: &TargetGrid,
    strength: f64,
) {
    let n = mapping.len();
    let ref_phase = reference.downbeat_phase as f64;
    let kept_at = |i: usize| kept.get(i).copied().unwrap_or(true);
    let target_beat_seconds = 60.0 / (grid.bpm * grid.factor);
    plan.pieces.clear();
    let mut i = 0;
    while i < n {
        let mut length = 1;
        while i + length < n
            && mapping[i + length] == mapping[i + length - 1] + 1
            && kept_at(i + length) == kept_at(i)
        {
            length += 1;
        }
        let target_beat = grid.phase as f64 + 2.0 * mapping[i] as f64;
        let reference_beat = ref_phase + 2.0 * i as f64;
        let from = (time_at_beat(&grid.beats, target_beat) - 2.0 * target_beat_seconds).max(0.0);
        let to = (time_at_beat(&grid.beats, target_beat + 2.0 * length as f64)
            + 2.0 * target_beat_seconds)
            .min(target.length_seconds);
        let mut anchors = beat_anchors(
            target,
            grid,
            reference,
            ref_beats,
            target_beat,
            reference_beat,
            strength,
            from,
            to.max(from + 0.01),
            ((2 * i) % 4) as f64,
        );
        for a in &mut anchors {
            a.heard -= plan.new_start_seconds;
        }
        // Cut 10 ms before the beat so its hit comes whole from the new piece.
        let cut = time_at_beat(ref_beats, reference_beat) - plan.new_start_seconds - 0.010;
        let heard_from = match plan.pieces.last_mut() {
            None => 0.0,
            Some(last) => {
                let close = !last.silent && kept_at(i);
                last.heard_to = if close {
                    close_cut(&mut last.anchors, &anchors, cut, target.length_seconds)
                } else {
                    cut
                };
                last.heard_to
            }
        };
        plan.pieces.push(Piece {
            anchors,
            heard_from,
            heard_to: 0.0,
            silent: !kept_at(i),
            reference_unit: i,
            target_unit: mapping[i],
            units: length,
        });
        i += length;
    }
    let output = plan.output_seconds;
    if let Some(last) = plan.pieces.last_mut() {
        last.heard_to = output;
    }
    plan.edits = plan.pieces.len().saturating_sub(1);
    let start = plan.new_start_seconds;
    plan.unit_heard = (0..=n)
        .map(|i| {
            if i == 0 {
                0.0
            } else {
                (time_at_beat(ref_beats, ref_phase + 2.0 * i as f64) - start).clamp(0.0, output)
            }
        })
        .collect();
}

/// The longest silence at a cut that is closed, seconds.
const CLOSED: f64 = 0.060;

/// Where a new piece (`after`) takes over from the one before it, wanted at `cut`: a piece that
/// begins with the clip's first sample has no sound before it, so the old one plays on to there.
/// Where the clip ends a little earlier than that, its last beat goes a little slower: a loop put
/// end to end has no hole at its seam.
fn close_cut(before: &mut Vec<Anchor>, after: &[Anchor], cut: f64, length: f64) -> f64 {
    let begins = after
        .first()
        .filter(|a| a.source <= 0.0)
        .map_or(cut, |a| a.heard.max(cut));
    let ends = before
        .last()
        .filter(|a| a.source >= length)
        .map_or(f64::INFINITY, |a| a.heard);
    if begins - ends.min(cut) > CLOSED {
        return cut;
    }
    if ends < begins + 0.002 {
        while before.len() > 2 && before.last().is_some_and(|a| a.source > length - 0.05) {
            before.pop();
        }
        before.push(Anchor::new(length, begins + 0.002, false));
    }
    begins
}

/// Timing report over the hits that are actually heard.
fn arrangement_timing(plan: &mut MatchPlan, reference: &Analysis, ref_place: &Placement) {
    let beat_seconds = 60.0 / plan.reference_bpm;
    let scale = ref_place.scale();
    let ref_hits: Vec<f64> = reference
        .onsets
        .iter()
        .map(|o| ref_place.start_seconds + o * scale)
        .collect();
    let (mut before, mut after, mut matched) = (0.0, 0.0, 0usize);
    for piece in plan.pieces.iter().filter(|p| !p.silent) {
        for a in &piece.anchors {
            if !a.onset || a.heard < piece.heard_from || a.heard >= piece.heard_to {
                continue;
            }
            let d = nearest_distance(&ref_hits, plan.new_start_seconds + a.heard);
            if d > 0.125 * beat_seconds {
                continue;
            }
            after += d;
            before += nearest_distance(&ref_hits, ref_place.start_seconds + a.source)
                .min(0.5 * beat_seconds);
            matched += 1;
        }
    }
    plan.matched_hits = matched;
    plan.timing_error_before_ms = 0.0;
    plan.timing_error_after_ms = 0.0;
    if matched > 0 {
        plan.timing_error_before_ms = before / matched as f64 * 1000.0;
        plan.timing_error_after_ms = after / matched as f64 * 1000.0;
    }
}

fn rhythm_cosine(a: &[f32; 16], b: &[f32; 16]) -> f64 {
    let (mut ab, mut aa, mut bb) = (0.0f64, 0.0f64, 0.0f64);
    for (&x, &y) in a.iter().zip(b) {
        let (x, y) = (f64::from(x), f64::from(y));
        ab += x * y;
        aa += x * x;
        bb += y * y;
    }
    if aa < 1.0e-9 && bb < 1.0e-9 {
        1.0
    } else if aa < 1.0e-9 || bb < 1.0e-9 {
        0.0
    } else {
        ab / (aa * bb).sqrt()
    }
}

/// Boundary strength per unit: phrase / bar position plus how much the music changes there.
fn boundaries(units: &[BarFeature], levels: &[Levels]) -> Vec<f64> {
    let mut b = vec![0.0f64; units.len()];
    let mut top = 1.0e-9f64;
    for (i, (u, l)) in units.windows(2).zip(levels.windows(2)).enumerate() {
        let v = bar_novelty(&u[0], &u[1], &l[0], &l[1]);
        b[i + 1] = v;
        top = top.max(v);
    }
    for (i, v) in b.iter_mut().enumerate() {
        let position = if i % 8 == 0 {
            0.5
        } else if i % 2 == 0 {
            0.25
        } else {
            0.0
        };
        *v = 0.5 * (*v / top) + position;
    }
    if let Some(first) = b.first_mut() {
        *first = 1.0;
    }
    b
}

/// Layer groups whose stops are detected together: the whole mix, then low, mid and high bands
/// (harmonic and percussive together).
const STOP_GROUPS: [&[usize]; 4] = [&[0, 1, 2, 3, 4, 5], &[0, 3], &[1, 4], &[2, 5]];

fn group_db(l: &Levels, group: &[usize]) -> f64 {
    let power: f64 = group
        .iter()
        .map(|&c| 10f64.powf(f64::from(l[4 + c]) / 10.0))
        .sum();
    10.0 * (power + 1.0e-12).log10()
}

fn median_f32(mut values: Vec<f32>) -> f32 {
    let mid = values.len() / 2;
    *values.select_nth_unstable_by(mid, f32::total_cmp).1
}

fn median_f64(mut values: Vec<f64>) -> f64 {
    let mid = values.len() / 2;
    *values.select_nth_unstable_by(mid, f64::total_cmp).1
}

/// Weight of the level match in a unit's score (measured on a real pair: it keeps the
/// loudness shape of the reference while the seam cost removes jarring cuts).
const LEVEL_WEIGHT: f64 = 0.65;
/// Weight of the seam cost in the path search (see [`seam_costs`]).
const SEAM_WEIGHT: f64 = 0.75;
/// Cost of a cut that skips or repeats anything but whole bars of the clip: its bar line would
/// move. Worth it only where the clip itself has an odd half bar, or is shorter than a bar.
const BAR_MOVED: f64 = 1.0;

/// How different two units sound where one follows the other: chroma (when both are tonal)
/// and the level of each layer. 0 is a seamless join, 1 a clash.
fn unit_clash(a: &BarFeature, la: &Levels, b: &BarFeature, lb: &Levels) -> f64 {
    let harmony = if la[2] > -30.0 && lb[2] > -30.0 {
        1.0 - f64::from(chroma_cosine(&a.chroma, &b.chroma))
    } else if (la[2] > -30.0) == (lb[2] > -30.0) {
        0.1
    } else {
        0.8
    };
    let level = la[4..]
        .iter()
        .zip(&lb[4..])
        .map(|(x, y)| (f64::from((x - y).abs()) / 12.0).min(1.0))
        .sum::<f64>()
        / LAYERS as f64;
    0.6 * harmony + 0.4 * level
}

/// Seam cost of leaving unit `k` for unit `j` (row `k`, column `j`): what would have followed
/// `k` against `j`, and what came before `j` against `k`. A cut where the music goes on the way
/// it was going costs little; one that changes chord or level costs up to 1.
fn seam_costs(units: &[BarFeature], levels: &[Levels]) -> Vec<f64> {
    let m = units.len();
    let mut out = vec![0.0f64; m * m];
    for k in 0..m {
        for j in 0..m {
            let after = if k + 1 < m {
                unit_clash(&units[k + 1], &levels[k + 1], &units[j], &levels[j])
            } else {
                0.3
            };
            let before = if j > 0 {
                unit_clash(&units[k], &levels[k], &units[j - 1], &levels[j - 1])
            } else {
                0.3
            };
            out[k * m + j] = 0.5 * (after + before);
        }
    }
    out
}

/// Arrangement plan: see the module docs. The result starts at the reference start and has its
/// length; the clip placement does not matter.
///
/// # Errors
/// [`PlanError::NoReferenceBeat`] when the reference beats are unreliable,
/// [`PlanError::ClipTooShort`] with fewer than four reference or two clip half bars.
pub fn plan_arrangement(
    reference: &Analysis,
    ref_place: &Placement,
    ref_features: &ArrangementFeatures,
    target: &Analysis,
    tgt_features: &ArrangementFeatures,
    options: &MatchOptions,
) -> Result<MatchPlan, PlanError> {
    let mut plan = MatchPlan::default();
    let ref_scale = ref_place.scale();
    let ref_bpm = if reference.tempo_bpm > 0.0 {
        reference.tempo_bpm / ref_scale
    } else {
        0.0
    };
    if !reference.has_reliable_beats() || ref_bpm <= 0.0 {
        return Err(PlanError::NoReferenceBeat);
    }
    let grid = target_grid(target, ref_bpm);
    let ref_units = &ref_features.halves;
    let tgt_units = &tgt_features.halves;
    let (n, m) = (ref_units.len(), tgt_units.len());
    if n < 4 || m < 2 || grid.beats.len() < 2 {
        return Err(PlanError::ClipTooShort);
    }
    let ref_beats: Vec<f64> = reference
        .beats
        .iter()
        .map(|b| ref_place.start_seconds + b * ref_scale)
        .collect();
    plan.reference_bpm = ref_bpm;
    plan.target_bpm = target.tempo_bpm;
    plan.clip_has_beat = target.has_reliable_beats();
    (plan.clip_threes, plan.reference_threes) = (target.threes, reference.threes);
    plan.tempo_factor = grid.factor;
    plan.unit_beats = 2.0;
    plan.reference_bars = ref_features.bars.len();
    plan.target_bars = m.div_ceil(2);

    // Unit similarity at the step the clip will be heard at.
    let shift = match options.pitch_manual {
        _ if !options.pitch => 0,
        Some(by_hand) => by_hand.clamp(-6, 6),
        None if reference.has_key() && target.has_key() => {
            scale_step(&reference.chroma, &target.chroma).unwrap_or(0)
        }
        None => 0,
    };
    let ref_levels = relative_levels(ref_units);
    let tgt_levels = relative_levels(tgt_units);
    let tgt_chroma: Vec<Chroma> = tgt_units
        .iter()
        .map(|u| rotate_chroma(&u.chroma, shift))
        .collect();
    // Layers the reference switches on and off define its form (an intro without hats, a drop
    // without 808): weight them by how much they vary across the reference.
    let mut layer_weight = [0.0f64; LAYERS];
    for (c, w) in layer_weight.iter_mut().enumerate() {
        let (mut mean, mut sq) = (0.0f64, 0.0f64);
        for l in &ref_levels {
            let v = f64::from(l[4 + c]);
            mean += v;
            sq += v * v;
        }
        mean /= n as f64;
        *w = (sq / n as f64 - mean * mean).max(0.0).sqrt() + 1.0;
    }
    let total: f64 = layer_weight.iter().sum();
    for w in &mut layer_weight {
        *w /= total;
    }
    let mut sim = vec![0.0f64; n * m];
    for (row, (ru, r)) in sim.chunks_mut(m).zip(ref_units.iter().zip(&ref_levels)) {
        for (s, ((tu, t), tc)) in row
            .iter_mut()
            .zip(tgt_units.iter().zip(&tgt_levels).zip(&tgt_chroma))
        {
            let (tonal_r, tonal_t) = (r[2] > -30.0, t[2] > -30.0);
            let harmony = if tonal_r && tonal_t {
                f64::from(chroma_cosine(&ru.chroma, tc))
            } else if tonal_r == tonal_t {
                0.7
            } else {
                0.2
            };
            let rhythm = rhythm_cosine(&ru.rhythm, &tu.rhythm);
            let levels: f64 = r[4..]
                .iter()
                .zip(&t[4..])
                .zip(&layer_weight)
                .map(|((a, b), w)| w * (-f64::from((a - b).abs()) / 6.0).exp())
                .sum();
            *s = 0.35 * harmony + 0.15 * rhythm + LEVEL_WEIGHT * levels;
        }
    }
    let ref_boundary = boundaries(ref_units, &ref_levels);
    let tgt_boundary = boundaries(tgt_units, &tgt_levels);
    let seam = seam_costs(tgt_units, &tgt_levels);
    let seam_weight = SEAM_WEIGHT;
    // Units in one bar of the clip: two, or four where the grid has two beats for each of its own.
    let bar = grid.bar() / 2;
    let moved = |k: usize, j: usize| {
        if j % bar == (k + 1) % bar {
            0.0
        } else {
            BAR_MOVED
        }
    };
    let mut score = vec![-1.0e18f64; n * m];
    let mut back = vec![0usize; n * m];
    for (j, s) in score.iter_mut().take(m).enumerate() {
        // Songs start at the start, on a bar.
        let later = if j > 0 { 0.1 } else { 0.0 };
        let odd = if j % bar.max(2) != 0 { 0.25 } else { 0.0 };
        *s = sim[j] - 0.3 * (1.0 - tgt_boundary[j]) - later - odd;
    }
    for (i, &rb) in ref_boundary.iter().enumerate().skip(1) {
        let (done, rest) = score.split_at_mut(i * m);
        let previous = &done[(i - 1) * m..];
        let current = &mut rest[..m];
        for (j, &tb) in tgt_boundary.iter().enumerate() {
            // Jumps cost less on phrase lines where both songs change; a jump that lands the
            // clip's bar off the reference's bar costs more; going back costs a little more
            // than going on, so the clip's own development is used before repeats.
            let parity = if i % 2 != j % 2 { 0.25 } else { 0.0 };
            let jump_cost = 0.18 + 0.45 * (1.0 - 0.5 * (rb + tb)) + parity;
            let mut best = -1.0e18;
            let mut arg = 0;
            for (k, &p) in previous.iter().enumerate() {
                if k + 1 == j || k == j {
                    continue;
                }
                let backwards = if j <= k { 0.08 } else { 0.0 };
                let v = p - jump_cost - backwards - moved(k, j) - seam_weight * seam[k * m + j];
                if v > best {
                    best = v;
                    arg = k;
                }
            }
            if j > 0 && previous[j - 1] > best {
                best = previous[j - 1];
                arg = j - 1;
            }
            let repeat = previous[j] - 0.5 - moved(j, j) - seam_weight * seam[j * m + j];
            if repeat > best {
                best = repeat;
                arg = j;
            }
            current[j] = sim[i * m + j] + best;
            back[i * m + j] = arg;
        }
    }
    let mut mapping = vec![0usize; n];
    {
        let mut j = 0;
        let mut best = -1.0e18;
        for (k, &s) in score[(n - 1) * m..].iter().enumerate() {
            // ... and end at the end.
            let bonus = if k == m - 1 { 0.1 } else { 0.0 };
            if s + bonus > best {
                best = s + bonus;
                j = k;
            }
        }
        for (i, slot) in mapping.iter_mut().enumerate().rev() {
            *slot = j;
            if i > 0 {
                j = back[i * m + j];
            }
        }
    }
    plan.unit_mapping = mapping.clone();
    plan.new_start_seconds = ref_place.start_seconds;
    plan.output_seconds = reference.length_seconds * ref_scale;
    let strength = options.groove_strength.clamp(0.0, 1.0);
    lay_pieces(
        &mut plan,
        &mapping,
        &[],
        reference,
        &ref_beats,
        target,
        &grid,
        strength,
    );

    // Layer levels per eighth, decided so they never pump: continuous levels per segment from
    // the median of its half bars, changed only by more than 4 dB; stops copied only when the
    // reference really stops, and then the band goes quiet in both layers.
    plan.layer_step_beats = 0.5;
    let ref_step_levels = relative_levels(&ref_features.beats);
    let tgt_step_levels = relative_levels(&tgt_features.beats);
    let step_count = ref_features.beats.len().min(4 * n);
    let unit_of = |r: usize| (r / 4).min(n - 1);
    // Segments: 4-bar phrases, split on bar lines where the reference changes a layer by more
    // than 10 dB (a 2-bar intro, a one-bar drop), never on half-bar noise.
    let mut segment_start = Vec::new();
    for i in (0..n).step_by(2) {
        let mut start = i % 8 == 0;
        if !start && i >= 2 {
            start = (0..LAYERS).any(|c| {
                let bar =
                    |u: usize| 0.5 * (ref_levels[u][4 + c] + ref_levels[(u + 1).min(n - 1)][4 + c]);
                (bar(i) - bar(i - 2)).abs() > 10.0
            });
        }
        if start {
            segment_start.push(i);
        }
    }
    segment_start.push(n);
    let mut unit_gain = vec![[0.0f32; LAYERS]; n];
    let mut previous_db = [0.0f32; LAYERS];
    for (sgm, w) in segment_start.windows(2).enumerate() {
        for (c, previous) in previous_db.iter_mut().enumerate() {
            let diff = median_f32(
                (w[0]..w[1])
                    .map(|i| ref_levels[i][4 + c] - tgt_levels[mapping[i]][4 + c])
                    .collect(),
            );
            let mut db = if diff > -6.0 { 0.0 } else { diff.max(-40.0) };
            if sgm > 0 && (db - *previous).abs() < 4.0 {
                db = *previous;
            }
            *previous = db;
            let g = if db <= -40.0 {
                layer_floor(c)
            } else {
                layer_floor(c).max(10f32.powf(db / 20.0))
            };
            for u in &mut unit_gain[w[0]..w[1]] {
                u[c] = g;
            }
        }
    }
    // Stops per eighth and group, kept only in runs of at least a beat.
    let mut stop_gain = vec![vec![1.0f32; step_count]; STOP_GROUPS.len()];
    if !tgt_features.beats.is_empty() {
        let target_step =
            |r: usize| (4 * mapping[unit_of(r)] + r % 4).min(tgt_features.beats.len() - 1);
        for (gi, group) in STOP_GROUPS.iter().enumerate() {
            let below = |r: usize, by: f64, floor: f64| {
                let level = group_db(&ref_step_levels[r], group);
                level < group_db(&ref_levels[unit_of(r)], group) - by && level < floor
            };
            let mut flags: Vec<bool> = (0..step_count).map(|r| below(r, 12.0, -18.0)).collect();
            // A single eighth that slips through inside a stop is bridged.
            for r in 1..step_count.saturating_sub(1) {
                if !flags[r] && flags[r - 1] && flags[r + 1] {
                    flags[r] = true;
                }
            }
            // A stop's edge eighths often hold the tail of the last hit; take them in when
            // they are clearly quieter too, so the stop starts on time.
            let flags: Vec<bool> = (0..step_count)
                .map(|r| {
                    let next_to_stop =
                        (r > 0 && flags[r - 1]) || (r + 1 < step_count && flags[r + 1]);
                    flags[r] || (next_to_stop && below(r, 6.0, -12.0))
                })
                .collect();
            let mut r = 0;
            while r < step_count {
                if !flags[r] {
                    r += 1;
                    continue;
                }
                let mut end = r;
                while end < step_count && flags[end] {
                    end += 1;
                }
                // An instrumental tells nothing about hats or snares: only a stop of the whole
                // mix is copied, plus a bass/808 drop that ends on a bar line.
                let copied = gi == 0 || (gi == 1 && end % 8 == 0);
                if copied && end - r >= 2 {
                    let diff = median_f64(
                        (r..end)
                            .map(|k| {
                                group_db(&ref_step_levels[k], group)
                                    - group_db(&tgt_step_levels[target_step(k)], group)
                            })
                            .collect(),
                    );
                    if diff < -6.0 {
                        let g = if diff < -30.0 {
                            0.0
                        } else {
                            10f64.powf(diff / 20.0) as f32
                        };
                        stop_gain[gi][r..end].fill(g);
                        plan.stops += 1;
                    }
                }
                r = end;
            }
        }
    }
    let ref_phase = reference.downbeat_phase as f64;
    for r in 0..step_count {
        let mut gain = unit_gain[unit_of(r)];
        // The whole band (both layers) follows the reference into the stop.
        for (group, stops) in STOP_GROUPS.iter().zip(&stop_gain) {
            for &c in group.iter() {
                gain[c] = gain[c].min(stops[r]);
            }
        }
        plan.layers.push(BarLayer {
            heard_start: time_at_beat(&ref_beats, ref_phase + 0.5 * r as f64)
                - plan.new_start_seconds,
            gain,
        });
    }
    plan.count_layer_changes();
    plan.sections = label_sections(&ref_features.bars);
    for s in &mut plan.sections {
        s.target_bar = Some(mapping[(2 * s.first_bar).min(n - 1)] / 2);
    }
    plan.arrangement_applied = true;
    plan.rhythm_applied = true;
    arrangement_timing(&mut plan, reference, ref_place);
    let clip_end = plan.new_start_seconds + plan.output_seconds;
    plan_pitch(
        &mut plan, reference, ref_place, target, &ref_beats, clip_end, options,
    );
    Ok(plan)
}

/// The whole arrangement job: features of both songs, [`plan_arrangement`], rendering with the
/// timing self-check, then (with `options.refine`) the level self-check. `reference_audio` is
/// the reference's analysed region, one slice per channel. Without `options.rhythm` this is
/// [`match_and_render`](super::render::match_and_render) at the clip start, and for a clip that
/// has no beat to cut along (speech) at the start of the reference.
///
/// # Errors
/// The [`PlanError`] of [`plan_arrangement`].
#[allow(clippy::too_many_arguments)]
pub fn match_arrangement(
    reference_audio: &[&[f32]],
    reference_rate: f64,
    reference: &Analysis,
    ref_place: &Placement,
    target: &[&[f32]],
    rate: f64,
    target_analysis: &Analysis,
    options: &MatchOptions,
) -> Result<MatchResult, PlanError> {
    uncancelled(match_arrangement_with(
        reference_audio,
        reference_rate,
        reference,
        ref_place,
        target,
        rate,
        target_analysis,
        options,
        &Hooks::default(),
    ))
}

/// [`match_arrangement`] telling its stages and stopping on a cancel ([`Hooks`]).
///
/// # Errors
/// [`MatchError::Plan`] with the error of [`plan_arrangement`]; [`MatchError::Cancelled`].
#[allow(clippy::too_many_arguments)]
pub fn match_arrangement_with(
    reference_audio: &[&[f32]],
    reference_rate: f64,
    reference: &Analysis,
    ref_place: &Placement,
    target: &[&[f32]],
    rate: f64,
    target_analysis: &Analysis,
    options: &MatchOptions,
    hooks: &Hooks<'_>,
) -> Result<MatchResult, MatchError> {
    if !options.rhythm {
        return match_and_render_with(
            reference,
            ref_place,
            target,
            rate,
            target_analysis,
            options,
            &Placement::default(),
            hooks,
        );
    }
    if !target_analysis.has_reliable_beats() {
        return match_and_render_with(
            reference,
            ref_place,
            target,
            rate,
            target_analysis,
            options,
            &Placement {
                start_seconds: ref_place.start_seconds,
                ..Placement::default()
            },
            hooks,
        );
    }
    hooks.begin(Stage::Separate)?;
    // The reference is only read here, so its features are built while the clip is separated.
    let (layers, ref_features) = std::thread::scope(|scope| {
        let reference_side = scope.spawn(|| {
            ArrangementFeatures::of_reference(reference_audio, reference_rate, reference)
        });
        let layers = separate(target, rate);
        hooks.report(Stage::Separate, 1.0);
        let begun = hooks.begin(Stage::Features);
        let ref_features = reference_side
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        begun.map(|()| (layers, ref_features))
    })?;
    let grid = target_grid(target_analysis, reference.tempo_bpm / ref_place.scale());
    let mono_all = mono_of(target);
    let mono_h = mix_down(&layers.harmonic);
    let mono_p = mix_down(&layers.percussive);
    let at = |unit: f64| {
        bar_features(
            target_analysis,
            &grid.beats,
            grid.phase,
            &mono_all,
            &mono_h,
            &mono_p,
            rate,
            unit,
        )
    };
    let tgt_features = ArrangementFeatures {
        halves: at(2.0),
        beats: at(0.5),
        ..ArrangementFeatures::default()
    };
    hooks.report(Stage::Features, 1.0);
    hooks.begin(Stage::Plan)?;
    let mut plan = plan_arrangement(
        reference,
        ref_place,
        &ref_features,
        target_analysis,
        &tgt_features,
        options,
    )?;
    hooks.report(Stage::Plan, 1.0);
    let mut player = Player::new(target, rate, target_analysis, Some(&layers));
    let mut audio = render_with_timing_check_with(
        &mut player,
        &mut plan,
        reference,
        ref_place,
        options.refine,
        hooks,
    )?;
    if plan.arrangement_applied && !ref_features.phrases.is_empty() && options.refine {
        level_check(
            &mut player,
            &mut plan,
            &mut audio,
            &ref_features.phrases,
            hooks,
        )?;
    }
    drop(player);
    hooks.begin(Stage::Level)?;
    level_result(
        &mut audio,
        rate,
        &mut plan,
        reference,
        ref_place,
        target_analysis,
        options,
    );
    hooks.report(Stage::Level, 1.0);
    Ok(MatchResult { plan, audio })
}

/// Level self-check: every layer of every 4-bar phrase of the result is measured against the
/// reference; layers more than 6 dB off are corrected and the plan rendered again (twice at
/// most). Phrases, like the levels themselves, so a correction never pumps.
fn level_check(
    player: &mut Player<'_>,
    plan: &mut MatchPlan,
    audio: &mut Vec<Vec<f32>>,
    phrases: &[BarFeature],
    hooks: &Hooks<'_>,
) -> Result<(), MatchError> {
    let rate = player.rate;
    let ref_levels = relative_levels(phrases);
    let per_unit = (16.0 / plan.layer_step_beats).round().max(1.0) as usize;
    let units = plan.layers.len().div_ceil(per_unit);
    let (mut out_levels, error) = measure_levels(plan, audio, rate, per_unit, units, &ref_levels);
    plan.level_error_before_db = error;
    plan.level_error_after_db = error;
    for pass in 0..2 {
        let mut changed = 0usize;
        for (i, (out, reference)) in out_levels.iter().zip(&ref_levels).enumerate().take(units) {
            let end = plan.layers.len().min(per_unit * (i + 1));
            for (c, (&o, &r)) in out[4..].iter().zip(&reference[4..]).enumerate() {
                let excess = o - r;
                // Pull down what is still too loud; give back what was over-cut.
                let factor = if excess > 6.0 {
                    10f32.powf(-(excess - 3.0) / 20.0)
                } else if excess < -6.0 {
                    10f32.powf((-excess - 3.0) / 20.0)
                } else {
                    1.0
                };
                for layer in &mut plan.layers[per_unit * i..end] {
                    let g = &mut layer.gain[c];
                    let next = if factor < 1.0 {
                        layer_floor(c).max(*g * factor)
                    } else if *g < 1.0 {
                        (*g * factor).min(1.0)
                    } else {
                        *g
                    };
                    if (next - *g).abs() > 0.01 {
                        *g = next;
                        changed += 1;
                    }
                }
            }
        }
        if changed == 0 {
            break;
        }
        let stage = Stage::LevelCheck { pass };
        hooks.begin(stage)?;
        *audio = player.play(plan, hooks, stage)?;
        let (levels, error) = measure_levels(plan, audio, rate, per_unit, units, &ref_levels);
        out_levels = levels;
        plan.level_error_after_db = error;
        plan.level_passes = pass + 1;
    }
    plan.count_layer_changes();
    Ok(())
}

/// Relative layer levels of the rendered result per `per_unit` layer steps, and the mean dB the
/// result is louder than the reference where either is audible.
fn measure_levels(
    plan: &MatchPlan,
    audio: &[Vec<f32>],
    rate: f64,
    per_unit: usize,
    units: usize,
    ref_levels: &[Levels],
) -> (Vec<Levels>, f64) {
    let mono = mix_down(audio);
    let parts = separate(&[mono.as_slice()], rate);
    let mut bars = vec![BarFeature::default(); units];
    for (layer, signal) in [&parts.harmonic[0], &parts.percussive[0]]
        .into_iter()
        .enumerate()
    {
        let bands = band_split(signal, rate);
        for (i, bar) in bars.iter_mut().enumerate() {
            let from = plan.layers[per_unit * i].heard_start;
            let to = plan
                .layers
                .get(per_unit * (i + 1))
                .map_or(from + 60.0 * 16.0 / plan.reference_bpm, |l| l.heard_start);
            for (band, values) in bands.iter().enumerate() {
                bar.layer_db[layer * 3 + band] = rms_db(values, rate, from, to);
            }
        }
    }
    let out = relative_levels(&bars);
    let (mut error, mut count) = (0.0f64, 0usize);
    for (o, r) in out.iter().zip(ref_levels) {
        for (&a, &b) in o[4..].iter().zip(&r[4..]) {
            if b > -40.0 || a > -40.0 {
                error += f64::from((a - b).max(0.0));
                count += 1;
            }
        }
    }
    (out, if count > 0 { error / count as f64 } else { 0.0 })
}

/// A hand edit of an arrangement plan: which clip unit plays on each reference unit, dropped
/// units, section bounds and layer levels. [`apply_edit`] turns it back into a plan.
#[derive(Debug, Clone, Default)]
pub struct PlanEdit {
    /// Reference unit → clip unit.
    pub mapping: Vec<usize>,
    /// `false`: the unit is dropped and plays nothing.
    pub kept: Vec<bool>,
    /// Song parts.
    pub sections: Vec<Section>,
    /// Layer levels.
    pub layers: Vec<BarLayer>,
}

impl PlanEdit {
    /// The plan is an arrangement with a unit mapping.
    pub fn editable(plan: &MatchPlan) -> bool {
        plan.arrangement_applied && !plan.unit_mapping.is_empty()
    }

    /// The edit that reproduces `plan`.
    pub fn of(plan: &MatchPlan) -> Self {
        let mut kept = vec![true; plan.unit_mapping.len()];
        for p in plan.pieces.iter().filter(|p| p.silent) {
            let end = (p.reference_unit + p.units).min(kept.len());
            if p.reference_unit < end {
                kept[p.reference_unit..end].fill(false);
            }
        }
        Self {
            mapping: plan.unit_mapping.clone(),
            kept,
            sections: plan.sections.clone(),
            layers: plan.layers.clone(),
        }
    }

    /// Number of reference units.
    pub fn units(&self) -> usize {
        self.mapping.len()
    }

    /// Moves units `[first, first + count)` so they start at unit `to`; the units in between
    /// close up behind them, so nothing is lost or repeated. `false` when nothing moved.
    pub fn move_units(&mut self, first: usize, count: usize, to: usize) -> bool {
        let n = self.units();
        if count == 0 || first + count > n || self.kept.len() != n {
            return false;
        }
        let to = to.min(n - count);
        if to == first {
            return false;
        }
        if to < first {
            self.mapping[to..first + count].rotate_right(count);
            self.kept[to..first + count].rotate_right(count);
        } else {
            self.mapping[first..to + count].rotate_left(count);
            self.kept[first..to + count].rotate_left(count);
        }
        true
    }

    /// Keeps or drops units `[first, first + count)`. `false` when nothing changed.
    pub fn set_kept(&mut self, first: usize, count: usize, keep: bool) -> bool {
        let end = (first + count).min(self.kept.len());
        let mut changed = false;
        for k in self.kept.iter_mut().take(end).skip(first) {
            if *k != keep {
                *k = keep;
                changed = true;
            }
        }
        changed
    }

    /// Moves the start of section `index` (and so the end of the one before it) to `bar`; both
    /// keep at least one bar. `false` when nothing moved.
    pub fn move_section_start(&mut self, index: usize, bar: usize) -> bool {
        if index == 0 || index >= self.sections.len() {
            return false;
        }
        let before_first = self.sections[index - 1].first_bar;
        let section = self.sections[index];
        let end = section.first_bar + section.bars;
        if end < before_first + 2 {
            return false;
        }
        let bar = bar.clamp(before_first + 1, end - 1);
        if bar == section.first_bar {
            return false;
        }
        self.sections[index - 1].bars = bar - before_first;
        self.sections[index].first_bar = bar;
        self.sections[index].bars = end - bar;
        true
    }

    /// Sets one layer's gain (clamped to 0..=1) over the layer steps `[from_step, to_step)`.
    /// `false` when nothing changed.
    pub fn set_layer_gain(
        &mut self,
        from_step: usize,
        to_step: usize,
        layer: usize,
        gain: f32,
    ) -> bool {
        if layer >= LAYERS {
            return false;
        }
        let gain = gain.clamp(0.0, 1.0);
        let end = to_step.min(self.layers.len());
        let mut changed = false;
        for l in self.layers.iter_mut().take(end).skip(from_step) {
            let g = &mut l.gain[layer];
            if (*g - gain).abs() > 1.0e-4 {
                *g = gain;
                changed = true;
            }
        }
        changed
    }

    /// Same audio: only section bounds may differ.
    pub fn sounds_like(&self, other: &Self) -> bool {
        self.mapping == other.mapping
            && self.kept == other.kept
            && self.layers.len() == other.layers.len()
            && self
                .layers
                .iter()
                .zip(&other.layers)
                .all(|(a, b)| a.gain == b.gain)
    }
}

impl PartialEq for PlanEdit {
    /// Same audio and the same section names and bounds.
    fn eq(&self, other: &Self) -> bool {
        self.sounds_like(other)
            && self.sections.len() == other.sections.len()
            && self
                .sections
                .iter()
                .zip(&other.sections)
                .all(|(a, b)| a.first_bar == b.first_bar && a.bars == b.bars && a.kind == b.kind)
    }
}

/// The plan for `edit` of the arrangement plan `base`. Pieces are laid again from the edited
/// mapping (the timing self-check runs again when the edit is rendered); hand-set levels replace
/// the plan's; with nothing changed `base` comes back as it is, so its rendered audio stays
/// valid. An edit that does not fit `base` returns `base` unchanged.
pub fn apply_edit(
    base: &MatchPlan,
    edit: &PlanEdit,
    reference: &Analysis,
    ref_place: &Placement,
    target: &Analysis,
    options: &MatchOptions,
) -> MatchPlan {
    let n = edit.units();
    if !PlanEdit::editable(base) || n != base.unit_mapping.len() || edit.kept.len() != n {
        return base.clone();
    }
    let original = PlanEdit::of(base);
    if *edit == original {
        return base.clone();
    }
    let mut plan = base.clone();
    if edit.mapping != original.mapping || edit.kept != original.kept {
        let scale = ref_place.scale();
        let ref_beats: Vec<f64> = reference
            .beats
            .iter()
            .map(|b| ref_place.start_seconds + b * scale)
            .collect();
        let grid = target_grid(target, plan.reference_bpm);
        plan.unit_mapping = edit.mapping.clone();
        lay_pieces(
            &mut plan,
            &edit.mapping,
            &edit.kept,
            reference,
            &ref_beats,
            target,
            &grid,
            options.groove_strength.clamp(0.0, 1.0),
        );
        arrangement_timing(&mut plan, reference, ref_place);
        plan.refine_passes = 0;
        plan.residual_hits = 0;
        plan.residual_before_ms = 0.0;
        plan.residual_after_ms = 0.0;
    }
    if !edit.sounds_like(&original) {
        // The levels are the user's now: the level self-check no longer applies.
        plan.layers.clone_from(&edit.layers);
        plan.level_passes = 0;
        plan.level_error_before_db = 0.0;
        plan.level_error_after_db = 0.0;
    }
    plan.sections.clone_from(&edit.sections);
    for s in &mut plan.sections {
        s.target_bar = Some(plan.unit_mapping[(2 * s.first_bar).min(n - 1)] / 2);
    }
    plan.count_layer_changes();
    plan
}

/// Renders an edited plan with the timing self-check; the layer levels are the user's and are
/// not corrected. Pass the clip's [`separate`] layers to avoid separating on every edit.
pub fn render_edited(
    target: &[&[f32]],
    rate: f64,
    target_analysis: &Analysis,
    plan: &mut MatchPlan,
    reference: &Analysis,
    ref_place: &Placement,
    layers: Option<&Layers>,
) -> Vec<Vec<f32>> {
    let rendered = render_edited_with(
        target,
        rate,
        target_analysis,
        plan,
        reference,
        ref_place,
        layers,
        &Hooks::default(),
    );
    uncancelled(rendered).unwrap_or_default()
}

/// [`render_edited`] telling its stages and stopping on a cancel ([`Hooks`]).
///
/// # Errors
/// [`MatchError::Cancelled`].
#[allow(clippy::too_many_arguments)]
pub fn render_edited_with(
    target: &[&[f32]],
    rate: f64,
    target_analysis: &Analysis,
    plan: &mut MatchPlan,
    reference: &Analysis,
    ref_place: &Placement,
    layers: Option<&Layers>,
    hooks: &Hooks<'_>,
) -> Result<Vec<Vec<f32>>, MatchError> {
    let mut audio = render_with_timing_check_with(
        &mut Player::new(target, rate, target_analysis, layers),
        plan,
        reference,
        ref_place,
        true,
        hooks,
    )?;
    // The loudness the automatic result got stays, whatever the edit; the peak ceiling holds.
    hooks.begin(Stage::Level)?;
    keep_level(&mut audio, rate, plan);
    hooks.report(Stage::Level, 1.0);
    Ok(audio)
}

#[cfg(test)]
mod tests {
    use super::super::analysis::analyse_mono;
    use super::super::analysis::tests::{RATE, add_hit, add_tone, hz};
    use super::super::timemap::TimeMap;
    use super::*;

    #[test]
    fn a_loop_put_end_to_end_has_no_hole_at_its_seam() {
        let at = |source: f64, heard: f64| Anchor::new(source, heard, false);
        // A loop of 2 s whose second round begins 12 ms after the cut: its first sample is the
        // first sound there, and the first round reaches it.
        let mut before = vec![at(0.0, 0.0), at(1.5, 1.5), at(1.97, 1.97), at(2.0, 2.0)];
        let after = [at(0.0, 2.004), at(1.5, 3.504)];
        let cut = close_cut(&mut before, &after, 1.992, 2.0);
        assert!((cut - 2.004).abs() < 1.0e-9, "cut at {cut}");
        let map = TimeMap::new(before);
        assert!((map.heard(2.0) - 2.006).abs() < 1.0e-9);
        assert!((map.heard(1.5) - 1.5).abs() < 1.0e-9);
        assert!((map.heard(1.75) - 1.753).abs() < 1.0e-9);
        // A real pause of 0.2 s between the rounds stays, and so does a cut inside the clip.
        let mut before = vec![at(0.0, 0.0), at(2.0, 2.0)];
        assert!((close_cut(&mut before, &[at(0.0, 2.2)], 2.19, 2.0) - 2.19).abs() < 1.0e-9);
        assert_eq!(before.len(), 2);
        let mut before = vec![at(0.0, 0.0), at(1.0, 1.0)];
        assert!((close_cut(&mut before, &[at(0.5, 0.6)], 0.79, 2.0) - 0.79).abs() < 1.0e-9);
        assert_eq!(before.len(), 2);
    }

    /// Legacy arrangement song: one triad per bar, kick/hat eighths from `drums_from`, and
    /// `insert_bars` bars of two other chords from `insert_at`.
    fn song(bars: usize, drums_from: usize, insert_at: usize, insert_bars: usize) -> Vec<f32> {
        const LOOP: [[i32; 3]; 4] = [[57, 60, 64], [53, 57, 60], [55, 59, 62], [52, 55, 59]];
        const OTHER: [[i32; 3]; 2] = [[61, 65, 68], [63, 66, 70]];
        let spb = 60.0 / 96.0;
        let lead = 0.02;
        let total = bars + insert_bars;
        let mut b = vec![0.0f32; (RATE * (lead + total as f64 * 4.0 * spb + 0.5)) as usize];
        let mut rng = 5u32;
        let mut loop_bar = 0;
        for bar in 0..total {
            let inserted = bar >= insert_at && bar < insert_at + insert_bars;
            let chord = if inserted {
                OTHER[bar - insert_at]
            } else {
                LOOP[loop_bar % 4]
            };
            let at = lead + bar as f64 * 4.0 * spb;
            for note in chord {
                add_tone(&mut b, at, 3.8 * spb, hz(note, 0.0), 0.1);
            }
            if bar >= drums_from {
                for eighth in 0..8 {
                    add_hit(
                        &mut b,
                        at + f64::from(eighth) * 0.5 * spb,
                        eighth % 4 == 0,
                        &mut rng,
                    );
                }
            }
            if !inserted {
                loop_bar += 1;
            }
        }
        b
    }

    fn rms_between(x: &[f32], from: f64, to: f64) -> f64 {
        let len = x.len() as i64;
        let a = ((from * RATE) as i64).clamp(0, len) as usize;
        let z = ((to * RATE) as i64).clamp(a as i64, len) as usize;
        if z <= a {
            return 0.0;
        }
        let sum: f64 = x[a..z].iter().map(|&v| f64::from(v) * f64::from(v)).sum();
        (sum / (z - a) as f64).sqrt()
    }

    #[test]
    fn plan_edit_operations() {
        let mut e = PlanEdit {
            mapping: (0..8).collect(),
            kept: vec![true; 8],
            sections: vec![
                Section {
                    kind: SectionKind::Intro,
                    first_bar: 0,
                    bars: 2,
                    target_bar: None,
                },
                Section {
                    kind: SectionKind::Verse,
                    first_bar: 2,
                    bars: 2,
                    target_bar: None,
                },
            ],
            layers: vec![BarLayer::default(); 4],
        };
        let original = e.clone();
        assert!(e.move_units(6, 2, 0));
        assert_eq!(e.mapping, [6, 7, 0, 1, 2, 3, 4, 5]);
        assert!(e.move_units(0, 2, 9)); // clamped to the end
        assert_eq!(e.mapping, original.mapping);
        assert!(!e.move_units(3, 0, 1) && !e.move_units(7, 2, 0));
        assert!(e.set_kept(6, 5, false) && !e.set_kept(6, 2, false));
        assert_eq!(e.kept.iter().filter(|k| !**k).count(), 2);
        assert!(e.set_kept(0, 8, true));
        assert!(e == original);
        assert!(e.move_section_start(1, 3) && e.sections[0].bars == 3 && e.sections[1].bars == 1);
        assert!(!e.move_section_start(1, 3) && !e.move_section_start(0, 1));
        assert!(e.sounds_like(&original) && e != original);
        assert!(e.set_layer_gain(1, 3, 5, -1.0) && !e.set_layer_gain(0, 4, 6, 0.0));
        assert!(e.layers[1].gain[5] == 0.0 && e.layers[3].gain[5] == 1.0);
        assert!(!e.sounds_like(&original));

        let mut plan = MatchPlan {
            layer_step_beats: 1.0,
            layers: e.layers.clone(),
            ..MatchPlan::default()
        };
        plan.layers.extend([BarLayer::default(); 4]);
        for l in &mut plan.layers[..4] {
            l.gain[3] = 0.0;
            l.gain[4] = 0.0;
            l.gain[5] = 0.0;
        }
        plan.count_layer_changes();
        assert_eq!(plan.muted_drum_bars, 1);
        assert_eq!(plan.layer_changes, 12);
        assert!(!PlanEdit::editable(&plan));
    }

    #[test]
    fn a_cut_that_goes_on_as_the_music_was_going_costs_nothing_and_a_chord_clash_costs_much() {
        let bar = |chroma: usize| {
            let mut f = BarFeature::default();
            f.chroma[chroma] = 1.0;
            f
        };
        // chords A A B B C C: unit 1 to unit 2 is the plain continuation; unit 0 to unit 4 lands
        // a C where an A went on, and what came before it (B) is not what came before there (A).
        let units = [bar(0), bar(0), bar(1), bar(1), bar(2), bar(2)];
        let levels = [[-10.0f32; 10]; 6];
        let seam = seam_costs(&units, &levels);
        let m = units.len();
        assert!(seam[m + 2] < 1.0e-6, "{}", seam[m + 2]);
        assert!(seam[4] > 0.5, "{}", seam[4]);
        assert!(seam[4] > seam[m + 2] + 0.4);
    }

    #[test]
    fn a_cut_moves_the_clips_bar_line_only_where_the_clip_has_an_odd_half_bar() {
        let unit = |db: f32, note: usize| {
            let mut f = BarFeature {
                loudness_db: db,
                percussive_db: db,
                harmonic_db: db,
                low_db: db,
                layer_db: [db; LAYERS],
                ..BarFeature::default()
            };
            f.chroma[note] = 1.0;
            f
        };
        // A clip of 78 bpm on a song of 156: its bar has four units of two song beats.
        let mapping = |song: &[BarFeature], clip: &[BarFeature]| {
            let read = |bpm: f64, beats: usize| Analysis {
                beats: (0..=beats).map(|k| k as f64 * 60.0 / bpm).collect(),
                tempo_bpm: bpm,
                tempo_confidence: 0.9,
                length_seconds: beats as f64 * 60.0 / bpm,
                ..Analysis::default()
            };
            let features = |halves: &[BarFeature]| ArrangementFeatures {
                halves: halves.to_vec(),
                ..ArrangementFeatures::default()
            };
            plan_arrangement(
                &read(156.0, 2 * song.len()),
                &Placement::default(),
                &features(song),
                &read(78.0, clip.len()),
                &features(clip),
                &MatchOptions::default(),
            )
            .expect("arrangement")
            .unit_mapping
        };
        // Two units of another chord, and what comes later is quieter: the clip's beginning is
        // played again. Going back a unit pair earlier would fit a little better, but leave the
        // clip in the middle of its bar.
        let mut clip = vec![unit(-10.0, 0); 8];
        clip.extend([unit(-10.0, 6); 2]);
        clip.extend([unit(-10.0, 0); 2]);
        clip.extend([unit(-12.0, 0); 16]);
        let played = mapping(&[unit(-10.0, 0); 14], &clip);
        assert!(
            played.windows(2).any(|w| w[1] != w[0] + 1),
            "the clip is cut: {played:?}"
        );
        assert!(
            played.windows(2).all(|w| w[1] % 4 == (w[0] + 1) % 4),
            "whole bars: {played:?}"
        );
        // The clip has half a bar that the song has not, and all its chords come late after it:
        // that half bar goes.
        let song: Vec<BarFeature> = [0, 4, 7, 2, 9, 5]
            .iter()
            .flat_map(|&note| [unit(-10.0, note); 4])
            .collect();
        let mut clip = song.clone();
        clip.splice(8..8, [unit(-10.0, 6); 2]);
        let expected: Vec<usize> = (0..8).chain(10..26).collect();
        assert_eq!(mapping(&song, &clip), expected);
    }

    #[test]
    fn a_louder_unit_after_a_quiet_one_is_a_seam_cost_even_on_one_chord() {
        let mut quiet = [-10.0f32; 10];
        let mut loud = quiet;
        for v in &mut quiet[4..] {
            *v = -40.0;
        }
        for v in &mut loud[4..] {
            *v = -4.0;
        }
        let mut f = BarFeature::default();
        f.chroma[0] = 1.0;
        let units = [f, f, f];
        let levels = [quiet, loud, loud];
        let seam = seam_costs(&units, &levels);
        // leaving the quiet unit 0 for the loud unit 2 vs leaving loud unit 1 for loud unit 2
        assert!(seam[2] > seam[3 + 2] + 0.05, "{} {}", seam[2], seam[5]);
    }

    #[test]
    fn levels_novelty_and_sections() {
        let bar = |loud: f32, drums: f32, chroma: usize| {
            let mut f = BarFeature {
                loudness_db: loud,
                percussive_db: drums,
                harmonic_db: -20.0,
                low_db: -20.0,
                hits: if drums > -60.0 { 8 } else { 0 },
                ..BarFeature::default()
            };
            f.chroma[chroma] = 1.0;
            f.layer_db = [-20.0, -20.0, -20.0, drums, drums, drums];
            f
        };
        // 4 quiet drumless bars, then 8 loud bars with drums, 4 again, then a quiet ending.
        let mut bars = vec![bar(-30.0, -90.0, 0); 4];
        bars.extend(vec![bar(-10.0, -12.0, 0); 8]);
        bars.extend(vec![bar(-30.0, -90.0, 0); 4]);
        let levels = relative_levels(&bars);
        assert!(levels[4][0].abs() < 1e-6 && (levels[0][0] + 20.0).abs() < 1e-6);
        assert!(levels[0][1] >= -60.0);
        assert!(bar_novelty(&bars[0], &bars[4], &levels[0], &levels[4]) > 1.0);
        assert!(bar_novelty(&bars[4], &bars[5], &levels[4], &levels[5]).abs() < 1e-6);
        let sections = label_sections(&bars);
        let kinds: Vec<SectionKind> = sections.iter().map(|s| s.kind).collect();
        assert_eq!(
            kinds,
            [SectionKind::Intro, SectionKind::Chorus, SectionKind::Outro],
            "{sections:?}"
        );
        assert_eq!(sections.iter().map(|s| s.bars).sum::<usize>(), 16);
        assert!(label_sections(&[]).is_empty());
        // A two-part song of equal level and drums (eight bars of one melody, eight of another)
        // is two sections, not one verse over everything.
        let mut two_part = vec![bar(-10.0, -12.0, 0); 8];
        two_part.extend(vec![bar(-10.0, -12.0, 7); 8]);
        let sections = label_sections(&two_part);
        assert_eq!(
            sections
                .iter()
                .map(|s| (s.first_bar, s.bars))
                .collect::<Vec<_>>(),
            [(0, 8), (8, 8)],
            "{sections:?}"
        );
        assert_ne!(sections[0].kind, sections[1].kind);
        assert!((rhythm_cosine(&[0.0; 16], &[0.0; 16]) - 1.0).abs() < 1e-12);
        assert!(layer_floor(1) > 0.0 && layer_floor(3) == 0.0);
    }

    /// The Smart Match studio's hooks: the stages come in order, each
    /// from 0 to 1; a run with hooks sounds the same as one without; a cancel stops the run
    /// within the stage it was set in; the plan of a run rendered again unedited sounds like
    /// the run (plan before render).
    #[test]
    fn match_hooks_tell_the_stages_in_order_and_a_cancel_stops_within_one() {
        use core::cell::RefCell;
        use core::sync::atomic::{AtomicBool, Ordering};
        let reference = song(8, 2, 99, 0);
        let target = song(8, 0, 4, 2);
        let ref_analysis = analyse_mono(&reference, RATE, 0.0);
        let tgt = analyse_mono(&target, RATE, ref_analysis.tempo_bpm);
        let place = Placement::default();
        let options = MatchOptions::default();
        let run = |options: &MatchOptions, hooks: &Hooks<'_>| {
            match_arrangement_with(
                &[reference.as_slice()],
                RATE,
                &ref_analysis,
                &place,
                &[target.as_slice()],
                RATE,
                &tgt,
                options,
                hooks,
            )
        };
        let plain = match_arrangement(
            &[reference.as_slice()],
            RATE,
            &ref_analysis,
            &place,
            &[target.as_slice()],
            RATE,
            &tgt,
            &options,
        )
        .expect("arrangement");

        let heard: RefCell<Vec<(Stage, f32)>> = RefCell::default();
        let on_stage = |stage: Stage, done: f32| heard.borrow_mut().push((stage, done));
        let hooks = Hooks {
            on_stage: Some(&on_stage),
            cancel: None,
        };
        let hooked = run(&options, &hooks).expect("arrangement");
        assert_eq!(hooked.audio, plain.audio, "hooks change nothing");
        let told = heard.take();
        let starts: Vec<Stage> = told
            .iter()
            .filter(|(_, done)| *done <= 0.0)
            .map(|(stage, _)| *stage)
            .collect();
        assert_eq!(
            starts.get(..4),
            Some(
                &[
                    Stage::Separate,
                    Stage::Features,
                    Stage::Plan,
                    Stage::Render { pass: 0 }
                ][..]
            ),
            "{starts:?}"
        );
        assert_eq!(starts.last(), Some(&Stage::Level), "{starts:?}");
        assert!(
            starts.len() >= 5 + hooked.plan.refine_passes.saturating_sub(1),
            "a stage per self-check pass: {starts:?}"
        );
        for stage in &starts {
            let done: Vec<f32> = told
                .iter()
                .filter(|(s, _)| s == stage)
                .map(|(_, d)| *d)
                .collect();
            assert!(
                done.windows(2).all(|w| w[0] <= w[1])
                    && done.iter().all(|d| (0.0..=1.0).contains(d)),
                "{stage:?}: {done:?}"
            );
            assert!(done.last().is_some_and(|&d| d >= 1.0), "{stage:?} ends");
        }
        let render_steps = told
            .iter()
            .filter(|(s, d)| *s == Stage::Render { pass: 0 } && *d > 0.0 && *d < 1.0)
            .count();
        assert!(render_steps > 0, "a render tells how far it is");

        // Without rhythm: the plain match's stages.
        let unrhythmic = MatchOptions {
            rhythm: false,
            ..options
        };
        run(&unrhythmic, &hooks).expect("plain match");
        let plain_starts: Vec<Stage> = heard
            .take()
            .iter()
            .filter(|(_, done)| *done <= 0.0)
            .map(|(stage, _)| *stage)
            .collect();
        assert_eq!(
            plain_starts.get(..3),
            Some(&[Stage::Separate, Stage::Plan, Stage::Render { pass: 0 }][..]),
            "{plain_starts:?}"
        );
        assert_eq!(plain_starts.last(), Some(&Stage::Level));

        // A cancel set while the first render runs: the run stops in that render.
        let cancel = AtomicBool::new(false);
        let seen: RefCell<Vec<Stage>> = RefCell::default();
        let stop_in_render = |stage: Stage, done: f32| {
            seen.borrow_mut().push(stage);
            if stage == (Stage::Render { pass: 0 }) && done > 0.0 {
                cancel.store(true, Ordering::Relaxed);
            }
        };
        let stopped = run(
            &options,
            &Hooks {
                on_stage: Some(&stop_in_render),
                cancel: Some(&cancel),
            },
        );
        assert_eq!(stopped.err(), Some(MatchError::Cancelled));
        let seen = seen.take();
        assert!(
            seen.iter().all(|s| matches!(
                s,
                Stage::Separate | Stage::Features | Stage::Plan | Stage::Render { pass: 0 }
            )),
            "nothing after the stage it was stopped in: {seen:?}"
        );
        assert!(seen.len() < told.len(), "it stopped before the end");
        // Set before the run: nothing starts.
        let early = AtomicBool::new(true);
        let none = Hooks {
            on_stage: Some(&on_stage),
            cancel: Some(&early),
        };
        assert_eq!(run(&options, &none).err(), Some(MatchError::Cancelled));
        assert!(heard.take().is_empty());

        // Plan before render: the run's plan, taken back unedited and rendered on its own,
        // has the run's length and loudness (the level self-check's layer gains are in the
        // plan; the edit keeps the run's loudness). It is not the same waveform: the render
        // runs the timing self-check again, which can still move pieces of a corrected plan.
        let mut again = apply_edit(
            &hooked.plan,
            &PlanEdit::of(&hooked.plan),
            &ref_analysis,
            &place,
            &tgt,
            &options,
        );
        let layers = separate(&[target.as_slice()], RATE);
        let audio = render_edited(
            &[target.as_slice()],
            RATE,
            &tgt,
            &mut again,
            &ref_analysis,
            &place,
            Some(&layers),
        );
        let rms = |x: &[f32]| (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt();
        assert_eq!(audio[0].len(), hooked.audio[0].len(), "same length");
        let level_db = 20.0 * (rms(&audio[0]) / rms(&hooked.audio[0]).max(1.0e-9)).log10();
        let difference: Vec<f32> = audio[0]
            .iter()
            .zip(&hooked.audio[0])
            .map(|(a, b)| a - b)
            .collect();
        let ratio = rms(&difference) / rms(&hooked.audio[0]).max(1.0e-9);
        eprintln!("plan before render: level {level_db:+.2} dB, waveform difference {ratio:.4}");
        assert!(level_db.abs() < 1.0, "loudness kept: {level_db:+.2} dB");

        // An edited plan (one unit dropped) renders, with the hooks, to audio.
        let mut edit = PlanEdit::of(&hooked.plan);
        if let Some(k) = edit.kept.iter().rposition(|&k| k) {
            edit.kept[k] = false;
        }
        let mut edited = apply_edit(&hooked.plan, &edit, &ref_analysis, &place, &tgt, &options);
        assert_ne!(edited, hooked.plan, "the edit changed the plan");
        let rendered = render_edited_with(
            &[target.as_slice()],
            RATE,
            &tgt,
            &mut edited,
            &ref_analysis,
            &place,
            Some(&layers),
            &hooks,
        )
        .expect("edited render");
        assert!(rms(&rendered[0]) > 0.0);
        assert!(heard.take().iter().any(|(s, _)| *s == Stage::Level));
    }

    #[test]
    fn legacy_arrangement_and_edits_regression() {
        // The reference opens with two drumless bars; the clip has drums from bar one and two
        // extra bars in another key the reference lacks.
        let reference = song(8, 2, 99, 0);
        let target = song(8, 0, 4, 2);
        let ref_analysis = analyse_mono(&reference, RATE, 0.0);
        let tgt = analyse_mono(&target, RATE, ref_analysis.tempo_bpm);
        let place = Placement::default();
        let options = MatchOptions::default();
        let result = match_arrangement(
            &[reference.as_slice()],
            RATE,
            &ref_analysis,
            &place,
            &[target.as_slice()],
            RATE,
            &tgt,
            &options,
        )
        .expect("arrangement");
        let plan = &result.plan;
        assert!(plan.arrangement_applied);
        assert!(
            result.audio[0].len().abs_diff(reference.len()) <= 1,
            "length {} vs {}",
            result.audio[0].len(),
            reference.len()
        );
        // Pieces count units of unit_beats; compare in bars.
        let unit_bars = plan.unit_beats / 4.0;
        let skips_insert = !plan.pieces.is_empty()
            && plan.pieces.iter().all(|p| {
                (p.target_unit + p.units) as f64 * unit_bars <= 4.0
                    || p.target_unit as f64 * unit_bars >= 6.0
            });
        let pieces: Vec<String> = plan
            .pieces
            .iter()
            .map(|p| {
                format!(
                    "{}<-{}x{}",
                    p.reference_unit + 1,
                    p.target_unit + 1,
                    p.units
                )
            })
            .collect();
        assert!(skips_insert, "the extra section is cut: {pieces:?}");
        // Layer entries are layer_step_beats long: bars 1-2 are the intro, bar 4 has drums.
        let step_at = |beat: f64| (beat / plan.layer_step_beats) as usize;
        assert!(
            plan.layers.len() > step_at(14.0)
                && plan.layers[step_at(0.0)].gain[5] < 0.5
                && plan.layers[step_at(5.0)].gain[5] < 0.5
                && plan.layers[step_at(14.0)].gain[5] > 0.9,
            "drums held back in the drumless intro, kept after it"
        );
        assert!(
            plan.residual_after_ms < 1.5,
            "self-check residual {} ms",
            plan.residual_after_ms
        );

        // Hand edits: an unchanged edit gives the plan back.
        let original = PlanEdit::of(plan);
        assert!(
            PlanEdit::editable(plan)
                && original.units() == plan.unit_mapping.len()
                && plan.unit_heard.len() == plan.unit_mapping.len() + 1
                && plan.pieces.len() >= 2
        );
        let same = apply_edit(plan, &original, &ref_analysis, &place, &tgt, &options);
        assert!(
            same.pieces.len() == plan.pieces.len()
                && same.refine_passes == plan.refine_passes
                && same.pieces[same.pieces.len() - 1].anchors.len()
                    == plan.pieces[plan.pieces.len() - 1].anchors.len()
        );
        // Move the last piece to the start: the units in between close up.
        let last = plan.pieces[plan.pieces.len() - 1].clone();
        let mut moved = original.clone();
        assert!(moved.move_units(last.reference_unit, last.units, 0));
        let rotated = (0..last.units)
            .all(|u| moved.mapping[u] == plan.unit_mapping[last.reference_unit + u])
            && (0..last.reference_unit)
                .all(|u| moved.mapping[last.units + u] == plan.unit_mapping[u]);
        assert!(rotated, "the moved piece plays first, the rest follows");
        let moved_plan = apply_edit(plan, &moved, &ref_analysis, &place, &tgt, &options);
        let back = &moved_plan.pieces[moved_plan.pieces.len() - 1];
        assert!(
            moved_plan.pieces[0].target_unit == last.target_unit
                && moved_plan.pieces[0].heard_from == 0.0
                && (back.heard_to - plan.output_seconds).abs() < 1e-9
                && moved_plan.unit_mapping == moved.mapping,
            "pieces are laid again from the edited mapping"
        );

        // Drop the (new) last piece: it renders silent.
        let mut dropped = moved.clone();
        assert!(dropped.set_kept(back.reference_unit, back.units, false));
        let mut edited = apply_edit(plan, &dropped, &ref_analysis, &place, &tgt, &options);
        let tail_from = edited.pieces[edited.pieces.len() - 1].heard_from;
        assert!(edited.pieces[edited.pieces.len() - 1].silent && !edited.pieces[0].silent);
        let layers = separate(&[target.as_slice()], RATE);
        let audio = render_edited(
            &[target.as_slice()],
            RATE,
            &tgt,
            &mut edited,
            &ref_analysis,
            &place,
            Some(&layers),
        );
        assert!(audio[0].len().abs_diff(reference.len()) <= 1);
        let whole = rms_between(&audio[0], 0.0, tail_from);
        let gap = rms_between(&audio[0], tail_from + 0.15, edited.output_seconds - 0.05);
        assert!(
            whole > 1.0e-3 && gap < whole * 0.01,
            "the dropped piece plays nothing ({gap} vs {whole})"
        );
        assert!(
            edited.refine_passes > 0 && edited.residual_after_ms < 3.0,
            "the moved arrangement still sits on the reference hits ({} ms)",
            edited.residual_after_ms
        );

        // Hold back the low band (808/bass + kick) for one bar by hand.
        let mut levels = original.clone();
        let per_bar = (4.0 / plan.layer_step_beats).round() as usize;
        let bar = 4;
        assert!(
            levels.set_layer_gain(bar * per_bar, (bar + 1) * per_bar, 0, 0.0)
                && levels.set_layer_gain(bar * per_bar, (bar + 1) * per_bar, 3, 0.0)
        );
        let mut level_plan = apply_edit(plan, &levels, &ref_analysis, &place, &tgt, &options);
        let quiet = render_edited(
            &[target.as_slice()],
            RATE,
            &tgt,
            &mut level_plan,
            &ref_analysis,
            &place,
            Some(&layers),
        );
        let from = plan.layers[bar * per_bar].heard_start + 0.3;
        let to = plan.layers[(bar + 1) * per_bar].heard_start - 0.1;
        let low_of = |x: &[f32]| {
            let [low, ..] = band_split(x, RATE);
            rms_between(&low, from, to)
        };
        let (before, after) = (low_of(&result.audio[0][..]), low_of(&quiet[0][..]));
        assert!(
            level_plan.layers[bar * per_bar].gain[0] == 0.0 && after < before * 0.35,
            "a bar's low band held back by hand ({after} vs {before})"
        );

        // Section bounds: one bar later (or earlier), both keep a bar, audio unaffected.
        if plan.sections.len() >= 2 {
            let mut bounds = original.clone();
            let start = plan.sections[1].first_bar;
            let moves = bounds.move_section_start(1, start + 1)
                || bounds.move_section_start(1, start.saturating_sub(1));
            assert!(
                moves
                    && bounds.sections[0].bars + bounds.sections[1].bars
                        == plan.sections[0].bars + plan.sections[1].bars
                    && bounds.sounds_like(&original)
                    && bounds != original,
                "a section boundary moves by a bar without touching the audio"
            );
        }
    }
}
