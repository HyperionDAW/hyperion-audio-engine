//! Measurement spectra: an own radix-2 FFT (never taken from `hyperion-dsp`, so a DSP bug cannot
//! hide itself), a 4-term Blackman–Harris window, THD+N and aliasing of a test tone.
//!
//! Powers are one-sided and calibrated so that a sine of amplitude `A` sums to `A² / 2` over its
//! main lobe and white noise sums to its mean square over all bins; ratios of tones to residuals
//! are therefore meaningful. Test tones should be bin-centred ([`bin_centred`]) so the window
//! leakage beyond [`LOBE`] bins stays below −92 dB.

/// Half-width, in bins, counted as a tone's main lobe (4-term Blackman–Harris: ±4 bins, plus one
/// of margin).
pub const LOBE: usize = 5;

/// Largest FFT size used (larger signals use their last `MAX_SIZE` samples).
pub const MAX_SIZE: usize = 1 << 16;

/// In-place complex radix-2 FFT (forward, unscaled). `re.len()` must equal `im.len()` and be a
/// power of two; other lengths are left untouched and return `false`.
pub fn fft_in_place(re: &mut [f64], im: &mut [f64]) -> bool {
    let n = re.len();
    if n != im.len() || !n.is_power_of_two() {
        return false;
    }
    if n < 2 {
        return true;
    }
    // Bit-reversal permutation.
    let bits = n.trailing_zeros();
    for i in 0..n {
        let j = i.reverse_bits() >> (usize::BITS - bits);
        if j > i {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        #[allow(clippy::cast_precision_loss)] // FFT sizes are far below 2^52
        let angle = -std::f64::consts::TAU / len as f64;
        let half = len / 2;
        for start in (0..n).step_by(len) {
            for k in 0..half {
                #[allow(clippy::cast_precision_loss)]
                let (s, c) = (angle * k as f64).sin_cos();
                let (a, b) = (start + k, start + k + half);
                let tr = re[b] * c - im[b] * s;
                let ti = re[b] * s + im[b] * c;
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
            }
        }
        len *= 2;
    }
    true
}

/// 4-term Blackman–Harris window of length `n` (periodic form, for spectra).
pub fn blackman_harris(n: usize) -> Vec<f64> {
    const A: [f64; 4] = [0.358_75, 0.488_29, 0.141_28, 0.011_68];
    #[allow(clippy::cast_precision_loss)]
    let step = std::f64::consts::TAU / n.max(1) as f64;
    (0..n)
        .map(|i| {
            #[allow(clippy::cast_precision_loss)]
            let x = step * i as f64;
            A[0] - A[1] * x.cos() + A[2] * (2.0 * x).cos() - A[3] * (3.0 * x).cos()
        })
        .collect()
}

/// The frequency of the FFT bin nearest to `hz` for a `size`-point FFT at `sample_rate`.
pub fn bin_centred(hz: f64, sample_rate: f64, size: usize) -> f64 {
    #[allow(clippy::cast_precision_loss)]
    let bin_hz = sample_rate / size.max(1) as f64;
    (hz / bin_hz).round().max(1.0) * bin_hz
}

/// FFT size [`Spectrum::of`] uses for `len` samples.
pub fn size_for(len: usize) -> usize {
    if len < 2 {
        return 0;
    }
    let pow = 1usize << (usize::BITS - 1 - len.leading_zeros());
    pow.min(MAX_SIZE)
}

/// One-sided power spectrum.
#[derive(Debug, Clone, PartialEq)]
pub struct Spectrum {
    /// Sample rate of the signal.
    pub sample_rate: f64,
    /// FFT size.
    pub size: usize,
    /// Power per bin `0..=size / 2`, calibrated as described in the module docs.
    pub power: Vec<f64>,
}

impl Spectrum {
    /// Windowed spectrum of the last [`size_for`]`(signal.len())` samples of `signal`.
    /// Non-finite samples count as 0.
    pub fn of(signal: &[f32], sample_rate: f64) -> Self {
        let size = size_for(signal.len());
        let tail = &signal[signal.len() - size..];
        let window = blackman_harris(size);
        let mut re: Vec<f64> = tail
            .iter()
            .zip(&window)
            .map(|(&x, &w)| if x.is_finite() { f64::from(x) * w } else { 0.0 })
            .collect();
        let mut im = vec![0.0; size];
        fft_in_place(&mut re, &mut im);
        let w2: f64 = window.iter().map(|w| w * w).sum();
        #[allow(clippy::cast_precision_loss)]
        let scale = if size > 0 {
            2.0 / (size as f64 * w2)
        } else {
            0.0
        };
        let power = (0..=size / 2)
            .map(|k| {
                let p = (re[k] * re[k] + im[k] * im[k]) * scale;
                // DC and Nyquist are not mirrored.
                if k == 0 || k == size / 2 { p / 2.0 } else { p }
            })
            .collect();
        Self {
            sample_rate,
            size,
            power,
        }
    }

    /// Width of a bin in Hz.
    pub fn bin_hz(&self) -> f64 {
        #[allow(clippy::cast_precision_loss)]
        let size = self.size.max(1) as f64;
        self.sample_rate / size
    }

    /// Bin nearest to `hz` (clamped to the spectrum).
    pub fn bin_of(&self, hz: f64) -> usize {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let bin = (hz / self.bin_hz()).round().max(0.0) as usize;
        bin.min(self.power.len().saturating_sub(1))
    }

    /// Power of the bins within `half_width` of `hz`.
    pub fn band_power(&self, hz: f64, half_width: usize) -> f64 {
        let c = self.bin_of(hz);
        let lo = c.saturating_sub(half_width);
        let hi = (c + half_width).min(self.power.len().saturating_sub(1));
        self.power.get(lo..=hi).map_or(0.0, |b| b.iter().sum())
    }
}

/// Result of [`thd_n`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThdN {
    /// Measured fundamental (bin-centred `f0`).
    pub fundamental_hz: f64,
    /// Power of the fundamental's main lobe.
    pub fundamental_power: f64,
    /// Power of everything else from 20 Hz to `min(20 kHz, Nyquist)`.
    pub residual_power: f64,
    /// `10·log10(residual / fundamental)`; `-inf` for a perfect sine, `+inf` without a
    /// fundamental.
    pub thd_n_db: f64,
}

/// THD+N of `signal` (a test tone at `f0` through the device under test).
pub fn thd_n(signal: &[f32], sample_rate: f64, f0: f64) -> ThdN {
    let s = Spectrum::of(signal, sample_rate);
    let f = s.bin_of(f0);
    let lo = s.bin_of(20.0).max(LOBE + 1);
    let hi = s
        .bin_of(20_000.0_f64.min(sample_rate / 2.0))
        .min(s.power.len().saturating_sub(2));
    let fundamental_power = s.band_power(f0, LOBE);
    let residual_power: f64 = (lo..=hi.max(lo))
        .filter(|k| k.abs_diff(f) > LOBE)
        .filter_map(|k| s.power.get(k))
        .sum();
    ThdN {
        fundamental_hz: bin_to_hz(f, &s),
        fundamental_power,
        residual_power,
        thd_n_db: ratio_db(residual_power, fundamental_power),
    }
}

/// Result of [`aliasing`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Aliasing {
    /// Measured fundamental (bin-centred `f0`).
    pub fundamental_hz: f64,
    /// Power of the fundamental's main lobe.
    pub fundamental_power: f64,
    /// Power at the folded images of the harmonics above Nyquist (excluding bins shared with
    /// the fundamental or an in-band harmonic).
    pub aliased_power: f64,
    /// `10·log10(aliased / fundamental)`.
    pub ratio_db: f64,
    /// Strongest folded component: `(frequency Hz, harmonic number, dB re fundamental)`.
    pub worst: Option<(f64, u32, f64)>,
}

/// Frequency `hz` folded into `0..=sample_rate / 2`.
pub fn fold(hz: f64, sample_rate: f64) -> f64 {
    let m = hz.rem_euclid(sample_rate);
    if m > sample_rate / 2.0 {
        sample_rate - m
    } else {
        m
    }
}

/// Aliasing of `signal` (a test tone at `f0` through the device under test): power at the
/// folded images of harmonics 2..=`max_harmonic` that lie above Nyquist.
pub fn aliasing(signal: &[f32], sample_rate: f64, f0: f64, max_harmonic: u32) -> Aliasing {
    let s = Spectrum::of(signal, sample_rate);
    let nyquist = sample_rate / 2.0;
    let bins = s.power.len();
    let f = s.bin_of(f0);
    let fundamental_power = s.band_power(f0, LOBE);
    // Bins that belong to the fundamental, in-band harmonics or DC are not aliasing.
    let mut excluded = vec![false; bins];
    let mut exclude = |c: usize| {
        let hi = (c + LOBE).min(bins.saturating_sub(1));
        if let Some(lobe) = excluded.get_mut(c.saturating_sub(LOBE)..=hi) {
            lobe.fill(true);
        }
    };
    exclude(0);
    exclude(f);
    for h in 2..=max_harmonic {
        let hz = f0 * f64::from(h);
        if hz < nyquist {
            exclude(s.bin_of(hz));
        }
    }
    let mut counted = vec![false; bins];
    let (mut aliased_power, mut worst): (f64, Option<(f64, u32, f64)>) = (0.0, None);
    for h in 2..=max_harmonic {
        let hz = f0 * f64::from(h);
        if hz < nyquist {
            continue;
        }
        let c = s.bin_of(fold(hz, sample_rate));
        let mut component = 0.0;
        for k in c.saturating_sub(LOBE)..=(c + LOBE).min(bins.saturating_sub(1)) {
            if !excluded[k] {
                component += s.power[k];
                if !counted[k] {
                    counted[k] = true;
                    aliased_power += s.power[k];
                }
            }
        }
        let db = ratio_db(component, fundamental_power);
        if component > 0.0 && worst.is_none_or(|(_, _, w)| db > w) {
            worst = Some((fold(hz, sample_rate), h, db));
        }
    }
    Aliasing {
        fundamental_hz: bin_to_hz(f, &s),
        fundamental_power,
        aliased_power,
        ratio_db: ratio_db(aliased_power, fundamental_power),
        worst,
    }
}

fn bin_to_hz(bin: usize, s: &Spectrum) -> f64 {
    #[allow(clippy::cast_precision_loss)] // bin indices are far below 2^52
    let bin = bin as f64;
    bin * s.bin_hz()
}

/// `10·log10(num / den)` with `-inf` for 0 / x and `+inf` for x / 0.
fn ratio_db(num: f64, den: f64) -> f64 {
    if den <= 0.0 {
        if num > 0.0 {
            f64::INFINITY
        } else {
            f64::NEG_INFINITY
        }
    } else if num <= 0.0 {
        f64::NEG_INFINITY
    } else {
        10.0 * (num / den).log10()
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss
)]
mod tests {
    use super::*;

    fn sine(hz: f64, amp: f64, sr: f64, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| (amp * (std::f64::consts::TAU * hz * i as f64 / sr).sin()) as f32)
            .collect()
    }

    #[test]
    fn fft_matches_a_naive_dft() {
        let n = 64;
        let x: Vec<f64> = (0..n).map(|i| ((i * 7 % 13) as f64 - 6.0) / 7.0).collect();
        let (mut re, mut im) = (x.clone(), vec![0.0; n]);
        assert!(fft_in_place(&mut re, &mut im));
        for k in 0..n {
            let (mut sr, mut si) = (0.0, 0.0);
            for (t, v) in x.iter().enumerate() {
                let a = -std::f64::consts::TAU * (k * t) as f64 / n as f64;
                sr += v * a.cos();
                si += v * a.sin();
            }
            assert!(
                (re[k] - sr).abs() < 1e-9 && (im[k] - si).abs() < 1e-9,
                "bin {k}"
            );
        }
        assert!(!fft_in_place(&mut [0.0; 3], &mut [0.0; 3]));
    }

    /// Analysis window: 4-term Blackman-Harris with sidelobes below
    /// −92 dB (inventory 14 §4-6). Checked on an 8× zero-padded transform: every bin more than
    /// [`LOBE`] original bins from the peak is below −92 dB.
    #[test]
    fn blackman_harris_sidelobes_are_below_minus_92_db() {
        let n = 256;
        let pad = 8;
        let w = blackman_harris(n);
        let mut re = vec![0.0; n * pad];
        re[..n].copy_from_slice(&w);
        let mut im = vec![0.0; n * pad];
        assert!(fft_in_place(&mut re, &mut im));
        let mag: Vec<f64> = re.iter().zip(&im).map(|(r, i)| r.hypot(*i)).collect();
        let peak = mag[0];
        let worst = mag[LOBE * pad + 1..=n * pad / 2]
            .iter()
            .fold(0.0_f64, |m, v| m.max(*v));
        let db = 20.0 * (worst / peak).log10();
        assert!(db < -92.0, "worst sidelobe {db:.2} dB");
    }

    #[test]
    fn calibration_of_tones_and_noise() {
        let sr = 48_000.0;
        let n = 1 << 14;
        let f0 = bin_centred(1_000.0, sr, n);
        let s = Spectrum::of(&sine(f0, 0.5, sr, n), sr);
        assert!((s.band_power(f0, LOBE) - 0.125).abs() < 1e-6);
        // Uniform noise in [-0.5, 0.5): mean square 1/12.
        let mut state = 1u64;
        let noise: Vec<f32> = (0..n)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                ((state >> 40) as f64 / f64::from(1u32 << 24) - 0.5) as f32
            })
            .collect();
        let total: f64 = Spectrum::of(&noise, sr).power.iter().sum();
        assert!((total - 1.0 / 12.0).abs() < 0.01, "{total}");
        assert_eq!(size_for(48_000), 32_768);
        assert_eq!(size_for(1 << 20), MAX_SIZE);
    }

    #[test]
    fn thd_n_of_clean_and_distorted_tones() {
        let sr = 48_000.0;
        let n = 1 << 15;
        let f0 = bin_centred(1_000.0, sr, n);
        let clean = thd_n(&sine(f0, 0.25, sr, n), sr, f0);
        assert!(clean.thd_n_db < -120.0, "{clean:?}");
        // 1 % third harmonic: −40 dB.
        let distorted: Vec<f32> = sine(f0, 0.25, sr, n)
            .iter()
            .zip(sine(3.0 * f0, 0.0025, sr, n))
            .map(|(a, b)| a + b)
            .collect();
        let d = thd_n(&distorted, sr, f0);
        assert!((d.thd_n_db + 40.0).abs() < 0.1, "{d:?}");
        assert_eq!(thd_n(&vec![0.0; n], sr, f0).thd_n_db, f64::NEG_INFINITY);
    }

    #[test]
    fn hard_clipping_aliases_and_a_sine_does_not() {
        let sr = 48_000.0;
        let n = 1 << 15;
        let f0 = bin_centred(7_019.0, sr, n);
        let clean = aliasing(&sine(f0, 0.5, sr, n), sr, f0, 40);
        assert!(clean.ratio_db < -120.0, "{clean:?}");
        let clipped: Vec<f32> = sine(f0, 0.5, sr, n)
            .iter()
            .map(|x| x.clamp(-0.2, 0.2))
            .collect();
        let a = aliasing(&clipped, sr, f0, 40);
        assert!(a.ratio_db > -40.0, "{a:?}");
        let (hz, h, _) = a.worst.unwrap();
        assert!(h >= 4 && hz < sr / 2.0, "{a:?}");
        assert!((fold(30_000.0, sr) - 18_000.0).abs() < 1e-9);
        assert!((fold(50_000.0, sr) - 2_000.0).abs() < 1e-9);
    }
}
