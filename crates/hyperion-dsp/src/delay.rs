//! General-purpose mono fractional delay line.
//!
//! [`FractionalDelay`] is a power-of-two circular buffer with read-only (`&self`) fractional taps,
//! so any number of taps can read the same line. Delays are measured in samples from the newest
//! written sample (`0.0` = the sample just pushed), which makes [`FractionalDelay::process`]
//! (push, then read) a zero-latency through path at delay 0.
//!
//! Interpolation ([`DelayInterp`]):
//! * `Nearest`: rounds the delay (no filtering, for integer delays and tests).
//! * `Linear`: 2-point; cheap, low-pass at fractional delays (−3.9 dB at fs/4 for f = 0.5).
//! * `Lagrange3`: 3rd-order Lagrange on 4 points (exact for cubic polynomials).
//! * `Hermite`: 4-point Hermite / Catmull-Rom form (same as [`crate::modulation::HermiteDelay`]).
//!
//! [`ThiranTap`] is a first-order Thiran all-pass reader: flat magnitude at every fractional delay,
//! at the cost of one sample of state per tap (one tap object per reader).
//!
//! Allocation happens only in [`FractionalDelay::prepare`]; every read/write is allocation free.

/// Fractional read interpolation of a [`FractionalDelay`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DelayInterp {
    /// Rounds to the nearest integer delay.
    Nearest,
    /// Two-point linear interpolation.
    #[default]
    Linear,
    /// Third-order Lagrange (4 points).
    Lagrange3,
    /// Four-point Hermite (Catmull-Rom form).
    Hermite,
}

impl DelayInterp {
    /// Smallest delay the mode reads without degrading (4-point modes need one newer sample).
    pub fn min_delay(self) -> f32 {
        match self {
            Self::Nearest | Self::Linear => 0.0,
            Self::Lagrange3 | Self::Hermite => 1.0,
        }
    }
}

/// Mono circular delay line with fractional reads.
#[derive(Clone, Debug, Default)]
pub struct FractionalDelay {
    buf: Vec<f32>,
    mask: usize,
    /// Index of the newest sample.
    newest: usize,
}

impl FractionalDelay {
    /// Creates an unprepared (silent) line.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a line prepared for `max_delay` samples.
    pub fn with_max_delay(max_delay: usize) -> Self {
        let mut d = Self::new();
        d.prepare(max_delay);
        d
    }

    /// Allocates the buffer for delays up to `max_delay` samples (including interpolation
    /// neighbours) and clears it. Not real-time safe.
    pub fn prepare(&mut self, max_delay: usize) {
        let size = (max_delay + 4).next_power_of_two();
        self.buf = vec![0.0; size];
        self.mask = size - 1;
        self.newest = 0;
    }

    /// `true` once [`prepare`](Self::prepare) has been called.
    pub fn is_prepared(&self) -> bool {
        !self.buf.is_empty()
    }

    /// Largest delay (samples) every interpolation mode can read.
    pub fn max_delay(&self) -> f32 {
        if self.buf.is_empty() {
            0.0
        } else {
            (self.buf.len() - 3) as f32
        }
    }

    /// Clears the contents (keeps the allocation).
    pub fn clear(&mut self) {
        self.buf.fill(0.0);
        self.newest = 0;
    }

    /// Writes one sample (becomes delay 0).
    #[inline]
    pub fn push(&mut self, x: f32) {
        if self.buf.is_empty() {
            return;
        }
        self.newest = (self.newest + 1) & self.mask;
        self.buf[self.newest] = x;
    }

    /// Sample written `n` pushes ago (`0` = newest); wraps modulo the buffer size.
    #[inline]
    pub fn tap(&self, n: usize) -> f32 {
        if self.buf.is_empty() {
            return 0.0;
        }
        self.buf[self.newest.wrapping_sub(n) & self.mask]
    }

    /// Reads `delay` samples back (clamped to `[0, max_delay]`) with `interp`. Four-point modes
    /// below a delay of 1 reuse the newest sample as the missing newer neighbour.
    #[inline]
    pub fn read(&self, delay: f32, interp: DelayInterp) -> f32 {
        if self.buf.is_empty() {
            return 0.0;
        }
        let d = if delay.is_finite() {
            delay.clamp(0.0, self.max_delay())
        } else {
            0.0
        };
        match interp {
            DelayInterp::Nearest => self.tap(d.round() as usize),
            DelayInterp::Linear => {
                let m = d.floor();
                let f = d - m;
                let m = m as usize;
                let a = self.tap(m);
                let b = self.tap(m + 1);
                a + (b - a) * f
            }
            DelayInterp::Lagrange3 | DelayInterp::Hermite => {
                let m = d.floor();
                let f = d - m;
                let m = m as usize;
                let xm1 = if m == 0 { self.tap(0) } else { self.tap(m - 1) };
                let x0 = self.tap(m);
                let x1 = self.tap(m + 1);
                let x2 = self.tap(m + 2);
                if interp == DelayInterp::Lagrange3 {
                    lagrange3(xm1, x0, x1, x2, f)
                } else {
                    hermite(xm1, x0, x1, x2, f)
                }
            }
        }
    }

    /// Pushes `x`, then reads at `delay` (delay 0 returns `x`).
    #[inline]
    pub fn process(&mut self, x: f32, delay: f32, interp: DelayInterp) -> f32 {
        self.push(x);
        self.read(delay, interp)
    }

    /// In-place block with a constant delay.
    pub fn process_block(&mut self, io: &mut [f32], delay: f32, interp: DelayInterp) {
        for s in io {
            *s = self.process(*s, delay, interp);
        }
    }

    /// Block with a per-sample delay (`delays`), e.g. chorus / flanger / Doppler modulation.
    /// Processes the shortest of the three slices.
    pub fn process_modulated(
        &mut self,
        input: &[f32],
        delays: &[f32],
        output: &mut [f32],
        interp: DelayInterp,
    ) {
        for ((x, d), y) in input.iter().zip(delays).zip(output.iter_mut()) {
            *y = self.process(*x, *d, interp);
        }
    }
}

/// Third-order Lagrange through points at t = -1, 0, 1, 2, evaluated at `t = f` (`0 <= f < 1`).
#[inline]
pub fn lagrange3(xm1: f32, x0: f32, x1: f32, x2: f32, f: f32) -> f32 {
    let fp1 = f + 1.0;
    let fm1 = f - 1.0;
    let fm2 = f - 2.0;
    let cm1 = -f * fm1 * fm2 * (1.0 / 6.0);
    let c0 = fp1 * fm1 * fm2 * 0.5;
    let c1 = -fp1 * f * fm2 * 0.5;
    let c2 = fp1 * f * fm1 * (1.0 / 6.0);
    cm1 * xm1 + c0 * x0 + c1 * x1 + c2 * x2
}

/// Four-point Hermite (Catmull-Rom form) through t = -1, 0, 1, 2, evaluated at `t = f`.
#[inline]
pub fn hermite(xm1: f32, x0: f32, x1: f32, x2: f32, f: f32) -> f32 {
    let c1 = 0.5 * (x1 - xm1);
    let c2 = xm1 - 2.5 * x0 + 2.0 * x1 - 0.5 * x2;
    let c3 = 0.5 * (x2 - xm1) + 1.5 * (x0 - x1);
    ((c3 * f + c2) * f + c1) * f + x0
}

/// First-order Thiran all-pass reader of a [`FractionalDelay`]: unity magnitude at all
/// frequencies, phase delay equal to the requested delay at DC. The section is the first-order
/// Thiran all-pass (J.-P. Thiran, "Recursive digital filters with maximally flat group delay",
/// IEEE Trans. Circuit Theory 18(6), 1971; its use as a fractional delay is described in Laakso,
/// Valimaki, Karjalainen and Laine, "Splitting the Unit Delay", IEEE Signal Processing Magazine
/// 13(1), 1996): coefficient `a = (1 - d) / (1 + d)` for a fractional delay `d`, one-sample
/// output state, and the usual conditioning step of keeping `d` away from the unstable region
/// by borrowing a whole sample. Keeps one sample of output
/// state, so use one tap per reader and call [`read`](Self::read) once per pushed sample.
/// Best for slowly varying delays (fast modulation causes transients); minimum delay 0.5.
#[derive(Clone, Copy, Debug, Default)]
pub struct ThiranTap {
    y1: f32,
}

impl ThiranTap {
    /// Creates a cleared tap.
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears the state.
    pub fn reset(&mut self) {
        self.y1 = 0.0;
    }

    /// Reads `delay` samples back (clamped to `[0.5, max_delay - 1]`).
    #[inline]
    pub fn read(&mut self, line: &FractionalDelay, delay: f32) -> f32 {
        if !line.is_prepared() {
            return 0.0;
        }
        let d = if delay.is_finite() { delay } else { 0.5 };
        let d = d.clamp(0.5, (line.max_delay() - 1.0).max(0.5));
        // Keep the fractional part in [0.5, 1.5): the first-order Thiran section is well
        // conditioned there (pole radius <= 1/5).
        let mut m = d.floor();
        let mut frac = d - m;
        if frac < 0.5 {
            m -= 1.0;
            frac += 1.0;
        }
        let m = m as usize;
        let a = (1.0 - frac) / (1.0 + frac);
        let y = a * line.tap(m) + line.tap(m + 1) - a * self.y1;
        self.y1 = y;
        y
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::f64::consts::PI;

    fn sine(w: f64) -> impl Fn(f64) -> f32 {
        move |t: f64| (w * t).sin() as f32
    }

    #[test]
    fn integer_delays_are_exact_in_every_mode() {
        for interp in [
            DelayInterp::Nearest,
            DelayInterp::Linear,
            DelayInterp::Lagrange3,
            DelayInterp::Hermite,
        ] {
            let mut d = FractionalDelay::with_max_delay(64);
            let mut out = Vec::new();
            for n in 0..100 {
                out.push(d.process(if n == 0 { 1.0 } else { 0.0 }, 17.0, interp));
            }
            for (n, y) in out.iter().enumerate() {
                let want = if n == 17 { 1.0 } else { 0.0 };
                assert_eq!(*y, want, "{interp:?} n={n}");
            }
        }
    }

    #[test]
    fn delay_zero_is_a_through_path() {
        let mut d = FractionalDelay::with_max_delay(8);
        for interp in [DelayInterp::Linear, DelayInterp::Nearest] {
            for k in 0..10 {
                let x = k as f32 * 0.1;
                assert_eq!(d.process(x, 0.0, interp), x);
            }
        }
    }

    #[test]
    fn lagrange_is_exact_for_cubics() {
        let p = |t: f32| 0.3 - 0.2 * t + 0.05 * t * t - 0.004 * t * t * t;
        let mut d = FractionalDelay::with_max_delay(32);
        for n in 0..40 {
            d.push(p(n as f32));
        }
        // newest = n 39 at delay 0; value at delay D is p(39 - D)
        for &dl in &[1.25f32, 3.5, 7.9, 12.01] {
            let got = d.read(dl, DelayInterp::Lagrange3);
            let want = p(39.0 - dl);
            assert!(
                (got - want).abs() < 2e-3 * want.abs().max(1.0),
                "{dl}: {got} vs {want}"
            );
        }
    }

    #[test]
    fn fractional_sine_delay_accuracy() {
        let w = 2.0 * PI * 1000.0 / 48000.0;
        let s = sine(w);
        let delay = 10.37f32;
        for (interp, tol) in [
            (DelayInterp::Linear, 3e-3),
            (DelayInterp::Lagrange3, 2e-5),
            (DelayInterp::Hermite, 1e-3),
        ] {
            let mut d = FractionalDelay::with_max_delay(64);
            let mut err = 0.0f64;
            for n in 0..2000 {
                let y = d.process(s(n as f64), delay, interp);
                if n > 100 {
                    let want = s(n as f64 - f64::from(delay));
                    err = err.max(f64::from((y - want).abs()));
                }
            }
            assert!(err < tol, "{interp:?}: {err}");
        }
    }

    #[test]
    fn thiran_is_allpass_with_correct_phase_delay() {
        let delay = 5.3f32;
        for &(freq, tol) in &[(200.0f64, 0.01f64), (6000.0, 0.15)] {
            let w = 2.0 * PI * freq / 48000.0;
            let mut d = FractionalDelay::with_max_delay(32);
            let mut tap = ThiranTap::new();
            let (mut power, mut err) = (0.0f64, 0.0f64);
            for n in 0..8000 {
                d.push((w * n as f64).sin() as f32);
                let y = tap.read(&d, delay);
                if n >= 3200 {
                    power += f64::from(y) * f64::from(y);
                    let want = (w * (n as f64 - f64::from(delay))).sin();
                    err = err.max((f64::from(y) - want).abs());
                }
            }
            // 4800 samples = whole periods of both tones; RMS (sample peaks miss the crest).
            let magnitude = (2.0 * power / 4800.0).sqrt();
            assert!(
                (magnitude - 1.0).abs() < 2e-3,
                "{freq}: magnitude {magnitude}"
            );
            // phase error grows with frequency (first-order Thiran is maximally flat at DC)
            assert!(err < tol, "{freq}: {err}");
        }
    }

    #[test]
    fn modulated_block_matches_per_sample() {
        let x: Vec<f32> = (0..256)
            .map(|n| ((n * 37 % 101) as f32 - 50.0) / 50.0)
            .collect();
        let delays: Vec<f32> = (0..256)
            .map(|n| 8.0 + 3.0 * (n as f32 * 0.05).sin())
            .collect();
        let mut a = FractionalDelay::with_max_delay(32);
        let mut b = a.clone();
        let mut out = vec![0.0; 256];
        a.process_modulated(&x, &delays, &mut out, DelayInterp::Hermite);
        for n in 0..256 {
            assert_eq!(out[n], b.process(x[n], delays[n], DelayInterp::Hermite));
        }
    }

    #[test]
    fn unprepared_and_out_of_range_are_safe() {
        let mut d = FractionalDelay::new();
        assert_eq!(d.process(1.0, 3.0, DelayInterp::Lagrange3), 0.0);
        d.prepare(10);
        assert!(d.max_delay() >= 10.0);
        let _ = d.read(1e9, DelayInterp::Hermite);
        let _ = d.read(f32::NAN, DelayInterp::Linear);
        let _ = d.read(-5.0, DelayInterp::Lagrange3);
        let mut t = ThiranTap::new();
        assert!(t.read(&d, f32::INFINITY).is_finite());
        d.clear();
        assert_eq!(d.tap(0), 0.0);
    }
}
