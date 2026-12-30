//! What the audio-reactive video effects listen to, measured the way the 1.x worker did: a
//! 1024-point Hann FFT every 10 ms over the sound around a moment gives per hop the loudness and
//! the bass (30-180 Hz), mid (180 Hz-2.5 kHz) and high (2.5-7.9 kHz) strength, 32 logarithmic
//! spectrum values, the spectral flux and the onset of each band (short release tails, so a held
//! tone does not retrigger); the hops are smoothed by the effect's smoothing.
//!
//! Pure: the caller mixes the timeline's sound at [`RATE`] (see [`window_start`] and
//! [`window_span`]) and passes it in; digital silence measures 0.
//!
//! The 1.x behaviour was read from the legacy Hyperion sources.

use std::cell::RefCell;
use std::sync::Arc;

use realfft::num_complex::Complex;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};

/// Sample rate of the measuring.
pub const RATE: usize = 16_000;
/// FFT size.
const WINDOW: usize = 1024;
/// Samples between two hops (10 ms).
const HOP: usize = 160;
/// Hops the smoothing may reach back.
const SMOOTH_HOPS: usize = 32;
/// Hops measured before the newest, so the onset tails have settled.
const TAIL_HOPS: usize = 40;
/// Spectrum values.
pub const SPECTRUM: usize = 32;
/// Points of the drawn wave.
pub const WAVE_POINTS: usize = 96;

/// How many samples the sound window of one measuring spans (at [`RATE`]).
#[must_use]
pub const fn window_span() -> usize {
    (TAIL_HOPS + 3 - 1) * HOP + WINDOW
}

/// Timeline time (seconds) of the first sample of the window that measures the moment `seconds`.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn window_start(seconds: f64) -> f64 {
    seconds - ((TAIL_HOPS + 3 - 1) * HOP + WINDOW / 2) as f64 / RATE as f64
}

/// What was measured at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct Measure {
    /// Loudness, bass, mid and high strength.
    pub bands: [f32; 4],
    /// Spectral flux (any change of the spectrum).
    pub transient: f32,
    /// Bass onset.
    pub kick: f32,
    /// Onset of each band.
    pub onsets: [f32; 4],
    /// 32 logarithmic spectrum values (30 Hz-7.9 kHz).
    pub spectrum: [f32; SPECTRUM],
    /// The wave of the asked band (not smoothed), when one was asked for.
    pub wave: Option<[f32; WAVE_POINTS]>,
}

impl Measure {
    /// Nothing sounds.
    #[must_use]
    pub fn silent() -> Self {
        Self {
            bands: [0.0; 4],
            transient: 0.0,
            kick: 0.0,
            onsets: [0.0; 4],
            spectrum: [0.0; SPECTRUM],
            wave: None,
        }
    }
}

/// The values of one hop before smoothing.
#[derive(Clone, Copy)]
struct Hop {
    bands: [f32; 4],
    flux: f32,
    kick: f32,
    onsets: [f32; 4],
    spectrum: [f32; SPECTRUM],
}

struct Fft {
    forward: Arc<dyn RealToComplex<f32>>,
    inverse: Arc<dyn ComplexToReal<f32>>,
    hann: Vec<f32>,
    /// FFT bin edges of the three bands and the 32 spectrum cells.
    band_bins: [(usize, usize); 3],
    cells: Vec<(usize, usize)>,
}

fn bin_of(hz: f64) -> usize {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let b = (hz * WINDOW as f64 / RATE as f64).ceil().max(0.0) as usize;
    b
}

impl Fft {
    #[allow(clippy::cast_precision_loss)]
    fn new() -> Self {
        let mut planner = RealFftPlanner::<f32>::new();
        let hann = (0..WINDOW)
            .map(|n| 0.5 - 0.5 * (std::f32::consts::TAU * n as f32 / (WINDOW - 1) as f32).cos())
            .collect();
        let edges: Vec<f64> = (0..=SPECTRUM)
            .map(|i| 30.0 * (7900.0f64 / 30.0).powf(i as f64 / SPECTRUM as f64))
            .collect();
        Self {
            forward: planner.plan_fft_forward(WINDOW),
            inverse: planner.plan_fft_inverse(WINDOW),
            hann,
            band_bins: [
                (bin_of(30.0), bin_of(180.0)),
                (bin_of(180.0), bin_of(2500.0)),
                (bin_of(2500.0), bin_of(7900.0)),
            ],
            cells: edges
                .windows(2)
                .map(|w| (bin_of(w[0]), bin_of(w[1])))
                .collect(),
        }
    }
}

thread_local! {
    static FFT: RefCell<Option<Fft>> = const { RefCell::new(None) };
}

fn power_sum(power: &[f32], (lo, hi): (usize, usize)) -> f32 {
    power[lo.min(power.len())..hi.min(power.len())].iter().sum()
}

/// The complex spectrum of the Hann-tapered `samples` (`WINDOW` long).
fn spectrum_of(fft: &Fft, samples: &[f32]) -> Vec<Complex<f32>> {
    let mut input: Vec<f32> = samples.iter().zip(&fft.hann).map(|(x, w)| x * w).collect();
    let mut out = vec![Complex::new(0.0, 0.0); WINDOW / 2 + 1];
    let _ = fft.forward.process(&mut input, &mut out);
    out
}

/// The values of the hop whose windows are `left` and `right` (`WINDOW` long; `None`: the
/// sound is the same on both sides). Power is the mean of the two channels' power and the
/// loudness the root mean square over both, as the 1.x worker measured.
fn hop_values(fft: &Fft, left: &[f32], right: Option<&[f32]>) -> Hop {
    #[allow(clippy::cast_precision_loss)]
    let norm = 2.0 / (WINDOW as f32 * WINDOW as f32 * 0.375);
    let mut power: Vec<f32> = spectrum_of(fft, left)
        .iter()
        .map(|c| c.norm_sqr() * norm)
        .collect();
    let mut squares: f32 = left.iter().map(|x| x * x).sum();
    let mut channels = 1.0f32;
    if let Some(right) = right {
        for (p, c) in power.iter_mut().zip(spectrum_of(fft, right)) {
            *p = (*p + c.norm_sqr() * norm) * 0.5;
        }
        squares = (squares + right.iter().map(|x| x * x).sum::<f32>()) * 0.5;
        channels = 1.0;
    }
    #[allow(clippy::cast_precision_loss)]
    let rms = (squares * channels / WINDOW as f32).sqrt();
    let mut bands = [rms, 0.0, 0.0, 0.0];
    for (i, b) in fft.band_bins.iter().enumerate() {
        bands[i + 1] = power_sum(&power, *b).sqrt();
    }
    let mut spectrum = [0.0f32; SPECTRUM];
    for (v, cell) in spectrum.iter_mut().zip(&fft.cells) {
        *v = power_sum(&power, *cell).sqrt();
    }
    Hop {
        bands,
        flux: 0.0,
        kick: 0.0,
        onsets: [0.0; 4],
        spectrum,
    }
}

/// Measures one moment from the sound around it ([`window_span`] samples at [`RATE`] from
/// [`window_start`]; `right` is `None` when both sides are the same), smoothed by `smoothing`
/// (0..=1); with `wave_band` (0 full, 1 bass, 2 mid, 3 high) also the wave of that band. Another number has no wave.
#[must_use]
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
pub fn measure_mixed(
    left: &[f32],
    right: Option<&[f32]>,
    smoothing: f64,
    wave_band: Option<usize>,
) -> Measure {
    let hops = TAIL_HOPS + 3;
    if left.len() < window_span() || right.is_some_and(|r| r.len() < window_span()) {
        return Measure::silent();
    }
    let mixed = left;
    let stereo = right.is_some();
    let mixed_right = right.unwrap_or(left);
    FFT.with(|cell| {
        let mut slot = cell.borrow_mut();
        let fft = slot.get_or_insert_with(Fft::new);
        let mut series: Vec<Hop> = Vec::with_capacity(hops);
        for h in 0..hops {
            let at = h * HOP;
            series.push(hop_values(
                fft,
                &mixed[at..at + WINDOW],
                stereo.then(|| &mixed_right[at..at + WINDOW]),
            ));
        }
        // Onsets and flux against the hops before, with short release tails.
        for h in 3..hops {
            let (prev3, prev2) = (series[h - 3], series[h - 2]);
            let flux: f32 = (0..SPECTRUM)
                .map(|i| (series[h].spectrum[i] - prev2.spectrum[i]).max(0.0))
                .sum();
            let kick = (series[h].bands[1] - prev3.bands[1]).max(0.0);
            let mut onsets = [0.0f32; 4];
            for (b, o) in onsets.iter_mut().enumerate() {
                *o = (series[h].bands[b] - prev3.bands[b]).max(0.0);
            }
            let before = series[h - 1];
            let start = h == 3;
            series[h].flux = if start {
                flux
            } else {
                flux.max(before.flux * 0.76)
            };
            series[h].kick = if start {
                kick
            } else {
                kick.max(before.kick * 0.84)
            };
            for (b, o) in onsets.iter().enumerate() {
                series[h].onsets[b] = if start {
                    *o
                } else {
                    o.max(before.onsets[b] * 0.84)
                };
            }
        }
        // Smoothing over the newest hops, the newest weighing most.
        let length = SMOOTH_HOPS
            .min((1.0 + smoothing * SMOOTH_HOPS as f64) as usize)
            .max(1);
        let tail = &series[hops - length..];
        let scale = (smoothing.max(0.1) * 10.0) as f32;
        let weights: Vec<f32> = (0..length)
            .map(|i| (-((length - 1 - i) as f32) / scale).exp())
            .collect();
        let total: f32 = weights.iter().sum();
        let mut out = Measure::silent();
        for (hop, w) in tail.iter().zip(&weights) {
            let w = w / total;
            for b in 0..4 {
                out.bands[b] += hop.bands[b] * w;
                out.onsets[b] += hop.onsets[b] * w;
            }
            out.transient += hop.flux * w;
            out.kick += hop.kick * w;
            for (o, v) in out.spectrum.iter_mut().zip(&hop.spectrum) {
                *o += v * w;
            }
        }
        if let Some(band) = wave_band.filter(|band| *band <= 3) {
            let newest = hops - 1;
            let at = newest * HOP;
            // The wave is drawn from the louder channel.
            let energy = |c: &[f32]| c[at..at + WINDOW].iter().map(|x| x * x).sum::<f32>();
            let window = if stereo && energy(mixed_right) > energy(mixed) {
                &mixed_right[at..at + WINDOW]
            } else {
                &mixed[at..at + WINDOW]
            };
            let mut wave = [0.0f32; WAVE_POINTS];
            let source: Vec<f32> = if band == 0 {
                window.to_vec()
            } else {
                // The band alone: the Hann-tapered window with the other bins cleared.
                let mut spectrum = spectrum_of(fft, window);
                let (lo, hi) = fft.band_bins[band - 1];
                for (k, c) in spectrum.iter_mut().enumerate() {
                    if k < lo || k >= hi {
                        *c = Complex::new(0.0, 0.0);
                    }
                }
                // The inverse transform needs real DC and Nyquist bins.
                spectrum[0].im = 0.0;
                if let Some(last) = spectrum.last_mut() {
                    last.im = 0.0;
                }
                let mut time = vec![0.0f32; WINDOW];
                let _ = fft.inverse.process(&mut spectrum, &mut time);
                time.iter().map(|x| x / WINDOW as f32).collect()
            };
            for (i, w) in wave.iter_mut().enumerate() {
                let idx = (i * (WINDOW - 1)) / (WAVE_POINTS - 1);
                *w = source[idx];
            }
            out.wave = Some(wave);
        }
        out
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp)]
    use super::*;

    #[allow(clippy::cast_precision_loss)]
    fn tone(hz: f64, amp: f32) -> Vec<f32> {
        (0..window_span())
            .map(|i| amp * (std::f64::consts::TAU * hz * i as f64 / RATE as f64).sin() as f32)
            .collect()
    }

    #[test]
    fn digital_silence_and_a_short_window_measure_zero() {
        let silent = vec![0.0f32; window_span()];
        assert_eq!(measure_mixed(&silent, None, 0.35, None), Measure::silent());
        assert_eq!(
            measure_mixed(&silent[..100], None, 0.35, None),
            Measure::silent()
        );
    }

    #[test]
    fn a_bass_tone_lands_in_the_bass_band_and_a_high_tone_in_the_high_band() {
        let low = measure_mixed(&tone(80.0, 0.5), None, 0.35, None);
        assert!(low.bands[1] > low.bands[2] * 10.0 && low.bands[1] > low.bands[3] * 10.0);
        let high = measure_mixed(&tone(4000.0, 0.5), None, 0.35, None);
        assert!(high.bands[3] > high.bands[1] * 10.0 && high.bands[3] > high.bands[2] * 10.0);
        assert!(low.bands[0] > 0.2 && high.bands[0] > 0.2);
    }

    #[test]
    fn a_tone_that_starts_late_is_an_onset_and_a_held_one_is_not() {
        let held = measure_mixed(&tone(80.0, 0.5), None, 0.0, None);
        assert!(held.kick < 1e-3, "a held tone retriggers: {}", held.kick);
        let mut late = tone(80.0, 0.5);
        let cut = window_span() - 2 * HOP;
        for s in &mut late[..cut] {
            *s = 0.0;
        }
        let started = measure_mixed(&late, None, 0.0, None);
        assert!(
            started.kick > 0.05,
            "the start is no onset: {}",
            started.kick
        );
    }

    #[test]
    fn the_wave_comes_from_the_asked_band_and_the_louder_side() {
        let low = tone(80.0, 0.5);
        let silent = vec![0.0f32; window_span()];
        let m = measure_mixed(&silent, Some(&low), 0.35, Some(0));
        let wave = m.wave.unwrap();
        assert!(
            wave.iter().any(|v| v.abs() > 0.1),
            "the louder right side is drawn"
        );
        let band = measure_mixed(&tone(4000.0, 0.5), None, 0.35, Some(1))
            .wave
            .unwrap();
        assert!(
            band.iter().all(|v| v.abs() < 0.05),
            "a high tone has no bass wave"
        );
        assert!(measure_mixed(&low, None, 0.35, None).wave.is_none());
    }

    #[test]
    fn a_wave_band_that_does_not_exist_has_no_wave() {
        let low = tone(80.0, 0.5);
        let plain = measure_mixed(&low, None, 0.35, None);
        for band in [4, 5, usize::MAX] {
            assert_eq!(measure_mixed(&low, None, 0.35, Some(band)), plain);
        }
        assert!(measure_mixed(&low, None, 0.35, Some(3)).wave.is_some());
    }
}
