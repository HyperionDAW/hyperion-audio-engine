//! Parameter identity, metadata and plain <-> normalized mapping.
//!
//! Automation and the engine always carry normalized values (`0.0..=1.0`). [`ParamRange`]
//! converts to the plain (display/DSP) value. [`ParamRange::Skewed`] keeps the curves that HyperION
//! 1.x projects were saved with, so that their automation maps to identical plain values.

use core::ops::{BitOr, BitOrAssign};

/// Stable parameter identifier (unique within one processor).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[repr(transparent)]
pub struct ParamId(pub u32);

/// Mapping between plain values and normalized `0.0..=1.0`.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum ParamRange {
    /// Linear `min..=max`.
    Linear {
        /// Plain value at 0.
        min: f64,
        /// Plain value at 1.
        max: f64,
    },
    /// Skewed range: `normalized = proportion^skew` (or the symmetric variant around the centre),
    /// with optional snapping to multiples of `interval` from `min`.
    Skewed {
        /// Plain value at 0.
        min: f64,
        /// Plain value at 1.
        max: f64,
        /// Skew exponent (1 = linear, < 1 expands the low end).
        skew: f64,
        /// Apply the skew symmetrically around the centre.
        symmetric: bool,
        /// Snap interval in plain units (0 = continuous).
        interval: f64,
    },
    /// Integer steps `min..=max`.
    Stepped {
        /// Lowest value.
        min: i32,
        /// Highest value.
        max: i32,
    },
    /// Logarithmic `min..=max` (both must be > 0), for frequencies and times.
    Logarithmic {
        /// Plain value at 0.
        min: f64,
        /// Plain value at 1.
        max: f64,
    },
}

fn is_unity(skew: f64) -> bool {
    (skew - 1.0).abs() <= f64::EPSILON
}

fn proportion(value: f64, min: f64, max: f64) -> f64 {
    if max > min {
        ((value - min) / (max - min)).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Rounds `value` to the nearest step of `interval` counted from `min` (ties go up), then keeps
/// it inside the range. `interval` 0 leaves the value continuous.
fn snap_to_grid(value: f64, min: f64, max: f64, interval: f64) -> f64 {
    let on_grid = if interval > 0.0 {
        let steps = ((value - min) / interval + 0.5).floor();
        min + interval * steps
    } else {
        value
    };
    on_grid.clamp(min.min(max), max.max(min))
}

/// The bend of a skewed range: no exponent when it is 1 (straight).
fn skew_curve(skew: f64, symmetric: bool) -> SkewCurve<f64> {
    SkewCurve::new((!is_unity(skew)).then_some(skew), symmetric)
}

/// The floating-point operations a [`SkewCurve`] needs, for `f32` (stock plug-in parameters,
/// which store single-precision values) and `f64` ([`ParamRange`]).
pub trait CurveFloat:
    Copy
    + PartialOrd
    + core::ops::Add<Output = Self>
    + core::ops::Sub<Output = Self>
    + core::ops::Mul<Output = Self>
    + core::ops::Div<Output = Self>
{
    /// `0`.
    const ZERO: Self;
    /// `1`.
    const ONE: Self;
    /// `2`.
    const TWO: Self;
    /// Natural logarithm.
    fn ln(self) -> Self;
    /// `e^self`.
    fn exp(self) -> Self;
    /// `self^e`.
    fn powf(self, e: Self) -> Self;
    /// Magnitude.
    fn abs(self) -> Self;
}

macro_rules! curve_float {
    ($t:ty) => {
        impl CurveFloat for $t {
            const ZERO: Self = 0.0;
            const ONE: Self = 1.0;
            const TWO: Self = 2.0;
            #[inline]
            fn ln(self) -> Self {
                <$t>::ln(self)
            }
            #[inline]
            fn exp(self) -> Self {
                <$t>::exp(self)
            }
            #[inline]
            fn powf(self, e: Self) -> Self {
                <$t>::powf(self, e)
            }
            #[inline]
            fn abs(self) -> Self {
                <$t>::abs(self)
            }
        }
    };
}
curve_float!(f32);
curve_float!(f64);

/// The shape between a range's proportion `p` (`0..=1` along `min..max`) and the normalised
/// value `n` stored for automation and state.
///
/// - Straight: `n = p`.
/// - Bent by an exponent `e`: `n = p^e`, so `p = n^(1/e)` (computed as `exp(ln(n) / e)`).
///   `e < 1` gives the low end more of the travel.
/// - Mirrored: the same bend applied to the distance from the middle, `d = 2p - 1`, keeping its
///   sign: `n = (1 + sign(d) |d|^e) / 2`. Without an exponent a mirrored curve is straight but
///   places values from the middle: `value = min + span / 2 * (1 + d)`.
///
/// The arithmetic is written once here and fixed: saved projects and automation key on the
/// exact normalised values (`tests/param_range_identity.rs` pins every bit).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SkewCurve<T> {
    exponent: Option<T>,
    mirrored: bool,
}

impl<T: CurveFloat> SkewCurve<T> {
    /// A curve with the bend `exponent` (`None`: straight), mirrored around the middle or not.
    #[must_use]
    pub const fn new(exponent: Option<T>, mirrored: bool) -> Self {
        Self { exponent, mirrored }
    }

    /// Proportion along the range -> normalised value.
    #[must_use]
    pub fn normalise(&self, proportion: T) -> T {
        let Some(e) = self.exponent else {
            return proportion;
        };
        if !self.mirrored {
            return proportion.powf(e);
        }
        let d = T::TWO * proportion - T::ONE;
        let bent = d.abs().powf(e);
        let signed = if d < T::ZERO { T::ZERO - bent } else { bent };
        (T::ONE + signed) / T::TWO
    }

    /// Normalised value (already clamped to `0..=1`) -> plain value on `min + span * ...`.
    #[must_use]
    pub fn place(&self, min: T, span: T, normalised: T) -> T {
        if !self.mirrored {
            let p = match self.exponent {
                Some(e) if normalised > T::ZERO => (normalised.ln() / e).exp(),
                _ => normalised,
            };
            return min + span * p;
        }
        let mut d = T::TWO * normalised - T::ONE;
        if let Some(e) = self.exponent
            && d != T::ZERO
        {
            let bent = (d.abs().ln() / e).exp();
            d = if d < T::ZERO { T::ZERO - bent } else { bent };
        }
        min + span / T::TWO * (T::ONE + d)
    }
}

impl ParamRange {
    /// Plain value -> normalized `0.0..=1.0`.
    pub fn to_normalized(&self, plain: f64) -> f64 {
        if plain.is_nan() {
            return 0.0;
        }
        match *self {
            Self::Linear { min, max } => proportion(plain, min, max),
            Self::Skewed {
                min,
                max,
                skew,
                symmetric,
                ..
            } => skew_curve(skew, symmetric).normalise(proportion(plain, min, max)),
            Self::Stepped { min, max } => {
                if max <= min {
                    0.0
                } else {
                    let (min, max) = (f64::from(min), f64::from(max));
                    ((plain.round() - min) / (max - min)).clamp(0.0, 1.0)
                }
            }
            Self::Logarithmic { min, max } => {
                if min > 0.0 && max > min {
                    ((plain.clamp(min, max) / min).ln() / (max / min).ln()).clamp(0.0, 1.0)
                } else {
                    proportion(plain, min, max)
                }
            }
        }
    }

    /// Normalized value (clamped to `0.0..=1.0`; NaN maps to 0) -> plain value.
    pub fn to_plain(&self, normalized: f64) -> f64 {
        let n = if normalized.is_nan() {
            0.0
        } else {
            normalized.clamp(0.0, 1.0)
        };
        match *self {
            Self::Linear { min, max } => min + (max - min) * n,
            Self::Skewed {
                min,
                max,
                skew,
                symmetric,
                interval,
            } => {
                let value = skew_curve(skew, symmetric).place(min, max - min, n);
                snap_to_grid(value, min, max, interval)
            }
            Self::Stepped { min, max } => {
                let (min, max) = (f64::from(min), f64::from(max));
                (min + (max - min) * n).round()
            }
            Self::Logarithmic { min, max } => {
                if min > 0.0 && max > min {
                    min * (max / min).powf(n)
                } else {
                    min + (max - min) * n
                }
            }
        }
    }

    /// Number of discrete steps (0 = continuous).
    pub fn step_count(&self) -> u32 {
        match *self {
            Self::Stepped { min, max } => max.abs_diff(min),
            _ => 0,
        }
    }

    /// Skew exponent that maps `centre` to normalized 0.5 for a non-symmetric skewed range.
    pub fn exponent_placing_midpoint_at(min: f64, max: f64, centre: f64) -> f64 {
        0.5f64.ln() / ((centre - min) / (max - min)).ln()
    }
}

/// Parameter capability flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ParamFlags(u32);

impl ParamFlags {
    /// No flags.
    pub const NONE: Self = Self(0);
    /// Can be automated.
    pub const AUTOMATABLE: Self = Self(1 << 0);
    /// Read-only (meters, readouts).
    pub const READ_ONLY: Self = Self(1 << 1);
    /// The processor's bypass parameter.
    pub const BYPASS: Self = Self(1 << 2);
    /// Hidden from generic UIs.
    pub const HIDDEN: Self = Self(1 << 3);
    /// Value list (choice) parameter.
    pub const LIST: Self = Self(1 << 4);
    /// Supports modulation offsets.
    pub const MODULATABLE: Self = Self(1 << 5);
    /// Program-change parameter.
    pub const PROGRAM_CHANGE: Self = Self(1 << 6);

    /// `true` if every flag in `other` is set.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Raw bits.
    pub const fn bits(self) -> u32 {
        self.0
    }
}

impl BitOr for ParamFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for ParamFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Parameter metadata (off the audio thread).
#[derive(Debug, Clone, PartialEq)]
pub struct ParamInfo {
    /// Identifier.
    pub id: ParamId,
    /// Full name.
    pub name: String,
    /// Short name for narrow displays.
    pub short_name: String,
    /// Unit label ("dB", "Hz", "%").
    pub unit: String,
    /// Group/section path ("Filter/Envelope").
    pub group: String,
    /// Plain <-> normalized mapping.
    pub range: ParamRange,
    /// Default value, normalized.
    pub default_normalized: f64,
    /// Capability flags.
    pub flags: ParamFlags,
}

impl ParamInfo {
    /// An automatable parameter with the given range and plain default.
    pub fn new(
        id: ParamId,
        name: impl Into<String>,
        range: ParamRange,
        default_plain: f64,
    ) -> Self {
        let name = name.into();
        Self {
            id,
            short_name: name.clone(),
            name,
            unit: String::new(),
            group: String::new(),
            default_normalized: range.to_normalized(default_plain),
            range,
            flags: ParamFlags::AUTOMATABLE,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn linear_round_trip() {
        let r = ParamRange::Linear {
            min: -24.0,
            max: 24.0,
        };
        assert!(close(r.to_normalized(0.0), 0.5));
        assert!(close(r.to_plain(r.to_normalized(6.0)), 6.0));
        assert!(close(r.to_plain(f64::NAN), -24.0));
    }

    #[test]
    fn nan_maps_to_zero_in_every_range() {
        let skewed = |symmetric| ParamRange::Skewed {
            min: -24.0,
            max: 24.0,
            skew: 0.3,
            symmetric,
            interval: 0.0,
        };
        for r in [
            ParamRange::Linear { min: 1.0, max: 2.0 },
            skewed(false),
            skewed(true),
            ParamRange::Stepped { min: -3, max: 4 },
            ParamRange::Logarithmic {
                min: 20.0,
                max: 20_000.0,
            },
        ] {
            assert_eq!(r.to_normalized(f64::NAN).to_bits(), 0, "{r:?}");
        }
    }

    #[test]
    fn skewed_centre_maps_to_half() {
        let skew = ParamRange::exponent_placing_midpoint_at(20.0, 20_000.0, 1_000.0);
        let r = ParamRange::Skewed {
            min: 20.0,
            max: 20_000.0,
            skew,
            symmetric: false,
            interval: 0.0,
        };
        assert!(close(r.to_normalized(1_000.0), 0.5));
        for plain in [20.0, 55.5, 440.0, 1_000.0, 9_999.0, 20_000.0] {
            assert!((r.to_plain(r.to_normalized(plain)) - plain).abs() < 1e-6);
        }
    }

    #[test]
    fn symmetric_skew_is_centred() {
        let r = ParamRange::Skewed {
            min: -1.0,
            max: 1.0,
            skew: 0.5,
            symmetric: true,
            interval: 0.0,
        };
        assert!(close(r.to_normalized(0.0), 0.5));
        assert!(close(r.to_plain(0.5), 0.0));
        assert!((r.to_plain(r.to_normalized(0.3)) - 0.3).abs() < 1e-9);
        assert!((r.to_plain(r.to_normalized(-0.7)) + 0.7).abs() < 1e-9);
    }

    #[test]
    fn interval_snaps() {
        let r = ParamRange::Skewed {
            min: 0.0,
            max: 10.0,
            skew: 1.0,
            symmetric: false,
            interval: 0.5,
        };
        assert!(close(r.to_plain(0.33), 3.5));
    }

    #[test]
    fn stepped_and_log() {
        let s = ParamRange::Stepped { min: 1, max: 5 };
        assert_eq!(s.step_count(), 4);
        assert!(close(s.to_plain(0.5), 3.0));
        let l = ParamRange::Logarithmic {
            min: 20.0,
            max: 20_000.0,
        };
        assert!((l.to_plain(l.to_normalized(632.455_532)) - 632.455_532).abs() < 1e-6);
        assert!(close(l.to_normalized(632.455_532_033_675_9), 0.5));
    }

    #[test]
    fn flags_compose() {
        let f = ParamFlags::AUTOMATABLE | ParamFlags::BYPASS;
        assert!(f.contains(ParamFlags::BYPASS));
        assert!(!f.contains(ParamFlags::READ_ONLY));
    }
}
