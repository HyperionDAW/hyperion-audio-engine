//! Is there wind in a recording, and how strong is it? Wind is a noise with a smooth spectrum
//! that lasts between 12 and 90 Hz, where a voice has nothing. A bass drum or a bass note is as
//! low, but fills only a part of that range or leaves it between two notes.

use super::noise::{analyse_frames, percentile};
use super::ops::default_stft_for;
use super::stft::StftLayout;
use super::{Job, SpectralError, smooth_step};

/// Three bands, in Hz, whose least level is the level of the wind.
const LEVEL_BANDS: [(f64, f64); 3] = [(12.0, 25.0), (25.0, 42.0), (42.0, 65.0)];
/// Half octaves, in Hz, whose levels show whether the spectrum is smooth.
const HALF_OCTAVES: [(f64, f64); 5] = [
    (18.0, 25.0),
    (25.0, 34.0),
    (34.0, 46.0),
    (46.0, 65.0),
    (65.0, 90.0),
];
const BANDS: usize = LEVEL_BANDS.len() + HALF_OCTAVES.len();
/// The mean of the logarithm of a noise's power lies this many dB under its mean power.
const LOG_MEAN_DB: f32 = 2.5;
/// Largest fall of wind from one band to the next, in dB.
const FALL_DB: f32 = 12.0;
/// The level that wind keeps up is the one it has or passes in four fifths of this time around
/// a frame, in seconds.
const LASTING_SECONDS: f64 = 5.0;
/// Percent of that time which may lie under the level.
const LASTING_PERCENT: usize = 20;
/// Level of the wind in a band of 50 Hz against the loudness of the recording, in dB: under the
/// first it counts as part of the sound (a room's own rumble), from the second on as wind.
const PRESENT_DB: (f32, f32) = (-35.5, -33.0);
/// How far the half octaves may lie from a falling line, in dB: up to the first the spectrum is
/// smooth, from the second on it is not wind.
const ROUGH_DB: (f32, f32) = (7.5, 10.0);
/// Wind found surely at one place is looked for this far around it, in seconds.
const REACH_SECONDS: f64 = 5.0;

/// The wind of one channel over long frames, in dB of power per sample of white noise.
struct LowEnd {
    /// Levels of all bands, `BANDS` per frame.
    bands: Vec<f32>,
    /// Frames that lie in the sound (not over an end or in digital silence).
    held: Vec<usize>,
    /// Level of the wind in the frame, if there is any.
    level: Vec<f32>,
}

/// What [`find_wind`] found in a recording.
pub(super) struct WindFound {
    layout: StftLayout,
    /// 0..=1 for each long frame: how surely there is wind, all channels together.
    presence: Vec<f32>,
    /// The level of the wind per channel and long frame, as the natural logarithm of the power
    /// per sample.
    level: Vec<Vec<f32>>,
}

impl WindFound {
    /// Whether there is wind anywhere.
    pub(super) fn any(&self) -> bool {
        self.presence.iter().any(|p| *p > 0.0)
    }

    /// The share of the time with wind, 0..=1.
    pub(super) fn share(&self) -> f64 {
        let windy = self.presence.iter().filter(|p| **p > 0.5).count();
        windy as f64 / self.presence.len().max(1) as f64
    }

    /// `values` (one per long frame) at the centre of every frame of `other`.
    fn spread(&self, values: &[f32], other: &StftLayout, frames: usize) -> Vec<f32> {
        let centre = |l: &StftLayout, f: usize| l.frame_start(f) as f64 + l.size() as f64 * 0.5;
        let hop = self.layout.hop() as f64;
        let last = values.len().saturating_sub(1);
        (0..frames)
            .map(|f| {
                let at = (centre(other, f) - centre(&self.layout, 0)) / hop;
                let at = at.clamp(0.0, last as f64);
                let i = at as usize;
                let value = |i: usize| values.get(i.min(last)).copied().unwrap_or(0.0);
                value(i) + (value(i + 1) - value(i)) * (at - i as f64) as f32
            })
            .collect()
    }

    /// How surely there is wind in each of `frames` frames of `other`.
    pub(super) fn presence_at(&self, other: &StftLayout, frames: usize) -> Vec<f32> {
        self.spread(&self.presence, other, frames)
    }

    /// The level of the wind in `channel` in each of `frames` frames of `other`, as the natural
    /// logarithm of the power per sample.
    pub(super) fn level_at(&self, channel: usize, other: &StftLayout, frames: usize) -> Vec<f32> {
        self.spread(&self.level[channel], other, frames)
    }
}

/// The share of samples of `x` in the frame at `start` that are not zero.
fn filled(x: &[f32], start: i64, size: usize) -> f64 {
    let from = start.max(0) as usize;
    let to = ((start + size as i64).max(0) as usize).min(x.len());
    if from >= to {
        return 0.0;
    }
    x[from..to].iter().filter(|v| v.abs() > 0.0).count() as f64 / size as f64
}

/// The bands of every channel of `audio` in the frames of `layout`.
fn low_ends(
    audio: &[Vec<f32>],
    sample_rate: f64,
    layout: &StftLayout,
    job: &Job<'_>,
) -> Result<Vec<LowEnd>, SpectralError> {
    let bin_hz = layout.bin_hz(1, sample_rate);
    let edges: Vec<(usize, usize)> = LEVEL_BANDS
        .iter()
        .chain(&HALF_OCTAVES)
        .map(|(lo, hi)| {
            let first = (lo / bin_hz).ceil() as usize;
            let end = (hi / bin_hz).ceil() as usize;
            let first = first.min(layout.bins() - 1);
            (first, end.clamp(first + 1, layout.bins()))
        })
        .collect();
    // The energy of a Hann window.
    let scale = 1.0 / (0.375 * layout.size() as f32);
    let mut bands = vec![Vec::new(); audio.len()];
    analyse_frames(audio, usize::MAX, layout, job, |ch, x| {
        for &(a, b) in &edges {
            let sum: f32 = x[a..b]
                .iter()
                .map(|v| (v.norm_sqr() * scale + 1.0e-20).log10())
                .sum();
            bands[ch].push(10.0 * sum / (b - a) as f32 + LOG_MEAN_DB);
        }
    })?;
    Ok(audio
        .iter()
        .zip(bands)
        .map(|(x, bands)| {
            let frames = bands.len() / BANDS;
            let held: Vec<usize> = (0..frames)
                .filter(|&f| filled(x, layout.frame_start(f), layout.size()) > 0.9)
                .collect();
            let lasting = |b: usize| {
                let mut v: Vec<f32> = held.iter().map(|f| bands[f * BANDS + b]).collect();
                percentile(&mut v, LASTING_PERCENT)
            };
            let fall = (0.5 * (lasting(2) - lasting(0))).clamp(-FALL_DB, 0.0);
            let level = bands
                .chunks_exact(BANDS)
                .map(|b| (b[0] + fall).min(b[1]).min(b[2] - fall))
                .collect();
            LowEnd { bands, held, level }
        })
        .collect())
}

/// The loudness of `x` where it sounds, in dB: the mean power of the blocks of 0.1 s within
/// 40 dB of the loudest.
fn loudness_db(x: &[f32], sample_rate: f64) -> f32 {
    let block = ((sample_rate / 40.0) as usize).max(1);
    let power: Vec<f32> = x
        .chunks_exact(block)
        .map(|b| b.iter().map(|v| v * v).sum::<f32>() / block as f32)
        .collect();
    let smooth: Vec<f32> = (0..power.len())
        .map(|i| {
            let (a, b) = (i.saturating_sub(2), (i + 2).min(power.len()));
            0.25 * power[a..b].iter().sum::<f32>()
        })
        .collect();
    let least = 1.0e-4 * smooth.iter().copied().fold(0.0f32, f32::max);
    let (mut sum, mut count) = (0.0f64, 0usize);
    for &p in smooth.iter().filter(|p| **p > least) {
        sum += f64::from(p);
        count += 1;
    }
    (10.0 * (sum / count.max(1) as f64 + 1.0e-20).log10()) as f32
}

/// How far the levels of neighbouring bands are from a line that stays level or falls like
/// wind, in dB from the lowest to the highest.
fn roughness(levels: &[f32]) -> f32 {
    let middle = 0.5 * (levels.len() as f32 - 1.0);
    let place = |i: usize| i as f32 - middle;
    let lever: f32 = (0..levels.len()).map(|i| place(i) * place(i)).sum();
    let slope: f32 = levels
        .iter()
        .enumerate()
        .map(|(i, l)| l * place(i))
        .sum::<f32>()
        / lever.max(1.0e-6);
    // Half octaves fall half as much as the wider bands.
    let slope = slope.clamp(-0.5 * FALL_DB, 0.0);
    let (mut low, mut high) = (f32::INFINITY, f32::NEG_INFINITY);
    for (i, l) in levels.iter().enumerate() {
        let off = l - slope * place(i);
        low = low.min(off);
        high = high.max(off);
    }
    high - low
}

/// A ramp from 0 at `from` to 1 at `to`.
fn ramp(x: f32, (from, to): (f32, f32)) -> f32 {
    smooth_step((x - from) / (to - from))
}

/// How surely wind lasts around each frame of `low`, 0..=1. `loudness` is that of the channel,
/// for a band of 50 Hz.
fn lasting_wind(low: &LowEnd, loudness: f32, frame_seconds: f64) -> Vec<f32> {
    let frames = low.level.len();
    let mut strong = vec![0.0f32; frames];
    if low.held.is_empty() {
        return strong;
    }
    let half = (0.5 * LASTING_SECONDS / frame_seconds).round() as usize;
    let size = (2 * half + 1).min(low.held.len());
    let mut sure = vec![0.0f32; frames];
    let mut v = Vec::with_capacity(size);
    for k in 0..frames {
        // The window keeps its length at the ends.
        let at = low.held.partition_point(|&f| f < k);
        let first = at.saturating_sub(half).min(low.held.len() - size);
        let around = &low.held[first..first + size];
        v.clear();
        v.extend(around.iter().map(|&f| low.level[f]));
        strong[k] = ramp(percentile(&mut v, LASTING_PERCENT) - loudness, PRESENT_DB);
        if strong[k] > 0.0 {
            let mut levels = [0.0f32; HALF_OCTAVES.len()];
            for (b, l) in levels.iter_mut().enumerate() {
                v.clear();
                v.extend(
                    around
                        .iter()
                        .map(|&f| low.bands[f * BANDS + LEVEL_BANDS.len() + b]),
                );
                *l = percentile(&mut v, LASTING_PERCENT);
            }
            sure[k] = strong[k] * (1.0 - ramp(roughness(&levels), ROUGH_DB));
        }
    }
    let reach = (REACH_SECONDS / frame_seconds).round() as usize;
    (0..frames)
        .map(|k| {
            let near = &sure[k.saturating_sub(reach)..(k + reach + 1).min(frames)];
            strong[k] * near.iter().copied().fold(0.0f32, f32::max)
        })
        .collect()
}

/// Looks for wind in `audio`.
///
/// # Errors
/// Cancellation and STFT errors.
pub(super) fn find_wind(
    audio: &[Vec<f32>],
    sample_rate: f64,
    job: &Job<'_>,
) -> Result<WindFound, SpectralError> {
    // Windows of 0.34 s: long enough for 12 Hz.
    let layout = default_stft_for(sample_rate, 3);
    let frame_seconds = layout.hop() as f64 / sample_rate;
    let lows = low_ends(audio, sample_rate, &layout, job)?;
    let narrow = (10.0 * (100.0 / sample_rate).log10()) as f32;
    let mut presence = vec![0.0f32; lows.iter().map(|l| l.level.len()).max().unwrap_or(0)];
    for (x, low) in audio.iter().zip(&lows) {
        let loudness = loudness_db(x, sample_rate) - narrow;
        for (all, p) in presence
            .iter_mut()
            .zip(lasting_wind(low, loudness, frame_seconds))
        {
            *all = all.max(p);
        }
    }
    let nepers = core::f32::consts::LN_10 / 10.0;
    let level = lows
        .into_iter()
        .map(|low| low.level.into_iter().map(|l| l * nepers).collect())
        .collect();
    Ok(WindFound {
        layout,
        presence,
        level,
    })
}

/// Range of the fundamental that [`voice_pitch`] looks for, in Hz.
const PITCH_HZ: (f64, f64) = (60.0, 450.0);
/// The partials it is found from, in Hz: above most of the wind.
const PARTIALS_HZ: (f64, f64) = (180.0, 1500.0);
/// Step between two tried fundamentals.
const PITCH_STEP: f64 = 1.008;
/// A lower fundamental that explains the partials this well against the best one is taken.
const LOWER_PITCH: f32 = 0.6;

/// Bins of a spectrum that [`voice_pitch`] reads.
pub(super) fn pitch_bins(bin_hz: f64, bins: usize) -> usize {
    ((PARTIALS_HZ.1 / bin_hz) as usize + 3).min(bins)
}

/// The fundamental in Hz of the partials in `magnitude`, and how far they stand out of the
/// space between them, in means of the spectrum. `None` without any.
pub(super) fn voice_pitch(magnitude: &[f32], bin_hz: f64) -> Option<(f64, f32)> {
    let (from, to) = PARTIALS_HZ;
    let at = |hz: f64| -> f32 {
        let p = hz / bin_hz;
        let i = p as usize;
        match (magnitude.get(i), magnitude.get(i + 1)) {
            (Some(a), Some(b)) => a + (b - a) * (p - i as f64) as f32,
            _ => 0.0,
        }
    };
    let range = (from / bin_hz) as usize..((to / bin_hz) as usize).min(magnitude.len());
    let count = range.len().max(1) as f32;
    let mean = magnitude.get(range)?.iter().sum::<f32>() / count + 1.0e-9;
    let mut tried: Vec<(f64, f32)> = Vec::new();
    let mut f = PITCH_HZ.0;
    while f <= PITCH_HZ.1 {
        let (mut sum, mut partials) = (0.0f32, 0usize);
        let mut k = (from / f).ceil().max(1.0);
        while (k + 0.5) * f < to {
            sum += at(k * f) - 0.5 * (at((k + 0.5) * f) + at((k - 0.5) * f));
            partials += 1;
            k += 1.0;
        }
        let stands = if partials >= 3 {
            sum / partials as f32
        } else {
            0.0
        };
        tried.push((f, stands));
        f *= PITCH_STEP;
    }
    let best = tried.iter().map(|t| t.1).fold(0.0f32, f32::max);
    if best <= 0.0 {
        return None;
    }
    let mut i = tried.iter().position(|t| t.1 >= LOWER_PITCH * best)?;
    while i + 1 < tried.len() && tried[i + 1].1 > tried[i].1 {
        i += 1;
    }
    Some((tried[i].0, tried[i].1 / mean))
}

/// The power that the low partials of a voice of pitch `hz` probably have: the geometric mean
/// of its first four partials above the wind.
pub(super) fn partial_power(magnitude: &[f32], hz: f64, bin_hz: f64) -> f32 {
    let mut k = (PARTIALS_HZ.0 / hz).ceil().max(1.0);
    let (mut sum, mut count) = (0.0f32, 0usize);
    while count < 4 && k * hz < PARTIALS_HZ.1 {
        let m = magnitude
            .get((k * hz / bin_hz + 0.5) as usize)
            .copied()
            .unwrap_or(0.0);
        sum += (m * m + 1.0e-12).ln();
        count += 1;
        k += 1.0;
    }
    (sum / count.max(1) as f32).exp()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use super::*;
    use crate::random::XorShift32;

    const SR: f64 = 48_000.0;
    const TAU: f64 = core::f64::consts::TAU;

    /// The largest presence of wind in `x`.
    fn presence(x: &[f32]) -> f32 {
        let found = find_wind(&[x.to_vec()], SR, &Job::new()).unwrap();
        found.presence.iter().copied().fold(0.0f32, f32::max)
    }

    /// Low noise that swells and falls.
    fn gusts(seconds: usize, amount: f32) -> Vec<f32> {
        let mut r = XorShift32::new(7);
        let mut low = 0.0f32;
        (0..seconds * SR as usize)
            .map(|i| {
                low += 0.02 * (r.next_bipolar() - low);
                let gust = 1.0 + 0.7 * (TAU * 0.7 * i as f64 / SR).sin() as f32;
                amount * low * gust
            })
            .collect()
    }

    /// Bass drums twice a second, with a long tail at 45 Hz.
    fn drums(seconds: usize) -> Vec<f32> {
        (0..seconds * SR as usize)
            .map(|i| {
                let t = (i % (SR as usize / 2)) as f64 / SR;
                let sweep = 45.0 * t + 2.0 * (1.0 - (-30.0 * t).exp());
                (0.6 * (TAU * sweep).sin() * (-6.0 * t).exp()) as f32
            })
            .collect()
    }

    #[test]
    fn wind_is_found_and_bass_drums_are_not_wind() {
        assert_eq!(presence(&gusts(4, 1.0)), 1.0);
        assert_eq!(presence(&drums(4)), 0.0);
        let both: Vec<f32> = drums(4)
            .iter()
            .zip(gusts(4, 1.0))
            .map(|(a, b)| 0.2 * a + b)
            .collect();
        assert!(presence(&both) > 0.5);
        assert_eq!(presence(&[]), 0.0);
        assert_eq!(presence(&vec![0.0; 48_000]), 0.0);
    }

    #[test]
    fn the_pitch_of_a_voice_is_found_from_its_upper_partials() {
        let bin_hz = SR / 4096.0;
        // Partials of 110 Hz in three bins each; the lowest one is hidden.
        let mut x = vec![0.1f32; 200];
        for k in 2..14 {
            let b = (f64::from(k) * 110.0 / bin_hz + 0.5) as usize;
            x[b] = 4.0;
            x[b - 1] = 2.0;
            x[b + 1] = 2.0;
        }
        let (hz, stands) = voice_pitch(&x, bin_hz).unwrap();
        assert!((hz / 110.0 - 1.0).abs() < 0.03, "{hz}");
        assert!(stands > 1.0, "{stands}");
        assert!(partial_power(&x, hz, bin_hz) > 4.0);
        assert!(voice_pitch(&[0.0; 200], bin_hz).is_none());
    }
}
