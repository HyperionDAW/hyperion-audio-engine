//! Deterministic test signals.
//!
//! Integer-based generators ([`Rng`], [`white_noise`], [`impulse`]) are bit-identical on every
//! platform. Trigonometric ones ([`sine`], [`log_sweep`]) are computed in `f64` and rounded once;
//! they are bit-identical on one platform and may differ by an ulp across C runtimes, so golden
//! comparisons against them use a tolerance.

use core::f64::consts::TAU;

/// Small, fast, deterministic PRNG (SplitMix64). Not cryptographic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rng {
    state: u64,
}

impl Rng {
    /// Seeded generator.
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Next 64 random bits.
    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[-1, 1)`, exactly representable (24 random bits).
    #[inline]
    pub fn next_bipolar(&mut self) -> f32 {
        let bits = u32::try_from(self.next_u64() >> 40).unwrap_or(0); // 24 bits
        let unit = f64::from(bits) / f64::from(1u32 << 24);
        #[allow(clippy::cast_possible_truncation)] // exact: 25 significant bits at most
        let v = (unit * 2.0 - 1.0) as f32;
        v
    }

    /// Uniform integer in `0..n` (`n > 0`; slight modulo bias is irrelevant for tests).
    #[inline]
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n.max(1)
    }
}

#[allow(clippy::cast_possible_truncation)] // samples are rounded to f32 once, by design
fn to_f32(x: f64) -> f32 {
    x as f32
}

/// `frames` samples of `amplitude · sin(2π·frequency·n / sample_rate)`.
pub fn sine(frequency: f64, sample_rate: f64, frames: usize, amplitude: f32) -> Vec<f32> {
    let step = TAU * frequency / sample_rate;
    (0..frames)
        .map(|n| to_f32((n as f64 * step).sin()) * amplitude)
        .collect()
}

/// Bipolar square wave with the same phase as [`sine`] (positive first half-cycle).
pub fn square(frequency: f64, sample_rate: f64, frames: usize, amplitude: f32) -> Vec<f32> {
    let period = sample_rate / frequency;
    (0..frames)
        .map(|n| {
            if (n as f64 % period) < period / 2.0 {
                amplitude
            } else {
                -amplitude
            }
        })
        .collect()
}

/// Exponential sine sweep from `f0` to `f1` Hz over `frames` samples.
pub fn log_sweep(f0: f64, f1: f64, sample_rate: f64, frames: usize, amplitude: f32) -> Vec<f32> {
    let duration = frames as f64 / sample_rate;
    let k = (f1 / f0).ln();
    (0..frames)
        .map(|n| {
            let t = n as f64 / sample_rate;
            let phase = TAU * f0 * duration / k * ((t / duration * k).exp() - 1.0);
            to_f32(phase.sin()) * amplitude
        })
        .collect()
}

/// White noise in `[-amplitude, amplitude)`, bit-identical for a given seed.
pub fn white_noise(seed: u64, frames: usize, amplitude: f32) -> Vec<f32> {
    let mut rng = Rng::new(seed);
    (0..frames)
        .map(|_| rng.next_bipolar() * amplitude)
        .collect()
}

/// Single impulse of `amplitude` at `position` (silence if out of range).
pub fn impulse(frames: usize, position: usize, amplitude: f32) -> Vec<f32> {
    let mut v = vec![0.0; frames];
    if let Some(s) = v.get_mut(position) {
        *s = amplitude;
    }
    v
}

/// Constant signal.
pub fn dc(frames: usize, value: f32) -> Vec<f32> {
    vec![value; frames]
}

/// Silence.
pub fn silence(frames: usize) -> Vec<f32> {
    vec![0.0; frames]
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact sample values are what these tests check
mod tests {
    use super::*;
    use crate::audio::{peak, rms};

    #[test]
    fn rng_is_deterministic_and_bounded() {
        let mut a = Rng::new(42);
        let mut b = Rng::new(42);
        let first: Vec<u64> = (0..4).map(|_| a.next_u64()).collect();
        assert_eq!(first, (0..4).map(|_| b.next_u64()).collect::<Vec<_>>());
        // Golden value pins the algorithm (SplitMix64, seed 42).
        assert_eq!(Rng::new(42).next_u64(), 0xBDD7_3226_2FEB_6E95);
        let mut r = Rng::new(7);
        for _ in 0..10_000 {
            let v = r.next_bipolar();
            assert!((-1.0..1.0).contains(&v));
            assert!(r.below(10) < 10);
        }
    }

    #[test]
    fn noise_is_reproducible() {
        let n = white_noise(1, 48_000, 0.5);
        assert_eq!(n, white_noise(1, 48_000, 0.5));
        assert_ne!(n, white_noise(2, 48_000, 0.5));
        assert!(peak(&n) <= 0.5);
        // Uniform noise RMS = amplitude / sqrt(3).
        assert!((rms(&n) - 0.5 / 3f64.sqrt()).abs() < 0.01);
    }

    #[test]
    fn periodic_shapes() {
        let s = sine(1_000.0, 48_000.0, 48, 0.5);
        assert_eq!(s[0], 0.0);
        assert!((s[12] - 0.5).abs() < 1e-6, "quarter period peak");
        assert!((rms(&sine(1_000.0, 48_000.0, 4800, 1.0)) - 0.5f64.sqrt()).abs() < 1e-4);
        let q = square(1_000.0, 48_000.0, 48, 0.25);
        assert!(q[..24].iter().all(|&x| x == 0.25) && q[24..].iter().all(|&x| x == -0.25));
        let sweep = log_sweep(20.0, 20_000.0, 48_000.0, 48_000, 0.8);
        assert_eq!(sweep.len(), 48_000);
        assert!(peak(&sweep) <= 0.8 && peak(&sweep) > 0.79);
    }

    #[test]
    fn simple_signals() {
        assert_eq!(impulse(4, 1, 1.0), [0.0, 1.0, 0.0, 0.0]);
        assert_eq!(impulse(2, 5, 1.0), [0.0, 0.0]);
        assert_eq!(dc(3, 0.5), [0.5; 3]);
        assert_eq!(silence(2), [0.0; 2]);
    }
}
