//! Pitch tracking for PitchLab: a YIN tracker on a ~11–12 kHz copy of the clip, with octave
//! slips folded back and a rule-based voicing decision.
//!
//! The legacy HyperTune analysis is a native YIN (it replaced an external pYIN worker); this
//! module reproduces its documented behaviour:
//!
//! * channels are averaged to mono, then decimated by `max(1, floor(rate / 11000))` with a
//!   Kaiser-windowed sinc low-pass evaluated only at the kept samples;
//! * the decimated signal is advanced by 13 ms so each frame lines up with the voice;
//! * one frame every [`HOP_SECONDS`] from 0, a 32 ms YIN window, lags covering 55 Hz–2 kHz,
//!   cumulative-mean-normalised difference, threshold `0.10 + 0.15 * sensitivity`, a weaker
//!   global-minimum fallback, parabolic refinement and a MIDI range of 24–108;
//! * a frame further than 8 semitones from the median of its voiced neighbours moves by whole
//!   octaves toward it;
//! * voiced = clarity at least `min_clarity` and RMS no more than `floor_db` under the clip's
//!   loud level (95th percentile), with voiced islands shorter than `min_island` frames dropped.
//!
//! Offline only: it allocates and is not meant for the audio thread.

use crate::spectral::bessel_i0;
use core::fmt;

/// Seconds between frames (the hop the legacy pYIN worker used, kept for note timing).
pub const HOP_SECONDS: f64 = 0.016;

/// Lowest sample rate the tracker accepts.
pub const MIN_RATE: f64 = 4000.0;

/// One analysis frame.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PitchFrame {
    /// Frame time in seconds from the start of the clip.
    pub time: f64,
    /// Detected frequency in Hz; 0 when no pitch was found.
    pub hz: f32,
    /// Detected pitch as a fractional MIDI note; 0 when no pitch was found.
    pub midi: f32,
    /// Whether the frame counts as sung/played pitch.
    pub voiced: bool,
    /// Periodicity (YIN clarity) in 0..=1; 0 when no pitch was found.
    pub confidence: f32,
}

/// Voicing and threshold settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackOptions {
    /// YIN sensitivity in 0..=1; the threshold is `0.10 + 0.15 * sensitivity`.
    pub sensitivity: f32,
    /// Lowest clarity that counts as voiced.
    pub min_clarity: f32,
    /// Level floor in dB under the clip's loud (95th percentile) frame RMS.
    pub floor_db: f32,
    /// Shortest voiced run in frames; shorter runs are unvoiced.
    pub min_island: usize,
}

impl Default for TrackOptions {
    fn default() -> Self {
        Self {
            sensitivity: 0.5,
            min_clarity: 0.6,
            floor_db: -40.0,
            min_island: 3,
        }
    }
}

/// Tracker errors.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TrackError {
    /// The sample rate is not finite or is below [`MIN_RATE`].
    InvalidRate(f64),
    /// The cancel callback returned `true`.
    Cancelled,
}

impl fmt::Display for TrackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRate(rate) => write!(f, "sample rate {rate} is below {MIN_RATE} Hz"),
            Self::Cancelled => f.write_str("pitch tracking was cancelled"),
        }
    }
}

impl std::error::Error for TrackError {}

/// Averages channels to mono (each channel weighted `1 / channels`). Non-finite samples count
/// as 0; shorter channels are zero-extended to the longest one.
#[must_use]
pub fn downmix(channels: &[&[f32]]) -> Vec<f32> {
    let len = channels.iter().map(|c| c.len()).max().unwrap_or(0);
    let mut out = vec![0.0f32; len];
    if channels.is_empty() {
        return out;
    }
    let gain = 1.0 / channels.len() as f32;
    for channel in channels {
        for (o, &s) in out.iter_mut().zip(channel.iter()) {
            if s.is_finite() {
                *o += s * gain;
            }
        }
    }
    out
}

/// Tracks the pitch of `mono` at `rate` Hz. Returns one frame per [`HOP_SECONDS`] from 0 (an
/// empty vector for empty input). `cancel` is polled every 64 frames.
///
/// # Errors
/// [`TrackError::InvalidRate`] for a rate below [`MIN_RATE`]; [`TrackError::Cancelled`] when
/// `cancel` returns `true`.
pub fn track_pitch(
    mono: &[f32],
    rate: f64,
    options: &TrackOptions,
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<PitchFrame>, TrackError> {
    if !rate.is_finite() || rate < MIN_RATE {
        return Err(TrackError::InvalidRate(rate));
    }
    if mono.is_empty() {
        return Ok(Vec::new());
    }
    let stride = ((rate / 11_000.0).floor() as usize).max(1);
    let mut x = decimate(mono, stride);
    let reduced = rate / stride as f64;
    // The difference window starts half the longest lag before the frame centre, so a frame
    // hears the voice early; advance the input by that much and keep frames at i * hop.
    let lead = (0.013 * reduced).round() as usize;
    if x.len() > lead {
        x.drain(..lead);
        x.resize(x.len() + lead, 0.0);
    }
    let raw = yin_frames(&x, reduced, options.sensitivity, cancel)?;
    let hop = ((reduced * HOP_SECONDS).round()).max(1.0) / reduced;

    let mut levels: Vec<f32> = raw.iter().map(|f| f.rms).filter(|&r| r > 0.0).collect();
    let loud = if levels.is_empty() {
        0.0
    } else {
        let at = levels.len() * 95 / 100;
        *levels.select_nth_unstable_by(at, f32::total_cmp).1
    };
    let floor = loud * 10.0f32.powf(options.floor_db / 20.0);

    let mut out: Vec<PitchFrame> = raw
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let mut o = PitchFrame {
                time: i as f64 * hop,
                ..PitchFrame::default()
            };
            if let Some(midi) = f.pitch {
                o.midi = midi;
                o.hz = (440.0 * 2.0f64.powf((f64::from(midi) - 69.0) / 12.0)) as f32;
                o.confidence = f.clarity;
                o.voiced = f.clarity >= options.min_clarity && f.rms >= floor;
            }
            o
        })
        .collect();

    drop_short_islands(&mut out, options.min_island);
    Ok(out)
}

/// Unvoices every voiced run shorter than `min_island` frames (a click or a breath).
fn drop_short_islands(frames: &mut [PitchFrame], min_island: usize) {
    let mut i = 0;
    while i < frames.len() {
        if !frames[i].voiced {
            i += 1;
            continue;
        }
        let j = i + frames[i..].iter().take_while(|f| f.voiced).count();
        if j - i < min_island {
            for f in &mut frames[i..j] {
                f.voiced = false;
            }
        }
        i = j;
    }
}

/// Windowed-sinc low-pass (Kaiser β 6, `8 * stride + 1` taps, cutoff `0.45 / stride` cycles
/// per sample, unity DC gain) evaluated only at every `stride`-th sample.
fn decimate(input: &[f32], stride: usize) -> Vec<f32> {
    if stride <= 1 {
        return input.to_vec();
    }
    let taps = 8 * stride + 1;
    let half = taps / 2;
    let cutoff = 0.45 / stride as f64;
    let beta = 6.0;
    let i0_beta = bessel_i0(beta);
    let mut kernel: Vec<f64> = (0..taps)
        .map(|k| {
            let n = k as f64 - half as f64;
            let x = 2.0 * cutoff * n;
            let r = n / half as f64;
            let sinc = if n == 0.0 {
                1.0
            } else {
                (core::f64::consts::PI * x).sin() / (core::f64::consts::PI * x)
            };
            sinc * bessel_i0(beta * (1.0 - r * r).max(0.0).sqrt()) / i0_beta
        })
        .collect();
    let sum: f64 = kernel.iter().sum();
    for v in &mut kernel {
        *v /= sum;
    }
    let size = input.len();
    (0..size / stride)
        .map(|i| {
            let centre = i * stride;
            let mut value = 0.0f64;
            for (k, &h) in kernel.iter().enumerate() {
                let Some(at) = (centre + k).checked_sub(half) else {
                    continue;
                };
                if at >= size {
                    break;
                }
                let s = input[at];
                if s.is_finite() {
                    value += h * f64::from(s);
                }
            }
            value as f32
        })
        .collect()
}

/// Raw YIN result of one frame.
#[derive(Debug, Clone, Copy, Default)]
struct RawFrame {
    pitch: Option<f32>,
    clarity: f32,
    rms: f32,
}

fn yin_frames(
    x: &[f32],
    rate: f64,
    sensitivity: f32,
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<RawFrame>, TrackError> {
    let window = ((rate * 0.032).round() as usize).max(64);
    let min_lag = ((rate / 2000.0).floor() as usize).max(2);
    let max_lag = ((rate / 55.0).ceil() as usize).max(min_lag + 4);
    let span = window + max_lag;
    let hop = ((rate * HOP_SECONDS).round() as usize).max(1);
    let threshold = 0.10 + 0.15 * sensitivity.clamp(0.0, 1.0);
    let total = x.len();
    let mut frame = vec![0.0f32; span];
    let mut diff = vec![1.0f32; max_lag + 2];
    let mut frames = Vec::with_capacity(total / hop + 1);
    let mut centre = 0usize;
    while centre < total {
        if frames.len() % 64 == 0 && cancel() {
            return Err(TrackError::Cancelled);
        }
        for (i, slot) in frame.iter_mut().enumerate() {
            let at = (centre + i).checked_sub(span / 2);
            let v = at.and_then(|a| x.get(a)).copied().unwrap_or(0.0);
            *slot = if v.is_finite() { v } else { 0.0 };
        }
        let mut f = RawFrame::default();
        let from = max_lag / 2;
        let energy: f64 = frame[from..from + window]
            .iter()
            .map(|&v| f64::from(v) * f64::from(v))
            .sum();
        f.rms = (energy / window as f64).sqrt() as f32;
        if f.rms > 1.0e-4 {
            let mut cumulative = 0.0f64;
            diff[0] = 1.0;
            for lag in 1..=max_lag {
                let sum: f64 = frame[..window]
                    .iter()
                    .zip(&frame[lag..lag + window])
                    .map(|(&a, &b)| {
                        let d = a - b;
                        f64::from(d) * f64::from(d)
                    })
                    .sum();
                cumulative += sum;
                diff[lag] = if cumulative > 1.0e-12 {
                    (sum * lag as f64 / cumulative) as f32
                } else {
                    1.0
                };
            }
            let mut candidate = None;
            let mut lag = min_lag;
            while lag < max_lag {
                if diff[lag] < threshold {
                    while lag + 1 < max_lag && diff[lag + 1] < diff[lag] {
                        lag += 1;
                    }
                    candidate = Some(lag);
                    break;
                }
                lag += 1;
            }
            if candidate.is_none() {
                // No dip under the threshold: a clearly periodic global minimum still counts.
                let mut best = min_lag;
                for lag in min_lag..max_lag {
                    if diff[lag] < diff[best] {
                        best = lag;
                    }
                }
                if diff[best] < threshold + 0.12 {
                    candidate = Some(best);
                }
            }
            if let Some(c) = candidate {
                let mut period = c as f64;
                if c > 1 && c < max_lag {
                    let (a, b, d) = (
                        f64::from(diff[c - 1]),
                        f64::from(diff[c]),
                        f64::from(diff[c + 1]),
                    );
                    let den = a - 2.0 * b + d;
                    if den.abs() > 1.0e-9 {
                        period += (0.5 * (a - d) / den).clamp(-0.5, 0.5);
                    }
                }
                let hz = rate / period;
                let midi = 69.0 + 12.0 * (hz / 440.0).log2();
                if midi.is_finite() && (24.0..=108.0).contains(&midi) {
                    f.pitch = Some(midi as f32);
                    f.clarity = (1.0 - diff[c]).clamp(0.0, 1.0);
                }
            }
        }
        frames.push(f);
        centre += hop;
    }
    fold_octaves(&mut frames);
    Ok(frames)
}

/// Moves each voiced frame by whole octaves toward the median of the voiced frames within ±4
/// (needs at least 5), while it is more than 8 semitones away. Neighbours are read before any
/// frame moves.
fn fold_octaves(frames: &mut [RawFrame]) {
    let pitches: Vec<Option<f32>> = frames.iter().map(|f| f.pitch).collect();
    let mut around = Vec::with_capacity(9);
    for (i, frame) in frames.iter_mut().enumerate() {
        let Some(mut p) = frame.pitch else { continue };
        around.clear();
        let hi = (i + 5).min(pitches.len());
        around.extend(pitches[i.saturating_sub(4)..hi].iter().flatten().copied());
        if around.len() < 5 {
            continue;
        }
        let centre = median(&mut around);
        while p - centre > 8.0 {
            p -= 12.0;
        }
        while centre - p > 8.0 {
            p += 12.0;
        }
        frame.pitch = Some(p);
    }
}

/// Median of a non-empty slice (mean of the two middle values for an even count).
fn median(values: &mut [f32]) -> f32 {
    values.sort_unstable_by(f32::total_cmp);
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        0.5 * (values[mid - 1] + values[mid])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(hz: f64, rate: f64, seconds: f64, amp: f32) -> Vec<f32> {
        let n = (rate * seconds) as usize;
        (0..n)
            .map(|i| amp * (2.0 * core::f64::consts::PI * hz * i as f64 / rate).sin() as f32)
            .collect()
    }

    fn never() -> bool {
        false
    }

    fn voiced_midi(frames: &[PitchFrame]) -> Vec<f32> {
        frames.iter().filter(|f| f.voiced).map(|f| f.midi).collect()
    }

    #[test]
    fn frames_follow_the_hop_from_zero() {
        let x = sine(220.0, 48_000.0, 1.0, 0.5);
        let frames = track_pitch(&x, 48_000.0, &TrackOptions::default(), &never).unwrap();
        // 48 kHz decimates by 4 to 12 kHz; hop = 192 samples there.
        assert_eq!(frames.len(), 12_000_usize.div_ceil(192));
        assert_eq!(frames[0].time, 0.0);
        assert!((frames[1].time - 0.016).abs() < 1e-12);
    }

    #[test]
    fn sine_pitch_is_tracked_within_ten_cents() {
        for (hz, rate) in [
            (110.0, 44_100.0),
            (220.0, 48_000.0),
            (440.0, 44_100.0),
            (880.0, 96_000.0),
        ] {
            let x = sine(hz, rate, 1.0, 0.5);
            let frames = track_pitch(&x, rate, &TrackOptions::default(), &never).unwrap();
            let voiced = voiced_midi(&frames[4..frames.len() - 4]);
            assert!(voiced.len() > 40, "{hz} Hz: only {} voiced", voiced.len());
            let expected = 69.0 + 12.0 * (hz / 440.0).log2();
            for m in voiced {
                assert!(
                    (f64::from(m) - expected).abs() < 0.1,
                    "{hz} Hz @ {rate}: {m} vs {expected}"
                );
            }
        }
    }

    #[test]
    fn silence_and_noise_are_unvoiced() {
        let silence = vec![0.0f32; 48_000];
        let frames = track_pitch(&silence, 48_000.0, &TrackOptions::default(), &never).unwrap();
        assert!(frames.iter().all(|f| !f.voiced && f.hz == 0.0));

        let mut state = 0x1234_5678u32;
        let noise: Vec<f32> = (0..48_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state as f32 / u32::MAX as f32) - 0.5
            })
            .collect();
        let frames = track_pitch(&noise, 48_000.0, &TrackOptions::default(), &never).unwrap();
        let voiced = frames.iter().filter(|f| f.voiced).count();
        assert!(
            voiced * 10 < frames.len(),
            "{voiced} of {} noise frames voiced",
            frames.len()
        );
    }

    #[test]
    fn quiet_tail_under_the_floor_is_unvoiced() {
        let mut x = sine(220.0, 44_100.0, 1.0, 0.5);
        x.extend(sine(220.0, 44_100.0, 1.0, 0.5 * 10f32.powf(-50.0 / 20.0)));
        let frames = track_pitch(&x, 44_100.0, &TrackOptions::default(), &never).unwrap();
        let (loud, quiet) = frames.split_at(frames.len() / 2);
        assert!(loud.iter().filter(|f| f.voiced).count() > 50);
        assert!(quiet[4..].iter().all(|f| !f.voiced));
        // The quiet half still carries its pitch.
        assert!(quiet[10].hz > 200.0);
    }

    #[test]
    fn short_islands_are_dropped() {
        let pattern = [1, 1, 0, 1, 1, 1, 0, 1, 0, 1, 1, 1, 1];
        let mut frames: Vec<PitchFrame> = pattern
            .iter()
            .map(|&v| PitchFrame {
                voiced: v == 1,
                ..PitchFrame::default()
            })
            .collect();
        drop_short_islands(&mut frames, 3);
        let got: Vec<u8> = frames.iter().map(|f| u8::from(f.voiced)).collect();
        assert_eq!(got, vec![0, 0, 0, 1, 1, 1, 0, 0, 0, 1, 1, 1, 1]);
    }

    #[test]
    fn octave_slip_is_folded() {
        let mut frames: Vec<RawFrame> = (0..9)
            .map(|_| RawFrame {
                pitch: Some(57.0),
                clarity: 0.9,
                rms: 0.1,
            })
            .collect();
        frames[4].pitch = Some(69.2);
        fold_octaves(&mut frames);
        assert!((frames[4].pitch.unwrap() - 57.2).abs() < 1e-5);
        assert_eq!(frames[0].pitch, Some(57.0));
    }

    #[test]
    fn downmix_averages_and_extends() {
        let a = [1.0f32, 1.0, f32::NAN];
        let b = [0.0f32, -1.0, 1.0, 1.0];
        assert_eq!(downmix(&[&a, &b]), vec![0.5, 0.0, 0.5, 0.5]);
        assert!(downmix(&[]).is_empty());
    }

    #[test]
    fn bad_rate_and_cancel() {
        let x = sine(220.0, 8000.0, 0.5, 0.5);
        assert_eq!(
            track_pitch(&x, 3999.0, &TrackOptions::default(), &never),
            Err(TrackError::InvalidRate(3999.0))
        );
        assert!(track_pitch(&x, f64::NAN, &TrackOptions::default(), &never).is_err());
        assert_eq!(
            track_pitch(&x, 8000.0, &TrackOptions::default(), &|| true),
            Err(TrackError::Cancelled)
        );
        assert_eq!(
            track_pitch(&[], 8000.0, &TrackOptions::default(), &never),
            Ok(Vec::new())
        );
    }

    /// The speed test of HyperION 1.x: analysing a ~2 s one-shot and 30 s and 180 s
    /// sine takes (pitch track, curve, note segmentation) stays within 10 cents of the tone and
    /// at least 10 times faster than real time. The 10x floor is our choice. Run in release: `cargo
    /// test -p hyperion-dsp --release -- --ignored
    /// perf_hypertune --nocapture`.
    #[test]
    #[ignore = "perf: timing of the pitch analysis; run in release with --ignored --nocapture"]
    fn perf_hypertune_analysis_runs_at_least_ten_times_faster_than_real_time() {
        use crate::pitchlab::notes::{curve_from_frames, segment};
        use std::time::Instant;

        const FLOOR: f64 = 10.0;
        let (hz, rate) = (220.0, 48_000.0);
        let expected = 69.0 + 12.0 * (hz / 440.0_f64).log2();
        for seconds in [2.0, 30.0, 180.0] {
            let x = sine(hz, rate, seconds, 0.5);
            let t0 = Instant::now();
            let frames = track_pitch(&x, rate, &TrackOptions::default(), &never).unwrap();
            let t_track = t0.elapsed().as_secs_f64();
            let t1 = Instant::now();
            let (curve, step) = curve_from_frames(&frames);
            let notes = segment(&curve, step, seconds);
            let t_notes = t1.elapsed().as_secs_f64();
            let total = t_track + t_notes;
            let factor = seconds / total;
            println!(
                "HyperTune analysis {seconds:>5.0} s take: track {t_track:.3} s, curve+notes {t_notes:.3} s, \
                 total {total:.3} s = {factor:.0}x real time ({} frames, {} notes)",
                frames.len(),
                notes.len()
            );
            let voiced = voiced_midi(&frames[4..frames.len() - 4]);
            assert!(
                voiced.len() * 10 > frames.len() * 9,
                "{seconds} s: too few voiced"
            );
            for m in voiced {
                assert!(
                    (f64::from(m) - expected).abs() < 0.1,
                    "{seconds} s: {m} vs {expected} (10 cents = 0.1 semitone)"
                );
            }
            assert!(!notes.is_empty(), "{seconds} s: no note found");
            assert!(
                factor >= FLOOR,
                "{seconds} s take analysed at {factor:.1}x real time, floor {FLOOR}x"
            );
        }
    }
}
