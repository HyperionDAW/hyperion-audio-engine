//! SmartWarp ("Smart Match") offline core: analyse a reference and a target clip, then
//! re-time the target onto the reference beat and groove and transpose it to the reference
//! key and tuning.
//!
//! This is not a clip warp-marker engine and it does not use WSOLA or PitchLab. Everything
//! here is offline and allocates; call it from a worker thread, never from the audio thread.
//!
//! | module | contents |
//! | --- | --- |
//! | [`arrange`] | arrangement mode: unit features, sections, Viterbi unit mapping, pieces, layer levels and stops, level self-check, hand edits ([`PlanEdit`]) |
//! | [`analysis`] | everything heard in a clip: onsets, tempo, beat grid, downbeat, swing and 16-slot groove template, pitch, chords; beat ↔ time conversion |
//! | `attacks` | where drum hits and plucked, struck or sung notes begin |
//! | `flux` | rise of the spectrum: the pulse, the loudness of the attacks, [`flux_attacks`] |
//! | `meter`, `bar_table` | tempo, beats and bar start of a recording, read together |
//! | `beat` | short loops read over and over; clips that keep no beat |
//! | `grid` | even beat grid on the hits, swing |
//! | [`pitch`] | tuning, chroma, Krumhansl–Kessler key, triad chords, HPSS percussive share |
//! | [`plan`] | [`plan_match`]: target grid at the reference tempo octave, groove-aware anchors, timing report, transposition by scale, chords and tuning |
//! | [`render`] | harmonic/percussive split, timing self-check, [`match_and_render`] |
//! | `material`, `zones`, `partials` | the clip at its new pitch in three layers, each played along the time map with its attacks untouched and its held notes steady |
//! | [`quality`] | measures of a result: cut clicks and level steps, hit match, hits on the beat, chroma and loudness shape against the reference |
//! | [`straight`] | [`straighten`]: a clip onto the bars of a song with one steady tempo, no reference clip |
//! | [`timemap`] | piecewise-linear, invertible source ↔ heard [`TimeMap`] of [`Anchor`]s |

pub mod analysis;
pub mod arrange;
mod attacks;
mod bar_table;
mod beat;
mod flux;
mod grid;
pub mod level;
mod material;
mod meter;
mod partials;
pub mod pitch;
pub mod plan;
pub mod quality;
pub mod render;
pub mod straight;
pub mod timemap;
mod zones;

pub use analysis::{
    Analysis, TEMPO_FOLDS, analyse, analyse_mono, beat_at_time, fold_tempo, tempo_fold_factor,
    time_at_beat,
};
pub use arrange::{
    ArrangementFeatures, BarFeature, PlanEdit, apply_edit, match_arrangement,
    match_arrangement_with, plan_arrangement, render_edited, render_edited_with,
};
pub use flux::flux_attacks;
pub use level::{keep_level, level_result};
pub use pitch::{Chord, Chroma};
pub use plan::{
    BarLayer, MatchOptions, MatchPlan, Misfit, Piece, PitchCard, PitchSkip, Placement, PlanError,
    Section, SectionKind, plan_match,
};
pub use render::{
    Hooks, Layers, MatchError, MatchResult, Stage, match_and_render, match_and_render_with,
    render_matched, separate,
};
pub use straight::{Song, Straight, nearest_octave, plan_straight, straighten};
pub use timemap::{Anchor, TimeMap};
