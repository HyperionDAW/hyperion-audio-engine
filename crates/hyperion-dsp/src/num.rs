//! Minimal floating-point abstraction so filters and smoothers can run in `f32` (the legacy
//! `float` processing) or `f64` (the legacy `double` biquads) from one implementation.

use core::fmt::Debug;
use core::ops::{Add, AddAssign, Div, Mul, MulAssign, Neg, Sub, SubAssign};

/// `f32` or `f64`.
///
/// Constants and coefficient maths that the legacy code evaluates in `double` are computed in
/// `f64` and narrowed with [`Float::from_f64`], mirroring the original cast placement.
pub trait Float:
    Copy
    + Debug
    + Default
    + PartialOrd
    + Add<Output = Self>
    + Sub<Output = Self>
    + Mul<Output = Self>
    + Div<Output = Self>
    + Neg<Output = Self>
    + AddAssign
    + SubAssign
    + MulAssign
    + Send
    + Sync
    + 'static
{
    /// Additive identity.
    const ZERO: Self;
    /// Multiplicative identity.
    const ONE: Self;
    /// Narrows an `f64` (rounds to nearest for `f32`).
    fn from_f64(v: f64) -> Self;
    /// Widens to `f64` (exact).
    fn to_f64(self) -> f64;
    /// Absolute value.
    fn abs(self) -> Self;
    /// Square root.
    fn sqrt(self) -> Self;
    /// Natural exponential.
    fn exp(self) -> Self;
    /// Natural logarithm.
    fn ln(self) -> Self;
    /// `self` raised to `e`.
    fn powf(self, e: Self) -> Self;
    /// `true` unless NaN or infinite.
    fn is_finite(self) -> bool;
}

macro_rules! impl_float {
    ($t:ty) => {
        impl Float for $t {
            const ZERO: Self = 0.0;
            const ONE: Self = 1.0;
            #[inline(always)]
            fn from_f64(v: f64) -> Self {
                v as $t
            }
            #[inline(always)]
            fn to_f64(self) -> f64 {
                f64::from(self)
            }
            #[inline(always)]
            fn abs(self) -> Self {
                <$t>::abs(self)
            }
            #[inline(always)]
            fn sqrt(self) -> Self {
                <$t>::sqrt(self)
            }
            #[inline(always)]
            fn exp(self) -> Self {
                <$t>::exp(self)
            }
            #[inline(always)]
            fn ln(self) -> Self {
                <$t>::ln(self)
            }
            #[inline(always)]
            fn powf(self, e: Self) -> Self {
                <$t>::powf(self, e)
            }
            #[inline(always)]
            fn is_finite(self) -> bool {
                <$t>::is_finite(self)
            }
        }
    };
}

impl_float!(f32);
impl_float!(f64);

/// The level below which a filter or delay-line state counts as silence: `2^-40`, about
/// `9.1e-13` (-241 dBFS). Why this level:
///
/// * It is `2^16` below the smallest step of 24-bit audio (`2^-24`), so zeroing a value this
///   small cannot change a 24-bit sample even after 96 dB of gain.
/// * It is `2^86` above the smallest normal `f32` (`2^-126`), so a state that decays towards
///   silence reaches it and is zeroed long before it could become subnormal (subnormal
///   arithmetic is many times slower on x86 and is what makes a silent tail cost CPU).
/// * It is a power of two, so the comparison is exact in `f32` and `f64` alike.
pub const QUIET_FLOOR: f64 = 9.094_947_017_729_282e-13;

/// Flushes values whose magnitude is at most [`QUIET_FLOOR`] to exactly `+0`, so a filter
/// state cannot decay into subnormals. NaN is flushed to `+0` as well (the comparison
/// `|x| > t` is false for NaN): a NaN that reached a feedback state would otherwise stay
/// there for good.
#[inline(always)]
pub fn flush_tiny<F: Float>(x: F) -> F {
    if x.abs() > F::from_f64(QUIET_FLOOR) {
        x
    } else {
        F::ZERO
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rule stated case by case: NaN and every value within `2^-40` of zero (both signs,
    /// the bound included) become `+0`; everything else passes unchanged.
    fn expected<F: Float>(x: F) -> F {
        let t = F::from_f64(QUIET_FLOOR);
        let tiny = x.abs() <= t;
        let nan = x.partial_cmp(&x).is_none();
        if nan || tiny { F::ZERO } else { x }
    }

    #[test]
    fn follows_the_stated_rule_bitwise_f32() {
        let t = QUIET_FLOOR as f32;
        let mut cases = vec![
            0.0,
            -0.0,
            f32::NAN,
            -f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::MIN_POSITIVE,
            -f32::MIN_POSITIVE,
            f32::from_bits(1),
            f32::from_bits(0x8000_0001),
            f32::MAX,
            f32::MIN,
            t,
            -t,
            f32::from_bits(t.to_bits() + 1),
            f32::from_bits(t.to_bits() - 1),
            -f32::from_bits(t.to_bits() + 1),
            -f32::from_bits(t.to_bits() - 1),
        ];
        // A stride through the whole bit space covers every exponent and many mantissas.
        cases.extend((0..=u32::MAX).step_by(251).map(f32::from_bits));
        for x in cases {
            assert_eq!(
                flush_tiny(x).to_bits(),
                expected(x).to_bits(),
                "{:#x}",
                x.to_bits()
            );
        }
    }

    #[test]
    fn follows_the_stated_rule_bitwise_f64() {
        let t = QUIET_FLOOR;
        let mut cases = vec![
            0.0,
            -0.0,
            f64::NAN,
            -f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MIN_POSITIVE,
            -f64::MIN_POSITIVE,
            f64::from_bits(1),
            f64::from_bits(0x8000_0000_0000_0001),
            f64::MAX,
            f64::MIN,
            t,
            -t,
            f64::from_bits(t.to_bits() + 1),
            f64::from_bits(t.to_bits() - 1),
            -f64::from_bits(t.to_bits() + 1),
            -f64::from_bits(t.to_bits() - 1),
        ];
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..2_000_000 {
            // xorshift64 sweep over the bit space
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            cases.push(f64::from_bits(state));
        }
        for x in cases {
            assert_eq!(
                flush_tiny(x).to_bits(),
                expected(x).to_bits(),
                "{:#x}",
                x.to_bits()
            );
        }
    }

    #[test]
    fn quiet_floor_is_two_to_the_minus_40() {
        assert_eq!(QUIET_FLOOR, 2f64.powi(-40));
        assert_eq!(f64::from(QUIET_FLOOR as f32), QUIET_FLOOR);
    }

    #[test]
    fn zero_result_is_positive_zero() {
        assert_eq!(flush_tiny(-0.0f32).to_bits(), 0);
        assert_eq!(flush_tiny(-1.0e-13f32).to_bits(), 0);
        assert_eq!(flush_tiny(1.0e-12f32), 1.0e-12);
        assert_eq!(flush_tiny(f32::NAN).to_bits(), 0);
        assert_eq!(flush_tiny(0.5f32), 0.5);
        assert_eq!(flush_tiny(-0.5f64), -0.5);
    }
}
