//! Time-domain repair: autocorrelation LPC, least-squares AR gap interpolation and click
//! detection / repair (1.x, De-click / De-crackle / Mouth De-click).
//!
//! The gap interpolation follows Janssen et al.: with an AR model `a` estimated around the gap,
//! the missing samples minimise the prediction error `Σ_t (Σ_k a_k x_{t-k})²` over every row
//! touching the gap; the normal equations are banded symmetric positive definite (bandwidth
//! `p`), solved with a banded Cholesky.
//!
//! The click detector looks for additive outliers (Godsill and Rayner, *Digital Audio
//! Restoration*): the model comes from the samples that are not clicks, the scale of its
//! error from the median of the sound right next to the event, and an event is rebuilt only
//! when the sound carries on after it as if it had not been there. A click that rings down has
//! no such end; `split` tells it from the sound by how likely each explanation is.

mod banded;
pub(super) mod fill;
mod split;

use core::ops::Range;

use fearless_simd::{Simd, dispatch, f64x8, prelude::*};

use crate::biquad::{Biquad, BiquadCoeffs, BiquadShape};
use crate::ops;

use super::threads::on_threads;
use super::{Job, SpectralError};
use banded::Banded;

/// Autocorrelation LPC (Levinson-Durbin) of order `order` (clamped to `1..n-1`): returns
/// `a[0..=order]` with `a[0] = 1`, so the prediction error is `e_t = Σ a_k x_{t-k}`. The
/// recursion stops early when the error power vanishes (higher coefficients stay 0).
pub fn compute_lpc(x: &[f32], order: usize) -> Vec<f64> {
    let n = x.len();
    let order = order.min(n.saturating_sub(1)).max(1);
    let mut r = vec![0.0f64; order + 1];
    for (lag, r) in r.iter_mut().enumerate() {
        *r = (lag..n)
            .map(|i| f64::from(x[i]) * f64::from(x[i - lag]))
            .sum();
    }
    r[0] = r[0] * (1.0 + 1e-9) + 1e-12;
    let mut a = vec![0.0f64; order + 1];
    a[0] = 1.0;
    let mut err = r[0];
    for i in 1..=order {
        let mut acc = r[i];
        for j in 1..i {
            acc += a[j] * r[i - j];
        }
        let k = -acc / err.max(1e-18);
        let prev = a.clone();
        for j in 1..i {
            a[j] = prev[j] + k * prev[i - j];
        }
        a[i] = k;
        err *= 1.0 - k * k;
        if err <= 1e-18 {
            break;
        }
    }
    a
}

/// Fills a long gap `x[gap_start .. gap_start + gap_len]` from both sides: an AR model of
/// order `order` (clamped to a quarter of each side's context) learned on up to `context`
/// samples before the gap predicts forward, a second one learned on the time-reversed audio
/// after the gap predicts backward, and a raised-cosine crossfade joins the two across the
/// gap. Burg's method gives a stable predictor without windowing the context, so tones keep
/// their pitch and decay across the gap and neither prediction grows. What cannot be
/// predicted (breath, hiss, cymbals) dies away in a prediction; noise shaped by the same
/// models and by the sound right beside the gap (a fixed seed, so a render repeats exactly)
/// fills in the level that is missing between the levels of the two edges, and no more than
/// the models' own noise.
/// Results are clamped to `±4`; non-finite values become 0. Returns `false` (and leaves `x`
/// alone) when a side has fewer than 32 samples.
pub fn ar_extrapolate_fill(
    x: &mut [f32],
    gap_start: usize,
    gap_len: usize,
    order: usize,
    context: usize,
) -> bool {
    let n = x.len();
    let gap_end = (gap_start + gap_len).min(n);
    if gap_start >= gap_end {
        return true;
    }
    let m = gap_end - gap_start;
    let before = &x[gap_start.saturating_sub(context)..gap_start];
    let after = &x[gap_end..(gap_end + context).min(n)];
    let order = order.min(before.len() / 4).min(after.len() / 4);
    if order < 8 {
        return false;
    }
    let before: Vec<f64> = before.iter().map(|&v| f64::from(v)).collect();
    let after: Vec<f64> = after.iter().rev().map(|&v| f64::from(v)).collect();
    let forward = Continuation::new(&before, order, m, 0x2f6e_2b1d);
    let backward = Continuation::new(&after, order, m, 0x51ed_270b);
    let mut tones = vec![0.0f64; m];
    let mut noise = vec![0.0f64; m];
    for i in 0..m {
        let w = 0.5 - 0.5 * (core::f64::consts::PI * (i as f64 + 1.0) / (m as f64 + 1.0)).cos();
        let j = m - 1 - i;
        tones[i] = (1.0 - w) * forward.tones[i] + w * backward.tones[j];
        // Two unrelated noises add in power.
        let power = ((1.0 - w) * (1.0 - w) + w * w).sqrt();
        noise[i] = ((1.0 - w) * forward.noise[i] + w * backward.noise[j]) / power;
    }
    let gains = missing_level(&tones, &noise, forward.level, backward.level);
    for (i, ((s, t), v)) in x[gap_start..gap_end]
        .iter_mut()
        .zip(&tones)
        .zip(&noise)
        .enumerate()
    {
        let y = t + v * interpolate_blocks(&gains, i, m);
        *s = if y.is_finite() {
            y.clamp(-4.0, 4.0) as f32
        } else {
            0.0
        };
    }
    true
}

/// One side's view of a gap: the prediction, noise with the side's spectrum, and the level
/// (RMS) of the audio next to the gap.
struct Continuation {
    tones: Vec<f64>,
    noise: Vec<f64>,
    level: f64,
}

impl Continuation {
    /// Continues `history` by `m` samples with a Burg model of order `order`.
    fn new(history: &[f64], order: usize, m: usize, seed: u32) -> Self {
        /// Audio next to the gap whose level counts (50 ms at 48 kHz).
        const NEAR: usize = 2400;
        /// Order of the envelope the noise is matched to.
        const ENVELOPE: usize = 32;
        let (ar, error) = burg(history, order);
        let p = ar.order();
        let near = |v: &[f64]| rms(&v[v.len().saturating_sub(NEAR)..]);
        let mut tones = history[history.len() - p..].to_vec();
        let mut noise = vec![0.0f64; p];
        tones.reserve(m);
        noise.reserve(m);
        let mut random = crate::random::XorShift32::new(seed);
        // Uniform numbers of unit variance; the model's filter makes them bell-shaped.
        let deviation = near(&error[..]) * 3.0f64.sqrt();
        for t in 0..m {
            let y = -dot(&ar.rev[..p], &tones[t..t + p]);
            tones.push(y);
            let drive = deviation * f64::from(random.next_bipolar());
            let v = drive - dot(&ar.rev[..p], &noise[t..t + p]);
            noise.push(v);
        }
        // The model hears all of the history: an "s" a moment earlier would make the noise
        // beside a vowel hiss. A stretch of its noise shows by how much the envelope differs
        // from the sound next to the gap.
        let beside = &history[history.len().saturating_sub(NEAR)..];
        let mut sample = vec![0.0f64; p];
        for t in 0..4 * p + beside.len() {
            let drive = deviation * f64::from(random.next_bipolar());
            let v = drive - dot(&ar.rev[..p], &sample[t..t + p]);
            sample.push(v);
        }
        let sample = sample.split_off(sample.len() - beside.len());
        let mut noise = noise.split_off(p);
        match_envelope(&mut noise, &sample, beside, ENVELOPE);
        Self {
            tones: tones.split_off(p),
            noise,
            level: near(history),
        }
    }
}

/// Filters `noise`, which has the spectral envelope of `from`, to the envelope of `to` (two
/// models of order `order`: the inverse of one, then the other).
fn match_envelope(noise: &mut [f64], from: &[f64], to: &[f64], order: usize) {
    let model = |x: &[f64]| {
        let n = x.len() as f64;
        let windowed: Vec<f64> = x
            .iter()
            .enumerate()
            .map(|(i, v)| v * (0.5 - 0.5 * (core::f64::consts::TAU * (i as f64 + 0.5) / n).cos()))
            .collect();
        let (ar, error) = burg(&windowed, order.min(x.len() / 4));
        (ar, rms(&error))
    };
    let ((from, from_error), (to, to_error)) = (model(from), model(to));
    let p = from.order();
    let gain = to_error / (from_error + 1e-30);
    let mut padded = vec![0.0f64; p];
    padded.extend_from_slice(noise);
    let mut out = vec![0.0f64; p];
    out.reserve(noise.len());
    for (t, v) in noise.iter_mut().enumerate() {
        let white = dot(&from.rev, &padded[t..=t + p]);
        let y = gain * white - dot(&to.rev[..p], &out[t..t + p]);
        out.push(y);
        *v = y;
    }
}

/// Gains (one per block of about 20 ms at 48 kHz) that bring `tones` up to the level between
/// `left` and `right` (a straight line in dB) with `noise`; at most 1. A prediction that is
/// nearly as loud as that is tonal and gets little noise.
fn missing_level(tones: &[f64], noise: &[f64], left: f64, right: f64) -> Vec<f64> {
    const BLOCK: usize = 960;
    /// Share of the level that must be missing for the noise to come in whole.
    const WHOLE: f64 = 0.5;
    let m = tones.len();
    let blocks = ((m + BLOCK / 2) / BLOCK).max(1);
    let (left, right) = ((left + 1e-9).ln(), (right + 1e-9).ln());
    (0..blocks)
        .map(|b| {
            let (from, to) = (b * m / blocks, (b + 1) * m / blocks);
            let at = (b as f64 + 0.5) / blocks as f64;
            let level = ((1.0 - at) * left + at * right).exp();
            let (have, add) = (rms(&tones[from..to]), rms(&noise[from..to]));
            let missing = (level * level - have * have).max(0.0).sqrt();
            let tonal = ((1.0 - have / (level + 1e-15)) / WHOLE).clamp(0.0, 1.0);
            (missing / (add + 1e-15)).min(1.0) * tonal
        })
        .collect()
}

/// The value at sample `i` of `m` of block values spread evenly over the `m` samples.
fn interpolate_blocks(blocks: &[f64], i: usize, m: usize) -> f64 {
    let last = blocks.len() - 1;
    let pos = ((i as f64 + 0.5) * blocks.len() as f64 / m as f64 - 0.5).clamp(0.0, last as f64);
    let k = (pos as usize).min(last);
    let frac = pos - k as f64;
    blocks[k] * (1.0 - frac) + blocks[(k + 1).min(last)] * frac
}

fn rms(v: &[f64]) -> f64 {
    (dot(v, v) / v.len().max(1) as f64).sqrt()
}

/// Inner product of two slices of equal length, in four lanes (the compiler vectorises it).
#[inline(always)]
fn dot(a: &[f64], b: &[f64]) -> f64 {
    debug_assert_eq!(a.len(), b.len());
    let (qa, qb) = (a.chunks_exact(4), b.chunks_exact(4));
    let mut sum: f64 = qa
        .remainder()
        .iter()
        .zip(qb.remainder())
        .map(|(x, y)| x * y)
        .sum();
    let mut lanes = [0.0f64; 4];
    for (x, y) in qa.zip(qb) {
        for ((l, x), y) in lanes.iter_mut().zip(x).zip(y) {
            *l += x * y;
        }
    }
    for l in lanes {
        sum += l;
    }
    sum
}

/// `out[i] = Σ taps[k] x[i + k]`. An output has the same bits wherever it lies in `out`.
fn slide(taps: &[f64], x: &[f64], out: &mut [f64]) {
    dispatch!(ops::level(), simd => slide_in(simd, taps, x, out));
}

#[inline(always)]
fn slide_in<S: Simd>(simd: S, taps: &[f64], x: &[f64], out: &mut [f64]) {
    let n = out.len();
    let mut at = 0;
    while n - at >= 16 {
        slide_group::<S, 2>(simd, taps, &x[at..], &mut out[at..at + 16]);
        at += 16;
    }
    // The last few together with some before them.
    while at < n && n >= 8 {
        let from = at.min(n - 8);
        slide_group::<S, 1>(simd, taps, &x[from..], &mut out[from..from + 8]);
        at = from + 8;
    }
    for (i, out) in out.iter_mut().enumerate().skip(at) {
        *out = taps
            .iter()
            .zip(&x[i..])
            .fold(0.0, |sum, (tap, x)| sum + tap * x);
    }
}

/// `8 N` outputs of [`slide`] at once.
#[inline(always)]
fn slide_group<S: Simd, const N: usize>(simd: S, taps: &[f64], x: &[f64], out: &mut [f64]) {
    let mut sums = [f64x8::splat(simd, 0.0); N];
    for (tap, x) in taps.iter().zip(x.windows(8 * N)) {
        let tap = f64x8::splat(simd, *tap);
        for (sum, x) in sums.iter_mut().zip(x.chunks_exact(8)) {
            *sum += tap * f64x8::from_slice(simd, x);
        }
    }
    for (sum, out) in sums.iter().zip(out.chunks_exact_mut(8)) {
        sum.store_slice(out);
    }
}

/// An autoregressive model: the prediction error is `e_t = Σ a_k x_{t-k}` with `a_0 = 1`.
#[derive(Debug, Clone)]
struct ArModel {
    /// `a_0 ..= a_p`.
    fwd: Vec<f64>,
    /// `a_p ..= a_0`, for inner products with audio in time order.
    rev: Vec<f64>,
}

impl ArModel {
    fn new(fwd: Vec<f64>) -> Self {
        let rev = fwd.iter().rev().copied().collect();
        Self { fwd, rev }
    }

    fn order(&self) -> usize {
        self.fwd.len() - 1
    }

    /// The error of predicting `x[lo..hi]` from the past; 0 where `x` does not reach.
    fn error(&self, x: &[f64], lo: usize, hi: usize) -> Vec<f64> {
        let p = self.order();
        let mut e = vec![0.0; hi.saturating_sub(lo)];
        let (from, to) = (lo.max(p), hi.min(x.len()));
        if from < to {
            slide(&self.rev, &x[from - p..to], &mut e[from - lo..to - lo]);
        }
        e
    }

    /// The error of predicting `x[lo..hi]` from the future.
    fn backward_error(&self, x: &[f64], lo: usize, hi: usize) -> Vec<f64> {
        let p = self.order();
        let mut e = vec![0.0; hi.saturating_sub(lo)];
        let to = hi.min(x.len().saturating_sub(p));
        if lo < to {
            slide(&self.fwd, &x[lo..to + p], &mut e[..to - lo]);
        }
        e
    }

    /// A click at `t` adds the model's own coefficients to `e_t ..= e_{t+p}`: this is the
    /// match with that pattern (the error of predicting a sample from both sides), scaled to
    /// the deviation of `error`. `p` values shorter than `error`.
    fn matched(&self, error: &[f64]) -> Vec<f64> {
        let scale = dot(&self.fwd, &self.fwd).sqrt();
        let mut v = vec![0.0; error.len().saturating_sub(self.order())];
        slide(&self.fwd, error, &mut v);
        for v in &mut v {
            *v /= scale;
        }
        v
    }
}

/// Burg's method: the model of order `order` and its forward error over the samples
/// `order..`.
fn burg(x: &[f64], order: usize) -> (ArModel, Vec<f64>) {
    let n = x.len();
    let mut fwd = x.to_vec();
    let mut back = x.to_vec();
    let mut a = vec![0.0f64; order + 1];
    a[0] = 1.0;
    for i in 1..=order {
        let (f, b) = (&mut fwd[i..], &mut back[i - 1..n]);
        let last = f.len();
        let power = dot(f, f) + dot(&b[..last], &b[..last]);
        let k = -2.0 * dot(f, &b[..last]) / (power + 1e-15);
        let prev = a.clone();
        for j in 1..=i {
            a[j] = prev[j] + k * prev[i - j];
        }
        // back[t] of the next order comes from back[t - 1]: shift while updating.
        let mut carry = b[0];
        for (f, b) in f.iter_mut().zip(&mut b[1..]) {
            let (f0, b0) = (*f, carry);
            carry = *b;
            *f = f0 + k * b0;
            *b = b0 + k * f0;
        }
    }
    (ArModel::new(a), fwd.split_off(order))
}

/// Least-squares AR model (forward and backward errors, "modified covariance") of the clean
/// `runs` of `x`: no window and no row that touches a sample outside the runs, so a click or
/// a gap between them does not colour the model. `ridge` is the share of the mean power added
/// to the diagonal. `None` with fewer than `2 order` rows.
///
/// The covariance of a run needs inner products only for its first row; the others follow
/// from `c(i, j) = c(i-1, j-1) + x_{p-i} x_{p-j} - x_{n-i} x_{n-j}`.
fn fit_ar(x: &[f64], runs: &[(usize, usize)], order: usize, ridge: f64) -> Option<ArModel> {
    dispatch!(ops::level(), _simd => fit_in(x, runs, order, ridge))
}

/// [`fit_ar`] with the instructions of its caller.
#[inline(always)]
fn fit_in(x: &[f64], runs: &[(usize, usize)], order: usize, ridge: f64) -> Option<ArModel> {
    let p = order;
    let w = p + 1;
    let mut cov = vec![0.0f64; w * w];
    let mut rows = 0;
    for &(from, to) in runs {
        let z = &x[from..to];
        let n = z.len();
        if n <= p {
            continue;
        }
        rows += n - p;
        // Lag p - j at index j, in time order.
        let mut first = vec![0.0f64; w];
        for span in z.windows(w) {
            let v = span[p];
            for (c, s) in first.iter_mut().zip(span) {
                *c += v * s;
            }
        }
        let mut row: Vec<f64> = first.into_iter().rev().collect();
        for i in 0..w {
            if i > 0 {
                // Right to left: row[j - 1] is still the previous row's.
                for j in (i..w).rev() {
                    row[j] = row[j - 1] + z[p - i] * z[p - j] - z[n - i] * z[n - j];
                }
            }
            for (c, v) in cov[i * w + i..(i + 1) * w].iter_mut().zip(&row[i..]) {
                *c += v;
            }
        }
    }
    if rows < 2 * p {
        return None;
    }
    // Forward plus time-reversed covariance, for i >= j.
    let both = |i: usize, j: usize| cov[j * w + i] + cov[(p - i) * w + p - j];
    let mut matrix = vec![0.0f64; p * p];
    let mut solution = vec![0.0f64; p];
    let mut trace = 0.0;
    for i in 1..=p {
        for j in 1..=i {
            matrix[(i - 1) * p + j - 1] = both(i, j);
        }
        solution[i - 1] = -both(i, 0);
        trace += both(i, i);
    }
    for i in 0..p {
        matrix[i * p + i] += ridge * trace / p as f64 + 1e-12;
    }
    if !solve_positive(&mut matrix, &mut solution) {
        return None;
    }
    let mut a = Vec::with_capacity(w);
    a.push(1.0);
    a.append(&mut solution);
    Some(ArModel::new(a))
}

/// Solves `A y = b` in place for a symmetric positive definite `A` (row by row, lower half
/// filled) by Cholesky; `false` when `A` is not positive definite.
#[inline(always)]
fn solve_positive(a: &mut [f64], b: &mut [f64]) -> bool {
    let n = b.len();
    for i in 0..n {
        let (done, rest) = a.split_at_mut(i * n);
        let row = &mut rest[..n];
        for j in 0..i {
            let above = &done[j * n..j * n + j + 1];
            row[j] = (row[j] - dot(&row[..j], &above[..j])) / above[j];
        }
        let d = row[i] - dot(&row[..i], &row[..i]);
        if d <= 0.0 || !d.is_finite() {
            return false;
        }
        row[i] = d.sqrt();
    }
    for i in 0..n {
        let row = &a[i * n..i * n + i + 1];
        b[i] = (b[i] - dot(&row[..i], &b[..i])) / row[i];
    }
    for i in (0..n).rev() {
        let row = &a[i * n..i * n + i + 1];
        b[i] /= row[i];
        let v = b[i];
        for (b, r) in b[..i].iter_mut().zip(&row[..i]) {
            *b -= r * v;
        }
    }
    true
}

/// Fills gaps in the sound of one model. The system of a gap depends on the model and the
/// length alone, and a shorter gap has the first rows of a longer one's, so its factor is kept
/// from one gap to the next.
struct Gaps<'a> {
    ar: &'a ArModel,
    /// Autocorrelation of the model's coefficients.
    ac: Vec<f64>,
    /// Factor of the longest system so far, and how many of its rows could be solved.
    plain: Banded,
    solved: usize,
}

impl<'a> Gaps<'a> {
    fn new(ar: &'a ArModel) -> Self {
        let w = ar.fwd.len();
        Self {
            ar,
            ac: (0..w)
                .map(|lag| dot(&ar.fwd[..w - lag], &ar.fwd[lag..]))
                .collect(),
            plain: Banded::default(),
            solved: 0,
        }
    }

    /// The samples `z[gap_start .. gap_start + m]` that minimise the prediction error of every
    /// row touching the gap, plus `Σ weights_i (y_i - z_i)²` when some trust in the present
    /// samples is given. `None` when the system is not positive definite.
    fn fill(
        &mut self,
        z: &[f64],
        gap_start: usize,
        m: usize,
        weights: Option<&[f64]>,
    ) -> Option<Vec<f64>> {
        dispatch!(ops::level(), simd => self.fill_in(simd, z, gap_start, m, weights))
    }

    #[inline(always)]
    fn fill_in<S: Simd>(
        &mut self,
        simd: S,
        z: &[f64],
        gap_start: usize,
        m: usize,
        weights: Option<&[f64]>,
    ) -> Option<Vec<f64>> {
        let rev = &self.ar.rev;
        let p = self.ar.order();
        let gap_end = gap_start + m;
        let mut y = weights.map_or_else(
            || vec![0.0; m],
            |weights| {
                let present = &z[gap_start..gap_end];
                weights.iter().zip(present).map(|(w, z)| w * z).collect()
            },
        );
        let mut known = z.to_vec();
        known[gap_start..gap_end].fill(0.0);
        for t in gap_start.max(p)..(gap_end + p).min(z.len()) {
            let from = t - p;
            let s = dot(rev, &known[from..=t]);
            let (lo, hi) = (from.max(gap_start), (t + 1).min(gap_end));
            for (y, a) in y[lo - gap_start..hi - gap_start]
                .iter_mut()
                .zip(&rev[lo - from..hi - from])
            {
                *y -= a * s;
            }
        }
        let own;
        let system = if weights.is_some() {
            let solved;
            (own, solved) = self.factor(simd, m, weights);
            if solved < m {
                return None;
            }
            &own
        } else {
            let rows = self.plain.rows();
            if rows < m && self.solved == rows {
                (self.plain, self.solved) = self.factor(simd, m.max(2 * rows), None);
            }
            if self.solved < m {
                return None;
            }
            &self.plain
        };
        system.forward(simd, &mut y);
        system.backward(&mut y);
        y.iter().all(|v| v.is_finite()).then_some(y)
    }

    /// The factor of the system of `m` samples, and how many of its rows could be solved.
    #[inline(always)]
    fn factor<S: Simd>(&self, simd: S, m: usize, weights: Option<&[f64]>) -> (Banded, usize) {
        let mut system = Banded::new(m, self.ar.order());
        for k in 0..m {
            let trust = weights.map_or(0.0, |weights| weights[k]);
            system.set(k, &self.ac)[0] += 1e-9 * self.ac[0] + trust;
        }
        let solved = system.factor(simd);
        (system, solved)
    }
}

/// Fills `x[gap_start .. gap_start + gap_len]` by least-squares AR interpolation with a model
/// of order `order` estimated from up to `max(4 order, 3 gap_len)` samples on each side (gap
/// zeroed). Results are clamped to `±4`; non-finite values become 0. Returns `false` (and
/// leaves `x` alone) when there are fewer than `2 order` context samples or the system is not
/// positive definite.
pub fn lsar_interpolate(x: &mut [f32], gap_start: usize, gap_len: usize, order: usize) -> bool {
    if gap_len == 0 {
        return true;
    }
    let n = x.len();
    let gap_end = (gap_start + gap_len).min(n);
    if gap_start >= gap_end {
        return true;
    }
    let gap_len = gap_end - gap_start;
    let context = (order * 4).max(gap_len * 3);
    let a0 = gap_start.saturating_sub(context);
    let a1 = (gap_end + context).min(n);
    if (gap_start - a0) + (a1 - gap_end) < order * 2 {
        return false;
    }
    let seg: Vec<f32> = (a0..a1)
        .map(|i| {
            if (gap_start..gap_end).contains(&i) {
                0.0
            } else {
                x[i]
            }
        })
        .collect();
    let order = order.min((seg.len() / 4).max(2));
    let a = compute_lpc(&seg, order);
    let p = a.len() - 1;
    let m = gap_len;

    // (A_u^T A_u)_{ij} = Σ_k a_k a_{k+|i-j|}: banded Toeplitz.
    let ac: Vec<f64> = (0..=p)
        .map(|lag| (0..=p - lag).map(|k| a[k] * a[k + lag]).sum())
        .collect();
    // Band storage: band[i][d] = R[i][i - d], d in 0..=p.
    let mut band = vec![0.0f64; m * (p + 1)];
    for i in 0..m {
        for d in 0..=p.min(i) {
            band[i * (p + 1) + d] = ac[d];
        }
        band[i * (p + 1)] += 1e-9;
    }
    // rhs = -A_u^T A_k x_k over the rows t touching the gap.
    let mut rhs = vec![0.0f64; m];
    for t in gap_start..gap_end + p {
        let mut known = 0.0;
        for (k, &ak) in a.iter().enumerate() {
            if let Some(s) = t.checked_sub(k)
                && s < n
                && !(gap_start..gap_end).contains(&s)
            {
                known += ak * f64::from(x[s]);
            }
        }
        for (k, &ak) in a.iter().enumerate() {
            if let Some(s) = t.checked_sub(k)
                && (gap_start..gap_end).contains(&s)
            {
                rhs[s - gap_start] -= ak * known;
            }
        }
    }
    // Banded Cholesky: L stored in `band` (L[i][i-d]).
    let at = |band: &[f64], i: usize, j: usize| band[i * (p + 1) + (i - j)];
    for j in 0..m {
        let mut d = at(&band, j, j);
        for k in j.saturating_sub(p)..j {
            let l = at(&band, j, k);
            d -= l * l;
        }
        if d <= 0.0 {
            return false;
        }
        let d = d.sqrt();
        band[j * (p + 1)] = d;
        for i in j + 1..=(j + p).min(m - 1) {
            let mut s = at(&band, i, j);
            for k in i.saturating_sub(p)..j {
                s -= at(&band, i, k) * at(&band, j, k);
            }
            band[i * (p + 1) + (i - j)] = s / d;
        }
    }
    let mut y = rhs;
    for i in 0..m {
        let mut s = y[i];
        for k in i.saturating_sub(p)..i {
            s -= at(&band, i, k) * y[k];
        }
        y[i] = s / at(&band, i, i);
    }
    for i in (0..m).rev() {
        let mut s = y[i];
        for k in i + 1..=(i + p).min(m - 1) {
            s -= at(&band, k, i) * y[k];
        }
        y[i] = s / at(&band, i, i);
    }
    for (i, v) in y.into_iter().enumerate() {
        x[gap_start + i] = if v.is_finite() {
            v.clamp(-4.0, 4.0) as f32
        } else {
            0.0
        };
    }
    true
}

/// With [`ClickOptions::local_contrast`]: residual samples more than 1 ms from a spike, in its
/// 40 ms neighbourhood and above this share of it, that make it one pulse of a train.
const PULSE_LEVEL: f32 = 0.5;
const PULSE_OTHERS: usize = 3;

/// Click detector / repair settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClickOptions {
    /// `0..=10`: the detection threshold goes from 8.4 to 1.7 robust deviations of the
    /// two-sided match (14 to 2.8 of the plain residual with `local_contrast`).
    pub sensitivity: f32,
    /// Longer events are musical transients and stay. A ringing click counts by the part that
    /// holds nine tenths of its energy; lost samples (exact zeros inside sound) may last three
    /// times as long.
    pub max_length_ms: f32,
    /// LPC order of the detector.
    pub order: usize,
    /// Above 0: every event is taken for a mouth click, which is described and taken off, and
    /// the voice under it stays. (With `local_contrast`: look for clicks in a zero-phase copy
    /// high-passed at this frequency.)
    pub detect_highpass_hz: f64,
    /// Detection / repair passes (the default detector makes one more).
    pub passes: usize,
    /// Above 0: detect plain residual spikes, on a scale that never drops below this share of
    /// the block RMS.
    pub relative_floor: f32,
    /// Above 0: a flagged sample must also stand this many times above the residual RMS of
    /// the 40 ms around it. A click is a spike in otherwise predictable sound; the onset of a
    /// noisy hit (a hi-hat, a snare) is loud for its whole neighbourhood and stays. With it, a
    /// spike in the first 5 ms of a sound (the 20 ms after it ten times the power of the 15 ms
    /// that end 5 ms before it) is a note's attack, not a click, and a spike with three or
    /// more others over half its size in that window (more than 1 ms away) is a pulse train
    /// (a voice's glottal pulses), not a click.
    pub local_contrast: f32,
}

impl Default for ClickOptions {
    fn default() -> Self {
        Self {
            sensitivity: 5.0,
            max_length_ms: 2.0,
            order: 24,
            detect_highpass_hz: 0.0,
            passes: 1,
            relative_floor: 0.0,
            local_contrast: 0.0,
        }
    }
}

/// Flavours of the De-click module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickFlavour {
    /// Clicks, pops, digital errors (sensitivity 5, 2 ms).
    Click,
    /// Dense vinyl crackle (sensitivity 6.5, 0.6 ms, two passes).
    Crackle,
    /// Lip smacks (sensitivity 5, 3 ms).
    Mouth,
}

impl ClickOptions {
    /// The module's options for `flavour` at `quality` (0 fast, 1 standard, 2 best: order
    /// 16 / 24 / 32), with the flavour's default sensitivity and length.
    pub fn for_flavour(flavour: ClickFlavour, quality: usize) -> Self {
        let mut o = Self {
            order: 16 + 8 * quality.min(2),
            ..Self::default()
        };
        match flavour {
            ClickFlavour::Click => {}
            ClickFlavour::Crackle => {
                o.sensitivity = 6.5;
                o.max_length_ms = 0.6;
                o.passes = 2;
            }
            ClickFlavour::Mouth => {
                o.max_length_ms = 3.0;
                o.detect_highpass_hz = 2500.0;
            }
        }
        o
    }
}

fn median(v: &mut [f32]) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    let mid = v.len() / 2;
    *v.select_nth_unstable_by(mid, f32::total_cmp).1
}

/// The three errors [`Clicks::find`] decides on, one value per sample, and the size of the
/// models they come from.
#[derive(Debug, Default)]
struct Residuals {
    /// Prediction from the past: where a click begins.
    forward: Vec<f64>,
    /// Match with the pattern a click leaves in `forward`, see [`ArModel::matched`].
    matched: Vec<f64>,
    /// Prediction from the future: where a click ends.
    backward: Vec<f64>,
    /// Root of the sum of the squared coefficients, one value per [`Clicks::HOP`] samples from
    /// [`Clicks::EDGE`] on: a click of size 1 reaches this height in `matched`.
    reach: Vec<f64>,
}

/// Samples of one block of a [`Residuals`] level estimate.
const CELL: usize = 64;
/// Quietest error level (deviation) the detector works with.
const ERROR_FLOOR: f64 = 1e-5;
/// Smallest change (RMS over the event) worth a repair: about three steps of 16-bit audio.
const LEAST_CHANGE: f64 = 1e-4;
/// Ridge of the click models, see [`fit_ar`].
const CLICK_RIDGE: f64 = 1e-9;

/// `median(|v|) / 0.6745`: the deviation of the bulk of `v`, whatever its outliers do.
fn robust_level(v: &[f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut v: Vec<f64> = v.iter().map(|v| v.abs()).collect();
    let mid = v.len() / 2;
    *v.select_nth_unstable_by(mid, f64::total_cmp).1 / 0.6745
}

fn peak(v: &[f64]) -> f64 {
    v.iter().fold(0.0f64, |m, v| m.max(v.abs()))
}

/// Samples from the first to the last of the loudest ones that hold nine tenths of the energy
/// of `v`.
fn body_length(v: &[f64]) -> usize {
    let mut spare = 0.1 * dot(v, v);
    let mut rest = v;
    while let [first, .., last] = rest {
        let quieter = first.abs().min(last.abs());
        spare -= quieter * quieter;
        if spare < 0.0 {
            break;
        }
        rest = if first.abs() <= last.abs() {
            &rest[1..]
        } else {
            &rest[..rest.len() - 1]
        };
    }
    rest.len()
}

/// Runs of `lengths` exact zeros with sound on both sides.
fn zero_runs(x: &[f64], lengths: Range<usize>) -> Vec<Range<usize>> {
    let mut runs = Vec::new();
    let mut from = 0;
    for part in x.chunk_by(|a, b| (*a == 0.0) == (*b == 0.0)) {
        let run = from..from + part.len();
        from = run.end;
        if part[0] == 0.0 && run.start > 0 && run.end < x.len() && lengths.contains(&part.len()) {
            runs.push(run);
        }
    }
    runs
}

/// Whether run `i` of [`zero_runs`] is the rest between two pulses of a sound: the run before or
/// after it is about as long and begins within `reach` samples of it.
fn is_rest(runs: &[Range<usize>], i: usize, reach: usize) -> bool {
    let run = &runs[i];
    let before = i.checked_sub(1).and_then(|i| runs.get(i));
    before.into_iter().chain(runs.get(i + 1)).any(|other| {
        run.len().abs_diff(other.len()) <= 1 + run.len() / 16
            && run.start.abs_diff(other.start) <= reach
    })
}

/// Whether sound goes on for `reach` samples before and after `run`: half of them or more are
/// neither zero nor marked as clicks. In the silence between two clicks nothing is lost.
fn is_inside_sound(x: &[f64], marked: &[bool], run: &Range<usize>, reach: usize) -> bool {
    let sounds =
        |side: Range<usize>| 2 * side.filter(|&t| x[t] != 0.0 && !marked[t]).count() >= reach;
    sounds(run.start.saturating_sub(reach)..run.start)
        && sounds(run.end..(run.end + reach).min(x.len()))
}

/// Mean of up to two level cells `gap` samples before `t` (or after, with `later`).
fn side_level(cells: &[f64], t: usize, gap: usize, later: bool) -> f64 {
    let near = if later {
        let first = ((t + gap) / CELL + 1).min(cells.len());
        &cells[first..(first + 2).min(cells.len())]
    } else {
        let end = (t.saturating_sub(gap) / CELL).min(cells.len());
        &cells[end.saturating_sub(2)..end]
    };
    near.iter().sum::<f64>() / near.len().max(1) as f64
}

/// The parts of `range` that are neither marked nor in `skip`.
fn clean_runs(marked: &[bool], range: Range<usize>, skip: Range<usize>) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut from = range.start;
    for t in range.clone() {
        if marked[t] || skip.contains(&t) {
            if t > from {
                runs.push((from, t));
            }
            from = t + 1;
        }
    }
    if range.end > from {
        runs.push((from, range.end));
    }
    runs
}

/// An interpolated event with the prediction error that is left over it and the `p` samples
/// after it.
struct Filled {
    y: Vec<f64>,
    error: f64,
    peak: f64,
}

/// Interpolates `x[start..end]` with the model of `gaps` (see [`Gaps::fill`] for `weights`).
fn fill_event(
    x: &[f64],
    start: usize,
    end: usize,
    gaps: &mut Gaps<'_>,
    weights: Option<&[f64]>,
) -> Option<Filled> {
    let ar = gaps.ar;
    let p = ar.order();
    let from = start.saturating_sub(p);
    let mut z = x[from..(end + p).min(x.len())].to_vec();
    let y = gaps.fill(&z, start - from, end - start, weights)?;
    z[start - from..end - from].copy_from_slice(&y);
    let e = ar.error(&z, start - from, z.len());
    Some(Filled {
        y,
        error: dot(&e, &e),
        peak: peak(&e),
    })
}

/// How much to trust each present sample of a repaired event: a click that rings down leaves
/// its tail almost intact, so a sample counts by the model's error against the click's own
/// (locally averaged) size there. Three rounds settle it.
fn refine_event(
    x: &[f64],
    start: usize,
    end: usize,
    gaps: &mut Gaps<'_>,
    level: f64,
    mut filled: Filled,
) -> Option<Filled> {
    let m = end - start;
    let reach = 2 + m / 16;
    for _ in 0..3 {
        let click: Vec<f64> = x[start..end]
            .iter()
            .zip(&filled.y)
            .map(|(a, b)| (a - b) * (a - b))
            .collect();
        let weights: Vec<f64> = (0..m)
            .map(|i| {
                let near = &click[i.saturating_sub(reach)..(i + reach + 1).min(m)];
                let power = near.iter().sum::<f64>() / near.len() as f64;
                level * level / (power + 1e-14)
            })
            .collect();
        filled = fill_event(x, start, end, gaps, Some(&weights))?;
    }
    Some(filled)
}

/// The model's error level around `start..end`: the louder of the two sides.
fn error_level(x: &[f64], ar: &ArModel, start: usize, end: usize) -> f64 {
    const REACH: usize = 300;
    let p = ar.order();
    let from = start.saturating_sub(REACH).max(p);
    let e = ar.error(x, from, (end + REACH).min(x.len()).max(from));
    let left = &e[..start.saturating_sub(4 + from).min(e.len())];
    let right = &e[(end + p + 4).saturating_sub(from).min(e.len())..];
    let level = |v: &[f64]| if v.len() > 32 { robust_level(v) } else { 0.0 };
    level(left).max(level(right)).max(1e-7)
}

/// The errors `e` of predicting `x[from..]` with a model of order `order`, without those that
/// a marked sample outside `own` took part in.
fn unspoiled(e: &[f64], from: usize, order: usize, marked: &[bool], own: Range<usize>) -> Vec<f64> {
    let mut free = from;
    (from.saturating_sub(order)..from + e.len())
        .filter(|t| {
            if marked[*t] && !own.contains(t) {
                free = free.max(t + order + 1);
            }
            *t >= free
        })
        .map(|t| e[t - from])
        .collect()
}

/// Energy and peak of the prediction error with `y` in place of the samples from `start` on,
/// other clicks left out.
fn error_with(x: &[f64], marked: &[bool], ar: &ArModel, start: usize, y: &[f64]) -> (f64, f64) {
    let p = ar.order();
    let end = start + y.len();
    let from = start.saturating_sub(p);
    let mut z = x[from..(end + p).min(x.len())].to_vec();
    z[start - from..end - from].copy_from_slice(y);
    let e = ar.error(&z, start - from, z.len());
    let e = unspoiled(&e, start, p, marked, start..end);
    (dot(&e, &e), peak(&e))
}

/// Likeness of the errors `e[at]` and of as many from `other` on: 1 when they are equal, about
/// 0 when they have nothing in common, 0 when `e` ends before.
fn likeness(e: &[f64], at: &Range<usize>, other: usize) -> f64 {
    let here = &e[at.clone()];
    e.get(other..other + here.len()).map_or(0.0, |other| {
        2.0 * dot(here, other) / (dot(here, here) + dot(other, other) + 1e-30)
    })
}

/// `x` without the `click` that begins at `start`.
fn without(x: &[f64], start: usize, click: &[f64]) -> Vec<f64> {
    x[start..].iter().zip(click).map(|(x, c)| x - c).collect()
}

/// What [`Clicks::split`] finds.
enum Split {
    /// The samples from the click's first one on, with the click taken off.
    Click(Vec<f64>),
    /// A click that ends before this sample; a fill does that better.
    Short(usize),
    Nothing,
}

/// What [`Clicks::fill`] makes of an event.
enum Fill {
    Done(Repair),
    /// The sound around does not explain the event with a fill in its place: it may be a click
    /// that rings on.
    Unexplained,
    /// The event belongs to the sound.
    Stays,
}

/// A click with its extent settled and a fill ready.
struct Repair {
    start: usize,
    end: usize,
    y: Vec<f64>,
    /// Prediction error energy with the click over that with the fill.
    gain: f64,
    /// Largest prediction error left, in local levels.
    left_over: f64,
    /// RMS of the change.
    change: f64,
}

impl Repair {
    /// What the repair takes off `x`.
    fn click(&self, x: &[f64]) -> Vec<f64> {
        let old = &x[self.start..self.end];
        old.iter().zip(&self.y).map(|(a, b)| a - b).collect()
    }
}

/// The part of the [`Residuals`] that one block gives.
struct BlockResiduals {
    reach: f64,
    forward: Vec<f64>,
    matched: Vec<f64>,
    backward: Vec<f64>,
}

/// De-click of one channel.
struct Clicks {
    order: usize,
    /// Detection threshold in local error levels.
    threshold: f64,
    /// Longest event repaired (samples).
    longest: usize,
    /// Flags this close belong to one event.
    merge: usize,
    /// Sample rate over 48 kHz.
    scale: f64,
    /// Events from this length on are first taken for clicks that ring on over the sound; 0 for
    /// mouth clicks, which hardly ever are anything else.
    rings_from: usize,
}

impl Clicks {
    /// Blocks the model is learned on, their hop, and what the neighbours judge of a block.
    const BLOCK: usize = 4096;
    const HOP: usize = 2048;
    const EDGE: usize = (Self::BLOCK - Self::HOP) / 2;
    /// Clean audio each side of an event for its own models: the first decides, the second
    /// (of order [`Self::FINE_ORDER`]) writes events of [`Self::LONG_EVENT`] and more.
    const CONTEXT: usize = 1024;
    const FINE_CONTEXT: usize = 2048;
    const FINE_ORDER: usize = 64;
    const LONG_EVENT: usize = 8;
    /// Longest lengths an event may take with the ring behind its loud part.
    const RING: usize = 3;
    /// Fall of the error energy that no pulse of a voice reaches.
    const NO_PULSE: f64 = 3e6;

    /// `v` samples at 48 kHz.
    fn at_48k(&self, v: usize) -> usize {
        ((v as f64 * self.scale).round() as usize).max(1)
    }

    /// Computes the residuals of every block, or only of those that `changed`.
    fn analyse(
        &self,
        x: &[f64],
        changed: Option<&[bool]>,
        r: &mut Residuals,
        job: &mut Job<'_>,
    ) -> Result<(), SpectralError> {
        /// Blocks whose residuals are held at once before they are put together.
        const TOGETHER: usize = 64;
        let n = x.len();
        r.reach
            .resize(n.saturating_sub(Self::EDGE + 1) / Self::HOP + 1, 1.0);
        for v in [&mut r.forward, &mut r.matched, &mut r.backward] {
            v.resize(n, 0.0);
        }
        // Start, length and the samples kept (relative to the block).
        let mut blocks: Vec<(usize, usize, Range<usize>)> = Vec::new();
        let mut b0 = 0;
        while b0 < n {
            let len = Self::BLOCK.min(n - b0);
            if len < self.order * 4 {
                break;
            }
            if changed.is_none_or(|c| c[b0..b0 + len].contains(&true)) {
                let lo = if b0 == 0 { 0 } else { Self::EDGE };
                let hi = if b0 + Self::BLOCK >= n {
                    len
                } else {
                    Self::EDGE + Self::HOP
                };
                blocks.push((b0, len, lo.min(len)..hi));
            }
            b0 += Self::HOP;
            if b0 + Self::EDGE >= n {
                break;
            }
        }
        let all = blocks.len() as f64;
        for (k, some) in blocks.chunks(TOGETHER).enumerate() {
            let done = k * TOGETHER;
            let (from, to) = (done as f64 / all, (done + some.len()) as f64 / all);
            let found = job.scoped(from, to, |job| {
                on_threads(some.len(), job, |i, _| {
                    let (b0, len, keep) = &some[i];
                    Ok(self.analyse_block(x, *b0, *len, keep.clone()))
                })
            })?;
            for ((b0, _, keep), block) in some.iter().zip(found) {
                let Some(block) = block else { continue };
                if let Some(reach) = r.reach.get_mut(b0 / Self::HOP) {
                    *reach = block.reach;
                }
                let span = b0 + keep.start..b0 + keep.end;
                r.forward[span.clone()].copy_from_slice(&block.forward);
                r.matched[span.clone()].copy_from_slice(&block.matched);
                r.backward[span].copy_from_slice(&block.backward);
            }
        }
        Ok(())
    }

    /// Residuals of `x[b0 .. b0 + len]` at the samples `keep` (relative to the block); `None`
    /// where no model fits.
    fn analyse_block(
        &self,
        x: &[f64],
        b0: usize,
        len: usize,
        keep: Range<usize>,
    ) -> Option<BlockResiduals> {
        let block = &x[b0..b0 + len];
        let mut ar = fit_ar(block, &[(0, len)], self.order, CLICK_RIDGE)?;
        let p = ar.order();
        let mut e = ar.error(x, b0, b0 + len + p);
        let mut v = ar.matched(&e);
        // Clicks pull the model toward themselves: learn it again without them.
        let limit = 6.0 * (robust_level(&v) + 1e-12);
        let marked: Vec<bool> = v.iter().map(|v| v.abs() > limit).collect();
        if marked.contains(&true)
            && let Some(better) = fit_ar(
                block,
                &clean_runs(&marked, 0..len, len..len),
                self.order,
                CLICK_RIDGE,
            )
        {
            ar = better;
            e = ar.error(x, b0, b0 + len + p);
            v = ar.matched(&e);
        }
        Some(BlockResiduals {
            reach: dot(&ar.fwd, &ar.fwd).sqrt(),
            backward: ar.backward_error(x, b0 + keep.start, b0 + keep.end),
            forward: e[keep.clone()].to_vec(),
            matched: v[keep].to_vec(),
        })
    }

    /// The events `start..end` whose match exceeds the threshold over the level of the
    /// louder side. A click is added to the sound: predicted from the past it stands out from
    /// its first sample on, predicted from the future from its last sample back. A glottal
    /// pulse or an attack drives the sound instead, what follows is its response; the error
    /// from the past then begins after the one from the future ends. A click that rings down
    /// looks the same: such events come back empty (`end` is `start`), their end is open.
    /// Events over the longest length are listed too, so no model learns from them.
    fn find(&self, x: &[f64], r: &Residuals) -> Vec<(usize, usize)> {
        /// Error levels, and share of the click's size, an event's end samples must reach. The
        /// size comes from the match: where the model's coefficients are large (sound without
        /// highs) the error's peak is far above it, and the first and last sample of a click
        /// with it.
        const EXTENT: f64 = 3.5;
        const EXTENT_OF_SIZE: f64 = 0.05;
        /// Least size of a click, as a share (-40 dB) of the sound in the 20 ms on both sides.
        /// Where a sound has no noise at all (a synthesizer, silence between tones) the tiniest
        /// step of it stands out from the error. Nobody hears one that small, but a fill in its
        /// place can be a click of its own.
        const HEARD: f64 = 0.01;
        let n = r.matched.len();
        let k = self.threshold;
        let levels = |v: &[f64]| -> Vec<f64> { v.chunks_exact(CELL).map(robust_level).collect() };
        let (matched, forward) = (levels(&r.matched), levels(&r.forward));
        if matched.is_empty() {
            return Vec::new();
        }
        let last = matched.len() - 1;
        let flagged = |t: usize| {
            let a = r.matched[t].abs();
            let (cell_before, cell_after) = ((t / CELL).saturating_sub(2), t / CELL + 2);
            let quick = matched[cell_before.min(last)].min(matched[cell_after.min(last)]);
            if a <= k * quick.max(ERROR_FLOOR) {
                return false;
            }
            let left = side_level(&matched, t, 32, false);
            let right = side_level(&matched, t, 32 + self.longest / 2, true);
            a > k * left.max(right).max(ERROR_FLOOR)
        };
        let mut events = Vec::new();
        let mut t = 0;
        while t < n {
            if !flagged(t) {
                t += 1;
                continue;
            }
            let (start, mut end) = (t, t);
            t += 1;
            while t < n && t <= end + self.merge {
                if flagged(t) {
                    end = t;
                }
                t += 1;
            }
            t = end + 1;
            let level = side_level(&forward, start, 32, false)
                .max(side_level(&forward, end, 32, true))
                .max(ERROR_FLOOR);
            let (from, to) = (start.saturating_sub(3), (end + 4).min(n));
            let reach = start.saturating_sub(Self::EDGE) / Self::HOP;
            let reach = r.reach[reach.min(r.reach.len() - 1)];
            let size = peak(&r.matched[start..=end]) / reach;
            let near = self.at_48k(960);
            let around = &x[start.saturating_sub(near)..(end + 1 + near).min(n)];
            if size < HEARD * (dot(around, around) / around.len() as f64).sqrt() {
                continue;
            }
            let limit = |v: &[f64]| (EXTENT * level).max(EXTENT_OF_SIZE * size.min(peak(v)));
            let (e, b) = (&r.forward[from..to], &r.backward[from..to]);
            let (e_limit, b_limit) = (limit(e), limit(b));
            let first = e.iter().position(|v| v.abs() > e_limit);
            let final_one = b.iter().rposition(|v| v.abs() > b_limit);
            if let Some(first) = first {
                let end = final_one.map_or(first, |f| (f + 1).max(first));
                events.push((from + first, from + end));
            }
        }
        events
    }

    /// Fits a model to the clean audio around an event, settles its extent (each sample more
    /// must save the error energy of 12 typical samples) and interpolates it. The model does
    /// not hear what follows the event either: that may be the click ringing on.
    fn rebuild(&self, x: &[f64], marked: &[bool], start: usize, end: usize) -> Option<Repair> {
        let n = x.len();
        let len = end - start;
        let range = start.saturating_sub(Self::CONTEXT)..(end + Self::CONTEXT).min(n);
        let skip = start.saturating_sub(2)..end + 2 + (len / 3).max(self.longest);
        let ar = fit_ar(x, &clean_runs(marked, range, skip), self.order, CLICK_RIDGE)?;
        let level = error_level(x, &ar, start, end);
        let cost = 12.0 * level * level;
        let (mut from, mut to) = (start, end);
        let mut gaps = Gaps::new(&ar);
        let mut filled = fill_event(x, start, end, &mut gaps, None)?;
        if filled.peak > 4.0 * level {
            let mut best = filled.error + cost * len as f64;
            for earlier in 0..=start.min(3) {
                let s = start - earlier;
                let first = if earlier == 0 { end + 1 } else { end - 1 };
                for e in (first..end + 8 + len / 2).step_by(1 + len / 48) {
                    if e >= n || e - s.min(e) > Self::RING * self.longest {
                        break;
                    }
                    if e <= s {
                        continue;
                    }
                    let Some(f) = fill_event(x, s, e, &mut gaps, None) else {
                        continue;
                    };
                    let total = f.error + cost * (e - s) as f64;
                    let settled = f.peak <= 3.0 * level;
                    if total < best {
                        best = total;
                        (from, to) = (s, e);
                        filled = f;
                    }
                    if settled {
                        break;
                    }
                }
            }
        }
        let before = ar.error(x, from, (to + ar.order()).min(n));
        let gain = dot(&before, &before) / (filled.error + 1e-20);
        if to - from >= Self::LONG_EVENT {
            filled = refine_event(x, from, to, &mut gaps, level, filled)?;
        }
        let mut fix = Repair {
            start: from,
            end: to,
            left_over: filled.peak / level,
            y: filled.y,
            gain,
            change: 0.0,
        };
        fix.change = rms(&fix.click(x));
        Some(fix)
    }

    /// The fill of a long event from a finer model than the one that judged it, or the one it
    /// has where that leaves the smaller error. `None` when the error of the better one still
    /// stands far out of the usual: then the sound has something there that no fill explains.
    fn rebuild_fine(&self, x: &[f64], marked: &[bool], fix: &Repair) -> Option<Vec<f64>> {
        /// Largest error left, in usual errors.
        const FAR: f64 = 10.0;
        let (start, end) = (fix.start, fix.end);
        let from = start.saturating_sub(Self::FINE_CONTEXT);
        let to = (end + Self::FINE_CONTEXT).min(x.len());
        let runs = clean_runs(marked, from..to, start..end + self.longest);
        let Some(ar) = fit_ar(x, &runs, Self::FINE_ORDER, CLICK_RIDGE) else {
            return Some(fix.y.clone());
        };
        let level = error_level(x, &ar, start, end);
        let usual = level.max(self.usual_error(x, marked, &ar, start..end));
        let coarse = error_with(x, marked, &ar, start, &fix.y);
        let mut gaps = Gaps::new(&ar);
        let fine = fill_event(x, start, end, &mut gaps, None)
            .and_then(|filled| refine_event(x, start, end, &mut gaps, level, filled))
            .map(|filled| (error_with(x, marked, &ar, start, &filled.y), filled.y))
            .filter(|((energy, _), _)| *energy <= coarse.0);
        let ((_, largest), y) = fine.unwrap_or_else(|| (coarse, fix.y.clone()));
        (largest <= FAR * usual).then_some(y)
    }

    /// RMS of the model's error in the 10 ms before and after `event`: with the pulses of a
    /// voice, which [`error_level`] passes over, and without other clicks.
    fn usual_error(&self, x: &[f64], marked: &[bool], ar: &ArModel, event: Range<usize>) -> f64 {
        let p = ar.order();
        let reach = self.at_48k(480);
        let before = event.start.saturating_sub(reach).max(p)..event.start;
        let after = event.end + p..(event.end + p + reach).min(x.len());
        let mut errors = Vec::new();
        for side in [before, after] {
            if !side.is_empty() {
                let e = ar.error(x, side.start, side.end);
                errors.extend(unspoiled(&e, side.start, p, marked, 0..0));
            }
        }
        rms(&errors)
    }

    /// Whether the fill explains the event: the prediction error falls clearly and what is
    /// left is ordinary. A long event that only falls a little must also stand out of its
    /// surroundings.
    fn explains(&self, x: &[f64], r: &Residuals, c: &Repair) -> bool {
        let len = c.end - c.start;
        let (least, sure) = if len <= 3 { (5.0, 1e3) } else { (10.0, 1e4) };
        c.gain >= least
            && (c.left_over <= 6.0 || c.gain >= sure)
            && c.change >= LEAST_CHANGE
            && (c.gain >= 1e3
                || len < Self::LONG_EVENT
                || (len <= 32 && self.stands_out(x, r, c.start, c.end)))
    }

    /// Whether the event `start..end` is one of a train of pulses (a voice, a reed, a low
    /// string): its error comes again one period away, 2 to 20 ms. Where clicks are dense one
    /// is like another now and then, so there must be four pulses in even steps, unless `once`
    /// says that a single one, less alike, is enough.
    fn is_pulse(&self, e: &[f64], start: usize, end: usize, once: bool) -> bool {
        /// Likeness of two pulses, and of two among four.
        const ALIKE: f64 = 0.3;
        const ALIKE_EVEN: f64 = 0.5;
        /// Samples around the event that are compared with it.
        const AROUND: usize = 8;
        let need = if once { ALIKE } else { ALIKE_EVEN };
        let (shortest, longest) = (self.at_48k(96), self.at_48k(960));
        let at = start.saturating_sub(AROUND)..(end + AROUND).min(e.len());
        let alike = |d: usize| {
            [at.start.checked_sub(d), Some(at.start + d)]
                .map(|other| other.is_some_and(|other| likeness(e, &at, other) > need))
        };
        // Whether there is a pulse this many samples earlier and later.
        let mut pulses = vec![[false; 2]; shortest];
        pulses.extend((shortest..=longest).map(alike));
        let found = pulses.iter().any(|p| p.contains(&true));
        if once || !found {
            return found;
        }
        let farthest = 3 * longest + 3 * (longest / 64) + 4;
        pulses.extend((longest + 1..=farthest).map(alike));
        // No voice keeps its period to the sample.
        let even = |period: usize, side: usize| {
            (1..=3usize)
                .take_while(|k| {
                    let slack = 1 + k * (1 + period / 64);
                    let near = (k * period).saturating_sub(slack)..=k * period + slack;
                    pulses[near].iter().any(|p| p[side])
                })
                .count()
        };
        (shortest..=longest).any(|d| pulses[d].contains(&true) && even(d, 0) + even(d, 1) >= 3)
    }

    /// Whether there is hardly any sound in the 5 ms before and after `start..end`, other clicks
    /// aside. The pulses of a voice or a string ring on.
    fn is_alone(&self, x: &[f64], start: usize, end: usize) -> bool {
        /// Level of the sides over the peak of the event.
        const QUIET: f64 = 3e-3;
        /// Samples next to the event that do not count.
        const GAP: usize = 4;
        let part = self.at_48k(240);
        let (left, right) = (start.saturating_sub(GAP), (end + GAP).min(x.len()));
        let before = robust_level(&x[left.saturating_sub(part)..left]);
        let after = robust_level(&x[right..(right + part).min(x.len())]);
        before.max(after) < QUIET * peak(&x[start..end])
    }

    /// Whether a sound starts or stops at the event: nothing for 5 ms on one side of it, and
    /// on the other a sound that goes on and is not small beside the event.
    fn is_edge(&self, x: &[f64], start: usize, end: usize) -> bool {
        /// Level of the quiet side over that of the other, and of that one over the event.
        const QUIET: f64 = 0.05;
        const LOUD: f64 = 0.03;
        /// Samples next to the event that do not count.
        const GAP: usize = 4;
        let part = self.at_48k(80);
        let enough = LOUD * peak(&x[start..end]);
        // The level of a side, and that of the quietest of its three parts.
        let level = |side: &[f64]| {
            let steady = if side.len() == 3 * part {
                side.chunks(part).map(rms).fold(f64::MAX, f64::min)
            } else {
                0.0
            };
            (rms(side), steady)
        };
        let (left, right) = (start.saturating_sub(GAP), (end + GAP).min(x.len()));
        let before = level(&x[left.saturating_sub(3 * part)..left]);
        let after = level(&x[right..(right + 3 * part).min(x.len())]);
        let edge = |quiet: f64, loud: f64| quiet < QUIET * loud && loud > enough;
        edge(before.0, after.1) || edge(after.0, before.1)
    }

    /// Whether the event is larger than anything within 20 ms (glottal pulses and the grains
    /// of a noise have equals nearby) and the sound after it no brighter than before it.
    fn stands_out(&self, x: &[f64], r: &Residuals, start: usize, end: usize) -> bool {
        let n = x.len();
        let (reach, own) = (self.at_48k(960), self.at_48k(48));
        let e = &r.forward;
        let before = peak(&e[start.saturating_sub(reach)..start.saturating_sub(own)]);
        let after = peak(&e[(end + own).min(n)..(end + reach).min(n)]);
        peak(&e[start..end]) >= 1.5 * before.max(after) && self.is_steady(x, None, start, end + 2)
    }

    /// Whether the sound is no brighter in the 5 ms after the event than before it: an attack
    /// and a new note are. Other clicks, `marked`, do not count.
    fn is_steady(&self, x: &[f64], marked: Option<&[bool]>, start: usize, end: usize) -> bool {
        /// Largest rise of the energy of the second difference (8 dB).
        const RISE: f64 = 6.25;
        let span = self.at_48k(240);
        let bright = |from: usize, to: usize| {
            let (mut sum, mut count) = (0.0f64, 0u32);
            for t in from.max(2)..to.min(x.len()) {
                if marked.is_none_or(|m| !m[t - 2..=t].contains(&true)) {
                    let d = x[t] - 2.0 * x[t - 1] + x[t - 2];
                    sum += d * d;
                    count += 1;
                }
            }
            sum / f64::from(count.max(1))
        };
        bright(end, end + span) <= RISE * bright(start.saturating_sub(span), start)
    }

    /// Looks for the click that begins at `start` and rings on over the sound, told from it by
    /// likelihood (see [`split`]). There is none where a train of pulses or the edge of a sound
    /// is, where the click would be longer than the limit or not have died away half as long
    /// after it, where the sound without it is not ordinary, or where the click may be a pulse:
    /// as long as one and with its like one period away.
    fn split(&self, x: &[f64], marked: &[bool], r: &Residuals, start: usize) -> Split {
        /// Error, in usual errors, by which a click stands out when the sound is predicted from
        /// the future. A new note does not: from the future it simply ends.
        const FROM_BEHIND: f64 = 4.5;
        /// Least fall of the error energy, and the fall that leaves no doubt.
        const LEAST: f64 = 1e2;
        const SURE: f64 = 1e3;
        /// Least fall for a mouth click: over the noise of a room the error cannot fall far.
        const LEAST_MOUTH: f64 = 10.0;
        /// Largest share of its height a click may have at the end of what is looked at; the
        /// same for a mouth click that falls short of `LEAST`.
        const TAIL: f64 = 0.1;
        const TAIL_FAINT: f64 = 0.005;
        /// Largest mean square and peak of the error left, in usual errors; the same for a
        /// click whose error falls by `HUGE`, of which a trace may stay.
        const LEFT: (f64, f64) = (4.0, 10.0);
        const LEFT_HUGE: (f64, f64) = (16.0, 40.0);
        const HUGE: f64 = 1e6;
        let n = x.len();
        let room = self.longest + (self.longest / 2).max(self.at_48k(56));
        let end = (start + room).min(n);
        let len = end - start;
        let opening = (start + self.at_48k(8).max(Self::LONG_EVENT)).min(n);
        if len < self.at_48k(24)
            || self.is_pulse(&r.forward, start, opening, false)
            || self.is_edge(x, start, end)
        {
            return Split::Nothing;
        }
        let range = start.saturating_sub(Self::CONTEXT)..(end + Self::CONTEXT).min(n);
        let runs = clean_runs(marked, range, start..end);
        let Some(ar) = fit_ar(x, &runs, self.order, CLICK_RIDGE) else {
            return Split::Nothing;
        };
        let p = ar.order();
        let level =
            error_level(x, &ar, start, end).max(self.usual_error(x, marked, &ar, start..end));
        let behind = ar.backward_error(x, start, end);
        match behind.iter().rposition(|e| e.abs() > FROM_BEHIND * level) {
            None => return Split::Nothing,
            Some(last) if last + 1 < Self::LONG_EVENT => return Split::Short(start + last + 1),
            Some(_) => {}
        }
        let before = ar.error(x, start, (end + p).min(n));
        let first = &before[..(self.at_48k(16) + p).min(before.len())];
        let size = peak(&ar.matched(first)) / dot(&ar.fwd, &ar.fwd).sqrt();
        let from = start.saturating_sub(p);
        let mut z = x[from..(end + p).min(n)].to_vec();
        let at = start - from..end - from;
        let Some(click) =
            split::most_likely_click(&z, at.clone(), &ar, level, size, self.longest, self.scale)
        else {
            return Split::Nothing;
        };
        let clean = without(x, start, &click);
        z[at.clone()].copy_from_slice(&clean);
        let after = ar.error(&z, at.start, z.len());
        let energy = dot(&after, &after);
        let gain = dot(&before, &before) / (energy + 1e-30);
        let mean = energy / (after.len() as f64 * level * level);
        let largest = peak(&after) / level;
        let within = |(m, l): (f64, f64)| mean <= m && largest <= l;
        let height = peak(&click);
        let tail = peak(&click[len - len / 16 - 1..]);
        let body = body_length(&click);
        let clear = gain >= LEAST
            || (self.rings_from == 0
                && gain >= LEAST_MOUTH
                && (Self::LONG_EVENT..=self.longest / 3).contains(&body)
                && tail <= TAIL_FAINT * height);
        let old = &x[start..end];
        let alone = self.is_alone(x, start, end);
        let fits = clear
            && (within(LEFT) || (gain >= HUGE && within(LEFT_HUGE)))
            && height >= LEAST_CHANGE
            && tail <= TAIL * height
            && body <= self.longest
            && dot(&clean, &clean) <= 1.5 * dot(old, old)
            && (gain >= SURE
                || (self.is_steady(x, Some(marked), start, end)
                    && (alone || !self.is_pulse(&r.forward, start, opening, true))))
            && (body < Self::LONG_EVENT
                || gain >= Self::NO_PULSE
                || alone
                || !self.is_pulse(&r.forward, start, start + body, true));
        if fits {
            Split::Click(clean)
        } else {
            Split::Nothing
        }
    }

    /// Rebuilds the event `start..end` from the sound around it, see [`Self::rebuild`]. What the
    /// fill explains still stays when it is longer than the limit without its ring, the edge of
    /// a sound, one of a train of pulses, or the start of something brighter.
    fn fill(&self, x: &[f64], marked: &[bool], r: &Residuals, start: usize, end: usize) -> Fill {
        /// Fall of the error energy that no attack reaches.
        const SURE: f64 = 1e4;
        let Some(mut fix) = self.rebuild(x, marked, start, end) else {
            return Fill::Stays;
        };
        if !self.explains(x, r, &fix) {
            return Fill::Unexplained;
        }
        let (start, end) = (fix.start, fix.end);
        let long = end - start >= Self::LONG_EVENT;
        let doubtful = long && fix.gain < SURE;
        let maybe_pulse = long && fix.gain < Self::NO_PULSE && !self.is_alone(x, start, end);
        if (end - start > self.longest && body_length(&fix.click(x)) > self.longest)
            || self.is_edge(x, start, end)
            || self.is_pulse(&r.forward, start, end, maybe_pulse)
            || (doubtful && !self.is_steady(x, Some(marked), start, end + 2))
        {
            return Fill::Stays;
        }
        if long {
            let Some(y) = self.rebuild_fine(x, marked, &fix) else {
                return Fill::Unexplained;
            };
            fix.y = y;
        }
        Fill::Done(fix)
    }

    /// The click that begins last inside the event `start..end`, where the error leaps: one that
    /// rings on is taken off, a short one is filled when that leaves the error ordinary. The
    /// event around it may be a pulse or an attack that the click stands on.
    fn repair_inner(
        &self,
        x: &[f64],
        marked: &[bool],
        r: &Residuals,
        start: usize,
        end: usize,
    ) -> Option<(usize, Vec<f64>)> {
        /// Rise of the error over the four samples before it that starts a second click.
        const LEAP: f64 = 10.0;
        /// Largest error left after a fill, in local levels.
        const LEFT: f64 = 6.0;
        let e = &r.forward;
        // The last sample where one of the next `ahead` stands out like that.
        let leap = |ahead: usize| {
            (start + 4..(end + 9).min(e.len()))
                .rev()
                .find(|&t| peak(&e[t..(t + ahead).min(e.len())]) > LEAP * peak(&e[t - 4..t]))
        };
        let mut short = None;
        if let Some(at) = leap(1) {
            match self.split(x, marked, r, at) {
                Split::Click(y) => return Some((at, y)),
                Split::Short(to) => short = Some((at, to)),
                Split::Nothing => {}
            }
        }
        // The error may also need a few samples to rise; then only the end of the event is safe
        // to take for the click.
        let (at, to) = short.or_else(|| {
            let at = leap(3)?;
            (at < end && end - at < Self::LONG_EVENT).then_some((at, end))
        })?;
        match self.fill(x, marked, r, at, to) {
            Fill::Done(fix) if fix.left_over <= LEFT => Some((fix.start, fix.y)),
            _ => None,
        }
    }

    /// New samples for the event `start..end`, and where they begin; `None` when it stays.
    fn repair(
        &self,
        x: &[f64],
        marked: &[bool],
        r: &Residuals,
        start: usize,
        end: usize,
    ) -> Option<(usize, Vec<f64>)> {
        let open = start == end;
        let rings = open || end - start >= self.rings_from;
        let first = rings.then(|| self.split(x, marked, r, start));
        if let Some(Split::Click(y)) = first {
            return Some((start, y));
        }
        // A click inside the event goes first; what is left of the event waits for the next
        // round.
        if end - start >= 4
            && let Some(inner) = self.repair_inner(x, marked, r, start, end)
        {
            return Some(inner);
        }
        let end = match first {
            Some(Split::Nothing) if open || self.rings_from == 0 => return None,
            Some(Split::Short(to)) if open => to,
            _ => end,
        };
        match self.fill(x, marked, r, start, end) {
            Fill::Done(fix) => Some((fix.start, fix.y)),
            Fill::Unexplained if !rings => match self.split(x, marked, r, start) {
                Split::Click(y) => Some((start, y)),
                _ => None,
            },
            _ => None,
        }
    }

    /// The samples lost in `gap`, or `None` when the sound around does not call for any.
    fn restore(&self, x: &[f64], marked: &[bool], gap: Range<usize>) -> Option<Vec<f64>> {
        let n = x.len();
        let range =
            gap.start.saturating_sub(Self::FINE_CONTEXT)..(gap.end + Self::FINE_CONTEXT).min(n);
        let runs = clean_runs(marked, range, gap.clone());
        let ar = fit_ar(x, &runs, Self::FINE_ORDER, CLICK_RIDGE)?;
        let p = ar.order();
        let level = error_level(x, &ar, gap.start, gap.end);
        let before = ar.error(x, gap.start, (gap.end + p).min(n));
        let rows = before.len() as f64;
        // A click beside the zeros says nothing about them.
        let before = unspoiled(&before, gap.start, p, marked, gap.clone());
        let filled = fill_event(x, gap.start, gap.end, &mut Gaps::new(&ar), None)?;
        let energy = dot(&before, &before);
        let missing = energy >= 10.0 * filled.error
            && energy >= 10.0 * level * level * rows
            && rms(&filled.y) >= LEAST_CHANGE;
        missing.then_some(filled.y)
    }
}

/// The default detector on one channel. Returns the number of events repaired and the samples
/// that change with their new values.
fn repair_channel(
    audio: &[f32],
    sample_rate: f64,
    o: &ClickOptions,
    job: &mut Job<'_>,
) -> Result<(usize, Vec<(usize, f32)>), SpectralError> {
    let n = audio.len();
    let sens = f64::from(o.sensitivity.clamp(0.0, 10.0));
    let c = Clicks {
        order: o.order.max(2),
        threshold: 0.6 * (14.0 - 1.12 * sens),
        longest: ((f64::from(o.max_length_ms) * 0.001 * sample_rate) as usize).max(1),
        merge: ((0.0004 * sample_rate) as usize).max(2),
        scale: sample_rate / 48_000.0,
        rings_from: if o.detect_highpass_hz > 0.0 {
            0
        } else if o.passes > 1 {
            Clicks::LONG_EVENT
        } else {
            usize::MAX
        },
    };
    let mut x: Vec<f64> = audio.iter().map(|&v| f64::from(v)).collect();
    let mut r = Residuals::default();
    let mut repaired = 0;
    let mut touched = vec![false; n];
    let mut changed = vec![false; n];
    // Repaired audio gives a better model and uncovers smaller clicks next to large ones, so
    // there is always another look around the repairs.
    let rounds = o.passes.max(1) + 1;
    for round in 0..rounds {
        let at = |part: f64| (round as f64 + part) / rounds as f64;
        let first = round == 0;
        job.scoped(at(0.0), at(0.5), |job| {
            c.analyse(&x, (!first).then_some(&changed[..]), &mut r, job)
        })?;
        let mut step = |part: f64| job.report(at(part));
        let events = c.find(&x, &r);
        let zeros = if first {
            zero_runs(&x, c.at_48k(8)..Clicks::RING * c.longest + 1)
        } else {
            Vec::new()
        };
        let mut marked = vec![false; n];
        for span in events.iter().map(|&(a, b)| a..b).chain(zeros.clone()) {
            marked[span].fill(true);
        }
        let near = Clicks::CONTEXT + c.longest;
        let mut fresh = vec![false; n];
        let mut repairs = 0;
        for (i, run) in zeros.iter().enumerate() {
            step(0.5)?;
            if is_rest(&zeros, i, c.at_48k(1920))
                || !is_inside_sound(&x, &marked, run, c.at_48k(240))
            {
                continue;
            }
            // With the clicks that touch it.
            let touching = |m: &&bool| **m;
            let before = marked[..run.start].iter().rev().take_while(touching);
            let after = marked[run.end..].iter().take_while(touching);
            let (start, end) = (run.start - before.count(), run.end + after.count());
            if end - start > (Clicks::RING + 1) * c.longest {
                continue;
            }
            if let Some(y) = c.restore(&x, &marked, start..end) {
                x[start..end].copy_from_slice(&y);
                touched[start..end].fill(true);
                fresh[start..end].fill(true);
                repairs += 1;
                repaired += 1;
            }
        }
        let restored = fresh.clone();
        for (i, &(start, end)) in events.iter().enumerate() {
            if i % 8 == 0 {
                step(0.5 + 0.5 * i as f64 / events.len() as f64)?;
            }
            if end - start > Clicks::RING * c.longest {
                continue;
            }
            let around = |v: &[bool], reach: usize| {
                v[start.saturating_sub(reach)..(end + reach).min(n)].contains(&true)
            };
            // Nothing new here since the last round's verdict.
            if !first && !around(&changed, near) {
                continue;
            }
            // The errors of this round still hold the gap; the next round looks again.
            if around(&restored, c.order) {
                continue;
            }
            let Some((at, y)) = c.repair(&x, &marked, &r, start, end) else {
                continue;
            };
            let span = at..at + y.len();
            x[span.clone()].copy_from_slice(&y);
            repairs += 1;
            repaired += usize::from(!touched[span.clone()].contains(&true));
            touched[span.clone()].fill(true);
            fresh[span].fill(true);
        }
        if repairs == 0 {
            break;
        }
        changed = fresh;
    }
    let changes = (0..n)
        .filter(|&t| touched[t])
        .map(|t| (t, x[t] as f32))
        .collect();
    Ok((repaired, changes))
}

/// Detects clicks in every channel and rebuilds each one up to `max_length_ms` from the sound
/// around it. A least-squares model of every 4096-sample block (learned without the clicks)
/// gives the prediction error; a click is an event whose match with the trace a click leaves
/// there exceeds the threshold over the local (median) level on both sides. One that starts and
/// ends like something added to the sound is rewritten when interpolation makes the error fall
/// clearly, down to an ordinary level; one that rings down, and every mouth click
/// (`detect_highpass_hz`), is described as a sound of its own and taken off, so a voice under it
/// stays. Runs of exact zeros inside sound are lost samples and are filled. Notes, drum hits,
/// glottal pulses, and the edges of a cut do not pass, so nearly all clean sound comes back bit
/// for bit.
///
/// With [`ClickOptions::relative_floor`] or [`ClickOptions::local_contrast`] the simpler
/// detector those options belong to runs instead: every isolated spike of the residual.
/// Returns the number of repaired events.
///
/// # Errors
/// [`SpectralError::Cancelled`].
pub fn repair_clicks(
    audio: &mut [Vec<f32>],
    sample_rate: f64,
    o: &ClickOptions,
    job: &mut Job<'_>,
) -> Result<usize, SpectralError> {
    /// Samples of all channels up to which the channels run side by side; the working copies
    /// of a longer sound would need too much memory at once.
    const SIDE_BY_SIDE: usize = 1 << 24;
    if o.relative_floor > 0.0 || o.local_contrast > 0.0 {
        return repair_spikes(audio, sample_rate, o, job);
    }
    let one = |ch: usize, job: &mut Job<'_>| repair_channel(&audio[ch], sample_rate, o, job);
    let channels = audio.len();
    let found = if audio.iter().map(Vec::len).sum::<usize>() <= SIDE_BY_SIDE {
        on_threads(channels, job, one)?
    } else {
        let part = |ch: usize| ch as f64 / channels as f64;
        (0..channels)
            .map(|ch| job.scoped(part(ch), part(ch + 1), |job| one(ch, job)))
            .collect::<Result<_, _>>()?
    };
    let mut repaired = 0;
    for (x, (events, changes)) in audio.iter_mut().zip(found) {
        repaired += events;
        for (t, v) in changes {
            x[t] = v;
        }
    }
    job.report(1.0)?;
    Ok(repaired)
}

/// The detector of [`ClickOptions::local_contrast`]: an LPC residual (blocks of 4096, hop 2048;
/// a sample is flagged when `|e| > k · MAD` and passes the options' tests), flags closer than
/// 0.4 ms merged into events, every event up to `max_length_ms` repaired with
/// [`lsar_interpolate`]. Returns the number of repaired events.
fn repair_spikes(
    audio: &mut [Vec<f32>],
    sample_rate: f64,
    o: &ClickOptions,
    job: &mut Job<'_>,
) -> Result<usize, SpectralError> {
    const BLOCK: usize = 4096;
    const HOP: usize = 2048;
    let sens = o.sensitivity.clamp(0.0, 10.0);
    let k = 14.0 + (2.8 - 14.0) * sens / 10.0;
    let max_len = ((f64::from(o.max_length_ms) * 0.001 * sample_rate) as usize).max(1);
    let merge = ((0.0004 * sample_rate) as usize).max(2);
    let passes = o.passes.max(1);
    let channels = audio.len();
    let mut repaired = 0;
    for pass in 0..passes {
        for (ch, x) in audio.iter_mut().enumerate() {
            let n = x.len();
            let mut detect = x.clone();
            if o.detect_highpass_hz > 0.0 {
                let coeffs = BiquadCoeffs::make(
                    sample_rate,
                    o.detect_highpass_hz as f32,
                    0.0,
                    0.707,
                    BiquadShape::HighPass,
                );
                let mut fwd = Biquad::new(coeffs);
                detect.iter_mut().for_each(|s| *s = fwd.process(*s));
                let mut back = Biquad::new(coeffs);
                detect.iter_mut().rev().for_each(|s| *s = back.process(*s));
            }
            let mut flag = vec![false; n];
            let mut b0 = 0;
            while b0 < n {
                let len = BLOCK.min(n - b0);
                if len < o.order * 4 {
                    break;
                }
                let block = &detect[b0..b0 + len];
                let a = compute_lpc(block, o.order);
                let p = a.len() - 1;
                let e: Vec<f32> = (0..len)
                    .map(|i| {
                        if i < p {
                            0.0
                        } else {
                            a.iter()
                                .enumerate()
                                .map(|(j, aj)| aj * f64::from(block[i - j]))
                                .sum::<f64>() as f32
                        }
                    })
                    .collect();
                let mut scratch: Vec<f32> = e[p..].iter().map(|v| v.abs()).collect();
                let mut mad = median(&mut scratch) / 0.6745 + 1.0e-9;
                if o.relative_floor > 0.0 {
                    let power: f64 = block.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
                    mad = mad.max(o.relative_floor * (power / len as f64).sqrt() as f32);
                }
                let lo = if b0 == 0 { p } else { HOP / 2 };
                let hi = if b0 + BLOCK >= n { len } else { HOP / 2 + HOP };
                // Running sums of e² and of the signal's power for the neighbourhood tests.
                let reach = ((0.02 * sample_rate) as usize).max(1);
                // Samples around a spike that belong to it (a click is up to a few long).
                let own = ((0.001 * sample_rate) as usize).max(2);
                let running = |v: &[f32]| -> Vec<f64> {
                    std::iter::once(0.0)
                        .chain(v.iter().scan(0.0f64, |sum, x| {
                            *sum += f64::from(*x) * f64::from(*x);
                            Some(*sum)
                        }))
                        .collect()
                };
                let (energy, power) = if o.local_contrast > 0.0 {
                    (running(&e), running(block))
                } else {
                    (Vec::new(), Vec::new())
                };
                for i in lo.max(p)..hi.min(len) {
                    let mut hit = e[i].abs() > k * mad;
                    if hit && o.local_contrast > 0.0 {
                        let (a, b) = (i.saturating_sub(reach), (i + reach + 1).min(len));
                        let local = ((energy[b] - energy[a]) / (b - a) as f64).sqrt();
                        let quiet_end = i.saturating_sub(reach / 4).max(a);
                        let before = (power[quiet_end] - power[a]) / (quiet_end - a).max(1) as f64;
                        // A note or drum onset raises the level for the whole window after
                        // it; a click only for its own few samples, which are left out. Over a
                        // loud bed (a snare on a bass line) a hit adds far less than 10x, so
                        // a lasting 4x rise counts as one.
                        let from = (i + own + 1).min(b);
                        let after = (power[b] - power[from]) / (b - from).max(1) as f64;
                        let onset = after > 4.0 * before;
                        hit = !onset && f64::from(e[i].abs()) > f64::from(o.local_contrast) * local;
                        if hit {
                            // A pulse train (the glottal pulses of a bright voice, a buzz)
                            // repeats its spike every period; a click stands alone in its
                            // neighbourhood.
                            let level = PULSE_LEVEL * e[i].abs();
                            let others = (a..b)
                                .filter(|&j| j.abs_diff(i) > own && e[j].abs() > level)
                                .count();
                            hit = others < PULSE_OTHERS;
                        }
                    }
                    if hit {
                        flag[b0 + i] = true;
                    }
                }
                b0 += HOP;
            }
            // Group the flags into events and repair them.
            let mut i = 0;
            while i < n {
                if !flag[i] {
                    i += 1;
                    continue;
                }
                let mut start = i;
                let mut end = i;
                while end + 1 < n {
                    let mut next = end + 1;
                    while next < n && next <= end + merge && !flag[next] {
                        next += 1;
                    }
                    if next < n && next <= end + merge && flag[next] {
                        end = next;
                    } else {
                        break;
                    }
                }
                i = end + 1;
                if o.detect_highpass_hz > 0.0 {
                    // Repair only the part of the ringing high-passed event that carries
                    // the click itself.
                    let peak = detect[start..=end]
                        .iter()
                        .fold(0.0f32, |m, v| m.max(v.abs()));
                    while start < end && detect[start].abs() < 0.2 * peak {
                        start += 1;
                    }
                    while end > start && detect[end].abs() < 0.2 * peak {
                        end -= 1;
                    }
                }
                if end - start + 1 > max_len {
                    continue;
                }
                let gs = start.saturating_sub(2);
                let gl = (end - start + 1 + 2 + o.order / 4).min(n - gs);
                if lsar_interpolate(x, gs, gl, (gl * 2).clamp(16, 48)) {
                    repaired += 1;
                }
            }
            job.report((pass * channels + ch + 1) as f64 / (passes * channels) as f64)?;
        }
    }
    Ok(repaired)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 48_000.0;

    /// Two sines and a little deterministic noise.
    fn music(n: usize) -> Vec<f32> {
        let mut r = crate::random::XorShift32::new(99);
        (0..n)
            .map(|i| {
                let t = i as f64 / SR;
                (0.4 * (2.0 * core::f64::consts::PI * 440.0 * t).sin()
                    + 0.2 * (2.0 * core::f64::consts::PI * 1250.0 * t).sin()) as f32
                    + 0.001 * r.next_bipolar()
            })
            .collect()
    }

    fn rms(a: &[f32]) -> f64 {
        (a.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>() / a.len() as f64).sqrt()
    }

    #[test]
    fn lpc_of_an_ar2_process_recovers_its_coefficients() {
        // x_t = 1.6 x_{t-1} - 0.8 x_{t-2} + noise: a = [1, -1.6, 0.8].
        let mut r = crate::random::XorShift32::new(7);
        let mut x = vec![0.0f32; 20_000];
        for t in 2..x.len() {
            x[t] = 1.6 * x[t - 1] - 0.8 * x[t - 2] + 0.1 * r.next_bipolar();
        }
        let a = compute_lpc(&x, 2);
        assert_eq!(a.len(), 3);
        assert_eq!(a[0], 1.0);
        assert!((a[1] + 1.6).abs() < 0.02, "{a:?}");
        assert!((a[2] - 0.8).abs() < 0.02, "{a:?}");
        // Order is clamped to n - 1.
        assert_eq!(compute_lpc(&[1.0, 0.5, 0.25], 10).len(), 3);
    }

    #[test]
    fn lsar_rebuilds_a_gap_in_tonal_audio() {
        let clean = music(8000);
        for gap in [16usize, 64, 240] {
            let mut x = clean.clone();
            let start = 4000;
            x[start..start + gap].fill(0.0);
            assert!(lsar_interpolate(&mut x, start, gap, 64));
            let err = rms(&x[start..start + gap]
                .iter()
                .zip(&clean[start..start + gap])
                .map(|(a, b)| a - b)
                .collect::<Vec<_>>());
            // At least 20 dB below the signal (a zero fill is 0 dB).
            let signal = rms(&clean[start..start + gap]);
            assert!(err < 0.1 * signal, "gap {gap}: error rms {err} vs {signal}");
            assert_eq!(x[..start], clean[..start], "outside the gap untouched");
        }
        // Not enough context: refused, signal untouched.
        let mut short = clean[..100].to_vec();
        let before = short.clone();
        assert!(!lsar_interpolate(&mut short, 10, 80, 64));
        assert_eq!(short, before);
        assert!(lsar_interpolate(&mut short, 10, 0, 64));
    }

    #[test]
    fn clicks_are_found_and_repaired_but_transients_longer_than_the_limit_stay() {
        let clean = music(48_000);
        let mut x = clean.clone();
        let clicks = [5_000usize, 17_000, 30_001];
        for &c in &clicks {
            x[c] += 0.8;
            x[c + 1] -= 0.5;
        }
        let mut audio = vec![x];
        let o = ClickOptions::for_flavour(ClickFlavour::Click, 1);
        assert_eq!((o.order, o.sensitivity, o.max_length_ms), (24, 5.0, 2.0));
        let n = repair_clicks(&mut audio, SR, &o, &mut Job::new()).unwrap();
        assert_eq!(n, clicks.len());
        for &c in &clicks {
            for i in c - 4..c + 8 {
                assert!(
                    (audio[0][i] - clean[i]).abs() < 0.01,
                    "sample {i}: {} vs {}",
                    audio[0][i],
                    clean[i]
                );
            }
        }
        // Clean audio: nothing to repair.
        let mut quiet = vec![clean.clone()];
        assert_eq!(
            repair_clicks(&mut quiet, SR, &o, &mut Job::new()).unwrap(),
            0
        );
        assert_eq!(quiet[0], clean);

        // A 4 ms burst is longer than the 2 ms limit: left alone.
        let mut burst = clean.clone();
        let mut r = crate::random::XorShift32::new(3);
        for s in &mut burst[20_000..20_192] {
            *s += 0.6 * r.next_bipolar();
        }
        let mut audio = vec![burst.clone()];
        repair_clicks(&mut audio, SR, &o, &mut Job::new()).unwrap();
        assert_eq!(audio[0][20_000..20_192], burst[20_000..20_192]);
    }

    #[test]
    fn slide_gives_plain_sums_at_every_length() {
        let taps = [0.3, -1.25, 0.7, 0.11, -0.9];
        let x: Vec<f64> = (0..200).map(|i| (i as f64 * 0.7).sin()).collect();
        for n in [0, 1, 7, 8, 9, 15, 16, 17, 31, 40, 100] {
            let mut out = vec![9.0; n];
            slide(&taps, &x[..n + taps.len() - 1], &mut out);
            for (i, out) in out.iter().enumerate() {
                let sum = (0..taps.len()).fold(0.0, |sum, k| sum + taps[k] * x[i + k]);
                assert_eq!(*out, sum, "{i} of {n}");
            }
        }
    }

    #[test]
    fn a_kept_factor_fills_every_gap_like_a_new_one() {
        let z: Vec<f64> = music(400).iter().map(|&v| f64::from(v)).collect();
        let ar = burg(&z, 24).0;
        let mut kept = Gaps::new(&ar);
        for (start, m, trust) in [
            (100, 3, None),
            (90, 60, None),
            (100, 7, Some(0.5)),
            (24, 61, None),
            (100, 7, None),
            (60, 200, Some(1e-3)),
            (60, 200, None),
        ] {
            let weights = trust.map(|trust| vec![trust; m]);
            let y = kept.fill(&z, start, m, weights.as_deref());
            assert!(y.is_some(), "{m} from {start}");
            assert_eq!(y, Gaps::new(&ar).fill(&z, start, m, weights.as_deref()));
        }
    }

    #[test]
    fn click_repair_is_the_same_on_any_number_of_threads() {
        let mut audio = vec![music(60_000), music(50_000), music(9_000)];
        for (ch, x) in audio.iter_mut().enumerate() {
            for c in (3_000 + 500 * ch..x.len()).step_by(7_919) {
                x[c] += 0.8;
                x[c + 1] -= 0.5;
            }
        }
        let o = ClickOptions::for_flavour(ClickFlavour::Click, 2);
        let repaired = |threads: usize| {
            let mut out = audio.clone();
            let mut job = Job {
                threads,
                ..Job::new()
            };
            let events = repair_clicks(&mut out, SR, &o, &mut job).unwrap();
            (events, out)
        };
        let (events, one) = repaired(1);
        assert!(events >= 12 && one != audio, "{events} events");
        assert!((events, one) == repaired(4), "threads change the result");
    }

    #[test]
    fn flavours_set_the_legacy_defaults() {
        let c = ClickOptions::for_flavour(ClickFlavour::Crackle, 0);
        assert_eq!(
            (c.order, c.sensitivity, c.max_length_ms, c.passes),
            (16, 6.5, 0.6, 2)
        );
        let m = ClickOptions::for_flavour(ClickFlavour::Mouth, 2);
        assert_eq!(
            (m.order, m.max_length_ms, m.detect_highpass_hz),
            (32, 3.0, 2500.0)
        );
    }

    /// Plucked bass notes (twelve partials each, a new one after `every` samples) over noise
    /// of the size `noise`.
    fn notes(n: usize, every: usize, noise: f64) -> Vec<f32> {
        let mut r = crate::random::XorShift32::new(11);
        (0..n)
            .map(|i| {
                let t = (i % every) as f64 / SR;
                let hz = [110.0, 146.8, 196.0, 164.8][(i / every) % 4];
                let note: f64 = (1..=12u32)
                    .map(|h| {
                        let h = f64::from(h);
                        0.35 / h
                            * (-t * (2.0 + 0.7 * h)).exp()
                            * (2.0 * core::f64::consts::PI * hz * h * t).sin()
                    })
                    .sum();
                (note + noise * f64::from(r.next_bipolar())) as f32
            })
            .collect()
    }

    /// A new note every half second, over faint noise.
    fn plucked(n: usize) -> Vec<f32> {
        notes(n, 24_000, 0.0005)
    }

    /// Hits of noise through eight low-passes at 4 kHz: a recording without highs.
    fn dull(n: usize) -> Vec<f32> {
        let mut r = crate::random::XorShift32::new(31);
        let mut y: Vec<f64> = (0..n)
            .map(|i| f64::from(r.next_bipolar()) * (-12.0 * (i % 12_000) as f64 / SR).exp())
            .collect();
        let pole = (-2.0 * core::f64::consts::PI * 4_000.0 / SR).exp();
        for _ in 0..8 {
            let mut last = 0.0f64;
            for v in &mut y {
                last = (1.0 - pole) * *v + pole * last;
                *v = last;
            }
        }
        let top = peak(&y);
        y.iter().map(|v| (0.5 * v / top) as f32).collect()
    }

    /// `x` with 3000 samples of digital silence cut into it after every 6001.
    fn cut(mut x: Vec<f32>) -> Vec<f32> {
        for start in (5_000..69_000).step_by(9_001) {
            x[start..start + 3_000].fill(0.0);
        }
        x
    }

    /// Samples in which `a` and `b` differ.
    fn differ(a: &[f32], b: &[f32]) -> usize {
        a.iter().zip(b).filter(|(a, b)| a != b).count()
    }

    const FLAVOURS: [ClickFlavour; 3] = [
        ClickFlavour::Click,
        ClickFlavour::Crackle,
        ClickFlavour::Mouth,
    ];

    /// A sung vowel: glottal pulses with vibrato and some breath through four resonances. Its
    /// pulses are the spikes a click detector must not take for clicks.
    fn voice(n: usize) -> Vec<f32> {
        use core::f64::consts::PI;
        let mut r = crate::random::XorShift32::new(12);
        let mut phase = 0.0f64;
        let mut y: Vec<f64> = (0..n)
            .map(|i| {
                phase += (130.0 + 6.0 * (2.0 * PI * 4.0 * i as f64 / SR).sin()) / SR;
                let pulse = if phase >= 1.0 {
                    phase -= 1.0;
                    1.0
                } else {
                    0.0
                };
                pulse + 0.004 * f64::from(r.next_bipolar())
            })
            .collect();
        for (hz, width) in [
            (500.0, 80.0),
            (1500.0, 120.0),
            (2500.0, 160.0),
            (3500.0, 200.0),
        ] {
            let radius = (-PI * width / SR).exp();
            let (c1, c2) = (2.0 * radius * (2.0 * PI * hz / SR).cos(), -radius * radius);
            let (mut a, mut b) = (0.0f64, 0.0f64);
            for v in &mut y {
                *v = (1.0 - c1 - c2) * *v + c1 * a + c2 * b;
                (a, b) = (*v, a);
            }
        }
        let top = peak(&y);
        y.iter().map(|v| (0.4 * v / top) as f32).collect()
    }

    /// Level of `clean` over that of the difference to `x` (dB).
    fn snr(clean: &[f32], x: &[f32]) -> f64 {
        let error: Vec<f32> = clean.iter().zip(x).map(|(a, b)| a - b).collect();
        20.0 * (rms(clean) / (rms(&error) + 1e-12)).log10()
    }

    fn repaired(x: &[f32], flavour: ClickFlavour) -> Vec<f32> {
        let mut audio = vec![x.to_vec()];
        let o = ClickOptions::for_flavour(flavour, 1);
        repair_clicks(&mut audio, SR, &o, &mut Job::new()).unwrap();
        audio.remove(0)
    }

    #[test]
    fn notes_and_glottal_pulses_are_not_clicks() {
        for (name, clean) in [
            ("plucked", plucked(72_000)),
            ("voice", voice(72_000)),
            ("eight notes a second", notes(72_000, 6_000, 0.0005)),
            ("clean notes", notes(72_000, 7_001, 0.000_05)),
            ("plucked, cut", cut(plucked(72_000))),
            ("voice, cut", cut(voice(72_000))),
        ] {
            for flavour in FLAVOURS {
                let y = repaired(&clean, flavour);
                assert_eq!(differ(&y, &clean), 0, "{name}, {flavour:?}");
            }
        }
    }

    /// Six pure tones without any noise: every step in them stands out from the error, but one
    /// 45 dB under the sound is not heard and stays. One of -30 dB goes.
    #[test]
    fn a_step_too_small_to_be_heard_stays() {
        let clean: Vec<f32> = (0..72_000)
            .map(|i| {
                let turn = 2.0 * core::f64::consts::PI * 220.0 * f64::from(i) / SR;
                let tones = (1..=6).map(|h| 0.2 / f64::from(h) * (f64::from(h) * turn).sin());
                tones.sum::<f64>() as f32
            })
            .collect();
        for flavour in FLAVOURS {
            for (db, stays) in [(-45.0f64, true), (-30.0, false)] {
                let mut x = clean.clone();
                for start in (5_000..70_000).step_by(8_009) {
                    x[start] += (rms(&clean) * 10f64.powf(db / 20.0)) as f32;
                }
                let y = repaired(&x, flavour);
                if stays {
                    assert_eq!(differ(&y, &x), 0, "{flavour:?}");
                } else {
                    let (before, after) = (snr(&clean, &x), snr(&clean, &y));
                    assert!(
                        after > before + 40.0,
                        "{flavour:?}: {before:.1} to {after:.1} dB"
                    );
                }
            }
        }
    }

    /// Clicks from one sample to 0.6 ms. The prototype gains at least 17 dB in every case (and
    /// 27 dB or more up to 15 samples).
    #[test]
    fn clicks_of_any_length_leave_notes_and_voices_cleaner() {
        for (name, clean) in [("plucked", plucked(72_000)), ("voice", voice(72_000))] {
            for len in [1usize, 5, 15, 30] {
                let mut r = crate::random::XorShift32::new(21);
                let mut x = clean.clone();
                for start in (3_000..70_000).step_by(4_001) {
                    x[start] += 0.15;
                    for j in 0..len {
                        x[start + j] += 0.3 * r.next_bipolar() * (1.0 - j as f32 / len as f32);
                    }
                }
                let (before, after) = (
                    snr(&clean, &x),
                    snr(&clean, &repaired(&x, ClickFlavour::Click)),
                );
                assert!(
                    after > before + 13.0,
                    "{name}, {len} samples: {before:.1} to {after:.1} dB"
                );
            }
        }
    }

    /// Without highs the prediction error of a click is far larger than the click, so its ends
    /// are easily missed. The prototype gains 79, 49 and 30 dB.
    #[test]
    fn clicks_come_off_a_sound_without_highs() {
        let clean = dull(72_000);
        for len in [1usize, 5, 15] {
            let mut r = crate::random::XorShift32::new(21);
            let mut x = clean.clone();
            for start in (3_000..70_000).step_by(4_001) {
                for s in &mut x[start..start + len] {
                    *s += 0.2 * r.next_bipolar();
                }
            }
            let (before, after) = (
                snr(&clean, &x),
                snr(&clean, &repaired(&x, ClickFlavour::Click)),
            );
            assert!(
                after > before + 20.0,
                "{len} samples: {before:.1} to {after:.1} dB"
            );
        }
    }

    /// Dense crackle: 1.x-style repair made plucked notes worse than the crackle did. The
    /// prototype gains 20 dB on both.
    #[test]
    fn crackle_comes_off_without_hurting_the_sound() {
        for (name, clean) in [("plucked", plucked(72_000)), ("voice", voice(72_000))] {
            let mut r = crate::random::XorShift32::new(22);
            let mut x = clean.clone();
            let (mut start, mut k) = (200, 0);
            while start < 71_500 {
                for s in &mut x[start..start + 1 + k % 3] {
                    *s += 0.12 * r.next_bipolar();
                }
                start += 150 + (200.0 * r.next_bipolar().abs()) as usize;
                k += 1;
            }
            let (before, after) = (
                snr(&clean, &x),
                snr(&clean, &repaired(&x, ClickFlavour::Crackle)),
            );
            assert!(
                after > before + 14.0,
                "{name}: {before:.1} to {after:.1} dB"
            );
        }
    }

    /// Pops of an old record ring for longer than the 0.6 ms that crackle may last. The
    /// prototype gains 24 dB.
    #[test]
    fn crackle_that_rings_on_comes_off() {
        let clean = plucked(72_000);
        let mut x = clean.clone();
        for (i, start) in (3_000..70_000).step_by(4_001).enumerate() {
            let size = if i % 2 == 0 { -0.3 } else { 0.3 };
            let turn = 2.0 * core::f64::consts::PI * (1200.0 + 150.0 * i as f64) / SR;
            for (j, s) in x[start..start + 90].iter_mut().enumerate() {
                let t = j as f64;
                *s += (size * (-t / 15.0).exp() * (turn * t).cos()) as f32;
            }
        }
        let y = repaired(&x, ClickFlavour::Crackle);
        let (before, after) = (snr(&clean, &x), snr(&clean, &y));
        assert!(after > before + 15.0, "{before:.1} to {after:.1} dB");
    }

    /// Adds seven lip smacks (a decaying 4.2 kHz ring) of the height `size` to `clean`, takes
    /// them off and returns the least gain (dB) at any of them.
    fn least_gain_at_a_lip_smack(clean: &[f32], size: f64) -> f64 {
        let mut x = clean.to_vec();
        let starts = (9_000..65_000).step_by(8_009);
        for start in starts.clone() {
            for (j, s) in x[start..start + 96].iter_mut().enumerate() {
                let t = j as f64;
                let ring = (2.0 * core::f64::consts::PI * 4200.0 / SR * t).sin();
                *s += (size * (-t / 18.0).exp() * ring) as f32;
            }
        }
        let y = repaired(&x, ClickFlavour::Mouth);
        starts
            .map(|start| {
                let at = start..start + 96;
                snr(&clean[at.clone()], &y[at.clone()]) - snr(&clean[at.clone()], &x[at])
            })
            .fold(f64::MAX, f64::min)
    }

    /// The prototype gains at least 27 dB on each.
    #[test]
    fn mouth_clicks_come_off_and_the_voice_under_them_stays() {
        let gain = least_gain_at_a_lip_smack(&voice(72_000), 0.3);
        assert!(gain > 15.0, "{gain:.1} dB");
    }

    /// Over the noise of a room the prediction error of a click cannot fall far. The prototype
    /// gains at least 25 dB on each.
    #[test]
    fn mouth_clicks_come_off_a_noisy_recording() {
        let mut r = crate::random::XorShift32::new(24);
        let clean: Vec<f32> = voice(72_000)
            .iter()
            .map(|v| v + 0.002 * r.next_bipolar())
            .collect();
        assert_eq!(differ(&repaired(&clean, ClickFlavour::Mouth), &clean), 0);
        let gain = least_gain_at_a_lip_smack(&clean, 0.1);
        assert!(gain > 12.0, "{gain:.1} dB");
    }

    /// Exact zeros inside a sound: 0.25, 0.8 and 1.9 ms. The prototype reaches 38, 25 and 12 dB
    /// inside the gaps, where the zeros themselves are at 0.
    #[test]
    fn lost_samples_are_filled_and_nothing_else_changes() {
        let clean = plucked(72_000);
        for (len, least) in [(12usize, 25.0), (40, 15.0), (90, 6.0)] {
            let mut lost = vec![false; clean.len()];
            for start in (5_000..70_000).step_by(6_007) {
                lost[start..start + len].fill(true);
            }
            let part = |x: &[f32], inside: bool| -> Vec<f32> {
                let picked = x.iter().zip(&lost).filter(|(_, l)| **l == inside);
                picked.map(|(v, _)| *v).collect()
            };
            let mut x = clean.clone();
            for (v, _) in x.iter_mut().zip(&lost).filter(|(_, l)| **l) {
                *v = 0.0;
            }
            let y = repaired(&x, ClickFlavour::Click);
            let after = snr(&part(&clean, true), &part(&y, true));
            assert!(after > least, "{len} samples: {after:.1} dB");
            assert_eq!(part(&y, false), part(&clean, false), "{len} samples");
        }
    }

    #[test]
    fn the_rests_of_a_gated_tone_are_not_lost_samples() {
        let clean: Vec<f32> = (0..72_000)
            .map(|i| {
                let t = f64::from(i) / SR;
                let open = (t * 200.0).fract() < 0.7;
                let tone = 0.3 * (2.0 * core::f64::consts::PI * 1000.0 * t).sin();
                if open { tone as f32 } else { 0.0 }
            })
            .collect();
        for flavour in FLAVOURS {
            let y = repaired(&clean, flavour);
            assert_eq!(differ(&y, &clean), 0, "{flavour:?}");
        }
    }

    /// Clicks every 8 to 17 ms in the digital silence before a note: they go, and the silence
    /// and the note stay as they are.
    #[test]
    fn clicks_in_silence_go_and_the_note_after_it_stays() {
        let mut clean = vec![0.0f32; 24_000];
        clean.extend(plucked(48_000));
        for flavour in FLAVOURS {
            for len in [1usize, 12] {
                let mut r = crate::random::XorShift32::new(25);
                let mut x = clean.clone();
                let mut start = 9_000;
                while start < 23_990 {
                    for s in &mut x[start..start + len] {
                        *s += 0.3 * r.next_bipolar();
                    }
                    start += 400 + (400.0 * r.next_bipolar().abs()) as usize;
                }
                let y = repaired(&x, flavour);
                let wrong = y[..24_000].iter().filter(|v| v.abs() > 0.003).count();
                assert!(wrong <= len, "{flavour:?}, {len}: {wrong} samples stay");
                assert_eq!(
                    differ(&y[24_000..], &clean[24_000..]),
                    0,
                    "{flavour:?}, {len}: the note"
                );
            }
        }
    }

    #[test]
    fn runs_of_zeros_are_told_from_rests_and_from_silence() {
        let mut x = vec![0.5f64; 4_000];
        for run in [0..20, 500..512, 1_000..1_100, 1_480..1_580, 3_900..4_000] {
            x[run].fill(0.0);
        }
        // Not the ones that begin or end the sound.
        let runs = zero_runs(&x, 8..200);
        assert_eq!(runs, [500..512, 1_000..1_100, 1_480..1_580]);
        let rests = |reach: usize| [0, 1, 2].map(|i| is_rest(&runs, i, reach));
        assert_eq!(rests(480), [false, true, true]);
        assert_eq!(rests(479), [false; 3]);
        let mut marked = vec![false; x.len()];
        assert!(is_inside_sound(&x, &marked, &runs[0], 240));
        marked[380..500].fill(true);
        assert!(is_inside_sound(&x, &marked, &runs[0], 240));
        marked[379] = true;
        assert!(!is_inside_sound(&x, &marked, &runs[0], 240));
    }

    #[test]
    fn the_body_of_a_click_leaves_its_ring_out() {
        assert_eq!(body_length(&[]), 0);
        assert_eq!(body_length(&[0.0, 0.0, 1.0, 0.0]), 1);
        assert_eq!(body_length(&[0.1, 1.0, -1.0, 1.0, 0.2, 0.1]), 3);
        // exp(-t / 10) holds nine tenths of its energy in the first 5 ln(10) samples.
        let ring: Vec<f64> = (0..200).map(|t| (-0.1 * f64::from(t)).exp()).collect();
        assert_eq!(body_length(&ring), 12);
    }

    /// Noise cannot be predicted; the continuation must not fade it out in the middle of a
    /// long gap.
    #[test]
    fn a_long_fill_keeps_the_level_of_noise() {
        let mut r = crate::random::XorShift32::new(5);
        let clean: Vec<f32> = (0..48_000).map(|_| 0.1 * r.next_bipolar()).collect();
        for gap in [3840usize, 24_000] {
            let mut x = clean.clone();
            x[12_000..12_000 + gap].fill(0.0);
            assert!(ar_extrapolate_fill(&mut x, 12_000, gap, 1024, 16_800));
            for (i, part) in x[12_000..12_000 + gap].chunks(gap / 3).enumerate() {
                let db = 20.0 * (rms(part) / rms(&clean)).log10();
                assert!(db.abs() < 2.0, "{gap} samples, third {i}: {db:.2} dB");
            }
            let mut again = clean.clone();
            again[12_000..12_000 + gap].fill(0.0);
            assert!(ar_extrapolate_fill(&mut again, 12_000, gap, 1024, 16_800));
            assert_eq!(again, x, "the same every time");
        }
    }
}
