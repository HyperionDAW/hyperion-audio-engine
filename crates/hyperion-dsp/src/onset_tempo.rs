//! A small onset-based tempo estimator for loops and drum breaks.
//!
//! The preview analysis uses it when a file carries no tempo tag, and the sample flip uses it to
//! find the grid. It is a heuristic, not a beat tracker: it takes the energy rise of the signal
//! (5 ms frames), autocorrelates it over lags that correspond to 60..200 BPM and picks the
//! strongest lag with a gentle preference for tempos near 120 BPM (so a loop at 120 does not read
//! as 60). The confidence is the autocorrelation peak relative to zero lag.

// Time and sample-count arithmetic: counts stay far below f64 precision limits and the
// float to index casts are of clamped, non-negative values.
#![allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]

/// Slowest tempo considered.
pub const MIN_BPM: f64 = 60.0;
/// Fastest tempo considered.
pub const MAX_BPM: f64 = 200.0;
/// Confidence at or above which the legacy preview trusted a measured tempo.
pub const TRUSTED_CONFIDENCE: f64 = 0.28;

/// A tempo measurement.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TempoEstimate {
    /// Beats per minute.
    pub bpm: f64,
    /// 0..1: how clearly periodic the onsets are.
    pub confidence: f64,
}

/// Onset strength per 5 ms frame: the positive rise of the frame energy in dB.
#[must_use]
pub fn onset_envelope(mono: &[f32], sample_rate: u32) -> (Vec<f32>, f64) {
    let hop = (sample_rate / 200).max(1) as usize;
    let mut energy = Vec::with_capacity(mono.len() / hop + 1);
    for frame in mono.chunks(hop) {
        let e = frame.iter().map(|s| s * s).sum::<f32>();
        // Frame sizes are small.
        #[allow(clippy::cast_precision_loss)]
        let mean = e / frame.len() as f32;
        energy.push(10.0 * (mean + 1e-9).log10());
    }
    let mut env = vec![0.0_f32; energy.len()];
    for i in 1..energy.len() {
        env[i] = (energy[i] - energy[i - 1]).max(0.0);
    }
    let frame_rate = f64::from(sample_rate) / hop as f64;
    (env, frame_rate)
}

/// Estimates the tempo of `mono`, or `None` for material too short or too flat to tell.
#[must_use]
pub fn estimate_bpm(mono: &[f32], sample_rate: u32) -> Option<TempoEstimate> {
    if sample_rate == 0 || mono.len() < sample_rate as usize * 2 {
        return None;
    }
    let (env, frame_rate) = onset_envelope(mono, sample_rate);
    // Remove the mean so silence between onsets does not correlate with itself.
    let mean = env.iter().sum::<f32>() / env.len() as f32;
    let env: Vec<f32> = env.iter().map(|v| v - mean).collect();
    let zero: f64 = env.iter().map(|v| f64::from(*v) * f64::from(*v)).sum();
    if zero < 1e-6 {
        return None;
    }
    let lag_for = |bpm: f64| (frame_rate * 60.0 / bpm).round();
    // Lags are small positive integers.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let (min_lag, max_lag) = (lag_for(MAX_BPM) as usize, lag_for(MIN_BPM) as usize);
    let mut best: Option<(usize, f64, f64)> = None; // (lag, weighted, raw)
    for lag in min_lag.max(1)..=max_lag.min(env.len() - 1) {
        let mut acc = 0.0_f64;
        for i in lag..env.len() {
            acc += f64::from(env[i]) * f64::from(env[i - lag]);
        }
        // Normalise by the overlap so long lags are not punished.
        let overlap = (env.len() - lag) as f64 / env.len() as f64;
        let raw = acc / zero / overlap;
        let bpm = frame_rate * 60.0 / lag as f64;
        let octave = (bpm / 120.0).log2();
        let weight = (-0.5 * (octave / 1.0).powi(2)).exp();
        let weighted = raw * weight;
        if best.is_none_or(|(_, w, _)| weighted > w) {
            best = Some((lag, weighted, raw));
        }
    }
    let (lag, _, raw) = best?;
    if raw <= 0.0 {
        return None;
    }
    Some(TempoEstimate {
        bpm: frame_rate * 60.0 / lag as f64,
        confidence: raw.clamp(0.0, 1.0),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// A click (short decaying burst) every `period` seconds.
    pub(crate) fn clicks(period: f64, seconds: f64, rate: u32) -> Vec<f32> {
        let n = (seconds * f64::from(rate)) as usize;
        let step = (period * f64::from(rate)) as usize;
        let mut v = vec![0.0_f32; n];
        let mut at = 0;
        while at < n {
            for k in 0..(rate / 100) as usize {
                if at + k < n {
                    let env = 1.0 - k as f32 / (rate / 100) as f32;
                    v[at + k] = if k % 2 == 0 { env } else { -env };
                }
            }
            at += step;
        }
        v
    }

    #[test]
    fn finds_120_bpm_in_a_click_train() {
        let est = estimate_bpm(&clicks(0.5, 12.0, 8000), 8000).unwrap();
        assert!((est.bpm - 120.0).abs() < 1.5, "{}", est.bpm);
        assert!(est.confidence > TRUSTED_CONFIDENCE, "{}", est.confidence);
    }

    #[test]
    fn finds_90_bpm_in_a_click_train() {
        let est = estimate_bpm(&clicks(60.0 / 90.0, 14.0, 8000), 8000).unwrap();
        assert!((est.bpm - 90.0).abs() < 2.0, "{}", est.bpm);
    }

    #[test]
    fn silence_and_short_material_have_no_tempo() {
        assert!(estimate_bpm(&vec![0.0; 40_000], 8000).is_none());
        assert!(estimate_bpm(&clicks(0.5, 1.0, 8000), 8000).is_none());
        assert!(estimate_bpm(&[], 0).is_none());
    }
}
