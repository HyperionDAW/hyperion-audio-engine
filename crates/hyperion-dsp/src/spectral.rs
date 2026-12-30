//! Windows, real FFT (legacy-compatible scaling), STFT framework and spectrum frames.
//!
//! # Scaling conventions (as the legacy app's FFT wrapper behaves)
//! * forward transforms are **unnormalised**;
//! * the inverse is scaled by `1 / N`;
//! * magnitudes ([`InPlaceFft::magnitudes_in_place`]) are `|X[k]|`, unscaled.
//!
//! [`RealFft`] is the allocation-free engine (`realfft`/`rustfft`, SIMD inside); [`InPlaceFft`] is a
//! thin adapter that works in place on one `2N`-float buffer, with the same scaling, so ported
//! thresholds keep their meaning.
//!
//! # Windows
//! [`symmetric_hann`] is the symmetric Hann table `0.5 - 0.5 cos(2πi/(N-1))` that the legacy
//! waveform visualiser and chord detector analyse with; [`periodic_hann`] is the periodic form
//! the legacy STFT effects use. Kaiser tables use [`bessel_i0`] (J. F. Kaiser, 1966).

use core::f64::consts::PI;
use realfft::num_complex::Complex;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use std::sync::Arc;

/// Single-precision complex number used by the spectral API.
pub type Complex32 = Complex<f32>;

// ---------------------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------------------

/// Zeroth-order modified Bessel function of the first kind.
pub fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let half = x * 0.5;
    for k in 1..200 {
        term *= (half / f64::from(k)) * (half / f64::from(k));
        sum += term;
        if term < 1.0e-16 * sum {
            break;
        }
    }
    sum
}

/// Fills `out` with the symmetric Hann window of length `out.len()` (a single sample is `1`).
///
/// The phase `2πi/(N-1)` is formed in `f32` and its cosine taken in `f64`; the two callers'
/// recorded analysis results depend on that rounding, so it must not move to `f64`.
pub fn symmetric_hann(out: &mut [f32]) {
    let last = out.len().saturating_sub(1);
    if last == 0 {
        out.fill(1.0);
        return;
    }
    for (i, o) in out.iter_mut().enumerate() {
        let phase = (2 * i) as f32 * core::f32::consts::PI / last as f32;
        *o = (0.5 - 0.5 * f64::from(phase).cos()) as f32;
    }
}

/// Periodic Hann window `0.5 - 0.5 cos(2πi/N)` (the STFT effects' analysis/synthesis window).
pub fn periodic_hann(out: &mut [f32]) {
    let n = out.len() as f64;
    for (i, o) in out.iter_mut().enumerate() {
        *o = (0.5 - 0.5 * (2.0 * PI * i as f64 / n).cos()) as f32;
    }
}

// ---------------------------------------------------------------------------------------
// Real FFT
// ---------------------------------------------------------------------------------------

/// Error from FFT construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FftError {
    /// The size must be even and at least 2.
    InvalidSize(usize),
}

impl core::fmt::Display for FftError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidSize(n) => write!(f, "FFT size {n} must be even and >= 2"),
        }
    }
}

impl std::error::Error for FftError {}

/// Allocation-free real FFT of a fixed (even) size.
///
/// [`forward`](Self::forward) is unnormalised; [`inverse`](Self::inverse) scales by `1/N`.
pub struct RealFft {
    n: usize,
    fwd: Arc<dyn RealToComplex<f32>>,
    inv: Arc<dyn ComplexToReal<f32>>,
    work: Vec<f32>,
    spec: Vec<Complex32>,
    scratch_f: Vec<Complex32>,
    scratch_i: Vec<Complex32>,
}

impl core::fmt::Debug for RealFft {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RealFft").field("n", &self.n).finish()
    }
}

impl RealFft {
    /// Plans an FFT of `n` real samples (`n` even, >= 2). Allocates.
    ///
    /// # Errors
    /// [`FftError::InvalidSize`] if `n` is odd or smaller than 2.
    pub fn new(n: usize) -> Result<Self, FftError> {
        if n < 2 || !n.is_multiple_of(2) {
            return Err(FftError::InvalidSize(n));
        }
        let mut planner = RealFftPlanner::<f32>::new();
        let fwd = planner.plan_fft_forward(n);
        let inv = planner.plan_fft_inverse(n);
        Ok(Self {
            n,
            work: fwd.make_input_vec(),
            spec: fwd.make_output_vec(),
            scratch_f: fwd.make_scratch_vec(),
            scratch_i: inv.make_scratch_vec(),
            fwd,
            inv,
        })
    }

    /// Transform length in samples.
    pub fn len(&self) -> usize {
        self.n
    }

    /// Always `false` (a valid FFT has at least two points).
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Number of non-negative-frequency bins, `N/2 + 1`.
    pub fn bins(&self) -> usize {
        self.n / 2 + 1
    }

    /// Forward transform of `input[..N]` into `spectrum[..N/2+1]` (unnormalised). Shorter
    /// slices are zero-padded / truncated to what fits.
    pub fn forward(&mut self, input: &[f32], spectrum: &mut [Complex32]) {
        let m = input.len().min(self.n);
        self.work[..m].copy_from_slice(&input[..m]);
        self.work[m..].fill(0.0);
        // The planner guarantees matching sizes, so errors cannot occur.
        let _ = self
            .fwd
            .process_with_scratch(&mut self.work, &mut self.spec, &mut self.scratch_f);
        let k = spectrum.len().min(self.spec.len());
        spectrum[..k].copy_from_slice(&self.spec[..k]);
    }

    /// Inverse transform of `spectrum[..N/2+1]` into `output[..N]`, scaled by `1/N`.
    /// The imaginary parts of bins 0 and N/2 are ignored.
    pub fn inverse(&mut self, spectrum: &[Complex32], output: &mut [f32]) {
        self.inverse_unscaled(spectrum, output);
        let s = 1.0 / self.n as f32;
        for o in output.iter_mut().take(self.n) {
            *o *= s;
        }
    }

    /// Like [`inverse`](Self::inverse) without the `1/N` factor.
    pub fn inverse_unscaled(&mut self, spectrum: &[Complex32], output: &mut [f32]) {
        let k = spectrum.len().min(self.spec.len());
        self.spec[..k].copy_from_slice(&spectrum[..k]);
        self.spec[k..].fill(Complex32::new(0.0, 0.0));
        let last = self.spec.len() - 1;
        self.spec[0].im = 0.0;
        self.spec[last].im = 0.0;
        let _ = self
            .inv
            .process_with_scratch(&mut self.spec, &mut self.work, &mut self.scratch_i);
        let m = output.len().min(self.n);
        output[..m].copy_from_slice(&self.work[..m]);
    }

    /// Magnitudes `|X[k]|` for `k in 0..=N/2` (unscaled), written to `mags[..N/2+1]`.
    pub fn magnitudes(&mut self, input: &[f32], mags: &mut [f32]) {
        let m = input.len().min(self.n);
        self.work[..m].copy_from_slice(&input[..m]);
        self.work[m..].fill(0.0);
        let _ = self
            .fwd
            .process_with_scratch(&mut self.work, &mut self.spec, &mut self.scratch_f);
        for (o, c) in mags.iter_mut().zip(&self.spec) {
            *o = c.norm();
        }
    }
}

/// A real FFT that works in place on one `2N`-float buffer, as the legacy plug-ins call it:
/// the forward transform leaves interleaved `(re, im)` bins in the buffer, the inverse reads
/// them back and leaves `N` real samples scaled by `1/N`, and [`magnitudes_in_place`]
/// leaves bin magnitudes. Buffers shorter than `2N` are left alone.
///
/// [`magnitudes_in_place`]: Self::magnitudes_in_place
#[derive(Debug)]
pub struct InPlaceFft {
    fft: RealFft,
    spec: Vec<Complex32>,
}

impl InPlaceFft {
    /// Plans a transform of `1 << order` samples (the legacy constructor takes the order).
    ///
    /// # Errors
    /// [`FftError::InvalidSize`] for `order == 0`.
    pub fn new(order: u32) -> Result<Self, FftError> {
        let n = 1usize << order;
        let fft = RealFft::new(n)?;
        let bins = fft.bins();
        Ok(Self {
            fft,
            spec: vec![Complex32::new(0.0, 0.0); bins],
        })
    }

    /// Transform size `N`.
    pub fn size(&self) -> usize {
        self.fft.len()
    }

    /// `d` holds `N` real samples followed by room for `2N` floats in total. On return
    /// `d[2k], d[2k+1]` are re/im of bin `k` (`k <= N/2`, plus the mirrored negative bins up to
    /// `N-1` when `only_non_negative` is false); the remainder is zeroed.
    pub fn forward_in_place(&mut self, d: &mut [f32], only_non_negative: bool) {
        let n = self.size();
        if d.len() < 2 * n {
            return;
        }
        let (input, _) = d.split_at(n);
        self.fft.forward(input, &mut self.spec);
        d.fill(0.0);
        for (k, c) in self.spec.iter().enumerate() {
            d[2 * k] = c.re;
            d[2 * k + 1] = c.im;
        }
        if !only_non_negative {
            for k in (n / 2 + 1)..n {
                let c = self.spec[n - k].conj();
                d[2 * k] = c.re;
                d[2 * k + 1] = c.im;
            }
        }
    }

    /// Inverse of [`forward_in_place`](Self::forward_in_place): reads bins `0..=N/2` from the
    /// interleaved buffer and leaves the real signal (scaled by `1/N`) in `d[..N]`; `d[N..2N]`
    /// is zeroed.
    pub fn inverse_in_place(&mut self, d: &mut [f32]) {
        let n = self.size();
        if d.len() < 2 * n {
            return;
        }
        for (k, c) in self.spec.iter_mut().enumerate() {
            *c = Complex32::new(d[2 * k], d[2 * k + 1]);
        }
        let spec = core::mem::take(&mut self.spec);
        self.fft.inverse(&spec, &mut d[..n]);
        self.spec = spec;
        d[n..2 * n].fill(0.0);
    }

    /// `d[..N]` real input → magnitudes of bins `0..=N/2` in `d[..N/2+1]` (or `0..N` when
    /// `ignore_negative` is false, with mirrored values), the rest zeroed.
    pub fn magnitudes_in_place(&mut self, d: &mut [f32], ignore_negative: bool) {
        let n = self.size();
        if d.len() < 2 * n {
            return;
        }
        self.forward_in_place(d, ignore_negative);
        let bins = if ignore_negative { n / 2 + 1 } else { n };
        // Bin k's pair sits at 2k and 2k+1, at or after k, so reading upwards never reads a
        // slot already overwritten.
        for k in 0..bins {
            d[k] = d[2 * k].hypot(d[2 * k + 1]);
        }
        d[bins..].fill(0.0);
    }
}

// ---------------------------------------------------------------------------------------
// STFT
// ---------------------------------------------------------------------------------------

/// Streaming short-time Fourier transform with overlap-add resynthesis.
///
/// Periodic Hann analysis and synthesis windows, hop `N/4` or `N/8` (any divisor of `N`),
/// constant-overlap-add normalisation computed numerically. Latency is `N - 1` samples
/// (a sample is final one frame-length after it arrived, read out per sample).
/// With an identity callback the output equals the input delayed by [`latency`](Self::latency)
/// (to float precision) once the first frame has filled.
pub struct Stft {
    fft: RealFft,
    n: usize,
    hop: usize,
    window: Vec<f32>,
    in_ring: Vec<f32>,
    in_pos: usize,
    acc: Vec<f32>,
    acc_pos: usize,
    frame: Vec<f32>,
    spec: Vec<Complex32>,
    norm: f32,
    since_frame: usize,
}

impl core::fmt::Debug for Stft {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Stft")
            .field("n", &self.n)
            .field("hop", &self.hop)
            .finish()
    }
}

impl Stft {
    /// Creates an STFT with frame size `n` (even) and `hop` samples between frames
    /// (`hop` must divide `n`). Allocates.
    ///
    /// # Errors
    /// [`FftError::InvalidSize`] for an invalid frame size or a hop that is zero or does not
    /// divide `n`.
    pub fn new(n: usize, hop: usize) -> Result<Self, FftError> {
        if hop == 0 || !n.is_multiple_of(hop) {
            return Err(FftError::InvalidSize(n));
        }
        let fft = RealFft::new(n)?;
        let mut window = vec![0.0; n];
        periodic_hann(&mut window);
        // sum over overlapping frames of w^2 at one position
        let mut cola = 0.0f64;
        for k in 0..(n / hop) {
            let w = f64::from(window[(k * hop) % n]);
            cola += w * w;
        }
        let bins = fft.bins();
        Ok(Self {
            fft,
            n,
            hop,
            window,
            in_ring: vec![0.0; n],
            in_pos: 0,
            acc: vec![0.0; n],
            acc_pos: 0,
            frame: vec![0.0; n],
            spec: vec![Complex32::new(0.0, 0.0); bins],
            norm: (1.0 / cola) as f32,
            since_frame: 0,
        })
    }

    /// Frame size.
    pub fn frame_size(&self) -> usize {
        self.n
    }

    /// Hop size.
    pub fn hop(&self) -> usize {
        self.hop
    }

    /// Input-to-output latency in samples (`N - 1`).
    pub fn latency(&self) -> usize {
        self.n - 1
    }

    /// Clears all state.
    pub fn reset(&mut self) {
        self.in_ring.fill(0.0);
        self.acc.fill(0.0);
        self.in_pos = 0;
        self.acc_pos = 0;
        self.since_frame = 0;
    }

    /// Processes `input` into `output` (same length, shorter wins). Whenever a hop has
    /// accumulated, `callback` receives the `N/2+1` spectrum bins of the windowed frame
    /// (unnormalised FFT) and may modify them in place.
    pub fn process<F: FnMut(&mut [Complex32])>(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        mut callback: F,
    ) {
        for (x, y) in input.iter().zip(output.iter_mut()) {
            self.in_ring[self.in_pos] = *x;
            self.in_pos += 1;
            if self.in_pos == self.n {
                self.in_pos = 0;
            }
            self.since_frame += 1;
            if self.since_frame == self.hop {
                self.since_frame = 0;
                self.run_frame(&mut callback);
            }
            // The oldest accumulator sample is final once its frames have all been added.
            *y = self.acc[self.acc_pos];
            self.acc[self.acc_pos] = 0.0;
            self.acc_pos += 1;
            if self.acc_pos == self.n {
                self.acc_pos = 0;
            }
        }
    }

    fn run_frame<F: FnMut(&mut [Complex32])>(&mut self, callback: &mut F) {
        // Oldest sample of the frame sits at in_pos (the ring has just advanced past newest).
        for i in 0..self.n {
            let idx = (self.in_pos + i) % self.n;
            self.frame[i] = self.in_ring[idx] * self.window[i];
        }
        let frame = core::mem::take(&mut self.frame);
        self.fft.forward(&frame, &mut self.spec);
        self.frame = frame;
        callback(&mut self.spec);
        let spec = core::mem::take(&mut self.spec);
        self.fft.inverse(&spec, &mut self.frame);
        self.spec = spec;
        // Frame start aligns with the accumulator read position (oldest sample).
        for i in 0..self.n {
            let idx = (self.acc_pos + i) % self.n;
            self.acc[idx] += self.frame[i] * self.window[i] * self.norm;
        }
    }
}

// ---------------------------------------------------------------------------------------
// Spectrum frames
// ---------------------------------------------------------------------------------------

/// Spectrum analyser producing dBFS magnitude frames for the HyperDeEss display only (the
/// master analyser panel is [`crate::master_spectrum::MasterSpectrum`]).
///
/// Collects samples in a ring; [`frame_db`](Self::frame_db) windows the latest `N` samples
/// (Hann) and writes `N/2+1` bins in dB, scaled so that a full-scale sine reads 0 dBFS.
/// Intended for a non-RT analysis worker.
pub struct SpectrumAnalyzer {
    fft: RealFft,
    window: Vec<f32>,
    ring: Vec<f32>,
    pos: usize,
    frame: Vec<f32>,
    mags: Vec<f32>,
    scale: f32,
}

impl core::fmt::Debug for SpectrumAnalyzer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SpectrumAnalyzer")
            .field("n", &self.ring.len())
            .finish()
    }
}

impl SpectrumAnalyzer {
    /// Creates an analyser with `n`-point frames (`n` even). Allocates.
    ///
    /// # Errors
    /// [`FftError::InvalidSize`] for an invalid size.
    pub fn new(n: usize) -> Result<Self, FftError> {
        let fft = RealFft::new(n)?;
        let mut window = vec![0.0; n];
        periodic_hann(&mut window);
        let sum: f32 = window.iter().sum();
        let bins = fft.bins();
        Ok(Self {
            fft,
            window,
            ring: vec![0.0; n],
            pos: 0,
            frame: vec![0.0; n],
            mags: vec![0.0; bins],
            scale: 2.0 / sum,
        })
    }

    /// Number of output bins (`N/2 + 1`).
    pub fn bins(&self) -> usize {
        self.mags.len()
    }

    /// Frequency of bin `k` at `sample_rate`.
    pub fn bin_frequency(&self, k: usize, sample_rate: f64) -> f64 {
        k as f64 * sample_rate / self.ring.len() as f64
    }

    /// Appends samples to the ring.
    pub fn push(&mut self, samples: &[f32]) {
        for &s in samples {
            self.ring[self.pos] = s;
            self.pos += 1;
            if self.pos == self.ring.len() {
                self.pos = 0;
            }
        }
    }

    /// Writes the current frame (dBFS, floor `floor_db`) to `out[..bins]`.
    pub fn frame_db(&mut self, out: &mut [f32], floor_db: f32) {
        let n = self.ring.len();
        for i in 0..n {
            self.frame[i] = self.ring[(self.pos + i) % n] * self.window[i];
        }
        let frame = core::mem::take(&mut self.frame);
        self.fft.magnitudes(&frame, &mut self.mags);
        self.frame = frame;
        for (o, m) in out.iter_mut().zip(&self.mags) {
            let g = m * self.scale;
            *o = if g > 0.0 {
                (20.0 * g.log10()).max(floor_db)
            } else {
                floor_db
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(f: f64, sr: f64, n: usize, amp: f32) -> Vec<f32> {
        (0..n)
            .map(|i| amp * (2.0 * PI * f * i as f64 / sr).sin() as f32)
            .collect()
    }

    #[test]
    fn symmetric_hann_is_symmetric_with_zero_ends() {
        let mut w = vec![0.0; 8];
        symmetric_hann(&mut w);
        assert_eq!(w[0], 0.0);
        assert!((w[7]).abs() < 1e-6);
        assert!((w[1] - w[6]).abs() < 1e-6);
        let mut one = [0.0f32];
        symmetric_hann(&mut one);
        assert_eq!(one, [1.0]);
        let mut odd = vec![0.0; 129];
        symmetric_hann(&mut odd);
        assert_eq!(odd[64], 1.0);
    }

    /// FNV-1a over the bit patterns of the 2048-point table, computed outside Rust (numpy,
    /// `f32` phase then `f64` cosine); pins the single-precision phase.
    #[test]
    fn symmetric_hann_keeps_its_recorded_bits() {
        let mut w = vec![0.0f32; 2048];
        symmetric_hann(&mut w);
        let h = w.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, v| {
            (h ^ u64::from(v.to_bits())).wrapping_mul(0x0100_0000_01b3)
        });
        assert_eq!(h, 0x01e2_c8a7_405b_65cf, "{h:#x}");
    }

    #[test]
    fn periodic_hann_is_cola_at_quarter_hop() {
        let n = 1024;
        let mut w = vec![0.0; n];
        periodic_hann(&mut w);
        for i in 0..256 {
            let s: f32 = (0..4).map(|k| w[i + k * 256]).sum();
            assert!((s - 2.0).abs() < 1e-5);
        }
    }

    #[test]
    fn fft_roundtrip_scales_inverse_by_one_over_n() {
        let mut f = RealFft::new(256).unwrap();
        let x = sine(1000.0, 48000.0, 256, 0.7);
        let mut s = vec![Complex32::new(0.0, 0.0); f.bins()];
        f.forward(&x, &mut s);
        let mut y = vec![0.0; 256];
        f.inverse(&s, &mut y);
        for (a, b) in x.iter().zip(&y) {
            assert!((a - b).abs() < 1e-5);
        }
        let mut z = vec![0.0; 256];
        f.inverse_unscaled(&s, &mut z);
        assert!((z[10] / y[10] - 256.0).abs() < 0.01);
    }

    #[test]
    fn fft_sine_peak_magnitude_is_half_amplitude_times_n() {
        let n = 1024;
        let mut f = RealFft::new(n).unwrap();
        // Exactly on bin 32.
        let x: Vec<f32> = (0..n)
            .map(|i| (2.0 * PI * 32.0 * i as f64 / n as f64).sin() as f32)
            .collect();
        let mut m = vec![0.0; f.bins()];
        f.magnitudes(&x, &mut m);
        assert!((m[32] - n as f32 / 2.0).abs() < 0.05, "{}", m[32]);
        assert!(m[10] < 1e-2);
    }

    #[test]
    fn invalid_sizes_are_rejected() {
        assert_eq!(RealFft::new(7).unwrap_err(), FftError::InvalidSize(7));
        assert!(RealFft::new(0).is_err());
        assert!(Stft::new(1024, 300).is_err());
    }

    #[test]
    fn in_place_conventions() {
        let mut j = InPlaceFft::new(10).unwrap();
        let n = j.size();
        let mut d = vec![0.0f32; 2 * n];
        for i in 0..n {
            d[i] = (2.0 * PI * 8.0 * i as f64 / n as f64).sin() as f32;
        }
        let orig: Vec<f32> = d[..n].to_vec();
        // frequency only
        let mut m = d.clone();
        j.magnitudes_in_place(&mut m, true);
        assert!((m[8] - n as f32 / 2.0).abs() < 0.1);
        assert_eq!(m[n / 2 + 1..].iter().filter(|v| **v != 0.0).count(), 0);
        // real-only round trip
        j.forward_in_place(&mut d, true);
        assert!(d[2 * 8 + 1] < -(n as f32) / 2.0 + 1.0); // sine: bin 8 imag = -N/2
        j.inverse_in_place(&mut d);
        for i in 0..n {
            assert!((d[i] - orig[i]).abs() < 1e-5);
        }
        // negative frequencies mirrored on request
        let mut e = vec![0.0f32; 2 * n];
        e[..n].copy_from_slice(&orig);
        j.forward_in_place(&mut e, false);
        let (re, im) = (e[2 * (n - 8)], e[2 * (n - 8) + 1]);
        assert!((re - 0.0).abs() < 1e-3 && (im - n as f32 / 2.0).abs() < 0.1);
    }

    #[test]
    fn stft_identity_reconstructs_delayed_input() {
        for (n, hop) in [(1024usize, 256usize), (1024, 128), (512, 128)] {
            let mut s = Stft::new(n, hop).unwrap();
            let x = sine(440.0, 48000.0, n * 8, 0.5);
            let mut y = vec![0.0; x.len()];
            s.process(&x, &mut y, |_| {});
            let lat = s.latency();
            for i in (n * 2)..(n * 7) {
                assert!(
                    (y[i] - x[i - lat]).abs() < 2e-4,
                    "n={n} hop={hop} i={i}: {} vs {}",
                    y[i],
                    x[i - lat]
                );
            }
        }
    }

    #[test]
    fn stft_callback_can_filter() {
        let n = 1024;
        let mut s = Stft::new(n, 256).unwrap();
        let x: Vec<f32> = sine(500.0, 48000.0, n * 8, 0.5)
            .iter()
            .zip(sine(10000.0, 48000.0, n * 8, 0.5))
            .map(|(a, b)| a + b)
            .collect();
        let mut y = vec![0.0; x.len()];
        let cutoff_bin = (4000.0 / 48000.0 * n as f64) as usize;
        s.process(&x, &mut y, |bins| {
            for b in bins.iter_mut().skip(cutoff_bin) {
                *b = Complex32::new(0.0, 0.0);
            }
        });
        let tail = &y[n * 4..n * 7];
        let rms = (tail.iter().map(|v| v * v).sum::<f32>() / tail.len() as f32).sqrt();
        assert!((rms - 0.5 / 2f32.sqrt()).abs() < 0.01, "{rms}");
    }

    #[test]
    fn spectrum_analyzer_reads_zero_dbfs_for_full_scale_sine() {
        let n = 2048;
        let mut a = SpectrumAnalyzer::new(n).unwrap();
        let x: Vec<f32> = (0..n)
            .map(|i| (2.0 * PI * 64.0 * i as f64 / n as f64).sin() as f32)
            .collect();
        a.push(&x);
        let mut out = vec![0.0; a.bins()];
        a.frame_db(&mut out, -120.0);
        assert!(out[64].abs() < 0.1, "{}", out[64]);
        assert!(out[300] < -80.0);
        assert!((a.bin_frequency(64, 48000.0) - 1500.0).abs() < 1e-9);
    }
}
