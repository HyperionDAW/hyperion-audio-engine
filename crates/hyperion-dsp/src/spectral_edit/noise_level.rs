//! The level of the background noise under a programme, per bin and over time, read from the
//! programme itself.
//!
//! Noise is the power a bin keeps coming back to. The power is averaged over a short time, and
//! four times a second a window around that moment gives, per bin:
//! - the floor: a low percentile of the averages, corrected to the mean of steady noise;
//! - the share of the window that stays near that floor (much for noise, little for the gaps
//!   between two notes);
//! - how much the power fluctuates while it is there. Noise has a fixed value; a held note is
//!   steadier, busy music is less steady.
//!
//! The lowest floors of the whole sound are the spectrum of the noise. It counts where the
//! share and the fluctuation look like noise in a good part of the sound, and it is lifted
//! where the floors of a whole band stand higher for a time. In place of the share of the whole
//! window, a short stretch that stays near the floor is enough: in a room the noise is often
//! heard alone only before the first word. In place of a good part of the sound, one such moment
//! is enough when nearly everything that can be heard is at its floor. In a sound of some
//! length, a line that keeps its level for half of it (hum) counts as noise although it is
//! steady.

use std::collections::VecDeque;

use realfft::num_complex::Complex32;

use super::noise::{analyse_frames, percentile};
use super::repair::smooth_bins;
use super::stft::StftLayout;
use super::{Job, SpectralError, smooth_step};

/// Time between two readings of the level, in seconds.
const READING_SECONDS: f64 = 0.25;
/// The percentile of the averaged powers that is taken as the floor.
const FLOOR_PERCENT: usize = 10;
/// The same percentile of a normal variable.
const FLOOR_Z: f64 = -1.2816;
/// A window with fewer sounding averages has no floor.
const FEWEST_AVERAGES: usize = 8;
/// Mean power of a frame per sample of its length under which it is digital silence (about
/// -120 dBFS).
const SILENT_POWER: f32 = 2.5e-13;
/// An average up to this many times the floor percentile is "near the floor".
const NEAR_FLOOR: f32 = 2.7;
/// The share of a window near the floor from which the floor starts to count as noise, and
/// from which it counts in full.
const SHARE: (f32, f32) = (0.35, 0.55);
/// The length of a stretch that can stand for the whole window, in seconds.
const STRETCH_SECONDS: f64 = 0.6;
/// The same limits as [`SHARE`] for the best stretch in a window.
const STRETCH_SHARE: (f32, f32) = (0.80, 0.95);
/// The share of all that can be heard (by loudness) that has to be near its floor in the best
/// stretch of a window for the noise to be heard alone there: the first and the full limit.
const ALONE_SHARE: (f32, f32) = (0.85, 0.95);
/// The share of the same whose floor in that window has to be the lowest one of the sound.
const LOWEST_SHARE: (f32, f32) = (0.50, 0.70);
/// Loudness grows with this power of the power of a sound ...
const LOUDNESS_POWER: f32 = 0.3;
/// ... and the ear's bands grow with the frequency plus this many Hz.
const EAR_HZ: f32 = 700.0;
/// Mean log power minus log mean power near the floor: steadier than the first is a held note,
/// from the second on it is noise (which has about -0.5).
const STEADY: (f32, f32) = (-0.30, -0.38);
/// The same for the other side: noise down to the first, busy music from the second on.
const BUSY: (f32, f32) = (-0.62, -0.80);
/// A window whose floor is under this many times the lowest one is back at the noise.
const STAYS_WITHIN: f32 = 1.4;
/// Share of the sound a bin has to stay near its lowest floor to be a line that never leaves:
/// from the first on, and from the second on in full.
const STAYS_SHARE: (f32, f32) = (0.40, 0.55);
/// A sound with fewer readings (6 s) is too short to tell such a line from a held note.
const FEWEST_READINGS: usize = 24;
/// How far any other bin may stand above its neighbours (as power) in the noise spectrum.
const PEAK_LIMIT: f32 = 4.0;
/// The place in the order of a band's floors that tells how far the band is lifted.
const BAND_PERCENT: usize = 20;
/// The place in the order of a bin's lifts that is its usual state.
const USUAL_PERCENT: usize = 10;
/// The place in the order of a bin's likenesses to noise that decides for the whole sound.
const SEEN_PERCENT: usize = 80;
/// The level stays under this many times the floor of its own window.
const OVER_FLOOR: f32 = 1.25;
/// Added to a power before its logarithm is taken.
const LOG_FLOOR: f32 = 1.0e-20;
/// Smallest power of the noise spectrum.
const TINY_POWER: f32 = 1.0e-12;

/// How many independent powers `count` neighbouring ones are worth, for the correlations
/// `near[lag - 1]` between them.
fn independent(count: usize, near: &[f64]) -> f64 {
    let n = count as f64;
    let mut spread = n;
    for (i, rho) in near.iter().enumerate().take(count.saturating_sub(1)) {
        spread += 2.0 * (n - (i + 1) as f64) * rho;
    }
    n * n / spread
}

/// Correlations between the powers of neighbouring frames and of neighbouring bins in steady
/// noise.
#[derive(Debug, Clone)]
pub(super) struct Correlation {
    /// Between frames 1, 2, ... hops apart.
    frames: Vec<f64>,
    /// Between bins 1 and 2 apart.
    bins: [f64; 2],
}

impl Correlation {
    /// The correlations for the window, size and hop of `layout`.
    pub(super) fn of(layout: &StftLayout) -> Self {
        let table = layout.window().table(layout.size());
        let w: Vec<f64> = table.iter().map(|v| f64::from(*v)).collect();
        let whole = w.iter().map(|v| v * v).sum::<f64>().max(f64::MIN_POSITIVE);
        let frames = (layout.hop()..layout.size())
            .step_by(layout.hop())
            .map(|lag| {
                let shared: f64 = w[lag..].iter().zip(&w).map(|(a, b)| a * b).sum();
                (shared / whole).powi(2)
            })
            .collect();
        let bins = [1.0, 2.0].map(|lag| {
            let turn = core::f64::consts::TAU * lag / w.len() as f64;
            let (mut re, mut im) = (0.0, 0.0);
            for (i, v) in w.iter().enumerate() {
                let (sin, cos) = (turn * i as f64).sin_cos();
                re += v * v * cos;
                im += v * v * sin;
            }
            (re * re + im * im) / (whole * whole)
        });
        Self { frames, bins }
    }

    /// How many independent powers a patch of `frames` x `bins` cells is worth.
    pub(super) fn patch(&self, frames: usize, bins: usize) -> f64 {
        independent(frames, &self.frames) * independent(bins, &self.bins)
    }
}

/// The value the mean of `count` independent noise powers (of mean 1) stays under with the
/// probability that a normal variable stays under `z` (Wilson-Hilferty).
pub(super) fn mean_power_quantile(count: f64, z: f64) -> f64 {
    let spread = 1.0 / (9.0 * count.max(0.5));
    (1.0 - spread + z * spread.sqrt()).max(0.0).powi(3)
}

/// How long the power is averaged and watched for the level, in seconds to each side.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct LevelTimes {
    /// Reach of the averages of the power.
    average: f64,
    /// Reach of the window of a reading.
    window: f64,
    /// Reach of the average over the lifts of the level.
    calm: f64,
}

impl LevelTimes {
    /// `seconds` is how slowly the level follows the noise, `smooth` (0..=1) how much the
    /// power is averaged first.
    pub(super) fn new(seconds: f64, smooth: f64) -> Self {
        // Up to 1.5 s the window grows. A longer one would hold too many notes, so beyond that
        // the movements of the level are averaged instead.
        let seconds = seconds.clamp(0.0, 60.0);
        Self {
            average: 0.1 * smooth.clamp(0.0, 1.0),
            window: 0.5 + seconds.min(1.5) / 3.0,
            calm: (seconds - 1.5).max(0.0) * 2.0 / 3.0,
        }
    }
}

/// The noise power over time: a spectrum per reading, `[reading][bin]`, the mean of the
/// channels.
#[derive(Debug, Clone)]
pub(super) struct NoiseLevel {
    /// Frames between two readings.
    step: usize,
    bins: usize,
    power: Vec<f32>,
}

impl NoiseLevel {
    /// Reads the level of `audio` (planar, equal lengths).
    ///
    /// # Errors
    /// Cancellation and STFT errors.
    pub(super) fn read(
        audio: &[Vec<f32>],
        sample_rate: f64,
        layout: &StftLayout,
        times: LevelTimes,
        job: &mut Job<'_>,
    ) -> Result<Self, SpectralError> {
        let mut level = Self {
            step: 1,
            bins: layout.bins(),
            power: Vec::new(),
        };
        let part = 1.0 / audio.len().max(1) as f32;
        for (ch, one) in audio.iter().enumerate() {
            let frames = layout.num_frames(one.len());
            let mut reader = Reader::new(frames, sample_rate, layout, times);
            let one = std::slice::from_ref(one);
            analyse_frames(one, usize::MAX, layout, job, |_, x| reader.push(x))?;
            reader.finish();
            job.check()?;
            level.step = reader.step * reader.stride;
            let power = reader.readings.level(reader.calm);
            level.power.resize(power.len(), 0.0);
            for (sum, p) in level.power.iter_mut().zip(power) {
                *sum += part * p;
            }
            job.report((ch + 1) as f64 / audio.len() as f64)?;
        }
        Ok(level)
    }

    /// The mean of the readings: the usual spectrum of the noise.
    pub(super) fn mean(&self) -> Vec<f32> {
        let mut sum = vec![0.0f64; self.bins];
        for reading in self.power.chunks_exact(self.bins.max(1)) {
            for (s, p) in sum.iter_mut().zip(reading) {
                *s += f64::from(*p);
            }
        }
        let readings = (self.power.len() / self.bins.max(1)).max(1) as f64;
        sum.iter().map(|s| (s / readings) as f32).collect()
    }

    /// Adds `share` times the level at `frame` to `out`.
    pub(super) fn add_to(&self, frame: usize, share: f32, out: &mut [f32]) {
        let readings = self.power.len() / self.bins.max(1);
        if readings == 0 {
            return;
        }
        let i = (frame / self.step).min(readings - 1);
        let next = (i + 1).min(readings - 1);
        let t = ((frame - i * self.step) as f32 / self.step as f32).min(1.0);
        let row = |k: usize| &self.power[k * self.bins..(k + 1) * self.bins];
        for ((o, a), b) in out.iter_mut().zip(row(i)).zip(row(next)) {
            *o += share * (a + (b - a) * t);
        }
    }
}

/// The powers of a frame and their logarithms, or their averages over time.
struct Frame {
    power: Vec<f32>,
    /// Log power; in an average the mean log power minus the log mean power.
    log: Vec<f32>,
    /// Whether the frame (of an average: the one in its middle) is above digital silence.
    sounds: bool,
}

/// Walks through the frames of one channel and takes the readings.
struct Reader {
    /// The averages reach this many frames to each side ...
    reach: usize,
    /// ... and stand this many frames apart.
    stride: usize,
    /// How many averages there will be.
    total: usize,
    /// The window of a reading reaches this many averages to each side ...
    window: usize,
    /// ... and the readings stand this many averages apart.
    step: usize,
    /// Averages in a stretch of [`STRETCH_SECONDS`].
    stretch: usize,
    /// Reach of the average over the lifts, in readings.
    calm: usize,
    silent_power: f32,
    /// The floor percentile of noise as a fraction of its mean.
    floor_to_mean: f32,
    /// The frames the next average needs, up to the last one seen.
    recent: VecDeque<Frame>,
    seen: usize,
    /// The averages the next reading needs, up to the last one taken.
    averages: VecDeque<Frame>,
    taken: usize,
    readings: Readings,
}

impl Reader {
    fn new(frames: usize, sample_rate: f64, layout: &StftLayout, times: LevelTimes) -> Self {
        let hop = layout.hop() as f64 / sample_rate.max(1.0);
        let reach = ((times.average / hop).round() as usize).max(1);
        let stride = (reach / 2).max(1);
        let apart = hop * stride as f64;
        let cells = Correlation::of(layout).patch(2 * reach + 1, 3);
        Self {
            reach,
            stride,
            total: frames.div_ceil(stride),
            window: ((times.window / apart).round() as usize).max(4),
            step: ((READING_SECONDS / apart).round() as usize).max(1),
            stretch: ((STRETCH_SECONDS / apart).round() as usize).max(4),
            calm: (times.calm / READING_SECONDS).round() as usize,
            silent_power: SILENT_POWER * layout.size() as f32,
            floor_to_mean: mean_power_quantile(cells, FLOOR_Z) as f32,
            recent: VecDeque::new(),
            seen: 0,
            averages: VecDeque::new(),
            taken: 0,
            readings: Readings::new(layout.bins(), sample_rate / layout.size() as f64),
        }
    }

    /// Takes the next frame.
    fn push(&mut self, x: &[Complex32]) {
        let power: Vec<f32> = x.iter().map(Complex32::norm_sqr).collect();
        self.recent.push_back(Frame {
            log: power.iter().map(|p| (p + LOG_FLOOR).ln()).collect(),
            sounds: power.iter().sum::<f32>() > self.silent_power * x.len() as f32,
            power,
        });
        self.seen += 1;
        while self.seen > self.taken * self.stride + self.reach {
            self.take_average();
        }
    }

    /// Takes the averages at the end of the sound, which have fewer frames.
    fn finish(&mut self) {
        while self.seen > self.taken * self.stride {
            self.take_average();
        }
    }

    /// Averages the frames around the next place, and takes the readings that waited for it.
    fn take_average(&mut self) {
        let centre = self.taken * self.stride;
        let from = centre.saturating_sub(self.reach);
        let first = self.seen - self.recent.len();
        self.recent.drain(..from - first);
        let rows = self.recent.len().min(centre + self.reach + 1 - from);
        let part = 1.0 / rows.max(1) as f32;
        let bins = self.readings.bins;
        let mut mean = Frame {
            power: vec![0.0; bins],
            log: vec![0.0; bins],
            sounds: self.recent.get(centre - from).is_some_and(|f| f.sounds),
        };
        for row in self.recent.iter().take(rows) {
            for (m, p) in mean.power.iter_mut().zip(&row.power) {
                *m += part * p;
            }
            for (m, l) in mean.log.iter_mut().zip(&row.log) {
                *m += part * l;
            }
        }
        for (l, p) in mean.log.iter_mut().zip(&mean.power) {
            *l -= (p + LOG_FLOOR).ln();
        }
        smooth_bins(&mut mean.power, 1);
        if mean.sounds {
            for (sum, p) in self.readings.power.iter_mut().zip(&mean.power) {
                *sum += p;
            }
        }
        self.averages.push_back(mean);
        self.taken += 1;
        while let Some(window) = self.next_window()
            && window.end <= self.taken
        {
            self.take_reading(window);
        }
        if let Some(window) = self.next_window() {
            let first = self.taken - self.averages.len();
            let done = window.start.saturating_sub(first).min(self.averages.len());
            self.averages.drain(..done);
        }
    }

    /// The averages the next reading looks at; `None` after the last one.
    fn next_window(&self) -> Option<core::ops::Range<usize>> {
        let centre = self.readings.sounds.len() * self.step;
        (centre < self.total).then(|| {
            let last = self.total.saturating_sub(2 * self.window);
            let from = centre.saturating_sub(self.window).min(last);
            from..(from + 2 * self.window).min(self.total)
        })
    }

    /// Reads floor, shares and fluctuation from the averages in `window`.
    fn take_reading(&mut self, window: core::ops::Range<usize>) {
        let first = self.taken - self.averages.len();
        let rows: Vec<&Frame> = self
            .averages
            .range(window.start - first..window.end - first)
            .filter(|r| r.sounds)
            .collect();
        let sounds = rows.len() >= FEWEST_AVERAGES;
        self.readings.sounds.push(sounds);
        let part = 1.0 / rows.len().max(1) as f32;
        let mut column = vec![0.0f32; rows.len()];
        let mut limits = Vec::with_capacity(self.readings.bins);
        let mut power = Vec::with_capacity(self.readings.bins);
        for b in 0..self.readings.bins {
            let (mut near, mut sum, mut low) = (0usize, 0.0f32, 0.0f32);
            if sounds {
                for (c, r) in column.iter_mut().zip(&rows) {
                    *c = r.power[b];
                }
                power.push(column.iter().sum());
                low = percentile(&mut column, FLOOR_PERCENT);
                for r in rows.iter().filter(|r| r.power[b] < low * NEAR_FLOOR) {
                    near += 1;
                    sum += r.log[b];
                }
            }
            limits.push(low * NEAR_FLOOR);
            self.readings.floor.push(low / self.floor_to_mean);
            self.readings.share.push(near as f32 * part);
            self.readings.fluctuation.push(sum * part);
        }
        let parts = self.readings.loudness(&power);
        let (best, alone) = best_stretch(&rows, &limits, &parts, self.stretch);
        self.readings.stretch.extend(best);
        self.readings.alone.push(alone);
    }
}

/// The share of cells under `limits` (per bin) in the stretch of `length` neighbouring `rows`
/// where it is largest: in the band around each bin, and in all bins, which count by their
/// `parts`. 0 when there are fewer rows.
fn best_stretch(rows: &[&Frame], limits: &[f32], parts: &[f32], length: usize) -> (Vec<f32>, f32) {
    let bins = limits.len();
    let mut best = vec![0.0f32; bins + 1];
    let mut sum = best.clone();
    if rows.len() < length {
        best.truncate(bins);
        return (best, 0.0);
    }
    let near: Vec<Vec<f32>> = rows
        .iter()
        .map(|r| {
            let cells = r.power.iter().zip(limits);
            let cells: Vec<f32> = cells.map(|(p, l)| f32::from(p < l)).collect();
            let mut near = band_mean(&cells);
            near.push(cells.iter().zip(parts).map(|(c, p)| c * p).sum());
            near
        })
        .collect();
    for (i, row) in near.iter().enumerate() {
        for (s, n) in sum.iter_mut().zip(row) {
            *s += n;
        }
        if let Some(gone) = i.checked_sub(length) {
            for (s, n) in sum.iter_mut().zip(&near[gone]) {
                *s -= n;
            }
        }
        if i + 1 >= length {
            for (b, s) in best.iter_mut().zip(&sum) {
                *b = b.max(s / length as f32);
            }
        }
    }
    let alone = best.pop().unwrap_or(0.0);
    (best, alone)
}

/// What is known of one channel once all its windows were read, `[reading][bin]`.
struct Readings {
    bins: usize,
    bin_hz: f64,
    /// The power of the whole sound, `[bin]`.
    power: Vec<f32>,
    /// Whether the window held enough sound for a floor.
    sounds: Vec<bool>,
    floor: Vec<f32>,
    share: Vec<f32>,
    /// The share of the band around the bin in its best stretch of [`STRETCH_SECONDS`].
    stretch: Vec<f32>,
    /// Mean log power minus log mean power near the floor, times the share.
    fluctuation: Vec<f32>,
    /// The share of all that can be heard in its best stretch of the same length, `[reading]`.
    alone: Vec<f32>,
}

impl Readings {
    fn new(bins: usize, bin_hz: f64) -> Self {
        Self {
            bins,
            bin_hz,
            power: vec![0.0; bins],
            sounds: Vec::new(),
            floor: Vec::new(),
            share: Vec::new(),
            stretch: Vec::new(),
            fluctuation: Vec::new(),
            alone: Vec::new(),
        }
    }

    /// The part each bin has in the loudness of a sound with this `power` per bin.
    fn loudness(&self, power: &[f32]) -> Vec<f32> {
        let loudness = power.iter().enumerate().map(|(b, p)| {
            let hz = (b as f64 * self.bin_hz) as f32;
            p.powf(LOUDNESS_POWER) / (hz + EAR_HZ)
        });
        let mut parts: Vec<f32> = loudness.collect();
        let whole = parts.iter().sum::<f32>().max(f32::MIN_POSITIVE);
        for p in &mut parts {
            *p /= whole;
        }
        parts
    }

    /// The readings that hold sound: their rows of floors and shares.
    fn sounding(&self) -> impl Iterator<Item = (&[f32], &[f32])> {
        let rows = self
            .floor
            .chunks_exact(self.bins)
            .zip(self.share.chunks_exact(self.bins));
        rows.zip(&self.sounds).filter(|(_, s)| **s).map(|(r, _)| r)
    }

    /// The noise power per reading, with the lifts averaged over `calm` readings to each side.
    fn level(mut self, calm: usize) -> Vec<f32> {
        if self.sounding().next().is_none() {
            return vec![0.0; self.floor.len()];
        }
        let (lowest, stays) = self.lowest();
        self.compare(&lowest, &stays);
        let bins = self.bins;
        let mut sorted = Vec::new();
        for (b, lowest) in lowest.iter().enumerate() {
            let likeness: Vec<f32> = self.share.iter().skip(b).step_by(bins).copied().collect();
            let lifts = self.fluctuation.iter().skip(b).step_by(bins);
            let mut lifts: Vec<f32> = lifts.copied().collect();
            // The lift at nearly all moments that look like noise is the plain noise; less than
            // that is a fade.
            sorted.clear();
            for (lift, like) in lifts.iter().zip(&likeness) {
                if *like > 0.5 {
                    sorted.push(*lift);
                }
            }
            let usual = if sorted.is_empty() {
                1.0
            } else {
                percentile(&mut sorted, USUAL_PERCENT)
            };
            for (lift, like) in lifts.iter_mut().zip(&likeness) {
                *lift = like * (*lift - usual).max(0.0);
            }
            smooth_bins(&mut lifts, calm);
            sorted.clear();
            for (like, sounds) in likeness.iter().zip(&self.sounds) {
                if *sounds {
                    sorted.push(*like);
                }
            }
            let alone = likeness.iter().zip(&self.alone).map(|(l, a)| l * a);
            let seen = percentile(&mut sorted, SEEN_PERCENT);
            let plain = usual * alone.fold(seen, f32::max);
            let floors = self.floor.iter_mut().skip(b).step_by(bins);
            for ((floor, lift), sounds) in floors.zip(&lifts).zip(&self.sounds) {
                let level = lowest * (plain + lift);
                *floor = if *sounds {
                    level.min(OVER_FLOOR * *floor)
                } else {
                    level
                };
            }
        }
        self.floor
    }

    /// The lowest floor per bin, and how much (0..=1) each bin is a line that never leaves.
    fn lowest(&self) -> (Vec<f32>, Vec<f32>) {
        let mut lowest = vec![f32::MAX; self.bins];
        let mut count = 0usize;
        for (floor, _) in self.sounding() {
            count += 1;
            for (l, f) in lowest.iter_mut().zip(floor) {
                *l = l.min(*f);
            }
        }
        for l in &mut lowest {
            *l = l.max(TINY_POWER);
        }
        let mut stays = vec![0.0f32; self.bins];
        for (floor, share) in self.sounding() {
            for (((s, f), l), share) in stays.iter_mut().zip(floor).zip(&lowest).zip(share) {
                if *f < STAYS_WITHIN * l {
                    *s += share / count as f32;
                }
            }
        }
        smooth_bins(&mut stays, 1);
        let mut around = Vec::new();
        let mut capped = lowest.clone();
        for (b, (low, stay)) in capped.iter_mut().zip(&mut stays).enumerate() {
            *stay = if count < FEWEST_READINGS {
                0.0
            } else {
                ramp(*stay, STAYS_SHARE)
            };
            let reach = (b / 10).max(8);
            let to = (b + reach + 1).min(lowest.len());
            around.clear();
            around.extend_from_slice(&lowest[b.saturating_sub(reach)..to]);
            let limit = PEAK_LIMIT * percentile(&mut around, 50);
            *low += (1.0 - *stay) * (low.min(limit) - *low);
        }
        (capped, stays)
    }

    /// Turns the shares into the likeness to noise (0..=1), the fluctuations into the lift of the
    /// band over the lowest floors (1 or more), and the shares of all that can be heard into the
    /// certainty (0..=1) that the noise is heard alone in a window.
    fn compare(&mut self, lowest: &[f32], stays: &[f32]) {
        let bins = self.bins;
        let parts = self.loudness(&self.power);
        for (alone, floor) in self.alone.iter_mut().zip(self.floor.chunks_exact(bins)) {
            let cells = floor.iter().zip(lowest).zip(&parts);
            let low = cells.filter(|((f, l), _)| **f < STAYS_WITHIN * **l);
            let low = ramp(low.map(|(_, p)| p).sum(), LOWEST_SHARE);
            *alone = smooth_step(ramp(*alone, ALONE_SHARE)) * smooth_step(low);
        }
        let centres = band_centres(bins);
        let mut band = Vec::new();
        let rows = self
            .floor
            .chunks_exact(bins)
            .zip(self.share.chunks_exact_mut(bins))
            .zip(self.stretch.chunks_exact(bins))
            .zip(self.fluctuation.chunks_exact_mut(bins));
        for ((((floor, share), stretch), fluctuation), sounds) in rows.zip(&self.sounds) {
            if !sounds {
                share.fill(0.0);
                fluctuation.fill(1.0);
                continue;
            }
            let (wide_share, wide) = (band_mean(share), band_mean(fluctuation));
            smooth_bins(share, 2);
            smooth_bins(fluctuation, 2);
            for b in 0..bins {
                let near = fluctuation[b] / share[b].max(1.0e-9);
                let unsteady = ramp(near, STEADY).max(stays[b]);
                let calm = 1.0 - ramp(wide[b] / wide_share[b].max(1.0e-9), BUSY);
                let heard = ramp(wide_share[b], SHARE).max(ramp(stretch[b], STRETCH_SHARE));
                share[b] = smooth_step(heard) * smooth_step(calm) * smooth_step(unsteady);
            }
            let mut lifts = Vec::with_capacity(centres.len());
            for c in &centres {
                let reach = (c * 15 / 100).max(12);
                let last = bins.saturating_sub(2 * reach + 1);
                let from = c.saturating_sub(reach).min(last);
                let to = (from + 2 * reach + 1).min(bins);
                band.clear();
                for (f, l) in floor[from..to].iter().zip(&lowest[from..to]) {
                    band.push(f / l);
                }
                lifts.push(percentile(&mut band, BAND_PERCENT).max(1.0));
            }
            for (c, lift) in centres.windows(2).zip(lifts.windows(2)) {
                let width = (c[1] - c[0]) as f32;
                for (i, out) in fluctuation[c[0]..=c[1]].iter_mut().enumerate() {
                    *out = lift[0] + (lift[1] - lift[0]) * (i as f32 / width);
                }
            }
        }
    }
}

/// The way from `range.0` (0) to `range.1` (1), clamped.
fn ramp(x: f32, range: (f32, f32)) -> f32 {
    ((x - range.0) / (range.1 - range.0)).clamp(0.0, 1.0)
}

/// Mean over about 9 % of the bin number to each side.
fn band_mean(v: &[f32]) -> Vec<f32> {
    let mut sums = Vec::with_capacity(v.len() + 1);
    let mut sum = 0.0f64;
    sums.push(sum);
    for x in v {
        sum += f64::from(*x);
        sums.push(sum);
    }
    (0..v.len())
        .map(|b| {
            let reach = (b * 9 / 100).max(4);
            let (from, to) = (b.saturating_sub(reach), (b + reach + 1).min(v.len()));
            ((sums[to] - sums[from]) / (to - from) as f64) as f32
        })
        .collect()
}

/// The bins in the middle of the bands: the first and the last bin, and between them steps
/// that grow with the frequency.
fn band_centres(bins: usize) -> Vec<usize> {
    let mut centres = vec![0];
    let mut b = 0;
    while b + 1 < bins {
        b = (b + (b * 15 / 400).max(3)).min(bins - 1);
        centres.push(b);
    }
    centres
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::float_cmp, reason = "test code")]
    use super::*;
    use crate::random::XorShift32;
    use crate::spectral_edit::ops::default_stft_for;

    const SR: f64 = 48_000.0;
    const SECOND: usize = 48_000;

    fn noise(n: usize, level: f32, seed: u32) -> Vec<f32> {
        let mut r = XorShift32::new(seed);
        (0..n).map(|_| level * r.next_bipolar()).collect()
    }

    /// Mean power per bin of [`noise`] of `level` in a Hann frame of `size` samples.
    fn noise_power(level: f32, size: usize) -> f32 {
        level * level / 3.0 * 0.375 * size as f32
    }

    fn add_tone(x: &mut [f32], hz: f64, amp: f32) {
        for (i, v) in x.iter_mut().enumerate() {
            *v += amp * (core::f64::consts::TAU * hz * i as f64 / SR).sin() as f32;
        }
    }

    /// The level of `x` after each of `seconds`, and the layout.
    fn levels(x: Vec<f32>, seconds: &[f64]) -> (Vec<Vec<f32>>, StftLayout) {
        let layout = default_stft_for(SR, 0);
        let times = LevelTimes::new(1.5, 0.6);
        let level = NoiseLevel::read(&[x], SR, &layout, times, &mut Job::new()).unwrap();
        let at = |s: &f64| {
            let mut out = vec![0.0; layout.bins()];
            let frame = layout.frame_for_sample(s * SR).max(0) as usize;
            level.add_to(frame, 1.0, &mut out);
            out
        };
        (seconds.iter().map(at).collect(), layout)
    }

    fn mean(v: &[f32]) -> f32 {
        v.iter().sum::<f32>() / v.len() as f32
    }

    #[test]
    fn the_quantiles_follow_the_gamma_distribution() {
        // Tenth, 99.9th percentile of chi-square with 20 degrees of freedom, over 20.
        assert!((mean_power_quantile(10.0, FLOOR_Z) / 0.6221 - 1.0).abs() < 0.01);
        assert!((mean_power_quantile(10.0, 3.0902) / 2.2657 - 1.0).abs() < 0.01);
        // Frames that do not share a sample are independent; a Hann bin shares 4/9 and 1/36 of
        // its power with the next two.
        let c = Correlation::of(&default_stft_for(SR, 0));
        assert!((c.bins[0] - 4.0 / 9.0).abs() < 1.0e-3 && (c.bins[1] - 1.0 / 36.0).abs() < 1.0e-3);
        assert!((c.patch(1, 1) - 1.0).abs() < 1.0e-9);
        assert!((1.0..9.0).contains(&c.patch(9, 1)));
    }

    #[test]
    fn steady_noise_gives_its_mean_power() {
        let (l, layout) = levels(noise(3 * SECOND, 0.1, 5), &[0.2, 1.5, 2.8]);
        for l in &l {
            let ratio = mean(&l[10..1000]) / noise_power(0.1, layout.size());
            assert!((0.85..1.1).contains(&ratio), "{ratio}");
        }
    }

    #[test]
    fn the_level_follows_noise_that_gets_louder() {
        let mut x = noise(6 * SECOND, 0.02, 51);
        for v in &mut x[3 * SECOND..] {
            *v *= 3.0;
        }
        let (l, layout) = levels(x, &[1.0, 5.0]);
        for (l, level) in l.iter().zip([0.02, 0.06]) {
            let ratio = mean(&l[10..1000]) / noise_power(level, layout.size());
            assert!((0.75..1.3).contains(&ratio), "{level}: {ratio}");
        }
    }

    #[test]
    fn noise_heard_alone_for_a_moment_is_enough() {
        // 0.7 s of hiss, then a buzzing voice whose notes fade by 14 dB in a quarter of a second
        // and stay over the hiss at every place, however long it goes on.
        for seconds in [4, 16] {
            let mut x = noise(seconds * SECOND, 0.002, 3);
            let start = 7 * SECOND / 10;
            let mut at = start;
            while at < x.len() {
                let (note, into) = ((at - start) / 12_000, (at - start) % 12_000);
                x[at] += 0.5 * (-(into as f32) / 7_200.0).exp();
                at += [240, 300, 270][note % 3];
            }
            let (l, layout) = levels(x, &[0.3, 3.0, seconds as f64 - 0.5]);
            for l in &l {
                let ratio = mean(&l[10..1000]) / noise_power(0.002, layout.size());
                assert!((0.8..1.6).contains(&ratio), "{seconds} s: {ratio}");
            }
        }
    }

    #[test]
    fn a_note_is_no_noise_but_a_line_that_never_leaves_is() {
        let hiss = noise(8 * SECOND, 0.01, 7);
        let mut note = hiss.clone();
        add_tone(&mut note[2 * SECOND..3 * SECOND + SECOND / 2], 1_500.0, 0.1);
        let mut hum = hiss;
        add_tone(&mut hum, 1_500.0, 0.1);
        let bin = 64;
        let (l, layout) = levels(note, &[2.75]);
        let near = mean(&l[0][bin - 2..=bin + 2]) / noise_power(0.01, layout.size());
        assert!(near < 3.0, "{near}");
        // The peak of a sine is (amplitude x size / 4)^2, spread over three bins by the level.
        let (l, layout) = levels(hum, &[2.75]);
        let line = l[0][bin] / (0.1 * layout.size() as f32 / 4.0).powi(2);
        assert!((0.3..1.2).contains(&line), "{line}");
    }

    #[test]
    fn silence_and_very_short_sounds_have_a_finite_level() {
        for x in [
            vec![0.0; SECOND],
            Vec::new(),
            vec![0.5],
            noise(300, 0.1, 1),
            noise(5_000, 0.1, 2),
        ] {
            let (l, _) = levels(x, &[0.0, 0.5, 9.0]);
            assert!(l.iter().flatten().all(|v| v.is_finite() && *v >= 0.0));
        }
        let (l, _) = levels(vec![0.0; SECOND], &[0.5]);
        assert!(l[0].iter().all(|v| *v == 0.0));
    }
}
