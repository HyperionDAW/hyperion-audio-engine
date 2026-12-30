//! Clip settings in legacy project units and their conversion to [`ClipPlayback`].

use crate::fade::{
    ClipFades, DEFAULT_MIN_FADE_IN_SECONDS, DEFAULT_MIN_FADE_OUT_SECONDS, FadeCurve, FadeParams,
    SafetyRamp, seconds_to_samples,
};
use crate::tempo::TempoMap;

use super::num::{trunc_f32, trunc_f64};
use super::{ClipModulation, ClipPlayback, Interpolation, SourceInfo};

/// Fade settings of a clip in beats.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipFadeSettings {
    /// "Enable fades": when off, the user fades are bypassed and their shapes do not colour the
    /// remaining auto/minimum/safety ramps.
    pub enabled: bool,
    /// User fade-in length in quarter-note beats.
    pub fade_in_beats: f64,
    /// User fade-out length in quarter-note beats.
    pub fade_out_beats: f64,
    /// User fade-in shape and tension.
    pub fade_in: FadeCurve,
    /// User fade-out shape and tension.
    pub fade_out: FadeCurve,
    /// Auto-crossfade fade-in length (overlapping clips), kept apart from the user fade.
    pub auto_fade_in_beats: f64,
    /// Auto-crossfade fade-out length.
    pub auto_fade_out_beats: f64,
}

impl Default for ClipFadeSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            fade_in_beats: 0.0,
            fade_out_beats: 0.0,
            fade_in: FadeCurve::NEUTRAL,
            fade_out: FadeCurve::NEUTRAL,
            auto_fade_in_beats: 0.0,
            auto_fade_out_beats: 0.0,
        }
    }
}

/// Audio clip settings in legacy project units (subset of legacy `AudioClip` that plain
/// playback reads). [`Default`] gives the legacy defaults.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioClipParams {
    /// Clip start in quarter-note beats.
    pub start_beat: f64,
    /// Clip length in quarter-note beats.
    pub length_beats: f64,
    /// Source offset in seconds, truncated to whole source frames.
    pub file_offset_seconds: f64,
    /// Trim start as a fraction of the source length.
    pub trim_start: f32,
    /// Trim end as a fraction of the source length; `<= trim_start`
    /// means the end of the source.
    pub trim_end: f32,
    /// Linear clip gain.
    pub gain: f32,
    /// Balance pan `-1..=1`.
    pub pan: f32,
    /// Muted clips render nothing.
    pub muted: bool,
    /// Reverse playback.
    pub reversed: bool,
    /// Pitch section enabled.
    pub pitch_enabled: bool,
    /// Pitch shift in semitones (resampling: changes speed too).
    pub pitch_semitones: f32,
    /// Fine tune in cents.
    pub fine_tune_cents: f32,
    /// User and auto fades.
    pub fade: ClipFadeSettings,
    /// Per-clip minimum fade-in in seconds.
    pub min_fade_in_seconds: f32,
    /// Per-clip minimum fade-out in seconds.
    pub min_fade_out_seconds: f32,
    /// Curve of the minimum fade-in (2.0 `sampleFadeInShape`; `None` is the 1.x sound, see
    /// [`FadeParams::min_fade_in_shape`]).
    pub min_fade_in_shape: Option<crate::fade::FadeShape>,
    /// Curve of the minimum fade-out (`sampleFadeOutShape`).
    pub min_fade_out_shape: Option<crate::fade::FadeShape>,
    /// The source is a complete render that already contains its boundary ramps; the safety ramps
    /// are skipped while it plays unchanged.
    pub source_has_rendered_boundary_fades: bool,
    /// Pattern clip (`pattern://` source): longer safety ramps, never cubic for pitch.
    pub pattern: bool,
    /// Offline render with the clip's stretch mode or algorithm set to high-quality offline:
    /// selects Catmull-Rom interpolation.
    pub high_quality_offline: bool,
    /// Sampler modulation of the clip: envelope, LFO and filter (all off by default).
    pub modulation: ClipModulation,
}

impl Default for AudioClipParams {
    fn default() -> Self {
        Self {
            start_beat: 0.0,
            length_beats: 4.0,
            file_offset_seconds: 0.0,
            trim_start: 0.0,
            trim_end: 1.0,
            gain: 1.0,
            pan: 0.0,
            muted: false,
            reversed: false,
            pitch_enabled: true,
            pitch_semitones: 0.0,
            fine_tune_cents: 0.0,
            fade: ClipFadeSettings::default(),
            min_fade_in_seconds: DEFAULT_MIN_FADE_IN_SECONDS,
            min_fade_out_seconds: DEFAULT_MIN_FADE_OUT_SECONDS,
            min_fade_in_shape: None,
            min_fade_out_shape: None,
            source_has_rendered_boundary_fades: false,
            pattern: false,
            high_quality_offline: false,
            modulation: ClipModulation::default(),
        }
    }
}

/// Pitch-ratio and native-ratio deviation above which the legacy engine treats a clip as
/// time-warped and switches to cubic interpolation.
const WARP_EPSILON: f64 = 0.0005;

impl ClipPlayback {
    /// Resolves `params` for `source` on the timeline of `tempo` (output rate =
    /// `tempo.sample_rate()`), with the 1.x rules:
    ///
    /// * `start = beats_to_samples(start_beat)`, `length = beat_span_to_samples(start_beat,
    ///   length_beats)`;
    /// * `ratio = sourceSR / outputSR * 2^((pitch + fine / 100) / 12)` (pitch only when enabled;
    ///   1 when the source rate is unknown);
    /// * file offset = `trunc(file_offset_seconds * sourceSR)` frames; trims =
    ///   `trunc(fraction * frames)` in `f32`, end reset to the source end when not after the
    ///   start, both clamped to the source;
    /// * Catmull-Rom for high-quality offline renders and for non-pattern clips whose pitch or
    ///   read ratio deviates from native by more than 0.0005, linear otherwise;
    /// * fades: user fade-in measured from the clip start, fade-out ending at the clip end
    ///   (exact spans under a tempo map), then [`ClipFades::resolve`]; safety ramps are off for
    ///   an unchanged rendered source whose length matches the clip within one sample.
    ///
    /// Not real-time critical (pure arithmetic; allocation-free).
    pub fn from_params(params: &AudioClipParams, source: &SourceInfo, tempo: &TempoMap) -> Self {
        let sample_rate = tempo.sample_rate();
        let start = tempo.beats_to_samples(params.start_beat);
        let length = tempo.beat_span_to_samples(params.start_beat, params.length_beats);

        let source_rate = if source.sample_rate.is_finite() && source.sample_rate > 0.0 {
            source.sample_rate
        } else {
            0.0
        };
        let native_ratio = if source_rate > 0.0 {
            source_rate / sample_rate
        } else {
            1.0
        };
        let pitch_ratio = if params.pitch_enabled {
            let semitones = params.pitch_semitones + params.fine_tune_cents / 100.0;
            2.0_f64.powf(f64::from(semitones) / 12.0)
        } else {
            1.0
        };
        let ratio = native_ratio * pitch_ratio;

        let file_offset = trunc_f64(params.file_offset_seconds * source_rate);
        let frames = i64::try_from(source.frames).unwrap_or(i64::MAX);
        #[allow(
            clippy::cast_precision_loss,
            reason = "legacy multiplies the normalised trims by the frame count in f32"
        )]
        let frames_f32 = frames as f32;
        let mut source_start = trunc_f32(params.trim_start * frames_f32);
        let mut source_end = trunc_f32(params.trim_end * frames_f32);
        if source_end <= source_start {
            source_end = frames;
        }
        source_start = source_start.clamp(0, frames);
        source_end = source_end.clamp(0, frames);

        let warped = !params.pattern
            && ((pitch_ratio - 1.0).abs() > WARP_EPSILON
                || (ratio - native_ratio).abs() > WARP_EPSILON);
        let interpolation = if params.high_quality_offline || warped {
            Interpolation::CatmullRom
        } else {
            Interpolation::Linear
        };

        let safety = if unchanged_rendered_source(params, source, sample_rate, length) {
            SafetyRamp::Off
        } else if params.pattern {
            SafetyRamp::Pattern
        } else {
            SafetyRamp::Clip
        };
        let fade = &params.fade;
        let end_beat = params.start_beat + params.length_beats;
        let span_in = |beats: f64| tempo.beat_span_to_samples(params.start_beat, beats);
        let span_out = |beats: f64| tempo.beat_span_to_samples(end_beat - beats, beats);
        // Legacy converts max(user, auto) in beats; both conversions are monotonic, so taking
        // the max of the converted lengths (in `resolve`) is identical.
        let fade_params = FadeParams {
            enabled: fade.enabled,
            fade_in: fade.fade_in,
            fade_out: fade.fade_out,
            fade_in_len: span_in(fade.fade_in_beats),
            fade_out_len: span_out(fade.fade_out_beats),
            auto_fade_in_len: span_in(fade.auto_fade_in_beats),
            auto_fade_out_len: span_out(fade.auto_fade_out_beats),
            min_fade_in_len: seconds_to_samples(sample_rate, params.min_fade_in_seconds),
            min_fade_out_len: seconds_to_samples(sample_rate, params.min_fade_out_seconds),
            min_fade_in_shape: params.min_fade_in_shape,
            min_fade_out_shape: params.min_fade_out_shape,
            safety,
        };

        Self {
            start,
            length,
            source_start,
            source_end,
            source_offset: file_offset as f64,
            ratio,
            interpolation,
            reversed: params.reversed,
            gain: params.gain,
            pan: params.pan,
            muted: params.muted,
            fades: ClipFades::resolve(&fade_params, length, sample_rate),
        }
    }
}

/// A complete render with built-in boundary ramps, played with
/// no offset, trim, reverse or pitch, whose length at the output rate matches the clip within one
/// sample.
#[allow(
    clippy::float_cmp,
    reason = "legacy compares the stored settings against their exact defaults"
)]
fn unchanged_rendered_source(
    params: &AudioClipParams,
    source: &SourceInfo,
    sample_rate: f64,
    length: i64,
) -> bool {
    #[allow(
        clippy::cast_precision_loss,
        reason = "source lengths stay far below 2^53 frames"
    )]
    let (frames, length) = (source.frames as f64, length as f64);
    let rendered_frames = if source.sample_rate > 0.0 {
        frames * sample_rate / source.sample_rate
    } else {
        0.0
    };
    params.source_has_rendered_boundary_fades
        && params.file_offset_seconds == 0.0
        && params.trim_start == 0.0
        && params.trim_end == 1.0
        && !params.reversed
        && (!params.pitch_enabled
            || (params.pitch_semitones == 0.0 && params.fine_tune_cents == 0.0))
        && rendered_frames > 0.0
        && rendered_frames.is_finite()
        && (rendered_frames - length).abs() <= 1.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fade::FadeShape;
    use crate::tempo::{TempoPoint, TempoShape};
    use hyperion_core::TimeSignature;

    fn map() -> TempoMap {
        TempoMap::constant(48_000.0, 120.0, TimeSignature::COMMON)
    }

    fn src(sample_rate: f64, frames: u64) -> SourceInfo {
        SourceInfo {
            sample_rate,
            channels: 2,
            frames,
        }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-12 * b.abs().max(1.0)
    }

    #[test]
    fn timeline_and_ratio_follow_legacy_formulas() {
        let params = AudioClipParams {
            start_beat: 2.0,
            length_beats: 4.0,
            file_offset_seconds: 0.5,
            ..AudioClipParams::default()
        };
        let clip = ClipPlayback::from_params(&params, &src(44_100.0, 441_000), &map());
        assert_eq!(clip.start, 48_000);
        assert_eq!(clip.length, 96_000);
        assert!(close(clip.ratio, 44_100.0 / 48_000.0));
        assert!(close(clip.source_offset, 22_050.0));
        assert_eq!((clip.source_start, clip.source_end), (0, 441_000));
        // Only the sample rate differs: linear (legacy default).
        assert_eq!(clip.interpolation, Interpolation::Linear);
        assert!(!clip.reversed && !clip.muted);
        // Default minimum fades 3 ms / 5 ms at 48 kHz; safety ramp 144.
        assert_eq!(
            (clip.fades.fade_in_len, clip.fades.fade_out_len),
            (144, 240)
        );
    }

    #[test]
    fn pitch_selects_cubic_and_scales_the_ratio() {
        let params = AudioClipParams {
            pitch_semitones: 12.0,
            ..AudioClipParams::default()
        };
        let clip = ClipPlayback::from_params(&params, &src(48_000.0, 1_000), &map());
        assert!(close(clip.ratio, 2.0));
        assert_eq!(clip.interpolation, Interpolation::CatmullRom);

        // +1 semitone - 100 cents = 0: unity, linear, direct copy.
        let params = AudioClipParams {
            pitch_semitones: 1.0,
            fine_tune_cents: -100.0,
            ..AudioClipParams::default()
        };
        let clip = ClipPlayback::from_params(&params, &src(48_000.0, 1_000), &map());
        assert!(close(clip.ratio, 1.0));
        assert_eq!(clip.interpolation, Interpolation::Linear);
        assert!(clip.is_direct_copy());

        // Pitch disabled ignores the knob.
        let params = AudioClipParams {
            pitch_enabled: false,
            pitch_semitones: 7.0,
            ..AudioClipParams::default()
        };
        let clip = ClipPlayback::from_params(&params, &src(48_000.0, 1_000), &map());
        assert!(close(clip.ratio, 1.0));

        // Pattern clips stay linear when pitched, unless rendering high-quality offline.
        let params = AudioClipParams {
            pitch_semitones: 3.0,
            pattern: true,
            ..AudioClipParams::default()
        };
        let clip = ClipPlayback::from_params(&params, &src(48_000.0, 1_000), &map());
        assert_eq!(clip.interpolation, Interpolation::Linear);
        let hq = AudioClipParams {
            high_quality_offline: true,
            ..params
        };
        let clip = ClipPlayback::from_params(&hq, &src(48_000.0, 1_000), &map());
        assert_eq!(clip.interpolation, Interpolation::CatmullRom);
        // Unknown source rate: ratio 1.
        let clip = ClipPlayback::from_params(&AudioClipParams::default(), &src(0.0, 10), &map());
        assert!(close(clip.ratio, 1.0));
    }

    /// 1.x: `sourceSR / outputSR * 2^((pitch + fine / 100) / 12)`,
    /// with the file offset counted in source frames.
    #[test]
    fn pitch_and_fine_tune_scale_the_ratio_of_a_source_on_another_rate() {
        let params = AudioClipParams {
            pitch_semitones: 7.0,
            fine_tune_cents: 50.0,
            file_offset_seconds: 0.5,
            ..AudioClipParams::default()
        };
        let clip = ClipPlayback::from_params(&params, &src(44_100.0, 441_000), &map());
        let want = 44_100.0 / 48_000.0 * 2f64.powf(7.5 / 12.0);
        assert!((clip.ratio - want).abs() < 1e-6, "{} != {want}", clip.ratio);
        assert!(close(clip.source_offset, 22_050.0));
        assert_eq!(clip.interpolation, Interpolation::CatmullRom);
        assert!(!clip.is_direct_copy());

        // Down a semitone and 25 cents on a source faster than the session.
        let params = AudioClipParams {
            pitch_semitones: -1.0,
            fine_tune_cents: -25.0,
            ..AudioClipParams::default()
        };
        let clip = ClipPlayback::from_params(&params, &src(96_000.0, 960_000), &map());
        let want = 2.0 * 2f64.powf(-1.25 / 12.0);
        assert!((clip.ratio - want).abs() < 1e-6, "{} != {want}", clip.ratio);
    }

    #[test]
    fn trims_follow_legacy_rules() {
        let params = AudioClipParams {
            trim_start: 0.25,
            trim_end: 0.5,
            ..AudioClipParams::default()
        };
        let clip = ClipPlayback::from_params(&params, &src(48_000.0, 1_000), &map());
        assert_eq!((clip.source_start, clip.source_end), (250, 500));
        // End not after start: end of the source.
        let params = AudioClipParams {
            trim_start: 0.5,
            trim_end: 0.25,
            ..AudioClipParams::default()
        };
        let clip = ClipPlayback::from_params(&params, &src(48_000.0, 1_000), &map());
        assert_eq!((clip.source_start, clip.source_end), (500, 1_000));
        // Out-of-range trims clamp to the source.
        let params = AudioClipParams {
            trim_start: -0.5,
            trim_end: 2.0,
            ..AudioClipParams::default()
        };
        let clip = ClipPlayback::from_params(&params, &src(48_000.0, 1_000), &map());
        assert_eq!((clip.source_start, clip.source_end), (0, 1_000));
    }

    #[test]
    fn user_fades_convert_from_beats() {
        let params = AudioClipParams {
            length_beats: 8.0,
            fade: ClipFadeSettings {
                fade_in_beats: 1.0,
                fade_out_beats: 0.5,
                fade_in: FadeCurve {
                    shape: FadeShape::SCurve,
                    tension: 0.3,
                },
                auto_fade_out_beats: 0.75,
                ..ClipFadeSettings::default()
            },
            ..AudioClipParams::default()
        };
        let clip = ClipPlayback::from_params(&params, &src(48_000.0, 10_000_000), &map());
        // 1 beat at 120 bpm = 24 000 samples; auto fade-out 0.75 beat wins over 0.5.
        assert_eq!(
            (clip.fades.fade_in_len, clip.fades.fade_out_len),
            (24_000, 18_000)
        );
        assert_eq!(clip.fades.fade_in_curve.shape, FadeShape::SCurve);

        // Disabled user fades keep the auto fade-out, with the neutral curve.
        let off = AudioClipParams {
            fade: ClipFadeSettings {
                enabled: false,
                ..params.fade
            },
            ..params
        };
        let clip = ClipPlayback::from_params(&off, &src(48_000.0, 10_000_000), &map());
        assert_eq!(
            (clip.fades.fade_in_len, clip.fades.fade_out_len),
            (144, 18_000)
        );
        assert_eq!(clip.fades.fade_in_curve, FadeCurve::NEUTRAL);
    }

    #[test]
    fn fades_under_a_tempo_map_measure_from_their_edges() {
        let tempo = TempoMap::build(
            48_000.0,
            120.0,
            TimeSignature::COMMON,
            &[
                TempoPoint {
                    beat: 0.0,
                    bpm: 120.0,
                    shape: TempoShape::Step,
                },
                TempoPoint {
                    beat: 4.0,
                    bpm: 60.0,
                    shape: TempoShape::Step,
                },
            ],
            &[],
        );
        let params = AudioClipParams {
            start_beat: 2.0,
            length_beats: 4.0,
            fade: ClipFadeSettings {
                fade_in_beats: 1.0,
                fade_out_beats: 1.0,
                ..ClipFadeSettings::default()
            },
            ..AudioClipParams::default()
        };
        let clip = ClipPlayback::from_params(&params, &src(48_000.0, 10_000_000), &tempo);
        // 2 beats at 120 bpm + 2 beats at 60 bpm.
        assert_eq!(clip.start, 48_000);
        assert_eq!(clip.length, 48_000 + 96_000);
        // Fade-in in the 120 bpm part, fade-out in the 60 bpm part.
        assert_eq!(
            (clip.fades.fade_in_len, clip.fades.fade_out_len),
            (24_000, 48_000)
        );
    }

    #[test]
    fn rendered_sources_skip_safety_ramps_only_when_unchanged() {
        let params = AudioClipParams {
            min_fade_in_seconds: 0.0,
            min_fade_out_seconds: 0.0,
            source_has_rendered_boundary_fades: true,
            ..AudioClipParams::default()
        };
        // 4 beats at 120 bpm = 2 s = 96 000 frames at 48 kHz.
        let clip = ClipPlayback::from_params(&params, &src(48_000.0, 96_000), &map());
        assert_eq!((clip.fades.fade_in_len, clip.fades.fade_out_len), (0, 0));
        // Same render at 44.1 kHz still matches in length.
        let clip = ClipPlayback::from_params(&params, &src(44_100.0, 88_200), &map());
        assert_eq!((clip.fades.fade_in_len, clip.fades.fade_out_len), (0, 0));
        // Length mismatch, reverse or pitch restores the safety ramps.
        let clip = ClipPlayback::from_params(&params, &src(48_000.0, 96_002), &map());
        assert_eq!(
            (clip.fades.fade_in_len, clip.fades.fade_out_len),
            (144, 144)
        );
        let reversed = AudioClipParams {
            reversed: true,
            ..params
        };
        let clip = ClipPlayback::from_params(&reversed, &src(48_000.0, 96_000), &map());
        assert_eq!(clip.fades.fade_in_len, 144);
        let pitched = AudioClipParams {
            fine_tune_cents: 5.0,
            ..params
        };
        let clip = ClipPlayback::from_params(&pitched, &src(48_000.0, 96_000), &map());
        assert_eq!(clip.fades.fade_in_len, 144);
        // Pattern clips use the 5 ms safety ramp.
        let pattern = AudioClipParams {
            source_has_rendered_boundary_fades: false,
            pattern: true,
            ..params
        };
        let clip = ClipPlayback::from_params(&pattern, &src(48_000.0, 96_000), &map());
        assert_eq!(
            (clip.fades.fade_in_len, clip.fades.fade_out_len),
            (240, 240)
        );
    }
}
