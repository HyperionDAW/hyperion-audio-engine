//! Programme measurement for mastering.
//!
//! It measures BS.1770 integrated loudness ([`LoudnessMeter`]) and BS.1770-4 true peak per
//! channel ([`TruePeakDetector`]). The interpolator is flushed with `LATENCY + 1` zeros so a
//! final peak is seen. It also measures sample peak, RMS of the channel mean square, crest
//! (sample peak - RMS), L/R correlation, and the power share of four bands of the mid signal.
//! The bands come from Linkwitz-Riley 24 dB/oct splits at 120, 520 and 4200 Hz.

use super::MasteringError;
use crate::db::floored_gain_to_db;
use crate::meter::{LoudnessMeter, TruePeakDetector};
use crate::svf::{BandSplitter, SplitTap};

/// Number of balance bands (< 120 Hz, 120-520 Hz, 520 Hz-4.2 kHz, > 4.2 kHz).
pub const BAND_COUNT: usize = 4;

/// Crossovers between the balance bands, Hz (shared with MasterLab's assistant).
const CROSSOVERS: [f64; 3] = [120.0, 520.0, 4200.0];

/// Frames per chunk of [`measure`]; the cancel flag is checked once per chunk.
const CHUNK: usize = 4096;

/// What a measurement pass found. Levels are in dB; `f32::NEG_INFINITY` means silent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Measurement {
    /// The loudness gate let enough audio through to give an integrated value.
    pub valid: bool,
    /// Integrated loudness, LUFS.
    pub integrated_lufs: f32,
    /// True peak, dBTP.
    pub true_peak_db: f32,
    /// Sample peak, dBFS.
    pub sample_peak_db: f32,
    /// RMS of the mean of the channels' squares, dBFS.
    pub rms_db: f32,
    /// Sample peak minus RMS, dB (0 when either is silent).
    pub crest_db: f32,
    /// L/R correlation `-1..=1` (1 for silence or mono).
    pub correlation: f32,
    /// Share of the mid signal's power per band; sums to 1 (0.25 each for silence).
    pub bands: [f32; BAND_COUNT],
    /// Measured length, seconds.
    pub seconds: f64,
}

impl Default for Measurement {
    fn default() -> Self {
        Self {
            valid: false,
            integrated_lufs: f32::NEG_INFINITY,
            true_peak_db: f32::NEG_INFINITY,
            sample_peak_db: f32::NEG_INFINITY,
            rms_db: f32::NEG_INFINITY,
            crest_db: 0.0,
            correlation: 1.0,
            bands: [0.0; BAND_COUNT],
            seconds: 0.0,
        }
    }
}

/// A Linkwitz-Riley crossover giving both halves of one input.
#[derive(Clone, Copy, Debug)]
struct Split {
    low: BandSplitter<f32>,
    high: BandSplitter<f32>,
}

impl Split {
    fn new(sample_rate: f64, hz: f64) -> Self {
        let make = |kind| BandSplitter::new(kind, hz.min(sample_rate * 0.45), sample_rate);
        Self {
            low: make(SplitTap::Low),
            high: make(SplitTap::High),
        }
    }

    fn split(&mut self, x: f32) -> (f32, f32) {
        (self.low.process(x), self.high.process(x))
    }
}

/// Streams the blocks of one programme and summarises them in a [`Measurement`].
#[derive(Debug)]
pub struct Meter {
    rate: f64,
    loudness: LoudnessMeter,
    detectors: [TruePeakDetector; 2],
    splits: [Split; 3],
    true_peak: f32,
    sample_peak: f32,
    sum_squares: f64,
    sum_lr: f64,
    sum_ll: f64,
    sum_rr: f64,
    band_power: [f64; BAND_COUNT],
    frames: u64,
}

impl Meter {
    /// A meter for `channels` (1 or 2; more are clamped to 2) at `sample_rate` (48 kHz when not
    /// positive).
    #[must_use]
    pub fn new(sample_rate: f64, channels: usize) -> Self {
        let rate = if sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        let loudness = if channels >= 2 {
            LoudnessMeter::stereo(rate)
        } else {
            LoudnessMeter::new(rate, &[1.0])
        };
        Self {
            rate,
            loudness,
            detectors: [TruePeakDetector::new(rate), TruePeakDetector::new(rate)],
            splits: CROSSOVERS.map(|hz| Split::new(rate, hz)),
            true_peak: 0.0,
            sample_peak: 0.0,
            sum_squares: 0.0,
            sum_lr: 0.0,
            sum_ll: 0.0,
            sum_rr: 0.0,
            band_power: [0.0; BAND_COUNT],
            frames: 0,
        }
    }

    /// Adds one block. `channels` holds one (mono) or two slices of equal length; extra
    /// channels are ignored. Non-finite samples count as silence.
    pub fn process(&mut self, channels: &[&[f32]]) {
        let Some(&left) = channels.first() else {
            return;
        };
        let right = channels.get(1).copied().unwrap_or(left);
        let frames = left.len().min(right.len());
        if frames == 0 {
            return;
        }
        let used = if channels.len() > 1 {
            &channels[..2]
        } else {
            &channels[..1]
        };
        if used.len() == self.loudness.channels() {
            self.loudness.process_block(used);
        } else {
            // A mono meter fed stereo (or the reverse): measure the first channel only.
            self.loudness.process_block(&channels[..1]);
        }
        for i in 0..frames {
            let l = if left[i].is_finite() { left[i] } else { 0.0 };
            let r = if right[i].is_finite() { right[i] } else { 0.0 };
            self.true_peak = self
                .true_peak
                .max(self.detectors[0].push(l))
                .max(self.detectors[1].push(r));
            self.sample_peak = self.sample_peak.max(l.abs()).max(r.abs());
            let (dl, dr) = (f64::from(l), f64::from(r));
            self.sum_squares += 0.5 * (dl * dl + dr * dr);
            self.sum_lr += dl * dr;
            self.sum_ll += dl * dl;
            self.sum_rr += dr * dr;
            let (low, rest) = self.splits[0].split((l + r) * 0.5);
            let (low_mid, upper) = self.splits[1].split(rest);
            let (high_mid, high) = self.splits[2].split(upper);
            for (power, band) in self
                .band_power
                .iter_mut()
                .zip([low, low_mid, high_mid, high])
            {
                *power += f64::from(band) * f64::from(band);
            }
            self.frames += 1;
        }
    }

    /// Flushes the true-peak interpolators and returns the summary.
    pub fn finish(&mut self) -> Measurement {
        for _ in 0..=TruePeakDetector::LATENCY {
            self.true_peak = self
                .true_peak
                .max(self.detectors[0].push(0.0))
                .max(self.detectors[1].push(0.0));
        }
        let integrated = self.loudness.integrated();
        let level = |gain: f32| {
            if gain > 0.0 {
                floored_gain_to_db(gain, -200.0)
            } else {
                f32::NEG_INFINITY
            }
        };
        let mean_square = if self.frames > 0 {
            self.sum_squares / self.frames as f64
        } else {
            0.0
        };
        let rms_db = if mean_square > 0.0 {
            (10.0 * mean_square.log10()) as f32
        } else {
            f32::NEG_INFINITY
        };
        let sample_peak_db = level(self.sample_peak);
        let crest_db = if sample_peak_db.is_finite() && rms_db.is_finite() {
            sample_peak_db - rms_db
        } else {
            0.0
        };
        let denominator = (self.sum_ll * self.sum_rr).sqrt();
        let correlation = if denominator > 0.0 {
            (self.sum_lr / denominator).clamp(-1.0, 1.0) as f32
        } else {
            1.0
        };
        let total: f64 = self.band_power.iter().sum();
        let bands = self.band_power.map(|p| {
            if total > 0.0 {
                (p / total) as f32
            } else {
                0.25
            }
        });
        // `LoudnessMeter` reports -100 LUFS until the gate lets a block through.
        let valid = self.frames > 0 && integrated > -99.0;
        Measurement {
            valid,
            integrated_lufs: if valid { integrated } else { f32::NEG_INFINITY },
            true_peak_db: level(self.true_peak),
            sample_peak_db,
            rms_db,
            crest_db,
            correlation,
            bands,
            seconds: self.frames as f64 / self.rate,
        }
    }
}

/// Measures a whole programme in chunks of 4096 frames, at most two channels (`audio[0]`, and
/// `audio[1]` when present). `cancel` is checked before every chunk.
///
/// # Errors
/// [`MasteringError::Cancelled`] when `cancel` returns true; [`MasteringError::Measure`] when
/// `audio` is empty.
pub fn measure(
    audio: &[&[f32]],
    sample_rate: f64,
    cancel: &dyn Fn() -> bool,
) -> Result<Measurement, MasteringError> {
    let Some(&left) = audio.first() else {
        return Err(MasteringError::Measure);
    };
    let channels = audio.len().min(2);
    let frames = audio[..channels].iter().map(|c| c.len()).min().unwrap_or(0);
    let mut meter = Meter::new(sample_rate, channels);
    let right = if channels > 1 { audio[1] } else { left };
    let mut position = 0;
    while position < frames {
        if cancel() {
            return Err(MasteringError::Cancelled);
        }
        let end = (position + CHUNK).min(frames);
        if channels > 1 {
            meter.process(&[&left[position..end], &right[position..end]]);
        } else {
            meter.process(&[&left[position..end]]);
        }
        position = end;
    }
    Ok(meter.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::f64::consts::PI;

    const RATE: f64 = 48_000.0;

    fn sine(hz: f64, amplitude: f32, seconds: f64, phase: f64) -> Vec<f32> {
        let n = (RATE * seconds) as usize;
        (0..n)
            .map(|i| amplitude * (2.0 * PI * hz * i as f64 / RATE + phase).sin() as f32)
            .collect()
    }

    fn never() -> bool {
        false
    }

    #[test]
    fn stereo_sine_levels_follow_the_legacy_formulas() {
        // 1 kHz at -20 dBFS in both channels: K-weighting is ~0 dB at 1 kHz, so the
        // integrated loudness of a full-scale-relative sine is 20 log10(A).
        let x = sine(1_000.0, 0.1, 8.0, 0.0);
        let m = measure(&[&x, &x], RATE, &never).unwrap();
        assert!(m.valid);
        assert!(
            (m.integrated_lufs + 20.0).abs() < 0.15,
            "{}",
            m.integrated_lufs
        );
        assert!(
            (m.sample_peak_db + 20.0).abs() < 0.01,
            "{}",
            m.sample_peak_db
        );
        // Mean square A^2 / 2 -> RMS 20 log10(A) - 3.01 dB; crest 3.01 dB.
        assert!((m.rms_db + 23.0103).abs() < 0.01, "{}", m.rms_db);
        assert!((m.crest_db - 3.0103).abs() < 0.02, "{}", m.crest_db);
        assert!((m.correlation - 1.0).abs() < 1e-6);
        // 1 kHz sits in the 520 Hz - 4.2 kHz band.
        assert!(m.bands[2] > 0.97, "{:?}", m.bands);
        assert!((m.bands.iter().sum::<f32>() - 1.0).abs() < 1e-4);
        assert!((m.seconds - 8.0).abs() < 1e-9);
    }

    #[test]
    fn true_peak_finds_the_inter_sample_peak() {
        // fs/4 at 45 degrees: every sample is at A/sqrt(2), the waveform peaks at A.
        let x = sine(RATE / 4.0, 0.5, 1.0, PI / 4.0);
        let m = measure(&[&x], RATE, &never).unwrap();
        let a_db = 20.0 * 0.5f32.log10();
        assert!(
            (m.sample_peak_db - (a_db - 3.0103)).abs() < 0.01,
            "{}",
            m.sample_peak_db
        );
        assert!((m.true_peak_db - a_db).abs() < 0.1, "{}", m.true_peak_db);
    }

    #[test]
    fn opposite_channels_and_low_bands() {
        let l = sine(60.0, 0.3, 4.0, 0.0);
        let r: Vec<f32> = l.iter().map(|v| -v).collect();
        let m = measure(&[&l, &r], RATE, &never).unwrap();
        assert!((m.correlation + 1.0).abs() < 1e-6);
        // The mid signal is silent: the bands fall back to equal shares only when its power
        // is exactly zero, which it is here.
        assert_eq!(m.bands, [0.25; 4]);
        let mono = sine(60.0, 0.3, 4.0, 0.0);
        let m = measure(&[&mono], RATE, &never).unwrap();
        assert!(m.bands[0] > 0.95, "{:?}", m.bands);
    }

    #[test]
    fn silence_is_invalid_and_cancel_stops() {
        let x = vec![0.0f32; 48_000];
        let m = measure(&[&x, &x], RATE, &never).unwrap();
        assert!(!m.valid);
        assert_eq!(m.integrated_lufs, f32::NEG_INFINITY);
        assert_eq!(m.true_peak_db, f32::NEG_INFINITY);
        assert_eq!(m.rms_db, f32::NEG_INFINITY);
        assert_eq!(m.crest_db, 0.0);
        assert_eq!(m.correlation, 1.0);
        assert_eq!(m.bands, [0.25; 4]);
        assert_eq!(measure(&[], RATE, &never), Err(MasteringError::Measure));
        let calls = core::cell::Cell::new(0);
        let cancel = || {
            calls.set(calls.get() + 1);
            calls.get() > 2
        };
        let long = vec![0.1f32; 48_000];
        assert_eq!(
            measure(&[&long], RATE, &cancel),
            Err(MasteringError::Cancelled)
        );
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn non_finite_samples_count_as_silence() {
        let mut x = sine(1_000.0, 0.1, 1.0, 0.0);
        x[100] = f32::NAN;
        x[200] = f32::INFINITY;
        let mut meter = Meter::new(RATE, 1);
        meter.process(&[&x]);
        let m = meter.finish();
        assert!((m.sample_peak_db + 20.0).abs() < 0.01);
        assert!(m.rms_db.is_finite());
        assert!(m.valid);
        assert!(
            (m.integrated_lufs + 23.0).abs() < 0.2,
            "{}",
            m.integrated_lufs
        );
    }
}
