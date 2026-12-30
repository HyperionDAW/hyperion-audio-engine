//! Random number generators and dither with legacy-identical sequences.
//!
//! * [`Lcg48`]: the 48-bit linear congruential generator the legacy app drew from (the
//!   `drand48` / `java.util.Random` recurrence, D. Knuth TAOCP vol. 2 §3.2.1, with an
//!   unscrambled seed) (seeded PhaseFlow randomisation, export dither, demo/loop generators).
//!   Same seed, same sequence, bit for bit.
//! * [`XorShift32`]: the stock-effect noise source (`0x6d2b79f5` initial state).
//! * [`ExportDither`]: the legacy export quantiser (TPDF dither + round-to-nearest at the
//!   destination bit depth).

/// 48-bit linear congruential generator, the legacy app's random sequence bit for bit.
///
/// `seed = (seed * 0x5DEECE66D + 11) mod 2^48`, `next_int = (int)(seed >> 16)`.
///
/// The way the draws are shaped from that word (the multiply-high range scaling of
/// [`next_int_below`](Self::next_int_below), the `1 - f32::EPSILON` cap of
/// [`next_float`](Self::next_float), the 32-bit `next_double`) is chosen only so that projects
/// and presets saved by the legacy app replay the same random sequences. It is not a quality
/// choice; new code that needs no legacy sequence can draw from any generator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lcg48 {
    seed: i64,
}

impl Lcg48 {
    /// A generator starting from `seed` (used as the state as it is, not scrambled).
    pub fn new(seed: i64) -> Self {
        Self { seed }
    }

    /// Restarts from `seed`.
    pub fn set_seed(&mut self, seed: i64) {
        self.seed = seed;
    }

    /// Current internal state.
    pub fn seed(&self) -> i64 {
        self.seed
    }

    /// Advances the 48-bit state one step and returns its upper 32 bits, the word every other
    /// draw is built from.
    #[inline]
    fn next_word(&mut self) -> u32 {
        const MULTIPLIER: u64 = 0x5_DEEC_E66D;
        const INCREMENT: u64 = 11;
        const STATE_BITS: u32 = 48;
        let product = (self.seed as u64).wrapping_mul(MULTIPLIER);
        let state = product.wrapping_add(INCREMENT) % (1u64 << STATE_BITS);
        self.seed = state as i64;
        (state >> (STATE_BITS - 32)) as u32
    }

    /// Next 32-bit value (may be negative).
    #[inline]
    pub fn next_int(&mut self) -> i32 {
        self.next_word() as i32
    }

    /// Uniform integer in `0..max` (`max > 0`; other values return 0 without a draw).
    #[inline]
    pub fn next_int_below(&mut self, max: i32) -> i32 {
        match u32::try_from(max) {
            // Scale the word into the range: the high half of the 64-bit product.
            Ok(range) if range > 0 => {
                let scaled = u64::from(self.next_word()) * u64::from(range);
                (scaled >> 32) as i32
            }
            _ => 0,
        }
    }

    /// Uniform float in `[0, 1)` (capped at `1 - f32::EPSILON`).
    #[inline]
    pub fn next_float(&mut self) -> f32 {
        /// 2^-32: maps a word onto the unit interval.
        const UNIT: f32 = 1.0 / 4_294_967_296.0;
        let unit = self.next_word() as f32 * UNIT;
        // A word near the top rounds up to 2^32 as an `f32`; keep the result below one.
        unit.min(1.0 - f32::EPSILON)
    }

    /// Uniform double in `[0, 1)`.
    pub fn next_double(&mut self) -> f64 {
        /// 2^-32: maps a word onto the unit interval.
        const UNIT: f64 = 1.0 / 4_294_967_296.0;
        f64::from(self.next_word()) * UNIT
    }
}

/// Marsaglia xorshift32 noise source used by the stock effects.
///
/// Initial state `0x6d2b79f5`; a zero state is repaired to the same constant.
/// [`next_bipolar`](Self::next_bipolar) maps the low 24 bits to roughly `-1..1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XorShift32 {
    state: u32,
}

impl Default for XorShift32 {
    fn default() -> Self {
        Self::new(0x6d2b_79f5)
    }
}

impl XorShift32 {
    /// Creates a generator (a zero seed is replaced by the default constant).
    pub fn new(seed: u32) -> Self {
        Self {
            state: if seed != 0 { seed } else { 0x6d2b_79f5 },
        }
    }

    /// Next raw 32-bit state.
    #[inline(always)]
    pub fn next_u32(&mut self) -> u32 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.state = if x != 0 { x } else { 0x6d2b_79f5 };
        self.state
    }

    /// White noise in `[-1, 1)`: `(state & 0xffffff) / 8388607.5 - 1`.
    #[inline(always)]
    pub fn next_bipolar(&mut self) -> f32 {
        (self.next_u32() & 0x00ff_ffff) as f32 / 8_388_607.5 - 1.0
    }

    /// Current state.
    pub fn state(&self) -> u32 {
        self.state
    }
}

/// Seed of the legacy export dither (`0x4859504552494f4e`, ASCII "HYPERION").
pub const EXPORT_DITHER_SEED: i64 = 0x4859_5045_5249_4f4e;

/// Legacy export quantiser: optional TPDF dither `(r1 - r2) · 2^(1-bits)` followed by one
/// round-to-nearest quantisation to `bits` and left alignment in an `i32`.
#[derive(Clone, Copy, Debug)]
pub struct ExportDither {
    random: Lcg48,
    step: f32,
    limit: i64,
    alignment: i64,
    /// Samples that exceeded ±1 before clamping.
    pub clipped: u64,
}

impl ExportDither {
    /// Creates the quantiser for `bits` (clamped to `2..=32`) with the fixed legacy seed.
    pub fn new(bits: u32) -> Self {
        Self::with_seed(bits, EXPORT_DITHER_SEED)
    }

    /// Like [`new`](Self::new) with an explicit seed.
    pub fn with_seed(bits: u32, seed: i64) -> Self {
        let bits = bits.clamp(2, 32);
        Self {
            random: Lcg48::new(seed),
            step: libm_ldexp(1.0, 1 - bits as i32),
            limit: 1i64 << (bits - 1),
            alignment: 1i64 << (32 - bits),
            clipped: 0,
        }
    }

    /// Quantises one sample. `dither` enables the TPDF noise (off for float and lossy exports).
    pub fn quantise(&mut self, value: f32, dither: bool) -> i32 {
        let mut v = value;
        if dither {
            // Two draws, left to right.
            let a = self.random.next_float();
            let b = self.random.next_float();
            v += (a - b) * self.step;
        }
        if v.abs() > 1.0 {
            self.clipped += 1;
        }
        let v = v.clamp(-1.0, 1.0);
        let q =
            ((f64::from(v) * self.limit as f64).round() as i64).clamp(-self.limit, self.limit - 1);
        (q * self.alignment) as i32
    }
}

/// `x * 2^e` without pulling in libm.
fn libm_ldexp(x: f32, e: i32) -> f32 {
    x * 2f32.powi(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hand-derived from the documented recurrence
    /// (`seed = seed * 0x5DEECE66D + 0xB mod 2^48`, `int = seed >> 16`).
    #[test]
    fn lcg_first_values_seed_zero() {
        let mut r = Lcg48::new(0);
        assert_eq!(r.next_int(), 0);
        assert_eq!(r.seed(), 11);
        let s2 = (11u64 * 0x5DEECE66D + 11) & 0xffff_ffff_ffff;
        assert_eq!(r.next_int(), (s2 >> 16) as i32);
        assert_eq!(r.seed(), s2 as i64);
        let s3 = s2.wrapping_mul(0x5DEECE66D).wrapping_add(11) & 0xffff_ffff_ffff;
        assert_eq!(r.next_int(), (s3 >> 16) as i32);
    }

    #[test]
    fn lcg_matches_java_util_random_stream() {
        // java.util.Random uses the same LCG; with its scrambled seed 42 the first nextInt()
        // is -1170105035 (state >> 16 as a signed 32-bit value). the legacy seed is unscrambled, so
        // feed the scrambled state directly.
        let scrambled = 42i64 ^ 0x5DEECE66D;
        let mut r = Lcg48::new(scrambled);
        assert_eq!(r.next_int(), -1_170_105_035);
        assert_eq!(r.next_int(), 234_785_527);
    }

    #[test]
    fn float_and_double_are_in_unit_interval() {
        let mut r = Lcg48::new(12345);
        for _ in 0..100_000 {
            let f = r.next_float();
            assert!((0.0..1.0).contains(&f));
            let d = r.next_double();
            assert!((0.0..1.0).contains(&d));
            let n = r.next_int_below(7);
            assert!((0..7).contains(&n));
        }
        assert_eq!(r.next_int_below(1), 0);
        assert_eq!(r.next_int_below(0), 0);
    }

    #[test]
    fn next_float_is_capped_below_one() {
        // A state that yields the maximum word.
        let mut r = Lcg48::new(0);
        r.set_seed(0xffff_ffff_ffff);
        let f = r.next_float();
        assert!(f < 1.0);
    }

    #[test]
    fn float_distribution_is_roughly_uniform() {
        let mut r = Lcg48::new(7);
        let n = 200_000;
        let mean: f64 = (0..n).map(|_| f64::from(r.next_float())).sum::<f64>() / f64::from(n);
        assert!((mean - 0.5).abs() < 0.005, "{mean}");
    }

    #[test]
    fn xorshift_matches_reference_sequence() {
        let mut x = XorShift32::default();
        // Hand-computed: 0x6d2b79f5 -> xorshift32 (13,17,5).
        let mut s = 0x6d2b_79f5u32;
        for _ in 0..5 {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            assert_eq!(x.next_u32(), s);
        }
        let v = XorShift32::default().next_bipolar();
        assert!((-1.0..1.0).contains(&v));
        assert_eq!(XorShift32::new(0).state(), 0x6d2b_79f5);
    }

    #[test]
    fn xorshift_bipolar_has_zero_mean() {
        let mut x = XorShift32::default();
        let n = 200_000;
        let mean: f64 = (0..n).map(|_| f64::from(x.next_bipolar())).sum::<f64>() / f64::from(n);
        assert!(mean.abs() < 0.01, "{mean}");
    }

    #[test]
    fn quantiser_rounds_to_nearest_and_left_aligns() {
        let mut q = ExportDither::new(16);
        assert_eq!(q.quantise(0.0, false), 0);
        assert_eq!(q.quantise(1.0, false), 32767 << 16);
        assert_eq!(q.quantise(-1.0, false), -32768 << 16);
        assert_eq!(q.quantise(0.5, false), 16384 << 16);
        // 1.5 LSB rounds away from zero to 2.
        let lsb = 1.0 / 32768.0;
        assert_eq!(q.quantise(1.5 * lsb, false), 2 << 16);
        assert_eq!(q.quantise(-1.5 * lsb, false), -2 << 16);
        assert_eq!(q.clipped, 0);
        q.quantise(1.5, false);
        assert_eq!(q.clipped, 1);
    }

    #[test]
    fn tpdf_dither_is_zero_mean_and_bounded() {
        let mut q = ExportDither::new(16);
        let n = 100_000;
        let mut sum = 0.0f64;
        for _ in 0..n {
            let out = q.quantise(0.25, true) >> 16;
            sum += f64::from(out);
            assert!((out - 8192).abs() <= 2);
        }
        let mean = sum / f64::from(n);
        assert!((mean - 8192.0).abs() < 0.05, "{mean}");
    }

    #[test]
    fn export_seed_is_ascii_hyperion() {
        assert_eq!(EXPORT_DITHER_SEED.to_be_bytes(), *b"HYPERION");
    }
}
