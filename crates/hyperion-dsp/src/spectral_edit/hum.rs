//! Mains hum removal: finds the hum's fundamental (or takes 50/60 Hz or a custom value),
//! follows the common phase of its harmonics, estimates each harmonic's own level and phase
//! over seconds and subtracts that estimate.
//!
//! A notch takes out whatever sounds near a harmonic, programme included. The subtraction only
//! takes out what stands still there: the audio is shifted down by each harmonic's frequency,
//! and a robust local mean (Cauchy weights, iterated) of the result ignores the notes and
//! syllables that pass over the hum. A harmonic with no such steady line is left alone. A buzz
//! has steady lines far above the chosen harmonics; they are followed upwards as far as they go.

use core::f64::consts::TAU;

use fearless_simd::{Simd, dispatch, f64x8, prelude::*};
use realfft::num_complex::Complex64;

use crate::ops;

use super::noise::analyse_frames;
use super::repair::smooth_bins;
use super::stft::{EditWindow, StftLayout};
use super::threads::on_threads;
use super::{Job, SpectralError};

/// Hum fundamentals the detector searches, in Hz.
pub const DETECT_RANGE_HZ: (f64, f64) = (40.0, 70.0);
/// Below this confidence (0..=1) the detector's own frequency is not looked at.
pub const MIN_CONFIDENCE: f64 = 0.05;
/// Seconds of audio the long-window spectrum looks at.
const ANALYSIS_SECONDS: f64 = 30.0;
/// Harmonics the detector scores.
const SCORED_HARMONICS: u32 = 8;
/// Baseline smoothing of the log spectrum, in bins either side.
const BASELINE_RADIUS: usize = 24;
/// Harmonics are treated up to this fraction of the sample rate.
const MAX_NOTCH_FRACTION: f64 = 0.45;
/// Where in the sorted per-frame levels of a bin its "always there" level is read (0.2: a
/// tone must sound in 80 % of the analysis frames to count as hum).
const PERSIST_PERCENTILE: f64 = 0.2;
/// Length of the short blocks the shifted-down audio is summed in, in seconds. Everything after
/// that works on these blocks.
const BLOCK_SECONDS: f64 = 0.01;
/// Blocks that one thread takes at a time (3 s).
const TOGETHER: usize = 300;
/// Harmonics that are worked on together.
const LANES: usize = 8;
/// Blocks from one hum frame to the next.
const FRAME_BLOCKS: usize = 8;
/// Blocks in a hum frame's Hann window (four frame hops: ±6 Hz around a harmonic).
const WINDOW_BLOCKS: usize = 32;
/// Frames with less of their window than this inside the audio say nothing about the hum.
const MIN_COVER: f64 = 0.1;
/// Averaging time of the steadiness test, in seconds.
const LINE_SECONDS: f64 = 3.0;
/// A frame agrees with a harmonic's steady line when it lies within half the line's level
/// (this is the square of that).
const AGREEMENT: f64 = 0.25;
/// Share of agreeing frames that makes a harmonic part of the hum. Real hum under speech or
/// music gives 0.3 to 1.0; notes, speech, drums and noise stay under 0.2 almost everywhere.
const LINE_SHARE: f64 = 0.25;
/// Share of agreeing frames one of the three lowest harmonics needs before there is any hum.
const HUM_SHARE: f64 = 0.35;
/// A single line is only hum when it agrees this often.
const LONE_LINE_SHARE: f64 = 0.75;
/// The lowest harmonics: hum always has one of these, and a steady note rarely sits on them.
const LOW_ORDER: u32 = 3;
/// Offsets of the phase tried in every frame, evenly over one turn of the fundamental.
const OFFSETS: usize = 60;
/// Most offsets that the phase may move by from one frame to the next, and what one costs.
const OFFSET_STEPS: (usize, f64) = (2, 0.5);
/// Length of the stretch that the level of every harmonic is learned from first, in seconds.
const LEARN_SECONDS: f64 = 2.0;
/// Harmonics above the chosen ones are looked at in groups of this many, ...
const GROUP: usize = 8;
/// ... and this many steady lines in a group mean that the hum goes on there.
const GROUP_LINES: usize = 3;
/// Share of agreeing frames that a line above the chosen harmonics needs.
const HIGHER_SHARE: f64 = 0.35;
/// Such a line has at least and at most this many times the level of the loudest one in the group
/// below: a louder one is a note, a quieter one is rounding.
const HIGHER_LEVELS: (f64, f64) = (0.001, 3.0);

/// Settings of [`dehum`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DehumOptions {
    /// Fundamental in Hz; `None` detects it.
    pub fundamental: Option<f64>,
    /// Harmonics to remove (fundamental included).
    pub harmonics: u32,
    /// Reduction of the fundamental, in dB.
    pub depth_db: f32,
    /// How narrow the removal is: each harmonic's level and phase are averaged over `q / 20`
    /// seconds (0.25 to 20), so a high value touches the programme least and a low one follows
    /// a hum that changes quickly.
    pub q: f32,
    /// 0..=1: the depth falls linearly by this fraction from the first to the last harmonic.
    pub slope: f32,
    /// Remove only the harmonics with a steady line, and none if there is no hum.
    pub track: bool,
    /// Odd harmonics only.
    pub odd_only: bool,
    /// With `track`: go on above `harmonics` as long as steady lines of the same hum are there.
    pub higher: bool,
}

impl Default for DehumOptions {
    fn default() -> Self {
        Self {
            fundamental: None,
            harmonics: 12,
            depth_db: 40.0,
            q: 60.0,
            slope: 0.0,
            track: true,
            odd_only: false,
            higher: true,
        }
    }
}

/// What [`dehum`] did.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DehumReport {
    /// The fundamental used (its mean over the audio), in Hz.
    pub fundamental: f64,
    /// Harmonics removed.
    pub notched: u32,
}

/// Why de-hum could not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DehumError {
    /// Detection found no hum; the user picks 50 or 60 Hz.
    NoHumFound,
    /// Cancelled, or an STFT error.
    Spectral(SpectralError),
}

impl From<SpectralError> for DehumError {
    fn from(e: SpectralError) -> Self {
        Self::Spectral(e)
    }
}

impl core::fmt::Display for DehumError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NoHumFound => f.write_str(
                "no steady hum was found, so the audio was left unchanged (to force a notch, \
                 choose 50 Hz or 60 Hz and turn Track harmonics off)",
            ),
            Self::Spectral(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for DehumError {}

/// Long-window log-magnitude spectrum and how far each bin persistently stands out.
struct HumSpectrum {
    /// Mean log magnitude (for the exact peak position).
    log_mag: Vec<f32>,
    /// Rise above the local spectrum that holds in nearly every frame (log units, ≥ 0).
    rise: Vec<f32>,
    bin_hz: f64,
}

impl HumSpectrum {
    fn analyse(audio: &[Vec<f32>], sample_rate: f64, job: &Job<'_>) -> Result<Self, SpectralError> {
        let order = if sample_rate > 64_000.0 { 16 } else { 15 };
        let layout = StftLayout::for_resolution(
            order.min(super::stft::MAX_ORDER),
            2,
            EditWindow::BlackmanHarris,
        );
        let len = (sample_rate * ANALYSIS_SECONDS) as usize;
        let mut sum = vec![0.0f64; layout.bins()];
        let mut counted = 0usize;
        // Per frame: how far each bin stands above that frame's own smoothed spectrum.
        let mut rises: Vec<Vec<f32>> = Vec::new();
        let mut levels = vec![0.0f32; layout.bins()];
        analyse_frames(audio, len, &layout, job, |_, x| {
            for ((level, s), v) in levels.iter_mut().zip(&mut sum).zip(x) {
                *level = v.norm();
                *s += f64::from(*level);
            }
            counted += 1;
            // Digital silence says nothing about hum (a gap between takes).
            if levels.iter().all(|v| *v < 1.0e-9) {
                return;
            }
            let log: Vec<f32> = levels.iter().map(|v| (v + 1.0e-12).ln()).collect();
            let mut base = log.clone();
            smooth_bins(&mut base, BASELINE_RADIUS);
            rises.push(log.iter().zip(&base).map(|(l, b)| l - b).collect());
        })?;
        let log_mag: Vec<f32> = sum
            .iter()
            .map(|s| ((s / counted.max(1) as f64) as f32 + 1.0e-12).ln())
            .collect();
        // Hum is there all the time; a note of a melody comes and goes. 1.x (and early 2.0 builds)
        // judged the averaged spectrum, so the notes of a hum-free melody stood out like
        // hum harmonics and got notched (alternate notes cut on a sine melody). A bin now
        // counts by its rise at the PERSIST_PERCENTILE point over the frames: a tone must
        // stand out in nearly every frame, and music over the hum does not hide it.
        let pick = (rises.len().saturating_sub(1) as f64 * PERSIST_PERCENTILE) as usize;
        let mut column = vec![0.0f32; rises.len()];
        let rise: Vec<f32> = (0..layout.bins())
            .map(|b| {
                for (c, f) in column.iter_mut().zip(&rises) {
                    *c = f[b];
                }
                if column.is_empty() {
                    0.0
                } else {
                    column
                        .select_nth_unstable_by(pick, f32::total_cmp)
                        .1
                        .max(0.0)
                }
            })
            .collect();
        Ok(Self {
            log_mag,
            rise,
            bin_hz: sample_rate / layout.size() as f64,
        })
    }

    fn at(v: &[f32], pos: f64) -> Option<f32> {
        if pos < 0.0 {
            return None;
        }
        let i = pos.floor() as usize;
        let (a, b) = (*v.get(i)?, *v.get(i + 1)?);
        Some(a + (b - a) * (pos - i as f64) as f32)
    }

    /// How far the spectrum at `hz` stands above its baseline in nearly every frame
    /// (natural log units, ≥ 0).
    fn prominence(&self, hz: f64) -> f32 {
        Self::at(&self.rise, hz / self.bin_hz).unwrap_or(0.0)
    }

    fn score(&self, f0: f64) -> f64 {
        (1..=SCORED_HARMONICS)
            .map(|h| f64::from(self.prominence(f0 * f64::from(h))) / f64::from(h).sqrt())
            .sum()
    }

    /// The fundamental with the best harmonic score and its confidence (0..=1).
    fn detect(&self) -> (f64, f64) {
        let best_in = |lo: f64, hi: f64, step: f64, start: (f64, f64)| {
            let steps = ((hi - lo) / step).round() as usize;
            (0..=steps).fold(start, |best, i| {
                let f = lo + i as f64 * step;
                let s = self.score(f);
                if s > best.1 { (f, s) } else { best }
            })
        };
        let coarse = best_in(DETECT_RANGE_HZ.0, DETECT_RANGE_HZ.1, 0.02, (0.0, 0.0));
        let (f, s) = best_in(coarse.0 - 0.05, coarse.0 + 0.05, 0.002, coarse);
        // The score peaks on bin centres; the fundamental's own peak gives the exact value.
        let f = self.locate(f).unwrap_or(f);
        (f, (s / 12.0).clamp(0.0, 1.0))
    }

    /// The exact frequency near `hz` (the most persistent bin within ±1.2 %, parabolic peak
    /// of the mean spectrum) if it stands at least 6 dB above the local spectrum in nearly
    /// every frame.
    fn locate(&self, hz: f64) -> Option<f64> {
        let pos = hz / self.bin_hz;
        let span = ((pos * 0.012).ceil() as usize).max(2);
        let centre = pos.round() as usize;
        let lo = centre.saturating_sub(span).max(1);
        let hi = (centre + span).min(self.log_mag.len().saturating_sub(2));
        let peak = (lo..=hi).max_by(|a, b| self.rise[*a].total_cmp(&self.rise[*b]))?;
        if self.rise[peak] <= core::f32::consts::LN_2 {
            return None;
        }
        let (l, c, r) = (
            self.log_mag[peak - 1],
            self.log_mag[peak],
            self.log_mag[peak + 1],
        );
        let den = l - 2.0 * c + r;
        let delta = if den.abs() > 1e-12 {
            (0.5 * (l - r) / den).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        Some((peak as f64 + f64::from(delta)) * self.bin_hz)
    }
}

impl HumSpectrum {
    /// The best scoring frequency within 0.5 Hz of the mains frequency `mains`: a loud bass
    /// can win the full search while the hum is still there.
    fn near_mains(&self, mains: f64) -> f64 {
        (0..=50)
            .map(|i| mains - 0.5 + 0.02 * f64::from(i))
            .fold((mains, 0.0), |best, f| {
                let s = self.score(f);
                if s > best.1 { (f, s) } else { best }
            })
            .0
    }
}

/// Three running means of `2 * radius + 1` values in a row (close to a Gaussian), with zeros
/// beyond the ends. All `N` columns are smoothed together. Where no value reaches, the result
/// is exactly zero: what a running sum leaves behind there is rounding, not signal.
fn smooth<const N: usize>(v: &mut [[f64; N]], radius: usize) {
    let radius = radius.max(1);
    let pad = 3 * radius;
    let scale = 1.0 / (2 * radius + 1) as f64;
    let len = v.len() + 2 * pad;
    let mut from = vec![[0.0f64; N]; len];
    from[pad..pad + v.len()].copy_from_slice(v);
    let mut to = vec![[0.0f64; N]; len];
    for _ in 0..3 {
        let mut sum = [0.0f64; N];
        for x in &from[..radius] {
            for (s, x) in sum.iter_mut().zip(x) {
                *s += x;
            }
        }
        for i in 0..len {
            for c in 0..N {
                if i + radius < len {
                    sum[c] += from[i + radius][c];
                }
                if i > radius {
                    sum[c] -= from[i - radius - 1][c];
                }
                to[i][c] = sum[c] * scale;
            }
        }
        core::mem::swap(&mut from, &mut to);
    }
    let kept = v.len();
    v.copy_from_slice(&from[pad..pad + kept]);
    for c in 0..N {
        let least = 1.0e-12 * v.iter().fold(0.0f64, |m, x| m.max(x[c].abs()));
        for x in v.iter_mut().filter(|x| x[c].abs() <= least) {
            x[c] = 0.0;
        }
    }
}

/// The [`smooth`] radius whose spread is `sigma` values.
fn radius_for(sigma: f64) -> usize {
    ((((4.0 * sigma * sigma + 1.0).sqrt() - 1.0) * 0.5).round() as usize).max(1)
}

/// The value at `share` (0..=1) of the sorted `v`; 0 for an empty slice.
fn quantile(v: &[f64], share: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut sorted = v.to_vec();
    let k = ((v.len() - 1) as f64 * share).round() as usize;
    *sorted.select_nth_unstable_by(k, f64::total_cmp).1
}

/// The spread the robust weights are measured in: the quiet end of `v`, never far below its
/// mean, over the frames that hold audio.
fn spread(v: &[f64], cover: &[f64]) -> f64 {
    let held: Vec<f64> = v
        .iter()
        .zip(cover)
        .filter(|(_, c)| **c > MIN_COVER)
        .map(|(v, _)| *v)
        .collect();
    let mean = held.iter().sum::<f64>() / held.len().max(1) as f64;
    quantile(&held, 0.3).max(1.0e-4 * mean) + 1.0e-20
}

/// A robust local mean of one harmonic's frames.
struct Line {
    /// The steady part, per frame.
    mean: Vec<Complex64>,
    /// Squared distance of each frame from it.
    distance: Vec<f64>,
    /// How much each frame counts (Cauchy weight).
    weight: Vec<f64>,
}

impl Line {
    /// Fits the mean over about `seconds` in `rounds` reweighted passes. `cover` is the share
    /// of each frame's window that lies inside the audio.
    fn fit(z: &[Complex64], cover: &[f64], seconds: f64, frame_rate: f64, rounds: usize) -> Self {
        let radius = radius_for(0.5 * seconds * frame_rate);
        let mut mean = vec![Complex64::default(); z.len()];
        let mut distance = vec![0.0f64; z.len()];
        let mut weight = vec![0.0f64; z.len()];
        let mut sums = vec![[0.0f64; 3]; z.len()];
        // The first pass weighs by level alone (the mean is still zero): the quiet frames, where
        // the hum is on its own, count most.
        for round in 0..=rounds + 1 {
            for ((d, z), m) in distance.iter_mut().zip(z).zip(&mean) {
                *d = (z - m).norm_sqr();
            }
            let q = spread(&distance, cover);
            for ((w, d), c) in weight.iter_mut().zip(&distance).zip(cover) {
                *w = c / (d + q);
            }
            if round > rounds {
                break;
            }
            for ((s, z), w) in sums.iter_mut().zip(z).zip(&weight) {
                *s = [w * z.re, w * z.im, *w];
            }
            smooth(&mut sums, radius);
            for (m, s) in mean.iter_mut().zip(&sums) {
                // No frame with audio in reach: there is no line to speak of.
                *m = if s[2] > 0.0 {
                    Complex64::new(s[0] / s[2], s[1] / s[2])
                } else {
                    Complex64::default()
                };
            }
        }
        Self {
            mean,
            distance,
            weight,
        }
    }

    /// The mean of `rate(distance, squared level)` over the frames that hold audio.
    fn average(&self, cover: &[f64], rate: impl Fn(f64, f64) -> f64) -> f64 {
        let (mut sum, mut held) = (0.0f64, 0usize);
        for ((d, m), c) in self.distance.iter().zip(&self.mean).zip(cover) {
            if *c > MIN_COVER {
                sum += rate(*d, m.norm_sqr());
                held += 1;
            }
        }
        sum / held.max(1) as f64
    }

    /// Share of the frames that agree with the steady part.
    fn agreement(&self, cover: &[f64]) -> f64 {
        self.average(cover, |d, m| if d < AGREEMENT * m { 1.0 } else { 0.0 })
    }

    /// Like [`agreement`](Self::agreement), but soft and much stricter: tells the better of two
    /// phase tracks.
    fn tightness(&self, cover: &[f64]) -> f64 {
        self.average(cover, |d, m| 1.0 / (1.0 + d / (0.03 * m + 1.0e-20)))
    }

    fn level(&self) -> f64 {
        let levels: Vec<f64> = self.mean.iter().map(|m| m.norm()).collect();
        quantile(&levels, 0.5)
    }
}

/// Where a phase track starts from. Which one is best depends on the programme, so all are
/// tried and the tightest result counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Start {
    /// One frequency for the whole audio: the safest start under speech and loud notes.
    Constant,
    /// The frequency followed over time from all harmonics.
    Drifting,
    /// The same from the lowest harmonics only: a loud steady note near a high harmonic does
    /// not pull the phase.
    DriftingLow,
}

impl Start {
    const ALL: [Self; 3] = [Self::Constant, Self::Drifting, Self::DriftingLow];
}

/// One harmonic in one channel.
struct Row {
    channel: usize,
    order: u32,
    /// The audio shifted down by the harmonic, summed in short overlapping blocks.
    blocks: Vec<Complex64>,
}

/// The harmonics of one candidate fundamental in all channels, shifted down to 0 Hz.
struct Harmonics {
    hz: f64,
    sample_rate: f64,
    block: usize,
    frame_rate: f64,
    window: Vec<f64>,
    rows: Vec<Row>,
    /// How much of each block's window lies inside the audio. Digital silence is outside: a gap
    /// between takes has no hum to learn from.
    block_cover: Vec<f64>,
    /// The same per frame, as a share.
    cover: Vec<f64>,
}

impl Harmonics {
    fn new(
        audio: &[Vec<f32>],
        sample_rate: f64,
        hz: f64,
        orders: &[u32],
        job: &Job<'_>,
    ) -> Result<Self, SpectralError> {
        let block = ((sample_rate * BLOCK_SECONDS).round() as usize).max(1);
        let len = audio.iter().map(Vec::len).max().unwrap_or(0);
        let count = len / block + 2;
        let ramp = 1.0 / block as f64;
        // Channel, group of orders and first block of every part of the work.
        let groups: Vec<&[u32]> = orders.chunks(LANES).collect();
        let mut parts: Vec<(usize, usize, usize)> = Vec::new();
        for (channel, x) in audio.iter().enumerate() {
            for group in 0..groups.len() {
                let firsts = (0..x.len().div_ceil(block)).step_by(TOGETHER);
                parts.extend(firsts.map(|first| (channel, group, first)));
            }
        }
        let sums = on_threads(parts.len(), &mut job.silent(), |i, _| {
            let (channel, group, first) = parts[i];
            let x = &audio[channel][first * block..];
            let turns: Vec<f64> = groups[group]
                .iter()
                .map(|&order| hz * f64::from(order) / sample_rate)
                .collect();
            let x = &x[..x.len().min(TOGETHER * block)];
            Ok(shifted_down(x, first, &turns, block))
        })?;
        let mut rows: Vec<Row> = (0..audio.len())
            .flat_map(|channel| {
                orders.iter().map(move |&order| Row {
                    channel,
                    order,
                    blocks: vec![Complex64::default(); count],
                })
            })
            .collect();
        for (&(channel, group, first), sums) in parts.iter().zip(sums) {
            let rows = &mut rows[channel * orders.len() + group * LANES..];
            for (row, sums) in rows.iter_mut().zip(sums) {
                for (block, sum) in row.blocks[first..].iter_mut().zip(sums) {
                    *block += sum;
                }
            }
        }
        let mut block_cover = vec![0.0f64; count];
        let silent: Vec<bool> = (0..count)
            .map(|k| {
                audio.iter().all(|x| {
                    x.iter()
                        .skip(k * block)
                        .take(block)
                        .all(|v| v.abs() <= f32::MIN_POSITIVE)
                })
            })
            .collect();
        for i in 0..len {
            if silent[i / block] {
                continue;
            }
            let up = (i % block) as f64 * ramp;
            block_cover[i / block] += 1.0 - up;
            block_cover[i / block + 1] += up;
        }
        let window: Vec<f64> = (1..WINDOW_BLOCKS)
            .map(|i| 0.5 - 0.5 * (core::f64::consts::TAU * i as f64 / WINDOW_BLOCKS as f64).cos())
            .collect();
        let mut this = Self {
            hz,
            sample_rate,
            block,
            frame_rate: sample_rate / (block * FRAME_BLOCKS) as f64,
            window,
            rows,
            block_cover,
            cover: Vec::new(),
        };
        let full = this.window.iter().sum::<f64>() * block as f64;
        this.cover = (0..this.frame_count())
            .map(|f| {
                this.window_span(f)
                    .map(|(w, b)| w * this.block_cover[b])
                    .sum::<f64>()
                    / full
            })
            .collect();
        Ok(this)
    }

    fn frame_count(&self) -> usize {
        (self.block_cover.len() - 1) / FRAME_BLOCKS + 1
    }

    /// The window weights of frame `f` and the blocks they fall on.
    fn window_span(&self, f: usize) -> impl Iterator<Item = (f64, usize)> + '_ {
        let centre = f * FRAME_BLOCKS;
        let half = WINDOW_BLOCKS / 2 - 1;
        self.window.iter().enumerate().filter_map(move |(i, w)| {
            let b = (centre + i).checked_sub(half)?;
            (b < self.block_cover.len()).then_some((*w, b))
        })
    }

    /// The level and phase of row `r` in each frame, after turning it back by the fundamental's
    /// extra `phase` (one value per block).
    fn frames(&self, r: usize, phase: &[f64]) -> Vec<Complex64> {
        let row = &self.rows[r];
        let order = f64::from(row.order);
        let turned: Vec<Complex64> = row
            .blocks
            .iter()
            .zip(phase)
            .map(|(z, p)| z * Complex64::cis(-order * p))
            .collect();
        (0..self.frame_count())
            .map(|f| {
                let (mut sum, mut cover) = (Complex64::default(), 0.0f64);
                for (w, b) in self.window_span(f) {
                    sum += turned[b] * w;
                    cover += w * self.block_cover[b];
                }
                sum * (2.0 / cover.max(1.0e-9))
            })
            .collect()
    }

    /// The change of the fundamental's phase from frame to frame, from how the rows `used`
    /// turn between frames.
    fn frequency_track(&self, z: &[Vec<Complex64>], used: &[usize], start: Start) -> Vec<f64> {
        let steps = z.first().map_or(0, |z| z.len().saturating_sub(1));
        let wide = radius_for(self.frame_rate);
        let held: Vec<f64> = self.cover.windows(2).map(|c| c[0].min(c[1])).collect();
        let turns: Vec<Vec<Complex64>> = z
            .iter()
            .map(|z| {
                let raw: Vec<Complex64> = z.windows(2).map(|p| p[1] * p[0].conj()).collect();
                let level: Vec<f64> = raw.iter().map(|d| d.norm()).collect();
                let q = spread(&level, &held);
                // Loud frames are programme; the steps are then weighed by how well they agree
                // with their neighbours over about a second.
                let mut agree: Vec<[f64; 3]> = raw
                    .iter()
                    .zip(&level)
                    .zip(&held)
                    .map(|((d, p), c)| {
                        let w = c * q / (p + q + 1.0e-30).powi(2);
                        [d.re * w, d.im * w, p * w]
                    })
                    .collect();
                let own: Vec<Complex64> =
                    agree.iter().map(|a| Complex64::new(a[0], a[1])).collect();
                smooth(&mut agree, wide);
                own.iter()
                    .zip(&agree)
                    .map(|(d, a)| {
                        let coherence = a[0].hypot(a[1]) / (a[2] + 1.0e-30);
                        d * (coherence * coherence)
                    })
                    .collect()
            })
            .collect();
        let mut track = vec![0.0f64; steps];
        let highest: &[u32] = if start == Start::Constant {
            &[2, 4, 4]
        } else {
            &[2, 2, 4, 4, 8, u32::MAX, u32::MAX]
        };
        let lowest = used.iter().map(|r| self.rows[*r].order).min().unwrap_or(1);
        for limit in highest {
            let mut sums = vec![[0.0f64; 2]; steps];
            for (d, r) in turns.iter().zip(used) {
                let order = self.rows[*r].order;
                if order > (*limit).max(lowest) {
                    continue;
                }
                let h = f64::from(order);
                for ((s, d), t) in sums.iter_mut().zip(d).zip(&track) {
                    let left = d * Complex64::cis(-h * t);
                    s[0] += h * left.im;
                    s[1] += h * h * left.norm();
                }
            }
            if start == Start::Constant {
                let total = sums
                    .iter()
                    .fold([0.0f64; 2], |a, s| [a[0] + s[0], a[1] + s[1]]);
                let step = total[0] / (total[1] + 1.0e-30);
                track.iter_mut().for_each(|t| *t += step);
            } else {
                smooth(&mut sums, radius_for(0.4 * self.frame_rate));
                for (t, s) in track.iter_mut().zip(&sums) {
                    if s[1] > 0.0 {
                        *t += s[0] / (s[1] + 1.0e-30);
                    }
                }
            }
        }
        track
    }

    /// Follows the phase of the fundamental against `hz`, in radians per block.
    fn track(&self, start: Start, job: &Job<'_>) -> Result<Vec<f64>, SpectralError> {
        let mut phase = vec![0.0f64; self.block_cover.len()];
        let mut used: Vec<usize> = (0..self.rows.len())
            .filter(|r| start != Start::DriftingLow || self.rows[*r].order <= LOW_ORDER)
            .collect();
        if used.is_empty() {
            used = (0..self.rows.len()).collect();
        }
        for pass in 0..2 {
            let mut z = Vec::with_capacity(used.len());
            for r in &used {
                job.check()?;
                z.push(self.frames(*r, &phase));
            }
            let mut extra = vec![0.0f64; self.frame_count()];
            if pass == 0 {
                let mut at = 0.0;
                let track = self.frequency_track(&z, &used, start);
                for (e, step) in extra.iter_mut().skip(1).zip(&track) {
                    at += step;
                    *e = at;
                }
            }
            // Then the phase itself, against steady lines over longer and longer times.
            let times: &[f64] = if pass == 0 {
                &[1.0, LINE_SECONDS, 2.0 * LINE_SECONDS]
            } else {
                &[2.0 * LINE_SECONDS, 2.0 * LINE_SECONDS]
            };
            for seconds in times {
                for _ in 0..4 {
                    job.check()?;
                    self.refine_phase(&z, &used, *seconds, &mut extra);
                }
            }
            add_per_block(&mut phase, &extra);
            if pass == 0 {
                let lines = self.steady_rows(&phase, job)?;
                if !lines.is_empty() {
                    used = lines;
                }
            }
        }
        Ok(phase)
    }

    /// One correction of the phase `extra` (per frame) towards the steady lines of `z`.
    fn refine_phase(&self, z: &[Vec<Complex64>], used: &[usize], seconds: f64, extra: &mut [f64]) {
        let mut sums = vec![[0.0f64; 2]; extra.len()];
        for (z, r) in z.iter().zip(used) {
            let h = f64::from(self.rows[*r].order);
            let turned: Vec<Complex64> = z
                .iter()
                .zip(extra.iter())
                .map(|(z, e)| z * Complex64::cis(-h * e))
                .collect();
            let line = Line::fit(&turned, &self.cover, seconds, self.frame_rate, 3);
            for (k, s) in sums.iter_mut().enumerate() {
                let (m, w) = (line.mean[k], line.weight[k]);
                s[0] += w * h * (m.conj() * turned[k]).im;
                s[1] += w * h * h * m.norm_sqr();
            }
        }
        smooth(&mut sums, radius_for(0.25 * self.frame_rate));
        let typical = quantile(&sums.iter().map(|s| s[1]).collect::<Vec<f64>>(), 0.5);
        for (e, s) in extra.iter_mut().zip(&sums) {
            *e += (s[0] / (s[1] + 0.02 * typical + 1.0e-30)).clamp(-0.5, 0.5);
        }
    }

    /// The rows with a steady line, for the second tracking pass. A line far louder than the
    /// lowest ones is a note, and would pull the phase to itself.
    fn steady_rows(&self, phase: &[f64], job: &Job<'_>) -> Result<Vec<usize>, SpectralError> {
        let mut steady = Vec::new();
        for r in 0..self.rows.len() {
            job.check()?;
            let line = Line::fit(
                &self.frames(r, phase),
                &self.cover,
                LINE_SECONDS,
                self.frame_rate,
                6,
            );
            if line.agreement(&self.cover) >= 0.3 {
                steady.push((r, line.level()));
            }
        }
        let low = steady
            .iter()
            .filter(|(r, _)| self.rows[*r].order <= LOW_ORDER)
            .map(|(_, l)| *l)
            .fold(0.0, f64::max);
        Ok(steady
            .into_iter()
            .filter(|(r, l)| self.rows[*r].order <= LOW_ORDER || low <= 0.0 || *l <= 3.0 * low)
            .map(|(r, _)| r)
            .collect())
    }

    /// The phase of `found` without the places where it slipped. Under a loud voice it can move
    /// on by a part of a turn, such as a fifth: then the fifth harmonic still looks steady, and
    /// the others do not. The levels of all harmonics together tell which part of a turn is
    /// right, and the path of least cost through all frames puts it back.
    fn mended(&self, found: &Found, job: &Job<'_>) -> Result<Vec<f64>, SpectralError> {
        let used: Vec<usize> = (0..self.rows.len()).filter(|r| found.rows[*r]).collect();
        let frames = self.frame_count();
        let mut z = Vec::with_capacity(used.len());
        let mut good = vec![0.0f64; frames];
        for r in &used {
            job.check()?;
            let own = self.frames(*r, &found.phase);
            for (g, (z, m)) in good.iter_mut().zip(own.iter().zip(&found.means[*r])) {
                *g += 1.0 / (1.0 + (z - m).norm_sqr() / (0.03 * m.norm_sqr() + 1.0e-20));
            }
            z.push(own);
        }
        let held = |f: usize| self.cover[f] > MIN_COVER;
        // The stretch where the harmonics agree best.
        let half = (LEARN_SECONDS * self.frame_rate) as usize / 2;
        let sum = |k: usize| -> f64 {
            (k - half..=k + half)
                .filter(|f| held(*f))
                .map(|f| good[f])
                .sum()
        };
        let middle = (half..frames.saturating_sub(half))
            .map(|k| (k, sum(k)))
            .fold(
                (0, -1.0),
                |best, now| if now.1 > best.1 { now } else { best },
            )
            .0;
        let mut learn: Vec<f64> = (0..frames)
            .map(|f| {
                let near = middle == 0 || f.abs_diff(middle) <= half;
                f64::from(u8::from(near && held(f)))
            })
            .collect();
        let step = core::f64::consts::TAU / OFFSETS as f64;
        let mut path = vec![0.0f64; frames];
        for _ in 0..3 {
            let mut score = vec![[0.0f64; OFFSETS]; frames];
            for (z, r) in z.iter().zip(&used) {
                job.check()?;
                let h = f64::from(self.rows[*r].order);
                let (level, around) = constant_level(z, &path, h, &learn);
                let turned: Vec<Complex64> = (0..OFFSETS)
                    .map(|j| level * Complex64::cis(h * j as f64 * step))
                    .collect();
                for (f, (s, z)) in score.iter_mut().zip(z).enumerate() {
                    if held(f) {
                        for (s, m) in s.iter_mut().zip(&turned) {
                            *s -= (1.0 + (z - m).norm_sqr() / around).ln();
                        }
                    }
                }
            }
            path = best_path(&score);
            let turns = (quantile(&path, 0.5) / core::f64::consts::TAU).round();
            for p in &mut path {
                *p -= turns * core::f64::consts::TAU;
            }
            for (f, l) in learn.iter_mut().enumerate() {
                *l = f64::from(u8::from(held(f)));
            }
        }
        // The path moves in steps; smooth it, then follow the lines as in `track`.
        let mut smoothed: Vec<[f64; 2]> = path.iter().map(|p| [*p, 1.0]).collect();
        smooth(&mut smoothed, 2);
        let mut extra: Vec<f64> = smoothed.iter().map(|s| s[0] / s[1].max(1.0e-9)).collect();
        for seconds in [LINE_SECONDS, 2.0 * LINE_SECONDS] {
            for _ in 0..4 {
                job.check()?;
                self.refine_phase(&z, &used, seconds, &mut extra);
            }
        }
        let mut phase = found.phase.clone();
        add_per_block(&mut phase, &extra);
        Ok(phase)
    }

    /// Fits a line over `seconds` to every row.
    fn lines(
        &self,
        phase: &[f64],
        seconds: f64,
        job: &Job<'_>,
    ) -> Result<Vec<Line>, SpectralError> {
        /// Rows times blocks from which on more threads are worth starting.
        const WORTH_IT: usize = 10_000;
        let fit = |r: usize, job: &mut Job<'_>| -> Result<Line, SpectralError> {
            job.check()?;
            let z = self.frames(r, phase);
            Ok(Line::fit(&z, &self.cover, seconds, self.frame_rate, 6))
        };
        let (rows, mut job) = (self.rows.len(), job.silent());
        if rows * phase.len() < WORTH_IT {
            return (0..rows).map(|r| fit(r, &mut job)).collect();
        }
        on_threads(rows, &mut job, fit)
    }

    /// Fits every row over `seconds` and decides which harmonics are hum. `detected` is stricter:
    /// nobody said that there is hum at all.
    fn judge(
        &self,
        phase: Vec<f64>,
        seconds: f64,
        detected: bool,
        job: &Job<'_>,
    ) -> Result<Found, SpectralError> {
        let lines = self.lines(&phase, seconds, job)?;
        let shares: Vec<f64> = lines.iter().map(|l| l.agreement(&self.cover)).collect();
        // Per harmonic: the best share over the channels and the level there.
        let mut orders: Vec<(u32, f64, f64)> = Vec::new();
        for ((row, line), share) in self.rows.iter().zip(&lines).zip(&shares) {
            let level = line.level();
            match orders.iter_mut().find(|o| o.0 == row.order) {
                Some(o) if *share > o.1 => *o = (row.order, *share, level),
                Some(_) => {}
                None => orders.push((row.order, *share, level)),
            }
        }
        orders.retain(|o| o.1 >= LINE_SHARE);
        let mut kept: Vec<(u32, f64, f64)> = Vec::new();
        for o in &orders {
            // Higher up a steady line must have neighbours in the series and must not tower
            // over the lines below it: that is a held note, not hum.
            if o.0 > LOW_ORDER {
                let neighbour = orders.iter().any(|n| n.0 != o.0 && n.0.abs_diff(o.0) <= 2);
                let loudest = kept.iter().map(|k| k.2).fold(0.0, f64::max);
                if !neighbour || o.2 > 5.0 * loudest {
                    continue;
                }
            }
            kept.push(*o);
        }
        // A second of audio holds few independent frames, so chance agrees more often there.
        let length = self.block_cover.len() as f64 * BLOCK_SECONDS;
        let needed = HUM_SHARE + 0.6 * (1.0 / length.max(0.1)).powi(2).min(1.0);
        let strong = kept.iter().filter(|k| k.1 >= needed).count();
        let lone = kept.iter().any(|k| k.1 >= LONE_LINE_SHARE);
        let hum = kept.iter().any(|k| k.0 <= LOW_ORDER && k.1 >= needed)
            && (!detected || strong >= 2 || lone);
        if !hum {
            kept.clear();
        }
        // A channel with next to nothing of what another one holds has no hum of its own.
        let rows: Vec<bool> = self
            .rows
            .iter()
            .zip(&lines)
            .zip(&shares)
            .map(|((row, line), share)| {
                *share >= LINE_SHARE
                    && kept
                        .iter()
                        .any(|k| k.0 == row.order && line.level() >= 0.1 * k.2)
            })
            .collect();
        let tightness = lines
            .iter()
            .zip(&rows)
            .filter(|(_, on)| **on)
            .map(|(l, _)| l.tightness(&self.cover))
            .sum();
        let last = self.last_group(&rows, &lines);
        Ok(Found {
            phase,
            means: lines.into_iter().map(|l| l.mean).collect(),
            rows,
            tightness,
            last,
        })
    }

    /// What the harmonics of the last [`GROUP`] orders hold, given which rows are hum.
    fn last_group(&self, on: &[bool], lines: &[Line]) -> LastGroup {
        let mut orders: Vec<u32> = self.rows.iter().map(|r| r.order).collect();
        orders.sort_unstable();
        orders.dedup();
        let last = &orders[orders.len().saturating_sub(GROUP)..];
        let mut found: Vec<u32> = Vec::new();
        let mut level = 0.0f64;
        for ((row, on), line) in self.rows.iter().zip(on).zip(lines) {
            if *on && last.contains(&row.order) {
                found.push(row.order);
                level = level.max(line.level());
            }
        }
        found.sort_unstable();
        found.dedup();
        LastGroup {
            orders: last.len(),
            found: found.len(),
            level,
        }
    }

    /// Subtracts the lines of `parts` along `phase` from their channels.
    fn remove(
        &self,
        parts: &[Part<'_>],
        phase: &[f64],
        audio: &mut [Vec<f32>],
        job: &Job<'_>,
    ) -> Result<(), SpectralError> {
        /// Stretches that are held twice at a time.
        const AT_ONCE: usize = 64;
        let lines: Vec<Vec<Complex64>> =
            parts.iter().map(|part| self.limited(part, phase)).collect();
        // Per channel: the order of each harmonic that goes and its line.
        let own: Vec<Vec<(f64, &[Complex64])>> = (0..audio.len())
            .map(|channel| {
                let rows = parts.iter().map(|part| &self.rows[part.row]);
                rows.zip(&lines)
                    .filter(|(row, _)| row.channel == channel)
                    .map(|(row, line)| (f64::from(row.order), &line[..]))
                    .collect()
            })
            .collect();
        let length = TOGETHER * self.block;
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for (channel, x) in audio.iter().enumerate() {
            if !own[channel].is_empty() {
                let starts = (0..x.len()).step_by(length);
                spans.extend(starts.map(|start| (channel, start)));
            }
        }
        for spans in spans.chunks(AT_ONCE) {
            let without = on_threads(spans.len(), &mut job.silent(), |i, _| {
                let (channel, start) = spans[i];
                let x = &audio[channel][start..];
                let mut x = x[..x.len().min(length)].to_vec();
                for group in own[channel].chunks(LANES) {
                    self.remove_group(group, phase, start / self.block, &mut x);
                }
                Ok(x)
            })?;
            for (&(channel, start), x) in spans.iter().zip(&without) {
                audio[channel][start..start + x.len()].copy_from_slice(x);
            }
        }
        Ok(())
    }

    /// The line of `part`, scaled by its amount. Where the hum stops (a gate, a cut) the mean
    /// still remembers it. It never exceeds what is really there.
    fn limited(&self, part: &Part<'_>, phase: &[f64]) -> Vec<Complex64> {
        let frames = self.frames(part.row, phase);
        let loud: Vec<f64> = frames.iter().map(|z| z.norm()).collect();
        part.mean
            .iter()
            .enumerate()
            .map(|(k, m)| {
                let near = k.saturating_sub(2)..(k + 3).min(loud.len());
                let most = loud[near].iter().copied().fold(0.0, f64::max);
                m * (part.amount * (most / (m.norm() + 1.0e-20)).min(1.0))
            })
            .collect()
    }

    /// Subtracts up to [`LANES`] harmonics, each with its order and its line, from `x`, which
    /// begins at the block `first`.
    fn remove_group(
        &self,
        group: &[(f64, &[Complex64])],
        phase: &[f64],
        first: usize,
        x: &mut [f32],
    ) {
        let silent = |samples: &[f32]| samples.iter().all(|v| v.abs() <= f32::MIN_POSITIVE);
        let at = |line: &[Complex64], b: usize| {
            let f = (b / FRAME_BLOCKS).min(line.len() - 1);
            let next = line[(f + 1).min(line.len() - 1)];
            line[f] + (next - line[f]) * ((b % FRAME_BLOCKS) as f64 / FRAME_BLOCKS as f64)
        };
        let turns = self.hz / self.sample_rate;
        let mut hum = vec![[0.0f64; LANES]; self.block];
        for (k, samples) in (first..).zip(x.chunks_mut(self.block)) {
            if silent(samples) {
                continue;
            }
            let (p, q) = (phase[k], phase[k + 1]);
            let start = TAU * ((k * self.block) as f64 * turns).fract() + p;
            let advance = TAU * turns + (q - p) / self.block as f64;
            let lines = Turning {
                from: pairs(group, |(_, line)| at(line, k)),
                slope: pairs(group, |(_, line)| {
                    (at(line, k + 1) - at(line, k)) / self.block as f64
                }),
                osc: pairs(group, |(order, _)| Complex64::cis(order * start)),
                step: pairs(group, |(order, _)| Complex64::cis(order * advance)),
            };
            let hum = &mut hum[..samples.len()];
            dispatch!(ops::level(), simd => turn_lines(simd, &lines, hum));
            for lane in 0..group.len() {
                if silent(samples) {
                    break;
                }
                for (v, hum) in samples.iter_mut().zip(hum.iter()) {
                    *v = (f64::from(*v) - hum[lane]) as f32;
                }
            }
        }
    }
}

/// A row whose line goes: `mean`, one value per frame, scaled by `amount`.
struct Part<'a> {
    row: usize,
    mean: &'a [Complex64],
    amount: f64,
}

/// The real and the imaginary parts of [`LANES`] values.
type Pairs = [[f64; LANES]; 2];

/// `value` of each of up to [`LANES`] `items`.
fn pairs<T>(items: &[T], value: impl Fn(&T) -> Complex64) -> Pairs {
    let mut out = [[0.0; LANES]; 2];
    for (lane, item) in items.iter().take(LANES).enumerate() {
        let v = value(item);
        (out[0][lane], out[1][lane]) = (v.re, v.im);
    }
    out
}

/// `x`, which begins at the block `first`, shifted down by each of up to [`LANES`] frequencies
/// (`turns` in cycles per sample) and summed in blocks that overlap by half.
fn shifted_down(x: &[f32], first: usize, turns: &[f64], block: usize) -> Vec<Vec<Complex64>> {
    let count = x.len().div_ceil(block) + 1;
    let mut rows = vec![vec![Complex64::default(); count]; turns.len()];
    let step = pairs(turns, |turns| Complex64::cis(-TAU * turns));
    for (k, samples) in x.chunks(block).enumerate() {
        // The exact phase at every block start, then a plain rotation.
        let start = ((first + k) * block) as f64;
        let osc = pairs(turns, |turns| {
            Complex64::cis(-TAU * (start * turns).fract())
        });
        let (falling, rising) =
            dispatch!(ops::level(), simd => shift_block(simd, samples, block, &osc, &step));
        for (lane, row) in rows.iter_mut().enumerate() {
            row[k] += Complex64::new(falling[0][lane], falling[1][lane]);
            row[k + 1] += Complex64::new(rising[0][lane], rising[1][lane]);
        }
    }
    rows
}

/// The sums of `samples` turned by `osc`, which moves on by `step`: with weights that fall from
/// 1 to 0 over the block, and with weights that rise.
#[inline(always)]
fn shift_block<S: Simd>(
    simd: S,
    samples: &[f32],
    block: usize,
    osc: &Pairs,
    step: &Pairs,
) -> (Pairs, Pairs) {
    let ramp = 1.0 / block as f64;
    let zero = f64x8::splat(simd, 0.0);
    let (mut fall_re, mut fall_im, mut rise_re, mut rise_im) = (zero, zero, zero, zero);
    let mut re = f64x8::from_slice(simd, &osc[0]);
    let mut im = f64x8::from_slice(simd, &osc[1]);
    let step_re = f64x8::from_slice(simd, &step[0]);
    let step_im = f64x8::from_slice(simd, &step[1]);
    for (i, v) in samples.iter().enumerate() {
        let v = f64x8::splat(simd, f64::from(*v));
        let up = f64x8::splat(simd, i as f64 * ramp);
        let (y_re, y_im) = (re * v, im * v);
        let (up_re, up_im) = (y_re * up, y_im * up);
        rise_re += up_re;
        rise_im += up_im;
        fall_re += y_re - up_re;
        fall_im += y_im - up_im;
        (re, im) = (re * step_re - im * step_im, re * step_im + im * step_re);
    }
    let (mut falling, mut rising) = ([[0.0; LANES]; 2], [[0.0; LANES]; 2]);
    fall_re.store_slice(&mut falling[0]);
    fall_im.store_slice(&mut falling[1]);
    rise_re.store_slice(&mut rising[0]);
    rise_im.store_slice(&mut rising[1]);
    (falling, rising)
}

/// Lines of several harmonics over one block: `from + slope i` at sample `i`, turned by `osc`,
/// which moves on by `step`.
struct Turning {
    from: Pairs,
    slope: Pairs,
    osc: Pairs,
    step: Pairs,
}

/// Writes what each of the `lines` holds at every sample to `hum`.
#[inline(always)]
fn turn_lines<S: Simd>(simd: S, lines: &Turning, hum: &mut [[f64; LANES]]) {
    let from_re = f64x8::from_slice(simd, &lines.from[0]);
    let from_im = f64x8::from_slice(simd, &lines.from[1]);
    let slope_re = f64x8::from_slice(simd, &lines.slope[0]);
    let slope_im = f64x8::from_slice(simd, &lines.slope[1]);
    let mut re = f64x8::from_slice(simd, &lines.osc[0]);
    let mut im = f64x8::from_slice(simd, &lines.osc[1]);
    let step_re = f64x8::from_slice(simd, &lines.step[0]);
    let step_im = f64x8::from_slice(simd, &lines.step[1]);
    for (i, hum) in hum.iter_mut().enumerate() {
        let i = f64x8::splat(simd, i as f64);
        let (line_re, line_im) = (from_re + slope_re * i, from_im + slope_im * i);
        (line_re * re - line_im * im).store_slice(hum);
        (re, im) = (re * step_re - im * step_im, re * step_im + im * step_re);
    }
}

/// Adds `extra` (one value per frame) to `phase` (one per block).
fn add_per_block(phase: &mut [f64], extra: &[f64]) {
    for (b, p) in phase.iter_mut().enumerate() {
        let f = b / FRAME_BLOCKS;
        let next = extra[(f + 1).min(extra.len() - 1)];
        let part = (b % FRAME_BLOCKS) as f64 / FRAME_BLOCKS as f64;
        *p += extra[f] + (next - extra[f]) * part;
    }
}

/// The level and phase that harmonic `h` keeps over the frames that `learn` counts, once `z` is
/// turned back by `path`, and the squared distance of the quiet frames from it.
fn constant_level(z: &[Complex64], path: &[f64], h: f64, learn: &[f64]) -> (Complex64, f64) {
    let turned: Vec<Complex64> = z
        .iter()
        .zip(path)
        .map(|(z, p)| z * Complex64::cis(-h * p))
        .collect();
    let mut level = Complex64::default();
    let around = |level: Complex64| -> (Vec<f64>, f64) {
        let d: Vec<f64> = turned.iter().map(|z| (z - level).norm_sqr()).collect();
        let s = spread(&d, learn);
        (d, s)
    };
    for _ in 0..5 {
        let (d, s) = around(level);
        let (mut sum, mut all) = (Complex64::default(), 1.0e-30f64);
        for ((z, d), l) in turned.iter().zip(&d).zip(learn) {
            let w = l / (d + s);
            sum += z * w;
            all += w;
        }
        level = sum / all;
    }
    (level, around(level).1.max(0.01 * level.norm_sqr()))
}

/// The path of offsets, in radians, with the best sum of `score` when every step to another
/// offset has its price. It may go on over more than one turn.
fn best_path(score: &[[f64; OFFSETS]]) -> Vec<f64> {
    let (most, price) = OFFSET_STEPS;
    let step = core::f64::consts::TAU / OFFSETS as f64;
    let mut path = vec![0.0f64; score.len()];
    let Some(first) = score.first() else {
        return path;
    };
    let mut total = *first;
    // The offset before each one, as steps away from it (0 is `most` steps down).
    let mut from = vec![[0u8; OFFSETS]; score.len()];
    for (s, from) in score.iter().zip(&mut from).skip(1) {
        let mut next = [f64::NEG_INFINITY; OFFSETS];
        for (j, next) in next.iter_mut().enumerate() {
            for t in 0..=2 * most {
                let before = total[(j + OFFSETS + t - most) % OFFSETS];
                let value = before - price * t.abs_diff(most) as f64;
                if value > *next {
                    *next = value;
                    from[j] = t as u8;
                }
            }
            *next += s[j];
        }
        total = next;
    }
    let mut at = (0..OFFSETS).fold(0, |best, j| if total[j] > total[best] { j } else { best });
    let mut offset = at as f64;
    for f in (0..score.len()).rev() {
        path[f] = offset * step;
        let t = usize::from(from[f][at]);
        if f > 0 {
            offset += t as f64 - most as f64;
            at = (at + OFFSETS + t - most) % OFFSETS;
        }
    }
    path
}

/// The highest harmonics that were looked at.
#[derive(Debug, Clone, Copy)]
struct LastGroup {
    /// How many there are.
    orders: usize,
    /// How many of them are hum.
    found: usize,
    /// The loudest of these.
    level: f64,
}

/// One phase track and what was found along it.
struct Found {
    phase: Vec<f64>,
    means: Vec<Vec<Complex64>>,
    /// Which rows are hum.
    rows: Vec<bool>,
    tightness: f64,
    last: LastGroup,
}

/// Removes the harmonics of the hum above those of `base`, group by group, until there are no
/// steady lines any more. `found` is what `base` holds. Returns how many it removed.
fn remove_higher(
    audio: &mut [Vec<f32>],
    base: &Harmonics,
    found: &Found,
    seconds: f64,
    o: &DehumOptions,
    job: &mut Job<'_>,
) -> Result<u32, SpectralError> {
    let slope = o.slope.clamp(0.0, 1.0);
    let depth = o.depth_db * (1.0 - slope);
    if depth <= 0.1 || found.last.found == 0 || 2 * found.last.found < found.last.orders {
        return Ok(0);
    }
    let amount = 1.0 - 10f64.powf(-f64::from(depth) / 20.0);
    let highest = MAX_NOTCH_FRACTION * base.sample_rate / base.hz;
    let mut order = base.rows.iter().map(|r| r.order).max().unwrap_or(0) + 1;
    let mut phase = found.phase.clone();
    let mut last = found.last;
    let mut removed = 0u32;
    loop {
        let mut orders = Vec::with_capacity(GROUP);
        while orders.len() < GROUP && f64::from(order) < highest {
            if !(o.odd_only && order % 2 == 0) {
                orders.push(order);
            }
            order += 1;
        }
        if orders.is_empty() {
            return Ok(removed);
        }
        let group = Harmonics::new(audio, base.sample_rate, base.hz, &orders, job)?;
        let levels = HIGHER_LEVELS.0 * last.level..=HIGHER_LEVELS.1 * last.level;
        let mut lines = group.lines(&phase, seconds, job)?;
        let used: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.agreement(&group.cover) >= LINE_SHARE && levels.contains(&l.level()))
            .map(|(r, _)| r)
            .collect();
        let mut seen: Vec<u32> = used.iter().map(|r| group.rows[*r].order).collect();
        seen.sort_unstable();
        seen.dedup();
        if seen.len() >= GROUP_LINES.min(orders.len()) {
            // High harmonics tell the phase more exactly than low ones.
            let z: Vec<Vec<Complex64>> = used.iter().map(|r| group.frames(*r, &phase)).collect();
            let mut extra = vec![0.0f64; group.frame_count()];
            for _ in 0..3 {
                job.check()?;
                group.refine_phase(&z, &used, seconds.min(2.0 * LINE_SECONDS), &mut extra);
            }
            let mut finer = phase.clone();
            add_per_block(&mut finer, &extra);
            let better = group.lines(&finer, seconds, job)?;
            let tight =
                |lines: &[Line]| -> f64 { lines.iter().map(|l| l.tightness(&group.cover)).sum() };
            if tight(&better) > tight(&lines) {
                (phase, lines) = (finer, better);
            }
        }
        let steady: Vec<Option<f64>> = lines
            .iter()
            .map(|l| {
                let level = l.level();
                let steady = l.agreement(&group.cover) >= HIGHER_SHARE;
                (steady && levels.contains(&level)).then_some(level)
            })
            .collect();
        // A channel with next to nothing of what another one holds has no hum of its own.
        let on: Vec<bool> = group
            .rows
            .iter()
            .zip(&steady)
            .map(|(row, level)| {
                let other = group.rows.iter().zip(&steady);
                let loudest = other
                    .filter(|(r, _)| r.order == row.order)
                    .filter_map(|(_, l)| *l)
                    .fold(0.0, f64::max);
                level.is_some_and(|l| l >= 0.1 * loudest)
            })
            .collect();
        last = group.last_group(&on, &lines);
        if last.found < GROUP_LINES.min(orders.len()) {
            return Ok(removed);
        }
        let parts: Vec<Part<'_>> = lines
            .iter()
            .enumerate()
            .filter(|(row, _)| on[*row])
            .map(|(row, line)| Part {
                row,
                mean: &line.mean,
                amount,
            })
            .collect();
        group.remove(&parts, &phase, audio, job)?;
        removed += last.found as u32;
        job.report(0.9 + 0.1 * (f64::from(order) / highest).min(1.0))?;
    }
}

/// Detects the hum fundamental of `audio`: `(hz, confidence 0..=1)`.
///
/// # Errors
/// Cancellation and STFT errors.
pub fn detect_hum(
    audio: &[Vec<f32>],
    sample_rate: f64,
    job: &Job<'_>,
) -> Result<(f64, f64), SpectralError> {
    Ok(HumSpectrum::analyse(audio, sample_rate, job)?.detect())
}

/// Removes the hum and its harmonics from `audio`. Audio without a steady hum stays bit for bit
/// as it is.
///
/// # Errors
/// [`DehumError::NoHumFound`] when detection is asked for and finds nothing; cancellation.
pub fn dehum(
    audio: &mut [Vec<f32>],
    sample_rate: f64,
    o: &DehumOptions,
    job: &mut Job<'_>,
) -> Result<DehumReport, DehumError> {
    let detected = o.fundamental.is_none();
    let candidates: Vec<f64> = match o.fundamental {
        Some(f) if !o.track => vec![f],
        Some(f) => {
            let spectrum = HumSpectrum::analyse(audio, sample_rate, job)?;
            vec![spectrum.locate(f).unwrap_or(f)]
        }
        None => {
            let spectrum = HumSpectrum::analyse(audio, sample_rate, job)?;
            let (f, confidence) = spectrum.detect();
            let own = (f > 0.0 && confidence >= MIN_CONFIDENCE).then_some(f);
            own.into_iter()
                .chain([spectrum.near_mains(50.0), spectrum.near_mains(60.0)])
                .collect()
        }
    };
    job.report(0.1)?;
    let seconds = (f64::from(o.q) / 20.0).clamp(0.25, 20.0);
    let mut best: Option<(Harmonics, Found)> = None;
    let mut steady = true;
    for (i, hz) in candidates.iter().enumerate() {
        // Already found: the same hum again.
        if best
            .as_ref()
            .is_some_and(|(h, _)| (h.hz - hz).abs() < 0.02 * h.hz)
        {
            continue;
        }
        let orders: Vec<u32> = (1..=o.harmonics.max(1))
            .filter(|h| !(o.odd_only && h % 2 == 0))
            .filter(|h| hz * f64::from(*h) < MAX_NOTCH_FRACTION * sample_rate)
            .collect();
        if orders.is_empty() {
            continue;
        }
        let harmonics = Harmonics::new(audio, sample_rate, *hz, &orders, job)?;
        let at = |i: usize| 0.1 + 0.7 * i as f64 / candidates.len() as f64;
        let tracks = job.scoped(at(i), at(i + 1), |job| {
            on_threads(Start::ALL.len(), job, |k, job| {
                let phase = harmonics.track(Start::ALL[k], job)?;
                harmonics.judge(phase, seconds, detected, job)
            })
        })?;
        let mut here: Option<Found> = None;
        for found in tracks {
            let bar = here
                .as_ref()
                .or(best.as_ref().map(|(_, f)| f))
                .map_or(0.0, |f| f.tightness);
            if found.tightness > bar {
                here = Some(found);
            }
        }
        if let Some(found) = here {
            best = Some((harmonics, found));
        } else if !o.track && !detected {
            // Told to take it out without asking: follow whatever is there at exactly this
            // frequency, quickly enough for a hum that is a little off it.
            let flat = vec![0.0; harmonics.block_cover.len()];
            let mut found = harmonics.judge(flat, (seconds / 4.0).max(0.25), false, job)?;
            found.rows.fill(true);
            best = Some((harmonics, found));
            steady = false;
        }
    }
    let Some((harmonics, mut found)) = best else {
        if detected {
            return Err(DehumError::NoHumFound);
        }
        job.report(1.0)?;
        return Ok(DehumReport {
            fundamental: candidates.first().copied().unwrap_or(0.0),
            notched: 0,
        });
    };
    if steady {
        let phase = harmonics.mended(&found, job)?;
        let better = harmonics.judge(phase, seconds, false, job)?;
        if better.tightness > found.tightness {
            found = better;
        }
    }
    if !o.track {
        found.rows.fill(true);
    }
    let mut orders: Vec<u32> = harmonics
        .rows
        .iter()
        .zip(&found.rows)
        .filter(|(_, on)| **on)
        .map(|(r, _)| r.order)
        .collect();
    orders.sort_unstable();
    orders.dedup();
    let mut removed = 0u32;
    let mut parts = Vec::new();
    let count = orders.len();
    for (i, order) in orders.iter().enumerate() {
        let k = if count > 1 {
            i as f32 / (count - 1) as f32
        } else {
            0.0
        };
        let depth = o.depth_db * (1.0 - o.slope.clamp(0.0, 1.0) * k);
        if depth > 0.1 {
            let amount = 1.0 - 10f64.powf(-f64::from(depth) / 20.0);
            for (row, one) in harmonics.rows.iter().enumerate() {
                if one.order == *order && found.rows[row] {
                    parts.push(Part {
                        row,
                        mean: &found.means[row],
                        amount,
                    });
                }
            }
            removed += 1;
        }
    }
    harmonics.remove(&parts, &found.phase, audio, job)?;
    job.report(0.9)?;
    if o.track && o.higher {
        removed += remove_higher(audio, &harmonics, &found, seconds, o, job)?;
    }
    job.report(1.0)?;
    let turned = found.phase.last().copied().unwrap_or(0.0) - found.phase[0];
    let length = (found.phase.len() - 1) as f64 * harmonics.block as f64 / sample_rate;
    Ok(DehumReport {
        fundamental: harmonics.hz + turned / (core::f64::consts::TAU * length),
        notched: removed,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use super::*;
    use crate::random::XorShift32;

    const SR: f64 = 48_000.0;

    fn hummy(seconds: f64, f0: f64) -> Vec<f32> {
        let mut r = XorShift32::new(21);
        let n = (seconds * SR) as usize;
        (0..n)
            .map(|i| {
                let t = i as f64 / SR;
                let hum: f64 = (1..=5)
                    .map(|h| {
                        0.05 / f64::from(h) * (core::f64::consts::TAU * f0 * f64::from(h) * t).sin()
                    })
                    .sum();
                (hum + 0.6 * (core::f64::consts::TAU * 1000.0 * t).sin()) as f32
                    + 0.01 * r.next_bipolar()
            })
            .collect()
    }

    fn level_at(x: &[f32], hz: f64) -> f64 {
        let (mut re, mut im) = (0.0, 0.0);
        for (i, v) in x.iter().enumerate() {
            let p = core::f64::consts::TAU * hz * i as f64 / SR;
            re += f64::from(*v) * p.cos();
            im += f64::from(*v) * p.sin();
        }
        2.0 * (re * re + im * im).sqrt() / x.len() as f64
    }

    #[test]
    fn the_detector_finds_a_drifted_fundamental() {
        let (f, confidence) = detect_hum(&[hummy(4.0, 59.7)], SR, &Job::new()).unwrap();
        assert!((f - 59.7).abs() < 0.1, "{f}");
        assert!(confidence > 0.1, "{confidence}");
        let mut r = XorShift32::new(4);
        let quiet = vec![
            (0..96_000)
                .map(|_| 0.01 * r.next_bipolar())
                .collect::<Vec<f32>>(),
        ];
        let mut audio = quiet.clone();
        assert_eq!(
            dehum(&mut audio, SR, &DehumOptions::default(), &mut Job::new()),
            Err(DehumError::NoHumFound)
        );
    }

    /// Two channels of different length with a hum, a gap of silence and an odd last block.
    fn two_hums() -> Vec<Vec<f32>> {
        let mut audio = vec![hummy(7.013, 50.3), hummy(4.557, 50.3)];
        audio[0][100_000..130_000].fill(0.0);
        audio
    }

    #[test]
    fn harmonics_together_give_the_sums_of_single_ones() {
        let audio = two_hums();
        let orders: Vec<u32> = (1..=11).collect();
        let harmonics = Harmonics::new(&audio, SR, 50.3, &orders, &Job::new()).unwrap();
        assert_eq!(harmonics.rows.len(), 22);
        let block = harmonics.block;
        let ramp = 1.0 / block as f64;
        for row in &harmonics.rows {
            let turns = 50.3 * f64::from(row.order) / SR;
            let step = Complex64::cis(-TAU * turns);
            let mut blocks = vec![Complex64::default(); row.blocks.len()];
            for (k, samples) in audio[row.channel].chunks(block).enumerate() {
                let mut osc = Complex64::cis(-TAU * ((k * block) as f64 * turns).fract());
                let (mut falling, mut rising) = (Complex64::default(), Complex64::default());
                for (i, v) in samples.iter().enumerate() {
                    let y = osc * f64::from(*v);
                    let up = y * (i as f64 * ramp);
                    rising += up;
                    falling += y - up;
                    osc *= step;
                }
                blocks[k] += falling;
                blocks[k + 1] += rising;
            }
            assert!(row.blocks == blocks, "{} in {}", row.order, row.channel);
        }
    }

    #[test]
    fn lines_removed_together_leave_what_single_ones_leave() {
        let audio = two_hums();
        let orders: Vec<u32> = (1..=11).collect();
        let job = Job::new();
        let harmonics = Harmonics::new(&audio, SR, 50.3, &orders, &job).unwrap();
        let phase = harmonics.track(Start::Drifting, &job).unwrap();
        let lines = harmonics.lines(&phase, 3.0, &job).unwrap();
        // All but one row of the first channel, some of the second.
        let parts: Vec<Part<'_>> = lines
            .iter()
            .enumerate()
            .filter(|(row, _)| *row != 4 && (*row < 14 || row % 3 == 0))
            .map(|(row, line)| Part {
                row,
                mean: &line.mean,
                amount: 1.0 - 0.03 * row as f64,
            })
            .collect();
        let mut together = audio.clone();
        harmonics
            .remove(&parts, &phase, &mut together, &job)
            .unwrap();
        let mut single = audio.clone();
        let block = harmonics.block;
        for part in &parts {
            let row = &harmonics.rows[part.row];
            let order = f64::from(row.order);
            let line = harmonics.limited(part, &phase);
            let at = |b: usize| {
                let f = (b / FRAME_BLOCKS).min(line.len() - 1);
                let next = line[(f + 1).min(line.len() - 1)];
                line[f] + (next - line[f]) * ((b % FRAME_BLOCKS) as f64 / FRAME_BLOCKS as f64)
            };
            let turns = harmonics.hz / SR;
            for (k, samples) in single[row.channel].chunks_mut(block).enumerate() {
                if samples.iter().all(|v| v.abs() <= f32::MIN_POSITIVE) {
                    continue;
                }
                let slope = (at(k + 1) - at(k)) / block as f64;
                let start = TAU * ((k * block) as f64 * turns).fract() + phase[k];
                let advance = TAU * turns + (phase[k + 1] - phase[k]) / block as f64;
                let mut osc = Complex64::cis(order * start);
                for (i, v) in samples.iter_mut().enumerate() {
                    let c = at(k) + slope * i as f64;
                    *v = (f64::from(*v) - (c.re * osc.re - c.im * osc.im)) as f32;
                    osc *= Complex64::cis(order * advance);
                }
            }
        }
        assert!(together != audio, "nothing was removed");
        assert!(together == single, "the results differ");
    }

    #[test]
    fn hum_removal_is_the_same_on_any_number_of_threads() {
        let audio = two_hums();
        let cleaned = |threads: usize| {
            let mut out = audio.clone();
            let mut job = Job {
                threads,
                ..Job::new()
            };
            let report = dehum(&mut out, SR, &DehumOptions::default(), &mut job).unwrap();
            (report, out)
        };
        let one = cleaned(1);
        assert!(one.0.notched >= 5, "{:?}", one.0);
        assert!(one == cleaned(6), "threads change the result");
    }

    #[test]
    fn harmonics_go_and_the_music_stays() {
        let mut audio = vec![hummy(4.0, 50.0)];
        let report = dehum(&mut audio, SR, &DehumOptions::default(), &mut Job::new()).unwrap();
        assert!(
            (report.fundamental - 50.0).abs() < 0.1,
            "{}",
            report.fundamental
        );
        assert_eq!(report.notched, 5, "only the harmonics that stand out");
        let mid = &audio[0][48_000..144_000];
        for h in 1..=5 {
            let before = 0.05 / f64::from(h);
            let after = level_at(mid, 50.0 * f64::from(h));
            assert!(after < before * 0.05, "harmonic {h}: {after}");
        }
        assert!((level_at(mid, 1000.0) - 0.6).abs() < 0.01);
    }

    /// A hum-free melody of sine notes with a second partial, 1.1 s a note, 10 s (A3 B3 C4 D4 C4 B3
    /// A3 G3 A3).
    fn sine_melody() -> Vec<f32> {
        const NOTES: [f64; 9] = [
            220.0, 246.94, 261.63, 293.66, 261.63, 246.94, 220.0, 196.0, 220.0,
        ];
        let note = (1.1 * SR) as usize;
        let n = (10.0 * SR) as usize;
        (0..n)
            .map(|i| {
                let f = NOTES[(i / note).min(NOTES.len() - 1)];
                let t = i as f64 / SR;
                let k = core::f64::consts::TAU * f * t;
                (0.4 * k.sin() + 0.2 * (2.0 * k).sin()) as f32
            })
            .collect()
    }

    /// Energy (dB re full scale) of `x` in `lo..hi` Hz outside ±15 Hz of the melody partials.
    fn band_db(x: &[f32], lo: f64, hi: f64) -> f64 {
        let partials = [196.0, 220.0, 246.94, 261.63, 293.66];
        let mut sum = 0.0;
        let mut hz = lo;
        while hz < hi {
            let near = partials
                .iter()
                .any(|p| (hz - p).abs() < 15.0 || (hz - 2.0 * p).abs() < 15.0);
            if !near {
                let l = level_at(x, hz);
                sum += l * l;
            }
            hz += 25.0;
        }
        10.0 * (sum + 1e-30).log10()
    }

    fn rms_db(x: &[f32]) -> f64 {
        let e: f64 = x.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / x.len() as f64;
        10.0 * (e + 1e-30).log10()
    }

    #[test]
    fn a_hum_free_melody_is_left_unchanged() {
        let source = sine_melody();
        let mut audio = vec![source.clone()];
        let result = dehum(&mut audio, SR, &DehumOptions::default(), &mut Job::new());
        let residual: Vec<f32> = audio[0].iter().zip(&source).map(|(a, b)| a - b).collect();
        let null_db = rms_db(&residual) - rms_db(&source);
        eprintln!(
            "de-hum on a hum-free melody: {result:?}; null residual {null_db:.1} dB; \
             200 Hz-3 kHz off-partial band before {:.1} dB, after {:.1} dB",
            band_db(&source[..96_000], 200.0, 3000.0),
            band_db(&audio[0][..96_000], 200.0, 3000.0),
        );
        assert_eq!(result, Err(DehumError::NoHumFound), "no hum to find");
        assert_eq!(audio[0], source, "bit-exact null");
        // A chosen 50 Hz with tracking on notches only harmonics that are really there.
        let mut audio = vec![source.clone()];
        let o = DehumOptions {
            fundamental: Some(50.0),
            ..DehumOptions::default()
        };
        let report = dehum(&mut audio, SR, &o, &mut Job::new()).unwrap();
        assert_eq!(report.notched, 0);
        assert_eq!(audio[0], source);
    }

    #[test]
    fn hum_under_a_melody_goes_and_the_notes_stay() {
        let melody = sine_melody();
        let hum = hummy(10.0, 60.0);
        let mixed: Vec<f32> = melody.iter().zip(&hum).map(|(m, h)| m + h).collect();
        let mut audio = vec![mixed];
        let report = dehum(&mut audio, SR, &DehumOptions::default(), &mut Job::new()).unwrap();
        assert!(
            (report.fundamental - 60.0).abs() < 0.1,
            "{}",
            report.fundamental
        );
        // The A3 note (0..1.1 s): its partials keep their level; the hum harmonics go.
        let a3 = &audio[0][12_000..48_000];
        assert!(
            (level_at(a3, 220.0) - 0.4).abs() < 0.02,
            "{}",
            level_at(a3, 220.0)
        );
        assert!(
            (level_at(a3, 440.0) - 0.2).abs() < 0.02,
            "{}",
            level_at(a3, 440.0)
        );
        let mid = &audio[0][96_000..384_000];
        for h in 1..=3 {
            let after = level_at(mid, 60.0 * f64::from(h));
            assert!(after < 0.05 / f64::from(h) * 0.1, "harmonic {h}: {after}");
        }
    }

    #[test]
    fn a_fixed_fundamental_without_tracking_notches_every_harmonic() {
        let mut audio = vec![hummy(2.0, 60.0)];
        let o = DehumOptions {
            fundamental: Some(60.0),
            harmonics: 4,
            track: false,
            odd_only: true,
            ..DehumOptions::default()
        };
        let report = dehum(&mut audio, SR, &o, &mut Job::new()).unwrap();
        assert_eq!(report.notched, 2);
        let mid = &audio[0][24_000..72_000];
        assert!(level_at(mid, 60.0) < 0.05 * 0.05);
        assert!(level_at(mid, 120.0) > 0.02, "even harmonic kept");
    }

    /// Plucked notes with twelve decaying partials, a new one every quarter second: partials
    /// near many hum harmonics, but none that stays.
    fn plucks(seconds: f64) -> Vec<f32> {
        const NOTES: [f64; 8] = [110.0, 164.81, 196.0, 261.63, 98.0, 146.83, 246.94, 293.66];
        let mut out = vec![0.0f32; (seconds * SR) as usize];
        let step = (0.25 * SR) as usize;
        for (k, start) in (0..out.len()).step_by(step).enumerate() {
            let hz = NOTES[k % NOTES.len()];
            for (i, v) in out[start..].iter_mut().take(4 * step).enumerate() {
                let t = i as f64 / SR;
                let on = (t / 0.002).min(1.0) * ((1.0 - t) / 0.1).clamp(0.0, 1.0);
                let tone: f64 = (1..=12)
                    .map(|h| {
                        let h = f64::from(h);
                        (core::f64::consts::TAU * hz * h * t + h).sin()
                            * (-t * (1.8 + 0.7 * h)).exp()
                            / h.powf(1.2)
                    })
                    .sum();
                *v += (0.15 * on * tone) as f32;
            }
        }
        out
    }

    /// Ten harmonics of a hum whose frequency is `hz(t)`.
    fn hum_of(seconds: f64, level: f64, hz: impl Fn(f64) -> f64) -> Vec<f32> {
        let mut turns = 0.0f64;
        (0..(seconds * SR) as usize)
            .map(|i| {
                turns += hz(i as f64 / SR) / SR;
                (1..=10)
                    .map(|h| {
                        let h = f64::from(h);
                        level / h * (core::f64::consts::TAU * turns * h + 0.7 * h).sin()
                    })
                    .sum::<f64>() as f32
            })
            .collect()
    }

    /// Energy of `a - b` over the energy of `b`, in dB.
    fn error_db(a: &[f32], b: &[f32]) -> f64 {
        let e: f64 = a.iter().zip(b).map(|(a, b)| f64::from(a - b).powi(2)).sum();
        let r: f64 = b.iter().map(|v| f64::from(*v).powi(2)).sum();
        10.0 * ((e + 1e-20) / (r + 1e-20)).log10()
    }

    fn mix(a: &[f32], b: &[f32]) -> Vec<f32> {
        a.iter().zip(b).map(|(a, b)| a + b).collect()
    }

    #[test]
    fn plucked_notes_without_hum_are_left_unchanged() {
        let source = plucks(8.0);
        let mut audio = vec![source.clone()];
        assert_eq!(
            dehum(&mut audio, SR, &DehumOptions::default(), &mut Job::new()),
            Err(DehumError::NoHumFound)
        );
        assert_eq!(audio[0], source);
    }

    #[test]
    fn the_notes_over_a_hum_survive_its_removal() {
        let source = plucks(8.0);
        // Steady, and drifting by ±0.2 Hz.
        for (name, hum) in [
            ("steady", hum_of(8.0, 0.05, |_| 50.0)),
            (
                "drifting",
                hum_of(8.0, 0.05, |t| {
                    60.0 + 0.2 * (core::f64::consts::TAU * 0.12 * t).sin()
                }),
            ),
        ] {
            let noisy = mix(&source, &hum);
            for q in [60.0, 25.0] {
                let mut audio = vec![noisy.clone()];
                let o = DehumOptions {
                    q,
                    ..DehumOptions::default()
                };
                dehum(&mut audio, SR, &o, &mut Job::new()).unwrap();
                let (before, after) = (error_db(&noisy, &source), error_db(&audio[0], &source));
                eprintln!("{name} hum under plucks, q {q}: error {before:.1} -> {after:.1} dB");
                assert!(after < before - 20.0, "{name} q {q}: {before} -> {after}");
            }
        }
    }

    #[test]
    fn a_loud_held_note_beside_a_harmonic_is_kept() {
        let note: Vec<f32> = (0..8 * SR as usize)
            .map(|i| 0.3 * (core::f64::consts::TAU * 440.0 * i as f64 / SR).sin() as f32)
            .collect();
        let hum = hum_of(8.0, 0.03, |t| {
            49.9 + 0.15 * (core::f64::consts::TAU * 0.2 * t).sin()
        });
        let noisy = mix(&note, &hum);
        let mut audio = vec![noisy.clone()];
        dehum(&mut audio, SR, &DehumOptions::default(), &mut Job::new()).unwrap();
        let (before, after) = (error_db(&noisy, &note), error_db(&audio[0], &note));
        assert!(after < before - 20.0, "{before} -> {after}");
    }

    #[test]
    fn a_buzz_goes_far_above_the_chosen_harmonics() {
        // Forty harmonics that fall slowly, and a steady tone between two of them.
        let tone: Vec<f32> = (0..4 * SR as usize)
            .map(|i| 0.3 * (core::f64::consts::TAU * 2010.0 * i as f64 / SR).sin() as f32)
            .collect();
        let level = |h: f64| 0.03 / h.powf(0.6);
        let buzz: Vec<f32> = (0..tone.len())
            .map(|i| {
                let turns = 60.0 * i as f64 / SR;
                (1..=40)
                    .map(|h| {
                        let h = f64::from(h);
                        level(h) * (core::f64::consts::TAU * turns * h + 0.7 * h).sin()
                    })
                    .sum::<f64>() as f32
            })
            .collect();
        for higher in [true, false] {
            let mut audio = vec![mix(&tone, &buzz)];
            let o = DehumOptions {
                higher,
                ..DehumOptions::default()
            };
            let report = dehum(&mut audio, SR, &o, &mut Job::new()).unwrap();
            assert_eq!(report.notched, if higher { 40 } else { 12 });
            let mid = &audio[0][48_000..144_000];
            assert!((level_at(mid, 2010.0) - 0.3).abs() < 0.01);
            for h in [5.0, 20.0, 38.0] {
                let left = level_at(mid, 60.0 * h) / level(h);
                let gone = higher || h < 12.0;
                assert!(if gone { left < 0.05 } else { left > 0.95 }, "{h}: {left}");
            }
        }
    }

    #[test]
    fn a_phase_that_slipped_by_a_part_of_a_turn_is_put_back() {
        let audio = vec![hum_of(6.0, 0.05, |_| 50.0)];
        let job = Job::new();
        let orders: Vec<u32> = (1..=10).collect();
        let harmonics = Harmonics::new(&audio, SR, 50.0, &orders, &job).unwrap();
        // A fifth of a turn: the fifth and the tenth harmonic look steady all the same.
        let fifth = core::f64::consts::TAU / 5.0;
        let slipped: Vec<f64> = (0..harmonics.block_cover.len())
            .map(|b| fifth * ((b as f64 - 300.0) / 40.0).clamp(0.0, 1.0))
            .collect();
        let found = harmonics.judge(slipped, 3.0, false, &job).unwrap();
        let phase = harmonics.mended(&found, &job).unwrap();
        let moved = phase[500] - phase[100];
        assert!(moved.abs() < 0.05, "{moved}");
        let better = harmonics.judge(phase, 3.0, false, &job).unwrap();
        assert!(
            better.tightness > found.tightness + 2.0,
            "{} -> {}",
            found.tightness,
            better.tightness
        );
    }

    /// Syllables of a low voice, each with its own length, pitch and glide.
    fn low_voice(seconds: f64) -> Vec<f32> {
        let mut out = vec![0.0f32; (seconds * SR) as usize];
        let (mut at, mut k) = (0.0f64, 0.0f64);
        while at < seconds {
            let a = (k * 0.618_034 + 0.29).fract();
            let b = (k * 0.381_966 * 1.7 + 0.87).fract();
            let length = 0.15 + 0.3 * a;
            let hz = 75.0 * (0.85 + 0.35 * b);
            let start = (at * SR) as usize;
            let count = (length * SR) as usize;
            for (i, v) in out[start..].iter_mut().take(count).enumerate() {
                let t = i as f64 / SR;
                let turns = hz * (t + 0.15 * (1.0 - 2.0 * a) * t * t / length);
                let on = (t / 0.03).min((length - t) / 0.05).clamp(0.0, 1.0);
                let tone: f64 = (1..=12)
                    .map(|h| {
                        let h = f64::from(h);
                        (core::f64::consts::TAU * turns * h + h * h).sin() / h
                    })
                    .sum();
                *v += (0.15 * on * tone) as f32;
            }
            at += length + 0.1 * b;
            k += 1.0;
        }
        out
    }

    #[test]
    fn a_quiet_hum_that_drifts_under_a_low_voice_goes() {
        let voice = low_voice(6.0);
        let hum = hum_of(6.0, 0.02, |t| {
            50.0 + 0.3 * (core::f64::consts::TAU * 0.1 * t).sin()
        });
        let noisy = mix(&voice, &hum);
        let mut audio = vec![noisy.clone()];
        dehum(&mut audio, SR, &DehumOptions::default(), &mut Job::new()).unwrap();
        let (before, after) = (error_db(&noisy, &voice), error_db(&audio[0], &voice));
        assert!(after < before - 18.0, "{before} -> {after}");
    }

    #[test]
    fn hum_in_one_channel_leaves_the_other_alone() {
        let source = plucks(6.0);
        let noisy = mix(&source, &hum_of(6.0, 0.05, |_| 60.0));
        let mut audio = vec![source.clone(), noisy.clone()];
        dehum(&mut audio, SR, &DehumOptions::default(), &mut Job::new()).unwrap();
        assert!(error_db(&audio[0], &source) < -30.0);
        assert!(error_db(&audio[1], &source) < error_db(&noisy, &source) - 20.0);
    }

    #[test]
    fn hum_that_stops_is_not_added_to_the_silence_after_it() {
        let mut hum = hum_of(8.0, 0.05, |_| 50.0);
        hum[5 * SR as usize..].fill(0.0);
        let mut audio = vec![hum];
        dehum(&mut audio, SR, &DehumOptions::default(), &mut Job::new()).unwrap();
        assert!(audio[0][240_000..].iter().all(|v| v.abs() < 1.0e-9));
        let left = level_at(&audio[0][48_000..216_000], 50.0);
        assert!(left < 0.05 * 0.05, "{left}");
    }
}
