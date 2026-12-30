//! Pan and balance laws.
//!
//! The legacy mixer and clip player use a **linear balance** law: the louder side stays at
//! unity and only the opposite side is attenuated (`pan` in `-1..=1`, 0 = centre, no centre
//! attenuation). [`PanLaw::LegacyBalance`] reproduces it exactly.
//!
//! The other three are the textbook laws for a normalised position `p = (pan + 1) / 2`: each
//! side's gain is a *shape* of its distance from the opposite edge (`left = shape(1 - p)`,
//! `right = shape(p)`) times a *centre boost* that brings the centre back to unity. Constant
//! power uses `sin(pi/2 x)` (equal power because `sin^2 + cos^2 = 1`; see Roads, *The
//! Computer Music Tutorial*, 1996, ch. "Spatialisation"), linear uses `x`, and the compromise
//! law takes the geometric mean of their centre levels (-4.5 dB).

use crate::smooth::GainRamp;

/// A pan/balance law.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PanLaw {
    /// The legacy mixer and clip player: `L = 1 - max(pan, 0)`, `R = 1 + min(pan, 0)`; the
    /// near side stays at unity.
    #[default]
    LegacyBalance,
    /// Constant power (-3 dB centre before the boost): each side is `sin(pi/2 x)`, boost
    /// `sqrt 2`, so `L^2 + R^2` is the same everywhere.
    ConstantPower,
    /// Halfway between constant power and linear (-4.5 dB centre): the constant-power gains
    /// raised to 1.5, boost `2^(3/4)`.
    Compromise,
    /// Linear (-6 dB centre): each side is `x`, boost 2, so `L + R` is the same everywhere.
    Linear,
}

/// Gain shape of one side for the position `x` in `0..=1` measured from the opposite edge
/// (`x = 1` is the side's own hard pan), before the centre boost.
fn side_shape(law: PanLaw, x: f64) -> f64 {
    let quarter_turn = |x: f64| (0.5 * core::f64::consts::PI * x).sin();
    match law {
        PanLaw::LegacyBalance => 1.0,
        PanLaw::ConstantPower => quarter_turn(x),
        PanLaw::Compromise => quarter_turn(x).powf(1.5),
        PanLaw::Linear => x,
    }
}

/// Factor that lifts the law's centre gain back to unity (`1 / shape(1/2)`).
fn centre_boost(law: PanLaw) -> f64 {
    match law {
        PanLaw::LegacyBalance => 1.0,
        PanLaw::ConstantPower => core::f64::consts::SQRT_2,
        PanLaw::Compromise => 2f64.powf(0.75),
        PanLaw::Linear => 2.0,
    }
}

/// Returns `(left, right)` gains for `pan` in `-1.0..=1.0` (clamped; NaN is treated as 0).
pub fn pan_gains(law: PanLaw, pan: f32) -> (f32, f32) {
    let pan = if pan.is_nan() {
        0.0
    } else {
        pan.clamp(-1.0, 1.0)
    };
    if law == PanLaw::LegacyBalance {
        return (balance_left(pan), balance_right(pan));
    }
    let position = f64::from((pan + 1.0) * 0.5);
    let boost = centre_boost(law);
    (
        (side_shape(law, 1.0 - position) * boost) as f32,
        (side_shape(law, position) * boost) as f32,
    )
}

/// Legacy balance gain for the left channel.
#[inline]
pub fn balance_left(pan: f32) -> f32 {
    let p = pan.clamp(-1.0, 1.0);
    if p <= 0.0 { 1.0 } else { 1.0 - p }
}

/// Legacy balance gain for the right channel.
#[inline]
pub fn balance_right(pan: f32) -> f32 {
    let p = pan.clamp(-1.0, 1.0);
    if p >= 0.0 { 1.0 } else { 1.0 + p }
}

/// Mixer-node fader + balance with a per-block ramp across parameter changes: volume and the
/// balance law fold into one gain per
/// channel and any change since the previous block is ramped over the block.
#[derive(Clone, Copy, Debug, Default)]
pub struct FaderPan {
    left: GainRamp,
    right: GainRamp,
}

impl FaderPan {
    /// Forgets the previous gains (next block starts at its target).
    pub fn reset(&mut self) {
        self.left.reset();
        self.right.reset();
    }

    /// Applies volume + balance to a stereo pair of equal-length slices.
    pub fn apply_stereo(&mut self, left: &mut [f32], right: &mut [f32], volume: f32, pan: f32) {
        self.left.apply(left, volume * balance_left(pan));
        self.right.apply(right, volume * balance_right(pan));
    }

    /// Applies volume only to a mono channel (no balance law, as in the legacy mixer).
    pub fn apply_mono(&mut self, samples: &mut [f32], volume: f32) {
        self.left.apply(samples, volume);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_balance_is_linear_with_unity_centre() {
        assert_eq!(pan_gains(PanLaw::LegacyBalance, 0.0), (1.0, 1.0));
        assert_eq!(pan_gains(PanLaw::LegacyBalance, 1.0), (0.0, 1.0));
        assert_eq!(pan_gains(PanLaw::LegacyBalance, -1.0), (1.0, 0.0));
        assert_eq!(pan_gains(PanLaw::LegacyBalance, 0.25), (0.75, 1.0));
        assert_eq!(pan_gains(PanLaw::LegacyBalance, -0.25), (1.0, 0.75));
        assert_eq!(pan_gains(PanLaw::LegacyBalance, 7.0), (0.0, 1.0));
        assert_eq!(pan_gains(PanLaw::LegacyBalance, f32::NAN), (1.0, 1.0));
    }

    #[test]
    fn every_law_has_a_unity_centre() {
        // With the rule's boost the centre lands at unity: sin(pi/4) * sqrt(2) = 1.
        let (l, r) = pan_gains(PanLaw::ConstantPower, 0.0);
        assert!((l - r).abs() < 1e-6);
        assert!((l - 1.0).abs() < 1e-6);
        let (l, _) = pan_gains(PanLaw::Compromise, 0.0);
        assert!((l - 1.0).abs() < 1e-5, "{l}");
        // Hard pan: the far side is silent, the near side carries the boost.
        let (l, r) = pan_gains(PanLaw::ConstantPower, -1.0);
        assert!((l - core::f32::consts::SQRT_2).abs() < 1e-6 && r.abs() < 1e-7);
    }

    #[test]
    fn constant_power_sums_to_boost_squared() {
        for i in 0..=20 {
            let pan = -1.0 + i as f32 * 0.1;
            let (l, r) = pan_gains(PanLaw::ConstantPower, pan);
            assert!((l * l + r * r - 2.0).abs() < 1e-5, "{pan}");
        }
    }

    #[test]
    fn linear_law_keeps_the_sum() {
        assert_eq!(pan_gains(PanLaw::Linear, 0.0), (1.0, 1.0));
        assert_eq!(pan_gains(PanLaw::Linear, 1.0), (0.0, 2.0));
    }

    #[test]
    fn fader_pan_ramps_between_blocks_and_holds_unity() {
        let mut f = FaderPan::default();
        let mut l = [1.0f32; 4];
        let mut r = [1.0f32; 4];
        f.apply_stereo(&mut l, &mut r, 1.0, 0.0);
        assert_eq!((l, r), ([1.0; 4], [1.0; 4]));
        let mut l = [1.0f32; 4];
        let mut r = [1.0f32; 4];
        f.apply_stereo(&mut l, &mut r, 1.0, 1.0);
        assert_eq!(l, [1.0, 0.75, 0.5, 0.25]);
        assert_eq!(r, [1.0; 4]);
    }
}

#[cfg(test)]
mod golden_tests {
    use super::*;
    use crate::golden;

    const LAWS: [PanLaw; 4] = [
        PanLaw::LegacyBalance,
        PanLaw::ConstantPower,
        PanLaw::Compromise,
        PanLaw::Linear,
    ];

    /// `(left, right)` of every law over a dense pan grid including out-of-range values and
    /// NaN; compared bit for bit with `tests/golden/pan_laws.f32`.
    fn gains() -> Vec<f32> {
        let mut out = Vec::new();
        for &law in &LAWS {
            for i in -125..=125 {
                let (l, r) = pan_gains(law, i as f32 * 0.01);
                out.extend([l, r]);
            }
            let (l, r) = pan_gains(law, f32::NAN);
            out.extend([l, r]);
        }
        out
    }

    #[test]
    #[ignore = "writes tests/golden/pan_laws.f32 from the current implementation"]
    fn record_golden() {
        golden::record_f32("pan_laws.f32", &gains());
    }

    #[test]
    fn matches_recorded_output() {
        golden::assert_f32("pan_laws.f32", &gains());
    }
}
