//! Quick tempo and key analysis of mono audio (matches HyperION 1.x behaviour), behind the
//! arrangement clip menu's "Analyze Tempo" and "Detect Key / Scale".
//!
//! * [`decimate`]: every `stride`-th sample after a Kaiser-windowed sinc low-pass (the caller
//!   decimates to about 11 kHz).
//! * Tempo ([`detect_tempo`]): spectral flux of log magnitudes (1024-point frames, 100 Hz
//!   envelope). A regular attack train gives the tempo directly; otherwise a normalised
//!   multi-lag autocorrelation over 40..240 BPM, refined over several beats. The octave is
//!   chosen by pulse salience under a log-normal prior around 120 BPM.
//! * Key ([`detect_key`]): a magnitude chroma of 4096-point frames over MIDI 36..95, each frame
//!   normalised, handed to the shared detector ([`crate::key_profile`]).

// Sample and frame arithmetic: counts stay far below f64 precision limits, and float to
// index casts are of clamped, non-negative values.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::cast_possible_wrap
)]

use crate::spectral::RealFft;

/// Pitch class names, sharps (the old analyzer's spelling).
pub const NOTE_NAMES: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];

/// What an analysis found.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Found {
    /// A tempo in BPM.
    Tempo {
        /// Beats per minute (not rounded).
        bpm: f64,
        /// 0..1.
        confidence: f32,
    },
    /// A key.
    Key {
        /// Pitch class of the tonic, 0 = C.
        root: usize,
        /// Minor (else major).
        minor: bool,
        /// 0..1.
        confidence: f32,
    },
}

/// The old analyzer's failure texts.
pub mod errors {
    /// The file cannot be opened or holds no audio.
    pub const UNREADABLE: &str = "The clip audio file is unreadable.";
    /// The window could not be read.
    pub const WINDOW: &str = "Could not read the clip analysis window.";
    /// Nothing above -100 dBFS.
    pub const SILENT: &str = "The selected clip region is silent.";
    /// Fewer than 200 envelope frames (about 2 s).
    pub const TOO_SHORT: &str = "The clip is too short for tempo detection.";
    /// No periodicity.
    pub const NO_PULSE: &str = "No stable tempo pulse was detected.";
    /// No key correlates.
    pub const NO_KEY: &str = "No stable tonal centre was detected.";
    /// The worker thread ended without a result.
    pub const FAILED: &str = "Analysis failed.";
}

/// Modified Bessel function of the first kind, order 0 (the Kaiser window).
fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term) = (1.0, 1.0);
    for k in 1..32 {
        let t = x * 0.5 / f64::from(k);
        term *= t * t;
        sum += term;
        if term < sum * 1.0e-12 {
            break;
        }
    }
    sum
}

/// Every `stride`-th sample of `input` after a Kaiser-windowed sinc low-pass (cymbals and
/// sibilance would otherwise alias into the note range).
pub fn decimate(input: &[f32], stride: usize) -> Vec<f32> {
    if stride <= 1 {
        return input.to_vec();
    }
    let taps = 16 * stride + 1;
    let half = taps / 2;
    let cutoff = 0.45 / stride as f64;
    let beta = 8.0;
    let i0_beta = bessel_i0(beta);
    let mut kernel: Vec<f64> = (0..taps)
        .map(|k| {
            let n = k as f64 - half as f64;
            let x = 2.0 * cutoff * n;
            let sinc = if n == 0.0 {
                1.0
            } else {
                (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x)
            };
            let r = n / half as f64;
            2.0 * cutoff * sinc * bessel_i0(beta * (1.0 - r * r).max(0.0).sqrt()) / i0_beta
        })
        .collect();
    let sum: f64 = kernel.iter().sum();
    for value in &mut kernel {
        *value /= sum;
    }
    let size = input.len();
    (0..size / stride)
        .map(|i| {
            let centre = i * stride;
            let mut value = 0.0;
            for (k, weight) in kernel.iter().enumerate().skip(half.saturating_sub(centre)) {
                let at = centre + k - half;
                if at >= size {
                    break;
                }
                value += weight * f64::from(input[at]);
            }
            value as f32
        })
        .collect()
}

/// A periodic Hann window of `n` points.
fn hann(n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / n as f32).cos())
        .collect()
}

/// Normalised correlation of `onset` with itself `lag` frames later (0 outside the range).
fn correlation(onset: &[f64], lag: i64) -> f64 {
    if lag <= 0 || lag as usize >= onset.len() {
        return 0.0;
    }
    let lag = lag as usize;
    let (mut xy, mut xx, mut yy) = (0.0, 0.0, 0.0);
    for i in lag..onset.len() {
        let (a, b) = (onset[i], onset[i - lag]);
        xy += a * b;
        xx += a * a;
        yy += b * b;
    }
    xy / (xx * yy).max(1.0e-12).sqrt()
}

/// The parabola peak offset around `centre` (-0.5..0.5; 0 when not a maximum).
fn parabola(left: f64, centre: f64, right: f64) -> f64 {
    let curvature = left - 2.0 * centre + right;
    if curvature < -1.0e-12 {
        (0.5 * (left - right) / curvature).clamp(-0.5, 0.5)
    } else {
        0.0
    }
}

/// Of the octaves related to `bpm` within 55..215, the one with the strongest pulse (the beat
/// lag plus its subdivisions) under a log-normal prior around 120 BPM: autocorrelation alone
/// cannot tell 70 from 140.
fn choose_octave(onset: &[f64], envelope_rate: f64, bpm: f64) -> f64 {
    let strength = |candidate: f64| {
        let lag = 60.0 * envelope_rate / candidate;
        let whole = lag.floor();
        let fraction = lag - whole;
        let whole = whole as i64;
        (1.0 - fraction) * correlation(onset, whole) + fraction * correlation(onset, whole + 1)
    };
    let (mut best_bpm, mut best_score) = (bpm, -1.0);
    for ratio in [1.0 / 3.0, 0.5, 2.0 / 3.0, 1.0, 1.5, 2.0, 3.0] {
        let candidate = bpm * ratio;
        if !(55.0..=215.0).contains(&candidate) {
            continue;
        }
        let octaves = (candidate / 120.0).log2() / 0.6;
        let salience = strength(candidate)
            + 0.5 * strength(candidate * 2.0)
            + 0.25 * strength(candidate * 4.0);
        let score = salience * (-0.5 * octaves * octaves).exp();
        if score > best_score {
            best_score = score;
            best_bpm = candidate;
        }
    }
    best_bpm
}

/// The onset envelope: positive spectral flux of `log1p(10 |X|)` per hop (about 100 Hz).
fn onset_envelope(audio: &[f32], sample_rate: f64) -> (Vec<f64>, f64) {
    const N: usize = 1024;
    let hop = ((sample_rate / 100.0).round() as usize).max(32);
    let window = hann(N);
    let Ok(mut fft) = RealFft::new(N) else {
        return (Vec::new(), sample_rate / hop as f64);
    };
    let mut frame = vec![0.0_f32; N];
    let mut mags = vec![0.0_f32; N / 2 + 1];
    let mut previous = vec![0.0_f32; N / 2 + 1];
    let mut onset = Vec::new();
    let mut pos = 0;
    while pos + N <= audio.len() {
        for (f, (s, w)) in frame
            .iter_mut()
            .zip(audio[pos..pos + N].iter().zip(&window))
        {
            *f = s * w;
        }
        fft.magnitudes(&frame, &mut mags);
        let mut flux = 0.0;
        for bin in 1..previous.len() {
            // Log-compressed: quiet hats and ghost notes still mark the pulse.
            let magnitude = (mags[bin] * 10.0).ln_1p();
            flux += f64::from((magnitude - previous[bin]).max(0.0));
            previous[bin] = magnitude;
        }
        onset.push(flux);
        pos += hop;
    }
    (onset, sample_rate / hop as f64)
}

/// The tempo of `audio` at `sample_rate` (the old `detectTempo`).
pub fn detect_tempo(audio: &[f32], sample_rate: f64) -> Result<Found, &'static str> {
    let (mut onset, envelope_rate) = onset_envelope(audio, sample_rate);
    if onset.len() < 200 {
        return Err(errors::TOO_SHORT);
    }
    let mean = onset.iter().sum::<f64>() / onset.len() as f64;
    let threshold = mean * 6.0;
    let mut peaks: Vec<usize> = Vec::new();
    let mut last: i64 = -1000;
    for i in 1..onset.len() - 1 {
        if onset[i] > threshold
            && onset[i] >= onset[i - 1]
            && onset[i] > onset[i + 1]
            && i as i64 - last >= 25
        {
            peaks.push(i);
            last = i as i64;
        }
    }
    let (mut regular_bpm, mut regular_confidence, mut unaccented) = (0.0, 0.0_f32, false);
    if peaks.len() >= 8 {
        let (first, end) = (peaks[0], peaks[peaks.len() - 1]);
        let gaps = (peaks.len() - 1) as f64;
        let mean_gap = (end - first) as f64 / gaps;
        let deviation = peaks
            .windows(2)
            .map(|w| ((w[1] - w[0]) as f64 - mean_gap).abs())
            .sum::<f64>()
            / (gaps * mean_gap);
        let bpm = 60.0 * envelope_rate / mean_gap;
        // Only a genuinely regular attack train may bypass the correlation.
        if deviation < 0.035 && (40.0..=240.0).contains(&bpm) {
            regular_bpm = bpm;
            regular_confidence = (1.0 - deviation * 3.0) as f32;
        }
        // Attacks of equal strength carry no slower metre: a plain 180 BPM click stays 180.
        let contrast = |group: usize| {
            let (mut sum, mut n) = ([0.0_f64; 3], [0_u32; 3]);
            for (i, &p) in peaks.iter().enumerate() {
                sum[i % group] += onset[p - 1] + onset[p] + onset[p + 1];
                n[i % group] += 1;
            }
            let (mut low, mut high) = (f64::MAX, 0.0_f64);
            for g in 0..group {
                let m = sum[g] / f64::from(n[g].max(1));
                low = low.min(m);
                high = high.max(m);
            }
            if high > 0.0 { (high - low) / high } else { 0.0 }
        };
        unaccented = regular_bpm > 0.0 && contrast(2) < 0.15 && contrast(3) < 0.15;
    }
    for value in &mut onset {
        *value = (*value - mean).max(0.0);
    }
    if regular_bpm > 0.0 {
        let bpm = if unaccented && (55.0..=215.0).contains(&regular_bpm) {
            regular_bpm
        } else {
            choose_octave(&onset, envelope_rate, regular_bpm)
        };
        return Ok(Found::Tempo {
            bpm,
            confidence: regular_confidence,
        });
    }
    let min_lag = (60.0 * envelope_rate / 240.0).floor() as i64;
    let max_lag = (60.0 * envelope_rate / 40.0).ceil() as i64;
    let (mut best, mut second, mut best_lag) = (0.0, 0.0, 0_i64);
    for lag in min_lag..=max_lag {
        let score = correlation(&onset, lag)
            + 0.16 * correlation(&onset, lag * 2)
            + 0.08 * correlation(&onset, lag * 3);
        if score > best {
            second = best;
            best = score;
            best_lag = lag;
        } else if score > second {
            second = score;
        }
    }
    if best_lag <= 0 || best <= 1.0e-12 {
        return Err(errors::NO_PULSE);
    }
    let initial = best_lag as f64
        + parabola(
            correlation(&onset, best_lag - 1),
            correlation(&onset, best_lag),
            correlation(&onset, best_lag + 1),
        );
    // The period over several beats: one envelope frame would move it by BPMs near 120.
    let (mut weighted, mut total) = (0.0, 0.0);
    for multiple in 1..=8_i64 {
        let expected = (initial * multiple as f64).round() as i64;
        let radius = ((expected as f64 * 0.04).ceil() as i64).max(2);
        let (mut peak_lag, mut strength) = (expected, 0.0);
        for lag in expected - radius..=expected + radius {
            let score = correlation(&onset, lag);
            if score > strength {
                strength = score;
                peak_lag = lag;
            }
        }
        if strength < 0.05 || (peak_lag - expected).abs() == radius {
            continue;
        }
        let fractional = parabola(
            correlation(&onset, peak_lag - 1),
            correlation(&onset, peak_lag),
            correlation(&onset, peak_lag + 1),
        );
        let weight = strength * multiple as f64;
        weighted += (peak_lag as f64 + fractional) / multiple as f64 * weight;
        total += weight;
    }
    let period = if total > 0.0 {
        weighted / total
    } else {
        initial
    };
    Ok(Found::Tempo {
        bpm: choose_octave(&onset, envelope_rate, 60.0 * envelope_rate / period),
        confidence: ((best - second) / best * 3.0).clamp(0.0, 1.0) as f32,
    })
}

/// The key of `audio` at `sample_rate` (the old `detectKey`).
pub fn detect_key(audio: &[f32], sample_rate: f64) -> Result<Found, &'static str> {
    const N: usize = 4096;
    let window = hann(N);
    let mut fft = RealFft::new(N).map_err(|_| errors::FAILED)?;
    let mut frame = vec![0.0_f32; N];
    let mut mags = vec![0.0_f32; N / 2 + 1];
    let mut chroma = [0.0_f64; 12];
    let mut frames: Vec<[f64; 12]> = Vec::new();
    let mut start = 0;
    while start + N <= audio.len() {
        for (f, (s, w)) in frame
            .iter_mut()
            .zip(audio[start..start + N].iter().zip(&window))
        {
            *f = s * w;
        }
        fft.magnitudes(&frame, &mut mags);
        let mut local = [0.0_f64; 12];
        for (bin, magnitude) in mags.iter().enumerate().take(N / 2 + 1).skip(1) {
            let midi = 69.0 + 12.0 * (bin as f64 * sample_rate / (N as f64 * 440.0)).log2();
            if !(36.0..=95.0).contains(&midi) {
                continue;
            }
            let note = midi.floor();
            let fraction = midi - note;
            let note = note as usize;
            // Magnitude, not power: the bass note does not outweigh the chord tones.
            let value = f64::from(*magnitude);
            local[note % 12] += value * (1.0 - fraction);
            local[(note + 1) % 12] += value * fraction;
        }
        let norm = local.iter().map(|v| v * v).sum::<f64>().sqrt();
        if norm > 1.0e-12 {
            let mut unit = [0.0_f64; 12];
            for ((c, u), l) in chroma.iter_mut().zip(&mut unit).zip(local) {
                *u = l / norm;
                *c += *u;
            }
            frames.push(unit);
        }
        start += N / 2;
    }
    // The last 15 % of the frames: where a melody comes home (the shared detector's tie-break).
    let tail = (frames.len() * 15).div_ceil(100).max(1).min(frames.len());
    let mut last = [0.0_f64; 12];
    for unit in &frames[frames.len() - tail..] {
        for (l, u) in last.iter_mut().zip(unit) {
            *l += u;
        }
    }
    let Some(fit) = crate::key_profile::detect(&chroma, Some(&last)) else {
        return Err(errors::NO_KEY);
    };
    Ok(Found::Key {
        root: fit.root,
        minor: fit.minor,
        confidence: ((fit.score - fit.second) / fit.score * 6.0).clamp(0.0, 1.0) as f32,
    })
}

/// The pitch class of a key name ("C", "c#", "Db", "Bb"), `None` when it is none.
#[must_use]
pub fn pitch_class(name: &str) -> Option<usize> {
    let name = name.trim().to_uppercase();
    let name = name
        .replace("DB", "C#")
        .replace("EB", "D#")
        .replace("GB", "F#")
        .replace("AB", "G#")
        .replace("BB", "A#");
    NOTE_NAMES.iter().position(|n| *n == name)
}

/// Whether a scale name is of the minor family (minor, dorian, phrygian, locrian).
#[must_use]
pub fn minor_family(scale: &str) -> bool {
    let scale = scale.to_lowercase();
    ["minor", "dorian", "phrygian", "locrian"]
        .iter()
        .any(|s| scale.contains(s))
}

/// The semitones (-6..=6) that move a key `(root, minor)` to the project key, comparing
/// relative-major tonics so E major to D minor fits by the real distance.
#[must_use]
pub fn semitones_to(source: (usize, bool), target: (usize, bool)) -> i32 {
    let tonic = |(root, minor): (usize, bool)| (root + if minor { 3 } else { 0 }) % 12;
    let mut delta = tonic(target) as i32 - tonic(source) as i32;
    while delta > 6 {
        delta -= 12;
    }
    while delta < -6 {
        delta += 12;
    }
    delta
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::float_cmp)]
mod tests {
    use super::*;

    fn clicks(bpm: f64, rate: f64, seconds: f64) -> Vec<f32> {
        let len = (rate * seconds) as usize;
        let period = (rate * 60.0 / bpm) as usize;
        let mut out = vec![0.0_f32; len];
        for start in (0..len).step_by(period) {
            for (i, s) in out.iter_mut().skip(start).take(200).enumerate() {
                *s = (i as f32 * 0.3).sin() * (1.0 - i as f32 / 200.0);
            }
        }
        out
    }

    #[test]
    fn a_click_train_reads_its_tempo_and_a_short_one_is_refused() {
        let rate = 11_025.0;
        let Found::Tempo { bpm, .. } = detect_tempo(&clicks(124.0, rate, 12.0), rate).unwrap()
        else {
            panic!("tempo");
        };
        assert!((bpm - 124.0).abs() < 1.0, "{bpm}");
        assert_eq!(
            detect_tempo(&clicks(124.0, rate, 1.0), rate),
            Err(errors::TOO_SHORT)
        );
    }

    #[test]
    fn a_minor_triad_reads_as_its_key_and_keys_fit_by_relative_tonic() {
        let rate = 11_025.0;
        // A minor: A2, C4, E4, A4 held.
        let notes = [45.0, 60.0, 64.0, 69.0];
        let audio: Vec<f32> = (0..(rate * 4.0) as usize)
            .map(|i| {
                notes
                    .iter()
                    .map(|n: &f64| {
                        let f = 440.0 * ((n - 69.0) / 12.0).exp2();
                        (std::f64::consts::TAU * f * i as f64 / rate).sin() as f32 * 0.2
                    })
                    .sum()
            })
            .collect();
        let Found::Key { root, minor, .. } = detect_key(&audio, rate).unwrap() else {
            panic!("key");
        };
        assert_eq!((root, minor), (9, true));
        assert_eq!(pitch_class("Bb"), Some(10));
        assert_eq!(pitch_class("x"), None);
        // E major to D minor: relative-major tonics E and F, one semitone up (the old rule).
        assert_eq!(semitones_to((4, false), (2, true)), 1);
        // A minor to G major: C to G, five down (the shorter way round).
        assert_eq!(semitones_to((9, true), (7, false)), -5);
        assert_eq!(semitones_to((0, false), (0, false)), 0);
        assert!(minor_family("Natural Minor") && !minor_family("Major"));
    }

    /// The application's path: 48 kHz decimated by 4.
    fn reduced(audio: &[f32]) -> (Vec<f32>, f64) {
        let rate: f64 = 48_000.0;
        let stride = (rate / 11_025.0_f64).floor() as usize;
        (decimate(audio, stride), rate / stride as f64)
    }

    /// The tempo fixtures of HyperION 1.x: 16 s of decaying 480-sample pings from
    /// beat 0.2 s, at 60, 80, 124 and 180 BPM, each within 0.5 BPM and no octave folding.
    #[test]
    fn the_legacy_pulse_trains_keep_their_tempo_without_octave_folding() {
        let rate: f64 = 48_000.0;
        for target in [60.0, 80.0, 124.0, 180.0] {
            let mut audio = vec![0.0_f32; (rate * 16.0) as usize];
            let mut beat = 0.2;
            while beat < 16.0 {
                let start = (beat * rate).round() as usize;
                for (i, s) in audio.iter_mut().skip(start).take(480).enumerate() {
                    *s = 0.8 * (-(i as f32) / 80.0).exp() * (i as f32 * 0.8).cos();
                }
                beat += 60.0 / target;
            }
            let (audio, rate) = reduced(&audio);
            let Ok(Found::Tempo { bpm, .. }) = detect_tempo(&audio, rate) else {
                panic!("no tempo at {target}");
            };
            assert!((bpm - target).abs() < 0.5, "{target} BPM read as {bpm}");
        }
    }

    /// The legacy tonal fixtures: a root in octave 3 plus third and fifth in octave 4, for C, D,
    /// F# and A#, major and minor, 6 s each.
    #[test]
    fn the_legacy_triads_read_as_their_eight_keys() {
        let rate: f64 = 48_000.0;
        for root in [0_usize, 2, 6, 10] {
            for minor in [false, true] {
                let notes = [
                    48 + root,
                    60 + root + if minor { 3 } else { 4 },
                    60 + root + 7,
                ];
                let audio: Vec<f32> = (0..(rate * 6.0) as usize)
                    .map(|i| {
                        notes
                            .iter()
                            .enumerate()
                            .map(|(n, note)| {
                                let f = 440.0 * ((*note as f64 - 69.0) / 12.0).exp2();
                                let level = if n == 0 { 0.35 } else { 0.2 };
                                level * (std::f64::consts::TAU * f * i as f64 / rate).sin() as f32
                            })
                            .sum()
                    })
                    .collect();
                let (audio, rate) = reduced(&audio);
                let Ok(Found::Key {
                    root: found,
                    minor: found_minor,
                    ..
                }) = detect_key(&audio, rate)
                else {
                    panic!("no key for {root} {minor}");
                };
                assert_eq!(
                    (NOTE_NAMES[found], found_minor),
                    (NOTE_NAMES[root], minor),
                    "triad on {} {}",
                    NOTE_NAMES[root],
                    if minor { "minor" } else { "major" }
                );
            }
        }
    }
}
