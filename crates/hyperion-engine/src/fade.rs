//! Clip fade shapes and the sample-domain fade plan of a clip,
//! including the legacy anti-click safety ramps.
//!
//! * [`fade_in`] / [`fade_out`] evaluate one shape at a normalised position `t` in `0..=1`, after
//!   the legacy tension warp ([`warp`]).
//! * [`FadeParams`] holds a clip's fade settings in samples; [`ClipFades::resolve`] turns them into
//!   the final fade-in/fade-out lengths with the legacy rules (user fades clamped to half the
//!   clip, per-clip minimum fades, safety ramps).
//! * [`ClipFades::gain_at`] is the gain of one frame of the clip.
//!
//! The math is `f32` like the legacy engine so null tests against the C++ build stay exact
//! (modulo the platform's libm). Everything here is allocation-free and real-time safe, and every
//! gain is a pure function of the frame position inside the clip, so a render never depends on
//! how it is split into blocks.

use core::f32::consts::{E, FRAC_PI_2};

/// Neutral tension: no warp (the 1.x default).
pub const NEUTRAL_TENSION: f32 = 0.5;

/// Default per-clip minimum fade-in (3 ms).
pub const DEFAULT_MIN_FADE_IN_SECONDS: f32 = 0.003;

/// Default per-clip minimum fade-out (5 ms).
pub const DEFAULT_MIN_FADE_OUT_SECONDS: f32 = 0.005;

/// Fade curve family (the discriminants are the project-file integers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FadeShape {
    /// Straight line: `t`.
    Linear = 0,
    /// Constant power: `sin(t * pi/2)` in, `cos(t * pi/2)` out (legacy default).
    #[default]
    EqualPower = 1,
    /// `(e^{3t} - 1) / (e^3 - 1)`.
    Exponential = 2,
    /// `ln(1 + (e - 1) * t)`.
    Logarithmic = 3,
    /// Smoothstep: `t^2 * (3 - 2t)`.
    SCurve = 4,
}

/// Legacy tension warp of the fade position.
///
/// `t` is clamped to `0..=1`. Tension `0.5` is neutral; above it the curve gets harder
/// (`t^p`, slower start), below it softer (`1 - (1 - t)^p`, faster start), with
/// `p = 1 + |tension - 0.5| * 14`.
pub fn warp(t: f32, tension: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if tension > NEUTRAL_TENSION {
        let p = 1.0 + (tension - 0.5) * 14.0;
        t.powf(p)
    } else if tension < NEUTRAL_TENSION {
        let p = 1.0 + (0.5 - tension) * 14.0;
        1.0 - (1.0 - t).powf(p)
    } else {
        t
    }
}

/// Fade-in gain at normalised position `t` (0 = start of the fade, 1 = end) for `shape` and
/// `tension`.
pub fn fade_in(t: f32, shape: FadeShape, tension: f32) -> f32 {
    let t = warp(t, tension);
    match shape {
        FadeShape::Linear => t,
        FadeShape::EqualPower => (t * FRAC_PI_2).sin(),
        FadeShape::Exponential => exponential(t),
        FadeShape::Logarithmic => logarithmic(t),
        FadeShape::SCurve => t * t * (3.0 - 2.0 * t),
    }
}

/// Fade-out gain at normalised position `t` (0 = start of the fade, 1 = end) for `shape` and
/// `tension`. The tension warps `t` itself, so a fade-out is not
/// the mirror image of the fade-in with the same tension (legacy behaviour).
pub fn fade_out(t: f32, shape: FadeShape, tension: f32) -> f32 {
    let t = warp(t, tension);
    match shape {
        FadeShape::Linear => 1.0 - t,
        FadeShape::EqualPower => (t * FRAC_PI_2).cos(),
        FadeShape::Exponential => exponential(1.0 - t),
        FadeShape::Logarithmic => logarithmic(1.0 - t),
        FadeShape::SCurve => 1.0 - (t * t * (3.0 - 2.0 * t)),
    }
}

fn exponential(x: f32) -> f32 {
    ((3.0 * x).exp() - 1.0) / (3.0_f32.exp() - 1.0)
}

fn logarithmic(x: f32) -> f32 {
    (1.0 + (E - 1.0) * x).ln()
}

/// Shape and tension of one fade edge.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FadeCurve {
    /// Curve family.
    pub shape: FadeShape,
    /// Tension `0..=1`; [`NEUTRAL_TENSION`] (0.5) is unwarped.
    pub tension: f32,
}

impl FadeCurve {
    /// Equal-power with neutral tension: the legacy default, also used for every ramp when the
    /// user fades are disabled.
    pub const NEUTRAL: Self = Self {
        shape: FadeShape::EqualPower,
        tension: NEUTRAL_TENSION,
    };

    /// Fade-in gain at normalised position `t`.
    pub fn fade_in(self, t: f32) -> f32 {
        fade_in(t, self.shape, self.tension)
    }

    /// Fade-out gain at normalised position `t`.
    pub fn fade_out(self, t: f32) -> f32 {
        fade_out(t, self.shape, self.tension)
    }
}

impl Default for FadeCurve {
    fn default() -> Self {
        Self::NEUTRAL
    }
}

/// Anti-click safety ramp applied at both clip edges even when the user fades are off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SafetyRamp {
    /// Ordinary audio clip: 3 ms, clamped to 24..=384 samples.
    #[default]
    Clip,
    /// Pattern clip (`pattern://` source): 5 ms, clamped to 24..=768 samples.
    Pattern,
    /// No safety ramp: the source is a complete render that already contains its boundary
    /// ramps and is played unchanged (no offset, trim, reverse, pitch or length change).
    Off,
}

impl SafetyRamp {
    /// Ramp length in samples at `sample_rate`.
    pub fn samples(self, sample_rate: f64) -> i64 {
        match self {
            Self::Clip => llround(sample_rate * 0.003).clamp(24, 384),
            Self::Pattern => llround(sample_rate * 0.005).clamp(24, 768),
            Self::Off => 0,
        }
    }
}

/// `llround(sample_rate * max(0, seconds))`: the legacy conversion of the per-clip minimum fade
/// lengths (`sampleFadeInSeconds` / `sampleFadeOutSeconds`) to samples.
pub fn seconds_to_samples(sample_rate: f64, seconds: f32) -> i64 {
    llround(sample_rate * f64::from(seconds.max(0.0)))
}

/// `llround` semantics (round half away from zero) to `i64`, saturating; NaN maps to 0.
#[allow(
    clippy::cast_possible_truncation,
    reason = "values are rounded first and the f64 -> i64 cast saturates by definition"
)]
fn llround(x: f64) -> i64 {
    x.round() as i64
}

/// A clip's fade settings in samples (input of [`ClipFades::resolve`]).
///
/// Lengths are timeline samples. The fade-out lengths count back from the clip end. Under a tempo
/// map, convert each length with the span that ends at its own edge (the clip builder in
/// [`crate::clip`] does this).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FadeParams {
    /// User fades enabled ("Enable fades"). When `false` the user fade lengths are ignored and
    /// the remaining ramps use [`FadeCurve::NEUTRAL`] instead of the user shapes.
    pub enabled: bool,
    /// User fade-in shape.
    pub fade_in: FadeCurve,
    /// User fade-out shape.
    pub fade_out: FadeCurve,
    /// User fade-in length.
    pub fade_in_len: i64,
    /// User fade-out length.
    pub fade_out_len: i64,
    /// Auto-crossfade fade-in length (overlapping clips), applied even when user fades are off.
    pub auto_fade_in_len: i64,
    /// Auto-crossfade fade-out length.
    pub auto_fade_out_len: i64,
    /// Per-clip minimum fade-in (see [`seconds_to_samples`]).
    pub min_fade_in_len: i64,
    /// Per-clip minimum fade-out.
    pub min_fade_out_len: i64,
    /// Curve of the minimum fade-in where it decides the length (2.0 `sampleFadeInShape`
    /// 1..=4); `None` keeps the curve the fade has without it (the 1.x sound).
    pub min_fade_in_shape: Option<FadeShape>,
    /// Curve of the minimum fade-out where it decides the length (`sampleFadeOutShape`).
    pub min_fade_out_shape: Option<FadeShape>,
    /// Safety ramp kind.
    pub safety: SafetyRamp,
}

/// Resolved fades of one clip: final lengths and curves. Real-time safe to evaluate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipFades {
    /// Curve of the fade-in.
    pub fade_in_curve: FadeCurve,
    /// Curve of the fade-out.
    pub fade_out_curve: FadeCurve,
    /// Fade-in length in samples (`0..=clip_len / 2`).
    pub fade_in_len: i64,
    /// Fade-out length in samples (`0..=clip_len / 2`), ending at the clip end.
    pub fade_out_len: i64,
}

impl ClipFades {
    /// No fades at all (unity gain everywhere).
    pub const NONE: Self = Self {
        fade_in_curve: FadeCurve::NEUTRAL,
        fade_out_curve: FadeCurve::NEUTRAL,
        fade_in_len: 0,
        fade_out_len: 0,
    };

    /// Resolves `params` for a clip of `clip_len` timeline samples at `sample_rate`:
    ///
    /// 1. fade = `max(user if enabled else 0, auto)`, clamped to `0..=clip_len / 2`;
    /// 2. fade = `max(fade, per-clip minimum)`;
    /// 3. fade = `min(clip_len / 2, max(fade, safety ramp))` (the safety ramp is 0 for
    ///    [`SafetyRamp::Off`]).
    ///
    /// The curve is the user curve while user fades are on, [`FadeCurve::NEUTRAL`] otherwise;
    /// where step 2 lengthens the fade and a minimum fade shape is set, that shape (with
    /// neutral tension) replaces it.
    ///
    /// A clip of zero or negative length gets [`ClipFades::NONE`].
    pub fn resolve(params: &FadeParams, clip_len: i64, sample_rate: f64) -> Self {
        if clip_len <= 0 {
            return Self::NONE;
        }
        let half = clip_len / 2;
        let (user_in, user_out) = if params.enabled {
            (params.fade_in_len, params.fade_out_len)
        } else {
            (0, 0)
        };
        let user_auto_in = user_in.max(params.auto_fade_in_len).clamp(0, half);
        let user_auto_out = user_out.max(params.auto_fade_out_len).clamp(0, half);
        let fade_in = user_auto_in.max(params.min_fade_in_len);
        let fade_out = user_auto_out.max(params.min_fade_out_len);
        let safety = params.safety.samples(sample_rate);
        let (mut fade_in_curve, mut fade_out_curve) = if params.enabled {
            (params.fade_in, params.fade_out)
        } else {
            (FadeCurve::NEUTRAL, FadeCurve::NEUTRAL)
        };
        let shaped = |shape: FadeShape| FadeCurve {
            shape,
            tension: NEUTRAL_TENSION,
        };
        if let Some(shape) = params.min_fade_in_shape
            && params.min_fade_in_len > user_auto_in
        {
            fade_in_curve = shaped(shape);
        }
        if let Some(shape) = params.min_fade_out_shape
            && params.min_fade_out_len > user_auto_out
        {
            fade_out_curve = shaped(shape);
        }
        Self {
            fade_in_curve,
            fade_out_curve,
            fade_in_len: half.min(fade_in.max(safety)),
            fade_out_len: half.min(fade_out.max(safety)),
        }
    }

    /// `true` when `frame` (position inside the clip) lies in the fade-in or fade-out region,
    /// i.e. when [`gain_at`](Self::gain_at) may differ from exactly `1.0`.
    pub fn is_fading(&self, frame: i64, clip_len: i64) -> bool {
        frame < self.fade_in_len || frame >= clip_len.saturating_sub(self.fade_out_len)
    }

    /// Fade gain of `frame` (position inside the clip, `0..clip_len`) for a clip of `clip_len`
    /// timeline samples. The fade-in reaches 1 one frame after
    /// its last frame; the fade-out reaches its end value on the clip's last frame.
    pub fn gain_at(&self, frame: i64, clip_len: i64) -> f32 {
        let mut gain = 1.0_f32;
        if self.fade_in_len > 0 && frame < self.fade_in_len {
            let t = frame as f32 / self.fade_in_len as f32;
            gain *= self.fade_in_curve.fade_in(t);
        }
        let out_start = clip_len.saturating_sub(self.fade_out_len);
        if self.fade_out_len > 0 && frame >= out_start {
            let t =
                frame.saturating_sub(out_start).saturating_add(1) as f32 / self.fade_out_len as f32;
            gain *= self.fade_out_curve.fade_out(t.clamp(0.0, 1.0));
        }
        gain
    }
}

impl Default for ClipFades {
    fn default() -> Self {
        Self::NONE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32, tol: f32) -> bool {
        (a - b).abs() <= tol
    }

    fn assert_close(a: f32, b: f32, tol: f32) {
        assert!(close(a, b, tol), "{a} != {b} (tol {tol})");
    }

    const SHAPES: [FadeShape; 5] = [
        FadeShape::Linear,
        FadeShape::EqualPower,
        FadeShape::Exponential,
        FadeShape::Logarithmic,
        FadeShape::SCurve,
    ];

    #[test]
    fn warp_matches_hand_values() {
        // Neutral: identity (bit-exact).
        assert_eq!(warp(0.3, 0.5).to_bits(), 0.3_f32.to_bits());
        // Tension 1 -> p = 8: 0.5^8 and 1 - 0.5^8 are exact in f32.
        assert_eq!(warp(0.5, 1.0).to_bits(), 0.003_906_25_f32.to_bits());
        assert_eq!(warp(0.5, 0.0).to_bits(), 0.996_093_75_f32.to_bits());
        // Tension 0.75 -> p = 4.5.
        assert_close(warp(0.5, 0.75), 0.044_194_174, 1e-7);
        // Tension 0.25 -> p = 4.5 on the mirrored side.
        assert_close(warp(0.5, 0.25), 1.0 - 0.044_194_174, 1e-7);
        // Clamping.
        assert_eq!(warp(-2.0, 0.9).to_bits(), 0.0_f32.to_bits());
        assert_eq!(warp(3.0, 0.1).to_bits(), 1.0_f32.to_bits());
    }

    #[test]
    fn fade_in_shapes_match_hand_values() {
        let n = NEUTRAL_TENSION;
        assert_close(fade_in(0.5, FadeShape::Linear, n), 0.5, 0.0);
        assert_close(fade_in(0.5, FadeShape::EqualPower, n), 0.707_106_77, 1e-7);
        // (e^1.5 - 1) / (e^3 - 1) = 3.481689 / 19.085537
        assert_close(fade_in(0.5, FadeShape::Exponential, n), 0.182_425_52, 1e-6);
        // ln(1 + (e - 1) / 2) = ln(1.859141)
        assert_close(fade_in(0.5, FadeShape::Logarithmic, n), 0.620_114_5, 1e-6);
        assert_close(fade_in(0.5, FadeShape::SCurve, n), 0.5, 0.0);
        assert_close(fade_in(0.25, FadeShape::SCurve, n), 0.156_25, 0.0);
        for shape in SHAPES {
            assert_close(fade_in(0.0, shape, n), 0.0, 1e-7);
            assert_close(fade_in(1.0, shape, n), 1.0, 1e-6);
        }
    }

    #[test]
    fn fade_out_shapes_match_hand_values() {
        let n = NEUTRAL_TENSION;
        assert_close(fade_out(0.25, FadeShape::Linear, n), 0.75, 0.0);
        assert_close(fade_out(0.5, FadeShape::EqualPower, n), 0.707_106_77, 1e-7);
        assert_close(fade_out(0.5, FadeShape::Exponential, n), 0.182_425_52, 1e-6);
        assert_close(fade_out(0.5, FadeShape::Logarithmic, n), 0.620_114_5, 1e-6);
        assert_close(fade_out(0.25, FadeShape::SCurve, n), 1.0 - 0.156_25, 0.0);
        for shape in SHAPES {
            assert_close(fade_out(0.0, shape, n), 1.0, 1e-6);
            assert_close(fade_out(1.0, shape, n), 0.0, 1e-7);
            // Without tension the fade-out mirrors the fade-in.
            for k in 0..=16 {
                let t = k as f32 / 16.0;
                assert_close(fade_out(t, shape, n), fade_in(1.0 - t, shape, n), 2e-6);
            }
        }
        // Tension warps t itself: hard fade-out stays loud longer.
        assert_eq!(
            fade_out(0.5, FadeShape::Linear, 1.0).to_bits(),
            0.996_093_75_f32.to_bits()
        );
        assert_close(fade_in(0.5, FadeShape::Linear, 1.0), 0.003_906_25, 0.0);
    }

    #[test]
    fn safety_ramp_lengths() {
        assert_eq!(SafetyRamp::Clip.samples(48_000.0), 144);
        assert_eq!(SafetyRamp::Clip.samples(44_100.0), 132);
        assert_eq!(SafetyRamp::Clip.samples(192_000.0), 384);
        assert_eq!(SafetyRamp::Clip.samples(4_000.0), 24);
        assert_eq!(SafetyRamp::Pattern.samples(48_000.0), 240);
        assert_eq!(SafetyRamp::Pattern.samples(192_000.0), 768);
        assert_eq!(SafetyRamp::Pattern.samples(4_000.0), 24);
        assert_eq!(SafetyRamp::Off.samples(48_000.0), 0);
        assert_eq!(SafetyRamp::Clip.samples(f64::NAN), 24);
        assert_eq!(
            seconds_to_samples(48_000.0, DEFAULT_MIN_FADE_IN_SECONDS),
            144
        );
        assert_eq!(
            seconds_to_samples(48_000.0, DEFAULT_MIN_FADE_OUT_SECONDS),
            240
        );
        assert_eq!(seconds_to_samples(48_000.0, -1.0), 0);
    }

    fn params(sr: f64) -> FadeParams {
        FadeParams {
            enabled: true,
            fade_in: FadeCurve {
                shape: FadeShape::Linear,
                tension: NEUTRAL_TENSION,
            },
            fade_out: FadeCurve {
                shape: FadeShape::SCurve,
                tension: 0.8,
            },
            min_fade_in_len: seconds_to_samples(sr, DEFAULT_MIN_FADE_IN_SECONDS),
            min_fade_out_len: seconds_to_samples(sr, DEFAULT_MIN_FADE_OUT_SECONDS),
            ..FadeParams::default()
        }
    }

    #[test]
    fn resolve_applies_minimums_and_safety_ramps() {
        let p = params(48_000.0);
        let f = ClipFades::resolve(&p, 48_000, 48_000.0);
        assert_eq!((f.fade_in_len, f.fade_out_len), (144, 240));
        assert_eq!(f.fade_in_curve.shape, FadeShape::Linear);

        // Safety ramp wins over smaller minimums.
        let p0 = FadeParams {
            min_fade_in_len: 0,
            min_fade_out_len: 10,
            ..p
        };
        let f = ClipFades::resolve(&p0, 48_000, 48_000.0);
        assert_eq!((f.fade_in_len, f.fade_out_len), (144, 144));
        let pattern = FadeParams {
            safety: SafetyRamp::Pattern,
            ..p0
        };
        let f = ClipFades::resolve(&pattern, 48_000, 48_000.0);
        assert_eq!((f.fade_in_len, f.fade_out_len), (240, 240));
        // Unchanged rendered source: no safety ramp, minimums still apply.
        let off = FadeParams {
            safety: SafetyRamp::Off,
            ..p0
        };
        let f = ClipFades::resolve(&off, 48_000, 48_000.0);
        assert_eq!((f.fade_in_len, f.fade_out_len), (0, 10));
    }

    #[test]
    fn resolve_clamps_to_half_the_clip() {
        let p = FadeParams {
            fade_in_len: 30_000,
            fade_out_len: 1_000,
            auto_fade_out_len: 2_000,
            ..params(48_000.0)
        };
        let f = ClipFades::resolve(&p, 48_000, 48_000.0);
        assert_eq!((f.fade_in_len, f.fade_out_len), (24_000, 2_000));
        // Tiny clip: everything bounded by half the length.
        let f = ClipFades::resolve(&p, 101, 48_000.0);
        assert_eq!((f.fade_in_len, f.fade_out_len), (50, 50));
        assert_eq!(ClipFades::resolve(&p, 0, 48_000.0), ClipFades::NONE);
    }

    #[test]
    fn a_minimum_fade_shape_applies_only_where_the_minimum_decides_the_length() {
        let base = FadeParams {
            min_fade_in_shape: Some(FadeShape::SCurve),
            min_fade_out_shape: Some(FadeShape::Exponential),
            ..params(48_000.0)
        };
        // Minimums (144/240) are longer than the user fades (0): their shapes play.
        let f = ClipFades::resolve(&base, 48_000, 48_000.0);
        assert_eq!(f.fade_in_curve.shape, FadeShape::SCurve);
        assert_eq!(f.fade_out_curve.shape, FadeShape::Exponential);
        assert!((f.fade_out_curve.tension - NEUTRAL_TENSION).abs() < f32::EPSILON);
        // A longer user fade decides the length: the user curve stays.
        let long = FadeParams {
            fade_in_len: 1_000,
            fade_out_len: 1_000,
            ..base
        };
        let f = ClipFades::resolve(&long, 48_000, 48_000.0);
        assert_eq!(f.fade_in_curve, long.fade_in);
        assert_eq!(f.fade_out_curve, long.fade_out);
        // No shape: the curve the fade had before shapes existed.
        let none = FadeParams {
            min_fade_in_shape: None,
            min_fade_out_shape: None,
            ..base
        };
        assert_eq!(
            ClipFades::resolve(&none, 48_000, 48_000.0),
            ClipFades::resolve(&params(48_000.0), 48_000, 48_000.0)
        );
    }

    #[test]
    fn disabled_user_fades_keep_auto_fades_with_neutral_curve() {
        let p = FadeParams {
            enabled: false,
            fade_in_len: 5_000,
            auto_fade_in_len: 1_000,
            ..params(48_000.0)
        };
        let f = ClipFades::resolve(&p, 48_000, 48_000.0);
        assert_eq!((f.fade_in_len, f.fade_out_len), (1_000, 240));
        assert_eq!(f.fade_in_curve, FadeCurve::NEUTRAL);
        assert_eq!(f.fade_out_curve, FadeCurve::NEUTRAL);
    }

    #[test]
    fn gain_at_follows_legacy_positions() {
        let linear = FadeCurve {
            shape: FadeShape::Linear,
            tension: NEUTRAL_TENSION,
        };
        let f = ClipFades {
            fade_in_curve: linear,
            fade_out_curve: linear,
            fade_in_len: 4,
            fade_out_len: 4,
        };
        let gains: Vec<f32> = (0..16).map(|i| f.gain_at(i, 16)).collect();
        let expected = [
            0.0, 0.25, 0.5, 0.75, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 0.75, 0.5, 0.25, 0.0,
        ];
        for (g, e) in gains.iter().zip(expected) {
            assert_eq!(g.to_bits(), f32::to_bits(e));
        }
        for i in 0..16 {
            assert_eq!(f.is_fading(i, 16), !(4..12).contains(&i));
            if !f.is_fading(i, 16) {
                assert_eq!(f.gain_at(i, 16).to_bits(), 1.0_f32.to_bits());
            }
        }
        // No fades: unity everywhere.
        assert!((0..16).all(|i| ClipFades::NONE.gain_at(i, 16).to_bits() == 1.0_f32.to_bits()));
        assert!(!ClipFades::NONE.is_fading(0, 16));
    }

    #[test]
    fn equal_power_fade_gain() {
        let f = ClipFades {
            fade_in_len: 8,
            fade_out_len: 8,
            ..ClipFades::NONE
        };
        // Frame 4 of an 8-frame equal-power fade-in: sin(pi/4).
        assert_close(f.gain_at(4, 100), 0.707_106_77, 1e-7);
        // Fade-out: frame len-4 -> t = 5/8 -> cos(5pi/16).
        assert_close(f.gain_at(96, 100), 0.555_570_24, 1e-6);
        assert_close(f.gain_at(99, 100), 0.0, 1e-7);
    }
}
