//! Stretch, loop and warp of an audio clip: from clip settings to source positions and to a
//! block of raw source audio.
//!
//! Behaviour reference: 1.x (the stretch, loop and warp fields and their resolved ratios; the
//! clip render: ratios, loop bounds, loop crossfade, the read itself; groove warp).
//!
//! * [`ClipStretchParams`] holds the clip fields the engine's `AudioClipParams` does not have
//!   yet, with the legacy defaults and the ratio rules.
//! * [`StretchPlan::resolve`] turns them into plain numbers off the audio thread: the readable
//!   source range, the loop, the read ratios, whether the clip needs the pitch-locked grain
//!   stretch, the loop crossfade span.
//! * [`StretchPlan::source_position`] maps a timeline frame of the clip to its source frame on
//!   the plain (resampling) path: speed, warp markers, loop and reverse.
//! * [`StretchedSource`] reads a block: it is a [`ClipReader`] whose frames are the clip's own
//!   timeline frames at the output rate, so a renderer plays it by direct copy and adds gain,
//!   fades, envelopes and pan as for any clip. The pitch-locked path is `hyperion_dsp::wsola`
//!   (overlapping grains, starts aligned to the material).
//!
//! * [`StretchedClipSource`] puts a [`StretchedSource`] into a session: the session build resolves
//!   the plan and hands the clip this source with
//!   [`StretchedClipSource::playback_params`].
//! * Under a tempo map a clip that follows the tempo (tempo sync at the project tempo, or
//!   fitted to its length in beats) reads by musical position, as in 1.x: the
//!   engine gives its reader the tempo at the start of every segment and the clip's musical
//!   shift ([`ClipReader::follow_tempo`]); the read ratio follows that tempo
//!   ([`StretchPlan::at_tempo`]) and the shift keeps `ratio * offset` on the clip's beat, so
//!   tempo steps and ramps never make the source jump. The ratio holds for the segment.
//!
//! * A file too long to decode into memory is streamed ([`StretchedSource::streamed`],
//!   [`StretchedClipSource::streamed`]): the disk threads of `hyperion-audio-file` decode it,
//!   and the reader copies the source frames each chunk of output reads into two small
//!   windows that the same stretch code reads (see the `stream` module).
//!
//! * The clip's pitch envelope is applied here ([`ClipReader::pitch_envelope_slot`]): it bends
//!   the read position of a resampled clip (the integral of its speed) and, on a pitch-locked
//!   clip, the read speed inside the grains, so the pitch moves and the length stays.
//!
//! * Warp markers of a pitch-locked clip stretch instead of slicing ([`WarpTimeMap`]): built
//!   off the audio thread into a piecewise-linear time map (`hyperion_dsp::smartwarp::timemap`),
//!   they move the grain heads (`map.source(heard)` instead of `base + n * speed`) while the
//!   grains keep reading at the pitch ratio, so each segment between two markers plays at its
//!   own speed with the pitch kept. A looped clip applies the map inside every loop pass. A
//!   reversed clip ignores its markers (as before), and a clip on the plain path keeps the
//!   legacy slice warp ([`slice_position`]).
//!
//! Not here: onset detection for making warp markers.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "frame positions and ratios converted like the legacy code; values are bounded by \
              the source length"
)]

use core::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hyperion_audio_file::{ClipStreamer, OpenOptions};
use hyperion_core::{AudioBuffer, AudioViewMut};
use hyperion_dsp::interp::{read_cubic, read_linear};
use hyperion_dsp::smartwarp::timemap::{Anchor, TimeMap};
pub use hyperion_dsp::wsola::StretchAlgorithm;
use hyperion_dsp::wsola::{
    AlignState, GrainPositions, LoopReverse, StretchSource, WsolaConfig, find_alignment,
    grain_positions,
};

use crate::clip::{
    AudioClipParams, ClipPitchWarp, ClipReader, ReadStatus, SourceInfo, UnderrunDeclick,
};

use crate::session::ClipSource;

mod stream;
#[cfg(test)]
mod time_map_tests;

/// Slowest tape speed.
pub const MIN_VARISPEED: f64 = 0.25;
/// Fastest tape speed.
pub const MAX_VARISPEED: f64 = 4.0;
/// Read ratios closer than this to the pitch-only ratio need no grain stretch.
const STRETCH_EPSILON: f64 = 0.002;
/// Pitch and read ratio deviations above this make a clip "time-warped" (cubic read, automatic
/// loop declick).
const WARP_EPSILON: f64 = 0.0005;
/// Source rate assumed for warp markers of a source without one.
const FALLBACK_RATE: f64 = 44_100.0;

/// A tempo a clip can be synced to: finite, 40..=300 bpm.
pub fn is_valid_clip_tempo(bpm: f64) -> bool {
    bpm.is_finite() && (40.0..=300.0).contains(&bpm)
}

/// Clamps `value` to `low..=high` as the legacy project maths does when the bounds cross: the
/// value is first held above `low`, then below `high`, so crossed bounds give `low`.
fn limit<T: PartialOrd>(low: T, high: T, value: T) -> T {
    if value < low {
        low
    } else if high < value {
        high
    } else {
        value
    }
}

/// How a clip is stretched (project-file integers 0..=6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StretchMode {
    /// Original speed.
    #[default]
    Off = 0,
    /// Follows a tempo, pitch kept.
    BpmSyncPreservePitch = 1,
    /// Tape: speed and pitch move together.
    ResampleTape = 2,
    /// Manual stretch, pitch kept.
    ManualStretch = 3,
    /// Manual pitch shift.
    ManualPitchShift = 4,
    /// High-quality offline.
    HighQualityOffline = 5,
    /// Low-latency preview.
    LowLatencyPreview = 6,
}

impl StretchMode {
    /// Maps a project-file integer, clamping like the legacy loader.
    pub fn from_int(value: i32) -> Self {
        match value.clamp(0, 6) {
            0 => Self::Off,
            1 => Self::BpmSyncPreservePitch,
            2 => Self::ResampleTape,
            3 => Self::ManualStretch,
            4 => Self::ManualPitchShift,
            5 => Self::HighQualityOffline,
            _ => Self::LowLatencyPreview,
        }
    }
}

/// One warp marker: the source moment `source_seconds` is heard at `clip_seconds`. Both are
/// source-file seconds from the clip's play start, at the clip's unwarped speed. A marker list is
/// sorted by `clip_seconds`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WarpMarker {
    /// When the slice starts to be heard.
    pub clip_seconds: f64,
    /// The source moment that is heard there.
    pub source_seconds: f64,
}

/// Where a warped clip reads and how loud.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SlicePosition {
    /// Source position in frames from the play start.
    pub primary: f64,
    /// Slice envelope: a 1 ms fade-in, a fade-out before the next slice's material.
    pub gain: f32,
}

/// Maps an unwarped play position (source frames from the play start) to the warped one. Each slice
/// plays its own material at normal speed from its
/// marker; a slice held longer than its material fades out over `fade_frames` instead of
/// running into the next hit. Before the first marker the clip plays unwarped. Real-time safe.
pub fn slice_position(
    markers: &[WarpMarker],
    unwarped: f64,
    source_rate: f64,
    fade_frames: f64,
) -> SlicePosition {
    let mut result = SlicePosition {
        primary: unwarped,
        gain: 1.0,
    };
    if markers.is_empty() || source_rate <= 0.0 {
        return result;
    }
    let heard = unwarped / source_rate;
    let next = markers.partition_point(|m| m.clip_seconds <= heard);
    let (mut slice_start, mut offset) = (0.0, 0.0);
    let source_end = if let Some(current) = next.checked_sub(1).and_then(|i| markers.get(i)) {
        offset = (current.source_seconds - current.clip_seconds) * source_rate;
        slice_start = current.clip_seconds * source_rate;
        markers
            .get(next)
            .map_or(-1.0, |m| m.source_seconds * source_rate)
    } else {
        // The pre-roll in front of the first marker, unwarped.
        markers.first().map_or(-1.0, |m| m.source_seconds) * source_rate
    };
    result.primary = unwarped + offset;
    let fade_in = source_rate * 0.001;
    if next > 0 && unwarped - slice_start < fade_in {
        result.gain = ((unwarped - slice_start) / fade_in).clamp(0.0, 1.0) as f32;
    }
    if source_end >= 0.0 && fade_frames > 0.0 {
        result.gain *= ((source_end - result.primary) / fade_frames).clamp(0.0, 1.0) as f32;
    }
    result
}

/// The markers after the clip's play start moved by `shift_seconds` of unwarped source time
/// (left trim, split, slip): every hit stays where it was heard and
/// the slice playing at the new start keeps its offset. An edit helper (allocates).
pub fn shifted_markers(markers: &[WarpMarker], shift_seconds: f64) -> Vec<WarpMarker> {
    if markers.is_empty() || !shift_seconds.is_finite() || shift_seconds.abs() < f64::MIN_POSITIVE {
        return markers.to_vec();
    }
    let next = markers.partition_point(|m| m.clip_seconds <= shift_seconds);
    let mut result = Vec::with_capacity(markers.len() + 1);
    if let Some(current) = next.checked_sub(1).and_then(|i| markers.get(i)) {
        result.push(WarpMarker {
            clip_seconds: 0.0,
            source_seconds: current.source_seconds - current.clip_seconds,
        });
    }
    result.extend(markers.iter().skip(next).map(|m| WarpMarker {
        clip_seconds: m.clip_seconds - shift_seconds,
        source_seconds: m.source_seconds - shift_seconds,
    }));
    result
}

/// The stretch, loop and warp fields of an audio clip (1.x, "Time/Stretch
/// Section"), next to the fields `AudioClipParams` already has.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipStretchParams {
    /// The clip's length follows a speed of its own (`useTimeStretch`).
    pub use_time_stretch: bool,
    /// The speed follows a tempo (`bpmSyncEnabled || tempoSync`).
    pub tempo_sync: bool,
    /// Native tempo of the material, 0 when unknown (`sourceBpm`).
    pub source_bpm: f64,
    /// Tempo to play at when the project tempo is not followed (`targetBpm`).
    pub target_bpm: f64,
    /// Play at the project tempo (`followProjectTempo`).
    pub follow_project_tempo: bool,
    /// Duration multiplier without tempo sync (`stretchRatio`, source bpm / target bpm).
    pub stretch_ratio: f64,
    /// Clip length the trimmed source is fitted to; 0 = the clip's own length
    /// (`stretchReferenceLengthBeat`).
    pub reference_length_beats: f64,
    /// Keep the pitch when the speed changes (`preservePitch`).
    pub preserve_pitch: bool,
    /// Stretch mode (`clipStretchMode`).
    pub mode: StretchMode,
    /// Grain algorithm (`stretchAlgorithm`).
    pub algorithm: StretchAlgorithm,
    /// Tape speed on top of everything, 1 = off (`varispeed`).
    pub varispeed: f64,
    /// Loop the region between `loop_start` and `loop_end` (`loopEnabled`).
    pub loop_enabled: bool,
    /// Loop start as a fraction of the source length (`loopStart`).
    pub loop_start: f32,
    /// Loop end as a fraction of the source length (`loopEnd`).
    pub loop_end: f32,
    /// Play the loop forwards and backwards in turn (`pingPongLoop`).
    pub ping_pong: bool,
    /// Crossfade at the loop seam as a fraction of the loop span (`loopCrossfade`).
    pub loop_crossfade: f32,
    /// Groove warp markers, sorted; empty = unwarped (`warpMarkers`). On the plain path (not
    /// reversed, not looped) they are the legacy slice warp; a clip stretched with its pitch
    /// kept plays them as a time map ([`WarpTimeMap`], looped or not); a reversed clip
    /// ignores them.
    pub warp_markers: Vec<WarpMarker>,
}

impl Default for ClipStretchParams {
    fn default() -> Self {
        Self {
            use_time_stretch: false,
            tempo_sync: false,
            source_bpm: 0.0,
            target_bpm: 0.0,
            follow_project_tempo: true,
            stretch_ratio: 1.0,
            reference_length_beats: 0.0,
            preserve_pitch: true,
            mode: StretchMode::Off,
            algorithm: StretchAlgorithm::Auto,
            varispeed: 1.0,
            loop_enabled: false,
            loop_start: 0.0,
            loop_end: 1.0,
            ping_pong: false,
            loop_crossfade: 0.0,
            warp_markers: Vec::new(),
        }
    }
}

impl ClipStretchParams {
    /// The tempo the clip plays at (`resolvedTargetTempo`): the project's when it follows it
    /// or has no valid target of its own (120 when the project tempo is not valid either).
    pub fn target_tempo(&self, project_bpm: f64) -> f64 {
        if self.follow_project_tempo || !is_valid_clip_tempo(self.target_bpm) {
            if is_valid_clip_tempo(project_bpm) {
                project_bpm
            } else {
                120.0
            }
        } else {
            self.target_bpm
        }
    }

    /// Duration multiplier of the material (`resolvedDurationStretchRatio`): source tempo over
    /// target tempo with tempo sync, the manual ratio otherwise.
    pub fn duration_ratio(&self, project_bpm: f64) -> f64 {
        if !self.tempo_sync || !is_valid_clip_tempo(self.source_bpm) {
            return if self.stretch_ratio.is_finite() && self.stretch_ratio > 0.0 {
                self.stretch_ratio
            } else {
                1.0
            };
        }
        self.source_bpm / self.target_tempo(project_bpm)
    }

    /// Source frames per output frame of a tempo-synced clip (`resolvedSourceReadRatio`).
    pub fn source_read_ratio(&self, project_bpm: f64, source_rate: f64, output_rate: f64) -> f64 {
        let rate_ratio = if source_rate > 0.0 && output_rate > 0.0 {
            source_rate / output_rate
        } else {
            1.0
        };
        rate_ratio / self.duration_ratio(project_bpm).max(1.0e-9)
    }

    /// The clip length the trimmed source is fitted to (`fittedLengthBeats`).
    pub fn fitted_length_beats(&self, length_beats: f64) -> f64 {
        if self.reference_length_beats.is_finite() && self.reference_length_beats > 0.0 {
            self.reference_length_beats
        } else {
            length_beats
        }
    }

    /// Speed changes move the pitch (`usesTapeResampling`).
    pub fn uses_tape_resampling(&self) -> bool {
        self.mode == StretchMode::ResampleTape
            || self.algorithm == StretchAlgorithm::ResampleTape
            || !self.preserve_pitch
    }

    /// The tape speed, limited to [`MIN_VARISPEED`]`..=`[`MAX_VARISPEED`]; 1 for an invalid one.
    pub fn varispeed_factor(&self) -> f64 {
        if self.varispeed.is_finite() && self.varispeed > 0.0 {
            self.varispeed.clamp(MIN_VARISPEED, MAX_VARISPEED)
        } else {
            1.0
        }
    }
}

/// How a stretched clip's speed depends on the tempo (1.x computes it again every block from the
/// tempo at the playhead).
#[derive(Debug, Clone, Copy, PartialEq)]
enum SpeedRule {
    /// Tempo sync: the source rate ratio over `source bpm / target bpm`; the target is the
    /// project tempo unless the clip names a fixed one.
    Sync {
        rate_ratio: f64,
        source_bpm: f64,
        fixed_target: Option<f64>,
    },
    /// The trimmed source (`original` frames) fitted to `fitted_beats` at the tempo.
    Fitted {
        original: f64,
        fitted_beats: f64,
        output_rate: f64,
    },
}

impl SpeedRule {
    /// Source frames per output frame at `bpm` (`native` when a fitted length is degenerate).
    fn speed(self, bpm: f64, native: f64) -> f64 {
        match self {
            Self::Sync {
                rate_ratio,
                source_bpm,
                fixed_target,
            } => {
                // `resolvedTargetTempo`, `resolvedSourceReadRatio`.
                let target =
                    fixed_target.unwrap_or(if is_valid_clip_tempo(bpm) { bpm } else { 120.0 });
                rate_ratio / (source_bpm / target).max(1.0e-9)
            }
            Self::Fitted {
                original,
                fitted_beats,
                output_rate,
            } => {
                let seconds = fitted_beats / bpm * 60.0;
                let timeline = seconds * output_rate;
                if timeline > 1.0 && original > 1.0 {
                    original / timeline
                } else {
                    native
                }
            }
        }
    }
}

/// What a clip whose speed follows the tempo needs to re-time its plan
/// ([`StretchPlan::at_tempo`]). Plain data.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TempoFollow {
    rule: SpeedRule,
    native: f64,
    varispeed: f64,
    tape: bool,
    /// Pitch factor of the plain read in tape mode (1 otherwise).
    tape_pitch: f64,
}

/// A clip's stretch, loop and warp resolved to frames and ratios. Plain data, built off the
/// audio thread by [`StretchPlan::resolve`].
#[derive(Debug, Clone, Copy)]
pub struct StretchPlan {
    /// First readable source frame (trim start).
    pub source_start: i64,
    /// One past the last readable source frame (trim end).
    pub source_end: i64,
    /// Source position heard at the clip start: trim start plus file offset.
    pub base: f64,
    /// Loop and reverse mapping (loop bounds in source frames).
    pub map: LoopReverse,
    /// Source frames the clip advances per output frame (the speed).
    pub speed_ratio: f64,
    /// Source frames read per output frame inside a grain (source rate over output rate,
    /// pitch, tape speed): what keeps the pitch.
    pub local_ratio: f64,
    /// Source frames per output frame on the plain path.
    pub direct_ratio: f64,
    /// The clip needs the grain stretch: its speed differs from its pitch.
    pub pitch_locked: bool,
    /// Stretched, pitched or resampled away from the native ratio.
    pub time_warped: bool,
    /// Read with four-point cubic interpolation (linear otherwise).
    pub cubic: bool,
    /// Grain settings of the pitch-locked path.
    pub grains: WsolaConfig,
    /// Loop seam crossfade in source frames, 0 for none.
    pub loop_crossfade: f64,
    /// Warp markers apply as slices (plain path, not reversed, not looped).
    pub warped: bool,
    /// Warp markers apply as a time map ([`WarpTimeMap`]): the clip is stretched with its pitch
    /// kept, not reversed, and has markers. Such a clip is always pitch-locked (on the grain
    /// path), even at its native speed, so a marker drag is heard the same way at any tempo.
    pub time_mapped: bool,
    /// Source rate the warp markers are measured at.
    pub marker_rate: f64,
    /// The speed follows the tempo (tempo sync at the project tempo, or fitted to a length in
    /// beats): under a tempo map the plan is re-timed for each segment
    /// ([`StretchPlan::at_tempo`]). `None` for clips at a fixed speed.
    pub tempo_follow: Option<TempoFollow>,
}

impl StretchPlan {
    /// Resolves a clip for a project tempo of `bpm` and an engine at `output_rate` with the 1.x
    /// rules:
    ///
    /// * trims, file offset and loop bounds in source frames (the loop inside the trims, at
    ///   least one frame long);
    /// * speed: with tempo sync and a valid source tempo, the source rate ratio over
    ///   `source bpm / target bpm`; otherwise the trimmed source fitted to
    ///   [`ClipStretchParams::fitted_length_beats`]; the native ratio without stretch (and for
    ///   pattern clips); tape speed on top;
    /// * pitch-locked when the clip is stretched, not in tape mode and its speed differs from
    ///   the pitch-only ratio by more than 0.002;
    /// * loop crossfade: `loop_crossfade` of the loop span, at least 2 ms (16..=384 frames)
    ///   for a time-warped clip, at most a quarter of the span; forward loops only;
    /// * `offline` with a high-quality mode or algorithm selects the finer grain search.
    ///
    /// Pure arithmetic, allocation-free.
    pub fn resolve(
        params: &AudioClipParams,
        stretch: &ClipStretchParams,
        source: &SourceInfo,
        bpm: f64,
        output_rate: f64,
        offline: bool,
    ) -> Self {
        let source_rate = if source.sample_rate.is_finite() && source.sample_rate > 0.0 {
            source.sample_rate
        } else {
            0.0
        };
        let native = if source_rate > 0.0 && output_rate > 0.0 {
            source_rate / output_rate
        } else {
            1.0
        };
        let pitch = if params.pitch_enabled {
            let semitones = params.pitch_semitones + params.fine_tune_cents / 100.0;
            2.0_f64.powf(f64::from(semitones) / 12.0)
        } else {
            1.0
        };

        let frames = i64::try_from(source.frames).unwrap_or(i64::MAX);
        // The legacy code multiplies the normalised positions by the frame count in `f32`.
        let at = |fraction: f32| (fraction * frames as f32) as i64;
        let mut source_start = at(params.trim_start);
        let mut source_end = at(params.trim_end);
        if source_end <= source_start {
            source_end = frames;
        }
        source_start = source_start.clamp(0, frames.max(0));
        source_end = source_end.clamp(0, frames.max(0));
        let loop_start = limit(
            source_start,
            source_start.max(source_end - 1),
            at(stretch.loop_start),
        );
        let loop_end = limit(loop_start + 1, source_end, at(stretch.loop_end));
        let file_offset = (params.file_offset_seconds * source_rate) as i64;

        let stretched = stretch.use_time_stretch;
        let mut speed_ratio = native;
        let rule = if stretch.tempo_sync && is_valid_clip_tempo(stretch.source_bpm) {
            SpeedRule::Sync {
                rate_ratio: if source_rate > 0.0 && output_rate > 0.0 {
                    source_rate / output_rate
                } else {
                    1.0
                },
                source_bpm: stretch.source_bpm,
                fixed_target: (!stretch.follow_project_tempo
                    && is_valid_clip_tempo(stretch.target_bpm))
                .then_some(stretch.target_bpm),
            }
        } else {
            SpeedRule::Fitted {
                original: (source_end - source_start) as f64,
                fitted_beats: stretch.fitted_length_beats(params.length_beats),
                output_rate,
            }
        };
        let follows = !params.pattern && stretched && bpm > 0.0;
        if follows {
            speed_ratio = rule.speed(bpm, native);
        }
        let varispeed = stretch.varispeed_factor();
        if stretched {
            speed_ratio *= varispeed;
        }
        let local_ratio = native * pitch * varispeed;
        let tape = stretch.uses_tape_resampling();
        let tempo_follow = (follows
            && !matches!(
                rule,
                SpeedRule::Sync {
                    fixed_target: Some(_),
                    ..
                }
            ))
        .then_some(TempoFollow {
            rule,
            native,
            varispeed,
            tape,
            tape_pitch: if tape { pitch } else { 1.0 },
        });
        let time_mapped = !params.pattern
            && stretched
            && !tape
            && !params.reversed
            && !stretch.warp_markers.is_empty();
        let pitch_locked = !params.pattern
            && stretched
            && !tape
            && (time_mapped || (speed_ratio - local_ratio).abs() > STRETCH_EPSILON);
        let direct_ratio = if stretched {
            speed_ratio * if tape { pitch } else { 1.0 }
        } else {
            local_ratio
        };
        let time_warped = !params.pattern
            && (stretched
                || (pitch - 1.0).abs() > WARP_EPSILON
                || (direct_ratio - native).abs() > WARP_EPSILON);
        let high_quality = offline
            && (stretch.mode == StretchMode::HighQualityOffline
                || stretch.algorithm == StretchAlgorithm::HighQualityOffline);

        let forward_loop = stretch.loop_enabled && !stretch.ping_pong && !params.reversed;
        let mut loop_crossfade = 0.0;
        if forward_loop && loop_end > loop_start + 2 {
            let span = (loop_end - loop_start) as f64;
            let mut requested = span * f64::from(stretch.loop_crossfade);
            if time_warped {
                requested = requested.max((output_rate * 0.002).clamp(16.0, 384.0));
            }
            let fade = limit(1.0, span * 0.25, requested);
            if fade > 1.0 {
                loop_crossfade = fade;
            }
        }

        Self {
            source_start,
            source_end,
            base: (source_start + file_offset) as f64,
            map: LoopReverse {
                looping: stretch.loop_enabled,
                ping_pong: stretch.ping_pong,
                reversed: params.reversed,
                loop_start,
                loop_end,
            },
            speed_ratio,
            local_ratio,
            direct_ratio,
            pitch_locked,
            time_warped,
            cubic: pitch_locked || high_quality || params.high_quality_offline || time_warped,
            grains: WsolaConfig::new(
                stretch.algorithm,
                output_rate,
                source_rate,
                local_ratio,
                speed_ratio,
                high_quality,
                !params.reversed && !stretch.loop_enabled,
            ),
            loop_crossfade,
            warped: !stretch.warp_markers.is_empty() && !params.reversed && !stretch.loop_enabled,
            time_mapped,
            marker_rate: if source_rate > 0.0 {
                source_rate
            } else {
                FALLBACK_RATE
            },
            tempo_follow,
        }
    }

    /// The plan at tempo `bpm` (1.x derives the read ratio again every block):
    /// the speed, the plain read ratio, whether the grain stretch is needed and the grain hop
    /// follow the tempo; everything else stays. Unchanged for a clip at a fixed speed. Pure
    /// arithmetic on a copy (real-time safe).
    #[must_use]
    pub fn at_tempo(&self, bpm: f64) -> Self {
        let Some(follow) = self.tempo_follow else {
            return *self;
        };
        if !(bpm.is_finite() && bpm > 0.0) {
            return *self;
        }
        let speed = follow.rule.speed(bpm, follow.native) * follow.varispeed;
        let mut plan = *self;
        plan.speed_ratio = speed;
        plan.direct_ratio = speed * follow.tape_pitch;
        plan.pitch_locked = !follow.tape
            && (plan.time_mapped || (speed - plan.local_ratio).abs() > STRETCH_EPSILON);
        // The grain search window depends on the pitch only; the source hop on the speed.
        plan.grains.sample_rate_ratio = speed;
        plan
    }

    /// Nothing of this module is needed: the ordinary clip path plays the clip.
    pub fn is_plain(&self) -> bool {
        !self.pitch_locked && !self.map.looping && !self.warped && !self.time_warped
    }

    /// The source frame heard at `output_time` (clip-local timeline frames, plus the musical
    /// shift under a tempo map) on the plain path, with the warp slice gain: speed, warp
    /// markers, then loop and reverse. Real-time safe.
    pub fn source_position(&self, markers: &[WarpMarker], output_time: f64) -> (f64, f32) {
        let unwarped = output_time * self.direct_ratio;
        let (position, gain) = if self.warped {
            let slice = slice_position(
                markers,
                unwarped,
                self.marker_rate,
                self.marker_rate * 0.005,
            );
            (self.base + slice.primary, slice.gain)
        } else {
            (self.base + unwarped, 1.0)
        };
        (
            self.map.map(position, self.source_start, self.source_end),
            gain,
        )
    }

    /// Where the loop seam crossfade reads for a (mapped) position inside the fade, and its
    /// weight: the start of the loop fades in over the end of the loop. Like the legacy code
    /// the loop then restarts at its first frame, not behind the faded-in part.
    fn seam(&self, position: f64) -> Option<(f64, f32)> {
        if self.loop_crossfade <= 1.0 {
            return None;
        }
        let end = self.map.loop_end as f64;
        let fade_start = end - self.loop_crossfade;
        (position >= fade_start && position < end).then(|| {
            let into = position - fade_start;
            (
                self.map.loop_start as f64 + into,
                (into / self.loop_crossfade).clamp(0.0, 1.0) as f32,
            )
        })
    }
}

/// Time-map anchors closer than this in heard time (seconds) are merged, so that no grain sits
/// in a segment of (almost) no length.
const MAP_MERGE_SECONDS: f64 = 0.010;

/// The warp markers of a pitch-locked clip as a piecewise-linear time map: heard time (the
/// clip's unwarped source seconds from its play start, as the markers' `clip_seconds`) to
/// source seconds. Built off the audio thread ([`WarpTimeMap::build`], allocates); read
/// on it (a binary search per grain, no allocation).
///
/// Design (ours): the anchors are the markers, sorted by
/// heard time, with markers closer than 10 ms to the one before dropped; the play start, the
/// end of the readable source and, for a looped clip, the loop bounds are pinned (heard where
/// they sit unwarped) unless a marker sits within 10 ms of them or has been moved across them,
/// so a marker drag stretches the segments on both of its sides and leaves the clip's length
/// and the loop alone. The speed of every segment is limited to
/// [`MIN_VARISPEED`]`..=`[`MAX_VARISPEED`] times the clip's speed (a later anchor then moves
/// with it, the one after aims at its marker again). Outside the first and last anchor the clip
/// plays at its unwarped speed.
#[derive(Debug, Clone, PartialEq)]
pub struct WarpTimeMap {
    map: TimeMap,
    /// Source frames per second of the markers.
    rate: f64,
}

impl WarpTimeMap {
    /// The time map of `markers` for a clip under `plan`; `None` when the plan does not play
    /// its markers as a time map (`plan.time_mapped` is false) or no marker is usable.
    /// Allocates: off the audio thread.
    pub fn build(markers: &[WarpMarker], plan: &StretchPlan) -> Option<Self> {
        let rate = plan.marker_rate;
        if !plan.time_mapped || !(rate.is_finite() && rate > 0.0) {
            return None;
        }
        let mut sorted: Vec<(f64, f64)> = markers
            .iter()
            .filter(|m| m.clip_seconds.is_finite() && m.source_seconds.is_finite())
            .map(|m| (m.clip_seconds, m.source_seconds))
            .collect();
        sorted.sort_by(|a, b| a.0.total_cmp(&b.0));
        // (heard, source, is a marker)
        let mut points: Vec<(f64, f64, bool)> = Vec::with_capacity(sorted.len() + 4);
        for (heard, source) in sorted {
            if points
                .last()
                .is_none_or(|last| heard - last.0 >= MAP_MERGE_SECONDS)
            {
                points.push((heard, source, true));
            }
        }
        if points.is_empty() {
            return None;
        }
        let seconds = |frame: i64| (frame as f64 - plan.base) / rate;
        let mut pins = [Some(0.0), Some(seconds(plan.source_end)), None, None];
        if plan.map.looping {
            pins[2] = Some(seconds(plan.map.loop_start));
            pins[3] = Some(seconds(plan.map.loop_end));
        }
        for pin in pins.into_iter().flatten() {
            let fits = pin.is_finite()
                && points.iter().all(|&(heard, source, marker)| {
                    (heard - pin).abs() >= MAP_MERGE_SECONDS
                        && (!marker || (heard < pin) == (source < pin))
                });
            if fits {
                let at = points.partition_point(|p| p.0 < pin);
                points.insert(at, (pin, pin, false));
            }
        }
        let mut anchors = Vec::with_capacity(points.len() + 2);
        let mut previous: Option<(f64, f64)> = None;
        for (heard, target, marker) in points {
            let source = previous.map_or(target, |(ph, ps)| {
                let span = heard - ph;
                ps + ((target - ps) / span).clamp(MIN_VARISPEED, MAX_VARISPEED) * span
            });
            anchors.push(Anchor::new(source, heard, marker));
            previous = Some((heard, source));
        }
        // Unwarped speed outside the anchors.
        let (first, last) = (*anchors.first()?, *anchors.last()?);
        anchors.insert(0, Anchor::new(first.source - 1.0, first.heard - 1.0, false));
        anchors.push(Anchor::new(last.source + 1.0, last.heard + 1.0, false));
        Some(Self {
            map: TimeMap::new(anchors),
            rate,
        })
    }

    /// The source seconds (from the play start) heard at `heard` seconds.
    pub fn source_seconds(&self, heard: f64) -> f64 {
        self.map.source(heard)
    }

    /// The anchors as `(heard, source)` seconds, the two outer ones included.
    pub fn anchors(&self) -> impl Iterator<Item = (f64, f64)> + '_ {
        self.map.anchors().iter().map(|a| (a.heard, a.source))
    }

    /// The source position (frames, before the loop and reverse mapping) of the grain head at
    /// `unwarped` source frames from the play start (`n * hop * speed`). A looped clip maps
    /// the heard time inside its loop pass and keeps the pass, so the loop mapping folds it as
    /// it folds an unwarped position. Real-time safe.
    fn head(&self, plan: &StretchPlan, unwarped: f64) -> f64 {
        let position = plan.base + unwarped;
        let map = &plan.map;
        let span = (map.loop_end - map.loop_start) as f64;
        let pass = if map.looping && span > 1.0 && position >= map.loop_end as f64 {
            ((position - map.loop_start as f64) / span).floor() * span
        } else {
            0.0
        };
        let heard = (position - pass - plan.base) / self.rate;
        plan.base + self.map.source(heard) * self.rate + pass
    }
}

/// The source position of grain `grain`'s head: `base + grain * source hop`, or through the
/// clip's time map. Real-time safe.
fn grain_head(plan: &StretchPlan, warp: Option<&WarpTimeMap>, grain: f64) -> f64 {
    let source_hop = plan.grains.output_hop * plan.grains.sample_rate_ratio;
    warp.map_or(plan.base + grain * source_hop, |w| {
        w.head(plan, grain * source_hop)
    })
}

/// The two-grain read of the pitch-locked path with the grain heads from a time map: the
/// heads of the current and the previous grain are kept while the grain plays (one map
/// lookup per grain), and the grain alignment works as on the constant-speed path. Plain data.
#[derive(Debug, Clone, Copy)]
struct MappedGrains {
    grain: i64,
    head: f64,
    previous_head: f64,
    current: f64,
    previous: f64,
}

impl Default for MappedGrains {
    fn default() -> Self {
        Self {
            grain: i64::MIN,
            head: 0.0,
            previous_head: 0.0,
            current: 0.0,
            previous: 0.0,
        }
    }
}

impl MappedGrains {
    /// The grain positions for `output_time`; `search(reference, nominal)` aligns a new grain
    /// when `aligned`. Real-time safe.
    fn positions(
        &mut self,
        plan: &StretchPlan,
        warp: &WarpTimeMap,
        aligned: bool,
        output_time: f64,
        local_ratio: f64,
        search: impl FnOnce(f64, f64) -> f64,
    ) -> GrainPositions {
        let hop = plan.grains.output_hop;
        let grain = (output_time / hop).floor() as i64;
        let phase = output_time - grain as f64 * hop;
        if grain != self.grain {
            let next = grain == self.grain.wrapping_add(1);
            self.previous = if next { self.current } else { 0.0 };
            self.previous_head = if next {
                self.head
            } else {
                grain_head(plan, Some(warp), (grain - 1) as f64)
            };
            self.head = grain_head(plan, Some(warp), grain as f64);
            self.grain = grain;
            self.current = 0.0;
            if aligned && grain > 0 {
                let reference = self.previous_head + self.previous + hop * local_ratio;
                self.current = search(reference, self.head);
            }
        }
        let primary = self.head + self.current + phase * local_ratio;
        let mut positions = GrainPositions {
            primary,
            secondary: 0.0,
            primary_weight: 1.0,
            secondary_weight: 0.0,
        };
        if grain > 0 {
            positions.secondary = self.previous_head + self.previous + (phase + hop) * local_ratio;
            let xfade = (phase / hop).clamp(0.0, 1.0);
            let smooth = (0.5 - 0.5 * (core::f64::consts::PI * xfade).cos()) as f32;
            positions.primary_weight = smooth;
            positions.secondary_weight = 1.0 - smooth;
        }
        positions
    }
}

/// Output frames a streamed stretch prepares its source windows for at once.
const STREAM_CHUNK: usize = 1024;

/// Where a stretched clip reads its source frames.
enum Input {
    /// The whole file decoded into memory.
    Resident(Arc<AudioBuffer>),
    /// A disk-streamed file read through two windows ([`stream`]).
    Streamed(Box<stream::StreamStore>),
    /// A streamed file that could not be opened: silence.
    Missing { channels: usize },
}

impl core::fmt::Debug for Input {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Resident(buffer) => f
                .debug_tuple("Resident")
                .field(&buffer.num_channels())
                .finish(),
            Self::Streamed(store) => f.debug_tuple("Streamed").field(store).finish(),
            Self::Missing { channels } => f
                .debug_struct("Missing")
                .field("channels", channels)
                .finish(),
        }
    }
}

/// A stretched, looped or warped clip as a source of its own: frame `n` is what the clip
/// plays `n` output frames after its start, before gain, fades, envelopes and pan.
///
/// Built off the audio thread (it shares the decoded audio through an [`Arc`], or owns the
/// windows of a streamed file); reading is real-time safe. The last reference to the audio
/// must not be dropped on the audio thread: retire the reader like any clip reader.
///
/// A streamed file is read through two windows of source frames copied from the disk
/// streamer: the read head's and, near a loop end, the loop start's. Frames the disk threads
/// have not delivered yet make the output frames that need them an underrun (silence shaped
/// by an [`UnderrunDeclick`]), never older audio. Whenever the frames are loaded the output is
/// the same as from the decoded file.
#[derive(Debug)]
pub struct StretchedSource {
    input: Input,
    markers: Arc<[WarpMarker]>,
    /// The markers as a time map when the plan plays them so ([`WarpTimeMap`]).
    warp: Option<Arc<WarpTimeMap>>,
    /// Grain heads and alignment of the time-mapped path.
    heads: MappedGrains,
    plan: StretchPlan,
    /// The plan as resolved (or last set); `plan` is it re-timed under a tempo map.
    resolved: StretchPlan,
    /// Musical shift of the current segment under a tempo map (0 without one).
    shift: i64,
    /// Alignment of the grain being played (resident input).
    align: AlignState,
    /// Alignment of the grain being played (streamed input).
    stream_align: stream::GrainAlign,
    /// Shapes the underruns of a streamed input.
    declick: UnderrunDeclick,
    /// Clip length in output frames.
    length: u64,
    output_rate: f64,
    /// The clip's pitch envelope: it bends the read speed of a resampled clip and the pitch
    /// (the grains' read speed) of a pitch-locked one ([`ClipReader::pitch_envelope_slot`]).
    pitch: Option<Box<ClipPitchWarp>>,
}

impl StretchedSource {
    /// A reader of `buffer` under `plan` for a clip of `length` output frames at
    /// `output_rate`. `markers` are the clip's warp markers (used when the plan is warped or
    /// time-mapped; the time map is built here, so this allocates: off the audio thread).
    pub fn new(
        buffer: Arc<AudioBuffer>,
        markers: Arc<[WarpMarker]>,
        plan: StretchPlan,
        length: u64,
        output_rate: f64,
    ) -> Self {
        let warp = WarpTimeMap::build(&markers, &plan).map(Arc::new);
        Self::with_input(
            Input::Resident(buffer),
            markers,
            warp,
            plan,
            length,
            output_rate,
        )
    }

    /// A reader of a disk-streamed file (`reader`, from a `hyperion-audio-file` streamer)
    /// under `plan`; otherwise as [`new`](Self::new). `cursor` is shared by the readers of one
    /// clip: each publishes where it reads, and a new one (a new plan) points the disk threads
    /// there before it plays. Allocates its windows (2.5 MiB for two channels, the mirror included): off the
    /// audio thread.
    pub fn streamed(
        reader: hyperion_audio_file::ClipReader,
        cursor: Arc<AtomicI64>,
        markers: Arc<[WarpMarker]>,
        plan: StretchPlan,
        length: u64,
        output_rate: f64,
    ) -> Self {
        let warp = WarpTimeMap::build(&markers, &plan).map(Arc::new);
        Self::streamed_with(reader, cursor, markers, warp, plan, length, output_rate)
    }

    fn streamed_with(
        reader: hyperion_audio_file::ClipReader,
        cursor: Arc<AtomicI64>,
        markers: Arc<[WarpMarker]>,
        warp: Option<Arc<WarpTimeMap>>,
        plan: StretchPlan,
        length: u64,
        output_rate: f64,
    ) -> Self {
        let mut store = stream::StreamStore::new(reader, cursor);
        store.prime(&plan);
        Self::with_input(
            Input::Streamed(Box::new(store)),
            markers,
            warp,
            plan,
            length,
            output_rate,
        )
    }

    fn with_input(
        input: Input,
        markers: Arc<[WarpMarker]>,
        warp: Option<Arc<WarpTimeMap>>,
        plan: StretchPlan,
        length: u64,
        output_rate: f64,
    ) -> Self {
        Self {
            input,
            markers,
            warp,
            heads: MappedGrains::default(),
            plan,
            resolved: plan,
            shift: 0,
            align: AlignState::default(),
            stream_align: stream::GrainAlign::default(),
            declick: UnderrunDeclick::new(),
            length,
            output_rate,
            pitch: None,
        }
    }

    /// The plan being played.
    pub fn plan(&self) -> &StretchPlan {
        &self.plan
    }

    /// Replaces the plan (a tempo change under a tempo map, an edit of the ratio). The grain
    /// alignment starts over when the grain layout changed. The time map stays (it was built
    /// for the plan's play start, trims and loop). Real-time safe.
    pub fn set_plan(&mut self, plan: StretchPlan) {
        self.resolved = plan;
        self.play(plan);
    }

    /// The time map the reader plays its warp markers with (`None`: none).
    pub fn time_map(&self) -> Option<&Arc<WarpTimeMap>> {
        self.warp.as_ref()
    }

    /// Replaces the time map (a marker edit, built off the audio thread with
    /// [`WarpTimeMap::build`]) and returns the old one: the caller retires it off the audio
    /// thread (it must not be dropped there). The grains start over at the next frame.
    /// Real-time safe.
    #[must_use = "the old map must be retired off the audio thread"]
    pub fn set_time_map(&mut self, warp: Option<Arc<WarpTimeMap>>) -> Option<Arc<WarpTimeMap>> {
        self.heads = MappedGrains::default();
        core::mem::replace(&mut self.warp, warp)
    }

    /// Plays `plan`; the grain alignment starts over when its grain layout differs (a new source
    /// hop or base).
    fn play(&mut self, plan: StretchPlan) {
        let layout = plan.grains != self.plan.grains || (plan.base - self.plan.base).abs() > 0.5;
        if layout {
            self.align = AlignState::default();
            self.stream_align = stream::GrainAlign::default();
        }
        // The heads of the time-mapped path depend on the loop too.
        let (a, b) = (&plan.map, &self.plan.map);
        let same_loop = a.looping == b.looping
            && a.ping_pong == b.ping_pong
            && a.loop_start == b.loop_start
            && a.loop_end == b.loop_end;
        if layout || !same_loop {
            self.heads = MappedGrains::default();
        }
        self.plan = plan;
    }

    fn channels(&self) -> usize {
        match &self.input {
            Input::Resident(buffer) => buffer.num_channels().min(2),
            Input::Streamed(store) => store.channels(),
            Input::Missing { channels } => *channels,
        }
    }

    /// Reads `out.frames()` frames from clip frame `position` on; `shift` is the musical shift
    /// of the block under a tempo map (0 without one). Frames outside
    /// `0..length` and frames whose source position is outside the trims are silence. Writes
    /// `min(out channels, source channels, 2)` channels and zeroes the others. Returns the
    /// number of frames inside the clip. Real-time safe.
    pub fn render(&mut self, position: i64, shift: i64, out: &mut AudioViewMut<'_>) -> usize {
        self.render_status(position, shift, out).valid_frames
    }

    /// [`render`](Self::render), with whether a streamed input had frames missing.
    fn render_status(
        &mut self,
        position: i64,
        shift: i64,
        out: &mut AudioViewMut<'_>,
    ) -> ReadStatus {
        out.clear();
        let channels = self.channels().min(out.num_channels());
        if channels == 0 {
            return ReadStatus::default();
        }
        let plan = self.plan;
        let length = i64::try_from(self.length).unwrap_or(i64::MAX);
        let aligned = plan.pitch_locked && plan.grains.search_radius > 0;
        let markers = &self.markers;
        let pitch = self.pitch.as_deref();
        let warp = mapped(self.warp.as_deref(), &plan);
        let heads = &mut self.heads;
        match &mut self.input {
            Input::Resident(buffer) => {
                let left = buffer.channel(0);
                let right = buffer.channel(usize::from(buffer.num_channels() > 1));
                let source = StretchSource {
                    left,
                    right,
                    start: plan.source_start,
                    end: plan.source_end,
                };
                let align = &mut self.align;
                let frames = out.frames();
                let valid = render_frames(
                    &plan,
                    markers,
                    pitch,
                    length,
                    position,
                    shift,
                    channels,
                    out,
                    0..frames,
                    |channel, at| {
                        let data = if channel == 0 { left } else { right };
                        read_source(&plan, data, at)
                    },
                    |time, local_ratio| match warp {
                        Some(warp) => {
                            heads.positions(&plan, warp, aligned, time, local_ratio, |r, n| {
                                find_alignment(
                                    left,
                                    right,
                                    r,
                                    n,
                                    plan.grains.search_radius,
                                    plan.grains.compare_length,
                                    plan.source_start,
                                    plan.source_end,
                                    plan.grains.fine,
                                )
                            })
                        }
                        None => grain_positions(
                            &plan.grains,
                            aligned.then_some(&mut *align),
                            &source,
                            plan.base,
                            time,
                            local_ratio,
                        ),
                    },
                );
                ReadStatus {
                    valid_frames: valid,
                    underrun: false,
                }
            }
            Input::Streamed(store) => {
                let margin = stream_margin(&plan);
                let mut status = ReadStatus::default();
                let frames = out.frames();
                let mut from = 0usize;
                while from < frames {
                    let to = (from + STREAM_CHUNK).min(frames);
                    let clusters = chunk_clusters(
                        &plan,
                        markers,
                        warp,
                        pitch,
                        length,
                        position,
                        shift,
                        from..to,
                    );
                    if !store.ensure(&clusters, margin, &plan) {
                        // Not loaded yet: silence for the chunk (the declick shapes it).
                        status.underrun = true;
                        status.valid_frames += in_clip(length, position, from..to);
                        from = to;
                        continue;
                    }
                    let view = store.frames();
                    let align = &mut self.stream_align;
                    status.valid_frames += render_frames(
                        &plan,
                        markers,
                        pitch,
                        length,
                        position,
                        shift,
                        channels,
                        out,
                        from..to,
                        |channel, at| view.sample(channel, at, &plan),
                        |time, local_ratio| match warp {
                            Some(warp) => {
                                heads.positions(&plan, warp, aligned, time, local_ratio, |r, n| {
                                    view.align(r, n, &plan)
                                })
                            }
                            None => view.grains(
                                &plan,
                                aligned.then_some(&mut *align),
                                time,
                                local_ratio,
                            ),
                        },
                    );
                    from = to;
                }
                // The disk threads go on from where the next block reads.
                let next = position.saturating_add(i64::try_from(frames).unwrap_or(0));
                let at = source_frame_at(&plan, markers, warp, pitch, next, shift);
                store.hint(at, &plan);
                status
            }
            Input::Missing { .. } => ReadStatus {
                valid_frames: in_clip(length, position, 0..out.frames()),
                underrun: false,
            },
        }
    }
}

/// The time map when `plan` plays the markers through it (pitch-locked and time-mapped).
fn mapped<'a>(warp: Option<&'a WarpTimeMap>, plan: &StretchPlan) -> Option<&'a WarpTimeMap> {
    warp.filter(|_| plan.pitch_locked && plan.time_mapped)
}

/// The source frame the read head is at for clip-timeline frame `time` (grain alignment
/// left out), mapped by the loop and reverse settings.
fn source_frame_at(
    plan: &StretchPlan,
    markers: &[WarpMarker],
    warp: Option<&WarpTimeMap>,
    pitch: Option<&ClipPitchWarp>,
    frame: i64,
    shift: i64,
) -> i64 {
    let time = frame.saturating_add(shift) as f64;
    let at = if plan.pitch_locked {
        let hop = plan.grains.output_hop;
        let grain = (time / hop).floor();
        let phase = time - grain * hop;
        let head = warp.map_or(
            plan.base + grain * hop * plan.grains.sample_rate_ratio,
            |w| w.head(plan, grain * hop * plan.grains.sample_rate_ratio),
        );
        plan.map.map(
            head + phase * local_ratio_at(plan, pitch, frame),
            plan.source_start,
            plan.source_end,
        )
    } else {
        plan.source_position(markers, tape_time(pitch, time)).0
    };
    at.floor() as i64
}

/// Output frames of `range` (offsets from clip frame `position`) inside the clip.
fn in_clip(length: i64, position: i64, range: core::ops::Range<usize>) -> usize {
    range
        .filter(|&i| {
            i64::try_from(i)
                .ok()
                .and_then(|i| position.checked_add(i))
                .is_some_and(|frame| frame >= 0 && frame < length)
        })
        .count()
}

/// The source positions output frames `range` (offsets from clip frame `position`) read,
/// before grain alignment (the caller widens the ranges by the search radius): grains,
/// plain reads and the loop seam.
#[allow(clippy::too_many_arguments, reason = "the read loop's inputs")]
fn chunk_clusters(
    plan: &StretchPlan,
    markers: &[WarpMarker],
    warp: Option<&WarpTimeMap>,
    pitch: Option<&ClipPitchWarp>,
    length: i64,
    position: i64,
    shift: i64,
    range: core::ops::Range<usize>,
) -> stream::Clusters {
    let mut clusters = stream::Clusters::default();
    let map = |at: f64| plan.map.map(at, plan.source_start, plan.source_end);
    for i in range {
        let Some(frame) = i64::try_from(i).ok().and_then(|i| position.checked_add(i)) else {
            break;
        };
        if frame < 0 || frame >= length {
            continue;
        }
        let time = frame.saturating_add(shift) as f64;
        let primary = if plan.pitch_locked {
            let cfg = &plan.grains;
            let hop = cfg.output_hop;
            let grain = (time / hop).floor();
            let phase = time - grain * hop;
            let source_hop = hop * cfg.sample_rate_ratio;
            let local_ratio = local_ratio_at(plan, pitch, frame);
            let head = |grain: f64| {
                warp.map_or(plan.base + grain * source_hop, |w| {
                    w.head(plan, grain * source_hop)
                })
            };
            let primary = map(head(grain) + phase * local_ratio);
            if grain > 0.0 {
                clusters.add(map(head(grain - 1.0) + (phase + hop) * local_ratio));
            }
            primary
        } else {
            plan.source_position(markers, tape_time(pitch, time)).0
        };
        clusters.add(primary);
        if let Some((seam, _)) = plan.seam(primary) {
            clusters.add(seam);
        }
    }
    clusters
}

/// Reads `data` at source position `at` with the plan's interpolation inside its trims.
fn read_source(plan: &StretchPlan, data: &[f32], at: f64) -> f32 {
    if plan.cubic {
        read_cubic(data, at, plan.source_start, plan.source_end)
    } else {
        read_linear(data, at, plan.source_start, plan.source_end)
    }
}

/// The stretch of output frames `range` of `out` (offsets from clip frame `position`):
/// `sample(channel, position)` reads the source, `grains(time)` places the grains of the
/// pitch-locked path. Returns the frames inside the clip.
#[allow(clippy::too_many_arguments, reason = "one read loop for both inputs")]
fn render_frames(
    plan: &StretchPlan,
    markers: &[WarpMarker],
    pitch: Option<&ClipPitchWarp>,
    length: i64,
    position: i64,
    shift: i64,
    channels: usize,
    out: &mut AudioViewMut<'_>,
    range: core::ops::Range<usize>,
    sample: impl Fn(usize, f64) -> f32,
    mut grains: impl FnMut(f64, f64) -> GrainPositions,
) -> usize {
    let inside =
        |position: f64| position >= plan.source_start as f64 && position < plan.source_end as f64;
    let mut valid = 0usize;
    for i in range {
        let Some(frame) = i64::try_from(i).ok().and_then(|i| position.checked_add(i)) else {
            break;
        };
        if frame < 0 || frame >= length {
            continue;
        }
        valid += 1;
        let output_time = frame.saturating_add(shift) as f64;
        let (primary, secondary, mut primary_weight, mut secondary_weight, gain) =
            if plan.pitch_locked {
                let grains = grains(output_time, local_ratio_at(plan, pitch, frame));
                (
                    plan.map
                        .map(grains.primary, plan.source_start, plan.source_end),
                    plan.map
                        .map(grains.secondary, plan.source_start, plan.source_end),
                    grains.primary_weight,
                    grains.secondary_weight,
                    1.0,
                )
            } else {
                let (position, gain) = plan.source_position(markers, tape_time(pitch, output_time));
                (position, 0.0, 1.0, 0.0, gain)
            };
        let primary_valid = inside(primary);
        let secondary_valid = secondary_weight > 0.0 && inside(secondary);
        if !primary_valid && !secondary_valid {
            continue;
        }
        // Near the trims one grain may be missing: the other one carries the sample.
        let sum = if primary_valid { primary_weight } else { 0.0 }
            + if secondary_valid {
                secondary_weight
            } else {
                0.0
            };
        if sum > 0.000_001 {
            primary_weight = if primary_valid {
                primary_weight / sum
            } else {
                0.0
            };
            secondary_weight = if secondary_valid {
                secondary_weight / sum
            } else {
                0.0
            };
        }
        let seam = plan.seam(primary);
        for channel in 0..channels {
            let mut value = 0.0f32;
            if primary_valid {
                value += primary_weight * sample(channel, primary);
            }
            if secondary_valid {
                value += secondary_weight * sample(channel, secondary);
            }
            if let Some((seam_position, weight)) = seam {
                value = value * (1.0 - weight) + sample(channel, seam_position) * weight;
            }
            if let Some(slot) = out.channel_mut(channel).get_mut(i) {
                *slot = value * gain;
            }
        }
    }
    valid
}

impl ClipReader for StretchedSource {
    /// The clip as a source at the output rate: its length is the clip's length.
    fn info(&self) -> SourceInfo {
        SourceInfo {
            sample_rate: self.output_rate,
            channels: self.channels(),
            frames: self.length,
        }
    }

    fn read(&mut self, position: i64, out: &mut AudioViewMut<'_>) -> ReadStatus {
        let status = self.render_status(position, self.shift, out);
        if matches!(self.input, Input::Streamed(_)) {
            self.declick.process(position, out, status);
        }
        status
    }

    /// A clip that follows the tempo re-times its plan for `bpm` and reads with `shift`; a clip
    /// at a fixed speed ignores both.
    fn follow_tempo(&mut self, bpm: f64, shift: i64) {
        if self.resolved.tempo_follow.is_some() {
            let plan = self.resolved.at_tempo(bpm);
            self.play(plan);
            self.shift = shift;
        }
    }

    /// A streamed input loads the source frames of the range's first chunk into its windows.
    fn ready(&mut self, position: i64, frames: usize) -> bool {
        let Input::Streamed(store) = &mut self.input else {
            return true;
        };
        let length = i64::try_from(self.length).unwrap_or(i64::MAX);
        let warp = mapped(self.warp.as_deref(), &self.plan);
        let clusters = chunk_clusters(
            &self.plan,
            &self.markers,
            warp,
            self.pitch.as_deref(),
            length,
            position,
            self.shift,
            0..frames.min(STREAM_CHUNK),
        );
        let margin = stream_margin(&self.plan);
        let ready = store.ensure(&clusters, margin, &self.plan);
        if !ready {
            let at = source_frame_at(
                &self.plan,
                &self.markers,
                warp,
                self.pitch.as_deref(),
                position,
                self.shift,
            );
            store.hint(at, &self.plan);
        }
        ready
    }

    /// A streamed input waits for the source frames of the range, chunk by chunk, and loads
    /// them into its windows. Not real-time safe (offline renders).
    fn wait_ready(&mut self, position: i64, frames: usize, timeout: Duration) -> bool {
        let Input::Streamed(store) = &mut self.input else {
            return true;
        };
        let length = i64::try_from(self.length).unwrap_or(i64::MAX);
        let margin = stream_margin(&self.plan);
        let warp = mapped(self.warp.as_deref(), &self.plan);
        let mut ready = true;
        let mut from = 0usize;
        while from < frames {
            let to = (from + STREAM_CHUNK).min(frames);
            let clusters = chunk_clusters(
                &self.plan,
                &self.markers,
                warp,
                self.pitch.as_deref(),
                length,
                position,
                self.shift,
                from..to,
            );
            ready &= store.wait_and_ensure(&clusters, margin, &self.plan, timeout);
            from = to;
        }
        ready
    }

    fn pitch_envelope_slot(&mut self) -> Option<&mut Option<Box<ClipPitchWarp>>> {
        Some(&mut self.pitch)
    }
}

/// The read speed of the grains at clip frame `frame`: the plan's, times the pitch envelope's
/// speed there (legacy: the envelope bends the pitch of a pitch-locked clip, not its length).
fn local_ratio_at(plan: &StretchPlan, pitch: Option<&ClipPitchWarp>, frame: i64) -> f64 {
    pitch.map_or(plan.local_ratio, |p| {
        plan.local_ratio * p.speed(frame as f64)
    })
}

/// The clip time a resampled clip reads at output time `time`: with a pitch envelope, the
/// integral of its speed (legacy: the envelope bends the read position of a resampled clip).
fn tape_time(pitch: Option<&ClipPitchWarp>, time: f64) -> f64 {
    pitch.map_or(time, |p| p.warped(time))
}

/// How far the source ranges of a chunk are widened: the grain search's reach and the cubic
/// read's neighbours.
fn stream_margin(plan: &StretchPlan) -> i64 {
    if plan.pitch_locked && plan.grains.search_radius > 0 {
        2 * i64::from(plan.grains.search_radius) + i64::from(plan.grains.compare_length) + 4
    } else {
        4
    }
}

/// A file a [`StretchedClipSource`] streams from disk.
#[derive(Clone)]
pub struct StreamedFile {
    /// The streamer whose disk threads decode it.
    pub streamer: Arc<ClipStreamer>,
    /// The file.
    pub path: PathBuf,
    /// How it is opened (streamed).
    pub options: OpenOptions,
    /// Its channels (1 or 2 are read).
    pub channels: usize,
    /// Shared by the sources of one clip across builds: each reader publishes where it reads,
    /// and a reader of a new build points the disk threads there before it plays (`-1`:
    /// nowhere yet).
    pub cursor: Arc<AtomicI64>,
}

impl core::fmt::Debug for StreamedFile {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StreamedFile")
            .field("path", &self.path)
            .field("channels", &self.channels)
            .finish_non_exhaustive()
    }
}

/// The audio a [`StretchedClipSource`] reads: decoded into memory, or streamed from disk.
#[derive(Clone)]
enum ClipInput {
    Resident(Arc<AudioBuffer>),
    Streamed(StreamedFile),
}

impl core::fmt::Debug for ClipInput {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Resident(buffer) => f
                .debug_tuple("Resident")
                .field(&buffer.num_channels())
                .finish(),
            Self::Streamed(file) => f.debug_tuple("Streamed").field(file).finish(),
        }
    }
}

/// A stretched, looped or warped clip as the media of a session clip: every reader it opens
/// is a [`StretchedSource`] over the same decoded audio (or over its own windows of the same
/// streamed file), under the plan resolved when the session was built.
///
/// The clip plays it with [`StretchedClipSource::playback_params`]: at the output rate, by
/// direct copy from the clip start, so gain, fades, envelopes, sampler modulation and pan
/// apply as for any clip while speed, pitch, trims, file offset, loop, reverse and warp come
/// from the plan. Under a tempo map a clip that follows the tempo is re-timed per segment
/// ([`ClipReader::follow_tempo`]).
#[derive(Debug, Clone)]
pub struct StretchedClipSource {
    input: ClipInput,
    markers: Arc<[WarpMarker]>,
    /// The markers as a time map, built once here and shared by the readers.
    warp: Option<Arc<WarpTimeMap>>,
    plan: StretchPlan,
    length: u64,
    output_rate: f64,
    failures: Arc<AtomicU64>,
}

impl StretchedClipSource {
    /// `buffer` (the whole decoded source) played under `plan` for a clip of `length` output
    /// frames at `output_rate`; `markers` are the clip's warp markers (a time-mapped plan
    /// builds its [`WarpTimeMap`] here: off the audio thread).
    pub fn new(
        buffer: Arc<AudioBuffer>,
        markers: Arc<[WarpMarker]>,
        plan: StretchPlan,
        length: u64,
        output_rate: f64,
    ) -> Self {
        Self {
            input: ClipInput::Resident(buffer),
            warp: WarpTimeMap::build(&markers, &plan).map(Arc::new),
            markers,
            plan,
            length,
            output_rate,
            failures: Arc::new(AtomicU64::new(0)),
        }
    }

    /// `file`, streamed from disk, played under `plan`; otherwise as [`new`](Self::new).
    /// Each reader opens the file again and keeps two windows of its frames (see
    /// [`StretchedSource`]).
    pub fn streamed(
        file: StreamedFile,
        markers: Arc<[WarpMarker]>,
        plan: StretchPlan,
        length: u64,
        output_rate: f64,
    ) -> Self {
        Self {
            input: ClipInput::Streamed(StreamedFile {
                channels: file.channels.clamp(1, 2),
                ..file
            }),
            warp: WarpTimeMap::build(&markers, &plan).map(Arc::new),
            markers,
            plan,
            length,
            output_rate,
            failures: Arc::new(AtomicU64::new(0)),
        }
    }

    /// The plan every reader starts with.
    pub fn plan(&self) -> &StretchPlan {
        &self.plan
    }

    /// The time map its readers play the warp markers with (`None`: none).
    pub fn time_map(&self) -> Option<&Arc<WarpTimeMap>> {
        self.warp.as_ref()
    }

    /// `true` when its readers stream the file from disk.
    pub fn is_streamed(&self) -> bool {
        matches!(self.input, ClipInput::Streamed(_))
    }

    /// Readers of a streamed file that could not be opened again (they play silence).
    pub fn open_failures(&self) -> u64 {
        self.failures.load(Ordering::Relaxed)
    }

    /// The parameters a clip plays this source with: `params` without what the plan already
    /// did (file offset, trims, reverse, pitch). A stretched source is never an unchanged
    /// render, so its boundary safety ramps stay on.
    pub fn playback_params(params: &AudioClipParams) -> AudioClipParams {
        AudioClipParams {
            file_offset_seconds: 0.0,
            trim_start: 0.0,
            trim_end: 1.0,
            reversed: false,
            pitch_enabled: false,
            pitch_semitones: 0.0,
            fine_tune_cents: 0.0,
            source_has_rendered_boundary_fades: false,
            ..*params
        }
    }

    fn channels(&self) -> usize {
        match &self.input {
            ClipInput::Resident(buffer) => buffer.num_channels().min(2),
            ClipInput::Streamed(file) => file.channels,
        }
    }
}

impl ClipSource for StretchedClipSource {
    fn stretch_plan(&self) -> Option<&StretchPlan> {
        Some(&self.plan)
    }

    /// The clip as a source at the output rate: its length is the clip's length.
    fn info(&self) -> SourceInfo {
        SourceInfo {
            sample_rate: self.output_rate,
            channels: self.channels(),
            frames: self.length,
        }
    }

    fn open(&self) -> Box<dyn ClipReader> {
        let markers = Arc::clone(&self.markers);
        let warp = self.warp.clone();
        match &self.input {
            ClipInput::Resident(buffer) => Box::new(StretchedSource::with_input(
                Input::Resident(Arc::clone(buffer)),
                markers,
                warp,
                self.plan,
                self.length,
                self.output_rate,
            )),
            ClipInput::Streamed(file) => {
                // Opens a file and allocates the windows: never on an audio thread.
                hyperion_rt::no_alloc::note_blocking_call();
                match file.streamer.open(&file.path, file.options) {
                    Ok(reader) => Box::new(StretchedSource::streamed_with(
                        reader,
                        Arc::clone(&file.cursor),
                        markers,
                        warp,
                        self.plan,
                        self.length,
                        self.output_rate,
                    )),
                    Err(_) => {
                        self.failures.fetch_add(1, Ordering::Relaxed);
                        Box::new(StretchedSource::with_input(
                            Input::Missing {
                                channels: file.channels,
                            },
                            markers,
                            warp,
                            self.plan,
                            self.length,
                            self.output_rate,
                        ))
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::float_cmp,
        clippy::unwrap_used,
        reason = "tests compare exact ratios and sample values"
    )]

    use super::*;

    const RATE: f64 = 48_000.0;

    fn info(frames: u64) -> SourceInfo {
        SourceInfo {
            sample_rate: RATE,
            channels: 1,
            frames,
        }
    }

    fn params(length_beats: f64) -> AudioClipParams {
        AudioClipParams {
            length_beats,
            ..AudioClipParams::default()
        }
    }

    /// A mono source whose sample `n` is `n`.
    fn ramp(frames: usize) -> Arc<AudioBuffer> {
        let mut buffer = AudioBuffer::new(1, frames);
        for (i, s) in buffer.channel_mut(0).iter_mut().enumerate() {
            *s = i as f32;
        }
        Arc::new(buffer)
    }

    fn sine(frames: usize, hz: f64) -> Arc<AudioBuffer> {
        let mut buffer = AudioBuffer::new(1, frames);
        for (i, s) in buffer.channel_mut(0).iter_mut().enumerate() {
            *s = (core::f64::consts::TAU * hz * i as f64 / RATE).sin() as f32;
        }
        Arc::new(buffer)
    }

    /// Renders `frames` frames of the clip in blocks of `block`.
    fn play(source: &mut StretchedSource, frames: usize, block: usize) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames);
        let mut buffer = AudioBuffer::new(1, block);
        let mut position = 0usize;
        while position < frames {
            let n = block.min(frames - position);
            buffer.set_frames(n);
            source.render(position as i64, 0, &mut buffer.view_mut());
            out.extend_from_slice(&buffer.channel(0)[..n]);
            position += n;
        }
        out
    }

    fn reader(
        buffer: &Arc<AudioBuffer>,
        params: &AudioClipParams,
        stretch: &ClipStretchParams,
        length: u64,
    ) -> StretchedSource {
        let plan = StretchPlan::resolve(
            params,
            stretch,
            &info(buffer.frames() as u64),
            120.0,
            RATE,
            false,
        );
        StretchedSource::new(
            Arc::clone(buffer),
            stretch.warp_markers.clone().into(),
            plan,
            length,
            RATE,
        )
    }

    #[test]
    fn tempo_sync_reads_by_the_tempo_ratio() {
        let mut stretch = ClipStretchParams {
            use_time_stretch: true,
            tempo_sync: true,
            source_bpm: 100.0,
            ..ClipStretchParams::default()
        };
        // Project faster than the material: the source runs through faster.
        assert_eq!(stretch.target_tempo(120.0), 120.0);
        assert!((stretch.duration_ratio(120.0) - 100.0 / 120.0).abs() < 1e-12);
        assert!((stretch.source_read_ratio(120.0, RATE, RATE) - 1.2).abs() < 1e-12);
        // A target of its own.
        stretch.follow_project_tempo = false;
        stretch.target_bpm = 140.0;
        assert!((stretch.source_read_ratio(120.0, RATE, RATE) - 1.4).abs() < 1e-12);
        // An invalid target falls back to the project, an invalid project to 120.
        stretch.target_bpm = 10.0;
        assert_eq!(stretch.target_tempo(90.0), 90.0);
        assert_eq!(stretch.target_tempo(0.0), 120.0);
        // Without a valid source tempo the manual ratio counts.
        stretch.source_bpm = 0.0;
        stretch.stretch_ratio = 2.0;
        assert_eq!(stretch.duration_ratio(120.0), 2.0);
        stretch.stretch_ratio = f64::NAN;
        assert_eq!(stretch.duration_ratio(120.0), 1.0);

        let synced = ClipStretchParams {
            use_time_stretch: true,
            tempo_sync: true,
            source_bpm: 100.0,
            ..ClipStretchParams::default()
        };
        let plan = StretchPlan::resolve(&params(4.0), &synced, &info(96_000), 120.0, RATE, false);
        assert!((plan.speed_ratio - 1.2).abs() < 1e-12);
        assert_eq!(plan.local_ratio, 1.0);
        assert!(plan.pitch_locked && plan.time_warped && plan.cubic);
        assert!(!plan.is_plain());
    }

    #[test]
    fn a_manual_stretch_fits_the_trimmed_source_to_the_clip() {
        let mut stretch = ClipStretchParams {
            use_time_stretch: true,
            ..ClipStretchParams::default()
        };
        // One second of source over four beats at 120 bpm (two seconds): half speed.
        let plan = StretchPlan::resolve(&params(4.0), &stretch, &info(48_000), 120.0, RATE, false);
        assert!((plan.speed_ratio - 0.5).abs() < 1e-12);
        assert!(plan.pitch_locked);
        // The reference length keeps the speed when the clip itself is trimmed.
        stretch.reference_length_beats = 4.0;
        let trimmed =
            StretchPlan::resolve(&params(1.0), &stretch, &info(48_000), 120.0, RATE, false);
        assert!((trimmed.speed_ratio - 0.5).abs() < 1e-12);
        // Tape mode: the same speed, read plainly (pitch follows), tape speed on top.
        stretch.preserve_pitch = false;
        stretch.varispeed = 2.0;
        let tape = StretchPlan::resolve(&params(1.0), &stretch, &info(48_000), 120.0, RATE, false);
        assert!(!tape.pitch_locked);
        assert!((tape.direct_ratio - 1.0).abs() < 1e-12);
        stretch.varispeed = 100.0;
        assert_eq!(stretch.varispeed_factor(), MAX_VARISPEED);
        stretch.varispeed = -1.0;
        assert_eq!(stretch.varispeed_factor(), 1.0);
        // Pattern clips never stretch; an unstretched clip at its native rate is plain.
        let plain = StretchPlan::resolve(
            &params(4.0),
            &ClipStretchParams::default(),
            &info(48_000),
            120.0,
            RATE,
            false,
        );
        assert!(plain.is_plain() && !plain.cubic);
        assert_eq!(plain.direct_ratio, 1.0);
    }

    #[test]
    fn a_plain_plan_reads_the_source_from_its_offset() {
        let buffer = ramp(48_000);
        let clip = AudioClipParams {
            trim_start: 0.25,
            trim_end: 0.5,
            file_offset_seconds: 0.125,
            ..params(1.0)
        };
        let mut source = reader(&buffer, &clip, &ClipStretchParams::default(), 7_000);
        assert_eq!(source.plan().base, 18_000.0);
        let out = play(&mut source, 7_000, 64);
        // From frame 18000 to the trim end at 24000, silence behind it.
        for (i, s) in out.iter().enumerate() {
            let expected = if i < 6_000 { (18_000 + i) as f32 } else { 0.0 };
            assert_eq!(*s, expected, "frame {i}");
        }
        // Outside the clip nothing plays.
        let mut block = AudioBuffer::new(2, 8);
        block.view_mut().fill(7.0);
        assert_eq!(source.render(-4, 0, &mut block.view_mut()), 4);
        assert_eq!(&block.channel(0)[..5], &[0.0, 0.0, 0.0, 0.0, 18_000.0]);
        // A mono source fills one channel; the other is zeroed.
        assert!(block.channel(1).iter().all(|s| *s == 0.0));
        assert_eq!(source.render(6_998, 0, &mut block.view_mut()), 2);
        assert_eq!(source.info().frames, 7_000);
    }

    #[test]
    fn a_loop_wraps_and_a_ping_pong_loop_turns_around() {
        let buffer = ramp(1_000);
        let mut stretch = ClipStretchParams {
            loop_enabled: true,
            loop_start: 0.1,
            loop_end: 0.2,
            ..ClipStretchParams::default()
        };
        let mut source = reader(&buffer, &params(1.0), &stretch, 400);
        assert_eq!(
            (source.plan().map.loop_start, source.plan().map.loop_end),
            (100, 200)
        );
        let out = play(&mut source, 400, 100);
        assert_eq!(out[150], 150.0);
        assert_eq!(out[199], 199.0);
        assert_eq!(out[200], 100.0);
        assert_eq!(out[399], 199.0);

        stretch.ping_pong = true;
        let mut source = reader(&buffer, &params(1.0), &stretch, 400);
        let out = play(&mut source, 400, 100);
        assert_eq!(out[199], 199.0);
        // The turn touches the loop end frame itself (legacy mapping), then runs back down.
        assert_eq!(out[200], 200.0);
        assert_eq!(out[201], 199.0);
        assert_eq!(out[250], 150.0);
        assert_eq!(out[300], 100.0);
        assert_eq!(out[350], 150.0);

        // Reversed without a loop: from the trim end down.
        let clip = AudioClipParams {
            reversed: true,
            ..params(1.0)
        };
        let mut source = reader(&buffer, &clip, &ClipStretchParams::default(), 10);
        assert_eq!(play(&mut source, 3, 3), [999.0, 998.0, 997.0]);

        // Loop bounds stay inside the trims and at least one frame long.
        stretch.loop_start = 0.9;
        stretch.loop_end = 0.1;
        let clip = AudioClipParams {
            trim_end: 0.5,
            ..params(1.0)
        };
        let plan = StretchPlan::resolve(&clip, &stretch, &info(1_000), 120.0, RATE, false);
        assert_eq!((plan.map.loop_start, plan.map.loop_end), (499, 500));
    }

    #[test]
    fn the_loop_seam_fades_into_the_loop_start() {
        let buffer = ramp(1_000);
        let stretch = ClipStretchParams {
            loop_enabled: true,
            loop_start: 0.2,
            loop_end: 0.4,
            loop_crossfade: 0.125,
            ..ClipStretchParams::default()
        };
        let mut source = reader(&buffer, &params(1.0), &stretch, 600);
        // An eighth of the 200 frame loop.
        assert_eq!(source.plan().loop_crossfade, 25.0);
        let out = play(&mut source, 600, 128);
        assert_eq!(out[374], 374.0);
        // Inside the fade (375..400) the loop start material comes in linearly.
        for (i, got) in out.iter().enumerate().take(400).skip(375) {
            let weight = (i - 375) as f32 / 25.0;
            let expected = i as f32 * (1.0 - weight) + (200 + i - 375) as f32 * weight;
            assert!((*got - expected).abs() < 1e-3, "frame {i}");
        }
        assert_eq!(out[400], 200.0);

        // At most a quarter of the loop; a warped clip gets at least the 2 ms declick.
        let wide = ClipStretchParams {
            loop_crossfade: 0.9,
            ..stretch.clone()
        };
        let plan = StretchPlan::resolve(&params(1.0), &wide, &info(1_000), 120.0, RATE, false);
        assert_eq!(plan.loop_crossfade, 50.0);
        let pitched = AudioClipParams {
            pitch_semitones: 12.0,
            ..params(1.0)
        };
        let none = ClipStretchParams {
            loop_crossfade: 0.0,
            loop_start: 0.0,
            loop_end: 1.0,
            ..stretch.clone()
        };
        let plan = StretchPlan::resolve(&pitched, &none, &info(48_000), 120.0, RATE, false);
        assert_eq!(plan.loop_crossfade, 96.0);
        let plan = StretchPlan::resolve(&params(1.0), &none, &info(48_000), 120.0, RATE, false);
        assert_eq!(plan.loop_crossfade, 0.0);
        // No seam fade for ping-pong loops.
        let turning = ClipStretchParams {
            ping_pong: true,
            ..stretch
        };
        let plan = StretchPlan::resolve(&params(1.0), &turning, &info(1_000), 120.0, RATE, false);
        assert_eq!(plan.loop_crossfade, 0.0);
    }

    #[test]
    fn warp_markers_move_slices_and_shape_their_edges() {
        let rate = 1_000.0;
        // The hit at source 0.5 s is heard at 0.25 s; the one at 1.0 s stays.
        let markers = [
            WarpMarker {
                clip_seconds: 0.25,
                source_seconds: 0.5,
            },
            WarpMarker {
                clip_seconds: 1.0,
                source_seconds: 1.0,
            },
        ];
        // In front of the first marker the clip plays unwarped (it would fade out only right
        // before the first hit's material at source 0.5 s, which the pre-roll never reaches).
        let pre = slice_position(&markers, 100.0, rate, 5.0);
        assert_eq!((pre.primary, pre.gain), (100.0, 1.0));
        let late = slice_position(&markers, 249.0, rate, 5.0);
        assert_eq!((late.primary, late.gain), (249.0, 1.0));
        // The first slice: 250 frames ahead, with a 1 ms fade-in.
        let start = slice_position(&markers, 250.0, rate, 5.0);
        assert_eq!((start.primary, start.gain), (500.0, 0.0));
        let half = slice_position(&markers, 250.5, rate, 5.0);
        assert_eq!((half.primary, half.gain), (500.5, 0.5));
        let body = slice_position(&markers, 400.0, rate, 5.0);
        assert_eq!((body.primary, body.gain), (650.0, 1.0));
        // Held past its material (source 1.0 s is the next hit): faded out, not a flam.
        let tail = slice_position(&markers, 748.0, rate, 5.0);
        assert_eq!(tail.primary, 998.0);
        assert!((tail.gain - 0.4).abs() < 1e-6);
        let gone = slice_position(&markers, 800.0, rate, 5.0);
        assert_eq!(gone.gain, 0.0);
        // The last slice has no end.
        let last = slice_position(&markers, 1_500.0, rate, 5.0);
        assert_eq!((last.primary, last.gain), (1_500.0, 1.0));
        assert_eq!(slice_position(&[], 7.0, rate, 5.0).primary, 7.0);

        // Moving the play start keeps every hit where it was heard.
        let shifted = shifted_markers(&markers, 0.5);
        assert_eq!(shifted.len(), 2);
        assert!((shifted[0].clip_seconds).abs() < 1e-12);
        assert!((shifted[0].source_seconds - 0.25).abs() < 1e-12);
        assert!((shifted[1].clip_seconds - 0.5).abs() < 1e-12);
        assert!((shifted[1].source_seconds - 0.5).abs() < 1e-12);
        assert_eq!(shifted_markers(&markers, 0.0), markers.to_vec());

        // Through the plan and the reader: the warped position, scaled by the slice gain.
        let buffer = ramp(48_000);
        let stretch = ClipStretchParams {
            warp_markers: vec![WarpMarker {
                clip_seconds: 0.25,
                source_seconds: 0.5,
            }],
            ..ClipStretchParams::default()
        };
        let mut source = reader(&buffer, &params(4.0), &stretch, 48_000);
        assert!(source.plan().warped);
        let out = play(&mut source, 20_000, 512);
        assert_eq!(out[100], 100.0);
        assert_eq!(out[12_000], 0.0);
        assert_eq!(out[12_100], 24_100.0);
        // A loop switches the markers off.
        let looped = ClipStretchParams {
            loop_enabled: true,
            ..stretch
        };
        let plan = StretchPlan::resolve(&params(4.0), &looped, &info(48_000), 120.0, RATE, false);
        assert!(!plan.warped);
    }

    /// Upward zero crossings of `samples`.
    fn crossings(samples: &[f32]) -> usize {
        samples
            .windows(2)
            .filter(|w| w[0] <= 0.0 && w[1] > 0.0)
            .count()
    }

    #[test]
    fn a_pitch_locked_stretch_changes_the_length_and_keeps_the_pitch() {
        // One second of 440 Hz over two seconds.
        let buffer = sine(48_000, 440.0);
        let stretch = ClipStretchParams {
            use_time_stretch: true,
            ..ClipStretchParams::default()
        };
        let mut source = reader(&buffer, &params(4.0), &stretch, 96_000);
        assert!(source.plan().pitch_locked);
        assert!((source.plan().speed_ratio - 0.5).abs() < 1e-12);
        let out = play(&mut source, 96_000, 512);
        // Twice as long at the same pitch: about 880 cycles, at full level to the end.
        let cycles = crossings(&out[..94_000]);
        assert!((845..=880).contains(&cycles), "{cycles}");
        let level = |range: core::ops::Range<usize>| {
            out[range].iter().fold(0.0f32, |acc, s| acc.max(s.abs()))
        };
        assert!(level(10_000..20_000) > 0.8 && level(80_000..90_000) > 0.8);

        // The block size does not change a sample.
        for block in [64usize, 100, 1] {
            let mut again = reader(&buffer, &params(4.0), &stretch, 96_000);
            let frames = if block == 1 { 4_000 } else { 96_000 };
            assert_eq!(play(&mut again, frames, block), out[..frames], "{block}");
        }

        // A new plan with another grain layout starts the alignment over and keeps playing.
        let mut slower = reader(&buffer, &params(8.0), &stretch, 192_000);
        assert!(slower.plan().pitch_locked);
        let plan = *slower.plan();
        let mut source = reader(&buffer, &params(4.0), &stretch, 192_000);
        let _ = play(&mut source, 5_000, 512);
        source.set_plan(plan);
        assert_eq!(play(&mut source, 4_800, 512), play(&mut slower, 4_800, 512));
    }

    /// Legacy clip loop (`TrackProcessor`): the pitch envelope bends the pitch of a
    /// pitch-locked clip and keeps its length, and bends the read speed of a resampled one.
    #[test]
    fn the_pitch_envelope_bends_pitch_locked_pitch_and_tape_speed() {
        use crate::tempo::TempoMap;
        let tempo = TempoMap::constant(RATE, 120.0, hyperion_core::TimeSignature::COMMON);
        let octave = || {
            Some(Box::new(
                ClipPitchWarp::new(&[(0.0, 12.0)], 0.0, 0, &tempo).unwrap(),
            ))
        };
        let buffer = sine(48_000, 440.0);
        let locked = ClipStretchParams {
            use_time_stretch: true,
            ..ClipStretchParams::default()
        };
        let mut plain = reader(&buffer, &params(4.0), &locked, 96_000);
        let mut bent = reader(&buffer, &params(4.0), &locked, 96_000);
        *bent.pitch_envelope_slot().unwrap() = octave();
        let (plain, bent) = (play(&mut plain, 96_000, 512), play(&mut bent, 96_000, 512));
        // An octave up over the same two seconds, at full level to the end.
        let ratio = crossings(&bent[..94_000]) as f64 / crossings(&plain[..94_000]) as f64;
        assert!((1.9..=2.1).contains(&ratio), "{ratio}");
        let level = bent[80_000..90_000]
            .iter()
            .fold(0.0f32, |acc, s| acc.max(s.abs()));
        assert!(level > 0.5, "{level}");

        // A resampled (tape) stretch reads twice as fast: the second of source is through
        // after half the time it takes without the envelope.
        let tape = ClipStretchParams {
            preserve_pitch: false,
            ..locked
        };
        let mut plain = reader(&buffer, &params(4.0), &tape, 96_000);
        assert!(!plain.plan().pitch_locked);
        let mut bent = reader(&buffer, &params(4.0), &tape, 96_000);
        *bent.pitch_envelope_slot().unwrap() = octave();
        let (plain, bent) = (play(&mut plain, 96_000, 512), play(&mut bent, 96_000, 512));
        let ratio = crossings(&bent[..40_000]) as f64 / crossings(&plain[..40_000]) as f64;
        assert!((1.95..=2.05).contains(&ratio), "{ratio}");
        let tail = |s: &[f32]| s.iter().fold(0.0f32, |acc, v| acc.max(v.abs()));
        assert!(tail(&plain[60_000..90_000]) > 0.5);
        assert!(
            tail(&bent[60_000..90_000]) < 1e-6,
            "the source ran out at 1 s"
        );
    }

    #[test]
    fn the_reader_looks_like_a_source_at_the_output_rate() {
        let buffer = ramp(1_000);
        let mut source = reader(&buffer, &params(1.0), &ClipStretchParams::default(), 300);
        assert_eq!(
            source.info(),
            SourceInfo {
                sample_rate: RATE,
                channels: 1,
                frames: 300
            }
        );
        let mut block = AudioBuffer::new(1, 8);
        let status = source.read(296, &mut block.view_mut());
        assert_eq!(status.valid_frames, 4);
        assert!(!status.underrun);
        assert_eq!(
            block.channel(0),
            [296.0, 297.0, 298.0, 299.0, 0.0, 0.0, 0.0, 0.0]
        );
        assert_eq!(StretchMode::from_int(9), StretchMode::LowLatencyPreview);
        assert_eq!(StretchMode::from_int(-3), StretchMode::Off);
        assert!(is_valid_clip_tempo(40.0) && !is_valid_clip_tempo(39.9));
        assert!(!is_valid_clip_tempo(f64::NAN));
    }

    #[test]
    fn a_session_clip_plays_the_stretched_source_by_direct_copy() {
        use crate::clip::{ClipPlayback, ClipRenderer};
        use crate::tempo::TempoMap;

        // One beat at 120 bpm (24 000 frames) looping the first quarter of a 1 000-frame ramp.
        let clip = AudioClipParams {
            length_beats: 1.0,
            file_offset_seconds: 0.25,
            pitch_semitones: 7.0,
            source_has_rendered_boundary_fades: true,
            ..params(1.0)
        };
        let stretch = ClipStretchParams {
            loop_enabled: true,
            loop_end: 0.25,
            ..ClipStretchParams::default()
        };
        let plan = StretchPlan::resolve(
            &AudioClipParams {
                file_offset_seconds: 0.0,
                pitch_semitones: 0.0,
                ..clip
            },
            &stretch,
            &info(1_000),
            120.0,
            RATE,
            false,
        );
        assert!(!plan.is_plain());
        let source = StretchedClipSource::new(ramp(1_000), Arc::from([]), plan, 24_000, RATE);
        assert_eq!(source.info().frames, 24_000);
        assert_eq!(source.info().sample_rate, RATE);

        let playback = StretchedClipSource::playback_params(&clip);
        assert_eq!(playback.file_offset_seconds, 0.0);
        assert!(!playback.pitch_enabled && !playback.reversed);
        assert!(!playback.source_has_rendered_boundary_fades);
        assert_eq!((playback.trim_start, playback.trim_end), (0.0, 1.0));
        assert_eq!(playback.length_beats, clip.length_beats);

        let tempo = TempoMap::constant(RATE, 120.0, hyperion_core::TimeSignature::COMMON);
        let resolved = ClipPlayback::from_params(&playback, &source.info(), &tempo);
        assert!(resolved.is_direct_copy());
        assert_eq!(resolved.length, 24_000);

        let mut renderer = ClipRenderer::new(1, 512, 4.0);
        let mut reader = source.open();
        let mut out = AudioBuffer::new(1, 512);
        let status = renderer.render(&resolved, reader.as_mut(), 512, &mut out.view_mut());
        assert_eq!(status.frames, 512);
        for (i, sample) in out.channel(0).iter().enumerate() {
            assert_eq!(*sample, ((512 + i) % 250) as f32, "frame {i}");
        }
    }

    #[test]
    fn a_clip_that_follows_the_tempo_retimes_its_plan() {
        let synced = ClipStretchParams {
            use_time_stretch: true,
            tempo_sync: true,
            source_bpm: 100.0,
            ..ClipStretchParams::default()
        };
        let plan = StretchPlan::resolve(&params(4.0), &synced, &info(96_000), 120.0, RATE, false);
        assert!(plan.tempo_follow.is_some());
        // The tempo the plan was resolved at gives the same plan, bit for bit.
        let same = plan.at_tempo(120.0);
        assert_eq!(same.speed_ratio.to_bits(), plan.speed_ratio.to_bits());
        assert_eq!(same.direct_ratio.to_bits(), plan.direct_ratio.to_bits());
        assert_eq!(same.pitch_locked, plan.pitch_locked);
        assert_eq!(same.grains, plan.grains);
        // Twice the tempo, twice the speed; at the source tempo no grain stretch is needed.
        let fast = plan.at_tempo(240.0);
        assert!((fast.speed_ratio - 2.4).abs() < 1e-12);
        assert!((fast.direct_ratio - 2.4).abs() < 1e-12);
        assert!(fast.pitch_locked && fast.grains.sample_rate_ratio == fast.speed_ratio);
        let native = plan.at_tempo(100.0);
        assert!((native.speed_ratio - 1.0).abs() < 1e-12 && !native.pitch_locked);
        // An invalid tempo keeps the plan.
        assert_eq!(plan.at_tempo(f64::NAN).speed_ratio, plan.speed_ratio);

        // A fitted clip: one bar of source over four beats.
        let fitted = ClipStretchParams {
            use_time_stretch: true,
            ..ClipStretchParams::default()
        };
        let plan = StretchPlan::resolve(&params(4.0), &fitted, &info(96_000), 120.0, RATE, false);
        assert!((plan.speed_ratio - 1.0).abs() < 1e-12);
        assert!((plan.at_tempo(240.0).speed_ratio - 2.0).abs() < 1e-12);

        // A tape clip: the plain read ratio carries the pitch.
        let tape = ClipStretchParams {
            use_time_stretch: true,
            tempo_sync: true,
            source_bpm: 120.0,
            preserve_pitch: false,
            mode: StretchMode::ResampleTape,
            ..ClipStretchParams::default()
        };
        let pitched = AudioClipParams {
            pitch_semitones: 12.0,
            ..params(4.0)
        };
        let plan = StretchPlan::resolve(&pitched, &tape, &info(96_000), 120.0, RATE, false);
        let fast = plan.at_tempo(180.0);
        assert!(!fast.pitch_locked);
        assert!((fast.speed_ratio - 1.5).abs() < 1e-12);
        assert!((fast.direct_ratio - 3.0).abs() < 1e-12);
    }

    #[test]
    fn fixed_speed_clips_do_not_follow_the_tempo() {
        let own_target = ClipStretchParams {
            use_time_stretch: true,
            tempo_sync: true,
            source_bpm: 100.0,
            follow_project_tempo: false,
            target_bpm: 140.0,
            ..ClipStretchParams::default()
        };
        let looped = ClipStretchParams {
            loop_enabled: true,
            loop_end: 0.5,
            ..ClipStretchParams::default()
        };
        let stretched = ClipStretchParams {
            use_time_stretch: true,
            ..ClipStretchParams::default()
        };
        let pattern = AudioClipParams {
            pattern: true,
            ..params(4.0)
        };
        for (clip, stretch) in [
            (params(4.0), &own_target),
            (params(4.0), &looped),
            (pattern, &stretched),
        ] {
            let plan = StretchPlan::resolve(&clip, stretch, &info(96_000), 120.0, RATE, false);
            assert!(plan.tempo_follow.is_none());
            assert_eq!(plan.at_tempo(240.0).speed_ratio, plan.speed_ratio);
            let source = ramp(96_000);
            let mut fixed =
                StretchedSource::new(Arc::clone(&source), Arc::from([]), plan, 96_000, RATE);
            let mut told = StretchedSource::new(source, Arc::from([]), plan, 96_000, RATE);
            told.follow_tempo(240.0, 1_000);
            let mut a = AudioBuffer::new(1, 512);
            let mut b = AudioBuffer::new(1, 512);
            for block in 0..4 {
                let _ = fixed.read(block * 512, &mut a.view_mut());
                let _ = told.read(block * 512, &mut b.view_mut());
                assert_eq!(a.channel(0), b.channel(0));
            }
        }
    }
}
