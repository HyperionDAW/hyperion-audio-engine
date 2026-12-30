//! Audio clip playback: source readers, sample-rate/pitch interpolation, fades, gain and pan.
//!
//! Three layers:
//!
//! * [`ClipReader`] — real-time source access by integer source frame: files streamed from disk
//!   (`hyperion-audio-file`) and stretched sources implement it; [`MemoryClipReader`] plays fully decoded audio
//!   shared through an `Arc`.
//! * [`ClipPlayback`] — the clip resolved to the sample domain, built off the audio thread
//!   ([`ClipPlayback::from_params`] converts legacy project units with a
//!   [`TempoMap`](crate::tempo::TempoMap)).
//! * [`ClipRenderer`] — adds one clip's contribution for a block of the timeline into an output
//!   view. Allocation-, lock- and panic-free; its scratch buffer is allocated by
//!   [`ClipRenderer::new`].
//!
//! # Block-size independence
//!
//! Every output sample is a pure function of its absolute timeline position: the source position
//! is `source_start + source_offset + (timeline - start) * ratio` (mirrored for reverse), the
//! fade gain depends only on the frame inside the clip, and nothing is carried from one block to
//! the next. Rendering a range with any block partition is bit-identical (tested).
//!
//! # Legacy numerics
//!
//! * Read ratio = `sourceSR / outputSR * 2^((pitch + fine/100) / 12)`; the file offset is
//!   truncated to whole source frames; trims are normalised to the source length (`f32`).
//! * Reads outside `[source_start, source_end)` are silent. Direct copy when the ratio is exactly
//!   1 and the offset integral (not reversed); otherwise linear interpolation, or 4-point
//!   Catmull-Rom (neighbours clamped to the source range) for pitched / high-quality offline
//!   playback.
//! * Gain, then linear balance pan (see [`pan_balance`]); a mono source feeds every output
//!   channel; extra output channels use the right-channel gain; a mono output gets no pan.
//! * Fades and anti-click safety ramps: [`crate::fade`].
//!
//! # Done elsewhere
//!
//! Time-stretch, tempo-sync read ratios, varispeed, warp markers, loops and reverse inside
//! loops: a clip that needs them plays a
//! [`StretchedClipSource`](crate::clip_stretch::StretchedClipSource) by direct copy. Under a tempo
//! map such a source re-times itself ([`ClipReader::follow_tempo`]).
//! A muted clip renders nothing (legacy skips it before rendering).
//!
//! The sampler sections (ADSR, LFO, filter) and the clip gain/pan/pitch envelopes are in
//! [`ClipModulation`] and [`ClipEnvelopeDesc`]; per-clip FX chains and their tail pass belong to
//! the plan ([`TrackDesc::clip_chains`](crate::session::TrackDesc::clip_chains)).

mod declick;
mod file;
mod modulation;
mod params;
mod reader;
mod render;

pub use declick::{UNDERRUN_FADE_FRAMES, UnderrunDeclick};
pub use file::FileClipSource;
pub use modulation::{
    CLIP_GAIN_FLOOR_DB, CLIP_PITCH_RANGE, ClipEnvelopeDesc, ClipEnvelopesRt, ClipModState,
    ClipModulation, ClipModulationRt, ClipPitchWarp, ClipShaping,
};
pub use params::{AudioClipParams, ClipFadeSettings};
pub use reader::{ClipReader, MemoryClipReader, ReadStatus, SourceInfo};
pub use render::{ClipRenderer, RenderStatus, source_window, source_window_warped};

use crate::fade::ClipFades;

/// Interpolation used when the clip is not played by direct copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Interpolation {
    /// Two-point linear interpolation (legacy default).
    #[default]
    Linear,
    /// Four-point Catmull-Rom cubic, neighbours clamped to the source range (legacy choice for
    /// pitched, time-warped and high-quality offline playback).
    CatmullRom,
}

/// One audio clip resolved to the sample domain: plain data, built off the audio thread and read
/// by [`ClipRenderer::render`].
///
/// Positions are frames: `start`/`length` on the output timeline, `source_*` in the source.
/// The renderer tolerates any values (it never panics); out-of-range values simply render less.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipPlayback {
    /// Timeline sample where the clip starts.
    pub start: i64,
    /// Length on the timeline in samples (`<= 0` renders nothing).
    pub length: i64,
    /// First readable source frame (trim start). Clamped to `0..` when rendering.
    pub source_start: i64,
    /// One past the last readable source frame (trim end). Clamped to the source length when
    /// rendering.
    pub source_end: i64,
    /// Source frames between `source_start` and the frame heard at the clip start (legacy file
    /// offset). Fractional values are allowed (they disable the direct-copy path).
    pub source_offset: f64,
    /// Source frames advanced per timeline sample (finite, `> 0`; otherwise nothing renders).
    pub ratio: f64,
    /// Interpolation when not playing by direct copy.
    pub interpolation: Interpolation,
    /// Play the source range backwards: the clip start hears `source_end - 1 - source_offset`.
    pub reversed: bool,
    /// Linear clip gain.
    pub gain: f32,
    /// Balance pan `-1..=1` (clamped when rendering).
    pub pan: f32,
    /// Muted clips render nothing.
    pub muted: bool,
    /// Resolved fades and safety ramps.
    pub fades: ClipFades,
}

impl ClipPlayback {
    /// Timeline sample one past the clip's last sample.
    pub fn end(&self) -> i64 {
        self.start.saturating_add(self.length)
    }

    /// `true` when the renderer uses the bit-exact direct-copy path (ratio exactly 1, integral
    /// offset, forward playback).
    pub fn is_direct_copy(&self) -> bool {
        #[allow(
            clippy::float_cmp,
            reason = "the copy path is only exact for an exact unit ratio"
        )]
        let unit = self.ratio == 1.0;
        unit && !self.reversed
            && self.source_offset.fract() == 0.0
            && self.source_offset.abs() < 9.0e15
    }
}

/// Legacy linear balance pan law: `[left, right]` gains for `pan` in `-1..=1` (clamped). No centre
/// attenuation: left = 1 for pan <= 0 else 1 - pan; right = 1 for pan >= 0 else 1 + pan.
pub fn pan_balance(pan: f32) -> [f32; 2] {
    let pan = pan.clamp(-1.0, 1.0);
    [
        if pan > 0.0 { 1.0 - pan } else { 1.0 },
        if pan < 0.0 { 1.0 + pan } else { 1.0 },
    ]
}

/// Numeric conversions shared by the clip modules (legacy C++ cast semantics, saturating).
mod num {
    /// `static_cast<int64_t>(x)` for `f64`: truncates toward zero; saturates; NaN maps to 0.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "truncation toward zero is the legacy cast; the f64 -> i64 cast saturates"
    )]
    pub(super) fn trunc_f64(x: f64) -> i64 {
        x as i64
    }

    /// `static_cast<int64_t>(x)` for `f32`: truncates toward zero; saturates; NaN maps to 0.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "truncation toward zero is the legacy cast; the f32 -> i64 cast saturates"
    )]
    pub(super) fn trunc_f32(x: f32) -> i64 {
        x as i64
    }

    /// `floor(x)` as `i64`, saturating; NaN maps to 0.
    pub(super) fn floor_i64(x: f64) -> i64 {
        trunc_f64(x.floor())
    }

    /// Narrows to `f32` (round to nearest), like the legacy `static_cast<float>`.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "interpolation fractions are in [0, 1) and narrowed like the legacy code"
    )]
    pub(super) fn to_f32(x: f64) -> f32 {
        x as f32
    }

    /// `usize` from a non-negative `f64`, saturating; negative and NaN map to 0.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the f64 -> usize cast saturates by definition"
    )]
    pub(super) fn to_usize(x: f64) -> usize {
        x as usize
    }

    /// `usize` -> `i64`, saturating.
    pub(super) fn usize_to_i64(x: usize) -> i64 {
        i64::try_from(x).unwrap_or(i64::MAX)
    }

    /// `i64` -> `usize`; negative values map to 0, too large values saturate.
    pub(super) fn i64_to_usize(x: i64) -> usize {
        if x <= 0 {
            0
        } else {
            usize::try_from(x).unwrap_or(usize::MAX)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bits(g: [f32; 2]) -> [u32; 2] {
        g.map(f32::to_bits)
    }

    #[test]
    fn pan_law_is_linear_balance() {
        assert_eq!(bits(pan_balance(0.0)), bits([1.0, 1.0]));
        assert_eq!(bits(pan_balance(0.5)), bits([0.5, 1.0]));
        assert_eq!(bits(pan_balance(-0.25)), bits([1.0, 0.75]));
        assert_eq!(bits(pan_balance(3.0)), bits([0.0, 1.0]));
        assert_eq!(bits(pan_balance(-3.0)), bits([1.0, 0.0]));
        assert_eq!(bits(pan_balance(f32::NAN)), bits([1.0, 1.0]));
    }

    #[test]
    fn direct_copy_detection() {
        let mut clip = ClipPlayback {
            start: 0,
            length: 10,
            source_start: 0,
            source_end: 10,
            source_offset: 3.0,
            ratio: 1.0,
            interpolation: Interpolation::Linear,
            reversed: false,
            gain: 1.0,
            pan: 0.0,
            muted: false,
            fades: ClipFades::NONE,
        };
        assert!(clip.is_direct_copy());
        clip.source_offset = 3.5;
        assert!(!clip.is_direct_copy());
        clip.source_offset = 3.0;
        clip.ratio = 1.0 + f64::EPSILON;
        assert!(!clip.is_direct_copy());
        clip.ratio = 1.0;
        clip.reversed = true;
        assert!(!clip.is_direct_copy());
        clip.reversed = false;
        clip.source_offset = f64::NAN;
        assert!(!clip.is_direct_copy());
        assert_eq!(clip.end(), 10);
    }

    #[test]
    fn numeric_casts_follow_legacy_semantics() {
        assert_eq!(num::trunc_f64(-2.7), -2);
        assert_eq!(num::trunc_f64(f64::NAN), 0);
        assert_eq!(num::trunc_f32(2.9), 2);
        assert_eq!(num::floor_i64(-0.5), -1);
        assert_eq!(num::to_usize(-1.0), 0);
        assert_eq!(num::i64_to_usize(-5), 0);
        assert_eq!(num::usize_to_i64(7), 7);
    }
}
