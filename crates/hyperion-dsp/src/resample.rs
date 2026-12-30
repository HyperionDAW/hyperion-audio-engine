//! High-quality band-limited (windowed-sinc) interpolation and resampling.
//!
//! A Kaiser-windowed sinc evaluated from a finely sampled kernel table with linear
//! interpolation between table points, so it works at any fractional position and any ratio:
//!
//! * [`SincKernel`]: the kernel plus random-access reads ([`SincKernel::read`]) for clip
//!   playback at an arbitrary position and speed.
//! * [`SincResampler`]: streaming resampler with a per-call ratio (varispeed, sample-rate
//!   conversion, IR resampling). Allocation only in [`SincResampler::new`].
//! * [`resample`]: offline one-shot conversion.
//!
//! When reading faster than 1 input sample per output sample (`step > 1`, downsampling), the
//! kernel is stretched by `step` so its cut-off follows the output Nyquist frequency
//! (anti-aliasing); the tap count grows by the same factor.

use crate::spectral::bessel_i0;

/// Kernel design of a [`SincKernel`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SincQuality {
    /// Zero crossings on each side of the centre (taps per side at `step <= 1`).
    pub half_taps: usize,
    /// Kaiser window shape (larger = deeper stopband, wider transition).
    pub beta: f64,
    /// Cut-off as a fraction of the (output) Nyquist frequency, `0 < cutoff <= 1`.
    pub cutoff: f64,
    /// Kernel table points per unit (zero-crossing) distance.
    pub table_resolution: usize,
}

impl SincQuality {
    /// 16 taps; cheap preview quality.
    pub const FAST: Self = Self {
        half_taps: 8,
        beta: 6.0,
        cutoff: 0.85,
        table_resolution: 256,
    };
    /// 32 taps.
    pub const MEDIUM: Self = Self {
        half_taps: 16,
        beta: 7.5,
        cutoff: 0.89,
        table_resolution: 512,
    };
    /// 64 taps; the default for rendering and IR conversion.
    pub const HIGH: Self = Self {
        half_taps: 32,
        beta: 9.0,
        cutoff: 0.92,
        table_resolution: 1024,
    };
    /// 128 taps; offline mastering-grade conversion.
    pub const MAX: Self = Self {
        half_taps: 64,
        beta: 12.0,
        cutoff: 0.95,
        table_resolution: 2048,
    };
}

impl Default for SincQuality {
    fn default() -> Self {
        Self::HIGH
    }
}

/// Tabulated Kaiser-windowed sinc kernel.
#[derive(Clone, Debug)]
pub struct SincKernel {
    /// `table[i]` = kernel at distance `i / res` (one-sided, symmetric), plus guard points.
    table: Vec<f32>,
    res: f32,
    half: usize,
    cutoff: f64,
}

impl SincKernel {
    /// Tabulates the kernel (allocates; not real-time safe). Out-of-range fields are clamped.
    pub fn new(q: SincQuality) -> Self {
        let half = q.half_taps.max(1);
        let res = q.table_resolution.max(16);
        let cutoff = q.cutoff.clamp(0.05, 1.0);
        let norm = bessel_i0(q.beta);
        let n = half * res;
        let table = (0..n + 2)
            .map(|i| {
                let u = i as f64 / res as f64;
                if u >= half as f64 {
                    return 0.0;
                }
                let r = u / half as f64;
                let w = bessel_i0(q.beta * (1.0 - r * r).sqrt()) / norm;
                let x = core::f64::consts::PI * cutoff * u;
                let s = if x == 0.0 { 1.0 } else { x.sin() / x };
                (cutoff * s * w) as f32
            })
            .collect();
        Self {
            table,
            res: res as f32,
            half,
            cutoff,
        }
    }

    /// Zero crossings per side.
    pub fn half_taps(&self) -> usize {
        self.half
    }

    /// Cut-off as a fraction of Nyquist.
    pub fn cutoff(&self) -> f64 {
        self.cutoff
    }

    /// Input samples needed on each side of a read position at `step`.
    pub fn reach(&self, step: f64) -> usize {
        (self.half as f64 * step.max(1.0)).ceil() as usize + 1
    }

    /// Kernel value at (unscaled) distance `u`.
    #[inline]
    fn eval(&self, u: f32) -> f32 {
        let x = u.abs() * self.res;
        let i = x as usize;
        if i + 1 >= self.table.len() {
            return 0.0;
        }
        let f = x - i as f32;
        let a = self.table[i];
        a + (self.table[i + 1] - a) * f
    }

    /// Band-limited value of `data` at fractional index `pos` for a read speed of `step`
    /// input samples per output sample (samples outside `data` are zero). `step <= 1` uses the
    /// kernel as is; `step > 1` widens it for anti-aliasing.
    #[inline]
    pub fn read(&self, data: &[f32], pos: f64, step: f64) -> f32 {
        if !pos.is_finite() {
            return 0.0;
        }
        let scale = if step > 1.0 { 1.0 / step } else { 1.0 };
        let reach = self.reach(step) as i64;
        let base = pos.floor() as i64;
        let frac = pos - base as f64;
        let lo = (base - reach + 1).max(0);
        let hi = (base + reach).min(data.len() as i64 - 1);
        let mut acc = 0.0f32;
        let sc = scale as f32;
        let mut j = lo;
        while j <= hi {
            let d = ((j - base) as f64 - frac) as f32;
            acc += data[j as usize] * self.eval(d * sc);
            j += 1;
        }
        acc * sc
    }
}

/// Streaming windowed-sinc resampler.
///
/// Output sample `n` is the input interpolated at input time `t_n` with
/// `t_0 = 0` and `t_{n+1} = t_n + step` (the step passed to the call that produced sample `n`),
/// so output and input are time aligned (no delay) but each output needs
/// [`lookahead`](Self::lookahead) input samples beyond `t_n`. Feed zeros at the end of a stream
/// to flush the tail.
#[derive(Clone, Debug)]
pub struct SincResampler {
    kernel: SincKernel,
    max_step: f64,
    reach: usize,
    buf: Vec<f32>,
    filled: usize,
    pos: f64,
}

/// Input samples copied per refill of the internal buffer.
const CHUNK: usize = 1024;

impl SincResampler {
    /// Creates a resampler accepting steps up to `max_step` (input samples per output sample;
    /// e.g. 4.0 allows downsampling by 4). Allocates.
    pub fn new(quality: SincQuality, max_step: f64) -> Self {
        let kernel = SincKernel::new(quality);
        let max_step = if max_step.is_finite() {
            max_step.clamp(1.0, 64.0)
        } else {
            1.0
        };
        let reach = kernel.reach(max_step);
        let mut r = Self {
            kernel,
            max_step,
            reach,
            buf: vec![0.0; 2 * reach + CHUNK + 2],
            filled: 0,
            pos: 0.0,
        };
        r.reset();
        r
    }

    /// The kernel in use.
    pub fn kernel(&self) -> &SincKernel {
        &self.kernel
    }

    /// Largest accepted step.
    pub fn max_step(&self) -> f64 {
        self.max_step
    }

    /// Input samples needed beyond the current read time at `step` before an output can be made.
    pub fn lookahead(&self, step: f64) -> usize {
        self.kernel.reach(step.clamp(1.0 / 1024.0, self.max_step))
    }

    /// Clears the history (silence before time 0).
    pub fn reset(&mut self) {
        self.buf.fill(0.0);
        self.filled = self.reach;
        self.pos = self.reach as f64;
    }

    /// Consumes input and produces output at `step` input samples per output sample (clamped
    /// to `[1/1024, max_step]`). Stops when `output` is full or `input` is exhausted; returns
    /// `(consumed, produced)`. Unconsumed input must be passed again on the next call.
    pub fn process(&mut self, input: &[f32], output: &mut [f32], step: f64) -> (usize, usize) {
        let step = if step.is_finite() {
            step.clamp(1.0 / 1024.0, self.max_step)
        } else {
            1.0
        };
        let need = self.kernel.reach(step);
        let (mut consumed, mut produced) = (0, 0);
        loop {
            while produced < output.len() {
                let base = self.pos.floor() as usize;
                if base + need >= self.filled {
                    break;
                }
                output[produced] = self.kernel.read(&self.buf[..self.filled], self.pos, step);
                produced += 1;
                self.pos += step;
            }
            if produced == output.len() || consumed == input.len() {
                break;
            }
            // Drop history older than the widest kernel reach, then refill.
            let keep_from = (self.pos.floor() as usize).saturating_sub(self.reach);
            if keep_from > 0 {
                let keep_from = keep_from.min(self.filled);
                self.buf.copy_within(keep_from..self.filled, 0);
                self.filled -= keep_from;
                self.pos -= keep_from as f64;
            }
            let room = self.buf.len() - self.filled;
            let n = room.min(input.len() - consumed);
            if n == 0 {
                break;
            }
            self.buf[self.filled..self.filled + n].copy_from_slice(&input[consumed..consumed + n]);
            self.filled += n;
            consumed += n;
        }
        (consumed, produced)
    }
}

/// Offline conversion of `input` from `from_rate` to `to_rate` (any positive rates); output
/// length `ceil(len * to / from)`, time aligned with the input. Allocates.
pub fn resample(input: &[f32], from_rate: f64, to_rate: f64, quality: SincQuality) -> Vec<f32> {
    if input.is_empty() || from_rate <= 0.0 || to_rate <= 0.0 {
        return Vec::new();
    }
    let step = from_rate / to_rate;
    let kernel = SincKernel::new(quality);
    let n = (input.len() as f64 / step).ceil() as usize;
    (0..n)
        .map(|i| kernel.read(input, i as f64 * step, step))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::f64::consts::PI;

    fn tone(n: usize, f: f64, sr: f64) -> Vec<f32> {
        (0..n)
            .map(|t| (2.0 * PI * f * t as f64 / sr).sin() as f32)
            .collect()
    }

    fn rms(x: &[f32]) -> f64 {
        (x.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / x.len() as f64).sqrt()
    }

    #[test]
    fn upsampling_reproduces_a_sine() {
        let x = tone(8000, 1000.0, 44100.0);
        let y = resample(&x, 44100.0, 48000.0, SincQuality::HIGH);
        assert_eq!(y.len(), (8000.0f64 * 48000.0 / 44100.0).ceil() as usize);
        let mut err = 0.0f64;
        for (n, v) in y.iter().enumerate().take(y.len() - 200).skip(200) {
            let want = (2.0 * PI * 1000.0 * n as f64 / 48000.0).sin();
            err = err.max((f64::from(*v) - want).abs());
        }
        assert!(err < 3e-4, "{err}");
    }

    #[test]
    fn downsampling_rejects_aliases() {
        // 16.8 kHz at 48 kHz, down by 2: above the new 12 kHz Nyquist, must vanish.
        let x = tone(16000, 16800.0, 48000.0);
        let y = resample(&x, 48000.0, 24000.0, SincQuality::HIGH);
        let level = rms(&y[200..y.len() - 200]) * 2f64.sqrt();
        assert!(20.0 * level.log10() < -70.0, "{} dB", 20.0 * level.log10());
        // An in-band tone passes at unity.
        let x = tone(16000, 3000.0, 48000.0);
        let y = resample(&x, 48000.0, 24000.0, SincQuality::HIGH);
        let level = rms(&y[200..y.len() - 200]) * 2f64.sqrt();
        assert!((level - 1.0).abs() < 1e-3, "{level}");
    }

    #[test]
    fn passband_is_flat_at_unity_ratio() {
        for q in [SincQuality::MEDIUM, SincQuality::HIGH, SincQuality::MAX] {
            let x = tone(6000, 5000.0, 48000.0);
            let y = resample(&x, 48000.0, 48000.0, q);
            let level = rms(&y[300..5700]) / rms(&x[300..5700]);
            assert!((level - 1.0).abs() < 1e-3, "{q:?}: {level}");
        }
    }

    #[test]
    fn streaming_is_chunk_invariant_and_matches_read() {
        let x = tone(5000, 2345.0, 48000.0);
        let step = 1.37;
        let kernel = SincKernel::new(SincQuality::MEDIUM);
        let mut reference = Vec::new();
        let mut t = 0.0;
        while t + (kernel.reach(step) as f64) < 5000.0 {
            reference.push(kernel.read(&x, t, step));
            t += step;
        }
        for (in_chunk, out_chunk) in [(1usize, 1usize), (7, 64), (512, 3), (5000, 4096)] {
            let mut r = SincResampler::new(SincQuality::MEDIUM, 2.0);
            let mut y = Vec::new();
            let mut fed = 0;
            let mut out = vec![0.0f32; out_chunk];
            loop {
                let end = (fed + in_chunk).min(x.len());
                let (c, p) = r.process(&x[fed..end], &mut out, step);
                fed += c;
                y.extend_from_slice(&out[..p]);
                if c == 0 && p == 0 {
                    break;
                }
            }
            assert_eq!(fed, x.len());
            assert!(y.len() >= reference.len(), "{in_chunk}/{out_chunk}");
            for (a, b) in y.iter().zip(&reference) {
                assert!((a - b).abs() < 1e-6, "{in_chunk}/{out_chunk}: {a} vs {b}");
            }
        }
    }

    #[test]
    fn varispeed_and_edge_cases() {
        let mut r = SincResampler::new(SincQuality::FAST, 4.0);
        let x = tone(4096, 440.0, 48000.0);
        let mut out = vec![0.0f32; 256];
        let mut fed = 0;
        for step in [0.5, 1.0, 3.9, 100.0, f64::NAN, -1.0] {
            let (c, _) = r.process(&x[fed..], &mut out, step);
            fed += c;
            assert!(out.iter().all(|v| v.is_finite()));
        }
        assert!(r.lookahead(4.0) > r.lookahead(1.0));
        assert!(resample(&[], 1.0, 2.0, SincQuality::FAST).is_empty());
        let k = SincKernel::new(SincQuality::FAST);
        assert_eq!(k.read(&x, f64::NAN, 1.0), 0.0);
        assert_eq!(k.read(&x, -1e6, 1.0), 0.0);
    }
}
