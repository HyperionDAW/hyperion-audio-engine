//! Linkwitz-Riley 4th-order (24 dB/oct) crossover, written from the textbook definition.
//!
//! # Definition
//! A Linkwitz-Riley crossover of order 4 squares a 2nd-order Butterworth response
//! (S. Linkwitz, "Active crossover networks for non-coincident drivers", JAES 24(1), 1976;
//! S. Linkwitz and R. Riley, "Passive crossover networks for noncoincident drivers",
//! JAES 26(3), 1978). With the Butterworth denominator `D(s) = s² + √2·ω·s + ω²`:
//!
//! * low band  `L(s) = ω⁴ / D(s)²` (two Butterworth low-pass sections in a row),
//! * high band `H(s) = s⁴ / D(s)²` (two Butterworth high-pass sections in a row),
//! * `L + H = (s⁴ + ω⁴) / D² = D̃(s) / D(s)` with `D̃(s) = s² − √2·ω·s + ω²`, because
//!   `D·D̃ = (s² + ω²)² − 2ω²s² = s⁴ + ω⁴`. That is a 2nd-order all-pass: the bands add back
//!   to a flat magnitude, and each band is `1/2` (−6.02 dB) at the crossover, where
//!   `|D(jω)|² = 2ω⁴`.
//!
//! # Discretisation
//! Each section is the bilinear transform of its analogue prototype with the crossover
//! prewarped, `K = tan(π·f / fs)`, `n = 1 / (1 + √2·K + K²)`:
//!
//! | section | `b0` | `b1` | `b2` |
//! | --- | --- | --- | --- |
//! | low-pass | `K²·n` | `2K²·n` | `K²·n` |
//! | high-pass | `n` | `−2n` | `n` |
//! | all-pass | `(1 − √2·K + K²)·n` | `2(K² − 1)·n` | `1` |
//!
//! and all share `a1 = 2(K² − 1)·n`, `a2 = (1 − √2·K + K²)·n`. The bilinear transform is a
//! substitution `s → (1 − z⁻¹)/(1 + z⁻¹)·ω/K`, so every identity above holds for the digital
//! filters too, with the crossover exactly at `f`. Coefficients are formed in `f64` and
//! narrowed once. Sections run in transposed direct form II.
//!
//! # Real-time rules
//! The filter is plain `Copy` state: no allocation, no lock, no syscall anywhere. Changing the
//! crossover ([`LinkwitzRiley::set_cutoff`]) is a few `tan`/multiplies and keeps the state.

use crate::num::{Float, flush_tiny};
use core::f64::consts::{PI, SQRT_2};

/// Which output [`LinkwitzRiley::process`] returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LrOutput {
    /// The band below the crossover (24 dB/oct above it).
    Low,
    /// The band above the crossover (24 dB/oct below it).
    High,
    /// The 2nd-order all-pass that the low and high bands add up to. Put it on a path that
    /// must stay in phase with a split one (a dry path, or the bands of a 3-band split that
    /// were not split at this crossover).
    AllPass,
}

/// Normalised biquad coefficients (`a0 == 1`).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Coeffs<F: Float> {
    b0: F,
    b1: F,
    b2: F,
    a1: F,
    a2: F,
}

impl<F: Float> Coeffs<F> {
    fn narrow(b: [f64; 3], a1: f64, a2: f64) -> Self {
        Self {
            b0: F::from_f64(b[0]),
            b1: F::from_f64(b[1]),
            b2: F::from_f64(b[2]),
            a1: F::from_f64(a1),
            a2: F::from_f64(a2),
        }
    }
}

/// The three Butterworth-prototype sections for one crossover frequency.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Design<F: Float> {
    low: Coeffs<F>,
    high: Coeffs<F>,
    all_pass: Coeffs<F>,
}

impl<F: Float> Design<F> {
    /// The sections for a crossover at `hz`, clamped into `(0, 0.49·fs]` so the prewarp stays
    /// finite.
    fn new(hz: f64, sample_rate: f64) -> Self {
        let fs = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        let f = if hz.is_finite() { hz } else { 1_000.0 };
        let f = f.clamp(fs * 1e-6, fs * 0.49);
        let k = (PI * f / fs).tan();
        let k2 = k * k;
        let n = 1.0 / (1.0 + SQRT_2 * k + k2);
        let a1 = 2.0 * (k2 - 1.0) * n;
        let a2 = (1.0 - SQRT_2 * k + k2) * n;
        Self {
            low: Coeffs::narrow([k2 * n, 2.0 * k2 * n, k2 * n], a1, a2),
            high: Coeffs::narrow([n, -2.0 * n, n], a1, a2),
            all_pass: Coeffs::narrow([a2, a1, 1.0], a1, a2),
        }
    }
}

/// One biquad's transposed-direct-form-II state.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Section<F: Float> {
    s1: F,
    s2: F,
}

impl<F: Float> Section<F> {
    const ZERO: Self = Self {
        s1: F::ZERO,
        s2: F::ZERO,
    };

    #[inline(always)]
    fn tick(&mut self, c: &Coeffs<F>, x: F) -> F {
        let y = c.b0 * x + self.s1;
        self.s1 = c.b1 * x - c.a1 * y + self.s2;
        self.s2 = c.b2 * x - c.a2 * y;
        y
    }

    fn snap(&mut self) {
        self.s1 = flush_tiny(self.s1);
        self.s2 = flush_tiny(self.s2);
    }
}

/// A single-channel Linkwitz-Riley 4th-order crossover (see the module docs for the maths).
///
/// [`process_split`](Self::process_split) gives both bands of one input; the low band runs
/// two low-pass sections and the high band two high-pass sections, so `low + high` is the
/// all-pass of [`LrOutput::AllPass`] up to rounding. [`process`](Self::process) gives one
/// output, chosen by [`output`](Self::output). Instantiate one per channel.
#[derive(Clone, Copy, Debug)]
pub struct LinkwitzRiley<F: Float = f32> {
    design: Design<F>,
    /// Low-pass sections (also the all-pass section in `AllPass` mode, which uses `low[0]`).
    low: [Section<F>; 2],
    high: [Section<F>; 2],
    cutoff: f64,
    sample_rate: f64,
    /// Selects the output of [`process`](Self::process).
    pub output: LrOutput,
}

impl<F: Float> LinkwitzRiley<F> {
    /// A crossover at `hz` for `sample_rate` whose [`process`](Self::process) returns `output`.
    /// A crossover at or above `0.49·sample_rate` is clamped there.
    pub fn new(output: LrOutput, hz: f64, sample_rate: f64) -> Self {
        Self {
            design: Design::new(hz, sample_rate),
            low: [Section::ZERO; 2],
            high: [Section::ZERO; 2],
            cutoff: hz,
            sample_rate,
            output,
        }
    }

    /// Sets the sample rate and clears the state.
    pub fn prepare(&mut self, sample_rate: f64) {
        self.sample_rate = sample_rate;
        self.design = Design::new(self.cutoff, sample_rate);
        self.reset();
    }

    /// Sets the crossover in Hz and keeps the state (no click from a cleared filter).
    pub fn set_cutoff(&mut self, hz: f64) {
        self.cutoff = hz;
        self.design = Design::new(hz, self.sample_rate);
    }

    /// The crossover in Hz as last set (before clamping).
    pub fn cutoff(&self) -> f64 {
        self.cutoff
    }

    /// Clears the state.
    pub fn reset(&mut self) {
        self.low = [Section::ZERO; 2];
        self.high = [Section::ZERO; 2];
    }

    /// Flushes tiny state values to zero, so a silent tail cannot decay into subnormals.
    pub fn flush_tiny_state(&mut self) {
        for s in self.low.iter_mut().chain(self.high.iter_mut()) {
            s.snap();
        }
    }

    /// Processes one sample and returns the output chosen by [`output`](Self::output).
    #[inline(always)]
    pub fn process(&mut self, x: F) -> F {
        let d = &self.design;
        match self.output {
            LrOutput::Low => {
                let y = self.low[0].tick(&d.low, x);
                self.low[1].tick(&d.low, y)
            }
            LrOutput::High => {
                let y = self.high[0].tick(&d.high, x);
                self.high[1].tick(&d.high, y)
            }
            LrOutput::AllPass => self.low[0].tick(&d.all_pass, x),
        }
    }

    /// Processes one sample and returns `(low, high)`.
    #[inline(always)]
    pub fn process_split(&mut self, x: F) -> (F, F) {
        let d = &self.design;
        let l = self.low[0].tick(&d.low, x);
        let low = self.low[1].tick(&d.low, l);
        let h = self.high[0].tick(&d.high, x);
        let high = self.high[1].tick(&d.high, h);
        (low, high)
    }

    /// Processes a block in place with [`process`](Self::process).
    pub fn process_block(&mut self, buf: &mut [F]) {
        for s in buf.iter_mut() {
            *s = self.process(*s);
        }
    }

    /// Splits `input` into `low` and `high` (all three the same length; extra samples of a
    /// longer slice are left alone).
    pub fn split_block(&mut self, input: &[F], low: &mut [F], high: &mut [F]) {
        for ((x, l), h) in input.iter().zip(low.iter_mut()).zip(high.iter_mut()) {
            (*l, *h) = self.process_split(*x);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 48_000.0;

    /// Steady-state gain of `run` at the integer frequency `hz`: one second to settle, then
    /// the amplitude of one second of output projected onto sine and cosine at `hz` (exact,
    /// with no leakage, because the window holds a whole number of periods).
    fn gain(hz: u32, mut run: impl FnMut(f64) -> f64) -> f64 {
        let n = SR as usize;
        let w = 2.0 * PI * f64::from(hz) / SR;
        let (mut c, mut s) = (0.0, 0.0);
        for i in 0..2 * n {
            let y = run((w * i as f64).sin());
            if i >= n {
                c += y * (w * i as f64).cos();
                s += y * (w * i as f64).sin();
            }
        }
        2.0 * (c * c + s * s).sqrt() / n as f64
    }

    fn db(g: f64) -> f64 {
        20.0 * g.log10()
    }

    const FREQS: [u32; 12] = [
        20, 50, 100, 180, 400, 1_000, 2_000, 4_200, 8_000, 12_000, 16_000, 20_000,
    ];

    #[test]
    fn each_band_is_minus_six_db_at_the_crossover() {
        for fc in [180_u32, 1_000, 4_200, 12_000] {
            for out in [LrOutput::Low, LrOutput::High] {
                let mut f = LinkwitzRiley::<f64>::new(out, f64::from(fc), SR);
                let g = db(gain(fc, |x| f.process(x)));
                let want = db(0.5);
                assert!(
                    (g - want).abs() < 0.01,
                    "{out:?} at {fc} Hz: {g:.4} dB, want {want:.4} dB"
                );
            }
        }
    }

    #[test]
    fn low_plus_high_is_flat_in_magnitude() {
        for fc in [180.0, 4_200.0] {
            let mut f = LinkwitzRiley::<f32>::new(LrOutput::Low, fc, SR);
            for hz in FREQS {
                f.reset();
                let g = db(gain(hz, |x| {
                    let (l, h) = f.process_split(x as f32);
                    f64::from(l + h)
                }));
                assert!(g.abs() < 0.01, "crossover {fc} Hz, {hz} Hz: sum {g:.4} dB");
            }
        }
    }

    #[test]
    fn bands_fall_at_twenty_four_db_per_octave() {
        let fc = 1_000.0;
        let mut lo = LinkwitzRiley::<f64>::new(LrOutput::Low, fc, SR);
        let mut hi = LinkwitzRiley::<f64>::new(LrOutput::High, fc, SR);
        // Two octaves out the analogue response is 1/(1 + 4⁴) = -48.2 dB (low band above,
        // high band below); the bilinear transform only steepens the low band (-49.0 dB).
        let l4k = db(gain(4_000, |x| lo.process(x)));
        let h250 = db(gain(250, |x| hi.process(x)));
        assert!(l4k < -48.0, "low band at 4 kHz: {l4k:.2} dB");
        assert!(
            (h250 + 48.2).abs() < 0.3,
            "high band at 250 Hz: {h250:.2} dB"
        );
        // And the pass bands are flat.
        lo.reset();
        hi.reset();
        assert!(db(gain(50, |x| lo.process(x))).abs() < 0.01);
        assert!(db(gain(16_000, |x| hi.process(x))).abs() < 0.01);
    }

    #[test]
    fn the_all_pass_output_equals_low_plus_high_sample_by_sample() {
        let mut split = LinkwitzRiley::<f64>::new(LrOutput::Low, 700.0, SR);
        let mut ap = LinkwitzRiley::<f64>::new(LrOutput::AllPass, 700.0, SR);
        let mut seed = 0x2545_f491_u32;
        let mut worst = 0.0_f64;
        for _ in 0..20_000 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let x = f64::from(seed) / f64::from(u32::MAX) * 2.0 - 1.0;
            let (l, h) = split.process_split(x);
            worst = worst.max((l + h - ap.process(x)).abs());
        }
        assert!(worst < 1e-12, "all-pass vs low+high: {worst:e}");
    }

    #[test]
    fn process_matches_process_split_and_blocks() {
        let input: Vec<f32> = (0..512)
            .map(|i| ((i * 37 % 101) as f32 / 50.0) - 1.0)
            .collect();
        let mut s = LinkwitzRiley::<f32>::new(LrOutput::Low, 2_500.0, SR);
        let (mut lo, mut hi) = (vec![0.0; 512], vec![0.0; 512]);
        s.split_block(&input, &mut lo, &mut hi);
        for (out, want) in [(LrOutput::Low, &lo), (LrOutput::High, &hi)] {
            let mut f = LinkwitzRiley::<f32>::new(out, 2_500.0, SR);
            let mut buf = input.clone();
            f.process_block(&mut buf);
            assert_eq!(&buf, want, "{out:?}");
        }
    }

    #[test]
    fn cutoff_changes_keep_state_and_extremes_stay_finite() {
        let mut f = LinkwitzRiley::<f32>::new(LrOutput::Low, 100.0, SR);
        for _ in 0..10_000 {
            f.process(1.0);
        }
        f.set_cutoff(200.0);
        assert!(f.process(1.0) > 0.5, "state was kept");
        assert_eq!(f.cutoff(), 200.0);
        for hz in [0.0, -5.0, 30_000.0, f64::NAN, f64::INFINITY] {
            let mut g = LinkwitzRiley::<f32>::new(LrOutput::High, hz, SR);
            for i in 0..1_000 {
                let (l, h) = g.process_split(if i % 2 == 0 { 1.0 } else { -1.0 });
                assert!(l.is_finite() && h.is_finite(), "{hz} Hz");
            }
        }
        f.prepare(96_000.0);
        assert_eq!(f.process(0.0), 0.0, "prepare clears");
    }

    #[test]
    fn a_silent_tail_is_flushed_to_zero() {
        let mut f = LinkwitzRiley::<f32>::new(LrOutput::Low, 50.0, SR);
        f.process_split(1.0);
        for _ in 0..200_000 {
            f.process_split(0.0);
            f.flush_tiny_state();
        }
        assert_eq!(f.process_split(0.0), (0.0, 0.0));
    }
}
