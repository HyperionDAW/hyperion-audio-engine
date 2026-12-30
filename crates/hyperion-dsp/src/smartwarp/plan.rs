//! SmartWarp match planning: where every target hit should be heard so the clip follows the
//! reference beat and groove, and how far to transpose it so its harmony and concert pitch
//! agree with the reference.
//!
//! Rhythm: the target's beat grid is folded to the reference tempo octave (×0.5, ×1 or ×2),
//! its downbeat is laid on the nearest reference downbeat, and every onset, every beat
//! without an onset and both clip edges become [`Anchor`]s. Onsets on (or near) a 16th take
//! the reference groove for that 16th; hits between 16ths keep their own place and only move
//! with the groove around them. Anchors that would fold time (spacing below 4 ms or a local
//! rate outside 0.2–5) are dropped or replace their neighbour.
//!
//! Pitch: all 12 transpositions (-6..=5 semitones) are compared: how well the scales of the two
//! clips agree (80 %) and the chroma heard together per reference beat (20 %), with a small
//! penalty per semitone; the tuning difference is added when both clips have a measured
//! tuning. Below 2 cents in total nothing is applied.
//!
//! Arrangement mode (re-cutting the clip half bar by half bar into the reference form) and its
//! hand edits live in [`super::arrange`]; their plans use the same [`MatchPlan`].

use super::analysis::{Analysis, beat_at_time, time_at_beat};
use super::grid::{bend, straighten, swing};
use super::pitch::{
    Chord, Chroma, best_chord, chroma_cosine, foreign_notes, rotate_chroma, scale_fit,
    scale_likeness,
};
use super::timemap::{Anchor, TimeMap};

/// Where a clip sits on the timeline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    /// Timeline position of the clip's first sample, seconds.
    pub start_seconds: f64,
    /// Timeline seconds per source second (1 = unstretched).
    pub heard_per_source: f64,
    /// Transposition already applied to the clip, cents.
    pub pitch_cents: f64,
}

impl Default for Placement {
    fn default() -> Self {
        Self {
            start_seconds: 0.0,
            heard_per_source: 1.0,
            pitch_cents: 0.0,
        }
    }
}

impl Placement {
    /// Placement at `start_seconds`, unstretched and untransposed.
    pub fn at(start_seconds: f64) -> Self {
        Self {
            start_seconds,
            ..Self::default()
        }
    }

    pub(crate) fn scale(&self) -> f64 {
        if self.heard_per_source > 0.0 {
            self.heard_per_source
        } else {
            1.0
        }
    }
}

/// What [`plan_match`] should match.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MatchOptions {
    /// Re-time the clip onto the reference beat and groove.
    pub rhythm: bool,
    /// Transpose the clip to the reference harmony and tuning.
    pub pitch: bool,
    /// 0 keeps the clip's own micro-timing on the beat grid, 1 takes the reference groove.
    pub groove_strength: f64,
    /// Transpose even drum-like (unpitched) material.
    pub pitch_unpitched: bool,
    /// After rendering, re-measure the result and pull each hit onto the reference hit.
    pub refine: bool,
    /// Move the result to the reference's loudness ([`super::level`]); the peak ceiling holds
    /// either way. Off by default: 1.x leaves the clip at its own level.
    pub level: bool,
    /// Louder (+) or quieter (-) than the reference by this many dB, on top of the piece's
    /// role offset.
    pub level_offset_db: f64,
    /// The user's own shift in semitones (-6..=6): used instead of the fit, for any piece, drums
    /// and unpitched ones included. `None` lets the fit choose.
    pub pitch_manual: Option<i32>,
}

impl Default for MatchOptions {
    fn default() -> Self {
        Self {
            rhythm: true,
            pitch: true,
            groove_strength: 1.0,
            pitch_unpitched: false,
            refine: true,
            level: false,
            level_offset_db: 0.0,
            pitch_manual: None,
        }
    }
}

/// Percussive share from which an unpitched clip is called drums.
const DRUMS_SHARE: f32 = 0.45;

/// Number of level layers per bar: harmonic low/mid/high, percussive low/mid/high.
pub const LAYERS: usize = 6;

/// Consecutive clip material laid onto the output: anchors map clip source seconds to heard
/// seconds from the plan start; the piece owns `[heard_from, heard_to)` and cross-fades at
/// both ends.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Piece {
    /// Source → heard anchors of this piece.
    pub anchors: Vec<Anchor>,
    /// Heard start, seconds from the plan start.
    pub heard_from: f64,
    /// Heard end, seconds from the plan start.
    pub heard_to: f64,
    /// Dropped by hand: plays nothing, its neighbours fade into silence.
    pub silent: bool,
    /// First reference unit the piece plays on (arrangement; units of `unit_beats`).
    pub reference_unit: usize,
    /// First clip unit it plays.
    pub target_unit: usize,
    /// Length in units.
    pub units: usize,
}

/// Layer levels from `heard_start` on (1 = as the clip plays it), one gain per [`LAYERS`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BarLayer {
    /// Heard start, seconds from the plan start.
    pub heard_start: f64,
    /// Gain per layer.
    pub gain: [f32; LAYERS],
}

impl Default for BarLayer {
    fn default() -> Self {
        Self {
            heard_start: 0.0,
            gain: [1.0; LAYERS],
        }
    }
}

impl BarLayer {
    /// Any layer below unity.
    pub fn changed(&self) -> bool {
        self.gain.iter().any(|&g| g < 0.999)
    }
}

/// Why the pitch was left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PitchSkip {
    /// Pitch was matched (or pitch matching was off).
    #[default]
    None,
    /// The reference has no stable pitch (drums only?).
    ReferenceUnpitched,
    /// The clip is unpitched (no stable pitch to match).
    ClipUnpitched,
    /// The clip is drums: a kit is never transposed.
    Drums,
    /// Already within 2 cents of the reference.
    AlreadyInTune,
}

/// What the Pitch card of the studio and the pitch line of the report say: one text for both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PitchCard {
    /// The headline: the shift ("-2 st +3.0 c") or "kept".
    pub value: String,
    /// Two lines: the keys read (and whether it is a guess), then what was decided and the fit.
    pub detail: String,
}

impl MatchPlan {
    /// The Pitch card; `None` when pitch was not asked for.
    #[must_use]
    pub fn pitch_card(&self) -> Option<PitchCard> {
        let kept = |why: &str| {
            Some(PitchCard {
                value: "kept".to_owned(),
                detail: why.to_owned(),
            })
        };
        match self.pitch_skip {
            PitchSkip::Drums => return kept("drums are not transposed"),
            PitchSkip::ReferenceUnpitched => return kept("the bed has no stable pitch"),
            PitchSkip::ClipUnpitched => return kept("this piece has no stable pitch"),
            PitchSkip::AlreadyInTune | PitchSkip::None => {}
        }
        if !self.pitch_applied && self.pitch_skip == PitchSkip::None {
            return None;
        }
        let name = |k: &str| if k.is_empty() { "no key" } else { k }.to_owned();
        let keys = format!(
            "{} -> {}{}",
            name(&self.target_key),
            name(&self.reference_key),
            if self.key_weak { " (a guess)" } else { "" }
        );
        let fit = |shift: i32| {
            usize::try_from(shift + 6)
                .ok()
                .and_then(|i| self.pitch_fit.get(i))
                .copied()
                .unwrap_or(0.0)
        };
        let differ = !self.target_key.is_empty()
            && !self.reference_key.is_empty()
            && self.target_key != self.reference_key;
        let decision = if self.pitch_manual {
            format!(
                "shift {:+} st set by you, fit {:.2} -> {:.2}",
                self.pitch_shift,
                fit(0),
                fit(self.pitch_shift)
            )
        } else if self.pitch_shift != 0 {
            format!(
                "fit {:.2} -> {:.2}, chords {:.0} % -> {:.0} %",
                fit(0),
                fit(self.pitch_shift),
                self.harmony_before * 100.0,
                self.harmony_after * 100.0
            )
        } else if differ {
            format!("kept: no shift fits better (fit {:.2})", fit(0))
        } else {
            format!(
                "chords {:.0} % -> {:.0} %",
                self.harmony_before * 100.0,
                self.harmony_after * 100.0
            )
        };
        let sign = |v: f64| {
            if v >= 0.0 {
                format!("+{v:.1}")
            } else {
                format!("{v:.1}")
            }
        };
        Some(PitchCard {
            value: format!("{:+} st {} c", self.semitones, sign(self.cents)),
            detail: format!("{keys}\n{decision}"),
        })
    }
}

/// Chords of one reference bar: the reference, the clip before and after transposition.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ChordRow {
    /// Reference bar index (from the reference downbeat).
    pub bar: i32,
    /// Reference chord.
    pub reference: Chord,
    /// Clip chord before transposition.
    pub before: Chord,
    /// Clip chord after transposition.
    pub after: Chord,
}

/// Song part of a [`Section`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SectionKind {
    /// Quiet or drumless opening.
    Intro,
    /// Default part.
    #[default]
    Verse,
    /// Loudest repeating part.
    Chorus,
    /// One-off part in the second half.
    Bridge,
    /// Part without drums.
    Break,
    /// Quiet or drumless ending.
    Outro,
}

impl SectionKind {
    /// English display name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Intro => "Intro",
            Self::Verse => "Verse",
            Self::Chorus => "Chorus",
            Self::Bridge => "Bridge",
            Self::Break => "Break",
            Self::Outro => "Outro",
        }
    }
}

/// A labelled run of reference bars (4 beats each, from the reference downbeat).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Section {
    /// Part name.
    pub kind: SectionKind,
    /// First reference bar.
    pub first_bar: usize,
    /// Length in bars.
    pub bars: usize,
    /// Clip bar laid on the first bar (arrangement plans only).
    pub target_bar: Option<usize>,
}

/// Result of [`plan_match`].
#[derive(Debug, Clone, PartialEq)]
pub struct MatchPlan {
    /// Source seconds (from the clip start) → heard seconds (from `new_start_seconds`).
    pub anchors: Vec<Anchor>,
    /// Several pieces (arrangement); empty = one piece from `anchors`.
    pub pieces: Vec<Piece>,
    /// Layer levels over the output (arrangement); empty = all at unity.
    pub layers: Vec<BarLayer>,
    /// Timeline position of the matched clip, seconds.
    pub new_start_seconds: f64,
    /// > 0: the result has exactly this length, seconds.
    pub output_seconds: f64,
    /// Self-check: mean rendered-hit error against the reference before correction, ms.
    pub residual_before_ms: f64,
    /// Self-check: the same after the last pass, ms.
    pub residual_after_ms: f64,
    /// Self-check: rendered hits measured in the last pass.
    pub residual_hits: usize,
    /// Self-check passes that measured something.
    pub refine_passes: usize,
    /// Octave folding: target beats per reference beat (0.5, 1 or 2).
    pub tempo_factor: f64,
    /// Reference tempo on the timeline, BPM.
    pub reference_bpm: f64,
    /// Clip tempo, BPM.
    pub target_bpm: f64,
    /// The clip has a beat of its own. Without one it keeps its speed and only starts on a
    /// downbeat of the reference.
    pub clip_has_beat: bool,
    /// How clearly the clip counts in three ([`Analysis::threes`]).
    pub clip_threes: Option<f64>,
    /// How clearly the reference counts in three.
    pub reference_threes: Option<f64>,
    /// Mean distance of matched clip hits to the nearest reference hit before matching, ms.
    pub timing_error_before_ms: f64,
    /// The same after matching, ms.
    pub timing_error_after_ms: f64,
    /// Clip hits that land within 1/8 beat of a reference hit after matching.
    pub matched_hits: usize,
    /// Rhythm was matched.
    pub rhythm_applied: bool,
    /// A transposition is applied.
    pub pitch_applied: bool,
    /// The reference's key as found, such as `"A minor"` (empty: none).
    pub reference_key: String,
    /// The clip's key as found (empty: none).
    pub target_key: String,
    /// One of the two keys is a guess ([`Analysis::key_is_weak`]); the shift is offered anyway.
    pub key_weak: bool,
    /// Why pitch was not applied.
    pub pitch_skip: PitchSkip,
    /// The shift the fit chose, whole semitones (before tuning and the placement's own pitch).
    pub pitch_shift: i32,
    /// `pitch_shift` was set by the user, not chosen by the fit.
    pub pitch_manual: bool,
    /// Whole semitones of `total_cents`.
    pub semitones: i32,
    /// Fine part of `total_cents` (-50..50).
    pub cents: f64,
    /// Transposition the renderer applies, cents.
    pub total_cents: f64,
    /// Reference tuning, cents.
    pub tuning_reference: f64,
    /// Clip tuning, cents.
    pub tuning_target: f64,
    /// How well the clip fits the reference at every shift from -6 to +5 semitones (index
    /// `shift + 6`; the score the shift is chosen by).
    pub pitch_fit: [f64; 12],
    /// The share of the clip's notes that the reference hardly plays, at `pitch_shift` (0 = it
    /// plays them all); `None` when one of them has no scale.
    pub foreign_notes: Option<f64>,
    /// Aligned chord agreement before transposition (0..=1).
    pub harmony_before: f64,
    /// Aligned chord agreement after transposition (0..=1).
    pub harmony_after: f64,
    /// Per-bar chord rows over the matched clip.
    pub chords: Vec<ChordRow>,
    /// The clip was re-cut into the reference form ([`super::arrange`]).
    pub arrangement_applied: bool,
    /// Reference song parts (arrangement).
    pub sections: Vec<Section>,
    /// Reference bars (arrangement).
    pub reference_bars: usize,
    /// Clip bars (arrangement).
    pub target_bars: usize,
    /// Cuts between pieces.
    pub edits: usize,
    /// Reference bars with all drum layers below half level.
    pub muted_drum_bars: usize,
    /// Reference bars with the harmonic mids below half level.
    pub muted_music_bars: usize,
    /// Reference bars with the harmonic lows (bass, 808) below half level.
    pub muted_bass_bars: usize,
    /// Layer entries below unity.
    pub layer_changes: usize,
    /// Stops copied from the reference.
    pub stops: usize,
    /// Beats per piece unit ([`Piece`] units count these).
    pub unit_beats: f64,
    /// Beats per [`BarLayer`] entry.
    pub layer_step_beats: f64,
    /// Reference unit → clip unit.
    pub unit_mapping: Vec<usize>,
    /// Heard start of every reference unit, plus the end.
    pub unit_heard: Vec<f64>,
    /// Level self-check passes that re-rendered.
    pub level_passes: usize,
    /// Mean dB a layer is louder than in the reference, per phrase, before the level check.
    pub level_error_before_db: f64,
    /// The same after the last level pass.
    pub level_error_after_db: f64,
    /// Gain the level step applied to the whole result, dB.
    pub level_gain_db: f64,
    /// Reference loudness over the stretch the result covers, dB (gated mean square).
    pub level_reference_db: f64,
    /// Result loudness before the level step, dB.
    pub level_result_db: f64,
    /// The peak limiter's depth ([`level::MAX_LIMIT_DB`](super::level::MAX_LIMIT_DB)) stopped the
    /// result from reaching the reference loudness.
    pub level_limited: bool,
    /// Deepest gain reduction the peak limiter took, dB (0 = it did not act).
    pub level_limiter_db: f64,
}

impl Default for MatchPlan {
    fn default() -> Self {
        Self {
            anchors: Vec::new(),
            pieces: Vec::new(),
            layers: Vec::new(),
            new_start_seconds: 0.0,
            output_seconds: 0.0,
            residual_before_ms: 0.0,
            residual_after_ms: 0.0,
            residual_hits: 0,
            refine_passes: 0,
            tempo_factor: 1.0,
            reference_bpm: 0.0,
            target_bpm: 0.0,
            clip_has_beat: false,
            clip_threes: None,
            reference_threes: None,
            timing_error_before_ms: 0.0,
            timing_error_after_ms: 0.0,
            matched_hits: 0,
            rhythm_applied: false,
            pitch_applied: false,
            reference_key: String::new(),
            target_key: String::new(),
            key_weak: false,
            pitch_skip: PitchSkip::None,
            pitch_shift: 0,
            pitch_manual: false,
            semitones: 0,
            cents: 0.0,
            total_cents: 0.0,
            tuning_reference: 0.0,
            tuning_target: 0.0,
            pitch_fit: [0.0; 12],
            foreign_notes: None,
            harmony_before: 0.0,
            harmony_after: 0.0,
            chords: Vec::new(),
            arrangement_applied: false,
            sections: Vec::new(),
            reference_bars: 0,
            target_bars: 0,
            edits: 0,
            muted_drum_bars: 0,
            muted_music_bars: 0,
            muted_bass_bars: 0,
            layer_changes: 0,
            stops: 0,
            unit_beats: 4.0,
            layer_step_beats: 1.0,
            unit_mapping: Vec::new(),
            unit_heard: Vec::new(),
            level_passes: 0,
            level_error_before_db: 0.0,
            level_error_after_db: 0.0,
            level_gain_db: 0.0,
            level_reference_db: -200.0,
            level_result_db: -200.0,
            level_limited: false,
            level_limiter_db: 0.0,
        }
    }
}

/// Why a clip may not go with the reference, however well it is fitted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Misfit {
    /// The clip has no beat that could be laid on the reference's.
    NoBeat,
    /// One of them counts in three and the other in four, so their bars never line up.
    Count {
        /// It is the clip that counts in three.
        clip_in_three: bool,
    },
    /// The clip has to play this many times as fast as it was recorded.
    Speed(f64),
    /// The clip has notes that the reference does not play, at every shift.
    Notes,
}

impl core::fmt::Display for Misfit {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match *self {
            Self::NoBeat => f.write_str("The clip has no steady beat: it keeps its own speed"),
            Self::Count { clip_in_three } => f.write_str(if clip_in_three {
                "The clip is in 3/4, the reference in 4/4"
            } else {
                "The clip is in 4/4, the reference in 3/4"
            }),
            Self::Speed(speed) => write!(
                f,
                "The clip plays {:.0} % {} than recorded",
                (speed - 1.0).abs() * 100.0,
                if speed > 1.0 { "faster" } else { "slower" }
            ),
            Self::Notes => f.write_str("Some notes of the clip do not fit the reference"),
        }
    }
}

/// A clip that plays at most this much slower or faster than recorded still sounds like itself.
const USUAL_SPEED: core::ops::RangeInclusive<f64> = 0.80..=1.25;
/// From here on [`Analysis::threes`] speaks for music that counts in three: 37 pieces in 3/4 have
/// 0.45 and more, 583 others 0.10 at most.
const IN_THREE: f64 = 0.25;
/// Below this a reference is not taken for one in 3/4 when the clip is: its bars have four beats
/// here.
const NOT_IN_THREE: f64 = 0.1;
/// Below this a clip counts in four. A kick on every beat, near 0, goes with a waltz as well.
const IN_FOUR: f64 = -0.15;
/// With a larger share of foreign notes, notes of the clip rub against the reference in two of
/// three pairs (of 3,540 with known notes; 3 % of all pairs are above it).
const FOREIGN_NOTES: f64 = 0.19;

impl MatchPlan {
    /// The plan's source → heard map.
    pub fn time_map(&self) -> TimeMap {
        TimeMap::new(self.anchors.clone())
    }

    /// How many times as fast as recorded the clip plays to keep the reference's tempo.
    pub fn speed(&self) -> f64 {
        let clip = self.target_bpm * self.tempo_factor;
        if self.rhythm_applied && self.clip_has_beat && clip > 0.0 {
            self.reference_bpm / clip
        } else {
            1.0
        }
    }

    /// What may keep the two clips from going together, the weightiest first.
    pub fn misfits(&self) -> Vec<Misfit> {
        let mut found = Vec::new();
        if self.rhythm_applied && !self.clip_has_beat {
            found.push(Misfit::NoBeat);
        } else if self.rhythm_applied {
            // Where one of them does not say how it counts, there is nothing to warn of.
            if let (Some(clip), Some(reference)) = (self.clip_threes, self.reference_threes) {
                let clip_in_three = clip >= IN_THREE && reference < NOT_IN_THREE;
                if clip_in_three || (reference >= IN_THREE && clip < IN_FOUR) {
                    found.push(Misfit::Count { clip_in_three });
                }
            }
        }
        let speed = self.speed();
        if !USUAL_SPEED.contains(&speed) {
            found.push(Misfit::Speed(speed));
        }
        // A shift set by hand is the user's own choice.
        if !self.pitch_manual && self.foreign_notes.unwrap_or(0.0) > FOREIGN_NOTES {
            found.push(Misfit::Notes);
        }
        found
    }

    /// Recounts `layer_changes` and the muted bars: per reference bar (4 beats) a layer counts
    /// as held back when its mean gain is below one half.
    pub fn count_layer_changes(&mut self) {
        self.layer_changes = self
            .layers
            .iter()
            .flat_map(|l| l.gain)
            .filter(|&g| g < 0.999)
            .count();
        self.muted_drum_bars = 0;
        self.muted_bass_bars = 0;
        self.muted_music_bars = 0;
        let per_bar = (4.0 / self.layer_step_beats).round().max(1.0) as usize;
        for bar in self.layers.chunks(per_bar) {
            let mut mean = [0.0f32; LAYERS];
            for l in bar {
                for (m, g) in mean.iter_mut().zip(l.gain) {
                    *m += g / bar.len() as f32;
                }
            }
            if mean[3] < 0.5 && mean[4] < 0.5 && mean[5] < 0.5 {
                self.muted_drum_bars += 1;
            }
            if mean[0] < 0.5 {
                self.muted_bass_bars += 1;
            }
            if mean[1] < 0.5 {
                self.muted_music_bars += 1;
            }
        }
    }
}

/// Why no plan could be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanError {
    /// One of the clips is empty or silent.
    EmptyClip,
    /// Rhythm matching was asked for but the reference has no clear beat.
    NoReferenceBeat,
    /// The clip is too short to find its beat.
    ClipTooShort,
}

impl core::fmt::Display for PlanError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::EmptyClip => "One of the clips is empty or silent.",
            Self::NoReferenceBeat => "The reference has no clear beat to follow.",
            Self::ClipTooShort => "The clip is too short to find its beat.",
        })
    }
}

impl std::error::Error for PlanError {}

/// Plans how `target` (placed at `target_place`) follows `reference` (at `ref_place`).
///
/// # Errors
/// [`PlanError::EmptyClip`] when either analysis has no length,
/// [`PlanError::NoReferenceBeat`] when rhythm is on and the reference beats are unreliable,
/// [`PlanError::ClipTooShort`] when the clip grid has fewer than two beats.
pub fn plan_match(
    reference: &Analysis,
    ref_place: &Placement,
    target: &Analysis,
    target_place: &Placement,
    options: &MatchOptions,
) -> Result<MatchPlan, PlanError> {
    if target.length_seconds <= 0.0 || reference.length_seconds <= 0.0 {
        return Err(PlanError::EmptyClip);
    }
    let mut plan = MatchPlan::default();
    let ref_scale = ref_place.scale();
    let ref_beats: Vec<f64> = reference
        .beats
        .iter()
        .map(|b| ref_place.start_seconds + b * ref_scale)
        .collect();
    let ref_bpm = if reference.tempo_bpm > 0.0 {
        reference.tempo_bpm / ref_scale
    } else {
        0.0
    };
    plan.reference_bpm = ref_bpm;
    plan.target_bpm = target.tempo_bpm;
    plan.clip_has_beat = target.has_reliable_beats();
    (plan.clip_threes, plan.reference_threes) = (target.threes, reference.threes);
    let t0 = target_place.start_seconds;
    let rhythm = options.rhythm && reference.has_reliable_beats() && ref_bpm > 0.0;
    if options.rhythm && !rhythm {
        return Err(PlanError::NoReferenceBeat);
    }
    if rhythm && !plan.clip_has_beat {
        let (start, length) = lay_without_beat(target, t0, reference, &ref_beats, ref_bpm);
        plan.anchors = vec![
            Anchor::new(0.0, 0.0, false),
            Anchor::new(target.length_seconds, length, false),
        ];
        plan.new_start_seconds = start;
        plan.rhythm_applied = true;
    } else if rhythm {
        let grid = target_grid(target, ref_bpm);
        plan.tempo_factor = grid.factor;
        if grid.beats.len() < 2 {
            return Err(PlanError::ClipTooShort);
        }
        let heard_per_source = grid.bpm * grid.factor / ref_bpm;
        let guess = t0 + grid.beats[grid.phase] * heard_per_source;
        let v0 = beat_at_time(&ref_beats, guess);
        let phase = reference.downbeat_phase as f64;
        let ref_downbeat = phase + 4.0 * ((v0 - phase) / 4.0).round();
        plan.anchors = beat_anchors(
            target,
            &grid,
            reference,
            &ref_beats,
            grid.phase as f64,
            ref_downbeat,
            options.groove_strength.clamp(0.0, 1.0),
            0.0,
            target.length_seconds,
            0.0,
        );
        plan.new_start_seconds = plan.anchors[0].heard;
        for a in &mut plan.anchors {
            a.heard -= plan.new_start_seconds;
        }
        plan.rhythm_applied = true;

        // Timing report: clip hits that land near a reference hit.
        let ref_hits: Vec<f64> = reference
            .onsets
            .iter()
            .map(|o| ref_place.start_seconds + o * ref_scale)
            .collect();
        let map = plan.time_map();
        let window = 0.125 * 60.0 / ref_bpm;
        let (mut before, mut after) = (0.0, 0.0);
        for &o in &target.onsets {
            let matched = nearest_distance(&ref_hits, plan.new_start_seconds + map.heard(o));
            if matched > window {
                continue;
            }
            after += matched;
            before += nearest_distance(&ref_hits, t0 + o).min(0.5 * 60.0 / ref_bpm);
            plan.matched_hits += 1;
        }
        if plan.matched_hits > 0 {
            plan.timing_error_before_ms = before / plan.matched_hits as f64 * 1000.0;
            plan.timing_error_after_ms = after / plan.matched_hits as f64 * 1000.0;
        }
    } else {
        plan.anchors = vec![
            Anchor::new(0.0, 0.0, false),
            Anchor::new(target.length_seconds, target.length_seconds, false),
        ];
        plan.new_start_seconds = t0;
    }
    let clip_end = plan.new_start_seconds + plan.time_map().heard(target.length_seconds);
    plan_pitch(
        &mut plan, reference, ref_place, target, &ref_beats, clip_end, options,
    );
    Ok(plan)
}

/// A clip without a beat that is this near a whole number of the reference's bars gets exactly
/// that length.
const NEAR_BARS: f64 = 0.02;

/// Where a clip without a beat goes, given that it lies at `at` now: onto the nearest downbeat of
/// the reference, at its own speed. Start and length, seconds.
fn lay_without_beat(
    target: &Analysis,
    at: f64,
    reference: &Analysis,
    ref_beats: &[f64],
    ref_bpm: f64,
) -> (f64, f64) {
    let phase = reference.downbeat_phase as f64;
    let bar = ((beat_at_time(ref_beats, at) - phase) / 4.0).round();
    let mut start = time_at_beat(ref_beats, phase + 4.0 * bar);
    // Not before the reference's own beginning, unless the clip lies there.
    let first = ref_beats.first().copied().unwrap_or(0.0);
    if start < first && at >= first - 0.05 {
        start = time_at_beat(ref_beats, phase + 4.0 * (bar + 1.0));
    }
    let bar_seconds = 240.0 / ref_bpm;
    let bars = (target.length_seconds / bar_seconds).round();
    let whole = bars * bar_seconds;
    if bars >= 1.0 && (target.length_seconds / whole - 1.0).abs() <= NEAR_BARS {
        (start, whole)
    } else {
        (start, target.length_seconds)
    }
}

/// The target's beats at the reference tempo octave; unpulsed material gets whole bars.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TargetGrid {
    pub(crate) beats: Vec<f64>,
    pub(crate) phase: usize,
    pub(crate) factor: f64,
    pub(crate) bpm: f64,
    /// Where the clip's off-beats sit inside a beat of this grid ([`Analysis::swing`]).
    pub(crate) swing: Option<f64>,
}

impl TargetGrid {
    /// Beats of this grid in one bar of the clip as it was read: a clip at half the reference's
    /// tempo has two of them for each of its own beats, one at double the tempo half of one.
    pub(crate) fn bar(&self) -> usize {
        match self.factor {
            f if f > 1.5 => 8,
            f if f < 0.75 => 2,
            _ => 4,
        }
    }
}

/// Half-width, in beats, inside which a hit of the clip is pulled onto the reference's 16th grid
/// (a hit within 0.07 beat of a 16th is pulled, one further off keeps its place and moves with the
/// groove around it, blended over 0.03). The same for every clip: a loosely
/// played one keeps its own feel, as in 1.x.
const CAPTURE: f64 = 0.07;

pub(crate) fn target_grid(target: &Analysis, ref_bpm: f64) -> TargetGrid {
    let mut g = TargetGrid {
        beats: Vec::new(),
        phase: 0,
        factor: 1.0,
        bpm: target.tempo_bpm,
        swing: None,
    };
    let pulsed = target.has_reliable_beats();
    if pulsed {
        g.beats = target.beats.clone();
        g.phase = target.downbeat_phase;
        start_on_own_beat(target, &mut g);
    } else {
        let bar_seconds = 240.0 / ref_bpm;
        let bars = (target.length_seconds / bar_seconds).round().max(1.0);
        let fitted = target.length_seconds / (bars * 4.0);
        g.beats = (0..=(bars * 4.0) as usize)
            .map(|i| i as f64 * fitted)
            .collect();
        g.bpm = 60.0 / fitted;
    }
    // Octave: half, same or double, whichever lands nearest the reference.
    let factor = super::analysis::tempo_fold_factor(g.bpm, ref_bpm);
    match factor {
        f if f > 1.5 => {
            g.factor = 2.0;
            // The beats in between are where the clip plays its off-beats.
            let place = if pulsed {
                swing(&target.onsets, &target.onset_clarity, &g.beats).unwrap_or(0.5)
            } else {
                0.5
            };
            let mut doubled = Vec::with_capacity(g.beats.len() * 2);
            for w in g.beats.windows(2) {
                doubled.push(w[0]);
                doubled.push((1.0 - place) * w[0] + place * w[1]);
            }
            if let Some(&last) = g.beats.last() {
                doubled.push(last);
            }
            g.beats = doubled;
            g.phase = (2 * g.phase) % g.bar();
        }
        f if f < 0.75 => {
            g.factor = 0.5;
            g.beats = g
                .beats
                .iter()
                .skip(g.phase % 2)
                .step_by(2)
                .copied()
                .collect();
            g.phase = (g.phase / 2) % 4;
        }
        _ => {}
    }
    if !g.beats.is_empty() {
        g.phase = g.phase.min(g.beats.len() - 1);
    }
    if pulsed {
        start_between_beats(target, &mut g);
        g.swing = swing(&target.onsets, &target.onset_clarity, &g.beats);
    }
    g
}

/// How far (score units) the clip's own bar-line evidence may favour another phase over the one
/// at the clip start before the start is not taken as the bar line. The scores of a clear
/// downbeat lead by 1 or more, an ambiguous one (half-bar, or kicks that all look alike) by less.
const START_PRIOR_MARGIN: f64 = 0.5;

/// Extends the grid back to the clip's start. Returns the number of beats put in front.
fn reach_back(g: &mut TargetGrid) -> usize {
    // The steps of a doubled grid take turns where the clip swings: the step before the first
    // beat is the second one.
    let step = usize::from(g.factor > 1.5);
    let before = g.beats.len();
    while g.beats.len() > step + 1 {
        let period = g.beats[step + 1] - g.beats[step];
        if period <= 0.0 || g.beats[0] - period < -0.03 {
            break;
        }
        g.beats.insert(0, g.beats[0] - period);
    }
    let shift = g.beats.len() - before;
    g.phase = (g.phase + shift) % g.bar();
    shift
}

/// The beat of the grid that the clip's first hit is on, for a clip that begins with a hit.
fn beat_at_start(target: &Analysis, g: &TargetGrid) -> Option<usize> {
    let hit = *target.onsets.first()?;
    let near = 0.25 * (g.beats.get(1)? - g.beats[0]);
    let (beat, distance) = (0..g.beats.len().min(4))
        .map(|i| (i, (g.beats[i] - hit).abs()))
        .min_by(|a, b| a.1.total_cmp(&b.1))?;
    (hit <= near && distance <= near).then_some(beat)
}

/// A clip whose first hit is on a beat starts on a downbeat more often than not (loops are cut
/// at the bar line): where the clip's own evidence for its bar line is weak, the bar line is the
/// beat at the start. `g` still has the beats the clip was read with, for which the evidence
/// was gathered.
fn start_on_own_beat(target: &Analysis, g: &mut TargetGrid) {
    let shift = reach_back(g);
    let Some(beat) = beat_at_start(target, g) else {
        return;
    };
    let score = |beat: usize| target.downbeat_scores[(beat + 4 - shift % 4) % 4];
    if score(g.phase) - score(beat) < START_PRIOR_MARGIN {
        g.phase = beat % 4;
    }
}

/// The grid at the reference's octave goes on back to the clip's start. When it is doubled and
/// the clip begins with a hit on one of the new beats, that beat is the bar line if the clip's
/// evidence leaves open which of its own beats, every other one of them, are.
fn start_between_beats(target: &Analysis, g: &mut TargetGrid) {
    reach_back(g);
    if g.factor < 1.5 {
        return;
    }
    let Some(beat) = beat_at_start(target, g).filter(|beat| beat % 2 != g.phase % 2) else {
        return;
    };
    let scores = &target.downbeat_scores;
    let pair = |k: usize| {
        let phase = target.downbeat_phase + k;
        scores[phase % 4].max(scores[(phase + 2) % 4])
    };
    if pair(0) - pair(1) < START_PRIOR_MARGIN {
        g.phase = beat % 4;
    }
}

/// Anchors for target source `[from, to]`: target beat `target_beat` lands on reference beat
/// `reference_beat` (both downbeats), every hit on the reference groove.
/// `reference_bar_position` is where `reference_beat` sits in its bar (beats), so a piece that
/// starts mid-bar still takes the groove of the right 16ths.
#[allow(clippy::too_many_arguments)]
pub(crate) fn beat_anchors(
    target: &Analysis,
    grid: &TargetGrid,
    reference: &Analysis,
    ref_beats: &[f64],
    target_beat: f64,
    reference_beat: f64,
    strength: f64,
    from: f64,
    to: f64,
    reference_bar_position: f64,
) -> Vec<Anchor> {
    let groove = |position: f64| {
        let slot =
            (((position + reference_bar_position) * 4.0).round() as i64).rem_euclid(16) as usize;
        reference.groove_offset_beats[slot]
    };
    // The clip's off-beats go where the reference has its own. When the reference has none, the
    // clip keeps its feel; when the clip's are all over the place, they stay there.
    let (own, theirs) = match (grid.swing, reference.swing) {
        (Some(own), Some(theirs)) => (own, own + strength * (theirs - own)),
        (Some(own), None) => (own, own),
        _ => (0.5, 0.5),
    };
    let heard_of = |s: f64, onset: bool| {
        let u = straighten(beat_at_time(&grid.beats, s) - target_beat, own);
        let mut v = u;
        if onset {
            // On (or near) a 16th: the reference groove for that 16th. Between 16ths (triplets,
            // rolls, flams): keep the own place and move with the groove around it. Blend in
            // between so neighbouring hits never swap order.
            let grid_pos = (u * 4.0).round() / 4.0;
            let offset = u - grid_pos;
            let snapped = grid_pos + strength * groove(grid_pos) + (1.0 - strength) * offset;
            let below = (u * 4.0).floor() / 4.0;
            let t = (u - below) * 4.0;
            let kept = u + strength * ((1.0 - t) * groove(below) + t * groove(below + 0.25));
            let w = ((CAPTURE - offset.abs()) / 0.03).clamp(0.0, 1.0);
            v = w * snapped + (1.0 - w) * kept;
        }
        time_at_beat(ref_beats, reference_beat + bend(v, theirs))
    };
    let mut raw = vec![Anchor::new(from, heard_of(from, false), false)];
    for &o in &target.onsets {
        if o > from && o < to {
            raw.push(Anchor::new(o, heard_of(o, true), true));
        }
    }
    // Where the off-beats move, those without a hit of their own move as well.
    let between = grid
        .beats
        .windows(2)
        .filter(|_| own != theirs)
        .map(|w| w[0] + own * (w[1] - w[0]));
    for b in grid.beats.iter().copied().chain(between) {
        if b <= from || b >= to {
            continue;
        }
        let i = target.onsets.partition_point(|&o| o < b - 0.025);
        if target.onsets.get(i).is_some_and(|&o| o <= b + 0.025) {
            continue;
        }
        raw.push(Anchor::new(b, heard_of(b, false), false));
    }
    raw.push(Anchor::new(to, heard_of(to, false), false));
    raw[1..].sort_by(|x, y| x.source.total_cmp(&y.source));

    let mut anchors: Vec<Anchor> = Vec::with_capacity(raw.len());
    for candidate in raw {
        loop {
            let Some(last) = anchors.last().copied() else {
                anchors.push(candidate);
                break;
            };
            let ds = candidate.source - last.source;
            let dh = candidate.heard - last.heard;
            let valid = ds > 0.004 && dh > 0.004 && dh / ds > 0.2 && dh / ds < 5.0;
            if valid {
                anchors.push(candidate);
                break;
            }
            if candidate.onset && anchors.len() == 1 && ds <= 0.004 {
                // A hit right at the start defines where the clip begins.
                anchors[0] = Anchor::new(from, candidate.heard - (candidate.source - from), true);
                break;
            }
            if candidate.onset && !last.onset && anchors.len() > 1 {
                anchors.pop();
                continue;
            }
            break; // drop the candidate
        }
    }
    if anchors.last().is_some_and(|a| a.source < to - 1.0e-6) {
        let end = TimeMap::new(anchors.clone()).heard(to);
        anchors.push(Anchor::new(to, end, false));
    }
    anchors
}

/// Distance from `t` to the nearest value of an ascending list (1e9 when empty).
pub(crate) fn nearest_distance(sorted: &[f64], t: f64) -> f64 {
    let i = sorted.partition_point(|&v| v < t);
    let mut best = 1.0e9f64;
    if let Some(&v) = sorted.get(i) {
        best = best.min((v - t).abs());
    }
    if i > 0 {
        best = best.min((sorted[i - 1] - t).abs());
    }
    best
}

/// Sums chroma frames whose times fall in `[from, to)`; returns (chroma, bass, energy).
fn chroma_between(a: &Analysis, from: f64, to: f64) -> (Chroma, Chroma, f32) {
    let mut sum = [0.0f32; 12];
    let mut bass = [0.0f32; 12];
    let mut energy = 0.0f32;
    if to <= from {
        return (sum, bass, energy);
    }
    let first = a.chroma_frame_times.partition_point(|&t| t < from);
    for f in first..a.chroma_frame_times.len() {
        if a.chroma_frame_times[f] >= to {
            break;
        }
        for ((s, b), (&c, &cb)) in sum
            .iter_mut()
            .zip(bass.iter_mut())
            .zip(a.chroma_frames[f].iter().zip(&a.bass_frames[f]))
        {
            *s += c;
            *b += cb;
            energy += c;
        }
    }
    (sum, bass, energy)
}

/// What one semitone of transposition costs, so that of two equal steps the smaller one wins.
const STEP_COST: f64 = 0.002;

/// The step that brings `target` onto the scale of `reference`, before any chord is laid beside
/// another; `None` when one of them has no scale.
pub(crate) fn scale_step(reference: &Chroma, target: &Chroma) -> Option<i32> {
    let (ours, theirs) = scale_fit(reference).zip(scale_fit(target))?;
    let mut best = (f64::NEG_INFINITY, 0i32);
    for k in -6..=5 {
        let score = scale_likeness(&ours, &theirs, k) - STEP_COST * f64::from(k.abs());
        if score > best.0 {
            best = (score, k);
        }
    }
    Some(best.1)
}

/// Transposition by scale and aligned harmony (beat by beat) plus the concert-pitch difference.
pub(crate) fn plan_pitch(
    plan: &mut MatchPlan,
    reference: &Analysis,
    ref_place: &Placement,
    target: &Analysis,
    ref_beats: &[f64],
    clip_end: f64,
    options: &MatchOptions,
) {
    plan.tuning_reference = reference.tuning_cents;
    plan.tuning_target = target.tuning_cents;
    if !options.pitch {
        return;
    }
    if reference.has_key() {
        plan.reference_key = reference.key_name();
    }
    if target.has_key() {
        plan.target_key = target.key_name();
    }
    plan.key_weak = reference.key_is_weak() || target.key_is_weak();
    let manual = options.pitch_manual.map(|k| k.clamp(-6, 6));
    if !reference.has_key() && manual.is_none() {
        plan.pitch_skip = PitchSkip::ReferenceUnpitched;
        return;
    }
    if !(target.has_key() || options.pitch_unpitched || manual.is_some()) {
        plan.pitch_skip = if target.percussive_ratio >= DRUMS_SHARE {
            PitchSkip::Drums
        } else {
            PitchSkip::ClipUnpitched
        };
        return;
    }
    let map = plan.time_map();
    let start = plan.new_start_seconds;
    let ref_scale = ref_place.scale();
    // Heard timeline window → each clip's own chroma.
    let reference_between = |from: f64, to: f64| {
        chroma_between(
            reference,
            (from - ref_place.start_seconds) / ref_scale,
            (to - ref_place.start_seconds) / ref_scale,
        )
    };
    let target_between = |from: f64, to: f64| {
        chroma_between(
            target,
            map.source(from - start),
            map.source(to - start - 1.0e-4),
        )
    };

    let mut grid = Vec::new();
    if ref_beats.is_empty() {
        let mut t = start;
        while t < clip_end && grid.len() < 8192 {
            grid.push(t);
            t += 0.5;
        }
    } else {
        let mut v = beat_at_time(ref_beats, start).floor();
        while grid.len() < 8192 {
            let t = time_at_beat(ref_beats, v);
            if t > clip_end {
                break;
            }
            grid.push(t);
            v += 1.0;
        }
    }
    let mut pairs: Vec<(Chroma, Chroma, f64)> = Vec::new();
    for w in grid.windows(2) {
        let (r, _, re) = reference_between(w[0], w[1]);
        let (t, _, te) = target_between(w[0], w[1]);
        if re > 0.0 && te > 0.0 {
            pairs.push((r, t, (f64::from(re) * f64::from(te)).sqrt()));
        }
    }
    let chord_only = |k: i32| {
        let (mut s, mut w) = (0.0, 0.0);
        for (r, t, weight) in &pairs {
            s += weight * f64::from(chroma_cosine(r, &rotate_chroma(t, k)));
            w += weight;
        }
        if w > 0.0 { s / w } else { -1.0 }
    };
    // The scales decide, the chords heard together settle what is left open: two songs in one
    // scale rarely play the same chord at the same moment, so chords alone often prefer a step
    // that puts one or two of the clip's notes beside the reference's scale.
    // Without a scale on one side the notes themselves decide, as in 1.x: 0.7 chord
    // cosine + 0.3 whole-clip cosine. The chord term counts only when the two clips share a
    // chord pair. The best shift is always taken.
    let scales = scale_fit(&reference.chroma).zip(scale_fit(&target.chroma));
    let score_of = |k: i32| {
        let chord = chord_only(k);
        if let Some((ours, theirs)) = &scales {
            let scale = scale_likeness(ours, theirs, k);
            return if chord >= 0.0 {
                0.8 * scale + 0.2 * chord
            } else {
                scale
            };
        }
        let key = f64::from(chroma_cosine(
            &reference.chroma,
            &rotate_chroma(&target.chroma, k),
        ));
        if chord >= 0.0 {
            0.7 * chord + 0.3 * key
        } else {
            key
        }
    };
    for k in -6..=5 {
        plan.pitch_fit[(k + 6) as usize] = score_of(k);
    }
    let step_cost = if scales.is_some() { STEP_COST } else { 0.003 };
    let mut best = (f64::NEG_INFINITY, 0i32);
    for k in -6..=5 {
        let score = score_of(k) - step_cost * f64::from(k.abs());
        if score > best.0 {
            best = (score, k);
        }
    }
    let shift = manual.unwrap_or(best.1);
    plan.pitch_shift = shift;
    plan.pitch_manual = manual.is_some();
    plan.foreign_notes = scales
        .is_some()
        .then(|| foreign_notes(&reference.chroma, &target.chroma, shift));
    plan.harmony_before = chord_only(0).max(0.0);
    plan.harmony_after = chord_only(shift).max(0.0);
    let tuned_both = reference.tuning_confidence > 0.15 && target.tuning_confidence > 0.15;
    let tuning_shift = if tuned_both {
        reference.tuning_cents - target.tuning_cents
    } else {
        0.0
    };
    plan.total_cents = 100.0 * f64::from(shift) + tuning_shift + ref_place.pitch_cents;
    plan.semitones = (plan.total_cents / 100.0).round() as i32;
    plan.cents = plan.total_cents - 100.0 * f64::from(plan.semitones);
    // Below 2 cents nobody hears a difference, but resampling still costs quality.
    plan.pitch_applied = plan.total_cents.abs() >= 2.0;
    if !plan.pitch_applied {
        plan.total_cents = 0.0;
        plan.cents = 0.0;
        plan.semitones = 0;
        plan.pitch_skip = PitchSkip::AlreadyInTune;
    }
    if ref_beats.is_empty() {
        return;
    }
    // A clip starting a hair before a downbeat starts on that bar.
    let phase = reference.downbeat_phase as f64;
    let first_bar = ((beat_at_time(ref_beats, start) - phase) / 4.0 + 0.05).floor();
    for bar in 0..64 {
        let v = phase + 4.0 * (first_bar + f64::from(bar));
        let from = time_at_beat(ref_beats, v);
        let to = time_at_beat(ref_beats, v + 4.0);
        if from >= clip_end {
            break;
        }
        let (r, rb, re) = reference_between(from, to);
        let (t, tb, te) = target_between(from, to);
        if te <= 0.0 {
            continue;
        }
        plan.chords.push(ChordRow {
            bar: (first_bar + f64::from(bar)) as i32,
            reference: best_chord(&r, &rb, re, 0.0),
            before: best_chord(&t, &tb, te, 0.0),
            after: best_chord(
                &rotate_chroma(&t, shift),
                &rotate_chroma(&tb, shift),
                te,
                0.0,
            ),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::analysis::analyse_mono;
    use super::super::analysis::tests::{A_MINOR, C_MINOR, RATE, test_loop};
    use super::*;

    #[test]
    fn a_live_played_clip_keeps_its_own_beats_and_feel_as_in_1x() {
        // The grid follows the tracked beats (90 -> 96 BPM
        // over 24 beats), not an even grid at the mean tempo, and a hit 0.09 beat off its 16th
        // is further than the 0.07 pull-in range: it keeps its place.
        let mut t = 0.0;
        let mut beats = Vec::new();
        for k in 0..24 {
            beats.push(t);
            t += 60.0 / (90.0 + 6.0 * f64::from(k) / 23.0);
        }
        let hits: Vec<f64> = beats.iter().flat_map(|b| [*b, *b + 0.09 * 0.64]).collect();
        let target = Analysis {
            beats: beats.clone(),
            tempo_bpm: 93.0,
            tempo_confidence: 0.8,
            onsets: hits,
            length_seconds: t,
            ..Analysis::default()
        };
        let grid = target_grid(&target, 93.0);
        assert_eq!(grid.beats, beats, "the clip's own beats, not an even grid");
        let reference = Analysis {
            tempo_bpm: 93.0,
            tempo_confidence: 0.8,
            beats: (0..64).map(|k| f64::from(k) * 60.0 / 93.0).collect(),
            ..Analysis::default()
        };
        let anchors = beat_anchors(
            &target,
            &grid,
            &reference,
            &reference.beats,
            0.0,
            0.0,
            1.0,
            0.0,
            t,
            0.0,
        );
        // The off-beat hit after beat 8 stays where its beat-relative place puts it: its heard
        // time is not on the reference's 16th.
        let hit = beats[8] + 0.09 * 0.64;
        let anchor = anchors
            .iter()
            .find(|a| (a.source - hit).abs() < 1e-9)
            .expect("an anchor on the hit");
        let sixteenth = 60.0 / 93.0 / 4.0;
        let on_grid = (anchor.heard / sixteenth).round() * sixteenth;
        assert!(
            (anchor.heard - on_grid).abs() > 0.01,
            "kept off the 16th: heard {} grid {on_grid}",
            anchor.heard
        );
    }

    /// A clip of `beats` beats of `period` seconds from `first` on, with hits at `hits`, read with
    /// the bar line at beat `phase` and `scores` for its four phases.
    fn clip_on_a_grid(
        first: f64,
        period: f64,
        hits: &[f64],
        phase: usize,
        scores: [f64; 4],
    ) -> Analysis {
        Analysis {
            beats: (0..24).map(|k| first + f64::from(k) * period).collect(),
            tempo_bpm: 60.0 / period,
            tempo_confidence: 0.8,
            downbeat_phase: phase,
            downbeat_scores: scores,
            onsets: hits.to_vec(),
            length_seconds: 24.0 * period,
            ..Analysis::default()
        }
    }

    #[test]
    fn a_loop_read_at_half_tempo_on_the_wrong_beats_starts_on_its_downbeat() {
        // Smart Match C1: a 140 bpm loop whose first hit is at 0.006 s, tracked at 70 bpm on
        // its backbeats (0.412, 1.27, ...), bar line read at phase 2. Doubled to the bed's
        // tempo the grid has the beats of the loop from 0.412 on, and the loop's own first
        // beat (-0.017 s) is not in it: the bar line must be that one, not a backbeat.
        let hits: Vec<f64> = (0..20).map(|k| 0.006 + f64::from(k) * 0.4286).collect();
        let a = clip_on_a_grid(0.412, 0.857, &hits, 2, [0.1, 0.0, 0.2, 0.1]);
        let g = target_grid(&a, 123.0);
        assert!((g.factor - 2.0).abs() < 1.0e-9);
        let downbeat = g.beats[g.phase];
        assert!(
            downbeat.abs() < 0.03,
            "bar line at {downbeat} s, phase {}",
            g.phase
        );
    }

    #[test]
    fn a_clear_bar_line_read_at_half_tempo_stays_when_the_clip_starts_between_two_beats() {
        // Beats at 0.412 s + k * 0.857, first hit at 0.006 s: a pickup half a beat before the
        // first beat. The clip's evidence for its beats 2, 4, 6 is clear.
        let hits: Vec<f64> = (0..20).map(|k| 0.006 + f64::from(k) * 0.4286).collect();
        let a = clip_on_a_grid(0.412, 0.857, &hits, 1, [-3.0, 0.0, -4.0, -0.5]);
        let g = target_grid(&a, 140.0);
        assert!((g.factor - 2.0).abs() < 1.0e-9);
        let downbeat = g.beats[g.phase];
        let bar = 2.0 * 0.857;
        let off = (downbeat - (0.412 + 0.857)).rem_euclid(bar);
        assert!(
            off.min(bar - off) < 0.01,
            "bar line at {downbeat} s, phase {}",
            g.phase
        );
    }

    #[test]
    fn a_doubled_grid_keeps_the_clips_own_bar_line() {
        // 78 bpm with three beats before its first bar, laid on 156: the clip's bar has eight
        // beats of the doubled grid, and the first one begins on the seventh, not on the third.
        let period = 60.0 / 78.0;
        let hits: Vec<f64> = (0..24).map(|k| f64::from(k) * period).collect();
        let a = clip_on_a_grid(0.0, period, &hits, 3, [-9.0, -9.0, -9.0, 0.0]);
        let g = target_grid(&a, 156.0);
        assert_eq!((g.bar(), g.phase), (8, 6));
        assert!((g.beats[g.phase] - 3.0 * period).abs() < 1.0e-9);
        let same = target_grid(&a, 78.0);
        assert_eq!((same.bar(), same.phase), (4, 3));
    }

    #[test]
    fn a_clip_read_at_double_tempo_keeps_the_beats_its_start_falls_on() {
        // Hits on beats of 0.35 s from the first sample on, read with the bar line one beat
        // late on weak evidence: at half the tempo the beats of the first hit stay.
        let hits: Vec<f64> = (0..24).map(|k| f64::from(k) * 0.35).collect();
        let a = clip_on_a_grid(0.0, 0.35, &hits, 1, [0.0, 0.3, -0.2, 0.1]);
        let g = target_grid(&a, 85.0);
        assert!((g.factor - 0.5).abs() < 1.0e-9);
        assert!(g.beats[0].abs() < 1.0e-9 && (g.beats[1] - 0.7).abs() < 1.0e-9);
        assert_eq!(g.phase, 0);
    }

    #[test]
    fn the_beats_between_a_swung_clips_beats_are_where_it_swings() {
        // 87 bpm with the off-beats at 0.6 of the beat, laid on 174 bpm: the new beats are the
        // swung hits themselves, not the middles beside them.
        let period = 60.0 / 87.0;
        let hits: Vec<f64> = (0..24)
            .flat_map(|k| [f64::from(k) * period, (f64::from(k) + 0.6) * period])
            .collect();
        let mut a = clip_on_a_grid(0.0, period, &hits, 0, [0.0, -5.0, -5.0, -5.0]);
        a.onset_clarity = vec![0.8; hits.len()];
        let g = target_grid(&a, 174.0);
        assert!((g.factor - 2.0).abs() < 1.0e-9);
        for (k, pair) in g.beats.windows(2).enumerate().take(20) {
            let step = if k % 2 == 0 { 0.6 } else { 0.4 } * period;
            assert!(
                (pair[1] - pair[0] - step).abs() < 0.004,
                "step {k}: {pair:?}"
            );
        }
        assert_eq!(g.phase, 0);
    }

    #[test]
    fn a_straight_clip_on_a_swung_song_swings_where_it_has_no_hit_too() {
        // Hits on the beats only: the sound between them still goes to the song's off-beats.
        let hits: Vec<f64> = (0..24).map(|k| f64::from(k) * 0.5).collect();
        let a = clip_on_a_grid(0.0, 0.5, &hits, 0, [0.0, -5.0, -5.0, -5.0]);
        let mut grid = target_grid(&a, 120.0);
        grid.swing = Some(0.5);
        let reference = Analysis {
            swing: Some(0.6),
            ..clip_on_a_grid(0.0, 0.5, &hits, 0, [0.0, -5.0, -5.0, -5.0])
        };
        let anchors = beat_anchors(
            &a,
            &grid,
            &reference,
            &reference.beats,
            0.0,
            0.0,
            1.0,
            0.0,
            11.0,
            0.0,
        );
        let map = TimeMap::new(anchors);
        for k in 1..20 {
            let beat = f64::from(k) * 0.5;
            assert!((map.heard(beat) - beat).abs() < 1.0e-6, "beat {k}");
            let off = map.heard(beat + 0.25) - beat;
            assert!((off - 0.3).abs() < 1.0e-6, "off-beat {k} at {off}");
        }
    }

    #[test]
    fn the_start_decides_the_bar_line_only_where_the_evidence_is_weak() {
        let hits: Vec<f64> = (0..40).map(|k| f64::from(k) * 0.5).collect();
        // Hits from the first sample on beats of 0.5 s; the evidence prefers phase 2 by 0.2.
        let weak = clip_on_a_grid(0.0, 0.5, &hits, 2, [0.3, -0.5, 0.5, -0.4]);
        assert_eq!(target_grid(&weak, 120.0).phase, 0);
        // The same clip with a clear lead for phase 2 keeps it: a clip cut mid-bar.
        let clear = clip_on_a_grid(0.0, 0.5, &hits, 2, [0.3, -0.5, 2.5, -0.4]);
        assert_eq!(target_grid(&clear, 120.0).phase, 2);
        // No hit at the start (the first one is 0.4 beat in): the evidence stands.
        let late: Vec<f64> = hits.iter().map(|h| h + 0.2).collect();
        let a = clip_on_a_grid(0.0, 0.5, &late, 2, [0.3, -0.5, 0.5, -0.4]);
        assert_eq!(target_grid(&a, 120.0).phase, 2);
    }

    #[test]
    fn legacy_plan_regression() {
        let (ref_audio, ref_hits) = test_loop(96.0, &A_MINOR, 20.0, 0.08);
        let (tgt_audio, tgt_hits) = test_loop(110.0, &C_MINOR, -10.0, 0.0);
        let reference = analyse_mono(&ref_audio, RATE, 0.0);
        let target = analyse_mono(&tgt_audio, RATE, 0.0);
        let ref_place = Placement::at(1.0);
        let plan = plan_match(
            &reference,
            &ref_place,
            &target,
            &Placement::at(1.07),
            &MatchOptions::default(),
        )
        .expect("plan");
        assert!(plan.rhythm_applied && plan.pitch_applied);
        // C minor → A minor is -3 semitones; tuning -10 → +20 is +30 cents.
        assert!(
            (plan.total_cents + 270.0).abs() < 4.0,
            "total {}",
            plan.total_cents
        );
        assert_eq!(plan.semitones, -3);
        assert!(
            plan.harmony_after > plan.harmony_before + 0.2,
            "harmony {} -> {}",
            plan.harmony_before,
            plan.harmony_after
        );
        let first = plan.new_start_seconds + plan.time_map().heard(tgt_hits[0]);
        let want = ref_place.start_seconds + ref_hits[0];
        assert!(
            (first - want).abs() < 0.003,
            "first hit off by {} ms",
            (first - want) * 1000.0
        );
        assert!(plan.timing_error_after_ms < plan.timing_error_before_ms);
        // Anchors are strictly increasing on both axes.
        assert!(
            plan.anchors
                .windows(2)
                .all(|w| w[1].source > w[0].source && w[1].heard > w[0].heard)
        );
        assert!(
            plan.chords
                .iter()
                .any(|c| c.after.name() == c.reference.name())
        );
    }

    #[test]
    fn a_weak_key_keeps_the_pitch_as_in_1x() {
        // Both clips must be clearly pitched (tonal strength 0.35 and a key), else the pitch is
        // kept; `pitch_unpitched` lets an unpitched clip be moved; the user's
        // own shift moves any piece.
        let (ref_audio, _) = test_loop(96.0, &A_MINOR, 0.0, 0.0);
        let (tgt_audio, _) = test_loop(96.0, &C_MINOR, 0.0, 0.0);
        let mut reference = analyse_mono(&ref_audio, RATE, 0.0);
        let mut target = analyse_mono(&tgt_audio, RATE, 0.0);
        let plan_with = |reference: &Analysis, target: &Analysis, options: &MatchOptions| {
            plan_match(
                reference,
                &Placement::default(),
                target,
                &Placement::default(),
                options,
            )
            .expect("plan")
        };
        for a in [&mut reference, &mut target] {
            a.tonal_strength = 0.6;
            a.key_confidence = 0.6;
        }
        let plan = plan_with(&reference, &target, &MatchOptions::default());
        assert_eq!(plan.semitones, -3, "{:?}", plan.pitch_skip);
        assert!(plan.pitch_applied && !plan.key_weak);
        // A weak reference key (0.2): 1.x keeps the pitch.
        reference.tonal_strength = 0.2;
        reference.key_confidence = 0.25;
        assert!(!reference.is_tonal() && !reference.has_key() && reference.key_is_weak());
        let plan = plan_with(&reference, &target, &MatchOptions::default());
        assert_eq!(plan.pitch_skip, PitchSkip::ReferenceUnpitched);
        assert_eq!((plan.semitones, plan.pitch_applied), (0, false));
        // The same for a weak clip key over a clear reference key.
        reference.tonal_strength = 0.6;
        reference.key_confidence = 0.6;
        target.tonal_strength = 0.2;
        let plan = plan_with(&reference, &target, &MatchOptions::default());
        assert_eq!(plan.pitch_skip, PitchSkip::ClipUnpitched);
        assert_eq!((plan.semitones, plan.pitch_applied), (0, false));
        // `pitchUnpitched` moves it all the same.
        let plan = plan_with(
            &reference,
            &target,
            &MatchOptions {
                pitch_unpitched: true,
                ..MatchOptions::default()
            },
        );
        assert_eq!(plan.semitones, -3, "{:?}", plan.pitch_skip);
        // Drums have no key to match.
        target.percussive_ratio = 0.95;
        target.tonal_strength = 0.0;
        assert!(!target.has_key());
        let plan = plan_with(&reference, &target, &MatchOptions::default());
        assert_eq!(plan.pitch_skip, PitchSkip::Drums);
        assert_eq!(plan.semitones, 0);
        assert_eq!(
            plan.pitch_card().expect("a card").detail,
            "drums are not transposed"
        );
    }

    /// Note weights of a song: its chords' notes, the root and fifth of each heavier.
    fn weights(chords: &[(usize, bool)]) -> Chroma {
        let mut c = [0.02; 12];
        for &(root, minor) in chords {
            c[root % 12] += 1.0;
            c[(root + if minor { 3 } else { 4 }) % 12] += 0.6;
            c[(root + 7) % 12] += 0.8;
        }
        c
    }

    #[test]
    fn the_step_puts_the_clip_on_the_scale_not_on_the_busiest_notes() {
        // C, F, G, Am under Dm, F, G, Am: one scale, but the strongest notes lie a fourth apart
        // and a plain comparison of the note weights moves the clip by it.
        let bed = weights(&[(0, false), (5, false), (7, false), (9, true)]);
        let clip = weights(&[(2, true), (5, false), (7, false), (9, true)]);
        assert!(chroma_cosine(&bed, &rotate_chroma(&clip, -5)) > chroma_cosine(&bed, &clip) + 0.02);
        for k in -5..=5 {
            assert_eq!(
                scale_step(&bed, &rotate_chroma(&clip, k)),
                Some(-k),
                "clip moved by {k}"
            );
        }
        // Silence and noise have none.
        assert_eq!(scale_step(&bed, &[0.0; 12]), None);
        assert_eq!(scale_step(&[0.5; 12], &clip), None);
        // The same notes are fully alike, a scale a semitone off is not.
        let (a, b) = (scale_fit(&bed).expect("a"), scale_fit(&clip).expect("b"));
        assert!((scale_likeness(&a, &a, 0) - 1.0).abs() < 1.0e-9);
        assert!(scale_likeness(&a, &b, 0) > 0.9 && scale_likeness(&a, &b, 1) < 0.5);
    }

    #[test]
    fn what_keeps_two_clips_apart_is_named() {
        let bed = weights(&[(0, false), (5, false), (7, false), (9, true)]);
        assert!(foreign_notes(&bed, &bed, 0) < 0.03);
        assert!(foreign_notes(&bed, &rotate_chroma(&bed, 4), -4) < 0.03);
        assert!(foreign_notes(&bed, &bed, 1) > 0.5);

        // A clip at half the reference's tempo only plays two of its beats per beat.
        let fits = MatchPlan {
            rhythm_applied: true,
            clip_has_beat: true,
            reference_bpm: 140.0,
            target_bpm: 70.0,
            tempo_factor: 2.0,
            foreign_notes: Some(0.05),
            ..MatchPlan::default()
        };
        assert_eq!(fits.misfits(), []);
        let far = MatchPlan {
            target_bpm: 100.0,
            tempo_factor: 1.0,
            foreign_notes: Some(0.3),
            ..fits.clone()
        };
        assert_eq!(far.misfits(), [Misfit::Speed(1.4), Misfit::Notes]);
        assert_eq!(
            Misfit::Speed(1.4).to_string(),
            "The clip plays 40 % faster than recorded"
        );
        assert_eq!(
            Misfit::Speed(0.72).to_string(),
            "The clip plays 28 % slower than recorded"
        );
        // A waltz goes with a waltz and with a kick on every beat, not with bars of four.
        let counted = |clip_threes, reference_threes| {
            MatchPlan {
                clip_threes,
                reference_threes,
                ..far.clone()
            }
            .misfits()
        };
        let clip_in_three = true;
        for reference in [-0.8, 0.0] {
            let found = counted(Some(0.6), Some(reference));
            assert_eq!(found[0], Misfit::Count { clip_in_three });
            assert_eq!(
                found[0].to_string(),
                "The clip is in 3/4, the reference in 4/4"
            );
        }
        let clip_in_three = false;
        let found = counted(Some(-0.8), Some(0.6));
        assert_eq!(found[0], Misfit::Count { clip_in_three });
        assert_eq!(
            found[0].to_string(),
            "The clip is in 4/4, the reference in 3/4"
        );
        for (clip, reference) in [
            (Some(0.6), Some(0.6)),
            (Some(0.0), Some(0.6)),
            (Some(-0.8), Some(-0.8)),
            (Some(0.1), Some(-0.8)),
            (Some(0.0), Some(0.0)),
            // One bar of a waltz that comes over and over does not say how it counts.
            (Some(0.6), None),
            (None, Some(0.6)),
            (None, None),
        ] {
            assert_eq!(counted(clip, reference), far.misfits());
        }
        // A clip without a beat has no speed to compare and no bars.
        let beatless = MatchPlan {
            clip_has_beat: false,
            pitch_manual: true,
            clip_threes: Some(-0.8),
            reference_threes: Some(0.6),
            ..far
        };
        assert_eq!(beatless.misfits(), [Misfit::NoBeat]);
    }

    #[test]
    fn a_drum_loop_is_never_transposed_however_its_spectrum_correlates_with_a_key() {
        // A house drum loop: percussive 0.74, no tonal strength, yet a key profile that fits
        // "C# major" with a margin of 0.26. They were shifted down four semitones.
        let (ref_audio, _) = test_loop(96.0, &A_MINOR, 0.0, 0.0);
        let mut reference = analyse_mono(&ref_audio, RATE, 0.0);
        reference.tonal_strength = 0.6;
        let drums = Analysis {
            key_root: 1,
            key_minor: false,
            key_confidence: 0.26,
            percussive_ratio: 0.74,
            tonal_strength: 0.0,
            chroma: reference.chroma,
            ..reference.clone()
        };
        assert!(!drums.has_key());
        let plan = plan_match(
            &reference,
            &Placement::default(),
            &drums,
            &Placement::default(),
            &MatchOptions::default(),
        )
        .expect("plan");
        assert_eq!(
            (plan.pitch_skip, plan.semitones, plan.pitch_applied),
            (PitchSkip::Drums, 0, false)
        );
        assert_eq!(plan.pitch_card().expect("a card").value, "kept");
        // Unpitched but not percussive (a chant, a pad of noise) says so in its own words.
        let chant = Analysis {
            percussive_ratio: 0.28,
            ..drums
        };
        let plan = plan_match(
            &reference,
            &Placement::default(),
            &chant,
            &Placement::default(),
            &MatchOptions::default(),
        )
        .expect("plan");
        assert_eq!(plan.pitch_skip, PitchSkip::ClipUnpitched);
    }

    #[test]
    fn a_shift_the_user_sets_is_used_for_any_piece_and_the_card_says_so() {
        let (ref_audio, _) = test_loop(96.0, &A_MINOR, 0.0, 0.0);
        let reference = analyse_mono(&ref_audio, RATE, 0.0);
        // Drums: by themselves kept, with a hand-set +2 moved.
        let drums = Analysis {
            percussive_ratio: 0.74,
            tonal_strength: 0.0,
            key_root: -1,
            chroma: reference.chroma,
            ..reference.clone()
        };
        let plan_with = |manual| {
            plan_match(
                &reference,
                &Placement::default(),
                &drums,
                &Placement::default(),
                &MatchOptions {
                    pitch_manual: manual,
                    ..MatchOptions::default()
                },
            )
            .expect("plan")
        };
        assert!(!plan_with(None).pitch_applied);
        let moved = plan_with(Some(2));
        assert!(moved.pitch_applied && moved.pitch_manual);
        assert_eq!((moved.pitch_shift, moved.semitones), (2, 2));
        let card = moved.pitch_card().expect("a card");
        assert_eq!(card.value.split(' ').next(), Some("+2"));
        assert!(card.detail.contains("set by you"), "{}", card.detail);
        // Out of range is held at six.
        assert_eq!(plan_with(Some(40)).pitch_shift, 6);
        // Zero by hand keeps the piece, still as the user's choice.
        let zero = plan_with(Some(0));
        assert!(!zero.pitch_applied && zero.pitch_manual);
    }

    #[test]
    fn options_and_errors() {
        let (ref_audio, _) = test_loop(96.0, &A_MINOR, 20.0, 0.08);
        let reference = analyse_mono(&ref_audio, RATE, 0.0);
        let empty = Analysis::default();
        let opts = MatchOptions::default();
        assert_eq!(
            plan_match(
                &reference,
                &Placement::default(),
                &empty,
                &Placement::default(),
                &opts
            ),
            Err(PlanError::EmptyClip)
        );
        // A reference without beats cannot drive rhythm; pitch-only still plans.
        let mut no_beats = reference.clone();
        no_beats.beats.clear();
        assert_eq!(
            plan_match(
                &no_beats,
                &Placement::default(),
                &reference,
                &Placement::at(2.0),
                &opts
            ),
            Err(PlanError::NoReferenceBeat)
        );
        let pitch_only = MatchOptions {
            rhythm: false,
            ..opts
        };
        let plan = plan_match(
            &no_beats,
            &Placement::default(),
            &reference,
            &Placement::default(),
            &pitch_only,
        )
        .expect("plan");
        assert!(!plan.rhythm_applied && plan.new_start_seconds.abs() < 1e-12);
        assert_eq!(plan.anchors.len(), 2);
        // Same clip against itself: already in tune.
        assert!(!plan.pitch_applied && plan.pitch_skip == PitchSkip::AlreadyInTune);
        assert_eq!(
            PlanError::ClipTooShort.to_string(),
            "The clip is too short to find its beat."
        );
    }

    #[test]
    fn grid_octave_folding() {
        let mut a = Analysis {
            length_seconds: 4.0,
            tempo_bpm: 60.0,
            tempo_confidence: 1.0,
            beats: (0..5).map(f64::from).collect(),
            downbeat_phase: 1,
            ..Analysis::default()
        };
        let doubled = target_grid(&a, 120.0);
        assert!(
            (doubled.factor - 2.0).abs() < 1e-12 && doubled.beats.len() == 9 && doubled.phase == 2
        );
        a.tempo_bpm = 240.0;
        let halved = target_grid(&a, 120.0);
        assert!((halved.factor - 0.5).abs() < 1e-12);
        assert_eq!(halved.beats.len(), 2); // beats 1 and 3 (phase parity 1)
        assert!((halved.beats[0] - 1.0).abs() < 1e-12 && halved.phase == 0);
        // Unreliable beats: whole bars fitted to the clip at the reference tempo.
        a.beats.clear();
        let fitted = target_grid(&a, 120.0);
        assert_eq!(fitted.beats.len(), 9);
        assert!((fitted.bpm - 120.0).abs() < 1e-9);
        assert!((nearest_distance(&[1.0, 2.0], 1.4) - 0.4).abs() < 1e-12);
        assert!(nearest_distance(&[], 1.0) > 1.0e8);
    }
}
