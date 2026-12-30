//! The sound missing in a gap, from both sides of it, and the sound beside a marked place
//! carried on into that place.
//!
//! A gap of up to [`LONGEST`] samples is filled by least squares (Janssen et al.): the samples
//! that leave the smallest prediction error in every row that touches the gap. The model has
//! not seen those rows, so the error left in them tells how far the fill may be off. Two models
//! answer, one from the sound close by (speech) and one of higher order from further away
//! (notes, chords); the smaller its expected error, the more a model counts.
//!
//! Least squares gives the mean of all likely sounds, and that is silence where nothing can be
//! foretold (breath, hiss, cymbals). Noise with the spectrum of the model, less the model's own
//! fill of it, puts that part back without a step at the edges (random sampling, Godsill and
//! Rayner, *Digital Audio Restoration*).

use core::f64::consts::PI;
use core::ops::Range;

use realfft::RealFftPlanner;

use crate::random::XorShift32;
use crate::spectral_edit::{Job, SpectralError};

use super::{ArModel, ar_extrapolate_fill, burg, dot, fit_ar, lsar_interpolate, rms};

/// The order of a model of both sides, and the samples each side it learns from.
struct Sight {
    order: usize,
    context: usize,
}

/// Speech changes within some 30 ms.
const NEAR: Sight = Sight {
    order: 384,
    context: 1536,
};
/// Notes and chords have partials so close together that they take a longer look.
const FAR: Sight = Sight {
    order: 1024,
    context: 2560,
};
/// Keeps the model of a clean tone solvable without damping its partials.
const RIDGE: f64 = 1e-6;
/// Longest gap the two models fill (160 ms at 48 kHz). Every longer one is continued from both
/// sides, which costs less and is as good there.
const LONGEST: usize = 7680;
/// Order of the continuation of a long gap, and the audio each side it learns from (seconds).
const LONG_ORDER: usize = 1024;
const LONG_CONTEXT_SECONDS: f64 = 0.175;
/// Longest gap for the plain fill of order [`PLAIN_ORDER`] when a side is too short for the
/// others.
const PLAIN_LONGEST: usize = 4096;
const PLAIN_ORDER: usize = 64;
/// By how much a mark may miss the edge of the damage (seconds).
const MISS_SECONDS: f64 = 0.0005;
/// Order of the model that carries the sound beside a place on into it, and the samples it
/// learns from.
const CARRY_ORDER: usize = 256;
const CARRY_CONTEXT: usize = 2048;

/// How much of the sound that cannot be foretold comes back into a gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Noise {
    /// None in a gap of 20 ms, where it only leads away from the truth, all of it from 60 ms
    /// on; in sound that is mostly noise all of it at any length.
    ByLength,
    /// All of it.
    Full,
}

fn wide(x: &[f32]) -> Vec<f64> {
    x.iter().map(|&v| f64::from(v)).collect()
}

fn reversed(x: &[f64]) -> Vec<f64> {
    x.iter().rev().copied().collect()
}

/// The model of the sound on both sides of `gap` in `z`, without the `skip` samples right
/// beside it. The order shrinks with the audio there is; `None` with too little of it.
fn model_of_sides(z: &[f64], gap: &Range<usize>, sight: &Sight, skip: usize) -> Option<ArModel> {
    let left_end = gap.start.checked_sub(skip)?;
    let right_start = gap.end + skip;
    let from = left_end.saturating_sub(sight.context);
    let to = (right_start + sight.context).min(z.len());
    let have = left_end - from + to.checked_sub(right_start)?;
    let order = sight
        .order
        .min(sight.order * have / (2 * sight.context).max(1));
    // Both sides must reach the rows of the gap, or the fill would be a one-sided guess.
    if order < 8 || left_end < order || z.len() - right_start < order {
        return None;
    }
    fit_ar(z, &[(from, left_end), (right_start, to)], order, RIDGE)
}

/// How many of the last `reach` samples of `x`, which ends at a mark, belong to the damage:
/// all from the first one on that the model cannot explain. What it misses by in the sound
/// before them sets the limit, with the pulses of a voice or a string in it.
fn misfit(x: &[f64], ar: &ArModel, reach: usize) -> usize {
    /// Samples before the last ones whose largest error counts, and those whose level does.
    const PEAK: usize = 1440;
    const USUAL: usize = 480;
    let n = x.len().saturating_sub(ar.order()).min(reach + PEAK);
    if n <= reach {
        return 0;
    }
    let error = ar.error(x, x.len() - n, x.len());
    let (before, last) = error.split_at(n - reach);
    let usual = rms(&before[before.len().saturating_sub(USUAL)..]);
    let peak = before.iter().fold(0.0f64, |m, e| m.max(e.abs()));
    let limit = (8.0 * usual).max(1.2 * peak).max(1e-4);
    last.iter()
        .position(|e| e.abs() > limit)
        .map_or(0, |i| reach - i)
}

/// `mark` with the samples right beside it that do not belong to the sound around (at most half
/// a millisecond a side): a mark that ends a sample too early leaves a click there, and the
/// models would take the rest of the damage for sound.
pub(crate) fn widened(x: &[f32], mark: &Range<usize>, sample_rate: f64) -> Range<usize> {
    if mark.is_empty() {
        return mark.clone();
    }
    let miss = (MISS_SECONDS * sample_rate).round() as usize;
    let reach = NEAR.context + miss;
    let mut z = wide(&x[mark.start.saturating_sub(reach)..mark.start]);
    let at = z.len();
    z.extend(wide(&x[mark.end..(mark.end + reach).min(x.len())]));
    let Some(ar) = model_of_sides(&z, &(at..at), &NEAR, miss) else {
        return mark.clone();
    };
    let before = misfit(&z[..at], &ar, miss);
    let after = misfit(&reversed(&z[at..]), &ar, miss);
    mark.start - before..mark.end + after
}

/// Solves `T y = b` for the symmetric Toeplitz matrix `T` with the first column `column` (0
/// beyond its end) by Levinson's recursion. Also returns the trace of the inverse of `T`, which
/// follows from the last predictor (Gohberg and Semencul). `None` when `T` is not positive
/// definite.
pub(crate) fn solve_toeplitz(column: &[f64], b: &[f64]) -> Option<(Vec<f64>, f64)> {
    let n = b.len();
    let mut power = *column.first()?;
    if n == 0 || power <= 0.0 || !power.is_finite() {
        return None;
    }
    let reach = column.len() - 1;
    let lags = reversed(column);
    let mut predictor = vec![0.0f64; n];
    let mut y = vec![0.0f64; n];
    predictor[0] = 1.0;
    y[0] = b[0] / power;
    for i in 1..n {
        let from = i.saturating_sub(reach);
        let lags = &lags[reach - (i - from)..reach];
        let k = -dot(&predictor[from..i], lags) / power;
        let missing = b[i] - dot(&y[from..i], lags);
        power *= 1.0 - k * k;
        if power <= 0.0 || !power.is_finite() {
            return None;
        }
        // The predictor plus `k` times itself reversed, in place: both ends towards the middle.
        let half = i.div_ceil(2);
        let odd = (i + 1) % 2;
        let (head, tail) = predictor[..=i].split_at_mut(half + odd);
        if odd == 1 {
            head[half] *= 1.0 + k;
        }
        for (a, z) in head[..half].iter_mut().zip(tail.iter_mut().rev()) {
            let (a0, z0) = (*a, *z);
            *a = a0 + k * z0;
            *z = z0 + k * a0;
        }
        let share = missing / power;
        for (v, a) in y[..=i].iter_mut().zip(predictor[..=i].iter().rev()) {
            *v += share * a;
        }
    }
    let trace: f64 = predictor
        .iter()
        .enumerate()
        .map(|(j, a)| (n as f64 - 2.0 * j as f64) * a * a)
        .sum();
    Some((y, trace / power))
}

/// The samples of `gap` that fit the model best given the sound on both sides of it (as many
/// samples as the order is high), and the energy of the error to expect of them.
fn across(z: &[f64], gap: &Range<usize>, ar: &ArModel) -> Option<(Vec<f64>, f64)> {
    let p = ar.order();
    let m = gap.len();
    let mut near = z.get(gap.start.checked_sub(p)?..gap.end + p)?.to_vec();
    near[p..p + m].fill(0.0);
    let known = ar.error(&near, p, near.len());
    let b: Vec<f64> = known.windows(p + 1).map(|e| -dot(&ar.fwd, e)).collect();
    let mut column: Vec<f64> = (0..=p)
        .map(|lag| dot(&ar.fwd[..=p - lag], &ar.fwd[lag..]))
        .collect();
    column[0] *= 1.0 + 1e-9;
    let (fill, trace) = solve_toeplitz(&column, &b)?;
    if !fill.iter().all(|v| v.is_finite()) {
        return None;
    }
    near[p..p + m].copy_from_slice(&fill);
    let left = ar.error(&near, p, near.len());
    // The m free samples took their share: p rows carry what is left.
    Some((fill, dot(&left, &left) / p as f64 * trace))
}

/// Level of what the model could not foretell in the last 20 ms (at 48 kHz) of `x`.
fn error_level(x: &[f64], ar: &ArModel) -> f64 {
    let n = x.len().saturating_sub(ar.order()).min(960);
    rms(&ar.error(x, x.len() - n, x.len()))
}

/// What the fill of `gap` by the model leaves out: noise with the spectrum of the model, less
/// the model's own fill of that noise (so it starts and ends without a step), at a level that
/// goes from that of the left side to that of the right. A fixed seed, so a render repeats
/// exactly.
fn texture(z: &[f64], gap: &Range<usize>, ar: &ArModel) -> Option<Vec<f64>> {
    let p = ar.order();
    let m = gap.len();
    let size = (4 * p + m).next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let forward = planner.plan_fft_forward(size);
    let inverse = planner.plan_fft_inverse(size);
    // Uniform numbers of unit variance; the spectrum of the model makes them bell-shaped.
    let mut random = XorShift32::new(0x2f6e_2b1d);
    let mut noise: Vec<f64> = (0..size)
        .map(|_| 3.0f64.sqrt() * f64::from(random.next_bipolar()))
        .collect();
    let mut whitener = vec![0.0f64; size];
    whitener[..=p].copy_from_slice(&ar.fwd);
    let mut spectrum = forward.make_output_vec();
    let mut response = forward.make_output_vec();
    forward.process(&mut noise, &mut spectrum).ok()?;
    forward.process(&mut whitener, &mut response).ok()?;
    for (s, r) in spectrum.iter_mut().zip(&response) {
        *s /= r.norm().max(1e-6) * size as f64;
    }
    inverse.process(&mut spectrum, &mut noise).ok()?;
    let (foretold, _) = across(&noise, &(p..p + m), ar)?;
    let left = (error_level(&z[..gap.start], ar) + 1e-9).ln();
    let right = (error_level(&reversed(&z[gap.end..]), ar) + 1e-9).ln();
    Some(
        noise[p..p + m]
            .iter()
            .zip(&foretold)
            .enumerate()
            .map(|(i, (v, f))| {
                let at = (i as f64 + 0.5) / m as f64;
                (v - f) * ((1.0 - at) * left + at * right).exp()
            })
            .collect(),
    )
}

/// The share of `noise` that goes on top of `fill` ([`Noise::ByLength`]).
fn noise_share(fill: &[f64], noise: &[f64], sample_rate: f64) -> f64 {
    let (tonal, noisy) = (dot(fill, fill), dot(noise, noise));
    let by_length = (fill.len() as f64 / sample_rate - 0.02) / 0.04;
    let by_kind = (noisy / (noisy + tonal + 1e-20) - 0.5) / 0.4;
    by_length.max(by_kind).clamp(0.0, 1.0)
}

/// The samples of `gap` in `z` from both models, with the noise they cannot foretell. `None`
/// when neither has enough sound to learn from.
fn from_both_models(
    z: &[f64],
    gap: &Range<usize>,
    sample_rate: f64,
    noise: Noise,
    job: &Job<'_>,
) -> Result<Option<Vec<f64>>, SpectralError> {
    let mut fill = vec![0.0f64; gap.len()];
    let mut sum = 0.0;
    let mut best: Option<(f64, ArModel)> = None;
    for sight in [&NEAR, &FAR] {
        job.check()?;
        let Some(ar) = model_of_sides(z, gap, sight, 0) else {
            continue;
        };
        job.check()?;
        let Some((samples, error)) = across(z, gap, &ar) else {
            continue;
        };
        let weight = 1.0 / (error + 1e-20);
        for (f, s) in fill.iter_mut().zip(&samples) {
            *f += weight * s;
        }
        sum += weight;
        if best.as_ref().is_none_or(|(w, _)| weight > *w) {
            best = Some((weight, ar));
        }
    }
    let Some((_, ar)) = best else {
        return Ok(None);
    };
    fill.iter_mut().for_each(|v| *v /= sum);
    job.check()?;
    if let Some(extra) = texture(z, gap, &ar) {
        let share = match noise {
            Noise::ByLength => noise_share(&fill, &extra, sample_rate),
            Noise::Full => 1.0,
        };
        for (f, e) in fill.iter_mut().zip(&extra) {
            *f += share * e;
        }
    }
    Ok(Some(fill))
}

/// Whether `fill` is far louder than the sound on both sides of `gap`: a model that learned
/// from damage beside the gap.
fn bursts(fill: &[f64], x: &[f32], gap: &Range<usize>) -> bool {
    let near = gap.len().max(480);
    let left = rms(&wide(&x[gap.start.saturating_sub(near)..gap.start]));
    let right = rms(&wide(&x[gap.end..(gap.end + near).min(x.len())]));
    rms(fill) > 2.0 * left.max(right) + 1e-6
}

/// Replaces `x[mark]` (with what lies beside it and does not belong to the sound, see
/// [`widened`]) by what the sound on both sides leads to expect, clamped to `±4`. `false`
/// (audio untouched) when there is too little sound around.
///
/// # Errors
/// [`SpectralError::Cancelled`].
pub(crate) fn fill_gap(
    x: &mut [f32],
    mark: &Range<usize>,
    sample_rate: f64,
    noise: Noise,
    job: &Job<'_>,
) -> Result<bool, SpectralError> {
    if mark.is_empty() {
        return Ok(true);
    }
    let gap = widened(x, mark, sample_rate);
    if gap.len() <= LONGEST {
        let from = gap.start.saturating_sub(FAR.context);
        let z = wide(&x[from..(gap.end + FAR.context).min(x.len())]);
        let inner = gap.start - from..gap.end - from;
        if let Some(mut fill) = from_both_models(&z, &inner, sample_rate, noise, job)? {
            fill.iter_mut().for_each(|v| *v = v.clamp(-4.0, 4.0));
            if !bursts(&fill, x, &gap) {
                for (s, v) in x[gap].iter_mut().zip(&fill) {
                    *s = *v as f32;
                }
                return Ok(true);
            }
        }
    }
    job.check()?;
    let context = (LONG_CONTEXT_SECONDS * sample_rate).round() as usize;
    // Close to the start or end of the audio one side is short; the plain fill needs less.
    Ok(
        ar_extrapolate_fill(x, gap.start, gap.len(), LONG_ORDER, context)
            || (gap.len() <= PLAIN_LONGEST
                && lsar_interpolate(x, gap.start, gap.len(), PLAIN_ORDER)),
    )
}

/// The sound before a place carried on into it, and the sound after it carried on backwards:
/// index 0 is the sample right at the edge. Empty on a side without sound to learn from.
#[derive(Debug)]
pub(crate) struct Carried {
    pub(crate) before: Vec<f64>,
    pub(crate) after: Vec<f64>,
}

impl Carried {
    /// Carries the sound around `place` in `x` on for `length` samples.
    pub(crate) fn new(x: &[f32], place: &Range<usize>, length: usize) -> Self {
        let before = wide(&x[place.start.saturating_sub(CARRY_CONTEXT)..place.start]);
        let after = wide(&x[place.end..(place.end + CARRY_CONTEXT).min(x.len())]);
        Self {
            before: carry_on(before, length),
            after: carry_on(reversed(&after), length),
        }
    }
}

/// The next `length` samples of `sound` by a Burg model: a stable one, so they never grow.
fn carry_on(sound: Vec<f64>, length: usize) -> Vec<f64> {
    let order = CARRY_ORDER.min(sound.len() / 4);
    if order < 8 {
        return Vec::new();
    }
    let (ar, _) = burg(&sound, order);
    let known = sound.len();
    let mut y = sound;
    y.reserve(length);
    for t in known..known + length {
        let v = -dot(&ar.rev[..order], &y[t - order..t]);
        y.push(v);
    }
    let next = y.split_off(known);
    if next.iter().all(|v| v.is_finite()) {
        next
    } else {
        Vec::new()
    }
}

/// Puts `repaired` in the place of `x[place]`, `strength` (`0..=1`) of the way. The sound on
/// either side runs on into the place and gives way to it within `ramp` samples (at most half
/// the place): nothing steps at the edges, and not one sample outside changes.
pub(crate) fn join_inside(
    x: &mut [f32],
    place: &Range<usize>,
    repaired: &[f32],
    ramp: usize,
    strength: f32,
) {
    if place.is_empty() {
        return;
    }
    let ramp = ramp.min(place.len() / 2);
    let carried = Carried::new(x, place, ramp);
    let mut inside = wide(repaired);
    let fade = |i: usize| 0.5 + 0.5 * (PI * (i as f64 + 1.0) / (ramp as f64 + 1.0)).cos();
    for (i, (v, c)) in inside.iter_mut().zip(&carried.before).enumerate() {
        *v += fade(i) * (c - *v);
    }
    for (i, (v, c)) in inside.iter_mut().rev().zip(&carried.after).enumerate() {
        *v += fade(i) * (c - *v);
    }
    for (s, v) in x[place.clone()].iter_mut().zip(&inside) {
        *s += strength * (*v as f32 - *s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 48_000.0;

    fn snr(clean: &[f32], y: &[f32]) -> f64 {
        let error: Vec<f64> = clean
            .iter()
            .zip(y)
            .map(|(a, b)| f64::from(*a) - f64::from(*b))
            .collect();
        20.0 * (rms(&wide(clean)) / (rms(&error) + 1e-12)).log10()
    }

    fn level_change(clean: &[f32], y: &[f32]) -> f64 {
        20.0 * (rms(&wide(y)) / rms(&wide(clean))).log10()
    }

    /// A plucked low note with fifteen partials, 82 Hz apart, over faint noise.
    fn low_note(n: usize) -> Vec<f32> {
        let mut r = XorShift32::new(17);
        (0..n)
            .map(|i| {
                let t = i as f64 / SR;
                let note: f64 = (1..=15u32)
                    .map(|h| {
                        let h = f64::from(h);
                        0.3 / h * (-t * (1.0 + 0.5 * h)).exp() * (2.0 * PI * 82.4 * h * t).sin()
                    })
                    .sum();
                (note + 0.0005 * f64::from(r.next_bipolar())) as f32
            })
            .collect()
    }

    fn hiss(n: usize, seed: u32) -> Vec<f32> {
        let mut r = XorShift32::new(seed);
        (0..n).map(|_| 0.1 * r.next_bipolar()).collect()
    }

    fn filled(x: &[f32], mark: Range<usize>, noise: Noise) -> Vec<f32> {
        let mut y = x.to_vec();
        assert!(fill_gap(&mut y, &mark, SR, noise, &Job::new()).unwrap());
        y
    }

    #[test]
    fn the_toeplitz_solver_solves_and_knows_the_trace_of_the_inverse() {
        // [[2, 1], [1, 2]]: the inverse is [[2, -1], [-1, 2]] / 3.
        let (y, trace) = solve_toeplitz(&[2.0, 1.0], &[3.0, 0.0]).unwrap();
        assert!(
            (y[0] - 2.0).abs() < 1e-12 && (y[1] + 1.0).abs() < 1e-12,
            "{y:?}"
        );
        assert!((trace - 4.0 / 3.0).abs() < 1e-12, "{trace}");
        // Five unknowns, a column of three: the product gives the right side back.
        let column = [4.0, -1.5, 0.7];
        let b = [1.0, -2.0, 0.5, 3.0, 0.25];
        let (y, _) = solve_toeplitz(&column, &b).unwrap();
        for (i, want) in b.iter().enumerate() {
            let got: f64 = y
                .iter()
                .enumerate()
                .map(|(j, v)| column.get(i.abs_diff(j)).copied().unwrap_or(0.0) * v)
                .sum();
            assert!((got - want).abs() < 1e-12, "row {i}: {got} for {want}");
        }
        assert!(solve_toeplitz(&[1.0, 2.0], &[1.0, 1.0]).is_none());
    }

    /// Low notes need more than order 64, which cannot tell their partials apart.
    #[test]
    fn a_low_note_comes_back() {
        let clean = low_note(48_000);
        for gap in [240usize, 960, 3840] {
            let at = 24_000..24_000 + gap;
            let mut x = clean.clone();
            x[at.clone()].fill(0.0);
            let y = filled(&x, at.clone(), Noise::ByLength);
            let mut coarse = x;
            assert!(lsar_interpolate(&mut coarse, at.start, gap, 64));
            let fine = snr(&clean[at.clone()], &y[at.clone()]);
            let coarse = snr(&clean[at.clone()], &coarse[at.clone()]);
            assert!(
                fine > 30.0 && fine > coarse + 10.0,
                "{gap} samples: {fine:.1} dB, order 64 {coarse:.1} dB"
            );
            assert_eq!(y[..at.start], clean[..at.start]);
            assert_eq!(y[at.end..], clean[at.end..]);
        }
    }

    /// A mark that misses the damage takes in the samples that do not belong to the sound, and
    /// only those.
    #[test]
    fn a_mark_that_misses_the_damage_is_widened() {
        let clean = low_note(48_000);
        let mark = 24_000..24_960;
        assert_eq!(widened(&clean, &mark, SR), mark);
        for (left, right) in [(1usize, 0usize), (0, 6), (20, 3)] {
            let damage = mark.start - left..mark.end + right;
            let mut x = clean.clone();
            x[damage.clone()].fill(0.0);
            let wider = widened(&x, &mark, SR);
            assert!(
                wider.start.abs_diff(damage.start) <= 1 && wider.end.abs_diff(damage.end) <= 1,
                "{damage:?} became {wider:?}"
            );
            let y = filled(&x, mark.clone(), Noise::ByLength);
            let got = snr(&clean[damage.clone()], &y[damage.clone()]);
            assert!(got > 30.0, "{damage:?}: {got:.1} dB");
        }
    }

    /// Hiss cannot be foretold: the fill keeps its level and takes nothing from the sound.
    #[test]
    fn a_gap_in_noise_keeps_its_level() {
        let clean = hiss(48_000, 5);
        for gap in [480usize, 2400, 4800] {
            let at = 20_000..20_000 + gap;
            let mut x = clean.clone();
            x[at.clone()].fill(0.0);
            let y = filled(&x, at.clone(), Noise::ByLength);
            let db = level_change(&clean[at.clone()], &y[at]);
            assert!(db.abs() < 3.0, "{gap} samples: {db:.1} dB");
        }
    }

    /// In a short gap of a tone in hiss, the full noise brings back the level of the hiss and
    /// the choice by length leaves most of it out.
    #[test]
    fn the_full_noise_is_there_in_a_short_gap_too() {
        let n = 48_000;
        let clean: Vec<f32> = hiss(n, 9)
            .iter()
            .enumerate()
            .map(|(i, v)| (0.4 * (2.0 * PI * 330.0 * i as f64 / SR).sin()) as f32 + 0.2 * v)
            .collect();
        let at = 24_000..24_960;
        let mut x = clean.clone();
        x[at.clone()].fill(0.0);
        // The third difference is deaf to the tone.
        let hiss_in = |y: &[f32]| {
            let d: Vec<f64> = y[at.clone()]
                .windows(4)
                .map(|w| f64::from(w[3] - 3.0 * w[2] + 3.0 * w[1] - w[0]))
                .collect();
            rms(&d)
        };
        let there = hiss_in(&clean);
        let full = hiss_in(&filled(&x, at.clone(), Noise::Full)) / there;
        let plain = hiss_in(&filled(&x, at.clone(), Noise::ByLength)) / there;
        assert!((0.7..1.3).contains(&full), "{full:.2} of the hiss");
        assert!(plain < 0.5, "{plain:.2} of the hiss");
    }

    /// Next to nothing before the gap: refused, audio untouched.
    #[test]
    fn a_gap_without_sound_before_it_is_refused() {
        let clean = low_note(9000);
        let mut x = clean.clone();
        let done = fill_gap(
            &mut x,
            &(5..PLAIN_LONGEST + 100),
            SR,
            Noise::ByLength,
            &Job::new(),
        );
        assert!(!done.unwrap());
        assert_eq!(x, clean);
    }

    #[test]
    fn the_sound_runs_on_into_a_place_and_gives_way() {
        let clean: Vec<f32> = hiss(48_000, 5)
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let t = 2.0 * PI * i as f64 / SR;
                (0.3 * ((220.0 * t).sin() + (660.0 * t).sin())) as f32 + 0.01 * v
            })
            .collect();
        let place = 24_000..26_400;
        let carried = Carried::new(&clean, &place, 192);
        let before: Vec<f32> = carried.before.iter().map(|&v| v as f32).collect();
        let after: Vec<f32> = carried.after.iter().rev().map(|&v| v as f32).collect();
        let (a, b) = (
            snr(&clean[24_000..24_192], &before),
            snr(&clean[26_208..26_400], &after),
        );
        assert!(a > 40.0 && b > 40.0, "{a:.1} and {b:.1} dB");

        // Silence in the place: a fade from the sound to nothing, without a step.
        let mut y = clean.clone();
        join_inside(&mut y, &place, &vec![0.0; 2400], 192, 1.0);
        assert_eq!(y[..place.start], clean[..place.start]);
        assert_eq!(y[place.end..], clean[place.end..]);
        assert!(y[24_192..26_208].iter().all(|v| *v == 0.0));
        let step = |x: &[f32], i: usize| (x[i] - x[i - 1]).abs();
        let most = (23_000..24_000).fold(0.0f32, |m, i| m.max(step(&clean, i)));
        for i in [place.start, place.end] {
            assert!(step(&y, i) < 1.2 * most, "{} at {i}", step(&y, i));
        }

        // Half the strength: half the way.
        let mut half = clean.clone();
        join_inside(&mut half, &place, &vec![0.0; 2400], 192, 0.5);
        assert!((half[25_000] - 0.5 * clean[25_000]).abs() < 1e-6);

        // At the very start of the audio there is nothing to carry on.
        let mut start = clean.clone();
        join_inside(&mut start, &(0..2400), &vec![0.25; 2400], 192, 1.0);
        assert!((start[0] - 0.25).abs() < 1e-6, "{}", start[0]);
    }
}
