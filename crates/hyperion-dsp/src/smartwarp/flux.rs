//! How much the spectrum of a sound rises from one moment to the next.
//!
//! The rise carries the pulse that the beat is read from, and its height at an attack tells how
//! loud the attack is. [`flux_attacks`] are the attacks at the peaks of the rise.

use super::analysis::{filter_zero_phase, frame_size_for};
use crate::spectral::{RealFft, periodic_hann};

/// The peak of an attack lies in this time before and after its beginning, seconds.
const NEAR: [f64; 2] = [0.030, 0.015];

/// The rise in three bands (up to 150 Hz, up to 3 kHz, above), one value per step.
#[derive(Debug, Default)]
pub(super) struct Flux {
    /// Steps per second.
    pub fps: f64,
    pub low: Vec<f32>,
    pub mid: Vec<f32>,
    pub high: Vec<f32>,
}

impl Flux {
    /// The rise in the peak-normalised mono sound `x`.
    pub fn of(x: &[f32], rate: f64) -> Self {
        let n = frame_size_for(0.046 * rate);
        let hop = n / 8;
        let fps = rate / hop as f64;
        let Ok(mut fft) = RealFft::new(n) else {
            return Self {
                fps,
                ..Self::default()
            };
        };
        let bins = n / 2 + 1;
        let frames = x.len() / hop + 1;
        let mut window = vec![0.0f32; n];
        periodic_hann(&mut window);
        let low_bin = ((150.0 * n as f64 / rate).round() as usize).max(2);
        let mid_bin = ((3000.0 * n as f64 / rate).round() as usize).max(low_bin + 1);
        let mut f = Self {
            fps,
            low: vec![0.0; frames],
            mid: vec![0.0; frames],
            high: vec![0.0; frames],
        };
        let mut frame = vec![0.0f32; n];
        let mut mags = vec![0.0f32; bins];
        let mut previous = vec![0.0f32; bins];
        let mut current = vec![0.0f32; bins];
        for t in 0..frames {
            // Frame centred on t * hop; outside the signal is silence.
            let start = (t * hop) as i64 - (n / 2) as i64;
            for (i, (o, w)) in frame.iter_mut().zip(&window).enumerate() {
                let s = start + i as i64;
                *o = if s >= 0 && (s as usize) < x.len() {
                    x[s as usize] * w
                } else {
                    0.0
                };
            }
            fft.magnitudes(&frame, &mut mags);
            for (c, m) in current.iter_mut().zip(&mags) {
                *c = (100.0 * m).ln_1p();
            }
            let (mut low, mut mid, mut high) = (0.0f32, 0.0f32, 0.0f32);
            for k in 1..bins {
                let reference = previous[k - 1]
                    .max(previous[k])
                    .max(previous[(k + 1).min(bins - 1)]);
                let rise = (current[k] - reference).max(0.0);
                if k < low_bin {
                    low += rise;
                } else if k < mid_bin {
                    mid += rise;
                } else {
                    high += rise;
                }
            }
            if t > 0 {
                f.low[t] = low;
                f.mid[t] = mid;
                f.high[t] = high;
            }
            std::mem::swap(&mut previous, &mut current);
        }
        f
    }

    /// The highest value of every band.
    fn peaks(&self) -> [f32; 3] {
        [&self.low, &self.mid, &self.high].map(|b| b.iter().fold(0.0f32, |m, &v| m.max(v)))
    }

    /// All bands together, each against its peak, the highest with half the weight.
    pub fn pulse(&self) -> Vec<f32> {
        let peaks = self.peaks();
        let share = |band: usize, v: f32| {
            let peak = peaks[band];
            if peak > 0.0 { v / peak } else { 0.0 }
        };
        self.low
            .iter()
            .zip(&self.mid)
            .zip(&self.high)
            .map(|((&low, &mid), &high)| share(0, low) + share(1, mid) + 0.5 * share(2, high))
            .collect()
    }

    /// All bands together against the highest value of the sound (0..=1).
    fn height(&self) -> Vec<f32> {
        let mut height: Vec<f32> = self
            .low
            .iter()
            .zip(&self.mid)
            .zip(&self.high)
            .map(|((low, mid), high)| low + mid + high)
            .collect();
        let top = height.iter().fold(0.0f32, |m, &v| m.max(v));
        if top > 0.0 {
            for v in &mut height {
                *v /= top;
            }
        }
        height
    }

    /// How loud the attacks that begin at `times` (seconds) are, against the loudest (0..=1).
    pub fn strengths(&self, times: &[f64]) -> Vec<f32> {
        let height = self.height();
        let [before, after] = NEAR;
        times
            .iter()
            .map(|t| {
                let from = ((t - before) * self.fps).max(0.0) as usize;
                let to = ((t + after) * self.fps).max(0.0).ceil() as usize;
                height
                    .iter()
                    .take(to + 1)
                    .skip(from)
                    .fold(0.0f32, |m, &v| m.max(v))
            })
            .collect()
    }
}

/// The attacks at the peaks of the spectral flux of a mono sound, seconds, ascending.
///
/// [`super::Analysis::onsets`] also has the attacks that a flux misses, and places them more
/// exactly. This list is for code that looks for those itself, by rules made for it.
pub fn flux_attacks(signal: &[f32], sample_rate: f64) -> Vec<f64> {
    let peak = signal.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    if sample_rate <= 0.0 || (signal.len() as f64) < sample_rate * 0.25 || peak < 1.0e-6 {
        return Vec::new();
    }
    let x: Vec<f32> = signal.iter().map(|v| v / peak).collect();
    let flux = Flux::of(&x, sample_rate);
    let height = flux.height();
    let fps = flux.fps;
    // Attack envelopes per band: a hat riding on a kick's tail is timed from the high band.
    let block = ((sample_rate / 4000.0).round() as usize).max(4);
    let envelopes = [
        band_envelope(&x, sample_rate, 0.0, 150.0, block, 0.006),
        band_envelope(&x, sample_rate, 150.0, 3000.0, block, 0.0015),
        band_envelope(&x, sample_rate, 3000.0, 0.0, block, 0.0005),
    ];
    let bands = [&flux.low, &flux.mid, &flux.high];
    let peaks = flux.peaks();
    let attack_band = |t: usize| {
        let mut best = 1;
        let mut best_value = -1.0f32;
        for (b, (band, &peak)) in bands.iter().zip(&peaks).enumerate() {
            let v = if peak > 0.0 { band[t] / peak } else { 0.0 };
            if v > best_value {
                best_value = v;
                best = b;
            }
        }
        best
    };
    let steps = |seconds: f64| (seconds * fps).round() as usize;
    let (gap, before, after) = (steps(0.03).max(1), steps(0.10), steps(0.07));
    let end = height.len();
    let mut last: Option<usize> = None;
    let mut attacks: Vec<f64> = Vec::new();
    for (t, &v) in height.iter().enumerate().skip(1) {
        if v < 0.03 || last.is_some_and(|l| t - l < gap) {
            continue;
        }
        let highest = height[t.saturating_sub(gap)..t].iter().all(|&o| v > o)
            && height[t + 1..(t + gap + 1).min(end)]
                .iter()
                .all(|&o| v >= o);
        if !highest {
            continue;
        }
        let around = &height[t.saturating_sub(before)..(t + after + 1).min(end)];
        let mean = around.iter().map(|&o| f64::from(o)).sum::<f64>() / around.len() as f64;
        if f64::from(v) < mean + 0.05 {
            continue;
        }
        let start = refined(
            &envelopes[attack_band(t)],
            block,
            sample_rate,
            t as f64 / fps,
        );
        if attacks.last().is_some_and(|&l| start - l < 0.025) {
            continue;
        }
        attacks.push(start);
        last = Some(t);
    }
    attacks
}

/// Block-peak envelope of one band (`low_cut`/`high_cut` 0 = open) with a short hold so low
/// notes do not ripple at their own period.
fn band_envelope(
    x: &[f32],
    rate: f64,
    low_cut: f64,
    high_cut: f64,
    block: usize,
    hold_s: f64,
) -> Vec<f32> {
    let mut band = x.to_vec();
    if low_cut > 0.0 {
        filter_zero_phase(&mut band, low_cut, rate, true);
    }
    if high_cut > 0.0 {
        filter_zero_phase(&mut band, high_cut, rate, false);
    }
    let mut raw = vec![0.0f32; x.len() / block + 1];
    for (i, v) in band.iter().enumerate() {
        let r = &mut raw[i / block];
        *r = r.max(v.abs());
    }
    let hold = ((hold_s * rate / block as f64).round() as usize).max(1);
    (0..raw.len())
        .map(|i| {
            raw[i.saturating_sub(hold - 1)..=i]
                .iter()
                .fold(0.0f32, |m, &v| m.max(v))
        })
        .collect()
}

/// Attack start near a coarse onset: the last point before the envelope peak (within
/// ±30 ms) where it rose above 20 % of the way from the preceding valley.
fn refined(envelope: &[f32], block: usize, rate: f64, coarse: f64) -> f64 {
    let count = envelope.len() as i64;
    let centre = (coarse * rate / block as f64).round() as i64;
    let reach = (0.03 * rate / block as f64).round() as i64;
    let lo = (centre - reach).clamp(0, count - 1);
    let mid = centre.clamp(lo, count - 1);
    let mut valley = lo;
    for b in lo..=mid {
        if envelope[b as usize] <= envelope[valley as usize] {
            valley = b;
        }
    }
    let hi = (centre + reach).clamp(valley, count - 1);
    let mut peak = valley;
    for b in valley..=hi {
        if envelope[b as usize] > envelope[peak as usize] {
            peak = b;
        }
    }
    let floor = envelope[valley as usize];
    let threshold = floor + 0.2 * (envelope[peak as usize] - floor);
    let mut b = peak;
    while b > valley && envelope[(b - 1) as usize] >= threshold {
        b -= 1;
    }
    b as f64 * block as f64 / rate
}

#[cfg(test)]
mod tests {
    use super::super::analysis::tests::{RATE, add_hit};
    use super::*;

    /// A kick on every beat and a hat between them, `quieter` times as loud from beat 8 on.
    fn beat(quieter: f32) -> (Vec<f32>, Vec<f64>) {
        let mut rng = 7;
        let mut x = vec![0.0f32; (8.5 * RATE) as usize];
        let hits: Vec<f64> = (0..32).map(|k| 0.1 + 0.25 * f64::from(k)).collect();
        for (k, &at) in hits.iter().enumerate() {
            add_hit(&mut x, at, k % 2 == 0, &mut rng);
        }
        for v in &mut x[(4.05 * RATE) as usize..] {
            *v *= quieter;
        }
        (x, hits)
    }

    #[test]
    fn attacks_at_the_peaks_are_found_at_their_places() {
        let (x, hits) = beat(1.0);
        let found = flux_attacks(&x, RATE);
        assert!(found.windows(2).all(|w| w[1] > w[0]), "{found:.3?}");
        for h in &hits {
            let off = found
                .iter()
                .map(|f| (f - h).abs())
                .fold(f64::INFINITY, f64::min);
            assert!(off < 0.003, "the hit at {h:.3} s is {off:.4} s off");
        }
        for (x, rate) in [
            (vec![], RATE),
            (vec![0.5; 1_000], RATE),
            (vec![0.0; 48_000], RATE),
            (vec![0.5; 48_000], 0.0),
        ] {
            assert!(flux_attacks(&x, rate).is_empty());
        }
    }

    #[test]
    fn a_louder_attack_is_the_stronger_one() {
        let (x, hits) = beat(0.1);
        let peak = x.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        let x: Vec<f32> = x.iter().map(|v| v / peak).collect();
        let strengths = Flux::of(&x, RATE).strengths(&hits);
        assert_eq!(strengths.len(), hits.len());
        assert!(strengths.iter().all(|s| (0.0..=1.0).contains(s)));
        let mean = |part: &[f32]| part.iter().sum::<f32>() / part.len() as f32;
        // Of the same hits, those after four seconds are 20 dB quieter.
        for first in [0, 1] {
            let of: Vec<f32> = strengths.iter().skip(first).step_by(2).copied().collect();
            let (loud, quiet) = (mean(&of[..8]), mean(&of[8..]));
            assert!(quiet < 0.7 * loud, "{first}: {quiet} against {loud}");
        }
        assert!(Flux::default().strengths(&[0.0, 1.0]) == [0.0, 0.0]);
    }
}
