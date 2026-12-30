//! What a clip sounds like, measured: level, brightness, noisiness, pitch, how many notes
//! sound together, how busy it is, and per-beat band energies for finding its loop (Auto
//! Arrange's listening).

use std::f64::consts::PI;

use realfft::RealFftPlanner;
use realfft::num_complex::Complex;

/// Samples per analysis frame.
const FRAME: usize = 2048;
/// Transform size: the frame padded so a frame's autocorrelation does not wrap.
const SIZE: usize = 2 * FRAME;
/// The longest stretch listened to, seconds and beats (whichever is shorter).
const MAX_SECONDS: f64 = 60.0;
const MAX_BEATS: f64 = 64.0;
/// Bands of the per-beat energy vectors.
pub const BANDS: usize = 8;

/// Measurements of one clip. Values are 0..1 unless stated.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Heard {
    /// Nothing audible.
    pub silent: bool,
    /// Mean level of the sounding part, dB (full scale 0).
    pub level_db: f32,
    /// Spectral centre against 4 kHz (MIDI: pitch height).
    pub brightness: f32,
    /// Share of the energy below 250 Hz.
    pub low: f32,
    /// Noisiness (spectral flatness).
    pub noise: f32,
    /// Share of sounding frames with one clear pitch.
    pub voiced: f32,
    /// Mean pitch wander while a pitch is held, semitones (vibrato, a singing voice).
    pub wobble: f32,
    /// Mean MIDI pitch (0 when none).
    pub pitch: f32,
    /// Notes sounding together (1 = one line).
    pub polyphony: f32,
    /// Share of the clip that sounds.
    pub sustain: f32,
    /// Note starts per beat.
    pub onsets: f32,
    /// Level of the last quarter minus the first, dB.
    pub slope_db: f32,
    /// Pitch-class weights.
    pub chroma: [f64; 12],
    /// Share of the notes that look like drum hits (MIDI).
    pub drum_notes: f32,
    /// Band energies per beat (audio), for the loop search.
    pub beats: Vec<[f32; BANDS]>,
}

/// Measures audio.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "sample counts and frame indices are small and positive"
)]
pub fn hear_audio(samples: &[f32], rate: f64, bpm: f64) -> Heard {
    let rate = rate.max(1.0);
    let seconds_per_beat = 60.0 / bpm.max(1.0);
    let keep = (rate * MAX_SECONDS.min(MAX_BEATS * seconds_per_beat)) as usize;
    let x = &samples[..samples.len().min(keep)];
    let peak = x.iter().fold(0.0_f32, |m, s| m.max(s.abs()));
    if peak < 1.0e-5 {
        return Heard {
            silent: true,
            level_db: -100.0,
            ..Heard::default()
        };
    }
    let hop = if rate > 60_000.0 { FRAME } else { FRAME / 2 };
    let count = x.len().saturating_sub(FRAME) / hop + 1;
    let mut fft = RealFftPlanner::<f64>::new();
    let forward = fft.plan_fft_forward(SIZE);
    let inverse = fft.plan_fft_inverse(SIZE);
    let window: Vec<f64> = (0..FRAME)
        .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f64 / FRAME as f64).cos())
        .collect();
    // The window's own autocorrelation, to undo its taper on the frame's.
    let window_acf = autocorrelation(&window, &*forward, &*inverse);
    let bin_hz = rate / SIZE as f64;
    let mut input = vec![0.0; SIZE];
    let mut spectrum = vec![Complex::default(); SIZE / 2 + 1];
    let mut previous = vec![0.0; SIZE / 2 + 1];
    let mut frames = Vec::with_capacity(count);
    for f in 0..count {
        let start = f * hop;
        let part = &x[start..x.len().min(start + FRAME)];
        input.fill(0.0);
        let mut energy = 0.0;
        for (i, &s) in part.iter().enumerate() {
            let s = f64::from(s);
            energy += s * s;
            input[i] = s * window[i];
        }
        let rms = (energy / FRAME as f64).sqrt();
        let frame_in = input.clone();
        let _ = forward.process(&mut input, &mut spectrum);
        let mags: Vec<f64> = spectrum.iter().map(|c| c.norm()).collect();
        let mut frame = measure_frame(&mags, &previous, bin_hz);
        frame.rms = rms;
        frame.pitch = pitch_of(&frame_in, &window_acf, rate, &*forward, &*inverse);
        previous = mags;
        frames.push(frame);
    }
    summarise(&frames, x, rate, hop, seconds_per_beat)
}

/// One frame's measurements.
#[derive(Clone, Debug, Default)]
struct Frame {
    rms: f64,
    centroid: f64,
    low: f64,
    flatness: f64,
    flux: f64,
    chroma: [f64; 12],
    /// Pitch classes clearly present (notes sounding together).
    classes: usize,
    /// MIDI pitch, when one clear pitch sounds.
    pitch: Option<f64>,
    /// Energy per octave-wide band ([`BAND_EDGES`]).
    bands: [f64; BANDS],
}

/// Lower edges of the loop-search bands, Hz.
const BAND_EDGES: [f64; BANDS] = [0.0, 100.0, 200.0, 400.0, 800.0, 1600.0, 3200.0, 6400.0];

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "bin indices"
)]
fn measure_frame(mags: &[f64], previous: &[f64], bin_hz: f64) -> Frame {
    let mut frame = Frame::default();
    let (mut total, mut weighted, mut low, mut power) = (0.0, 0.0, 0.0, 0.0);
    let (mut log_sum, mut lin_sum, mut flat_bins) = (0.0, 0.0, 0.0);
    for (k, &m) in mags.iter().enumerate().skip(1) {
        let hz = k as f64 * bin_hz;
        let p = m * m;
        total += m;
        weighted += m * hz;
        power += p;
        if hz < 250.0 {
            low += p;
        }
        let band = BAND_EDGES.iter().rposition(|&edge| hz >= edge).unwrap_or(0);
        frame.bands[band] += p;
        if (150.0..=6000.0).contains(&hz) {
            log_sum += (p + 1.0e-12).ln();
            lin_sum += p + 1.0e-12;
            flat_bins += 1.0;
        }
        frame.flux += ((1.0 + m).ln() - (1.0 + previous[k]).ln()).max(0.0);
        // Pitch classes from the spectral peaks of the musical range.
        if (40.0..=4200.0).contains(&hz)
            && k + 1 < mags.len()
            && m > mags[k - 1]
            && m >= mags[k + 1]
        {
            // Where the peak really is, between the bins (parabola through three).
            let (a, b, c) = (mags[k - 1], m, mags[k + 1]);
            let den = a - 2.0 * b + c;
            let shift = if den.abs() > 1.0e-12 {
                (0.5 * (a - c) / den).clamp(-0.5, 0.5)
            } else {
                0.0
            };
            let peak_hz = (k as f64 + shift) * bin_hz;
            if peak_hz >= 55.0 {
                let note = 69.0 + 12.0 * (peak_hz / 440.0).log2();
                let class = (note.round() as i64).rem_euclid(12) as usize;
                frame.chroma[class] += m;
            }
        }
    }
    if total > 0.0 {
        frame.centroid = weighted / total;
    }
    if power > 0.0 {
        frame.low = low / power;
    }
    if flat_bins > 0.0 && lin_sum > 0.0 {
        frame.flatness = (log_sum / flat_bins).exp() / (lin_sum / flat_bins);
    }
    let strongest = frame.chroma.iter().copied().fold(0.0, f64::max);
    if strongest > 0.0 {
        frame.classes = frame
            .chroma
            .iter()
            .filter(|&&c| c >= 0.45 * strongest)
            .count();
    }
    frame
}

/// Autocorrelation of `x` (at most [`FRAME`] long) for lags `0..FRAME`.
fn autocorrelation(
    x: &[f64],
    forward: &dyn realfft::RealToComplex<f64>,
    inverse: &dyn realfft::ComplexToReal<f64>,
) -> Vec<f64> {
    let mut input = vec![0.0; SIZE];
    input[..x.len()].copy_from_slice(x);
    let mut spectrum = vec![Complex::default(); SIZE / 2 + 1];
    let _ = forward.process(&mut input, &mut spectrum);
    for c in &mut spectrum {
        *c = Complex::new(c.norm_sqr(), 0.0);
    }
    let mut out = vec![0.0; SIZE];
    let _ = inverse.process(&mut spectrum, &mut out);
    out.truncate(FRAME);
    out
}

/// One clear pitch in a windowed frame (45 Hz to 1 kHz), as a MIDI pitch.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "lags"
)]
fn pitch_of(
    frame: &[f64],
    window_acf: &[f64],
    rate: f64,
    forward: &dyn realfft::RealToComplex<f64>,
    inverse: &dyn realfft::ComplexToReal<f64>,
) -> Option<f64> {
    let acf = autocorrelation(&frame[..FRAME], forward, inverse);
    if acf[0] <= 1.0e-9 {
        return None;
    }
    let shortest = ((rate / 1000.0).floor() as usize).max(2);
    let longest = ((rate / 45.0).ceil() as usize).min(FRAME / 2);
    let norm = |lag: usize| acf[lag] / acf[0] * window_acf[0] / window_acf[lag].max(1.0e-9);
    // The first lag past the zero-lag lobe whose match is close to the best one: the
    // period rather than a multiple of it.
    let mut best = (0, 0.0);
    for lag in shortest..longest {
        let r = norm(lag);
        if r > best.1 {
            best = (lag, r);
        }
    }
    if best.1 < 0.8 {
        return None;
    }
    let lag = (shortest..=best.0)
        .find(|&lag| {
            let r = norm(lag);
            r >= 0.9 * best.1 && r >= norm(lag - 1) && r >= norm(lag + 1)
        })
        .unwrap_or(best.0);
    let hz = rate / lag as f64;
    Some(69.0 + 12.0 * (hz / 440.0).log2())
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "frame counts"
)]
fn summarise(frames: &[Frame], x: &[f32], rate: f64, hop: usize, seconds_per_beat: f64) -> Heard {
    let loudest = frames.iter().map(|f| f.rms).fold(0.0, f64::max);
    let sounding: Vec<&Frame> = frames.iter().filter(|f| f.rms > 0.1 * loudest).collect();
    let n = sounding.len().max(1) as f64;
    let mean = |get: &dyn Fn(&Frame) -> f64| sounding.iter().map(|f| get(f)).sum::<f64>() / n;
    let mut heard = Heard {
        level_db: (20.0 * mean(&|f| f.rms).max(1.0e-9).log10()) as f32,
        brightness: (mean(&|f| f.centroid) / 4000.0).clamp(0.0, 1.0) as f32,
        low: mean(&|f| f.low) as f32,
        noise: mean(&|f| f.flatness).clamp(0.0, 1.0) as f32,
        sustain: (sounding.len() as f64 / frames.len().max(1) as f64) as f32,
        ..Heard::default()
    };
    // Notes together, in the frames with tone (noise hides them).
    let tonal: Vec<&&Frame> = sounding.iter().filter(|f| f.flatness < 0.3).collect();
    heard.polyphony = if tonal.is_empty() {
        1.0
    } else {
        (tonal
            .iter()
            .map(|f| f.classes.clamp(1, 6) as f64)
            .sum::<f64>()
            / tonal.len() as f64) as f32
    };
    for f in &sounding {
        for (c, v) in heard.chroma.iter_mut().zip(f.chroma) {
            *c += v;
        }
    }
    // Pitch: frames with one clear pitch and not several notes at once.
    let pitches: Vec<Option<f64>> = frames
        .iter()
        .map(|f| f.pitch.filter(|_| f.rms > 0.1 * loudest && f.classes <= 2))
        .collect();
    let voiced: Vec<f64> = pitches.iter().flatten().copied().collect();
    heard.voiced = (voiced.len() as f64 / n).min(1.0) as f32;
    if !voiced.is_empty() {
        heard.pitch = (voiced.iter().sum::<f64>() / voiced.len() as f64) as f32;
    }
    heard.wobble = wobble(&pitches) as f32;
    // Note starts: flux peaks well above their neighbourhood.
    let flux_peak = frames.iter().map(|f| f.flux).fold(0.0, f64::max);
    let mut onsets = 0_usize;
    for i in 0..frames.len() {
        let lo = i.saturating_sub(8);
        let hi = (i + 9).min(frames.len());
        let local = frames[lo..hi].iter().map(|f| f.flux).sum::<f64>() / (hi - lo) as f64;
        let here = frames[i].flux;
        let top = (lo..hi).all(|j| frames[j].flux <= here);
        if top && here > 1.6 * local && here > 0.05 * flux_peak {
            onsets += 1;
        }
    }
    let beats = (x.len() as f64 / rate / seconds_per_beat).max(1.0e-6);
    heard.onsets = (onsets as f64 / beats) as f32;
    // Level of the last quarter against the first.
    let quarter = (frames.len() / 4).max(1);
    let level = |part: &[Frame]| {
        let e = part.iter().map(|f| f.rms).sum::<f64>() / part.len().max(1) as f64;
        20.0 * e.max(1.0e-9).log10()
    };
    if frames.len() >= 4 {
        heard.slope_db =
            (level(&frames[frames.len() - quarter..]) - level(&frames[..quarter])) as f32;
    }
    heard.beats = beat_bands(frames, rate, hop, seconds_per_beat);
    heard
}

/// Mean distance of held pitches from their neighbourhood's middle, semitones.
fn wobble(pitches: &[Option<f64>]) -> f64 {
    let mut total = 0.0;
    let mut count = 0_u32;
    for i in 3..pitches.len().saturating_sub(3) {
        let around: Option<Vec<f64>> = pitches[i - 3..=i + 3].iter().copied().collect();
        let Some(mut around) = around else {
            continue;
        };
        let here = around[3];
        around.sort_by(f64::total_cmp);
        let middle = around[3];
        // A different note, not a wander.
        if (here - middle).abs() < 1.5 {
            total += (here - middle).abs();
            count += 1;
        }
    }
    if count == 0 {
        0.0
    } else {
        total / f64::from(count)
    }
}

/// Energy per beat in [`BANDS`] bands (square roots, so loud bands do not drown the rest).
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "frame indices"
)]
fn beat_bands(frames: &[Frame], rate: f64, hop: usize, seconds_per_beat: f64) -> Vec<[f32; BANDS]> {
    let frames_per_beat = seconds_per_beat * rate / hop as f64;
    if frames_per_beat < 1.0 {
        return Vec::new();
    }
    let beats = (frames.len() as f64 / frames_per_beat).floor() as usize;
    (0..beats)
        .map(|b| {
            let lo = (b as f64 * frames_per_beat) as usize;
            let hi = (((b + 1) as f64 * frames_per_beat) as usize).min(frames.len());
            let mut bands = [0.0_f32; BANDS];
            for f in &frames[lo..hi.max(lo + 1).min(frames.len())] {
                for (b, e) in bands.iter_mut().zip(f.bands) {
                    *b += e as f32;
                }
            }
            bands.map(f32::sqrt)
        })
        .collect()
}
