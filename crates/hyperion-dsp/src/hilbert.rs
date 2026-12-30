//! Hilbert transformers (90° phase pairs) and the analytic signal.
//!
//! Two designs, pick by latency:
//! * [`crate::modulation::HilbertPair`] (re-exported here as [`HilbertIir`]): 8th-order all-pass
//!   pair, ~1 sample latency, *not* linear phase (the two outputs are 90° apart from each other,
//!   but each is phase shifted relative to the input). Use for frequency shifters / SSB.
//! * [`HilbertFir`]: Kaiser-windowed type III FIR. Linear phase: the real output is the input
//!   delayed by [`HilbertFir::latency`] samples and the imaginary output is its exact Hilbert
//!   transform (90° at every frequency); magnitude is flat except near DC and Nyquist. Use when
//!   the analytic signal must line up with the dry signal (envelopes, instantaneous frequency,
//!   spectral tools), reporting the latency.
//!
//! Both process sample by sample without allocating; constructors allocate.

use core::f64::consts::PI;

use crate::spectral::bessel_i0;

pub use crate::modulation::HilbertPair as HilbertIir;

impl crate::modulation::HilbertPair {
    /// Block form of [`process`](Self::process): writes the in-phase and quadrature outputs.
    /// Processes the shortest of the three slices.
    pub fn process_block(&mut self, input: &[f32], in_phase: &mut [f32], quadrature: &mut [f32]) {
        for ((x, i), q) in input
            .iter()
            .zip(in_phase.iter_mut())
            .zip(quadrature.iter_mut())
        {
            (*i, *q) = self.process(*x);
        }
    }
}

/// Error from [`HilbertFir::new`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HilbertError {
    /// The tap count must be odd and at least 3.
    InvalidLength(usize),
}

impl core::fmt::Display for HilbertError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidLength(n) => write!(f, "Hilbert FIR length {n} must be odd and >= 3"),
        }
    }
}

impl std::error::Error for HilbertError {}

/// Linear-phase FIR Hilbert transformer producing the analytic signal `(re, im)`.
#[derive(Clone, Debug)]
pub struct HilbertFir {
    /// Coefficients of the odd taps `n = 1, 3, 5, ...` (`h[-n] = -h[n]`, even taps are zero).
    odd: Vec<f32>,
    half: usize,
    /// Newest-first history, doubled for contiguous access: `hist[pos..pos + len]`.
    hist: Vec<f32>,
    pos: usize,
    len: usize,
}

impl HilbertFir {
    /// Default Kaiser β (about 80 dB ripple suppression).
    pub const DEFAULT_BETA: f64 = 8.0;

    /// Builds a transformer with `taps` coefficients (odd, >= 3) and the default window.
    ///
    /// # Errors
    /// [`HilbertError::InvalidLength`] for an even or too short length.
    pub fn new(taps: usize) -> Result<Self, HilbertError> {
        Self::with_kaiser(taps, Self::DEFAULT_BETA)
    }

    /// Builds a transformer with a Kaiser window of shape `beta` (larger = less ripple, wider
    /// low/high-frequency transition bands).
    ///
    /// # Errors
    /// [`HilbertError::InvalidLength`] for an even or too short length.
    pub fn with_kaiser(taps: usize, beta: f64) -> Result<Self, HilbertError> {
        if taps < 3 || taps.is_multiple_of(2) {
            return Err(HilbertError::InvalidLength(taps));
        }
        let half = (taps - 1) / 2;
        let norm = bessel_i0(beta);
        let odd = (1..=half)
            .step_by(2)
            .map(|n| {
                let r = n as f64 / half as f64;
                let w = bessel_i0(beta * (1.0 - r * r).max(0.0).sqrt()) / norm;
                (2.0 / (PI * n as f64) * w) as f32
            })
            .collect();
        Ok(Self {
            odd,
            half,
            hist: vec![0.0; 2 * taps],
            pos: 0,
            len: taps,
        })
    }

    /// Tap count.
    pub fn taps(&self) -> usize {
        self.len
    }

    /// Latency of both outputs, in samples (`(taps - 1) / 2`).
    pub fn latency(&self) -> usize {
        self.half
    }

    /// Clears the history.
    pub fn reset(&mut self) {
        self.hist.fill(0.0);
        self.pos = 0;
    }

    /// Pushes `x` and returns `(re, im)` for the sample [`latency`](Self::latency) steps ago:
    /// `re` is that input sample, `im` its Hilbert transform.
    #[inline]
    pub fn process(&mut self, x: f32) -> (f32, f32) {
        let n = self.len;
        self.pos = if self.pos == 0 { n - 1 } else { self.pos - 1 };
        self.hist[self.pos] = x;
        self.hist[self.pos + n] = x;
        let h = &self.hist[self.pos..self.pos + n];
        let c = self.half;
        let mut acc = [0.0f32; 4];
        for (k, coef) in self.odd.iter().enumerate() {
            let m = 2 * k + 1;
            // im[t-c] = sum_m h[m] (x[t-c-m] - x[t-c+m]); h[i] holds x[t-i].
            acc[k & 3] += coef * (h[c + m] - h[c - m]);
        }
        (h[c], (acc[0] + acc[2]) + (acc[1] + acc[3]))
    }

    /// Block form of [`process`](Self::process). Processes the shortest of the three slices.
    pub fn process_block(&mut self, input: &[f32], re: &mut [f32], im: &mut [f32]) {
        for ((x, r), i) in input.iter().zip(re.iter_mut()).zip(im.iter_mut()) {
            (*r, *i) = self.process(*x);
        }
    }

    /// Writes the instantaneous amplitude (envelope) `|re + j·im|` of `input`, delayed by
    /// [`latency`](Self::latency). Processes the shorter slice.
    pub fn envelope(&mut self, input: &[f32], output: &mut [f32]) {
        for (x, y) in input.iter().zip(output.iter_mut()) {
            let (r, i) = self.process(*x);
            *y = r.hypot(i);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(h: &mut HilbertFir, w: f64, n: usize) -> (f64, f64) {
        // returns (max |im - sin|, max | |a| - 1 |) after warm-up, for x = cos
        let lat = h.latency() as f64;
        let (mut e_phase, mut e_mag) = (0.0f64, 0.0f64);
        for t in 0..n {
            let (re, im) = h.process((w * t as f64).cos() as f32);
            if t > 2 * h.taps() {
                let ph = w * (t as f64 - lat);
                e_phase = e_phase.max((f64::from(im) - ph.sin()).abs());
                e_phase = e_phase.max((f64::from(re) - ph.cos()).abs());
                e_mag = e_mag.max((f64::from(re).hypot(f64::from(im)) - 1.0).abs());
            }
        }
        (e_phase, e_mag)
    }

    #[test]
    fn fir_cosine_becomes_sine_in_the_passband() {
        let mut h = HilbertFir::new(127).unwrap();
        assert_eq!(h.latency(), 63);
        for f in [2000.0, 5000.0, 11000.0, 17000.0, 21500.0] {
            h.reset();
            let (ep, em) = run(&mut h, 2.0 * PI * f / 48000.0, 3000);
            assert!(ep < 2e-3 && em < 2e-3, "{f} Hz: phase {ep} mag {em}");
        }
    }

    #[test]
    fn fir_rolls_off_at_dc() {
        let mut h = HilbertFir::new(31).unwrap();
        let mut sum = 0.0;
        for _ in 0..200 {
            sum = h.process(1.0).1;
        }
        assert!(sum.abs() < 1e-6, "DC leaks into im: {sum}");
    }

    #[test]
    fn fir_envelope_of_a_tone_is_flat() {
        let mut h = HilbertFir::new(255).unwrap();
        let w = 2.0 * PI * 3000.0 / 48000.0;
        let x: Vec<f32> = (0..4000)
            .map(|t| (0.5 * (w * t as f64).sin()) as f32)
            .collect();
        let mut env = vec![0.0; x.len()];
        h.envelope(&x, &mut env);
        for e in &env[600..] {
            assert!((e - 0.5).abs() < 1e-3, "{e}");
        }
    }

    #[test]
    fn fir_rejects_bad_lengths() {
        assert_eq!(
            HilbertFir::new(2).unwrap_err(),
            HilbertError::InvalidLength(2)
        );
        assert_eq!(
            HilbertFir::new(64).unwrap_err(),
            HilbertError::InvalidLength(64)
        );
        assert!(HilbertFir::new(3).is_ok());
    }

    #[test]
    fn iir_block_matches_per_sample() {
        let x: Vec<f32> = (0..300)
            .map(|t| ((t * 13 % 29) as f32 - 14.0) / 14.0)
            .collect();
        let mut a = HilbertIir::new();
        let mut b = HilbertIir::new();
        let (mut i, mut q) = (vec![0.0; 300], vec![0.0; 300]);
        a.process_block(&x, &mut i, &mut q);
        for t in 0..300 {
            assert_eq!((i[t], q[t]), b.process(x[t]));
        }
    }

    #[test]
    fn iir_pair_is_in_quadrature() {
        let mut h = HilbertIir::new();
        let w = 2.0 * PI * 1000.0 / 48000.0;
        let mut err = 0.0f32;
        for t in 0..20000 {
            let (i, q) = h.process((w * t as f64).sin() as f32);
            if t > 5000 {
                // analytic magnitude stays at 1 only when the two are 90° apart
                err = err.max((i.hypot(q) - 1.0).abs());
            }
        }
        assert!(err < 0.02, "{err}");
    }
}
