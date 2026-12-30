//! Biquad filters in three flavours.
//!
//! 1. [`FloatBiquadCoeffs`] + [`FloatBiquad`]: the float flavour — coefficients computed
//!    in `f64`, stored as `f32`, transposed direct form II in `f32` whose state is flushed below
//!    [`QUIET_FLOOR`] after every sample. Used by
//!    the multiband crossovers, creative filter, de-resonator and noise-reduction detectors.
//! 2. [`BiquadCoeffs`] + [`Biquad`]: the HyperEQ/MasterLab flavour — RBJ cookbook designs in
//!    `f64` with input clamps and a Jury stability check, transposed DF-II in `f64`.
//! 3. [`RampedBiquad`]: HyperEQ's stage that interpolates coefficients linearly over a ramp.
//!
//! Every design is the public RBJ "Audio EQ Cookbook" (R. Bristow-Johnson); the lower bounds
//! and the denormal rule of the `f32` flavour are additions to it (see `Cookbook`, `PassSection` and
//! [`FloatBiquad`]).

use crate::num::QUIET_FLOOR;
use core::f64::consts::{SQRT_2, TAU};

// ---------------------------------------------------------------------------------------
// f32 IIR flavour
// ---------------------------------------------------------------------------------------

/// Normalised `f32` coefficient set `[b0, b1, b2, a1, a2]` (a0 is implicitly 1).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FloatBiquadCoeffs {
    /// `[b0, b1, b2, a1, a2]`.
    pub c: [f32; 5],
}

/// Lowest frequency the cookbook shelves and peaks are designed at (see `Cookbook`).
pub const LOWEST_EQ_HZ: f64 = 1.0;
/// Deepest cut (linear gain, -120 dB) the cookbook shelves and peaks are designed at (see
/// `Cookbook`).
pub const DEEPEST_CUT_GAIN: f32 = 1e-6;

/// Q of a Butterworth (maximally flat) 2nd-order section, `1 / sqrt(2)`.
pub const DEFAULT_Q: f64 = 1.0 / SQRT_2;

/// The cookbook's terms for the pass, notch and all-pass sections (R. Bristow-Johnson, "Cookbook
/// formulae for audio EQ biquad filter coefficients"): `w0 = 2 pi f0 / fs`, its cosine and
/// `alpha = sin(w0) / (2 Q)`. Every one of these sections shares the denominator
/// `(1 + alpha) - 2 cos(w0) z^-1 + (1 - alpha) z^-2`.
///
/// The corner is bounded below at [`LOWEST_EQ_HZ`], as for the shelves (see `Cookbook`): at
/// 0 Hz `alpha` is 0 and the poles sit on the unit circle.
///
/// `1 - cos(w0)` is evaluated as `2 sin^2(w0 / 2)` (the same value, without the cancellation
/// of two numbers close to 1 at low corners).
#[derive(Clone, Copy)]
struct PassSection {
    /// `cos(w0)`.
    cos_w0: f64,
    /// `1 - cos(w0)`.
    one_minus_cos: f64,
    /// `alpha`.
    alpha: f64,
}

impl PassSection {
    fn new(sample_rate: f64, frequency: f64, q: f64) -> Self {
        let w0 = (TAU * frequency.max(LOWEST_EQ_HZ)) / sample_rate;
        let half_sin = (0.5 * w0).sin();
        Self {
            cos_w0: w0.cos(),
            one_minus_cos: 2.0 * half_sin * half_sin,
            alpha: w0.sin() / (2.0 * q),
        }
    }

    /// Builds the section from the cookbook numerator over the shared denominator.
    fn over_poles(self, b0: f64, b1: f64, b2: f64) -> FloatBiquadCoeffs {
        let Self { cos_w0, alpha, .. } = self;
        FloatBiquadCoeffs::from_raw(b0, b1, b2, 1.0 + alpha, -2.0 * cos_w0, 1.0 - alpha)
    }
}

impl FloatBiquadCoeffs {
    /// Builds from an un-normalised section `(b0 + b1 z^-1 + b2 z^-2) / (a0 + a1 z^-1 + a2 z^-2)`:
    /// divides by `a0` in `f64`, then narrows each of the five coefficients to `f32`.
    pub fn from_raw(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Self {
        let inv_a0 = 1.0 / a0;
        let narrow = |v: f64| (v * inv_a0) as f32;
        Self {
            c: [narrow(b0), narrow(b1), narrow(b2), narrow(a1), narrow(a2)],
        }
    }

    /// Low-pass, the cookbook's LPF: `b = [(1 - cos w0)/2, 1 - cos w0, (1 - cos w0)/2]`.
    pub fn low_pass(sample_rate: f64, frequency: f64, q: f64) -> Self {
        let s = PassSection::new(sample_rate, frequency, q);
        let half = 0.5 * s.one_minus_cos;
        s.over_poles(half, s.one_minus_cos, half)
    }

    /// High-pass, the cookbook's HPF: `b = [(1 + cos w0)/2, -(1 + cos w0), (1 + cos w0)/2]`.
    pub fn high_pass(sample_rate: f64, frequency: f64, q: f64) -> Self {
        let s = PassSection::new(sample_rate, frequency, q);
        let one_plus_cos = 1.0 + s.cos_w0;
        let half = 0.5 * one_plus_cos;
        s.over_poles(half, -one_plus_cos, half)
    }

    /// Band-pass with a constant 0 dB peak gain, the cookbook's second BPF:
    /// `b = [alpha, 0, -alpha]`.
    pub fn band_pass(sample_rate: f64, frequency: f64, q: f64) -> Self {
        let s = PassSection::new(sample_rate, frequency, q);
        s.over_poles(s.alpha, 0.0, -s.alpha)
    }

    /// Notch, the cookbook's notch: `b = [1, -2 cos w0, 1]`.
    pub fn notch(sample_rate: f64, frequency: f64, q: f64) -> Self {
        let s = PassSection::new(sample_rate, frequency, q);
        s.over_poles(1.0, -2.0 * s.cos_w0, 1.0)
    }

    /// All-pass, the cookbook's APF: `b = [1 - alpha, -2 cos w0, 1 + alpha]` (the denominator
    /// reversed, so the magnitude is 1 at every frequency).
    pub fn all_pass(sample_rate: f64, frequency: f64, q: f64) -> Self {
        let s = PassSection::new(sample_rate, frequency, q);
        s.over_poles(1.0 - s.alpha, -2.0 * s.cos_w0, 1.0 + s.alpha)
    }
}

/// The shelf and peak sections of R. Bristow-Johnson's "Cookbook formulae for audio EQ biquad
/// filter coefficients", in the cookbook's own terms: `A` (amplitude, `10^(dBgain/40)`), `w0`
/// (centre or corner frequency in radians per sample) and its sine and cosine.
///
/// The designs hand in a linear gain factor and take its square root for `A`. Two bounds keep
/// the formulas defined (they are not part of the cookbook):
/// * the gain factor is bounded below at [`DEEPEST_CUT_GAIN`] (-120 dB): the peaking section
///   divides by `A`, so `A` must stay above zero; and a shelf's pole moves down with its cut
///   (to about `f0·sqrt(A)`), so at the lowest corner (1 Hz) a -120 dB shelf keeps its pole
///   near 0.03 Hz, still dozens of `f32` steps inside the unit circle at 192 kHz, where a
///   deeper cut rounds it onto `z = 1`. A -120 dB band is below the noise of any 20-bit
///   path, so nothing that can be heard is lost;
/// * the frequency is bounded below at [`LOWEST_EQ_HZ`] (1 Hz): at 0 Hz `sin(w0)` and so the
///   cookbook's `alpha` are 0 and the poles sit on the unit circle; 1 Hz is more than four
///   octaves under the audible band, so no musical setting reaches it.
#[derive(Clone, Copy)]
struct Cookbook {
    /// `A`.
    a: f64,
    /// `cos(w0)`.
    cos_w0: f64,
    /// `sin(w0)`.
    sin_w0: f64,
}

impl Cookbook {
    fn new(sample_rate: f64, frequency: f64, gain_factor: f32) -> Self {
        let a = f64::from(gain_factor.max(DEEPEST_CUT_GAIN).sqrt());
        let w0 = (TAU * frequency.max(LOWEST_EQ_HZ)) / sample_rate;
        Self {
            a,
            cos_w0: w0.cos(),
            sin_w0: w0.sin(),
        }
    }

    /// The cookbook's shelf, low (`edge = 1`) or high (`edge = -1`): the high shelf is the low
    /// one with the sign of every `cos(w0)` term flipped, and a factor of `+-1` is exact.
    /// `two_sqrt_a_alpha` is the cookbook's `2 sqrt(A) alpha`, evaluated as
    /// `sin(w0) sqrt(A) / Q`.
    fn shelf(self, edge: f64, q: f64) -> FloatBiquadCoeffs {
        let Self { a, cos_w0, sin_w0 } = self;
        let two_sqrt_a_alpha = sin_w0 * a.sqrt() / q;
        let a_plus_1 = a + 1.0;
        let a_minus_1 = a - 1.0;
        // (A-1) cos w0 and (A+1) cos w0 with the edge's sign.
        let lean = edge * (a_minus_1 * cos_w0);
        let tilt = a_plus_1 * cos_w0;
        let b0 = a * (a_plus_1 - lean + two_sqrt_a_alpha);
        let b1 = a * 2.0 * edge * (a_minus_1 - edge * tilt);
        let b2 = a * (a_plus_1 - lean - two_sqrt_a_alpha);
        let a0 = a_plus_1 + lean + two_sqrt_a_alpha;
        let a1 = -2.0 * edge * (a_minus_1 + edge * tilt);
        let a2 = a_plus_1 + lean - two_sqrt_a_alpha;
        FloatBiquadCoeffs::from_raw(b0, b1, b2, a0, a1, a2)
    }

    /// The cookbook's peakingEQ: `alpha = sin(w0) / (2 Q)`, evaluated as `0.5 sin(w0) / Q`.
    fn peaking(self, q: f64) -> FloatBiquadCoeffs {
        let Self { a, cos_w0, sin_w0 } = self;
        let alpha = 0.5 * sin_w0 / q;
        let b1 = -2.0 * cos_w0;
        FloatBiquadCoeffs::from_raw(
            1.0 + alpha * a,
            b1,
            1.0 - alpha * a,
            1.0 + alpha / a,
            b1,
            1.0 - alpha / a,
        )
    }
}

impl FloatBiquadCoeffs {
    /// Low shelf; `gain_factor` is the power gain factor (its square root is the
    /// cookbook's `A`; see `Cookbook` for the lower bounds).
    pub fn low_shelf(sample_rate: f64, cutoff: f64, q: f64, gain_factor: f32) -> Self {
        Cookbook::new(sample_rate, cutoff, gain_factor).shelf(1.0, q)
    }

    /// High shelf (see [`low_shelf`](Self::low_shelf) for the gain convention).
    pub fn high_shelf(sample_rate: f64, cutoff: f64, q: f64, gain_factor: f32) -> Self {
        Cookbook::new(sample_rate, cutoff, gain_factor).shelf(-1.0, q)
    }

    /// Peaking filter (see [`low_shelf`](Self::low_shelf) for the gain convention).
    pub fn peak(sample_rate: f64, frequency: f64, q: f64, gain_factor: f32) -> Self {
        Cookbook::new(sample_rate, frequency, gain_factor).peaking(q)
    }
}

/// Single-channel `f32` IIR filter: transposed direct form II (Oppenheim and Schafer, *Discrete-Time
/// Signal Processing*, section 6.4; J. O. Smith, *Introduction to Digital Filters*, "Transposed
/// Direct Forms").
///
/// Denormal rule: after every sample, in [`tick`](Self::tick) and in
/// [`process_block`](Self::process_block) alike, the state is cleared to zero once both
/// state words are below [`QUIET_FLOOR`]. The state is what recirculates, so cleaning it is
/// what stops a silent tail from decaying into subnormals; the output itself is left as
/// computed. The two words are cleared together, never one alone: near a pole close to
/// `z = 1` (a low, narrow peak) `s2 ≈ -y` cancels most of `-a1·y ≈ 2y` in `s1`, and zeroing
/// `s2` alone would remove that cancellation and keep the tail alive just above the floor.
/// One rule for both paths means a block gives the same samples as the same samples one at a
/// time, whatever the block size.
#[derive(Clone, Copy, Debug, Default)]
pub struct FloatBiquad {
    /// `None` until coefficients are given (and after [`bypass`](Self::bypass)): the filter
    /// then passes samples through.
    coeffs: Option<FloatBiquadCoeffs>,
    state: Tdf2,
}

impl FloatBiquad {
    /// Creates a filter without coefficients (passes samples through until they are set).
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the coefficients; the state is kept, so a sweep does not click.
    pub fn set_coeffs(&mut self, c: FloatBiquadCoeffs) {
        self.coeffs = Some(c);
    }

    /// Drops the coefficients: the filter passes samples through until new ones are set.
    pub fn bypass(&mut self) {
        self.coeffs = None;
    }

    /// Clears the state.
    pub fn reset(&mut self) {
        self.state = Tdf2::default();
    }

    /// Filters one sample (passes it through without coefficients).
    #[inline(always)]
    pub fn tick(&mut self, input: f32) -> f32 {
        let Some(k) = &self.coeffs else {
            return input;
        };
        let y = self.state.output(k, input);
        self.state = self.state.after(k, input, y).cleaned();
        y
    }

    /// Filters a block in place; does nothing without coefficients. Gives exactly the samples
    /// of [`tick`](Self::tick) called once per sample.
    pub fn process_block(&mut self, samples: &mut [f32]) {
        let Some(k) = self.coeffs else {
            return;
        };
        self.state = samples.iter_mut().fold(self.state, |st, x| {
            let y = st.output(&k, *x);
            let next = st.after(&k, *x, y).cleaned();
            *x = y;
            next
        });
    }
}

/// The two delay words of a transposed direct form II section.
///
/// With `y[n] = b0 x[n] + s1[n-1]`, the difference equation
/// `y = b0 x + b1 x[n-1] + b2 x[n-2] - a1 y[n-1] - a2 y[n-2]` splits into
/// `s1[n] = b1 x[n] - a1 y[n] + s2[n-1]` and `s2[n] = b2 x[n] - a2 y[n]`.
#[derive(Clone, Copy, Debug, Default)]
struct Tdf2 {
    s1: f32,
    s2: f32,
}

impl Tdf2 {
    #[inline(always)]
    fn output(self, k: &FloatBiquadCoeffs, x: f32) -> f32 {
        k.c[0] * x + self.s1
    }

    #[inline(always)]
    fn after(self, k: &FloatBiquadCoeffs, x: f32, y: f32) -> Self {
        let [_, b1, b2, a1, a2] = k.c;
        Self {
            s1: b1 * x - a1 * y + self.s2,
            s2: b2 * x - a2 * y,
        }
    }

    #[inline(always)]
    fn cleaned(self) -> Self {
        let floor = QUIET_FLOOR as f32;
        if self.s1.abs() < floor && self.s2.abs() < floor {
            Self::default()
        } else {
            self
        }
    }
}

// ---------------------------------------------------------------------------------------
// HyperEQ / MasterLab flavour
// ---------------------------------------------------------------------------------------

/// Filter shape of [`BiquadCoeffs::make`] (HyperEQ shape indices 0..=6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BiquadShape {
    /// Peaking bell.
    Peak = 0,
    /// Low shelf.
    LowShelf = 1,
    /// High shelf (uses the corrected cosine sign).
    HighShelf = 2,
    /// High-pass ("low cut").
    HighPass = 3,
    /// Low-pass ("high cut").
    LowPass = 4,
    /// Notch.
    Notch = 5,
    /// Band-pass (constant 0 dB peak gain).
    BandPass = 6,
}

impl BiquadShape {
    /// Maps a stored shape index; an index outside `0..=6` is clamped to the nearest end.
    pub fn from_index(i: i32) -> Self {
        match i.clamp(0, 6) {
            0 => Self::Peak,
            1 => Self::LowShelf,
            2 => Self::HighShelf,
            3 => Self::HighPass,
            4 => Self::LowPass,
            5 => Self::Notch,
            _ => Self::BandPass,
        }
    }
}

/// Normalised `f64` biquad coefficients (`a0 == 1`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BiquadCoeffs {
    /// Feed-forward 0.
    pub b0: f64,
    /// Feed-forward 1.
    pub b1: f64,
    /// Feed-forward 2.
    pub b2: f64,
    /// Feedback 1.
    pub a1: f64,
    /// Feedback 2.
    pub a2: f64,
}

impl Default for BiquadCoeffs {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl BiquadCoeffs {
    /// Pass-through.
    pub const IDENTITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    /// Jury criterion for `z^2 + a1 z + a2`: both poles strictly inside the unit circle.
    pub fn is_stable(&self) -> bool {
        self.a2.abs() < 1.0 && 1.0 + self.a1 + self.a2 > 0.0 && 1.0 - self.a1 + self.a2 > 0.0
    }

    /// `true` if every coefficient is finite.
    pub fn is_finite(&self) -> bool {
        self.b0.is_finite()
            && self.b1.is_finite()
            && self.b2.is_finite()
            && self.a1.is_finite()
            && self.a2.is_finite()
    }

    /// Largest pole magnitude.
    pub fn max_pole_magnitude(&self) -> f64 {
        let disc = self.a1 * self.a1 - 4.0 * self.a2;
        if disc >= 0.0 {
            let r = disc.sqrt();
            ((-self.a1 + r) * 0.5)
                .abs()
                .max(((-self.a1 - r) * 0.5).abs())
        } else {
            // Complex-conjugate pair: |p|^2 = a2.
            self.a2.abs().sqrt()
        }
    }

    /// Magnitude response at `frequency` (0 for non-finite sets or degenerate denominators).
    pub fn magnitude_at(&self, sample_rate: f64, frequency: f64) -> f64 {
        if !self.is_finite() || sample_rate <= 0.0 {
            return 0.0;
        }
        let f = frequency.clamp(0.0, sample_rate * 0.499_999);
        let w = TAU * f / sample_rate;
        let (c1, s1) = (w.cos(), -w.sin());
        let (c2, s2) = ((2.0 * w).cos(), -(2.0 * w).sin());
        let nr = self.b0 + self.b1 * c1 + self.b2 * c2;
        let ni = self.b1 * s1 + self.b2 * s2;
        let dr = 1.0 + self.a1 * c1 + self.a2 * c2;
        let di = self.a1 * s1 + self.a2 * s2;
        let dm = dr.hypot(di);
        if dm > 1.0e-15 { nr.hypot(ni) / dm } else { 0.0 }
    }

    /// Frequency clamp used by the HyperEQ designer: `20 ..= min(20000, 0.45 * max(1000, sr))`.
    pub fn clamp_frequency(sample_rate: f64, frequency: f32) -> f32 {
        let upper = 20.0f32.max(20000.0f32.min((sample_rate.max(1000.0) * 0.45) as f32));
        let f = if frequency.is_finite() {
            frequency
        } else {
            1000.0
        };
        f.clamp(20.0, upper)
    }

    /// RBJ design with HyperION 1.x input sanitising (Q 0.05..40, gain ±36 dB, `A = 10^(g/40)`).
    /// Returns [`IDENTITY`](Self::IDENTITY) if the result is non-finite or unstable.
    pub fn make(
        sample_rate: f64,
        frequency: f32,
        gain_db: f32,
        q: f32,
        shape: BiquadShape,
    ) -> Self {
        let sr = if sample_rate.is_finite() {
            sample_rate.max(1000.0)
        } else {
            44100.0
        };
        let freq = f64::from(Self::clamp_frequency(sr, frequency));
        let safe_q = if q.is_finite() {
            f64::from(q).clamp(0.05, 40.0)
        } else {
            1.0
        };
        let safe_gain = if gain_db.is_finite() {
            f64::from(gain_db).clamp(-36.0, 36.0)
        } else {
            0.0
        };
        let w0 = TAU * freq / sr;
        let alpha = w0.sin() / (2.0 * safe_q);
        let a = 10f64.powf(safe_gain / 40.0);
        let cosw = w0.cos();

        let (nb0, nb1, nb2, na0, na1, na2) = match shape {
            BiquadShape::Peak => (
                1.0 + alpha * a,
                -2.0 * cosw,
                1.0 - alpha * a,
                1.0 + alpha / a,
                -2.0 * cosw,
                1.0 - alpha / a,
            ),
            BiquadShape::LowShelf => {
                let beta = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) - (a - 1.0) * cosw + beta),
                    2.0 * a * ((a - 1.0) - (a + 1.0) * cosw),
                    a * ((a + 1.0) - (a - 1.0) * cosw - beta),
                    (a + 1.0) + (a - 1.0) * cosw + beta,
                    -2.0 * ((a - 1.0) + (a + 1.0) * cosw),
                    (a + 1.0) + (a - 1.0) * cosw - beta,
                )
            }
            BiquadShape::HighShelf => {
                let beta = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) + (a - 1.0) * cosw + beta),
                    -2.0 * a * ((a - 1.0) + (a + 1.0) * cosw),
                    a * ((a + 1.0) + (a - 1.0) * cosw - beta),
                    (a + 1.0) - (a - 1.0) * cosw + beta,
                    2.0 * ((a - 1.0) - (a + 1.0) * cosw),
                    (a + 1.0) - (a - 1.0) * cosw - beta,
                )
            }
            BiquadShape::HighPass => (
                (1.0 + cosw) * 0.5,
                -(1.0 + cosw),
                (1.0 + cosw) * 0.5,
                1.0 + alpha,
                -2.0 * cosw,
                1.0 - alpha,
            ),
            BiquadShape::LowPass => (
                (1.0 - cosw) * 0.5,
                1.0 - cosw,
                (1.0 - cosw) * 0.5,
                1.0 + alpha,
                -2.0 * cosw,
                1.0 - alpha,
            ),
            BiquadShape::Notch => (1.0, -2.0 * cosw, 1.0, 1.0 + alpha, -2.0 * cosw, 1.0 - alpha),
            BiquadShape::BandPass => (alpha, 0.0, -alpha, 1.0 + alpha, -2.0 * cosw, 1.0 - alpha),
        };
        if !na0.is_finite() || na0.abs() < 1.0e-15 {
            return Self::IDENTITY;
        }
        let r = Self {
            b0: nb0 / na0,
            b1: nb1 / na0,
            b2: nb2 / na0,
            a1: na1 / na0,
            a2: na2 / na0,
        };
        if r.is_finite() && r.is_stable() {
            r
        } else {
            Self::IDENTITY
        }
    }

    /// Normalises an un-normalised `(b0 b1 b2 | a0 a1 a2)` set: `inv = 1 / a0`.
    pub fn from_raw(nb0: f64, nb1: f64, nb2: f64, na0: f64, na1: f64, na2: f64) -> Self {
        let inv = 1.0 / na0;
        Self {
            b0: nb0 * inv,
            b1: nb1 * inv,
            b2: nb2 * inv,
            a1: na1 * inv,
            a2: na2 * inv,
        }
    }
}

/// Single-channel transposed direct-form-II biquad in `f64` (MasterLab / K-weighting /
/// VocalMix flavour). Input and output are `f32`, as in the HyperION 1.x helper.
#[derive(Clone, Copy, Debug)]
pub struct Biquad {
    /// Active coefficients.
    pub coeffs: BiquadCoeffs,
    z1: f64,
    z2: f64,
}

impl Default for Biquad {
    fn default() -> Self {
        Self::new(BiquadCoeffs::IDENTITY)
    }
}

impl Biquad {
    /// Creates a biquad with zero state.
    pub fn new(coeffs: BiquadCoeffs) -> Self {
        Self {
            coeffs,
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// Clears the state.
    pub fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    /// One `f64` sample.
    #[inline(always)]
    pub fn process_f64(&mut self, x: f64) -> f64 {
        let c = &self.coeffs;
        let y = c.b0 * x + self.z1;
        self.z1 = c.b1 * x - c.a1 * y + self.z2;
        self.z2 = c.b2 * x - c.a2 * y;
        y
    }

    /// One `f32` sample (computed in `f64`, narrowed on output).
    #[inline(always)]
    pub fn process(&mut self, x: f32) -> f32 {
        self.process_f64(f64::from(x)) as f32
    }

    /// Filters a block in place.
    pub fn process_block(&mut self, samples: &mut [f32]) {
        for s in samples {
            *s = self.process(*s);
        }
    }
}

/// HyperEQ stage: a [`Biquad`] whose coefficients can be linearly interpolated over a ramp
/// (per-sample `current += delta`), with HyperION 1.x guard rails (non-finite input or runaway
/// state resets the filter and outputs silence; unstable targets fall back to identity).
#[derive(Clone, Copy, Debug)]
pub struct RampedBiquad {
    current: BiquadCoeffs,
    target: BiquadCoeffs,
    delta: BiquadCoeffs,
    z1: f64,
    z2: f64,
    ramp_remaining: i32,
}

impl Default for RampedBiquad {
    fn default() -> Self {
        Self {
            current: BiquadCoeffs::IDENTITY,
            target: BiquadCoeffs::IDENTITY,
            delta: BiquadCoeffs {
                b0: 0.0,
                b1: 0.0,
                b2: 0.0,
                a1: 0.0,
                a2: 0.0,
            },
            z1: 0.0,
            z2: 0.0,
            ramp_remaining: 0,
        }
    }
}

const STATE_LIMIT: f64 = 1.0e12;

fn sanitise(c: BiquadCoeffs) -> BiquadCoeffs {
    if c.is_finite() && c.is_stable() {
        c
    } else {
        BiquadCoeffs::IDENTITY
    }
}

impl RampedBiquad {
    /// Clears the filter state (not the coefficients).
    pub fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    /// Jumps to `c` immediately.
    pub fn snap_to(&mut self, c: BiquadCoeffs) {
        self.current = sanitise(c);
        self.target = self.current;
        self.ramp_remaining = 0;
    }

    /// Ramps towards `c` over `ramp_samples` samples (`<= 0` snaps).
    pub fn set_target(&mut self, c: BiquadCoeffs, ramp_samples: i32) {
        if ramp_samples > 0 && c == self.target {
            return;
        }
        let t = sanitise(c);
        self.target = t;
        if ramp_samples <= 0 {
            self.snap_to(t);
            return;
        }
        self.ramp_remaining = ramp_samples.max(1);
        let r = 1.0 / f64::from(self.ramp_remaining);
        self.delta = BiquadCoeffs {
            b0: (t.b0 - self.current.b0) * r,
            b1: (t.b1 - self.current.b1) * r,
            b2: (t.b2 - self.current.b2) * r,
            a1: (t.a1 - self.current.a1) * r,
            a2: (t.a2 - self.current.a2) * r,
        };
    }

    /// `true` when the stage is exactly identity at rest (callers may skip it).
    pub fn is_identity_at_rest(&self) -> bool {
        self.ramp_remaining <= 0
            && self.current == BiquadCoeffs::IDENTITY
            && self.z1 == 0.0
            && self.z2 == 0.0
    }

    /// Processes one sample.
    #[inline]
    pub fn process(&mut self, input: f32) -> f32 {
        if self.ramp_remaining > 0 {
            let d = self.delta;
            self.current.b0 += d.b0;
            self.current.b1 += d.b1;
            self.current.b2 += d.b2;
            self.current.a1 += d.a1;
            self.current.a2 += d.a2;
            self.ramp_remaining -= 1;
            if self.ramp_remaining == 0 {
                self.current = self.target;
            }
        }
        if !input.is_finite() {
            self.reset();
            return 0.0;
        }
        let c = &self.current;
        let x = f64::from(input);
        let y = c.b0 * x + self.z1;
        let nz1 = c.b1 * x - c.a1 * y + self.z2;
        let nz2 = c.b2 * x - c.a2 * y;
        if !y.is_finite()
            || !nz1.is_finite()
            || !nz2.is_finite()
            || y.abs() > STATE_LIMIT
            || nz1.abs() > STATE_LIMIT
            || nz2.abs() > STATE_LIMIT
        {
            self.reset();
            return 0.0;
        }
        self.z1 = nz1;
        self.z2 = nz2;
        y as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::f64::consts::PI;

    fn run_iir(c: FloatBiquadCoeffs, input: &[f32]) -> Vec<f32> {
        let mut f = FloatBiquad::new();
        f.set_coeffs(c);
        let mut v = input.to_vec();
        f.process_block(&mut v);
        v
    }

    #[test]
    fn low_pass_known_coefficients() {
        // 1 kHz Butterworth at 48 kHz; values from the bilinear closed form.
        let c = FloatBiquadCoeffs::low_pass(48000.0, 1000.0, DEFAULT_Q);
        let n = 1.0 / (PI * 1000.0 / 48000.0).tan();
        let c1 = 1.0 / (1.0 + SQRT_2 * n + n * n);
        assert!((f64::from(c.c[0]) - c1).abs() < 1e-7);
        assert!((f64::from(c.c[1]) - 2.0 * c1).abs() < 1e-7);
        assert!((f64::from(c.c[2]) - c1).abs() < 1e-7);
    }

    #[test]
    fn low_pass_passes_dc_and_blocks_nyquist() {
        let c = FloatBiquadCoeffs::low_pass(48000.0, 1000.0, DEFAULT_Q);
        let dc = run_iir(c, &vec![1.0; 4000]);
        assert!((dc[3999] - 1.0).abs() < 1e-4);
        let nyq: Vec<f32> = (0..4000)
            .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        let out = run_iir(c, &nyq);
        assert!(out[3999].abs() < 1e-3);
    }

    #[test]
    fn high_pass_blocks_dc() {
        let c = FloatBiquadCoeffs::high_pass(48000.0, 200.0, DEFAULT_Q);
        let out = run_iir(c, &vec![1.0; 20000]);
        assert!(out[19999].abs() < 1e-4);
    }

    #[test]
    fn peak_unity_gain_is_identity_like() {
        let c = FloatBiquadCoeffs::peak(48000.0, 1000.0, 1.0, 1.0);
        let imp: Vec<f32> = (0..64).map(|i| if i == 0 { 1.0 } else { 0.0 }).collect();
        let out = run_iir(c, &imp);
        assert!((out[0] - 1.0).abs() < 1e-6);
        assert!(out[1..].iter().all(|v| v.abs() < 1e-6));
    }

    #[test]
    fn peak_boost_has_requested_gain_at_centre() {
        // gainFactor is linear *power-ish* factor: A = sqrt(gain) so +12 dB needs gain 10^(12/20)... verify via magnitude.
        let gain = 4.0f32; // sqrt -> 2 -> A^2 = 4 => +12.04 dB at centre
        let c = FloatBiquadCoeffs::peak(48000.0, 1000.0, 1.0, gain);
        let bc = BiquadCoeffs {
            b0: f64::from(c.c[0]),
            b1: f64::from(c.c[1]),
            b2: f64::from(c.c[2]),
            a1: f64::from(c.c[3]),
            a2: f64::from(c.c[4]),
        };
        let mag = bc.magnitude_at(48000.0, 1000.0);
        assert!((mag - 4.0).abs() < 0.01, "{mag}");
    }

    #[test]
    fn inactive_filter_passes_through() {
        let mut f = FloatBiquad::new();
        let mut v = [0.5f32, 0.25];
        f.process_block(&mut v);
        assert_eq!(v, [0.5, 0.25]);
        assert_eq!(f.tick(0.75), 0.75);
        f.set_coeffs(FloatBiquadCoeffs::low_pass(48000.0, 100.0, DEFAULT_Q));
        assert_ne!(f.tick(0.75), 0.75);
        f.bypass();
        let mut w = [0.5f32, -0.25];
        f.process_block(&mut w);
        assert_eq!((w, f.tick(0.125)), ([0.5, -0.25], 0.125));
    }

    /// The denormal rule: the block path and the one-sample path give the same samples, and
    /// a decaying tail never produces a subnormal value before it ends in exact zeros.
    #[test]
    fn block_and_tick_agree_and_the_tail_never_goes_subnormal() {
        for c in [
            FloatBiquadCoeffs::low_pass(48000.0, 100.0, DEFAULT_Q),
            FloatBiquadCoeffs::high_pass(44100.0, 30.0, 4.0),
            FloatBiquadCoeffs::peak(48000.0, 60.0, 8.0, 4.0),
            FloatBiquadCoeffs::low_shelf(96000.0, 1.0, DEFAULT_Q, 0.0),
        ] {
            let mut block = FloatBiquad::new();
            let mut single = FloatBiquad::new();
            block.set_coeffs(c);
            single.set_coeffs(c);
            let mut x = vec![0.0f32; 400_000];
            x[0] = 1.0;
            x[1] = -0.5;
            let one_by_one: Vec<f32> = x.iter().map(|v| single.tick(*v)).collect();
            for chunk in x.chunks_mut(97) {
                block.process_block(chunk);
            }
            assert_eq!(x, one_by_one);
            assert!(x.iter().all(|v| !v.is_subnormal()));
            assert!(x[x.len() - 100..].iter().all(|v| *v == 0.0), "{:?}", c);
        }
    }

    /// The cookbook bounds: a zero gain factor and a 0 Hz corner still give finite, stable
    /// coefficients.
    #[test]
    fn cookbook_bounds_keep_the_designs_defined() {
        for c in [
            FloatBiquadCoeffs::peak(48000.0, 0.0, 1.0, 0.0),
            FloatBiquadCoeffs::low_shelf(48000.0, 0.0, 0.7, 0.0),
            FloatBiquadCoeffs::high_shelf(48000.0, 0.0, 0.7, 1e-6),
        ] {
            assert!(c.c.iter().all(|v| v.is_finite()), "{c:?}");
            // Stable: both poles of the stored (f32) coefficients strictly inside the unit
            // circle, solved in f64 (the Jury sums cancel below f32 resolution here).
            let (a1, a2) = (f64::from(c.c[3]), f64::from(c.c[4]));
            let disc = a1 * a1 - 4.0 * a2;
            let radius = if disc < 0.0 {
                a2.sqrt()
            } else {
                ((-a1).abs() + disc.sqrt()) / 2.0
            };
            assert!(radius < 1.0, "{c:?} radius {radius}");
        }
    }

    #[test]
    fn flush_tiny_clears_tiny_state() {
        let mut f = FloatBiquad::new();
        f.set_coeffs(FloatBiquadCoeffs::low_pass(48000.0, 100.0, DEFAULT_Q));
        let mut v = [1.0f32; 1];
        f.process_block(&mut v);
        let mut z = vec![0.0f32; 200_000];
        f.process_block(&mut z);
        // The state is cleaned after every sample, so long silence ends exactly silent.
        let mut tail = [0.0f32; 8];
        f.process_block(&mut tail);
        assert_eq!(tail, [0.0; 8]);
    }

    #[test]
    fn rbj_peak_zero_gain_is_identity_response() {
        let c = BiquadCoeffs::make(48000.0, 1000.0, 0.0, 1.0, BiquadShape::Peak);
        for f in [50.0, 1000.0, 9000.0] {
            assert!((c.magnitude_at(48000.0, f) - 1.0).abs() < 1e-9);
        }
    }

    #[test]
    fn rbj_peak_gain_at_centre() {
        let c = BiquadCoeffs::make(48000.0, 1000.0, 12.0, 2.0, BiquadShape::Peak);
        let db = 20.0 * c.magnitude_at(48000.0, 1000.0).log10();
        assert!((db - 12.0).abs() < 1e-6, "{db}");
    }

    #[test]
    fn rbj_shelves_reach_gain_in_passband() {
        let lo = BiquadCoeffs::make(48000.0, 200.0, 9.0, 0.707, BiquadShape::LowShelf);
        let hi = BiquadCoeffs::make(48000.0, 6000.0, 9.0, 0.707, BiquadShape::HighShelf);
        let db = |c: &BiquadCoeffs, f: f64| 20.0 * c.magnitude_at(48000.0, f).log10();
        assert!((db(&lo, 20.0) - 9.0).abs() < 0.2);
        assert!(db(&lo, 10000.0).abs() < 0.2);
        assert!((db(&hi, 20000.0) - 9.0).abs() < 0.5);
        assert!(db(&hi, 100.0).abs() < 0.2);
        assert!(lo.is_stable() && hi.is_stable());
    }

    #[test]
    fn rbj_pass_filters_and_notch() {
        let hp = BiquadCoeffs::make(48000.0, 1000.0, 0.0, 0.707, BiquadShape::HighPass);
        let lp = BiquadCoeffs::make(48000.0, 1000.0, 0.0, 0.707, BiquadShape::LowPass);
        let n = BiquadCoeffs::make(48000.0, 1000.0, 0.0, 4.0, BiquadShape::Notch);
        let bp = BiquadCoeffs::make(48000.0, 1000.0, 0.0, 4.0, BiquadShape::BandPass);
        assert!(hp.magnitude_at(48000.0, 20.0) < 1e-3);
        assert!((lp.magnitude_at(48000.0, 20.0) - 1.0).abs() < 1e-3);
        assert!(n.magnitude_at(48000.0, 1000.0) < 1e-9);
        assert!((bp.magnitude_at(48000.0, 1000.0) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn rbj_sanitises_bad_input() {
        let c = BiquadCoeffs::make(f64::NAN, f32::NAN, f32::NAN, f32::NAN, BiquadShape::Peak);
        assert!(c.is_finite() && c.is_stable());
        let c = BiquadCoeffs::make(48000.0, 100.0, 1000.0, 1000.0, BiquadShape::Peak);
        assert!(c.is_stable());
        assert_eq!(BiquadShape::from_index(99), BiquadShape::BandPass);
        assert_eq!(BiquadShape::from_index(-5), BiquadShape::Peak);
    }

    #[test]
    fn rbj_frequency_clamp() {
        assert_eq!(BiquadCoeffs::clamp_frequency(48000.0, 10.0), 20.0);
        assert_eq!(BiquadCoeffs::clamp_frequency(48000.0, 30000.0), 20000.0);
        assert_eq!(BiquadCoeffs::clamp_frequency(8000.0, 30000.0), 3600.0);
        assert_eq!(BiquadCoeffs::clamp_frequency(48000.0, f32::NAN), 1000.0);
    }

    #[test]
    fn pole_magnitude_matches_complex_formula() {
        let c = BiquadCoeffs::make(48000.0, 1000.0, 6.0, 1.0, BiquadShape::Peak);
        let m = c.max_pole_magnitude();
        assert!(m < 1.0 && m > 0.9);
    }

    #[test]
    fn biquad_matches_iir_float_within_float_error() {
        let c = BiquadCoeffs::make(48000.0, 2000.0, 0.0, 0.707, BiquadShape::LowPass);
        let mut b = Biquad::new(c);
        let mut f = FloatBiquad::new();
        f.set_coeffs(FloatBiquadCoeffs {
            c: [
                c.b0 as f32,
                c.b1 as f32,
                c.b2 as f32,
                c.a1 as f32,
                c.a2 as f32,
            ],
        });
        let input: Vec<f32> = (0..2000).map(|i| ((i as f32) * 0.1).sin()).collect();
        let mut a = input.clone();
        b.process_block(&mut a);
        let mut g = input;
        f.process_block(&mut g);
        for (x, y) in a.iter().zip(&g) {
            assert!((x - y).abs() < 1e-4);
        }
    }

    #[test]
    fn ramped_biquad_reaches_target_and_guards_nan() {
        let mut r = RampedBiquad::default();
        assert!(r.is_identity_at_rest());
        let t = BiquadCoeffs::make(48000.0, 1000.0, 6.0, 1.0, BiquadShape::Peak);
        r.set_target(t, 10);
        for _ in 0..10 {
            r.process(0.0);
        }
        assert_eq!(r.current, t);
        assert_eq!(r.process(f32::NAN), 0.0);
        assert_eq!(r.process(f32::INFINITY), 0.0);
        assert!(r.process(0.5).is_finite());
        // Unstable target falls back to identity.
        r.snap_to(BiquadCoeffs {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 2.0,
        });
        assert_eq!(r.current, BiquadCoeffs::IDENTITY);
    }
}

#[cfg(test)]
mod design_golden_tests {
    use super::*;
    use crate::golden;

    const RATES: [f64; 3] = [44100.0, 48000.0, 96000.0];
    const QS: [f64; 5] = [0.3, DEFAULT_Q, 1.0, 2.5, 12.0];
    const GAINS: [f32; 7] = [0.0, 0.01, 0.5, 1.0, 2.0, 8.0, 100.0];

    fn freqs(rate: f64) -> Vec<f64> {
        let mut v: Vec<f64> = (0..24)
            .map(|i| 1.0 * (0.49 * rate).powf(f64::from(i) / 23.0))
            .collect();
        v.push(0.25 * rate);
        v.push(0.4999 * rate);
        v
    }

    /// Compared bit for bit with `tests/golden/iir_designs.f32` (the plain cookbook pass
    /// sections) and `iir_shelves.f32` (with the bounds of `Cookbook`).
    ///
    /// Every design (all rates, frequencies, Q) as the five f32 coefficients.
    fn filter_designs() -> Vec<f32> {
        let mut out = Vec::new();
        for &sr in &RATES {
            for &f in &freqs(sr) {
                for &q in &QS {
                    for c in [
                        FloatBiquadCoeffs::low_pass(sr, f, q),
                        FloatBiquadCoeffs::high_pass(sr, f, q),
                        FloatBiquadCoeffs::band_pass(sr, f, q),
                        FloatBiquadCoeffs::notch(sr, f, q),
                        FloatBiquadCoeffs::all_pass(sr, f, q),
                    ] {
                        out.extend(c.c);
                    }
                }
            }
        }
        out
    }

    /// Shelves and peak, with the 1.x gain-factor convention.
    fn shelf_designs() -> Vec<f32> {
        let mut out = Vec::new();
        for &sr in &RATES {
            for &f in &freqs(sr) {
                for &q in &QS {
                    for &g in &GAINS {
                        for c in [
                            FloatBiquadCoeffs::low_shelf(sr, f, q, g),
                            FloatBiquadCoeffs::high_shelf(sr, f, q, g),
                            FloatBiquadCoeffs::peak(sr, f, q, g),
                        ] {
                            out.extend(c.c);
                        }
                    }
                }
            }
        }
        out
    }

    #[test]
    #[ignore = "records tests/golden/iir_designs.f32 (the plain cookbook designs)"]
    fn record_filter_designs() {
        golden::record_f32("iir_designs.f32", &filter_designs());
    }

    #[test]
    fn filter_designs_match_recorded_output() {
        golden::assert_f32("iir_designs.f32", &filter_designs());
    }

    #[test]
    #[ignore = "records tests/golden/iir_shelves.f32 (the cookbook shelves in our bounds)"]
    fn record_shelf_designs() {
        golden::record_f32("iir_shelves.f32", &shelf_designs());
    }

    #[test]
    fn shelf_designs_match_recorded_output() {
        golden::assert_f32("iir_shelves.f32", &shelf_designs());
    }

    /// Filter output of [`FloatBiquad`] for both paths: whole blocks of uneven sizes (the
    /// state is cleaned after every sample) followed by a long quiet tail that decays into
    /// the cleaning threshold, and the one-sample path over the same input.
    fn float_biquad_runs() -> Vec<f32> {
        let input: Vec<f32> = golden::noise(1000, 7)
            .into_iter()
            .map(|x| x as f32)
            .chain(std::iter::repeat_n(0.0, 4000))
            .collect();
        let designs = [
            FloatBiquadCoeffs::low_pass(48000.0, 120.0, DEFAULT_Q),
            FloatBiquadCoeffs::high_pass(44100.0, 3000.0, 2.5),
            FloatBiquadCoeffs::band_pass(96000.0, 900.0, 12.0),
            FloatBiquadCoeffs::peak(48000.0, 2000.0, 1.0, 8.0),
            FloatBiquadCoeffs::low_shelf(44100.0, 80.0, 0.3, 0.01),
        ];
        let mut out = Vec::new();
        for c in designs {
            let mut f = FloatBiquad::new();
            f.set_coeffs(c);
            let mut buf = input.clone();
            let mut at = 0;
            for (i, len) in [1usize, 7, 64, 333, 4096].iter().cycle().enumerate() {
                if at >= buf.len() {
                    break;
                }
                let end = (at + len + i % 3).min(buf.len());
                f.process_block(&mut buf[at..end]);
                at = end;
            }
            out.extend_from_slice(&buf);
            let mut g = FloatBiquad::new();
            g.set_coeffs(c);
            out.extend(input.iter().map(|&x| g.tick(x)));
        }
        out
    }

    #[test]
    #[ignore = "records float_biquad_runs.f32 (the plain cookbook designs)"]
    fn record_float_biquad_runs() {
        golden::record_f32("float_biquad_runs.f32", &float_biquad_runs());
    }

    #[test]
    fn float_biquad_runs_match_recorded_output() {
        golden::assert_f32("float_biquad_runs.f32", &float_biquad_runs());
    }
}
