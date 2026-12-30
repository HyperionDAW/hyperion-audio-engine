//! Broadband noise reduction: a noise profile learned from a selection, and the suppression pass
//! shared by Spectral De-noise and Voice De-noise.
//!
//! The suppression works per STFT bin, with one gain for all channels. The power is compared
//! with a noise power: learned, read from the programme itself, or a blend. Noise alone throws
//! up single spots far above its mean, so only power that stands out over a whole patch of
//! neighbouring frames and bins counts as sound; the rest goes to the floor. The remaining
//! power over noise ratio, averaged along time or along frequency (whichever says less), feeds
//! one of four gain rules. The gain never drops below a per-bin floor set by the reduction
//! amount; on request the floor rises where quiet sound hides in the noise ([`QuietFloor`]).

use realfft::num_complex::Complex32;

use super::noise_level::{Correlation, LevelTimes, NoiseLevel, mean_power_quantile};
use super::quiet_floor::QuietFloor;
use super::repair::smooth_bins;
use super::stft::{DEFAULT_CHUNK_FRAMES, OfflineStft, SpectralBlock, StftLayout, process_blocks};
use super::{Job, SpectralError, db_to_gain};

/// Shortest audio a noise profile is learned from, in seconds.
pub const MIN_LEARN_SECONDS: f64 = 0.05;

/// Percentile of the per-bin power the profile starts from (with the Rayleigh correction
/// [`PROFILE_PERCENTILE_TO_MEAN`] it estimates the mean robustly against short events).
const PROFILE_PERCENTILE: usize = 35;
/// The 35th percentile of an exponentially distributed power, as a fraction of its mean.
const PROFILE_PERCENTILE_TO_MEAN: f32 = 0.431;
/// The patches in which sound is looked for, as frames and bins to each side: two along a
/// partial, two over an attack. Each spans several frames, because a tick of recorded noise
/// lifts many bins of one frame together.
const PATCHES: [(usize, usize); 4] = [(4, 0), (4, 1), (1, 2), (1, 6)];
/// How much higher the limit of the attack patches is when the whole level is read from the
/// programme: that level is less certain, and recorded noise has short swells.
const READ_LEVEL_MARGIN: f32 = 1.5;
/// Frames to each side in the longest patch.
const LONGEST_PATCH: usize = 4;
/// Neighbouring frames a frame's gain depends on: the longest patch and the average over time.
const CONTEXT_FRAMES: usize = LONGEST_PATCH + 1;
/// Over the limit of a patch, sound fades in over this fraction of the limit.
const FADE_IN: f32 = 0.3;
/// How rarely noise alone passes the limit of a patch, as a power of ten: without artifact
/// control, and how much rarer with all of it.
const FALSE_ALARM: (f64, f64) = (4.0, 5.5);
/// Largest power over noise ratio that is told apart.
const MOST_POWER: f32 = 1.0e5;
/// Smallest noise power used in a division.
const TINY_POWER: f32 = 1.0e-20;
/// Below this frequency the low band scale applies.
const LOW_BAND_HZ: f64 = 300.0;
/// Above this frequency the high band scale applies.
const HIGH_BAND_HZ: f64 = 6000.0;

/// Calls `visit(channel, bins)` for every STFT frame of `audio[..len]`, channel by channel.
pub(crate) fn analyse_frames(
    audio: &[Vec<f32>],
    len: usize,
    layout: &StftLayout,
    job: &Job<'_>,
    mut visit: impl FnMut(usize, &[Complex32]),
) -> Result<(), SpectralError> {
    let mut stft = OfflineStft::new(*layout)?;
    let mut bins = vec![Complex32::default(); layout.bins()];
    for (ch, data) in audio.iter().enumerate() {
        let signal = &data[..len.min(data.len())];
        for f in 0..layout.num_frames(signal.len()) {
            if f % 256 == 0 {
                job.check()?;
            }
            stft.forward(signal, layout.frame_start(f), &mut bins);
            visit(ch, &bins);
        }
    }
    Ok(())
}

/// [`analyse_frames`] without the frames that reach over an end of the audio (or over `len`):
/// they hold the jump into silence, which has every frequency.
pub(crate) fn analyse_whole_frames(
    audio: &[Vec<f32>],
    len: usize,
    layout: &StftLayout,
    job: &Job<'_>,
    mut visit: impl FnMut(usize, &[Complex32]),
) -> Result<(), SpectralError> {
    let (mut channel, mut frame) = (0usize, 0usize);
    analyse_frames(audio, len, layout, job, |ch, x| {
        if ch != channel {
            (channel, frame) = (ch, 0);
        }
        let start = layout.frame_start(frame);
        frame += 1;
        if start >= 0 && start as usize + layout.size() <= audio[ch].len().min(len) {
            visit(ch, x);
        }
    })
}

/// The value at `percent` of `v` (partially reorders `v`); 0 for an empty slice.
pub(crate) fn percentile(v: &mut [f32], percent: usize) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    let k = (v.len() * percent / 100).min(v.len() - 1);
    let (_, value, _) = v.select_nth_unstable_by(k, f32::total_cmp);
    *value
}

/// The noise power spectrum learned from a noise-only stretch of audio: one value per bin of
/// the STFT it was learned with (all channels pooled).
#[derive(Debug, Clone, PartialEq)]
pub struct NoiseProfile {
    /// FFT size of the analysis.
    pub fft_size: usize,
    /// Sample rate of the analysed audio.
    pub sample_rate: f64,
    /// Length of the analysed audio, in seconds.
    pub seconds: f64,
    /// Mean power per bin (`fft_size / 2 + 1` values).
    pub power: Vec<f32>,
}

impl NoiseProfile {
    /// Learns the profile of `audio` (planar, equal lengths) with `layout`. The per-bin value
    /// is the average of the mean power and the bias-corrected 35th percentile, so a short
    /// louder event in the stretch moves it less than a plain mean would. Frames that reach over
    /// an end of the stretch only count when no whole frame fits in.
    ///
    /// # Errors
    /// [`LearnError::TooShort`] under [`MIN_LEARN_SECONDS`]; cancellation and STFT errors.
    pub fn learn(
        audio: &[Vec<f32>],
        sample_rate: f64,
        layout: &StftLayout,
        job: &mut Job<'_>,
    ) -> Result<Self, LearnError> {
        let len = audio.first().map_or(0, Vec::len);
        if audio.is_empty() || (len as f64) < MIN_LEARN_SECONDS * sample_rate {
            return Err(LearnError::TooShort);
        }
        let bins = layout.bins();
        let mut pool: Vec<Vec<f32>> = vec![Vec::new(); bins];
        let collect = |_: usize, x: &[Complex32]| {
            for (p, v) in pool.iter_mut().zip(x) {
                p.push(v.norm_sqr());
            }
        };
        if len < layout.size() {
            analyse_frames(audio, len, layout, job, collect)?;
        } else {
            analyse_whole_frames(audio, len, layout, job, collect)?;
        }
        let power = pool
            .iter_mut()
            .map(|v| {
                let mean = v.iter().map(|p| f64::from(*p)).sum::<f64>() / v.len().max(1) as f64;
                let low = percentile(v, PROFILE_PERCENTILE) / PROFILE_PERCENTILE_TO_MEAN;
                0.5 * low + 0.5 * mean as f32
            })
            .collect();
        job.report(1.0)?;
        Ok(Self {
            fft_size: layout.size(),
            sample_rate,
            seconds: len as f64 / sample_rate,
            power,
        })
    }

    /// True when the profile holds one finite value per bin of its FFT size.
    pub fn is_valid(&self) -> bool {
        self.fft_size >= 2
            && self.sample_rate > 0.0
            && self.power.len() == self.fft_size / 2 + 1
            && self.power.iter().all(|p| p.is_finite() && *p >= 0.0)
    }

    /// The profile on the bins of another analysis (`layout` at `sample_rate`): linear
    /// interpolation over frequency, scaled by the FFT size ratio (the power of a frame grows
    /// with its length). Empty when the profile is not valid.
    pub fn resampled(&self, layout: &StftLayout, sample_rate: f64) -> Vec<f32> {
        if !self.is_valid() {
            return Vec::new();
        }
        let last = self.power.len() - 1;
        let ratio = layout.size() as f32 / self.fft_size as f32;
        (0..layout.bins())
            .map(|b| {
                let pos = layout.bin_hz(b, sample_rate) * self.fft_size as f64 / self.sample_rate;
                let i = (pos.floor().max(0.0) as usize).min(last);
                let frac = (pos - i as f64).clamp(0.0, 1.0) as f32;
                let next = self.power[(i + 1).min(last)];
                (self.power[i] + (next - self.power[i]) * frac) * ratio
            })
            .collect()
    }

    /// The profile as bytes (little-endian: FFT size `u32`, sample rate `f64`, seconds `f64`,
    /// then the powers as `f32`), for saving with a project.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(20 + 4 * self.power.len());
        out.extend_from_slice(&u32::try_from(self.fft_size).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(&self.sample_rate.to_le_bytes());
        out.extend_from_slice(&self.seconds.to_le_bytes());
        for p in &self.power {
            out.extend_from_slice(&p.to_le_bytes());
        }
        out
    }

    /// Reads [`to_bytes`](Self::to_bytes); `None` when the bytes do not hold a valid profile.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let fft_size = u32::from_le_bytes(bytes.get(0..4)?.try_into().ok()?) as usize;
        let sample_rate = f64::from_le_bytes(bytes.get(4..12)?.try_into().ok()?);
        let seconds = f64::from_le_bytes(bytes.get(12..20)?.try_into().ok()?);
        let power = bytes
            .get(20..)?
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        let p = Self {
            fft_size,
            sample_rate,
            seconds,
            power,
        };
        (p.is_valid() && bytes.len() == 20 + 4 * p.power.len()).then_some(p)
    }
}

/// Why learning failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LearnError {
    /// Less audio than [`MIN_LEARN_SECONDS`].
    TooShort,
    /// Cancelled, or an STFT error.
    Spectral(SpectralError),
}

impl From<SpectralError> for LearnError {
    fn from(e: SpectralError) -> Self {
        Self::Spectral(e)
    }
}

impl core::fmt::Display for LearnError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TooShort => f.write_str("select at least 50 ms of noise to learn from"),
            Self::Spectral(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for LearnError {}

/// The rule turning the power over noise ratio of the sound, `ξ`, into a suppression gain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GainRule {
    /// Gentle: `√(ξ / (1 + ξ))`.
    Wiener,
    /// Standard: `ξ / (1 + ξ)`, the plain Wiener gain, which leaves the least squared error.
    /// Despite the name this is neither the OM-LSA nor the MMSE-LSA estimator.
    #[default]
    OmLsa,
    /// Aggressive: `√((ξ - 1) / (ξ + 1))`, nothing under the noise.
    Subtraction,
    /// Surgical: passes sound more than 3 dB above the noise, mutes the rest.
    Gate,
}

impl GainRule {
    /// The rule at `index` of the editor's list (Wiener, OM-LSA, subtraction, gate).
    pub fn from_index(index: usize) -> Self {
        match index {
            0 => Self::Wiener,
            2 => Self::Subtraction,
            3 => Self::Gate,
            _ => Self::OmLsa,
        }
    }

    fn gain(self, ratio: f32) -> f32 {
        match self {
            Self::Wiener => (ratio / (1.0 + ratio)).sqrt(),
            Self::OmLsa => ratio / (1.0 + ratio),
            Self::Subtraction => ((ratio - 1.0) / (ratio + 1.0)).max(0.0).sqrt(),
            Self::Gate => {
                if ratio > 2.0 {
                    1.0
                } else {
                    0.0
                }
            }
        }
    }
}

/// Where the noise estimate comes from.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum NoiseSource {
    /// The learned profile only.
    #[default]
    Learned,
    /// The level read from the programme itself only.
    Adaptive,
    /// The learned profile moved `amount` (0..=1) of the way to the adaptive estimate.
    Blend(f32),
}

/// Settings of [`denoise`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DenoiseOptions {
    /// Where the noise estimate comes from (without a profile it is adaptive anyway).
    pub source: NoiseSource,
    /// Gain rule.
    pub rule: GainRule,
    /// Largest reduction, in dB (the gain floor).
    pub reduction_db: f32,
    /// Raises (positive) or lowers the noise estimate, in dB.
    pub threshold_db: f32,
    /// Artifact control, 0..=1: how clearly a spot must stand out of the noise to be kept.
    pub smoothing: f32,
    /// Gain smoothing across frequency, 0..=1 (up to ±6 bins).
    pub freq_smoothing: f32,
    /// 0..=1: lowers the floor where the learned noise is louder than its average, so the
    /// residual noise comes out flatter. Needs a learned profile.
    pub whitening: f32,
    /// Reduction scale below 300 Hz (1 = as set).
    pub low_scale: f32,
    /// Reduction scale above 6 kHz.
    pub high_scale: f32,
    /// Above 0: nothing is taken below this frequency, in Hz. The reduction grows over the
    /// octave above it.
    pub lows_kept_hz: f64,
    /// Takes less where quiet sound hides in the noise between clear sound: the end of a note, a
    /// breath, the body of a soft drum.
    pub keep_quiet: bool,
    /// How slowly the adaptive level follows the noise, in seconds.
    pub adaptive_seconds: f64,
    /// How much the power is averaged before the adaptive level is read, 0..=1.
    pub adaptive_alpha: f32,
}

impl Default for DenoiseOptions {
    fn default() -> Self {
        Self {
            source: NoiseSource::Learned,
            rule: GainRule::OmLsa,
            reduction_db: 12.0,
            threshold_db: 0.0,
            smoothing: 0.5,
            freq_smoothing: 0.3,
            whitening: 0.0,
            low_scale: 1.0,
            high_scale: 1.0,
            lows_kept_hz: 0.0,
            keep_quiet: false,
            adaptive_seconds: 1.5,
            adaptive_alpha: 0.85,
        }
    }
}

/// A patch of frames and bins in which sound is looked for.
#[derive(Debug, Clone, Copy)]
struct Patch {
    /// Frames to each side.
    frames: usize,
    /// Bins to each side.
    bins: usize,
    /// The mean power over noise ratio noise alone hardly ever reaches in the patch.
    limit: f32,
}

/// The patches of `layout` for an artifact control of `smoothing` and a level of which the
/// share `read` comes from the programme (both 0..=1).
fn patches(layout: &StftLayout, smoothing: f32, read: f32) -> [Patch; PATCHES.len()] {
    let near = Correlation::of(layout);
    let rare = 10f64.powf(-(FALSE_ALARM.0 + FALSE_ALARM.1 * f64::from(smoothing)));
    let z = upper_quantile(rare);
    PATCHES.map(|(frames, bins)| {
        let limit = mean_power_quantile(near.patch(2 * frames + 1, 2 * bins + 1), z) as f32;
        let attack = frames < bins;
        let margin = if attack {
            1.0 + (READ_LEVEL_MARGIN - 1.0) * read
        } else {
            1.0
        };
        Patch {
            frames,
            bins,
            limit: limit * margin,
        }
    })
}

/// The value a normal variable exceeds with probability `p` (0 to 0.5; Abramowitz and Stegun
/// 26.2.23, within 0.0005).
fn upper_quantile(p: f64) -> f64 {
    let t = (-2.0 * p.max(f64::MIN_POSITIVE).ln()).max(0.0).sqrt();
    let over = 2.515_517 + t * (0.802_853 + t * 0.010_328);
    let under = 1.0 + t * (1.432_788 + t * (0.189_269 + t * 0.001_308));
    t - over / under
}

/// Rows of `bins` values, one per frame of a block.
#[derive(Default)]
pub(super) struct Rows {
    bins: usize,
    data: Vec<f32>,
}

impl Rows {
    /// Makes `frames` rows of `bins` zeros.
    pub(super) fn reset(&mut self, frames: usize, bins: usize) {
        self.bins = bins;
        self.data.clear();
        self.data.resize(frames * bins, 0.0);
    }

    pub(super) fn row(&self, frame: usize) -> &[f32] {
        &self.data[frame * self.bins..(frame + 1) * self.bins]
    }

    pub(super) fn row_mut(&mut self, frame: usize) -> &mut [f32] {
        &mut self.data[frame * self.bins..(frame + 1) * self.bins]
    }

    /// The rows of `frame` and `reach` neighbours to each side (fewer at the ends).
    fn around(&self, frame: usize, reach: usize) -> impl ExactSizeIterator<Item = &[f32]> {
        let to = (frame + reach + 1) * self.bins;
        let from = frame.saturating_sub(reach) * self.bins;
        self.data[from..to.min(self.data.len())].chunks_exact(self.bins)
    }
}

/// Writes to `out` how surely the cells of `frame` belong to sound, 0 to 1. `ratio` holds power
/// over noise; `sum` is work space of one row.
fn find_sound(ratio: &Rows, frame: usize, patches: &[Patch], sum: &mut [f32], out: &mut [f32]) {
    out.fill(0.0);
    for p in patches {
        sum.fill(0.0);
        // One bin alone may give at most twice the limit, so that a patch needs several.
        let most = 2.0 * p.limit;
        let rows = ratio.around(frame, p.frames);
        let scale = 1.0 / (rows.len() as f32 * p.limit);
        for row in rows {
            for (s, r) in sum.iter_mut().zip(row) {
                *s += r.min(most);
            }
        }
        smooth_bins(sum, p.bins);
        for (o, s) in out.iter_mut().zip(sum.iter()) {
            *o = o.max((s * scale - 1.0) / FADE_IN);
        }
    }
    for o in out {
        *o = o.min(1.0);
    }
}

/// Reduces the noise in `audio` (planar, equal lengths) with `layout`. `profile` is the
/// learned noise; without one the estimate is adaptive whatever `options.source` says.
///
/// # Errors
/// Cancellation and STFT errors.
pub fn denoise(
    audio: &mut [Vec<f32>],
    sample_rate: f64,
    layout: &StftLayout,
    profile: Option<&NoiseProfile>,
    options: &DenoiseOptions,
    job: &mut Job<'_>,
) -> Result<(), SpectralError> {
    let bins = layout.bins();
    let learned = profile.map_or_else(Vec::new, |p| p.resampled(layout, sample_rate));
    let blend = match options.source {
        _ if learned.is_empty() => 1.0,
        NoiseSource::Learned => 0.0,
        NoiseSource::Adaptive => 1.0,
        NoiseSource::Blend(a) => a.clamp(0.0, 1.0),
    };
    let threshold = db_to_gain(options.threshold_db).powi(2);
    let floor = gain_floors(layout, sample_rate, options, &learned);
    let patches = patches(layout, options.smoothing.clamp(0.0, 1.0), blend);
    let freq_radius = (options.freq_smoothing.clamp(0.0, 1.0) * 6.0).round() as usize;
    // The standard rule keeps partials sharp; it is only smoothed when asked strongly.
    let freq_radius = match options.rule {
        GainRule::OmLsa if options.freq_smoothing > 0.5 => freq_radius.saturating_sub(3),
        GainRule::OmLsa => 0,
        _ => freq_radius,
    };

    // The adaptive level needs a pass of its own over the audio.
    let start = if blend > 0.0 { 0.4 } else { 0.0 };
    let level = if blend > 0.0 {
        let times = LevelTimes::new(options.adaptive_seconds, f64::from(options.adaptive_alpha));
        let level = job.scoped(0.0, start, |job| {
            NoiseLevel::read(audio, sample_rate, layout, times, job)
        })?;
        Some(level)
    } else {
        None
    };
    let mut fixed = learned;
    fixed.resize(bins, 0.0);
    for n in &mut fixed {
        *n *= (1.0 - blend) * threshold;
    }

    let mut quiet = options
        .keep_quiet
        .then(|| QuietFloor::new(layout, sample_rate));
    let context = quiet.as_ref().map_or(CONTEXT_FRAMES, |q| {
        CONTEXT_FRAMES.max(q.reach() + LONGEST_PATCH)
    });

    let mut ratio = Rows::default();
    let mut found = Rows::default();
    let mut sound = Rows::default();
    let mut work = vec![0.0f32; bins];
    let mut gain = vec![0.0f32; bins];
    let mut lowest = floor.clone();
    let input: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
    let edit = |block: &mut SpectralBlock| {
        let (frames, owned) = (block.frames(), block.owned());
        ratio.reset(frames, bins);
        found.reset(frames, bins);
        sound.reset(frames, bins);
        for f in 0..frames {
            work.copy_from_slice(&fixed);
            if let Some(level) = &level {
                level.add_to(block.first_frame() + f, blend * threshold, &mut work);
            }
            let row = ratio.row_mut(f);
            for ch in 0..block.channels() {
                for (r, x) in row.iter_mut().zip(block.frame(ch, f)) {
                    *r += x.norm_sqr();
                }
            }
            let part = 1.0 / block.channels() as f32;
            for (r, n) in row.iter_mut().zip(&work) {
                *r = (*r * part / n.max(TINY_POWER)).min(MOST_POWER);
            }
        }
        let needed = if quiet.is_some() {
            0..frames
        } else {
            owned.start.saturating_sub(1)..(owned.end + 1).min(frames)
        };
        for f in needed {
            find_sound(&ratio, f, &patches, &mut work, found.row_mut(f));
            let cells = found.row(f).iter().zip(ratio.row(f));
            for (s, (found, r)) in sound.row_mut(f).iter_mut().zip(cells) {
                *s = found * r;
            }
        }
        if let Some(quiet) = &mut quiet {
            quiet.read(frames, &ratio, &found);
        }
        for f in owned {
            let rows = sound.around(f, 1);
            let part = 1.0 / rows.len() as f32;
            work.fill(0.0);
            for row in rows {
                for (w, s) in work.iter_mut().zip(row) {
                    *w += part * s;
                }
            }
            gain.copy_from_slice(sound.row(f));
            smooth_bins(&mut gain, 1);
            for (g, along_time) in gain.iter_mut().zip(&work) {
                *g = options.rule.gain(g.min(*along_time));
            }
            smooth_bins(&mut gain, freq_radius);
            if let Some(quiet) = &mut quiet {
                quiet.raise(f, &floor, &mut lowest);
            }
            for (g, lowest) in gain.iter_mut().zip(&lowest) {
                *g = g.max(*lowest);
            }
            for ch in 0..block.channels() {
                for (x, g) in block.frame_mut(ch, f).iter_mut().zip(&gain) {
                    *x *= *g;
                }
            }
        }
        Ok(())
    };
    let out = job.scoped(start, 1.0, |job| {
        process_blocks(&input, layout, context, DEFAULT_CHUNK_FRAMES, job, edit)
    })?;
    for (dst, src) in audio.iter_mut().zip(out) {
        *dst = src;
    }
    Ok(())
}

/// The lowest gain per bin: the reduction, scaled in the low and high bands, lifted towards
/// flat residual noise by whitening, and to 1 in the lows that are kept.
fn gain_floors(
    layout: &StftLayout,
    sample_rate: f64,
    o: &DenoiseOptions,
    learned: &[f32],
) -> Vec<f32> {
    let mean = if learned.is_empty() {
        0.0
    } else {
        learned.iter().map(|v| f64::from(*v)).sum::<f64>() / learned.len() as f64
    };
    (0..layout.bins())
        .map(|b| {
            let hz = layout.bin_hz(b, sample_rate);
            let scale = if hz < LOW_BAND_HZ {
                o.low_scale
            } else if hz > HIGH_BAND_HZ {
                o.high_scale
            } else {
                1.0
            };
            let mut f = db_to_gain(-o.reduction_db * scale.max(0.0));
            if o.whitening > 0.0
                && let Some(&n) = learned.get(b)
                && n > 0.0
            {
                f = f.min(1.0) * (mean / f64::from(n)).powf(0.5 * f64::from(o.whitening)) as f32;
                f = f.min(1.0);
            }
            let f = f.clamp(0.0, 1.0);
            if o.lows_kept_hz > 0.0 {
                let kept = (1.0 - (hz / o.lows_kept_hz).log2()).clamp(0.0, 1.0) as f32;
                f + (1.0 - f) * kept
            } else {
                f
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::float_cmp, reason = "test code")]
    use super::*;
    use crate::random::XorShift32;
    use crate::spectral_edit::ops::default_stft_for;

    const SR: f64 = 48_000.0;

    fn noise(n: usize, level: f32, seed: u32) -> Vec<f32> {
        let mut r = XorShift32::new(seed);
        (0..n).map(|_| level * r.next_bipolar()).collect()
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
    }

    fn tone(n: usize, hz: f64, amp: f32) -> Vec<f32> {
        (0..n)
            .map(|i| amp * (2.0 * core::f64::consts::PI * hz * i as f64 / SR).sin() as f32)
            .collect()
    }

    #[test]
    fn a_profile_learns_the_noise_power_and_survives_bytes_and_resizing() {
        let layout = default_stft_for(SR, 0);
        let audio = vec![noise(3 * 48_000, 0.1, 7)];
        let p = NoiseProfile::learn(&audio, SR, &layout, &mut Job::new()).unwrap();
        assert!(p.is_valid());
        assert_eq!(p.power.len(), layout.bins());
        // White noise: a flat profile away from DC and Nyquist.
        let mid: Vec<f32> = p.power[100..900].to_vec();
        let avg = mid.iter().sum::<f32>() / mid.len() as f32;
        // Each bin is an estimate from about 280 frames that overlap by three quarters: allow
        // its spread, but the low and high halves agree closely.
        assert!(mid.iter().all(|v| (v / avg - 1.0).abs() < 0.5));
        let half = |s: &[f32]| s.iter().sum::<f32>() / s.len() as f32;
        assert!((half(&mid[..400]) / half(&mid[400..]) - 1.0).abs() < 0.1);
        assert_eq!(NoiseProfile::from_bytes(&p.to_bytes()), Some(p.clone()));
        assert_eq!(NoiseProfile::from_bytes(&p.to_bytes()[..30]), None);
        // Twice the FFT size: twice the power per bin.
        let big = p.resampled(&default_stft_for(SR, 1), SR);
        assert_eq!(big.len(), default_stft_for(SR, 1).bins());
        assert!((big[400] / p.power[200] - 2.0).abs() < 0.3);
        let short = vec![vec![0.0; 1_000]];
        assert_eq!(
            NoiseProfile::learn(&short, SR, &layout, &mut Job::new()),
            Err(LearnError::TooShort)
        );
    }

    fn snr_gain(rule: GainRule, source: NoiseSource) -> (f32, f32) {
        let n = 96_000;
        let hiss = noise(n, 0.05, 11);
        // A tone switching on and off every 0.3 s: a steady tone would be noise to the
        // adaptive estimators.
        let music: Vec<f32> = tone(n, 1000.0, 0.3)
            .iter()
            .enumerate()
            .map(|(i, v)| if (i / 14_400) % 2 == 0 { *v } else { 0.0 })
            .collect();
        let mut audio = vec![
            hiss.iter()
                .zip(&music)
                .map(|(a, b)| a + b)
                .collect::<Vec<_>>(),
        ];
        let layout = default_stft_for(SR, 0);
        let profile =
            NoiseProfile::learn(&[noise(24_000, 0.05, 99)], SR, &layout, &mut Job::new()).unwrap();
        let o = DenoiseOptions {
            source,
            rule,
            reduction_db: 20.0,
            ..DenoiseOptions::default()
        };
        denoise(&mut audio, SR, &layout, Some(&profile), &o, &mut Job::new()).unwrap();
        // Residual noise and kept tone over the middle second.
        let out = &audio[0][24_000..72_000];
        let kept: Vec<f32> = out
            .iter()
            .zip(&music[24_000..72_000])
            .map(|(o, m)| o - m)
            .collect();
        (
            rms(&kept) / rms(&hiss[24_000..72_000]),
            rms(out) / rms(&music[24_000..72_000]),
        )
    }

    #[test]
    fn every_rule_lowers_the_noise_and_keeps_the_tone() {
        for rule in [
            GainRule::Wiener,
            GainRule::OmLsa,
            GainRule::Subtraction,
            GainRule::Gate,
        ] {
            let (residual, level) = snr_gain(rule, NoiseSource::Learned);
            assert!(residual < 0.45, "{rule:?} residual {residual}");
            assert!((level - 1.0).abs() < 0.2, "{rule:?} tone level {level}");
        }
        for source in [NoiseSource::Adaptive, NoiseSource::Blend(0.5)] {
            let (residual, level) = snr_gain(GainRule::OmLsa, source);
            assert!(residual < 0.6, "{source:?} residual {residual}");
            assert!((level - 1.0).abs() < 0.2, "{source:?} tone level {level}");
        }
    }

    #[test]
    fn the_floor_limits_the_reduction() {
        let layout = default_stft_for(SR, 0);
        let hiss = noise(96_000, 0.05, 3);
        let profile =
            NoiseProfile::learn(std::slice::from_ref(&hiss), SR, &layout, &mut Job::new()).unwrap();
        let mut audio = vec![hiss.clone()];
        let o = DenoiseOptions {
            rule: GainRule::Gate,
            reduction_db: 6.0,
            smoothing: 0.0,
            ..DenoiseOptions::default()
        };
        denoise(&mut audio, SR, &layout, Some(&profile), &o, &mut Job::new()).unwrap();
        let ratio = rms(&audio[0][24_000..72_000]) / rms(&hiss[24_000..72_000]);
        // At least the 6 dB floor (0.5) stays; bins over the gate threshold add a little.
        assert!((0.49..0.6).contains(&ratio), "{ratio}");
    }

    /// Energy of `a - b` over the energy of `b`, in dB.
    fn change_db(a: &[f32], b: &[f32]) -> f32 {
        let gap: Vec<f32> = a.iter().zip(b).map(|(a, b)| a - b).collect();
        20.0 * (rms(&gap) / rms(b)).max(1.0e-9).log10()
    }

    fn adaptive(reduction_db: f32) -> DenoiseOptions {
        DenoiseOptions {
            source: NoiseSource::Adaptive,
            reduction_db,
            ..DenoiseOptions::default()
        }
    }

    #[test]
    fn lows_that_are_kept_stay_as_they_are() {
        // Noise below about 300 Hz.
        let mut x = noise(3 * 48_000, 0.5, 21);
        for _ in 0..4 {
            let mut low = 0.0;
            for v in &mut x {
                low += 0.04 * (*v - low);
                *v = low;
            }
        }
        let after = |lows_kept_hz: f64| {
            let o = DenoiseOptions {
                source: NoiseSource::Adaptive,
                reduction_db: 12.0,
                lows_kept_hz,
                ..DenoiseOptions::default()
            };
            let mut y = vec![x.clone()];
            let layout = default_stft_for(SR, 1);
            denoise(&mut y, SR, &layout, None, &o, &mut Job::new()).unwrap();
            y.remove(0)
        };
        let kept = after(2000.0);
        let change: Vec<f32> = kept.iter().zip(&x).map(|(y, x)| y - x).collect();
        assert!(rms(&change) < 3e-3 * rms(&x), "{}", rms(&change) / rms(&x));
        let lowered = rms(&after(0.0)) / rms(&x);
        assert!(lowered < 0.5, "{lowered}");
    }

    #[test]
    fn noise_alone_comes_out_even_without_single_spots() {
        let layout = default_stft_for(SR, 0);
        let mut job = Job::new();
        let profile = NoiseProfile::learn(&[noise(48_000, 0.05, 6)], SR, &layout, &mut job);
        let hiss = noise(96_000, 0.05, 5);
        for profile in [profile.ok(), None] {
            let mut audio = vec![hiss.clone()];
            let o = DenoiseOptions {
                reduction_db: 20.0,
                ..DenoiseOptions::default()
            };
            denoise(&mut audio, SR, &layout, profile.as_ref(), &o, &mut job).unwrap();
            // The hiss 20 dB lower and nothing else.
            let plain: Vec<f32> = hiss.iter().map(|v| 0.1 * v).collect();
            let db = change_db(&audio[0][24_000..72_000], &plain[24_000..72_000]);
            assert!(db < -40.0, "learned {}: {db} dB", profile.is_some());
        }
    }

    /// Hiss with two notes full of overtones, 0.5 to 1.5 s and 1.7 to 2.7 s after `start`, and a
    /// breath as strong as the hiss between them.
    fn notes_and_breath(len: usize, start: usize) -> Vec<f32> {
        let mut x = noise(len, 0.01, 51);
        for k in 1..=40 {
            let partial = tone(48_000, 220.0 * f64::from(k), 0.02);
            for from in [24_000, 81_600] {
                for (v, t) in x[start + from..].iter_mut().zip(&partial) {
                    *v += t;
                }
            }
        }
        for (v, b) in x[start + 72_000..].iter_mut().zip(noise(9_600, 0.01, 52)) {
            *v += b;
        }
        x
    }

    /// `x` after a reduction of 14 dB with a profile learned from other hiss of the same level.
    fn lowered(x: &[f32], keep_quiet: bool) -> Vec<f32> {
        let layout = default_stft_for(SR, 1);
        let mut job = Job::new();
        let hiss = [noise(96_000, 0.01, 53)];
        let profile = NoiseProfile::learn(&hiss, SR, &layout, &mut job).unwrap();
        let o = DenoiseOptions {
            reduction_db: 14.0,
            keep_quiet,
            ..DenoiseOptions::default()
        };
        let mut audio = vec![x.to_vec()];
        denoise(&mut audio, SR, &layout, Some(&profile), &o, &mut job).unwrap();
        audio.remove(0)
    }

    #[test]
    fn quiet_sound_between_notes_keeps_more_and_a_pause_keeps_nothing() {
        let x = notes_and_breath(240_000, 0);
        let (plain, kept) = (lowered(&x, false), lowered(&x, true));
        let breath = 74_000..79_500;
        let more = rms(&kept[breath.clone()]) / rms(&plain[breath]);
        assert!(more > 1.3, "breath {more}");
        // The notes themselves are found either way.
        let note = change_db(&kept[36_000..60_000], &plain[36_000..60_000]);
        assert!(note < -30.0, "notes {note} dB");
        // A second after the last note there is nothing but hiss.
        let pause = 180_000..230_000;
        assert!(change_db(&kept[pause.clone()], &plain[pause.clone()]) < -100.0);
        assert!(rms(&plain[pause.clone()]) < 0.21 * rms(&x[pause]));
    }

    #[test]
    fn where_the_blocks_end_does_not_change_the_raised_floor() {
        // The block after 384 frames begins within the notes of the second sound only.
        let hop = default_stft_for(SR, 1).hop();
        let start = 384 * hop - 78_000;
        let x = notes_and_breath(start + 240_000, start);
        let ahead = 200 * hop;
        let (whole, part) = (lowered(&x, true), lowered(&x[ahead..], true));
        let gap = change_db(&whole[start..], &part[start - ahead..]);
        assert!(gap < -100.0, "{gap} dB");
    }

    #[test]
    fn a_held_chord_keeps_its_level_without_a_profile() {
        // Quiet hiss, and a chord from 1.0 s to 2.8 s.
        let hiss = noise(192_000, 0.003, 21);
        let mut x = hiss.clone();
        for hz in [220.0, 277.2, 330.0, 440.0, 660.0] {
            for (v, t) in x[48_000..134_400].iter_mut().zip(tone(86_400, hz, 0.1)) {
                *v += t;
            }
        }
        let mut audio = vec![x.clone()];
        let layout = default_stft_for(SR, 0);
        denoise(
            &mut audio,
            SR,
            &layout,
            None,
            &adaptive(20.0),
            &mut Job::new(),
        )
        .unwrap();
        let end = rms(&audio[0][108_000..132_000]) / rms(&x[108_000..132_000]);
        assert!((0.97..1.01).contains(&end), "chord {end}");
        let pause = rms(&audio[0][9_600..38_400]) / rms(&hiss[9_600..38_400]);
        assert!(pause < 0.12, "pause {pause}");
    }

    #[test]
    fn clean_notes_pass_the_adaptive_mode_unchanged() {
        let n = 144_000;
        let mut notes = vec![0.0f32; n];
        for (k, hz) in [220.0, 330.0, 277.0, 440.0, 247.0, 370.0]
            .iter()
            .enumerate()
        {
            let start = k * 24_000;
            for (i, (v, t)) in notes[start..].iter_mut().zip(tone(n, *hz, 0.1)).enumerate() {
                *v += t * (-3.0 * i as f32 / 48_000.0).exp();
            }
        }
        let mut audio = vec![notes.clone()];
        let layout = default_stft_for(SR, 0);
        denoise(
            &mut audio,
            SR,
            &layout,
            None,
            &adaptive(12.0),
            &mut Job::new(),
        )
        .unwrap();
        let db = change_db(&audio[0], &notes);
        assert!(db < -40.0, "{db} dB");
    }

    #[test]
    fn the_ends_of_the_learned_stretch_add_nothing_to_the_profile() {
        // Dark noise: a cut through it has far more treble than the noise.
        let (mut a, mut b) = (0.0f32, 0.0f32);
        let dark: Vec<f32> = noise(96_000, 0.3, 41)
            .iter()
            .map(|v| {
                a += 0.02 * (v - a);
                b += 0.02 * (a - b);
                b
            })
            .collect();
        let layout = default_stft_for(SR, 0);
        let treble = |from: usize, to: usize| {
            let stretch = [dark[from..to].to_vec()];
            let p = NoiseProfile::learn(&stretch, SR, &layout, &mut Job::new()).unwrap();
            p.power[427..900].iter().sum::<f32>()
        };
        let ratio = treble(30_000, 42_000) / treble(0, 96_000);
        assert!((0.5..2.0).contains(&ratio), "{ratio}");
    }

    #[test]
    fn the_channels_share_one_gain() {
        let left: Vec<f32> = noise(48_000, 0.05, 31)
            .iter()
            .zip(tone(48_000, 1_000.0, 0.02))
            .map(|(a, b)| a + b)
            .collect();
        let right = left.iter().map(|v| 0.5 * v).collect();
        let mut audio = vec![left, right];
        let layout = default_stft_for(SR, 0);
        let hiss = [noise(24_000, 0.04, 33)];
        let profile = NoiseProfile::learn(&hiss, SR, &layout, &mut Job::new()).unwrap();
        let o = DenoiseOptions::default();
        denoise(&mut audio, SR, &layout, Some(&profile), &o, &mut Job::new()).unwrap();
        for (l, r) in audio[0].iter().zip(&audio[1]) {
            assert!((0.5 * l - r).abs() < 1.0e-6, "{l} {r}");
        }
    }

    #[test]
    fn very_short_sounds_keep_their_length_and_stay_finite() {
        let layout = default_stft_for(SR, 0);
        for n in [0, 1, 300, 5_000] {
            let mut audio = vec![noise(n, 0.1, 3); 2];
            denoise(
                &mut audio,
                SR,
                &layout,
                None,
                &adaptive(12.0),
                &mut Job::new(),
            )
            .unwrap();
            assert!(
                audio
                    .iter()
                    .all(|c| c.len() == n && c.iter().all(|v| v.is_finite()))
            );
        }
        let mut broken = vec![noise(5_000, 0.1, 3)];
        broken[0][2_000] = f32::NAN;
        denoise(
            &mut broken,
            SR,
            &layout,
            None,
            &adaptive(12.0),
            &mut Job::new(),
        )
        .unwrap();
        assert_eq!(broken[0].len(), 5_000);
    }

    #[test]
    fn progress_of_the_adaptive_mode_rises_to_one() {
        let layout = default_stft_for(SR, 0);
        let mut seen = Vec::new();
        let mut record = |v: f64| seen.push(v);
        let mut job = Job::new().with_progress(&mut record);
        let mut audio = vec![noise(48_000, 0.1, 3); 2];
        denoise(&mut audio, SR, &layout, None, &adaptive(12.0), &mut job).unwrap();
        assert!(seen.windows(2).all(|w| w[0] <= w[1]), "{seen:?}");
        assert_eq!(seen.last(), Some(&1.0));
    }

    #[test]
    fn the_limits_follow_the_normal_distribution() {
        for (p, z) in [(1.0e-2, 2.326_3), (1.0e-4, 3.719_0), (1.0e-7, 5.199_3)] {
            assert!((upper_quantile(p) - z).abs() < 1.0e-3, "{p}");
        }
    }
}
