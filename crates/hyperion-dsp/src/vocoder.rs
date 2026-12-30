//! Phase vocoder: offline time stretch and pitch shift with identity phase locking.
//!
//! This is the HQ alternative to the legacy WSOLA grain engine ([`crate::wsola`]) for material
//! where grain alignment smears (polyphonic, tonal). Algorithm (Laroche & Dolson, "Improved
//! phase vocoder time-scale modification of audio", 1999, identity phase locking):
//!
//! 1. Hann-windowed analysis frames at a hop of `synthesis_hop / factor` (rounded to whole
//!    samples; the actual hop is used for the phase advance), `N`-point FFT.
//! 2. Per bin, the measured phase increment yields the instantaneous frequency; synthesis phase
//!    advances by `ω_inst · synthesis_hop`.
//! 3. Phase locking: spectral peaks accumulate phase as above; every other bin keeps its
//!    analysis phase *relation* to the peak that owns it, so partials stay phase-coherent
//!    ("vertical coherence", far fewer phasiness artifacts).
//! 4. Windowed overlap-add with exact `Σw²` normalisation.
//!
//! Pitch shift = stretch by `r = 2^(semitones/12)` followed by band-limited resampling by `r`.
//! All entry points allocate their output (offline use); channels are processed independently.

use crate::spectral::{Complex32, FftError, RealFft, bessel_i0, periodic_hann};
use core::f64::consts::PI;

/// Offline phase vocoder.
pub struct PhaseVocoder {
    n: usize,
    hs: usize,
    phase_lock: bool,
    fft: RealFft,
    window: Vec<f32>,
    frame: Vec<f32>,
    spec: Vec<Complex32>,
    mag: Vec<f32>,
    phi: Vec<f32>,
    phi_prev: Vec<f32>,
    psi: Vec<f32>,
    owner: Vec<u32>,
    /// Restart the synthesis phases at note onsets (off by default).
    transient_reset: bool,
    /// Analysis magnitudes of the previous frame (onset detection only).
    mag_prev: Vec<f32>,
}

impl core::fmt::Debug for PhaseVocoder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PhaseVocoder")
            .field("fft_size", &self.n)
            .field("synthesis_hop", &self.hs)
            .field("phase_lock", &self.phase_lock)
            .field("transient_reset", &self.transient_reset)
            .finish()
    }
}

/// Sample positions where a sound starts in `x`: a 128-sample block whose energy is more
/// than four times the average of the 16 blocks before it (and not negligible against the
/// loudest block), at most one per 20 blocks.
fn onsets_in(x: &[f32]) -> Vec<i64> {
    const BLOCK: usize = 128;
    const HISTORY: usize = 16;
    let energy: Vec<f32> = x
        .chunks(BLOCK)
        .map(|b| b.iter().map(|v| v * v).sum())
        .collect();
    let loudest = energy.iter().fold(0.0f32, |m, &e| m.max(e));
    let mut out = Vec::new();
    let mut last: Option<usize> = None;
    for b in HISTORY..energy.len() {
        let before = energy[b - HISTORY..b].iter().sum::<f32>() / HISTORY as f32;
        let quiet_since = last.is_none_or(|l| b - l >= 20);
        if quiet_since && energy[b] > 4.0 * before + 1.0e-9 && energy[b] > 1.0e-4 * loudest {
            out.push((b * BLOCK) as i64);
            last = Some(b);
        }
    }
    out
}

fn wrap(x: f32) -> f32 {
    let two_pi = core::f32::consts::TAU;
    x - two_pi * (x / two_pi).round()
}

/// Synthesis phases below this stay a plain sum. Beyond it an `f32` moves in steps of more than
/// 1/32 radian.
const LARGEST_PHASE: f32 = 262_144.0;

/// An accumulated phase, brought back into one turn once it is so large that its digits no
/// longer resolve the angle: the treble of a long piece would turn into noise. Smaller sums are
/// left alone, so a shorter stretch sounds as it always did.
fn keep_digits(psi: f32) -> f32 {
    if psi.abs() < LARGEST_PHASE {
        psi
    } else {
        wrap(psi)
    }
}

impl PhaseVocoder {
    /// Creates a vocoder. `fft_size` must be even; `synthesis_hop` must divide it and be at
    /// most `fft_size / 2` (default practice: `fft_size = 2048`, hop `fft_size / 4`, or
    /// `/ 8` for the highest quality).
    ///
    /// # Errors
    /// [`FftError::InvalidSize`] for an invalid size or hop.
    pub fn new(fft_size: usize, synthesis_hop: usize, phase_lock: bool) -> Result<Self, FftError> {
        if synthesis_hop == 0
            || synthesis_hop > fft_size / 2
            || !fft_size.is_multiple_of(synthesis_hop)
        {
            return Err(FftError::InvalidSize(fft_size));
        }
        let fft = RealFft::new(fft_size)?;
        let bins = fft.bins();
        let mut window = vec![0.0; fft_size];
        periodic_hann(&mut window);
        Ok(Self {
            n: fft_size,
            hs: synthesis_hop,
            phase_lock,
            fft,
            window,
            frame: vec![0.0; fft_size],
            spec: vec![Complex32::new(0.0, 0.0); bins],
            mag: vec![0.0; bins],
            phi: vec![0.0; bins],
            phi_prev: vec![0.0; bins],
            psi: vec![0.0; bins],
            owner: vec![0; bins],
            transient_reset: false,
            mag_prev: Vec::new(),
        })
    }

    /// Keeps attacks sharp. Attacks are found in the input first; a frame that ends in one
    /// leaves it out (so the stretch does not play it early as a smear before the hit), and
    /// at a frame where the sound starts (most of its magnitude is new against the previous
    /// frame, and it is clearly louder) the synthesis phases restart from the analysis phases
    /// instead of being carried on. Off by default (the output is then exactly what it was
    /// without this option).
    #[must_use]
    pub fn with_transient_reset(mut self, on: bool) -> Self {
        self.transient_reset = on;
        self.mag_prev = if on {
            vec![0.0; self.mag.len()]
        } else {
            Vec::new()
        };
        self
    }

    /// An onset at the current frame against the previous one (see
    /// [`with_transient_reset`](Self::with_transient_reset)); updates the stored magnitudes.
    fn onset(&mut self) -> bool {
        // Share of the frame that is new, and how much louder it is than the previous frame.
        const NEW_SHARE: f32 = 0.5;
        const LOUDER: f32 = 1.6;
        let total: f32 = self.mag.iter().sum();
        let before: f32 = self.mag_prev.iter().sum();
        let rise: f32 = self
            .mag
            .iter()
            .zip(&self.mag_prev)
            .map(|(m, p)| (m - p).max(0.0))
            .sum();
        self.mag_prev.copy_from_slice(&self.mag);
        total > 1.0e-6 && rise > NEW_SHARE * total && total > LOUDER * before
    }

    /// Default configuration: 2048-point FFT, hop 512, phase locking on.
    ///
    /// # Errors
    /// Never fails for the built-in sizes; the `Result` mirrors [`new`](Self::new).
    pub fn default_quality() -> Result<Self, FftError> {
        Self::new(2048, 512, true)
    }

    /// Time-stretches `input` so that the result is `factor` times as long (`factor > 1`
    /// slower/longer, pitch unchanged).
    pub fn stretch(&mut self, input: &[f32], factor: f64) -> Vec<f32> {
        let factor = factor.max(1.0e-3);
        let out_len = (input.len() as f64 * factor).round() as usize;
        if out_len == 0 || input.is_empty() {
            return Vec::new();
        }
        let n = self.n;
        let hs = self.hs;
        let half = (n / 2) as i64;
        let frames = (out_len + n / 2).div_ceil(hs) + 1;
        let mut out = vec![0.0f32; out_len];
        let mut norm = vec![0.0f32; out_len];
        let bins = self.fft.bins();
        let mut prev_start = 0i64;
        self.mag_prev.fill(0.0);
        let onsets = if self.transient_reset {
            onsets_in(input)
        } else {
            Vec::new()
        };

        for k in 0..frames {
            let centre = (k * hs) as f64;
            let start = (centre / factor).round() as i64 - half;
            // analysis
            // A frame that ends in an attack (one after its centre) does not see the attack:
            // otherwise the stretch would play it early, as a smear before the hit.
            let cut = onsets
                .iter()
                .copied()
                .find(|&o| o > start + half && o < start + n as i64);
            for i in 0..n {
                let idx = start + i as i64;
                let mut x = if idx >= 0 && (idx as usize) < input.len() {
                    input[idx as usize]
                } else {
                    0.0
                };
                if let Some(c) = cut {
                    // 32-sample fade down to the attack.
                    x *= ((c - idx) as f32 / 32.0).clamp(0.0, 1.0);
                }
                self.frame[i] = x * self.window[i];
            }
            let frame = core::mem::take(&mut self.frame);
            self.fft.forward(&frame, &mut self.spec);
            self.frame = frame;
            for j in 0..bins {
                self.mag[j] = self.spec[j].norm();
                self.phi[j] = self.spec[j].im.atan2(self.spec[j].re);
            }
            // synthesis phases
            let restart = self.transient_reset && self.onset() && k > 0;
            if k == 0 || restart {
                self.psi.copy_from_slice(&self.phi);
            } else {
                let ha = (start - prev_start).max(1) as f32;
                let hs_f = hs as f32;
                let accumulate = |j: usize, psi: f32, phi: f32, phi_prev: f32| -> f32 {
                    let omega = core::f32::consts::TAU * j as f32 / n as f32;
                    let dev = wrap(phi - phi_prev - omega * ha);
                    keep_digits(psi + (omega + dev / ha) * hs_f)
                };
                if self.phase_lock {
                    self.find_owners();
                    // Peaks accumulate; everyone else follows their owner's phase relation.
                    let mut new_psi = core::mem::take(&mut self.psi);
                    for j in 0..bins {
                        if self.owner[j] as usize == j {
                            new_psi[j] = accumulate(j, new_psi[j], self.phi[j], self.phi_prev[j]);
                        }
                    }
                    for j in 0..bins {
                        let p = self.owner[j] as usize;
                        if p != j {
                            new_psi[j] = new_psi[p] + wrap(self.phi[j] - self.phi[p]);
                        }
                    }
                    self.psi = new_psi;
                } else {
                    for j in 0..bins {
                        self.psi[j] = accumulate(j, self.psi[j], self.phi[j], self.phi_prev[j]);
                    }
                }
            }
            self.phi_prev.copy_from_slice(&self.phi);
            prev_start = start;
            // resynthesis
            for j in 0..bins {
                let (s, c) = self.psi[j].sin_cos();
                self.spec[j] = Complex32::new(self.mag[j] * c, self.mag[j] * s);
            }
            let spec = core::mem::take(&mut self.spec);
            self.fft.inverse(&spec, &mut self.frame);
            self.spec = spec;
            let out_start = (k * hs) as i64 - half;
            for i in 0..n {
                let idx = out_start + i as i64;
                if idx >= 0 && (idx as usize) < out_len {
                    let w = self.window[i];
                    out[idx as usize] += self.frame[i] * w;
                    norm[idx as usize] += w * w;
                }
            }
        }
        for (o, w) in out.iter_mut().zip(&norm) {
            *o = if *w > 1.0e-3 { *o / *w } else { 0.0 };
        }
        out
    }

    /// Assigns every bin to the nearest spectral peak (`owner[j] == j` marks a peak). With no
    /// peak at all (silence) every bin owns itself.
    fn find_owners(&mut self) {
        let bins = self.mag.len();
        let m = &self.mag;
        let is_peak = |j: usize| -> bool {
            let v = m[j];
            if v <= 1.0e-9 {
                return false;
            }
            let lo = j.saturating_sub(2);
            let hi = (j + 2).min(bins - 1);
            (lo..=hi).all(|i| i == j || m[i] <= v)
        };
        let mut last_peak: Option<usize> = None;
        // Pass 1: owner = previous peak (or self if none yet).
        for j in 0..bins {
            if is_peak(j) {
                last_peak = Some(j);
                self.owner[j] = j as u32;
            } else {
                self.owner[j] = last_peak.map_or(j as u32, |p| p as u32);
            }
        }
        // Pass 2 (right to left): bins closer to the next peak than the previous one switch.
        let mut next: Option<usize> = None;
        for j in (0..bins).rev() {
            if is_peak(j) {
                next = Some(j);
                continue;
            }
            if let Some(nx) = next {
                let cur = self.owner[j] as usize;
                if cur == j || (nx - j) < (j - cur) {
                    self.owner[j] = nx as u32;
                }
            }
        }
    }

    /// Shifts the pitch by `semitones` keeping the duration.
    pub fn pitch_shift(&mut self, input: &[f32], semitones: f64) -> Vec<f32> {
        let ratio = 2f64.powf(semitones / 12.0);
        if (ratio - 1.0).abs() < 1.0e-9 {
            return input.to_vec();
        }
        let stretched = self.stretch(input, ratio);
        let mut out = resample_sinc(&stretched, ratio);
        out.truncate(input.len());
        out.resize(input.len(), 0.0);
        out
    }
}

/// Band-limited resampler: output sample `j` is the input at position `j * ratio`
/// (`ratio > 1` decimates, `< 1` interpolates), Kaiser-windowed sinc with 16 zero crossings per
/// side at unity cutoff and an anti-alias cutoff of `1 / ratio` when decimating. Offline.
pub fn resample_sinc(input: &[f32], ratio: f64) -> Vec<f32> {
    if input.is_empty() || ratio <= 0.0 {
        return Vec::new();
    }
    let out_len = (input.len() as f64 / ratio).floor() as usize;
    let cutoff = (1.0 / ratio).min(1.0);
    let half_width = 16.0 / cutoff;
    let beta = 8.0;
    let i0b = bessel_i0(beta);
    let mut out = vec![0.0f32; out_len];
    for (j, o) in out.iter_mut().enumerate() {
        let pos = j as f64 * ratio;
        let lo = (pos - half_width).ceil() as i64;
        let hi = (pos + half_width).floor() as i64;
        let mut acc = 0.0f64;
        for i in lo.max(0)..=hi.min(input.len() as i64 - 1) {
            let tau = i as f64 - pos;
            let x = PI * cutoff * tau;
            let sinc = if x.abs() < 1e-12 { 1.0 } else { x.sin() / x };
            let r = tau / half_width;
            let w = bessel_i0(beta * (1.0 - r * r).max(0.0).sqrt()) / i0b;
            acc += f64::from(input[i as usize]) * cutoff * sinc * w;
        }
        *o = acc as f32;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(f: f64, sr: f64, n: usize, a: f32) -> Vec<f32> {
        (0..n)
            .map(|i| a * (2.0 * PI * f * i as f64 / sr).sin() as f32)
            .collect()
    }

    fn rms(v: &[f32]) -> f32 {
        (v.iter().map(|x| x * x).sum::<f32>() / v.len().max(1) as f32).sqrt()
    }

    fn peak_freq(x: &[f32], sr: f64) -> f64 {
        let n = 16384.min(x.len().next_power_of_two() / 2);
        let mut fft = RealFft::new(n).unwrap();
        let mut w = vec![0.0; n];
        periodic_hann(&mut w);
        let seg: Vec<f32> = x[..n].iter().zip(&w).map(|(a, b)| a * b).collect();
        let mut m = vec![0.0; fft.bins()];
        fft.magnitudes(&seg, &mut m);
        let (k, _) = m
            .iter()
            .enumerate()
            .skip(1)
            .fold((0, 0.0f32), |a, (i, v)| if *v > a.1 { (i, *v) } else { a });
        // parabolic interpolation
        let (a, b, c) = (m[k - 1], m[k], m[k + 1]);
        let d = 0.5 * f64::from(a - c) / f64::from(a - 2.0 * b + c);
        (k as f64 + d) * sr / n as f64
    }

    #[test]
    fn identity_factor_reconstructs_input() {
        let sr = 44100.0;
        let x = sine(440.0, sr, 44100, 0.5);
        let mut v = PhaseVocoder::default_quality().unwrap();
        let y = v.stretch(&x, 1.0);
        assert_eq!(y.len(), x.len());
        let err: Vec<f32> = x[4096..40000]
            .iter()
            .zip(&y[4096..40000])
            .map(|(a, b)| a - b)
            .collect();
        assert!(rms(&err) / rms(&x[4096..40000]) < 0.01, "{}", rms(&err));
    }

    #[test]
    fn stretch_scales_length_and_keeps_frequency_and_level() {
        let sr = 44100.0;
        let x = sine(440.0, sr, 44100 * 2, 0.5);
        let mut v = PhaseVocoder::default_quality().unwrap();
        for factor in [0.5, 0.75, 1.5, 2.0] {
            let y = v.stretch(&x, factor);
            assert_eq!(y.len(), (x.len() as f64 * factor).round() as usize);
            let seg = &y[8192..y.len() - 8192];
            let f = peak_freq(seg, sr);
            assert!((f - 440.0).abs() < 2.0, "factor {factor}: {f}");
            let level = rms(seg) / rms(&x);
            assert!((level - 1.0).abs() < 0.06, "factor {factor}: level {level}");
        }
    }

    #[test]
    fn chord_partials_survive_with_phase_locking() {
        let sr = 44100.0;
        let a = sine(220.0, sr, 44100 * 2, 0.3);
        let b = sine(330.0, sr, 44100 * 2, 0.3);
        let c = sine(1000.0, sr, 44100 * 2, 0.2);
        let x: Vec<f32> = (0..a.len()).map(|i| a[i] + b[i] + c[i]).collect();
        let mut v = PhaseVocoder::default_quality().unwrap();
        let y = v.stretch(&x, 1.4);
        let seg = &y[8192..y.len() - 8192];
        let n = 16384;
        let mut fft = RealFft::new(n).unwrap();
        let mut w = vec![0.0; n];
        periodic_hann(&mut w);
        let s: Vec<f32> = seg[..n].iter().zip(&w).map(|(a, b)| a * b).collect();
        let mut m = vec![0.0; fft.bins()];
        fft.magnitudes(&s, &mut m);
        let bin = |f: f64| (f * n as f64 / sr).round() as usize;
        let level = |f: f64| {
            m[bin(f) - 1..=bin(f) + 1]
                .iter()
                .fold(0.0f32, |p, q| p.max(*q))
        };
        let noise = m[bin(600.0)..bin(700.0)]
            .iter()
            .fold(0.0f32, |p, q| p.max(*q));
        for f in [220.0, 330.0, 1000.0] {
            assert!(level(f) > 40.0 * noise, "{f}: {} vs {noise}", level(f));
        }
    }

    #[test]
    fn pitch_shift_moves_frequency_and_keeps_length() {
        let sr = 44100.0;
        let x = sine(440.0, sr, 44100 * 2, 0.5);
        let mut v = PhaseVocoder::default_quality().unwrap();
        for (semi, expect) in [
            (12.0, 880.0),
            (-12.0, 220.0),
            (7.0, 440.0 * 2f64.powf(7.0 / 12.0)),
        ] {
            let y = v.pitch_shift(&x, semi);
            assert_eq!(y.len(), x.len());
            let f = peak_freq(&y[8192..], sr);
            assert!(
                (f - expect).abs() < expect * 0.005,
                "{semi}: {f} vs {expect}"
            );
        }
        assert_eq!(v.pitch_shift(&x, 0.0), x);
    }

    #[test]
    fn phase_lock_off_still_works_and_silence_is_silent() {
        let sr = 44100.0;
        let x = sine(1000.0, sr, 44100, 0.5);
        let mut v = PhaseVocoder::new(2048, 512, false).unwrap();
        let y = v.stretch(&x, 1.25);
        assert!((peak_freq(&y[4096..], sr) - 1000.0).abs() < 3.0);
        let z = v.stretch(&vec![0.0; 10000], 2.0);
        assert!(z.iter().all(|s| s.abs() < 1e-9));
        assert!(v.stretch(&[], 2.0).is_empty());
    }

    #[test]
    fn invalid_configuration_is_rejected() {
        assert!(PhaseVocoder::new(2048, 0, true).is_err());
        assert!(PhaseVocoder::new(2048, 1500, true).is_err());
        assert!(PhaseVocoder::new(2048, 1024 + 512, true).is_err());
        assert!(PhaseVocoder::new(2047, 512, true).is_err());
    }

    #[test]
    fn resampler_preserves_tones_and_rejects_aliases() {
        let sr = 48000.0;
        let x = sine(1000.0, sr, 48000, 0.5);
        let up = resample_sinc(&x, 0.5); // twice the samples
        assert_eq!(up.len(), 96000);
        assert!((peak_freq(&up[1000..], 96000.0) - 1000.0).abs() < 2.0);
        // decimate by 2 with a 20 kHz tone: removed by the anti-alias cutoff
        let hi = sine(20000.0, sr, 48000, 0.5);
        let down = resample_sinc(&hi, 2.0);
        assert!(rms(&down[100..down.len() - 100]) < 0.01);
    }

    /// A tone of amplitude `tone` with hits on it, the material both new tests use.
    fn hits(sr: f64, n: usize, tone: f32) -> Vec<f32> {
        let mut seed = 0x9e37_79b9_u32;
        (0..n)
            .map(|i| {
                let t = i as f64 / sr;
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let noise = (seed as f32 / u32::MAX as f32) * 2.0 - 1.0;
                let hit = (-(t % 0.4) * 50.0).exp() as f32;
                tone * (2.0 * PI * 330.0 * t).sin() as f32 + 0.6 * hit * noise
            })
            .collect()
    }

    /// FNV-1a over the bit patterns of `y`.
    fn fingerprint(y: &[f32]) -> u64 {
        y.iter().fold(0xcbf2_9ce4_8422_2325, |h, v| {
            (h ^ u64::from(v.to_bits())).wrapping_mul(0x0000_0100_0000_01b3)
        })
    }

    /// With the transient option off (the default) every existing user gets exactly the
    /// output it got before the option existed (fingerprints taken on the code before it).
    #[test]
    fn transient_reset_off_is_bit_identical_to_before() {
        let sr = 48000.0;
        let x = hits(sr, 48000, 0.2);
        for (size, hop, lock, factor, before) in [
            (2048, 512, true, 1.5, GOLDEN_LOCKED),
            (4096, 1024, false, 0.75, GOLDEN_UNLOCKED),
        ] {
            let mut plain = PhaseVocoder::new(size, hop, lock).unwrap();
            let mut off = PhaseVocoder::new(size, hop, lock)
                .unwrap()
                .with_transient_reset(false);
            let a = plain.stretch(&x, factor);
            // Recorded with the maths library of Windows; others differ in the last bit.
            if cfg!(windows) {
                assert_eq!(fingerprint(&a), before, "{size}/{hop}/{lock}");
            }
            assert_eq!(fingerprint(&off.stretch(&x, factor)), fingerprint(&a));
        }
    }
    const GOLDEN_LOCKED: u64 = 0x90fd_875a_f339_70a8;
    const GOLDEN_UNLOCKED: u64 = 0x3ab1_f08d_61cd_d7fb;

    /// With the option on, a stretched hit keeps its attack: less of its energy is smeared
    /// into the stretch of quiet tone before it.
    #[test]
    fn transient_reset_keeps_attacks() {
        let sr = 48000.0;
        let x = hits(sr, 48000, 0.02);
        let mut off = PhaseVocoder::new(4096, 1024, true).unwrap();
        let mut on = PhaseVocoder::new(4096, 1024, true)
            .unwrap()
            .with_transient_reset(true);
        let (a, b) = (off.stretch(&x, 2.0), on.stretch(&x, 2.0));
        assert_ne!(fingerprint(&a), fingerprint(&b));
        // The hit at 0.4 s lands at 0.8 s; compare the 40 ms before it with the 30 ms after.
        let at = |t: f64| (t * sr) as usize;
        let smear = |y: &[f32]| rms(&y[at(0.76)..at(0.795)]) / rms(&y[at(0.8)..at(0.83)]);
        assert!(
            smear(&b) < 0.8 * smear(&a),
            "on {:.3} off {:.3}",
            smear(&b),
            smear(&a)
        );
    }

    /// The synthesis phase of a high tone grows by thousands of radians per second. Kept as
    /// a plain `f32` sum it runs out of digits after a while, so the end of a long stretch
    /// must be as clean as its start.
    #[test]
    fn a_long_stretch_of_a_high_tone_ends_as_clean_as_it_starts() {
        let (sr, f) = (48_000.0, 20_000.0);
        let x = sine(f, sr, 48_000 * 24, 0.5);
        // What is left of one stretch of `y` without its best fitting tone at `f`, as a share.
        let rest = |y: &[f32]| {
            let step = 2.0 * PI * f / sr;
            let at = |i: usize| (step * i as f64).sin_cos();
            let (mut re, mut im) = (0.0f64, 0.0f64);
            for (i, v) in y.iter().enumerate() {
                let (s, c) = at(i);
                re += f64::from(*v) * c;
                im += f64::from(*v) * s;
            }
            let scale = 2.0 / y.len() as f64;
            let err: Vec<f32> = y
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    let (s, c) = at(i);
                    (f64::from(*v) - scale * (re * c + im * s)) as f32
                })
                .collect();
            rms(&err) / rms(y)
        };
        for lock in [true, false] {
            let mut v = PhaseVocoder::new(512, 128, lock).unwrap();
            let y = v.stretch(&x, 1.25);
            let start = rest(&y[4096..12_288]);
            let end = rest(&y[y.len() - 12_288..y.len() - 4096]);
            assert!(end < start + 0.05, "lock {lock}: start {start}, end {end}");
            // No phase outgrows the limit, not even in a bin that follows a peak.
            let largest = v.psi.iter().fold(0.0f32, |m, p| m.max(p.abs()));
            assert!(largest < LARGEST_PHASE + 4.0, "lock {lock}: {largest}");
        }
    }
}
