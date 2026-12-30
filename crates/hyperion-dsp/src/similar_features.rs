//! The "Find similar" sound fingerprint (32 numbers) and its weighted distance.
//!
//! The fingerprint has the layout of HyperION 1.x, so rankings feel the same, but the numbers are
//! not bit-compatible with a cache that 1.x wrote:
//!
//! | index | meaning |
//! | --- | --- |
//! | 0-11 | mean of MFCC c1..c12 |
//! | 12-17 | spread (std) of MFCC c1..c6 |
//! | 18, 19 | spectral centroid mean / spread (log2 Hz) |
//! | 20 | 85 % roll-off (log2 Hz) |
//! | 21 | spectral flatness |
//! | 22-24 | energy fraction below 150 Hz / below 2.5 kHz / above |
//! | 25, 26 | attack and decay time (log10 s) |
//! | 27 | length (log10 s, capped at 30 s) |
//! | 28 | onset rate (per second) |
//! | 29 | loudness (-dB of RMS) |
//! | 30 | zero-crossing rate |
//! | 31 | spectral flux |
//!
//! The distance divides each difference by the index-wide spread of that feature, weights it,
//! and takes `sqrt(sum / 32)`; the match bar is `1 / (1 + d^2)`. Lower distance means closer.

// Time and sample-count arithmetic: counts stay far below f64 precision limits and the
// float to index casts are of clamped, non-negative values.
#![allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]

use crate::spectral::{RealFft, periodic_hann};

/// Number of fingerprint values.
pub const FEATURES: usize = 32;
/// Seconds of audio measured (after leading silence).
pub const MEASURE_SECONDS: f64 = 4.0;
/// Leading samples below this fraction of the peak are skipped.
pub const SILENCE_FRACTION: f32 = 0.003;
/// Frames within this many dB of the loudest count for the spectral statistics.
pub const ACTIVE_RANGE_DB: f32 = 50.0;
const MEL_BANDS: usize = 26;
const MFCC_COUNT: usize = 13;

/// Per-feature weights of the distance.
pub const WEIGHTS: [f32; FEATURES] = [
    1.4, 1.4, 1.4, 1.4, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, // mfcc c1..c12
    0.5, 0.5, 0.5, 0.5, 0.5, 0.5, // mfcc spreads
    1.6, 0.4, // centroid mean / spread
    1.0, // roll-off
    0.8, // flatness
    1.2, 0.8, 1.2, // low / mid / high energy
    0.8, 1.0, 0.9, 0.9, 0.4, 0.6, 0.5, // attack, decay, length, onsets, loudness, zcr, flux
];

/// A fingerprint.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Features(pub [f32; FEATURES]);

fn hz_to_mel(f: f32) -> f32 {
    2595.0 * (1.0 + f / 700.0).log10()
}

fn mel_to_hz(m: f32) -> f32 {
    700.0 * (10.0_f32.powf(m / 2595.0) - 1.0)
}

/// Mean and (population) standard deviation of `v`; `(0, 0)` for an empty slice.
#[must_use]
pub fn mean_std(v: &[f32]) -> (f32, f32) {
    if v.is_empty() {
        return (0.0, 0.0);
    }
    // Frame counts are small.
    #[allow(clippy::cast_precision_loss)]
    let n = v.len() as f32;
    let mean = v.iter().sum::<f32>() / n;
    let var = v.iter().map(|x| (x - mean) * (x - mean)).sum::<f32>() / n;
    (mean, var.sqrt())
}

/// Measures the fingerprint of `mono` at `rate`. `file_seconds` is the length of the whole file.
/// Returns `None` for silence or material shorter than a few milliseconds.
#[must_use]
pub fn measure_samples(mono: &[f32], rate: u32, file_seconds: f64) -> Option<Features> {
    if rate == 0 || mono.len() < 64 {
        return None;
    }
    let peak = mono.iter().fold(0.0_f32, |m, s| m.max(s.abs()));
    if peak < 1e-6 {
        return None;
    }
    let norm: Vec<f32> = mono.iter().map(|s| s / peak).collect();
    let start = norm
        .iter()
        .position(|s| s.abs() >= SILENCE_FRACTION)
        .unwrap_or(0);
    // Seconds to a sample count: positive and small.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let want = (MEASURE_SECONDS * f64::from(rate)) as usize;
    let x = &norm[start..(start + want).min(norm.len())];
    if x.len() < 64 {
        return None;
    }
    let sr = f64::from(rate) as f32;
    // Smallest power of two covering 46 ms, within 512..=8192.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let want_frame = (0.046 * f64::from(rate)) as usize;
    let frame = want_frame.next_power_of_two().clamp(512, 8192);
    let hop = frame / 2;
    let mut fft = RealFft::new(frame).ok()?;
    let mut window = vec![0.0_f32; frame];
    periodic_hann(&mut window);
    let bins = fft.bins();
    let nyq = sr / 2.0;
    let hz_per_bin = sr / frame as f32;

    // Triangular mel filters 30 Hz .. min(16 kHz, Nyquist).
    let top = 16_000.0_f32.min(nyq);
    let (m_lo, m_hi) = (hz_to_mel(30.0), hz_to_mel(top));
    let edges: Vec<f32> = (0..MEL_BANDS + 2)
        .map(|i| mel_to_hz(m_lo + (m_hi - m_lo) * i as f32 / (MEL_BANDS + 1) as f32))
        .collect();

    struct Frame {
        energy_db: f32,
        mfcc: [f32; MFCC_COUNT],
        centroid: f32,
        rolloff: f32,
        flatness: f32,
        bands: [f32; 3],
        flux: f32,
    }
    let mut frames: Vec<Frame> = Vec::new();
    let mut prev_mag: Vec<f32> = vec![0.0; bins];
    let mut mags = vec![0.0_f32; bins];
    let mut buf = vec![0.0_f32; frame];
    let mut pos = 0;
    while pos + frame <= x.len() || (pos == 0 && !x.is_empty()) {
        buf.fill(0.0);
        let n = frame.min(x.len() - pos);
        for i in 0..n {
            buf[i] = x[pos + i] * window[i];
        }
        fft.magnitudes(&buf, &mut mags);
        let power: Vec<f32> = mags.iter().map(|m| m * m).collect();
        let total: f32 = power.iter().sum();
        let energy_db = 10.0 * (total / frame as f32 + 1e-12).log10();
        // Mel energies.
        let mut mel = [0.0_f32; MEL_BANDS];
        for (b, m) in mel.iter_mut().enumerate() {
            let (l, c, r) = (edges[b], edges[b + 1], edges[b + 2]);
            let mut acc = 0.0;
            for (k, p) in power.iter().enumerate() {
                let f = k as f32 * hz_per_bin;
                let w = if f <= l || f >= r {
                    0.0
                } else if f <= c {
                    (f - l) / (c - l).max(1e-3)
                } else {
                    (r - f) / (r - c).max(1e-3)
                };
                acc += p * w;
            }
            *m = (acc + 1e-10).ln();
        }
        let mut mfcc = [0.0_f32; MFCC_COUNT];
        for (c, out) in mfcc.iter_mut().enumerate() {
            let mut acc = 0.0;
            for (b, m) in mel.iter().enumerate() {
                acc += m
                    * (std::f32::consts::PI * c as f32 * (b as f32 + 0.5) / MEL_BANDS as f32).cos();
            }
            *out = acc;
        }
        let amp_sum: f32 = mags.iter().sum::<f32>() + 1e-12;
        let centroid_hz = mags
            .iter()
            .enumerate()
            .map(|(k, m)| k as f32 * hz_per_bin * m)
            .sum::<f32>()
            / amp_sum;
        let mut acc = 0.0;
        let mut roll_hz = nyq;
        for (k, p) in power.iter().enumerate() {
            acc += p;
            if acc >= 0.85 * total {
                roll_hz = k as f32 * hz_per_bin;
                break;
            }
        }
        let geo = (power.iter().map(|p| (p + 1e-12).ln()).sum::<f32>() / bins as f32).exp();
        let arith = total / bins as f32 + 1e-12;
        let (mut lo, mut mid, mut hi) = (0.0, 0.0, 0.0);
        for (k, p) in power.iter().enumerate() {
            let f = k as f32 * hz_per_bin;
            if f < 150.0 {
                lo += p;
            } else if f < 2500.0 {
                mid += p;
            } else {
                hi += p;
            }
        }
        let norm_t = (lo + mid + hi).max(1e-12);
        let flux = mags
            .iter()
            .zip(&prev_mag)
            .map(|(a, b)| (a - b).max(0.0))
            .sum::<f32>()
            / amp_sum;
        prev_mag.copy_from_slice(&mags);
        frames.push(Frame {
            energy_db,
            mfcc,
            centroid: centroid_hz.max(1.0).log2(),
            rolloff: roll_hz.max(1.0).log2(),
            flatness: (geo / arith).clamp(0.0, 1.0),
            bands: [lo / norm_t, mid / norm_t, hi / norm_t],
            flux,
        });
        pos += hop;
        if pos >= x.len() {
            break;
        }
    }
    let loudest = frames
        .iter()
        .map(|f| f.energy_db)
        .fold(f32::NEG_INFINITY, f32::max);
    let active: Vec<&Frame> = frames
        .iter()
        .filter(|f| f.energy_db >= loudest - ACTIVE_RANGE_DB)
        .collect();
    if active.is_empty() {
        return None;
    }
    let col = |f: &dyn Fn(&Frame) -> f32| -> Vec<f32> { active.iter().map(|fr| f(fr)).collect() };
    let mut out = [0.0_f32; FEATURES];
    for c in 1..=12 {
        let series = col(&|f| f.mfcc[c]);
        let (m, s) = mean_std(&series);
        out[c - 1] = m;
        if c <= 6 {
            out[11 + c] = s;
        }
    }
    let (cm, cs) = mean_std(&col(&|f| f.centroid));
    out[18] = cm;
    out[19] = cs;
    out[20] = mean_std(&col(&|f| f.rolloff)).0;
    out[21] = mean_std(&col(&|f| f.flatness)).0;
    for b in 0..3 {
        out[22 + b] = mean_std(&col(&|f| f.bands[b])).0;
    }
    // Envelope features from 5 ms RMS frames.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let env_hop = ((0.005 * f64::from(rate)) as usize).max(1);
    let env: Vec<f32> = x
        .chunks(env_hop)
        .map(|c| (c.iter().map(|s| s * s).sum::<f32>() / c.len() as f32).sqrt())
        .collect();
    let env_peak = env.iter().copied().fold(0.0_f32, f32::max).max(1e-9);
    let peak_at = env.iter().position(|e| *e >= env_peak).unwrap_or(0);
    let hop_s = env_hop as f32 / sr;
    let attack_at = env.iter().position(|e| *e >= 0.9 * env_peak).unwrap_or(0);
    let attack = (attack_at as f32 * hop_s).max(0.001);
    let decay_at = env[peak_at..]
        .iter()
        .position(|e| *e <= env_peak * 0.1)
        .unwrap_or(env.len() - peak_at);
    let decay = (decay_at as f32 * hop_s).max(0.001);
    out[25] = attack.log10();
    out[26] = decay.log10();
    out[27] = (file_seconds.clamp(0.001, 30.0) as f32).log10();
    // Onsets: envelope rises of more than 6 dB between frames above -40 dB of the peak.
    let mut onsets = 0;
    for w in env.windows(2) {
        if w[1] > 0.01 * env_peak && w[1] > w[0] * 2.0 && w[0] <= env_peak * 0.5 {
            onsets += 1;
        }
    }
    out[28] = onsets as f32 / (x.len() as f32 / sr).max(0.1);
    let rms = (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32)
        .sqrt()
        .max(1e-6);
    out[29] = -20.0 * rms.log10();
    let zc = x
        .windows(2)
        .filter(|w| (w[0] >= 0.0) != (w[1] >= 0.0))
        .count();
    out[30] = zc as f32 / x.len() as f32;
    out[31] = mean_std(&col(&|f| f.flux)).0;
    Some(Features(out))
}

/// Weighted distance of two fingerprints given the per-feature `spread` of the index.
#[must_use]
pub fn distance(a: &Features, b: &Features, spread: &[f32; FEATURES]) -> f32 {
    let mut sum = 0.0_f32;
    for i in 0..FEATURES {
        let d = (a.0[i] - b.0[i]) / spread[i].max(1e-4);
        sum += WEIGHTS[i] * d * d;
    }
    (sum / FEATURES as f32).sqrt()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::float_cmp)]
mod tests {
    use super::*;

    fn sine(freq: f32, seconds: f32, rate: u32, amp: f32) -> Vec<f32> {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let n = (seconds * rate as f32) as usize;
        (0..n)
            .map(|i| {
                #[allow(clippy::cast_precision_loss)]
                let t = i as f32 / rate as f32;
                (t * freq * std::f32::consts::TAU).sin() * amp
            })
            .collect()
    }

    fn noise(n: usize, seed: u32, amp: f32) -> Vec<f32> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((s >> 8) as f32 / 8_388_608.0 - 1.0) * amp
            })
            .collect()
    }

    #[test]
    fn silence_has_no_fingerprint() {
        assert!(measure_samples(&vec![0.0; 22_050], 22_050, 1.0).is_none());
        assert!(measure_samples(&[0.5; 10], 22_050, 1.0).is_none());
    }

    #[test]
    fn fingerprint_separates_tone_from_noise_and_is_level_independent() {
        let rate = 22_050;
        let tone = measure_samples(&sine(440.0, 1.0, rate, 0.8), rate, 1.0).unwrap();
        let tone_quiet = measure_samples(&sine(440.0, 1.0, rate, 0.08), rate, 1.0).unwrap();
        let nz = measure_samples(&noise(rate as usize, 7, 0.8), rate, 1.0).unwrap();
        // Centroid of a 440 Hz tone is far below the noise centroid; flatness is the reverse.
        assert!(
            tone.0[18] < nz.0[18] - 2.0,
            "{} vs {}",
            tone.0[18],
            nz.0[18]
        );
        assert!(tone.0[21] < nz.0[21]);
        // Normalisation removes the level from the spectral features (not from loudness).
        assert!((tone.0[18] - tone_quiet.0[18]).abs() < 0.05);
        assert!((tone.0[0] - tone_quiet.0[0]).abs() < 0.5);
    }

    /// Uniform 0..1 from a fixed-seed LCG.
    struct Lcg(u32);
    impl Lcg {
        fn u(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            #[allow(clippy::cast_precision_loss)]
            let x = (self.0 >> 8) as f32 / 16_777_216.0;
            x
        }
    }

    /// One synthetic one-shot of `kind` (0 kick, 1 snare, 2 hat, 3 pad), as the 1.x test builds its
    /// library.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    fn one_shot(kind: usize, rng: &mut Lcg, rate: f32) -> Vec<f32> {
        let seconds = if kind == 3 { 2.0 } else { 0.5 };
        let mut v = vec![0.0_f32; (seconds * rate) as usize];
        let len = |s: f32, v: &Vec<f32>| ((s * rate) as usize).min(v.len());
        match kind {
            0 => {
                let (level, pitch) = (0.6 + 0.3 * rng.u(), 0.85 + 0.3 * rng.u());
                let mut phase = 0.0_f64;
                for i in 0..len(0.35, &v) {
                    let t = f64::from(i as f32 / rate);
                    let f = (50.0 + 110.0 * (-t * 28.0).exp()) * f64::from(pitch);
                    phase += std::f64::consts::TAU * f / f64::from(rate);
                    v[i] += level * (phase.sin() * (-t * 9.0).exp()) as f32;
                }
            }
            1 => {
                let (level, tone) = (0.6 + 0.3 * rng.u(), 170.0 + 60.0 * rng.u());
                for i in 0..len(0.25, &v) {
                    let t = i as f32 / rate;
                    let body = (std::f32::consts::TAU * tone * t).sin() * (-t * 30.0).exp();
                    let rattle = (rng.u() * 2.0 - 1.0) * (-t * 18.0).exp();
                    v[i] += level * (0.55 * body + 0.6 * rattle);
                }
            }
            2 => {
                let (level, decay) = (0.5 + 0.4 * rng.u(), 30.0 + 40.0 * rng.u());
                let mut previous = 0.0;
                for i in 0..len(0.08, &v) {
                    let n = rng.u() * 2.0 - 1.0;
                    let air = n - previous;
                    previous = n;
                    v[i] += level * 0.5 * air * (-(i as f32 / rate) * decay).exp();
                }
            }
            _ => {
                let root = 110.0 * 2.0_f32.powf((rng.u() * 7.0).floor() / 12.0);
                for (i, s) in v.iter_mut().enumerate() {
                    let t = i as f32 / rate;
                    let env = (t / 0.3).min(1.0) * ((2.0 - t) / 0.3).min(1.0);
                    let mut x = 0.0;
                    for ratio in [1.0, 1.2599, 1.4983] {
                        for h in 1..=4 {
                            let h = h as f32;
                            x += (std::f32::consts::TAU * root * ratio * h * t).sin() / (h * 3.0);
                        }
                    }
                    *s = 0.25 * env * x;
                }
            }
        }
        v
    }

    /// Two checks of HyperION 1.x, "The closest sound is the same kind (kick / snare / hat /
    /// pad)" (>= 22 of 24) and "Top 3 are mostly the same kind" (>= 64 of 72): 24 synthetic
    /// one-shots, each ranked against the other 23 with the index-wide spread.
    #[test]
    fn the_closest_sounds_are_the_same_kind_of_drum() {
        const RATE: u32 = 44_100;
        let mut rng = Lcg(0x5EED);
        let mut sounds = Vec::new();
        for kind in 0..4 {
            for _ in 0..6 {
                let v = one_shot(kind, &mut rng, 44_100.0);
                #[allow(clippy::cast_precision_loss)]
                let seconds = v.len() as f64 / f64::from(RATE);
                sounds.push((kind, measure_samples(&v, RATE, seconds).unwrap()));
            }
        }
        let mut spread = [1.0_f32; FEATURES];
        for (i, s) in spread.iter_mut().enumerate() {
            let v: Vec<f32> = sounds.iter().map(|(_, f)| f.0[i]).collect();
            *s = mean_std(&v).1.max(1e-4);
        }
        let (mut top1, mut top3) = (0, 0);
        for (a, (kind, features)) in sounds.iter().enumerate() {
            let mut ranked: Vec<(f32, usize)> = sounds
                .iter()
                .enumerate()
                .filter(|(b, _)| *b != a)
                .map(|(_, (k, f))| (distance(features, f, &spread), *k))
                .collect();
            ranked.sort_by(|x, y| x.0.total_cmp(&y.0));
            top1 += usize::from(ranked[0].1 == *kind);
            top3 += ranked[..3].iter().filter(|r| r.1 == *kind).count();
        }
        assert!(top1 >= 22, "closest is the same kind: {top1} / 24");
        assert!(top3 >= 64, "top 3 the same kind: {top3} / 72");
    }

    #[test]
    fn distance_is_zero_for_equal_and_symmetric() {
        let a = Features([1.0; FEATURES]);
        let mut b = a;
        b.0[3] = 4.0;
        let s = [1.0; FEATURES];
        assert_eq!(distance(&a, &a, &s), 0.0);
        assert!((distance(&a, &b, &s) - distance(&b, &a, &s)).abs() < 1e-6);
        assert!(distance(&a, &b, &s) > 0.0);
    }
}
