//! Smart Match quality measures (offline, for tests and tools): how clean the cuts of a result
//! are, how closely its hits follow the reference and its beat, and how closely its harmony and
//! loudness shape follow it. Each number is independent of the code that renders the match.

use super::analysis::Analysis;
use super::grid::{bend, straighten};
use super::pitch::chroma_cosine;

/// Mean of the channels.
#[must_use]
pub fn mono(channels: &[Vec<f32>]) -> Vec<f32> {
    let len = channels.iter().map(Vec::len).min().unwrap_or(0);
    let scale = 1.0 / channels.len().max(1) as f32;
    (0..len)
        .map(|i| channels.iter().map(|c| c[i]).sum::<f32>() * scale)
        .collect()
}

/// How audible one cut is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CutReport {
    /// The cut, seconds from the start of the signal.
    pub at: f64,
    /// Largest second difference within 2 ms of the cut over the RMS second difference of the
    /// 300 ms around it (a click is a spike far above its surroundings).
    pub click: f32,
    /// Level change across the cut, dB: 50 ms after against 50 ms before.
    pub step_db: f32,
}

fn frames(seconds: f64, rate: f64) -> usize {
    (seconds * rate).round().max(0.0) as usize
}

/// Whether a signal can have this sample rate: with none, or next to none, there is no time to
/// measure along.
fn usable(rate: f64) -> bool {
    rate.is_finite() && rate >= 1.0
}

fn second_difference(x: &[f32], i: usize) -> f32 {
    if i == 0 || i + 1 >= x.len() {
        return 0.0;
    }
    x[i + 1] - 2.0 * x[i] + x[i - 1]
}

fn rms_db(x: &[f32], from: usize, to: usize) -> f32 {
    let to = to.min(x.len());
    if from >= to {
        return -120.0;
    }
    let mean_square = x[from..to].iter().map(|v| v * v).sum::<f32>() / (to - from) as f32;
    (10.0 * (mean_square + 1.0e-12).log10()).max(-120.0)
}

/// The report of the cut at `at` seconds. Without a usable `rate` (1 Hz or more) it is all zero.
#[must_use]
pub fn cut_report(x: &[f32], rate: f64, at: f64) -> CutReport {
    if !usable(rate) {
        return CutReport {
            at,
            click: 0.0,
            step_db: 0.0,
        };
    }
    let centre = frames(at, rate);
    let near = frames(0.002, rate).max(1);
    let skip = frames(0.004, rate).max(1);
    let wide = frames(0.150, rate);
    let peak = (centre.saturating_sub(near)..=(centre + near).min(x.len().saturating_sub(1)))
        .map(|i| second_difference(x, i).abs())
        .fold(0.0f32, f32::max);
    let (mut sum, mut count) = (0.0f64, 0usize);
    let start = centre.saturating_sub(wide);
    let end = (centre + wide).min(x.len());
    for i in start..end {
        if i + skip < centre || i > centre + skip {
            let d = f64::from(second_difference(x, i));
            sum += d * d;
            count += 1;
        }
    }
    let rms = if count == 0 {
        0.0
    } else {
        (sum / count as f64).sqrt() as f32
    };
    let gap = frames(0.010, rate);
    let span = frames(0.050, rate);
    let before = rms_db(
        x,
        centre.saturating_sub(gap + span),
        centre.saturating_sub(gap),
    );
    let after = rms_db(x, centre + gap, centre + gap + span);
    CutReport {
        at,
        click: peak / (rms + 1.0e-9),
        step_db: (after - before).abs(),
    }
}

/// The reports of `cuts` and, to read them against, the 95th percentile of the same two numbers
/// over evenly spaced positions that are no cut (what the music does on its own).
#[derive(Debug, Clone, PartialEq)]
pub struct CutSummary {
    /// One report per cut.
    pub cuts: Vec<CutReport>,
    /// The 95th percentile of the click at positions that are no cut.
    pub baseline_click_p95: f32,
    /// The 95th percentile of the level step at positions that are no cut, dB.
    pub baseline_step_p95: f32,
    /// Cuts whose click is above the baseline 95th percentile and above 6.
    pub clicks: usize,
    /// Cuts whose level change is above the baseline 95th percentile and above 3 dB.
    pub steps: usize,
}

fn percentile(mut values: Vec<f32>, share: f32) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f32::total_cmp);
    values[((values.len() - 1) as f32 * share).round() as usize]
}

/// Summary of the cuts of a signal. Without a usable `rate` (1 Hz or more) every number is zero.
#[must_use]
pub fn cut_summary(x: &[f32], rate: f64, cuts: &[f64]) -> CutSummary {
    let reports: Vec<CutReport> = cuts.iter().map(|&c| cut_report(x, rate, c)).collect();
    let length = if usable(rate) {
        x.len() as f64 / rate
    } else {
        0.0
    };
    let mut base = Vec::new();
    let mut t = 0.5;
    while t < length - 0.5 {
        if cuts.iter().all(|c| (c - t).abs() > 0.1) {
            base.push(cut_report(x, rate, t));
        }
        t += 0.37;
    }
    let click_p95 = percentile(base.iter().map(|r| r.click).collect(), 0.95);
    let step_p95 = percentile(base.iter().map(|r| r.step_db).collect(), 0.95);
    let clicks = reports
        .iter()
        .filter(|r| r.click > click_p95.max(6.0))
        .count();
    let steps = reports
        .iter()
        .filter(|r| r.step_db > step_p95.max(3.0))
        .count();
    CutSummary {
        cuts: reports,
        baseline_click_p95: click_p95,
        baseline_step_p95: step_p95,
        clicks,
        steps,
    }
}

/// Attack times, seconds, of `x`: peaks of the rise of the log energy of its first difference.
#[must_use]
pub fn hits(x: &[f32], rate: f64) -> Vec<f64> {
    let window = frames(0.012, rate).max(8);
    let hop = frames(0.003, rate).max(1);
    let mut energy = Vec::new();
    let mut i = 0;
    while i + window < x.len() {
        let e: f32 = (i + 1..i + window)
            .map(|k| {
                let d = x[k] - x[k - 1];
                d * d
            })
            .sum();
        energy.push((e + 1.0e-9).ln());
        i += hop;
    }
    let flux: Vec<f32> = (0..energy.len())
        .map(|n| {
            if n == 0 {
                0.0
            } else {
                (energy[n] - energy[n - 1]).max(0.0)
            }
        })
        .collect();
    let side = 170; // about 0.5 s of frames
    let min_gap = (0.050 / (hop as f64 / rate)) as usize;
    let mut out: Vec<f64> = Vec::new();
    let mut last: Option<usize> = None;
    for n in 1..flux.len().saturating_sub(1) {
        if flux[n] < flux[n - 1] || flux[n] <= flux[n + 1] {
            continue;
        }
        let from = n.saturating_sub(side);
        let to = (n + side).min(flux.len());
        let mean = flux[from..to].iter().sum::<f32>() / (to - from) as f32;
        let spread = (flux[from..to]
            .iter()
            .map(|v| (v - mean) * (v - mean))
            .sum::<f32>()
            / (to - from) as f32)
            .sqrt();
        if flux[n] < mean + 2.0 * spread || flux[n] < 1.0 {
            continue;
        }
        if last.is_some_and(|l| n - l < min_gap) {
            continue;
        }
        last = Some(n);
        out.push((n * hop + window / 2) as f64 / rate);
    }
    out
}

/// How closely the hits of a result follow the reference.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HitMatch {
    /// Hits of the reference.
    pub reference_hits: usize,
    /// Hits of the result.
    pub result_hits: usize,
    /// Share of reference hits with a result hit within `tolerance`.
    pub recall: f32,
    /// Share of result hits with a reference hit within `tolerance`.
    pub precision: f32,
    /// Harmonic mean of the two.
    pub f1: f32,
    /// Median distance of the matched reference hits, milliseconds.
    pub median_ms: f32,
}

fn nearest(sorted: &[f64], t: f64) -> f64 {
    let at = sorted.partition_point(|&v| v < t);
    let a = sorted.get(at).map_or(f64::MAX, |v| (v - t).abs());
    let b = at
        .checked_sub(1)
        .and_then(|i| sorted.get(i))
        .map_or(f64::MAX, |v| (v - t).abs());
    a.min(b)
}

/// Compare the `result` hits (already moved to the reference's clock) to the `reference` hits.
#[must_use]
pub fn hit_match(reference: &[f64], result: &[f64], tolerance: f64) -> HitMatch {
    let mut distances: Vec<f32> = Vec::new();
    let mut found = 0usize;
    for &r in reference {
        let d = nearest(result, r);
        if d <= tolerance {
            found += 1;
            distances.push((d * 1000.0) as f32);
        }
    }
    let exact = result
        .iter()
        .filter(|&&t| nearest(reference, t) <= tolerance)
        .count();
    let recall = found as f32 / reference.len().max(1) as f32;
    let precision = exact as f32 / result.len().max(1) as f32;
    let f1 = if recall + precision > 0.0 {
        2.0 * recall * precision / (recall + precision)
    } else {
        0.0
    };
    HitMatch {
        reference_hits: reference.len(),
        result_hits: result.len(),
        recall,
        precision,
        f1,
        median_ms: percentile(distances, 0.5),
    }
}

/// A hit this close to a line of the beat sits on it, seconds: the ear hears two hits up to
/// about this far apart as one.
const ON_THE_BEAT: f64 = 0.020;
/// Fewer hits than this say nothing about a share.
const ENOUGH_HITS: usize = 8;

/// The lines of a clip's beat that a hit can sit on: the sixteenths, set apart as the clip
/// swings, or the triplets where the clip plays those.
#[derive(Debug, Clone, Copy)]
pub struct BeatLines<'a> {
    clip: &'a Analysis,
    per_beat: f64,
    swing: f64,
}

impl<'a> BeatLines<'a> {
    /// The lines of `clip`; `None` when it keeps no beat.
    #[must_use]
    pub fn of(clip: &'a Analysis) -> Option<Self> {
        let lines = |per_beat, swing| Self {
            clip,
            per_beat,
            swing,
        };
        let four = lines(4.0, clip.swing.unwrap_or(0.5));
        let three = lines(3.0, 0.5);
        clip.has_reliable_beats().then(|| {
            if three.share(&clip.onsets) > four.share(&clip.onsets) {
                three
            } else {
                four
            }
        })
    }

    /// How far `seconds` on the clip's clock lies from the nearest line, seconds.
    fn gap(&self, seconds: f64) -> f64 {
        let beat = straighten(self.clip.beat_at_time(seconds), self.swing);
        let line = (beat * self.per_beat).round() / self.per_beat;
        (self.clip.time_at_beat(bend(line, self.swing)) - seconds).abs()
    }

    /// Share (0 to 1) of `hits`, seconds on the clip's clock, that sit on a line; `None` when
    /// they are too few to say.
    #[must_use]
    pub fn share(&self, hits: &[f64]) -> Option<f64> {
        let on = hits.iter().filter(|&&t| self.gap(t) <= ON_THE_BEAT).count();
        (hits.len() >= ENOUGH_HITS).then(|| on as f64 / hits.len() as f64)
    }
}

/// Mean cosine of the chroma frames of the reference and of the result at the same time
/// (`offset`: seconds the result starts after the reference start). 1 is the same harmony.
#[must_use]
pub fn chroma_similarity(reference: &Analysis, result: &Analysis, offset: f64) -> f32 {
    let mut sum = 0.0f32;
    let mut count = 0usize;
    for (t, frame) in reference
        .chroma_frame_times
        .iter()
        .zip(&reference.chroma_frames)
    {
        let local = t - offset;
        if local < 0.0 || result.chroma_frame_times.is_empty() {
            continue;
        }
        let at = result.chroma_frame_times.partition_point(|&v| v < local);
        let Some(other) = result
            .chroma_frames
            .get(at.min(result.chroma_frames.len() - 1))
        else {
            continue;
        };
        sum += chroma_cosine(frame, other);
        count += 1;
    }
    if count == 0 { 0.0 } else { sum / count as f32 }
}

/// How much the harmony changes across `at`: one minus the cosine of the mean chroma of the
/// second before and the second after (a cut that keeps the chord scores near 0).
#[must_use]
pub fn harmony_jump(analysis: &Analysis, at: f64) -> f32 {
    let mean = |from: f64, to: f64| -> Option<[f32; 12]> {
        let mut sum = [0.0f32; 12];
        let mut count = 0;
        for (t, f) in analysis
            .chroma_frame_times
            .iter()
            .zip(&analysis.chroma_frames)
        {
            if *t >= from && *t < to {
                for (s, v) in sum.iter_mut().zip(f) {
                    *s += v;
                }
                count += 1;
            }
        }
        (count > 0).then_some(sum)
    };
    match (mean(at - 1.0, at - 0.1), mean(at + 0.1, at + 1.0)) {
        (Some(a), Some(b)) => 1.0 - chroma_cosine(&a, &b),
        _ => 0.0,
    }
}

/// Pearson correlation of the loudness (dB per `hop` seconds) of the reference and of the result
/// at the same time (`offset` as in [`chroma_similarity`]): the shape of the arrangement.
#[must_use]
pub fn loudness_shape(reference: &[f32], result: &[f32], rate: f64, hop: f64, offset: f64) -> f32 {
    let step = frames(hop, rate).max(1);
    let shift = frames(offset, rate);
    let (mut a, mut b) = (Vec::new(), Vec::new());
    let mut i = 0;
    while i + step <= reference.len() {
        if i >= shift && i - shift + step <= result.len() {
            a.push(rms_db(reference, i, i + step));
            b.push(rms_db(result, i - shift, i - shift + step));
        }
        i += step;
    }
    pearson(&a, &b)
}

fn pearson(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    if n < 2 {
        return 0.0;
    }
    let ma = a[..n].iter().sum::<f32>() / n as f32;
    let mb = b[..n].iter().sum::<f32>() / n as f32;
    let (mut ab, mut aa, mut bb) = (0.0f32, 0.0f32, 0.0f32);
    for k in 0..n {
        ab += (a[k] - ma) * (b[k] - mb);
        aa += (a[k] - ma) * (a[k] - ma);
        bb += (b[k] - mb) * (b[k] - mb);
    }
    if aa < 1.0e-9 || bb < 1.0e-9 {
        0.0
    } else {
        ab / (aa * bb).sqrt()
    }
}

#[cfg(test)]
#[allow(
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "test signals"
)]
mod tests {
    use super::*;

    const RATE: f64 = 44_100.0;

    fn sine(seconds: f64, hz: f64, phase: f64) -> Vec<f32> {
        (0..(seconds * RATE) as usize)
            .map(|i| (0.5 * (std::f64::consts::TAU * hz * i as f64 / RATE + phase).sin()) as f32)
            .collect()
    }

    #[test]
    fn a_hard_phase_jump_is_a_click_and_a_clean_join_is_not() {
        let mut hard = sine(1.0, 220.0, 0.0);
        hard.extend(sine(1.0, 220.0, 2.0));
        let jump = cut_report(&hard, RATE, 1.0);
        let mut clean = sine(1.0, 220.0, 0.0);
        let continued: Vec<f32> = (clean.len()..clean.len() + RATE as usize)
            .map(|i| (0.5 * (std::f64::consts::TAU * 220.0 * i as f64 / RATE).sin()) as f32)
            .collect();
        clean.extend(continued);
        let smooth = cut_report(&clean, RATE, 1.0);
        assert!(jump.click > 20.0, "{}", jump.click);
        assert!(smooth.click < 3.0, "{}", smooth.click);
    }

    #[test]
    fn a_level_jump_shows_as_a_step_in_decibels() {
        let mut x = sine(1.0, 330.0, 0.0);
        x.extend(sine(1.0, 330.0, 0.0).iter().map(|v| v * 0.25));
        let r = cut_report(&x, RATE, 1.0);
        assert!((r.step_db - 12.0).abs() < 1.0, "{}", r.step_db);
    }

    fn clicks(bpm: f64, seconds: f64, shift: f64) -> Vec<f32> {
        let mut x = vec![0.0f32; (seconds * RATE) as usize];
        let beat = 60.0 / bpm;
        let mut t = shift;
        while t < seconds - 0.1 {
            let at = (t * RATE) as usize;
            for k in 0..400 {
                if at + k < x.len() {
                    x[at + k] +=
                        (0.8 * (-(k as f32) / 60.0).exp()) * if k % 2 == 0 { 1.0 } else { -1.0 };
                }
            }
            t += beat;
        }
        x
    }

    #[test]
    fn hits_are_found_and_a_late_copy_scores_low() {
        let x = clicks(120.0, 8.0, 0.1);
        let found = hits(&x, RATE);
        assert!(found.len() >= 14, "{}", found.len());
        let same = hit_match(&found, &found, 0.04);
        assert!(same.f1 > 0.99 && same.median_ms < 1.0);
        let late: Vec<f64> = found.iter().map(|t| t + 0.12).collect();
        let off = hit_match(&found, &late, 0.04);
        assert!(off.f1 < 0.2, "{}", off.f1);
        let near: Vec<f64> = found.iter().map(|t| t + 0.012).collect();
        assert!(hit_match(&found, &near, 0.04).f1 > 0.95);
    }

    /// Sixteen beats at 120 BPM with a hit at each of `parts` of a beat.
    fn played(parts: &[f64], swing: Option<f64>) -> Analysis {
        let beats: Vec<f64> = (0..16).map(|i| 0.2 + 0.5 * f64::from(i)).collect();
        Analysis {
            onsets: beats
                .iter()
                .flat_map(|b| parts.iter().map(move |p| b + 0.5 * p))
                .collect(),
            beats,
            swing,
            ..Analysis::default()
        }
    }

    #[test]
    fn hits_sit_on_the_lines_the_clip_itself_plays() {
        let share = |clip: &Analysis, hits: &[f64]| BeatLines::of(clip)?.share(hits);
        let hits = |parts: &[f64]| played(parts, None).onsets;
        let late = |parts: &[f64], by: f64| hits(parts).iter().map(|t| t + by).collect::<Vec<_>>();
        let straight = played(&[0.0, 0.25, 0.5, 0.75], None);
        assert_eq!(share(&straight, &late(&[0.0, 0.75], 0.015)), Some(1.0));
        assert_eq!(share(&straight, &late(&[0.0, 0.75], 0.050)), Some(0.0));
        assert_eq!(share(&straight, &hits(&[0.5, 0.6])), Some(0.5));

        let thirds = [0.0, 1.0 / 3.0, 2.0 / 3.0];
        assert_eq!(share(&played(&thirds, None), &hits(&thirds)), Some(1.0));
        assert!(share(&straight, &hits(&thirds)).unwrap() < 0.4);

        let swung = played(&[0.0, 0.6], Some(0.6));
        assert_eq!(share(&swung, &hits(&[0.0, 0.3, 0.6, 0.8])), Some(1.0));
        assert_eq!(share(&swung, &hits(&[0.5])), Some(0.0));
    }

    #[test]
    fn a_few_hits_or_a_clip_without_a_beat_say_nothing() {
        let clip = played(&[0.0, 0.5], None);
        let lines = BeatLines::of(&clip).unwrap();
        assert_eq!(lines.share(&clip.beats[..7]), None);
        assert_eq!(lines.share(&clip.beats[..8]), Some(1.0));
        let speech = Analysis {
            no_beat: true,
            ..clip
        };
        assert!(BeatLines::of(&speech).is_none());
        assert!(BeatLines::of(&Analysis::default()).is_none());
    }

    #[test]
    fn the_loudness_shape_of_a_signal_with_itself_is_one_and_with_its_opposite_is_not() {
        let mut a = sine(4.0, 220.0, 0.0);
        for (i, v) in a.iter_mut().enumerate() {
            *v *= 0.2 + 0.8 * ((i as f64 / RATE * 0.5).sin().abs() as f32);
        }
        assert!(loudness_shape(&a, &a, RATE, 0.25, 0.0) > 0.99);
        let b: Vec<f32> = a.iter().rev().copied().collect();
        assert!(loudness_shape(&a, &b, RATE, 0.25, 0.0) < 0.9);
    }

    #[test]
    fn cuts_at_no_usable_rate_are_reported_without_a_baseline() {
        let x = sine(0.02, 220.0, 0.0);
        // The first rate gives a signal of 40 000 s; 0 gives one without an end.
        for rate in [0.022, 0.0, -44_100.0, f64::NAN, f64::INFINITY] {
            let s = cut_summary(&x, rate, &[0.0, 0.01]);
            assert_eq!(s.cuts.len(), 2, "{rate}");
            assert_eq!(s.baseline_click_p95, 0.0, "{rate}");
            assert_eq!(s.baseline_step_p95, 0.0, "{rate}");
            assert_eq!((s.clicks, s.steps), (0, 0), "{rate}");
        }
    }
}
