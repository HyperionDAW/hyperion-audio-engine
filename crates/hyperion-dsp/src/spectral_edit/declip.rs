//! Clipping repair: samples at or above the clip level are rebuilt by least-squares
//! autoregressive interpolation, with the constraint that a rebuilt sample lies beyond the
//! clip level on its original side (the true waveform went at least that far).
//!
//! The AR model is estimated with the covariance method from the unclipped samples around
//! each stretch. Neighbouring clipped runs closer than the model order are solved together.

use super::{Job, SpectralError, db_to_gain};

/// Longest group of samples rebuilt in one solve; longer ones are left alone.
pub const MAX_GROUP_SAMPLES: usize = 8192;
/// Samples per block of AR coefficients.
const COEFF_BLOCK: usize = 4096;
/// Extra samples either side of a block used to estimate its coefficients.
const COEFF_MARGIN: usize = 2048;
/// Wider margin tried when the first estimate has too few clean samples.
const COEFF_WIDE_MARGIN: usize = 16_384;
/// Constraint passes (pin samples that came back inside the clip level, solve again).
const CONSTRAINT_PASSES: usize = 4;

/// Settings of [`declip`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DeclipOptions {
    /// Find the clip level from the peak (when the peak is held for 3 samples or more).
    pub auto_threshold: bool,
    /// Clip level in dBFS when not automatic.
    pub threshold_db: f32,
    /// 0 fast, 1 standard, 2 best: AR order 20, 32 or 44.
    pub quality: usize,
    /// Gain applied to the whole result (rebuilt peaks go above the old clip level).
    pub makeup_db: f32,
}

impl Default for DeclipOptions {
    fn default() -> Self {
        Self {
            auto_threshold: true,
            threshold_db: -0.3,
            quality: 1,
            makeup_db: -3.0,
        }
    }
}

impl DeclipOptions {
    /// AR model order for the quality setting.
    pub fn order(&self) -> usize {
        20 + 12 * self.quality.min(2)
    }
}

/// Repairs clipped stretches in every channel of `audio`. Returns the number of clipped
/// runs found.
///
/// # Errors
/// [`SpectralError::Cancelled`].
pub fn declip(
    audio: &mut [Vec<f32>],
    o: &DeclipOptions,
    job: &mut Job<'_>,
) -> Result<usize, SpectralError> {
    let order = o.order();
    let makeup = db_to_gain(o.makeup_db);
    let channels = audio.len();
    let mut found = 0;
    for (ch, x) in audio.iter_mut().enumerate() {
        if let Some(level) = clip_level(x, o) {
            let clipped = clipped_mask(x, level);
            let runs = runs_of(&clipped);
            found += runs.len();
            let mut coeffs = CoefficientCache::default();
            for group in groups_of(&runs, order) {
                job.check()?;
                if group.end - group.start > MAX_GROUP_SAMPLES {
                    continue;
                }
                let Some(a) = coeffs.at(x, &clipped, group.start, order) else {
                    continue;
                };
                rebuild_group(x, &clipped, group, &a, level);
            }
        }
        x.iter_mut().for_each(|v| *v *= makeup);
        job.report((ch + 1) as f64 / channels.max(1) as f64)?;
    }
    Ok(found)
}

/// The clip level of a channel, or `None` when there is nothing to repair.
fn clip_level(x: &[f32], o: &DeclipOptions) -> Option<f32> {
    if !o.auto_threshold {
        return Some(db_to_gain(o.threshold_db));
    }
    let peak = x.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    if peak <= 0.0 {
        return None;
    }
    let (mut run, mut longest) = (0usize, 0usize);
    for v in x {
        run = if v.abs() >= peak * 0.999 { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    (longest >= 3).then_some(peak * 0.99)
}

/// Samples at or above `level`, without lone ones (a single sample at the peak is a peak).
fn clipped_mask(x: &[f32], level: f32) -> Vec<bool> {
    let raw: Vec<bool> = x.iter().map(|v| v.abs() >= level).collect();
    (0..raw.len())
        .map(|i| raw[i] && ((i > 0 && raw[i - 1]) || raw.get(i + 1).copied().unwrap_or(false)))
        .collect()
}

fn runs_of(mask: &[bool]) -> Vec<core::ops::Range<usize>> {
    let mut runs = Vec::new();
    let mut i = 0;
    while i < mask.len() {
        if mask[i] {
            let s = i;
            while i < mask.len() && mask[i] {
                i += 1;
            }
            runs.push(s..i);
        } else {
            i += 1;
        }
    }
    runs
}

/// Runs whose clean gap is shorter than `order` are joined into one group.
fn groups_of(runs: &[core::ops::Range<usize>], order: usize) -> Vec<core::ops::Range<usize>> {
    let mut groups: Vec<core::ops::Range<usize>> = Vec::new();
    for r in runs {
        match groups.last_mut() {
            Some(g) if r.start - g.end < order => g.end = r.end,
            _ => groups.push(r.clone()),
        }
    }
    groups
}

/// AR coefficients per block of [`COEFF_BLOCK`] samples, computed on demand.
#[derive(Default)]
struct CoefficientCache {
    blocks: Vec<(usize, Option<Vec<f64>>)>,
}

impl CoefficientCache {
    fn at(&mut self, x: &[f32], clipped: &[bool], sample: usize, order: usize) -> Option<Vec<f64>> {
        let block = sample / COEFF_BLOCK;
        if let Some((_, a)) = self.blocks.iter().find(|(b, _)| *b == block) {
            return a.clone();
        }
        let start = block * COEFF_BLOCK;
        let end = (start + COEFF_BLOCK).min(x.len());
        let a = covariance_lpc(
            x,
            clipped,
            start.saturating_sub(COEFF_MARGIN),
            (end + COEFF_MARGIN).min(x.len()),
            order,
        )
        .or_else(|| {
            covariance_lpc(
                x,
                clipped,
                start.saturating_sub(COEFF_WIDE_MARGIN),
                (end + COEFF_WIDE_MARGIN).min(x.len()),
                order,
            )
        });
        self.blocks.push((block, a.clone()));
        a
    }
}

/// Prediction-error filter `[1, a1 .. ap]` fitted by least squares over every position in
/// `lo..hi` whose current and `order` previous samples are all unclipped. `None` when there
/// are too few such positions or the system is singular.
pub(crate) fn covariance_lpc(
    x: &[f32],
    clipped: &[bool],
    lo: usize,
    hi: usize,
    order: usize,
) -> Option<Vec<f64>> {
    let p = order;
    let mut phi = vec![0.0f64; p * p];
    let mut psi = vec![0.0f64; p];
    let mut used = 0usize;
    // Count of clipped samples in the sliding span t-p..=t.
    let mut dirty = 0usize;
    for t in lo..hi {
        if clipped[t] {
            dirty += 1;
        }
        if t > lo + p && clipped[t - p - 1] {
            dirty -= 1;
        }
        if t < lo + p || dirty > 0 {
            continue;
        }
        used += 1;
        let xt = f64::from(x[t]);
        for i in 0..p {
            let xi = f64::from(x[t - 1 - i]);
            psi[i] += xt * xi;
            for j in 0..=i {
                phi[i * p + j] += xi * f64::from(x[t - 1 - j]);
            }
        }
    }
    if used < 2 * p {
        return None;
    }
    for i in 0..p {
        for j in 0..i {
            phi[j * p + i] = phi[i * p + j];
        }
    }
    let trace: f64 = (0..p).map(|i| phi[i * p + i]).sum();
    if trace <= 0.0 {
        return None;
    }
    for i in 0..p {
        phi[i * p + i] += 1e-9 * trace / p as f64;
    }
    // x_t ≈ Σ c_i x_{t-1-i}; the error filter is [1, -c].
    let c = solve_dense_spd(&mut phi, &psi, p)?;
    let mut a = Vec::with_capacity(p + 1);
    a.push(1.0);
    a.extend(c.iter().map(|v| -v));
    Some(a)
}

/// Solves `m · v = rhs` for a symmetric positive definite `n × n` row-major `m` (destroyed).
fn solve_dense_spd(m: &mut [f64], rhs: &[f64], n: usize) -> Option<Vec<f64>> {
    for j in 0..n {
        let mut d = m[j * n + j];
        for k in 0..j {
            d -= m[j * n + k] * m[j * n + k];
        }
        if d <= 0.0 || !d.is_finite() {
            return None;
        }
        let d = d.sqrt();
        m[j * n + j] = d;
        for i in j + 1..n {
            let mut s = m[i * n + j];
            for k in 0..j {
                s -= m[i * n + k] * m[j * n + k];
            }
            m[i * n + j] = s / d;
        }
    }
    let mut y = rhs.to_vec();
    for i in 0..n {
        for k in 0..i {
            y[i] -= m[i * n + k] * y[k];
        }
        y[i] /= m[i * n + i];
    }
    for i in (0..n).rev() {
        for k in i + 1..n {
            y[i] -= m[k * n + i] * y[k];
        }
        y[i] /= m[i * n + i];
    }
    Some(y)
}

/// Rebuilds the clipped samples of `group` under the clip-level constraint.
fn rebuild_group(
    x: &mut [f32],
    clipped: &[bool],
    group: core::ops::Range<usize>,
    a: &[f64],
    level: f32,
) {
    let p = a.len() - 1;
    let lo = group.start.saturating_sub(3 * p);
    let hi = (group.end + 3 * p).min(x.len());
    let sign: Vec<f32> = (group.clone())
        .map(|i| if x[i] < 0.0 { -1.0 } else { 1.0 })
        .collect();
    let mut unknown: Vec<usize> = group.clone().filter(|&i| clipped[i]).collect();
    // Clipped samples start at the clip level on their side.
    for &i in &unknown {
        x[i] = sign[i - group.start] * level;
    }
    for _ in 0..CONSTRAINT_PASSES {
        if unknown.is_empty() {
            break;
        }
        let Some(values) = solve_unknowns(x, lo, hi, &unknown, a) else {
            return;
        };
        let mut pinned = Vec::new();
        for (k, &i) in unknown.iter().enumerate() {
            let s = sign[i - group.start];
            let v = values[k] as f32;
            if !v.is_finite() || v * s < level {
                x[i] = s * level;
                pinned.push(i);
            } else {
                x[i] = v;
            }
        }
        if pinned.is_empty() {
            break;
        }
        unknown.retain(|i| !pinned.contains(i));
    }
    for i in group {
        if clipped[i] {
            let s = if x[i] < 0.0 { -1.0 } else { 1.0 };
            x[i] = s * x[i].abs().clamp(level, 4.0 * level);
        }
    }
}

/// Least-squares values of the samples at `unknown` (sorted) in `x[lo..hi]` that minimise
/// the prediction error of filter `a` over the window; the other samples are fixed.
fn solve_unknowns(
    x: &[f32],
    lo: usize,
    hi: usize,
    unknown: &[usize],
    a: &[f64],
) -> Option<Vec<f64>> {
    let p = a.len() - 1;
    let n = unknown.len();
    let band = p;
    // Banded normal matrix: row i keeps columns i-band..=i.
    let mut m = vec![0.0f64; n * (band + 1)];
    let mut rhs = vec![0.0f64; n];
    let is_unknown = |s: usize| unknown.binary_search(&s).ok();
    let mut terms: Vec<(usize, f64)> = Vec::with_capacity(p + 1);
    for t in lo + p..hi {
        terms.clear();
        let mut known = 0.0f64;
        for (k, &ak) in a.iter().enumerate() {
            let s = t - k;
            match is_unknown(s) {
                Some(u) => terms.push((u, ak)),
                None => known += ak * f64::from(x[s]),
            }
        }
        for (ti, &(ui, ai)) in terms.iter().enumerate() {
            rhs[ui] -= ai * known;
            for &(uj, aj) in &terms[..=ti] {
                let (r, c) = if ui >= uj { (ui, uj) } else { (uj, ui) };
                m[r * (band + 1) + (band - (r - c))] += ai * aj;
            }
        }
    }
    // Banded Cholesky.
    for i in 0..n {
        for j in i.saturating_sub(band)..=i {
            let mut s = m[i * (band + 1) + (band - (i - j))];
            for k in i.saturating_sub(band).max(j.saturating_sub(band))..j {
                s -= m[i * (band + 1) + (band - (i - k))] * m[j * (band + 1) + (band - (j - k))];
            }
            if i == j {
                if s <= 0.0 || !s.is_finite() {
                    return None;
                }
                m[i * (band + 1) + band] = s.sqrt();
            } else {
                m[i * (band + 1) + (band - (i - j))] = s / m[j * (band + 1) + band];
            }
        }
    }
    let mut y = rhs;
    for i in 0..n {
        for k in i.saturating_sub(band)..i {
            y[i] -= m[i * (band + 1) + (band - (i - k))] * y[k];
        }
        y[i] /= m[i * (band + 1) + band];
    }
    for i in (0..n).rev() {
        for k in i + 1..(i + band + 1).min(n) {
            y[i] -= m[k * (band + 1) + (band - (k - i))] * y[k];
        }
        y[i] /= m[i * (band + 1) + band];
    }
    Some(y)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use super::*;

    fn music(n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| {
                let t = i as f64 / 48_000.0;
                (0.7 * (core::f64::consts::TAU * 220.0 * t).sin()
                    + 0.3 * (core::f64::consts::TAU * 330.0 * t).sin()) as f32
            })
            .collect()
    }

    #[test]
    fn clipped_peaks_are_rebuilt_close_to_the_original() {
        let clean = music(9_600);
        let clipped: Vec<f32> = clean.iter().map(|v| v.clamp(-0.8, 0.8)).collect();
        let mut audio = vec![clipped.clone()];
        let o = DeclipOptions {
            makeup_db: 0.0,
            ..DeclipOptions::default()
        };
        let runs = declip(&mut audio, &o, &mut Job::new()).unwrap();
        assert!(runs > 4, "{runs}");
        let err = |a: &[f32]| {
            a.iter()
                .zip(&clean)
                .map(|(x, c)| (x - c).abs())
                .fold(0.0f32, f32::max)
        };
        let before = err(&clipped);
        let after = err(&audio[0]);
        assert!(after < before * 0.25, "before {before} after {after}");
        // Rebuilt samples stay beyond the clip level on their side.
        let level = 0.8 * 0.99;
        for (i, v) in audio[0].iter().enumerate() {
            if clipped[i].abs() >= 0.8 {
                assert!(
                    v.abs() >= level - 1e-6 && v.signum() == clipped[i].signum(),
                    "{i} {v}"
                );
            }
        }
    }

    #[test]
    fn audio_without_flat_peaks_only_gets_the_makeup_gain() {
        // Noise: its peak is a single sample, nothing is held at the top.
        let mut r = crate::random::XorShift32::new(2);
        let clean: Vec<f32> = (0..4_800).map(|_| 0.5 * r.next_bipolar()).collect();
        let mut audio = vec![clean.clone()];
        let runs = declip(&mut audio, &DeclipOptions::default(), &mut Job::new()).unwrap();
        assert_eq!(runs, 0);
        let g = db_to_gain(-3.0);
        assert!(
            audio[0]
                .iter()
                .zip(&clean)
                .all(|(a, c)| (a - c * g).abs() < 1e-6)
        );
    }

    #[test]
    fn the_covariance_fit_predicts_a_sine() {
        let x = music(4_000);
        let a = covariance_lpc(&x, &vec![false; x.len()], 0, x.len(), 8).unwrap();
        let err: f64 = (100..4_000)
            .map(|t| {
                (0..=8)
                    .map(|k| a[k] * f64::from(x[t - k]))
                    .sum::<f64>()
                    .abs()
            })
            .fold(0.0, f64::max);
        assert!(err < 1e-3, "{err}");
        assert_eq!(DeclipOptions::default().order(), 32);
    }
}
