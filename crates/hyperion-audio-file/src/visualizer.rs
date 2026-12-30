//! Live Visualizer audio analysis (offline / export side and the shared maths).
//!
//! Same maths as the legacy `SpectrumMath` and `MixAnalysis`, so
//! an exported video looks like the live view did: a 2048-point Hann-windowed FFT folded into 48
//! logarithmic bands (32 Hz .. 16 kHz, +3 dB/octave pink tilt, -66 dB..-6 dB mapped to 0..1),
//! fast-attack / slow-release smoothing that is independent of the frame rate, bass / mid / high
//! groups, a loudness-driven "drive" integral, a 100 Hz peak envelope and an 8-bit stereo scope
//! per frame. Drawing (presets, GPU fields) and the song-structure "groove" (sections, beat phase,
//! stems from the project's notes) stay in the UI layer; this module only needs audio.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::cast_possible_wrap,
    clippy::needless_range_loop
)]

use std::sync::atomic::{AtomicBool, Ordering};

use hyperion_dsp::spectral::{InPlaceFft, symmetric_hann};

use crate::AudioFileError;

/// Number of spectrum bands.
pub const BAND_COUNT: usize = 48;
/// FFT order (2048 points).
pub const FFT_ORDER: u32 = 11;
/// FFT size.
pub const FFT_SIZE: usize = 1 << FFT_ORDER;
/// Samples per stereo scope frame.
pub const SCOPE_SIZE: usize = 256;
/// Longest mix analysed (seconds), like the legacy export.
pub const MAX_SECONDS: f64 = 60.0 * 30.0;

fn gain_to_db(g: f32, floor: f32) -> f32 {
    if g > 0.0 {
        (20.0 * g.log10()).max(floor)
    } else {
        floor
    }
}

/// FFT band analyser.
pub struct SpectrumMath {
    fft: InPlaceFft,
    window: Vec<f32>,
    work: Vec<f32>,
    edges: [usize; BAND_COUNT + 1],
    tilt: [f32; BAND_COUNT],
    rate: f64,
}

impl std::fmt::Debug for SpectrumMath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpectrumMath")
            .field("rate", &self.rate)
            .finish_non_exhaustive()
    }
}

impl SpectrumMath {
    /// Creates the analyser for `sample_rate`.
    ///
    /// # Panics
    /// Never in practice; the FFT order is a valid constant.
    #[allow(clippy::missing_panics_doc)]
    pub fn new(sample_rate: f64) -> Self {
        let fft = InPlaceFft::new(FFT_ORDER).unwrap_or_else(|_| unreachable!("order 11 is valid"));
        let mut window = vec![0.0f32; FFT_SIZE];
        symmetric_hann(&mut window);
        let mut s = Self {
            fft,
            window,
            work: vec![0.0; FFT_SIZE * 2],
            edges: [0; BAND_COUNT + 1],
            tilt: [0.0; BAND_COUNT],
            rate: 0.0,
        };
        s.prepare(sample_rate);
        s
    }

    /// Sample rate in use (clamped to at least 8 kHz).
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// Recomputes the band edges for a new sample rate.
    pub fn prepare(&mut self, sample_rate: f64) {
        let rate = sample_rate.max(8000.0);
        if (rate - self.rate).abs() < f64::EPSILON {
            return;
        }
        self.rate = rate;
        let (lo, hi) = (32.0f64, 16_000.0f64.min(rate * 0.45));
        for b in 0..=BAND_COUNT {
            let f = lo * (hi / lo).powf(b as f64 / BAND_COUNT as f64);
            self.edges[b] = ((f * FFT_SIZE as f64 / rate).round() as i64)
                .clamp(1, (FFT_SIZE / 2 - 1) as i64) as usize;
        }
        for b in 1..=BAND_COUNT {
            self.edges[b] = self.edges[b].max(self.edges[b - 1] + 1);
        }
        for b in 0..BAND_COUNT {
            let f = lo * (hi / lo).powf((b as f64 + 0.5) / BAND_COUNT as f64);
            self.tilt[b] = (3.0 * (f / 1000.0).log2()) as f32; // pink-noise tilt, +3 dB/oct
        }
    }

    /// Analyses `samples` (`FFT_SIZE` mono samples ending at the analysed instant) into 48 band
    /// values in `0..=1`.
    pub fn analyse(&mut self, samples: &[f32], out: &mut [f32; BAND_COUNT]) {
        self.work[..FFT_SIZE].copy_from_slice(&samples[..FFT_SIZE]);
        self.work[FFT_SIZE..].fill(0.0);
        for (w, x) in self.work[..FFT_SIZE].iter_mut().zip(&self.window) {
            *w *= *x;
        }
        self.fft.magnitudes_in_place(&mut self.work, true);
        let scale = 4.0 / FFT_SIZE as f32;
        for b in 0..BAND_COUNT {
            let hi = (FFT_SIZE / 2).min(self.edges[b + 1] + 1);
            let m = self.work[self.edges[b]..hi]
                .iter()
                .fold(0.0f32, |m, v| m.max(*v));
            let db = gain_to_db(m * scale, -120.0) + self.tilt[b];
            out[b] = ((db + 66.0) / 60.0).clamp(0.0, 1.0);
        }
    }
}

/// Fast attack, slow release; time-based so 60 Hz live and 30 fps export match.
pub fn smooth(value: &mut f32, target: f32, dt: f64, attack: f64, release: f64) {
    let tc = if target > *value { attack } else { release };
    *value += (target - *value) * (1.0 - (-dt / tc).exp()) as f32;
}

/// Smoothed analysis state of one frame.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameState {
    /// Smoothed band values.
    pub bands: [f32; BAND_COUNT],
    /// Band peaks (fall at 0.55/s).
    pub peaks: [f32; BAND_COUNT],
    /// Loudness 0..=1.
    pub level: f32,
    /// Bass (bands 0..8, maximum).
    pub bass: f32,
    /// Mid (bands 16..32, mean).
    pub mid: f32,
    /// High (bands 32.., mean).
    pub high: f32,
}

impl Default for FrameState {
    fn default() -> Self {
        Self {
            bands: [0.0; BAND_COUNT],
            peaks: [0.0; BAND_COUNT],
            level: 0.0,
            bass: 0.0,
            mid: 0.0,
            high: 0.0,
        }
    }
}

impl FrameState {
    /// Smooths `raw` band values into the state for a step of `dt` seconds.
    pub fn smooth_frame(&mut self, raw: &[f32; BAND_COUNT], dt: f64) {
        let mut bass = 0.0f32;
        for b in 0..BAND_COUNT {
            smooth(&mut self.bands[b], raw[b], dt, 0.02, 0.20);
            self.peaks[b] = self.bands[b].max(self.peaks[b] - (dt * 0.55) as f32);
            if b < 8 {
                bass = bass.max(raw[b]);
            }
        }
        smooth(&mut self.bass, bass, dt, 0.015, 0.16);
        let mid: f32 = raw[16..32].iter().sum();
        let high: f32 = raw[32..].iter().sum();
        smooth(&mut self.mid, mid / 16.0, dt, 0.02, 0.2);
        smooth(&mut self.high, high / 16.0, dt, 0.015, 0.15);
    }

    /// Faster with louder music; never stops while playing so fields keep breathing.
    pub fn drive_rate(&self) -> f32 {
        0.25 + 1.6 * self.level + 1.2 * self.bass
    }
}

/// Maps an RMS value to the 0..=1 level scale (-54 dB .. 0 dB).
pub fn level_from_rms(rms: f32) -> f32 {
    (gain_to_db(rms, -80.0) / 54.0 + 1.0).clamp(0.0, 1.0)
}

/// The analysis of a rendered mix, one entry per video frame.
#[derive(Debug, Clone, Default)]
pub struct MixAnalysis {
    /// Frames per second.
    pub fps: f64,
    /// Number of frames.
    pub count: usize,
    /// Smoothed bands per frame.
    pub bands: Vec<[f32; BAND_COUNT]>,
    /// Band peaks per frame.
    pub peaks: Vec<[f32; BAND_COUNT]>,
    /// Level per frame.
    pub level: Vec<f32>,
    /// Bass per frame.
    pub bass: Vec<f32>,
    /// Mid per frame.
    pub mid: Vec<f32>,
    /// High per frame.
    pub high: Vec<f32>,
    /// Integral of loudness over time (seconds) per frame.
    pub drive: Vec<f32>,
    /// Peak envelope at 100 Hz from the start (0..=1).
    pub envelope: Vec<f32>,
    /// Stereo scope per frame: `SCOPE_SIZE` interleaved (L, R) pairs quantized to 8 bit.
    pub scope: Vec<Vec<i8>>,
}

/// One frame of a [`MixAnalysis`].
#[derive(Debug, Clone, PartialEq)]
pub struct FrameData {
    /// Analysis state.
    pub state: FrameState,
    /// Accumulated drive.
    pub drive: f32,
}

fn quantize(v: f32) -> i8 {
    ((v * 127.0).round() as i32).clamp(-127, 127) as i8
}

impl MixAnalysis {
    /// Analyses a stereo (or mono: pass the same slice twice) mix at `rate` for `frames` video
    /// frames of `fps`. Returns `None` if cancelled.
    pub fn analyse(
        left: &[f32],
        right: &[f32],
        rate: f64,
        fps: f64,
        frames: usize,
        cancel: Option<&AtomicBool>,
    ) -> Option<Self> {
        let total = left.len().min(right.len());
        let mono: Vec<f32> = (0..total).map(|i| 0.5 * (left[i] + right[i])).collect();
        let mut maths = SpectrumMath::new(rate);
        let rate = maths.rate();
        let step = ((rate / 100.0) as usize).max(1);
        let mut envelope = vec![0.0f32; total / step + 1];
        for (i, v) in mono.iter().enumerate() {
            let e = &mut envelope[i / step];
            *e = e.max(v.abs());
        }
        for e in &mut envelope {
            *e = e.sqrt().clamp(0.0, 1.0);
        }
        let mut out = Self {
            fps,
            count: frames,
            bands: vec![[0.0; BAND_COUNT]; frames],
            peaks: vec![[0.0; BAND_COUNT]; frames],
            level: vec![0.0; frames],
            bass: vec![0.0; frames],
            mid: vec![0.0; frames],
            high: vec![0.0; frames],
            drive: vec![0.0; frames],
            envelope,
            scope: Vec::with_capacity(frames),
        };
        let mut window = vec![0.0f32; FFT_SIZE];
        let mut raw = [0.0f32; BAND_COUNT];
        let mut state = FrameState::default();
        let dt = 1.0 / fps;
        let mut driven = 0.0f32;
        for f in 0..frames {
            if f & 63 == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return None;
            }
            let end = ((f + 1) as f64 * rate / fps).round() as i64;
            for (i, w) in window.iter_mut().enumerate() {
                let s = end - FFT_SIZE as i64 + i as i64;
                *w = if s >= 0 && (s as usize) < total {
                    mono[s as usize]
                } else {
                    0.0
                };
            }
            maths.analyse(&window, &mut raw);
            state.smooth_frame(&raw, dt);
            let from = (end - (rate / fps) as i64).max(0) as usize;
            let to = (end.max(0) as usize).min(total);
            let (mut sum, mut n) = (0.0f64, 0usize);
            for s in from..to {
                sum += f64::from(mono[s]) * f64::from(mono[s]);
                n += 1;
            }
            let rms = if n > 0 {
                (sum / n as f64).sqrt() as f32
            } else {
                0.0
            };
            smooth(&mut state.level, level_from_rms(rms), dt, 0.02, 0.25);
            out.bands[f] = state.bands;
            out.peaks[f] = state.peaks;
            out.level[f] = state.level;
            out.bass[f] = state.bass;
            out.mid[f] = state.mid;
            out.high[f] = state.high;
            driven += dt as f32 * state.drive_rate();
            out.drive[f] = driven;
            let mut scope = vec![0i8; SCOPE_SIZE * 2];
            for i in 0..SCOPE_SIZE {
                let s = end - SCOPE_SIZE as i64 + i as i64;
                if s >= 0 && (s as usize) < total {
                    scope[i * 2] = quantize(left[s as usize]);
                    scope[i * 2 + 1] = quantize(right[s as usize]);
                }
            }
            out.scope.push(scope);
        }
        Some(out)
    }

    /// Decodes `path` (at most [`MAX_SECONDS`]) and analyses it. `Ok(None)` if cancelled.
    ///
    /// # Errors
    /// Decoder errors.
    pub fn analyse_file(
        path: impl AsRef<std::path::Path>,
        fps: f64,
        frames: usize,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<Self>, AudioFileError> {
        let mut dec = crate::open(path)?;
        let info = dec.info().clone();
        let rate = f64::from(info.sample_rate);
        let cap = (rate * MAX_SECONDS) as usize;
        let channels = usize::from(info.channels).max(1);
        let mut buf = hyperion_core::AudioBuffer::new(channels, 65_536);
        let (mut left, mut right) = (Vec::new(), Vec::new());
        while left.len() < cap {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Ok(None);
            }
            let n = dec.read(&mut buf.view_mut())?;
            if n == 0 {
                break;
            }
            left.extend_from_slice(&buf.channel(0)[..n]);
            right.extend_from_slice(&buf.channel(1.min(channels - 1))[..n]);
        }
        left.truncate(cap);
        right.truncate(cap);
        Ok(Self::analyse(&left, &right, rate, fps, frames, cancel))
    }

    /// Frame `index` (`None` outside the analysis).
    pub fn frame(&self, index: usize) -> Option<FrameData> {
        if index >= self.count || self.bands.is_empty() {
            return None;
        }
        Some(FrameData {
            state: FrameState {
                bands: self.bands[index],
                peaks: self.peaks[index],
                level: self.level[index],
                bass: self.bass[index],
                mid: self.mid[index],
                high: self.high[index],
            },
            drive: self.drive[index],
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::cast_possible_truncation, clippy::float_cmp)]
    use super::*;

    fn sine(hz: f64, rate: f64, seconds: f64, amp: f64) -> Vec<f32> {
        (0..(rate * seconds) as usize)
            .map(|i| (amp * (std::f64::consts::TAU * hz * i as f64 / rate).sin()) as f32)
            .collect()
    }

    fn argmax(b: &[f32; BAND_COUNT]) -> usize {
        (0..BAND_COUNT).fold(0, |m, i| if b[i] > b[m] { i } else { m })
    }

    #[test]
    fn a_tone_lights_the_band_that_contains_it() {
        let mut m = SpectrumMath::new(48_000.0);
        let x = sine(1000.0, 48_000.0, 0.2, 0.5);
        let mut bands = [0.0f32; BAND_COUNT];
        m.analyse(&x[..FFT_SIZE], &mut bands);
        let peak = argmax(&bands);
        // Band b covers 32 * (16000/32)^(b/48) .. : 1 kHz falls in band 26.
        assert!((25..=27).contains(&peak), "peak band {peak}");
        assert!(bands[peak] > 0.5, "{}", bands[peak]);
        assert!(bands[2] < 0.05 && bands[44] < 0.05);
        assert!(bands.iter().all(|v| (0.0..=1.0).contains(v)));
    }

    #[test]
    fn band_edges_follow_the_sample_rate() {
        for (hz, rate) in [(1000.0, 44_100.0), (5000.0, 44_100.0), (5000.0, 96_000.0)] {
            let mut m = SpectrumMath::new(rate);
            let x = sine(hz, rate, 0.2, 0.5);
            let mut bands = [0.0f32; BAND_COUNT];
            m.analyse(&x[..FFT_SIZE], &mut bands);
            let hi = 16_000.0f64.min(rate * 0.45);
            let expect = 48.0 * (hz / 32.0f64).ln() / (hi / 32.0).ln();
            let peak = argmax(&bands) as f64;
            assert!(
                (peak - expect).abs() <= 1.5,
                "{hz} Hz @ {rate}: band {peak}, expected {expect:.1}"
            );
        }
    }

    #[test]
    fn low_bands_are_one_fft_bin_wide_like_the_legacy_analyser() {
        // Below ~250 Hz the 21.5 Hz bin spacing forces one band per bin (edges are pushed apart),
        // so 200 Hz lands in band 8, not where the pure logarithmic formula would put it.
        let mut m = SpectrumMath::new(44_100.0);
        let x = sine(200.0, 44_100.0, 0.2, 0.5);
        let mut bands = [0.0f32; BAND_COUNT];
        m.analyse(&x[..FFT_SIZE], &mut bands);
        assert!((7..=9).contains(&argmax(&bands)), "{}", argmax(&bands));
    }

    #[test]
    fn silence_is_all_zero() {
        let mut m = SpectrumMath::new(44_100.0);
        let mut bands = [1.0f32; BAND_COUNT];
        m.analyse(&vec![0.0; FFT_SIZE], &mut bands);
        assert!(bands.iter().all(|v| *v == 0.0));
    }

    #[test]
    fn smoothing_is_time_based_not_frame_based() {
        // Reaching the same fraction of the target takes the same time at 30 and 60 fps.
        let run = |fps: f64| {
            let mut v = 0.0f32;
            for _ in 0..(fps * 0.1) as usize {
                smooth(&mut v, 1.0, 1.0 / fps, 0.02, 0.2);
            }
            v
        };
        assert!(
            (run(30.0) - run(60.0)).abs() < 1e-3,
            "{} {}",
            run(30.0),
            run(60.0)
        );
        // Fast attack, slow release.
        let mut up = 0.0f32;
        smooth(&mut up, 1.0, 0.05, 0.02, 0.2);
        let mut down = 1.0f32;
        smooth(&mut down, 0.0, 0.05, 0.02, 0.2);
        assert!(up > 1.0 - down);
    }

    #[test]
    fn level_maps_decibels_to_unit_range() {
        assert_eq!(level_from_rms(0.0), 0.0);
        assert!((level_from_rms(1.0) - 1.0).abs() < 1e-6);
        assert!((level_from_rms(10f32.powf(-27.0 / 20.0)) - 0.5).abs() < 1e-3);
    }

    #[test]
    fn a_mix_is_analysed_frame_by_frame() {
        let rate = 44_100.0;
        let mut l = vec![0.0f32; 44_100]; // 1 s silence
        l.extend(sine(440.0, rate, 1.0, 0.6)); // 1 s tone
        let r = l.clone();
        let a = MixAnalysis::analyse(&l, &r, rate, 30.0, 60, None).unwrap();
        assert_eq!(
            (a.count, a.bands.len(), a.scope.len(), a.drive.len()),
            (60, 60, 60, 60)
        );
        assert!(a.level[10] < 0.05, "silence level {}", a.level[10]);
        assert!(a.level[50] > 0.6, "tone level {}", a.level[50]);
        let f = a.frame(50).unwrap();
        let peak = argmax(&f.state.bands);
        assert!((18..=21).contains(&peak), "440 Hz band {peak}");
        // Drive never decreases and runs faster with louder music.
        assert!(a.drive.windows(2).all(|w| w[1] >= w[0]));
        assert!(a.drive[59] - a.drive[50] > a.drive[9] - a.drive[0]);
        // Envelope at 100 Hz: 2 s -> about 200 values, silent first half.
        assert!(a.envelope.len() >= 200);
        assert!(a.envelope[50] == 0.0 && a.envelope[150] > 0.5);
        // The scope shows the newest 256 samples as 8-bit L/R pairs.
        assert!(a.scope[0].iter().all(|v| *v == 0));
        assert!(a.scope[50].iter().any(|v| v.abs() > 20));
        assert!(a.frame(60).is_none());
    }

    #[test]
    fn cancellation_stops_the_analysis() {
        let flag = AtomicBool::new(true);
        let x = vec![0.0f32; 44_100];
        assert!(MixAnalysis::analyse(&x, &x, 44_100.0, 30.0, 30, Some(&flag)).is_none());
    }

    #[test]
    fn mono_files_analyse_through_the_decoder() {
        // A WAV written by the crate's own writer.
        use crate::{AudioEncoder, Dither, EncoderConfig, FileFormat, Metadata, SampleEncoding};
        let path = std::env::temp_dir().join(format!("hyperion_viz_{}.wav", std::process::id()));
        let tone = sine(2000.0, 44_100.0, 1.0, 0.5);
        let mut buf = hyperion_core::AudioBuffer::new(1, tone.len());
        buf.channel_mut(0).copy_from_slice(&tone);
        let cfg = EncoderConfig {
            format: FileFormat::Wav,
            sample_rate: 44_100,
            channels: 1,
            encoding: SampleEncoding::Float { bits: 32 },
            quality: None,
            dither: Dither::None,
            metadata: Metadata::default(),
        };
        let mut enc = crate::WavEncoder::create(&path, &cfg).unwrap();
        enc.write(&buf.view()).unwrap();
        Box::new(enc).finish().unwrap();
        let a = MixAnalysis::analyse_file(&path, 30.0, 20, None)
            .unwrap()
            .unwrap();
        assert_eq!(a.count, 20);
        assert!(a.level[15] > 0.5);
        let _ = std::fs::remove_file(&path);
    }
}
