//! Voice cleanup: sibilance (de-ess), low-frequency pops (de-plosive) and breaths
//! (breath control).
//!
//! De-ess compares the hiss of each STFT frame with the voice around it, follows what is too
//! much with an instant-attack, smooth release envelope and turns it into a frequency-shaped
//! reduction. De-plosive looks for short low bursts, compares each with the sound just before
//! and just after it, and takes away only what is more in each bin. Breath control finds
//! breaths as quiet, noisy, unvoiced stretches between phrases and lowers them with faded
//! edges.

use super::noise::{analyse_frames, percentile};
use super::ops::default_stft_for;
use super::repair::smooth_bins;
use super::stft::{OfflineStft, StftLayout, overlap_add, process_frames, window_energy};
use super::{Job, SpectralError, db_to_gain, power_to_db, smooth_step};
use crate::spectral::Complex32;
use core::ops::Range;

/// Lower edge of the voice body: a frame counts as hiss only when it stands out over this
/// part, in Hz.
const BODY_LOW_HZ: f64 = 200.0;
/// The part of a voice that goes up and down with its sibilants, in Hz (at most up to the
/// cutoff). Its level around a frame is the de-esser's reference.
const MIDDLE_LOW_HZ: f64 = 1000.0;
const MIDDLE_HIGH_HZ: f64 = 4500.0;
/// How far around a frame the voice is looked for, in seconds. A sibilant is shorter.
const VOICE_REACH_SECONDS: f64 = 0.3;
/// The reference is at most this far below the loud parts of the voice, so the hiss of a pause
/// does not count as sibilance, in dB.
const PAUSE_DEPTH_DB: f32 = 20.0;
/// How far a loud sibilant of a natural voice is above its reference with the cutoff at
/// [`MIDDLE_HIGH_HZ`], in dB. Above that cutoff it is 6 dB less per octave.
const LOUD_SIBILANT_DB: f64 = 5.0;
/// The de-esser starts acting this fraction below its cutoff.
const DEESS_SKIRT: f64 = 0.84;
const FLOOR_DB: f32 = -200.0;
/// A smaller reduction by the de-esser is none, in dB.
const LEAST_REDUCTION_DB: f32 = 0.01;
/// Share of the de-esser's time that goes into measuring the levels.
const ANALYSIS_SHARE: f64 = 0.3;

/// How the de-esser measures sibilance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeessDetection {
    /// The band above the cutoff relative to the voice below it, in the same moment and around.
    #[default]
    RelativeToVoice,
    /// The band level alone.
    Absolute,
}

/// How the de-esser reduces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeessShape {
    /// More on the peaky sibilant bins, less on the rest of the band.
    #[default]
    Spectral,
    /// The whole band by the same amount.
    WholeBand,
}

/// Settings of [`deess`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DeessOptions {
    /// Level above which sibilance is reduced, in dB.
    pub threshold_db: f32,
    /// Largest reduction, in dB.
    pub range_db: f32,
    /// Lower edge of the sibilance band, in Hz.
    pub cutoff_hz: f64,
    /// Measurement.
    pub detection: DeessDetection,
    /// Reduction shape.
    pub shape: DeessShape,
    /// Release time, in ms.
    pub release_ms: f64,
}

impl Default for DeessOptions {
    fn default() -> Self {
        Self {
            threshold_db: -10.0,
            range_db: 10.0,
            cutoff_hz: 4500.0,
            detection: DeessDetection::RelativeToVoice,
            shape: DeessShape::Spectral,
            release_ms: 60.0,
        }
    }
}

/// Power of a frame's bins scaled to a full-scale sine's level for a Hann window of `size`.
fn hann_power_scale(size: usize) -> f32 {
    let s = 2.0 / (size as f32 * 0.5);
    s * s
}

/// Instant-attack, exponential-release envelope.
#[derive(Debug, Clone, Copy)]
struct Envelope {
    value: f32,
    release: f32,
}

impl Envelope {
    fn new(hop: usize, sample_rate: f64, release_seconds: f64) -> Self {
        Self {
            value: 0.0,
            release: (-(hop as f64) / (sample_rate * release_seconds.max(1e-6))).exp() as f32,
        }
    }

    fn follow(&mut self, target: f32) -> f32 {
        self.value = if target > self.value {
            target
        } else {
            self.value * self.release + target * (1.0 - self.release)
        };
        self.value
    }
}

/// The levels of one frame that the de-esser compares, in dB.
#[derive(Debug, Clone, Copy)]
struct FrameLevels {
    /// From the cutoff up.
    hiss: f32,
    /// From [`BODY_LOW_HZ`] to [`MIDDLE_HIGH_HZ`] or the cutoff.
    body: f32,
    /// From [`MIDDLE_LOW_HZ`] to [`MIDDLE_HIGH_HZ`] or the cutoff.
    voice: f32,
}

/// The levels of every frame of every channel. `hz` holds the frequency of each bin.
fn frame_levels(
    audio: &[Vec<f32>],
    layout: &StftLayout,
    hz: &[f64],
    cutoff_hz: f64,
    job: &Job<'_>,
) -> Result<Vec<Vec<FrameLevels>>, SpectralError> {
    let scale = hann_power_scale(layout.size());
    let top = cutoff_hz.min(MIDDLE_HIGH_HZ);
    let mut levels = vec![Vec::new(); audio.len()];
    analyse_frames(audio, usize::MAX, layout, job, |ch, x| {
        let (mut hiss, mut body, mut voice) = (0.0f32, 0.0f32, 0.0f32);
        for (v, &f) in x.iter().zip(hz) {
            let p = v.norm_sqr();
            if f >= cutoff_hz {
                hiss += p;
            } else if f >= BODY_LOW_HZ && f < top {
                body += p;
                if f >= MIDDLE_LOW_HZ {
                    voice += p;
                }
            }
        }
        let db = |power: f32| power_to_db(power * scale, FLOOR_DB);
        levels[ch].push(FrameLevels {
            hiss: db(hiss),
            body: db(body),
            voice: db(voice),
        });
    })?;
    Ok(levels)
}

/// How far the hiss of each frame is above a loud natural sibilant of this voice, in dB.
/// `reach` is the number of frames to each side in which the voice is looked for.
fn sibilance(levels: &[FrameLevels], cutoff_hz: f64, reach: usize) -> Vec<f32> {
    let octaves = (cutoff_hz / MIDDLE_HIGH_HZ).max(1.0).log2();
    let natural = (LOUD_SIBILANT_DB - 6.0 * octaves) as f32;
    let mut voice: Vec<f32> = levels.iter().map(|l| l.voice).collect();
    let quietest = percentile(&mut voice, 95) - PAUSE_DEPTH_DB;
    (0..levels.len())
        .map(|i| {
            let around = &levels[i.saturating_sub(reach)..(i + reach + 1).min(levels.len())];
            let reference = around
                .iter()
                .map(|l| l.voice)
                .fold(quietest.max(levels[i].body), f32::max);
            if levels[i].hiss > FLOOR_DB {
                levels[i].hiss - reference - natural
            } else {
                FLOOR_DB
            }
        })
        .collect()
}

/// The reduction of each frame of a channel, in dB.
fn reductions(
    levels: &[FrameLevels],
    layout: &StftLayout,
    sample_rate: f64,
    o: &DeessOptions,
) -> Vec<f32> {
    let hop = layout.hop();
    // The spectral shape takes less from the even part of the hiss, so it is driven harder.
    let (level, slope) = match (o.detection, o.shape) {
        (DeessDetection::RelativeToVoice, shape) => {
            let reach = (VOICE_REACH_SECONDS * sample_rate / hop as f64).round() as usize;
            let slope = match shape {
                DeessShape::Spectral => 1.35,
                DeessShape::WholeBand => 1.0,
            };
            (sibilance(levels, o.cutoff_hz, reach), slope)
        }
        (DeessDetection::Absolute, _) => (levels.iter().map(|l| l.hiss).collect(), 0.75),
    };
    let mut envelope = Envelope::new(hop, sample_rate, o.release_ms * 0.001);
    level
        .iter()
        .map(|&db| {
            let over = (db - o.threshold_db).max(0.0);
            envelope.follow(o.range_db.min(slope * over))
        })
        .collect()
}

/// Reduces sibilance in `audio`. A channel without any stays as it is, bit by bit.
///
/// # Errors
/// Cancellation and STFT errors.
pub fn deess(
    audio: &mut [Vec<f32>],
    sample_rate: f64,
    o: &DeessOptions,
    job: &mut Job<'_>,
) -> Result<(), SpectralError> {
    let layout = default_stft_for(sample_rate, 0);
    let hz: Vec<f64> = (0..layout.bins())
        .map(|b| layout.bin_hz(b, sample_rate))
        .collect();
    let skirt = o.cutoff_hz * DEESS_SKIRT;
    let edge: Vec<f32> = hz
        .iter()
        .map(|&f| {
            if f < skirt {
                0.0
            } else {
                smooth_step(((f - skirt) / (o.cutoff_hz * (1.0 - DEESS_SKIRT))) as f32)
            }
        })
        .collect();
    let levels = frame_levels(audio, &layout, &hz, o.cutoff_hz, job)?;
    job.report(ANALYSIS_SHARE)?;
    // Channels with something to reduce, and their reductions.
    let (busy, reduction): (Vec<usize>, Vec<Vec<f32>>) = levels
        .iter()
        .map(|l| reductions(l, &layout, sample_rate, o))
        .enumerate()
        .filter(|(_, r)| r.iter().any(|&db| db > LEAST_REDUCTION_DB))
        .unzip();
    if busy.is_empty() {
        return job.report(1.0);
    }
    let mut mag = vec![0.0f32; layout.bins()];
    let mut smooth = vec![0.0f32; layout.bins()];
    let input: Vec<&[f32]> = busy.iter().map(|&ch| audio[ch].as_slice()).collect();
    let edit = |k: usize, frame: usize, x: &mut [Complex32]| {
        let state = reduction[k].get(frame).copied().unwrap_or(0.0);
        if state <= LEAST_REDUCTION_DB {
            return;
        }
        match o.shape {
            DeessShape::Spectral => {
                for (m, v) in mag.iter_mut().zip(x.iter()) {
                    *m = v.norm();
                }
                smooth.copy_from_slice(&mag);
                smooth_bins(&mut smooth, 16);
                for b in 0..x.len() {
                    if edge[b] <= 0.0 {
                        continue;
                    }
                    let peaky = ((mag[b] / (smooth[b] + 1e-12) - 0.6) / 1.4).clamp(0.0, 1.0);
                    x[b] *= db_to_gain(-state * (0.35 + 0.65 * peaky) * edge[b]);
                }
            }
            DeessShape::WholeBand => {
                let g = db_to_gain(-state);
                for (v, e) in x.iter_mut().zip(&edge) {
                    *v *= 1.0 + e * (g - 1.0);
                }
            }
        }
    };
    let out = job.scoped(ANALYSIS_SHARE, 1.0, |job| {
        process_frames(&input, &layout, job, edit)
    })?;
    for (ch, data) in busy.into_iter().zip(out) {
        audio[ch] = data;
    }
    Ok(())
}

/// Settings of [`deplosive`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DeplosiveOptions {
    /// 0..=10: how small a low-frequency burst counts as a pop.
    pub sensitivity: f32,
    /// 0..=1: how much of the excess is removed.
    pub strength: f32,
    /// Upper edge of the pop band, in Hz.
    pub cutoff_hz: f64,
}

impl Default for DeplosiveOptions {
    fn default() -> Self {
        Self {
            sensitivity: 5.0,
            strength: 0.8,
            cutoff_hz: 200.0,
        }
    }
}

/// Median of a small history (copied, the history keeps its order).
fn median_of(history: &[f32], scratch: &mut Vec<f32>) -> f32 {
    scratch.clear();
    scratch.extend_from_slice(history);
    if scratch.is_empty() {
        return FLOOR_DB;
    }
    let k = scratch.len() / 2;
    *scratch.select_nth_unstable_by(k, f32::total_cmp).1
}

/// Lowest frequency a voice is expected to have, in Hz.
const VOICE_LOW_HZ: f64 = 55.0;
/// Below this no voice is expected, so a low burst needs no sound around it to be told apart.
const DEEP_HZ: f64 = 75.0;
/// Highest frequency at which a pop is looked for when it lies at the pitch of the voice, in Hz.
const POP_TOP_HZ: f64 = 150.0;

/// Levels of one channel over time.
struct LowLevels {
    /// Bins kept per frame, from 0 Hz up to the end of the pop band.
    bins: usize,
    /// Power of these bins, frame after frame.
    low: Vec<f32>,
    /// Level of the band above the pop band per frame, in dB.
    mid: Vec<f32>,
}

impl LowLevels {
    fn frames(&self) -> usize {
        self.mid.len()
    }

    fn frame(&self, f: usize) -> &[f32] {
        &self.low[f * self.bins..(f + 1) * self.bins]
    }

    fn db(&self, f: usize, bin: usize) -> f32 {
        power_to_db(self.frame(f)[bin], FLOOR_DB)
    }

    /// Level of a range of bins in frame `f`, in dB.
    fn band(&self, f: usize, bins: Range<usize>) -> f32 {
        power_to_db(self.frame(f)[bins].iter().sum(), FLOOR_DB)
    }

    /// The loudest of a range of bins in frame `f`.
    fn peak(&self, f: usize, bins: Range<usize>) -> usize {
        let frame = self.frame(f);
        let mut best = bins.start;
        for b in bins {
            if frame[b] > frame[best] {
                best = b;
            }
        }
        best
    }

    /// Median level of each bin over some frames, in dB; silence without frames.
    fn usual(&self, frames: Range<usize>, scratch: &mut Vec<f32>) -> Vec<f32> {
        let mut column = Vec::with_capacity(frames.len());
        (0..self.bins)
            .map(|b| {
                column.clear();
                column.extend(frames.clone().map(|f| self.db(f, b)));
                median_of(&column, scratch)
            })
            .collect()
    }
}

/// The low sound just before or just after a burst.
struct Around {
    /// Level a bin may keep, in dB: the level found there, and from the voice up its loudest bin.
    keep: Vec<f32>,
    /// Bin of the lowest strong partial.
    voice: usize,
    /// Level of the loudest bin, in dB.
    top: f32,
}

impl Around {
    fn new(level: &[f32]) -> Self {
        let top = level.iter().skip(2).copied().fold(FLOOR_DB, f32::max);
        let voice = level
            .iter()
            .skip(2)
            .position(|&l| l >= top - 12.0)
            .map_or(2, |b| b + 2);
        let last = level.len() - 1;
        let keep = (0..level.len())
            .map(|b| {
                if b + 1 >= voice {
                    top
                } else if b < 2 {
                    level[b]
                } else {
                    level[b].max(level[b - 1]).max(level[(b + 1).min(last)])
                }
            })
            .collect();
        Self { keep, voice, top }
    }
}

/// Finds pops in the levels of a channel.
struct PopSearch {
    frames_per_second: f64,
    /// dB a burst must stand out.
    threshold: f32,
    strength: f32,
    /// How far each bin takes part, 0..=1.
    weight: Vec<f32>,
    /// Last bin of the pop band.
    limit: usize,
    /// Last bin of the band that is watched for bursts.
    watched: usize,
    /// Last bin of the band used for a pop at the pitch of the voice.
    pitched: usize,
    /// Bin of [`VOICE_LOW_HZ`].
    voice: usize,
    /// First bin above [`DEEP_HZ`].
    deep: usize,
}

impl PopSearch {
    /// `seconds` as a number of frames, at least one.
    fn span(&self, seconds: f64) -> usize {
        ((seconds * self.frames_per_second).round() as usize).max(1)
    }

    /// The reduction of every kept bin of every frame, in dB (0 where there is no pop).
    ///
    /// A pop is a short burst that is gone again within 0.3 s and lies below the voice, or
    /// stands out at its pitch while the band above does not rise. What the voice had in a bin
    /// just before and just after the pop stays there.
    fn reductions(&self, l: &LowLevels) -> Vec<f32> {
        let (frames, bins) = (l.frames(), l.bins);
        let mut cut = vec![0.0f32; frames * bins];
        let watched: Vec<f32> = (0..frames)
            .map(|f| l.band(f, 1..self.watched + 1))
            .collect();
        let pitched: Vec<f32> = (0..frames)
            .map(|f| l.band(f, 2..self.pitched + 1))
            .collect();
        let loudest = (0..frames)
            .map(|f| l.db(f, l.peak(f, 2..bins)))
            .fold(FLOOR_DB, f32::max);
        let history = ((0.6 * self.frames_per_second) as usize).max(4);
        let mut scratch = Vec::with_capacity(history);
        let mut f = 0;
        while f < frames {
            let recent = f.saturating_sub(history)..f;
            let rise = watched[f] - median_of(&watched[recent.clone()], &mut scratch);
            let mid_floor = median_of(&l.mid[recent], &mut scratch).max(watched[f] - 30.0);
            let excess =
                (rise - 0.5 * (l.mid[f] - mid_floor).max(0.0)).min(watched[f] - l.mid[f] + 18.0);
            if excess <= self.threshold {
                f += 1;
                continue;
            }
            let mut peak = f;
            for g in f..(f + self.span(0.12)).min(frames) {
                if watched[g] > watched[peak] {
                    peak = g;
                }
            }
            f = match self.pop(l, &pitched, f, peak, loudest, &mut scratch) {
                Some(pop) => {
                    for g in pop.frames.clone() {
                        self.lower(l, &pop, g, &mut cut[g * bins..(g + 1) * bins]);
                    }
                    pop.frames.end
                }
                None => peak + 1,
            };
        }
        cut
    }

    /// Checks the burst that starts at frame `start` and is loudest at `peak`.
    fn pop(
        &self,
        l: &LowLevels,
        pitched: &[f32],
        start: usize,
        peak: usize,
        loudest: f32,
        scratch: &mut Vec<f32>,
    ) -> Option<Pop> {
        let frames = l.frames();
        let before = start.saturating_sub(self.span(0.15))..start.saturating_sub(self.span(0.05));
        let after = peak + self.span(0.13)..(peak + self.span(0.26) + 1).min(frames);
        let ends = after.end < after.start + 3;
        let after = if ends { 0..0 } else { after };
        let open = ends || before.is_empty();
        let left = Around::new(&l.usual(before.clone(), scratch));
        let right = if ends {
            // Nothing follows: only what lies too deep for a voice can be called a pop.
            let level: Vec<f32> = (0..l.bins)
                .map(|b| {
                    if b < self.deep {
                        FLOOR_DB
                    } else {
                        l.db(peak, b)
                    }
                })
                .collect();
            Around::new(&level)
        } else {
            Around::new(&l.usual(after.clone(), scratch))
        };
        let top = left.top.max(right.top);
        let keep: Vec<f32> = left
            .keep
            .iter()
            .zip(&right.keep)
            .map(|(a, b)| a.max(*b))
            .collect();
        let mut voice = [&left, &right]
            .iter()
            .filter(|s| s.voice >= self.voice && s.top > top - 20.0)
            .map(|s| s.voice)
            .fold(self.limit + 2, usize::min);
        if open {
            voice = voice.min(self.deep + 1);
        }
        let below = 2..voice
            .saturating_sub(3)
            .min(self.limit)
            .max(4)
            .min(l.bins - 1)
            + 1;
        let mut usual = power_to_db(
            keep[below.clone()]
                .iter()
                .map(|&k| 10.0f32.powf(0.1 * k))
                .sum(),
            FLOOR_DB,
        );
        let (mut needed, mut nearest) = (self.threshold, top - 10.0);
        // Not below the voice: it may lie at the pitch of the voice.
        let at_pitch = !open && l.band(peak, below.clone()) - usual <= self.threshold;
        let level = |f: usize| {
            if at_pitch {
                pitched[f]
            } else {
                l.band(f, below.clone())
            }
        };
        let loudness = level(peak);
        if at_pitch {
            let mid = median_of(&l.mid[before.clone()], scratch)
                .max(median_of(&l.mid[after.clone()], scratch))
                .max(loudness - 30.0);
            usual = median_of(&pitched[before], scratch).max(median_of(&pitched[after], scratch))
                + (l.mid[peak] - mid).max(0.0);
            (needed, nearest) = (self.threshold.max(10.0), top);
        }
        let mut end = peak;
        while end + 1 < frames && end < peak + self.span(0.3) && level(end) > usual + 3.0 {
            end += 1;
        }
        let stands_out =
            loudness - usual > needed && loudness > nearest && loudness > l.mid[peak] - 3.0;
        let gone = ends || level(end) <= (usual + 3.0).max(loudness - 12.0);
        if !stands_out || !gone {
            return None;
        }
        if open || right.voice < self.voice {
            // No voice after it: a pause must follow, and such bursts must be rare here. The
            // beats of a drum and the notes of a bass are not.
            if !open && right.top >= loudest - 45.0 {
                return None;
            }
            let alike = (0..frames).filter(|&f| level(f) > loudness - 12.0).count();
            if alike as f64 >= (0.15 * frames as f64).max(self.span(0.35) as f64) {
                return None;
            }
        }
        let mut bin = l.peak(peak, below.clone());
        if bin + 1 == below.end {
            bin = l.peak(peak, 2..self.pitched + 1);
        }
        Some(Pop {
            frames: start.saturating_sub(3)..end + 1,
            bin,
            voice,
            keep,
        })
    }

    /// Writes the reduction of frame `g` for `pop` into `cut`.
    fn lower(&self, l: &LowLevels, pop: &Pop, g: usize, cut: &mut [f32]) {
        let from = pop.bin.saturating_sub(2).max(2);
        let start = l.peak(g, from..(pop.bin + 3).min(l.bins));
        let mut lowest = start;
        let mut end = l.bins;
        // Going up from the pop, a new rise near the voice is the voice.
        for b in start..l.bins {
            if l.db(g, b) < l.db(g, lowest) {
                lowest = b;
            } else if b + 3 >= pop.voice && l.db(g, b) > l.db(g, lowest) + 6.0 {
                end = lowest;
                break;
            }
        }
        for b in 0..end {
            let over = (l.db(g, b) - pop.keep[b]).max(0.0);
            cut[b] = cut[b].max(self.strength * self.weight[b] * over);
        }
    }
}

/// A pop that was found.
struct Pop {
    /// Frames it covers.
    frames: Range<usize>,
    /// Its loudest bin.
    bin: usize,
    /// Lowest bin of the voice around it.
    voice: usize,
    /// Level every bin may keep, in dB.
    keep: Vec<f32>,
}

/// Lowers plosive pops: short bursts of low sound that are neither there before nor after.
/// The voice above and around them keeps its own low level, and all other sound stays bit for
/// bit as it is.
///
/// # Errors
/// Cancellation and STFT errors.
pub fn deplosive(
    audio: &mut [Vec<f32>],
    sample_rate: f64,
    o: &DeplosiveOptions,
    job: &mut Job<'_>,
) -> Result<(), SpectralError> {
    let samples = audio.first().map_or(0, Vec::len);
    if audio.iter().any(|c| c.len() != samples) {
        return Err(SpectralError::ChannelLengthMismatch);
    }
    let layout = default_stft_for(sample_rate, 1);
    let frames = layout.num_frames(samples);
    let bin_hz = layout.bin_hz(1, sample_rate);
    let bin_at = |hz: f64| (hz / bin_hz) as usize;
    let bins = (bin_at(1.5 * o.cutoff_hz) + 2).clamp(8, layout.bins() - 1);
    let limit = bin_at(o.cutoff_hz).clamp(4, bins - 1);
    let search = PopSearch {
        frames_per_second: sample_rate / layout.hop() as f64,
        threshold: 18.0 - 1.5 * o.sensitivity.clamp(0.0, 10.0),
        strength: o.strength.clamp(0.0, 1.0),
        weight: (0..bins)
            .map(|b| {
                let above = layout.bin_hz(b, sample_rate) - o.cutoff_hz;
                1.0 - smooth_step((above / (0.5 * o.cutoff_hz)) as f32)
            })
            .collect(),
        limit,
        watched: bin_at((0.5 * o.cutoff_hz).min(100.0)).clamp(5, bins - 1),
        pitched: bin_at(POP_TOP_HZ).min(limit),
        voice: (VOICE_LOW_HZ / bin_hz).ceil() as usize,
        deep: bin_at(DEEP_HZ) + 1,
    };
    let mid_bins = (0..layout.bins())
        .filter(|&b| {
            let hz = layout.bin_hz(b, sample_rate);
            hz >= o.cutoff_hz && hz < 6.0 * o.cutoff_hz
        })
        .fold(None, |range: Option<(usize, usize)>, b| {
            Some((range.map_or(b, |r| r.0), b + 1))
        })
        .map_or(0..0, |(from, to)| from..to);

    let mut stft = OfflineStft::new(layout)?;
    let mut spectrum = vec![Complex32::new(0.0, 0.0); layout.bins()];
    let mut frame_out = vec![0.0f32; layout.size()];
    let mut energy = Vec::new();
    let channels = audio.len();
    for (ch, signal) in audio.iter_mut().enumerate() {
        let mut levels = LowLevels {
            bins,
            low: Vec::with_capacity(frames * bins),
            mid: Vec::with_capacity(frames),
        };
        for f in 0..frames {
            if f % 64 == 0 {
                job.report((ch as f64 + 0.9 * f as f64 / frames as f64) / channels as f64)?;
            }
            stft.forward(signal, layout.frame_start(f), &mut spectrum);
            levels
                .low
                .extend(spectrum[..bins].iter().map(|v| v.norm_sqr()));
            let mid = spectrum[mid_bins.clone()]
                .iter()
                .map(|v| v.norm_sqr())
                .sum();
            levels.mid.push(power_to_db(mid, FLOOR_DB));
        }
        let cut = search.reductions(&levels);
        if cut.iter().all(|&c| c <= 0.0) {
            continue;
        }
        if energy.is_empty() {
            energy = window_energy(&layout, stft.window(), samples);
        }
        // What is taken away, put together on its own: the rest is not touched.
        let mut taken = vec![0.0f32; samples];
        for (f, cut) in cut.chunks_exact(bins).enumerate() {
            if cut.iter().all(|&c| c <= 0.0) {
                continue;
            }
            job.check()?;
            stft.forward(signal, layout.frame_start(f), &mut spectrum);
            for (v, c) in spectrum.iter_mut().zip(cut) {
                *v *= 1.0 - db_to_gain(-c);
            }
            spectrum[bins..].fill(Complex32::new(0.0, 0.0));
            stft.inverse(&spectrum, &mut frame_out);
            overlap_add(&mut taken, &frame_out, layout.frame_start(f));
        }
        for ((v, t), e) in signal.iter_mut().zip(&taken).zip(&energy) {
            if *e > 1.0e-6 {
                *v -= t / e;
            }
        }
    }
    job.report(1.0)
}

/// Settings of [`breath_control`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BreathOptions {
    /// 0..=10: how tonal a stretch may be and still count as a breath.
    pub sensitivity: f32,
    /// Gain for breaths, in dB.
    pub gain_db: f32,
    /// Fade length at each breath edge, in ms.
    pub fade_ms: f64,
}

impl Default for BreathOptions {
    fn default() -> Self {
        Self {
            sensitivity: 5.0,
            gain_db: -14.0,
            fade_ms: 15.0,
        }
    }
}

/// Analysis of one 20 ms frame of the mono sum.
#[derive(Debug, Clone, Copy)]
struct FrameStats {
    energy_db: f32,
    voicing: f32,
    flatness: f32,
}

/// Finds breaths and lowers them. Returns the breath regions found (sample ranges).
///
/// # Errors
/// Cancellation and STFT errors.
pub fn breath_control(
    audio: &mut [Vec<f32>],
    sample_rate: f64,
    o: &BreathOptions,
    job: &mut Job<'_>,
) -> Result<Vec<core::ops::Range<usize>>, SpectralError> {
    let n = audio.first().map_or(0, Vec::len);
    let frame = ((0.02 * sample_rate) as usize).max(16);
    let hop = (frame / 2).max(1);
    if n < 4 * frame {
        return Ok(Vec::new());
    }
    let mono: Vec<f32> = (0..n).map(|i| audio.iter().map(|c| c[i]).sum()).collect();
    let stats = frame_stats(&mono, frame, hop, sample_rate, job)?;
    let regions = find_breaths(&stats, o.sensitivity, frame, hop, n);
    if regions.is_empty() {
        return Ok(regions);
    }
    let g = db_to_gain(o.gain_db);
    let fade = ((o.fade_ms * 0.001 * sample_rate) as usize).max(1);
    let mut curve = vec![1.0f32; n];
    for r in &regions {
        let lo = r.start.saturating_sub(fade);
        let hi = (r.end + fade).min(n);
        for (i, c) in curve.iter_mut().enumerate().take(hi).skip(lo) {
            let w = if i < r.start {
                smooth_step((i + fade - r.start) as f32 / fade as f32)
            } else if i >= r.end {
                smooth_step((r.end + fade - i) as f32 / fade as f32)
            } else {
                1.0
            };
            *c = c.min(1.0 + w * (g - 1.0));
        }
    }
    for c in audio.iter_mut() {
        for (v, g) in c.iter_mut().zip(&curve) {
            *v *= g;
        }
    }
    job.report(1.0)?;
    Ok(regions)
}

fn frame_stats(
    mono: &[f32],
    frame: usize,
    hop: usize,
    sample_rate: f64,
    job: &Job<'_>,
) -> Result<Vec<FrameStats>, SpectralError> {
    let size = (2 * frame).next_power_of_two();
    let mut fft = crate::spectral::RealFft::new(size)?;
    let mut window = vec![0.0f32; frame];
    crate::spectral::periodic_hann(&mut window);
    let mut buf = vec![0.0f32; size];
    let mut spec = vec![Complex32::default(); size / 2 + 1];
    let mut acf = vec![0.0f32; size];
    let min_lag = ((sample_rate / 500.0) as usize).max(1);
    let max_lag = ((sample_rate / 80.0) as usize).min(frame - 1);
    let bin_hz = sample_rate / size as f64;
    let flat_lo = ((500.0 / bin_hz) as usize).max(1);
    let flat_hi = ((8000.0 / bin_hz) as usize).min(size / 2);
    let frames = (mono.len() - frame) / hop + 1;
    let mut out = Vec::with_capacity(frames);
    for f in 0..frames {
        if f % 256 == 0 {
            job.check()?;
        }
        let s = &mono[f * hop..f * hop + frame];
        let ms = s.iter().map(|v| v * v).sum::<f32>() / frame as f32;
        // Normalised autocorrelation through the power spectrum of the zero-padded frame.
        fft.forward(s, &mut spec);
        for v in &mut spec {
            *v = Complex32::new(v.norm_sqr(), 0.0);
        }
        fft.inverse(&spec, &mut acf);
        let voicing = if acf[0] > 1e-12 && min_lag < max_lag {
            (min_lag..=max_lag)
                .map(|lag| acf[lag] / acf[0] * frame as f32 / (frame - lag) as f32)
                .fold(0.0f32, f32::max)
                .clamp(0.0, 1.0)
        } else {
            0.0
        };
        // Spectral flatness of the Hann-windowed frame over 500 Hz .. 8 kHz.
        for ((b, v), w) in buf.iter_mut().zip(s).zip(&window) {
            *b = v * w;
        }
        fft.forward(&buf[..frame], &mut spec);
        let (mut log_sum, mut sum, mut count) = (0.0f64, 0.0f64, 0usize);
        for v in spec.iter().take(flat_hi + 1).skip(flat_lo) {
            let p = f64::from(v.norm_sqr()) + 1e-20;
            log_sum += p.ln();
            sum += p;
            count += 1;
        }
        let flatness = if count > 0 && sum > 0.0 {
            ((log_sum / count as f64).exp() / (sum / count as f64)) as f32
        } else {
            0.0
        };
        out.push(FrameStats {
            energy_db: power_to_db(ms, FLOOR_DB),
            voicing,
            flatness,
        });
    }
    Ok(out)
}

fn find_breaths(
    stats: &[FrameStats],
    sensitivity: f32,
    frame: usize,
    hop: usize,
    n: usize,
) -> Vec<core::ops::Range<usize>> {
    let mut energies: Vec<f32> = stats.iter().map(|s| s.energy_db).collect();
    energies.sort_by(f32::total_cmp);
    let at = |p: usize| energies[(energies.len() * p / 100).min(energies.len() - 1)];
    let (speech, floor) = (at(90), at(10));
    let flat_needed = 0.45 - 0.033 * sensitivity.clamp(0.0, 10.0);
    let mut breath: Vec<bool> = stats
        .iter()
        .map(|s| {
            s.energy_db < speech - 8.0
                && s.energy_db > floor + 5.0
                && s.flatness > flat_needed
                && s.voicing < 0.45
        })
        .collect();
    // Close gaps of up to two frames between breath frames.
    let mut last: Option<usize> = None;
    for i in 0..breath.len() {
        if breath[i] {
            if let Some(l) = last
                && i - l > 1
                && i - l <= 3
            {
                breath[l + 1..i].iter_mut().for_each(|b| *b = true);
            }
            last = Some(i);
        }
    }
    let mut regions = Vec::new();
    let mut i = 0;
    while i < breath.len() {
        if breath[i] {
            let s = i;
            while i < breath.len() && breath[i] {
                i += 1;
            }
            if i - s >= 8 {
                regions.push(s * hop..((i - 1) * hop + frame).min(n));
            }
        } else {
            i += 1;
        }
    }
    regions
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use super::*;
    use crate::random::XorShift32;

    const SR: f64 = 48_000.0;

    fn band_rms(x: &[f32], lo: f64, hi: f64) -> f32 {
        let layout = default_stft_for(SR, 0);
        let mut sum = 0.0f32;
        analyse_frames(&[x.to_vec()], usize::MAX, &layout, &Job::new(), |_, s| {
            for (b, v) in s.iter().enumerate() {
                let f = layout.bin_hz(b, SR);
                if f >= lo && f < hi {
                    sum += v.norm_sqr();
                }
            }
        })
        .unwrap();
        sum.sqrt()
    }

    fn voice_with_esses() -> Vec<f32> {
        let mut r = XorShift32::new(8);
        (0..96_000)
            .map(|i| {
                let t = i as f64 / SR;
                let vowel = 0.4 * (core::f64::consts::TAU * 180.0 * t).sin() as f32;
                // A hiss burst from 0.8 s to 1.1 s, high-passed by differencing.
                let ess = if (0.8..1.1).contains(&t) {
                    0.3 * r.next_bipolar()
                } else {
                    0.0
                };
                vowel + ess
            })
            .collect()
    }

    #[test]
    fn the_de_esser_lowers_the_hiss_and_leaves_the_vowel() {
        let x = voice_with_esses();
        for shape in [DeessShape::Spectral, DeessShape::WholeBand] {
            let mut audio = vec![x.clone()];
            let o = DeessOptions {
                shape,
                ..DeessOptions::default()
            };
            deess(&mut audio, SR, &o, &mut Job::new()).unwrap();
            let ess = 38_400..52_800;
            let before = band_rms(&x[ess.clone()], 5000.0, 20_000.0);
            let after = band_rms(&audio[0][ess], 5000.0, 20_000.0);
            assert!(after < before * 0.6, "{shape:?} {before} -> {after}");
            let calm = 4_800..28_800;
            let diff = x[calm.clone()]
                .iter()
                .zip(&audio[0][calm])
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(diff < 1e-3, "{shape:?} vowel changed by {diff}");
        }
    }

    /// Vowels of 0.35 s, each with a hiss of 0.1 s after it, then a short pause with `noise`.
    fn words(hiss: f32, noise: f32) -> Vec<f32> {
        let mut r = XorShift32::new(21);
        let mut past = [0.0f32; 2];
        (0..96_000)
            .map(|i| {
                let t = i as f64 / SR;
                let word = t % 0.5;
                let white = r.next_bipolar();
                // Differencing twice leaves the high part of the noise.
                let high = 0.25 * (white - 2.0 * past[0] + past[1]);
                past = [white, past[0]];
                let mut y = noise * white;
                if word < 0.35 {
                    let partials: f64 = (1..28)
                        .map(|k| {
                            let k = f64::from(k);
                            (core::f64::consts::TAU * 150.0 * k * t).sin() / k.sqrt()
                        })
                        .sum();
                    y += (0.05 * partials * (core::f64::consts::PI * word / 0.35).sin().sqrt())
                        as f32;
                } else if word < 0.45 {
                    let swell = (core::f64::consts::PI * (word - 0.35) / 0.1).sin() as f32;
                    y += hiss * high * swell;
                }
                y
            })
            .collect()
    }

    fn without_esses(x: &[f32], shape: DeessShape) -> Vec<f32> {
        let mut audio = vec![x.to_vec()];
        let options = DeessOptions {
            shape,
            ..DeessOptions::default()
        };
        deess(&mut audio, SR, &options, &mut Job::new()).unwrap();
        audio.remove(0)
    }

    #[test]
    fn natural_esses_stay_and_esses_12_db_louder_go_down() {
        for shape in [DeessShape::Spectral, DeessShape::WholeBand] {
            let natural = words(0.05, 0.0);
            assert!(without_esses(&natural, shape) == natural, "{shape:?}");
            let loud = words(0.2, 0.0);
            let before = band_rms(&loud, 5000.0, 20_000.0);
            let after = band_rms(&without_esses(&loud, shape), 5000.0, 20_000.0);
            assert!(after < before * 0.6, "{shape:?} {before} -> {after}");
        }
    }

    #[test]
    fn the_quiet_noise_of_a_recording_is_not_sibilance() {
        let x = words(0.0, 0.001);
        assert!(without_esses(&x, DeessShape::Spectral) == x);
    }

    #[test]
    fn a_loud_ess_in_one_channel_leaves_the_other_alone() {
        let natural = words(0.05, 0.0);
        let mut audio = vec![natural.clone(), words(0.2, 0.0)];
        deess(&mut audio, SR, &DeessOptions::default(), &mut Job::new()).unwrap();
        assert!(audio[0] == natural);
        assert!(audio[1] != words(0.2, 0.0));
    }

    #[test]
    fn a_pop_is_lowered_and_steady_bass_is_not() {
        let mut x: Vec<f32> = (0..96_000)
            .map(|i| 0.1 * (core::f64::consts::TAU * 300.0 * i as f64 / SR).sin() as f32)
            .collect();
        // A 60 Hz thump at 1 s.
        for i in 48_000..50_400 {
            let t = (i - 48_000) as f64 / SR;
            x[i] += (0.8 * (core::f64::consts::TAU * 60.0 * t).sin() * (-t * 30.0).exp()) as f32;
        }
        let mut audio = vec![x.clone()];
        deplosive(
            &mut audio,
            SR,
            &DeplosiveOptions::default(),
            &mut Job::new(),
        )
        .unwrap();
        let pop = 47_000..51_000;
        assert!(
            band_rms(&audio[0][pop.clone()], 20.0, 120.0) < 0.5 * band_rms(&x[pop], 20.0, 120.0)
        );
        let calm = 10_000..40_000;
        let diff = x[calm.clone()]
            .iter()
            .zip(&audio[0][calm])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(diff < 1e-3, "{diff}");
    }

    /// Half a second of silence, then a voice of 110 Hz for 2 s with a fall in level.
    fn low_voice() -> Vec<f32> {
        (0..120_000)
            .map(|i| {
                let t = i as f64 / SR - 0.5;
                if t < 0.0 {
                    return 0.0;
                }
                let partials: f64 = (1..12)
                    .map(|k| {
                        (core::f64::consts::TAU * 110.0 * f64::from(k) * t).sin() / f64::from(k)
                    })
                    .sum();
                let swell = (t / 0.02).min(1.0) * (0.7 + 0.3 * (4.0 * t).sin());
                (0.15 * swell * partials) as f32
            })
            .collect()
    }

    fn without_pops(x: &[f32]) -> Vec<f32> {
        let mut audio = vec![x.to_vec()];
        let options = DeplosiveOptions::default();
        deplosive(&mut audio, SR, &options, &mut Job::new()).unwrap();
        audio.remove(0)
    }

    #[test]
    fn a_pop_under_a_low_voice_goes_and_the_voice_stays() {
        let voice = low_voice();
        let mut x = voice.clone();
        // A pop of 50 Hz at 1.5 s.
        for i in 0..7_200 {
            let t = i as f64 / SR;
            x[72_000 + i] +=
                (0.8 * (core::f64::consts::TAU * 50.0 * t).sin() * (-25.0 * t).exp()) as f32;
        }
        let y = without_pops(&x);
        let part = 72_000..79_200;
        let left = |a: &[f32]| -> f32 {
            a[part.clone()]
                .iter()
                .zip(&voice[part.clone()])
                .map(|(a, b)| (a - b).powi(2))
                .sum()
        };
        // 10 dB less of the pop, and the lowest partial within 0.5 dB.
        assert!(left(&y) < 0.1 * left(&x), "{} of {}", left(&y), left(&x));
        let change = band_rms(&y[part.clone()], 90.0, 130.0) / band_rms(&voice[part], 90.0, 130.0);
        assert!((0.944..1.06).contains(&change), "{change}");
    }

    #[test]
    fn the_beats_of_a_bass_drum_and_the_words_of_a_low_voice_are_not_pops() {
        let mut drum = vec![0.0f32; 144_000];
        for beat in 0..6 {
            for i in 0..12_000 {
                let t = i as f64 / SR;
                let phase = core::f64::consts::TAU * (50.0 * t + 3.0 * (1.0 - (-30.0 * t).exp()));
                drum[4_800 + beat * 24_000 + i] = (0.8 * phase.sin() * (-12.0 * t).exp()) as f32;
            }
        }
        assert!(without_pops(&drum) == drum);
        let voice = low_voice();
        assert!(without_pops(&voice) == voice);
    }

    #[test]
    fn a_breath_between_phrases_is_found_and_lowered() {
        let mut r = XorShift32::new(77);
        let n = 3 * SR as usize;
        let x: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f64 / SR;
                let breath = (1.2..1.6).contains(&t);
                // Near-silent pauses either side, as in a real take.
                let pause = (0.8..1.2).contains(&t) || (1.6..2.0).contains(&t);
                if pause {
                    0.0005 * r.next_bipolar()
                } else if !breath {
                    let f0 = 150.0;
                    (1..6)
                        .map(|h| {
                            0.2 / h as f32
                                * (core::f64::consts::TAU * f0 * h as f64 * t).sin() as f32
                        })
                        .sum::<f32>()
                        + 0.001 * r.next_bipolar()
                } else {
                    0.02 * r.next_bipolar()
                }
            })
            .collect();
        let mut audio = vec![x.clone(), x.clone()];
        let regions =
            breath_control(&mut audio, SR, &BreathOptions::default(), &mut Job::new()).unwrap();
        assert_eq!(regions.len(), 1, "{regions:?}");
        let r0 = &regions[0];
        assert!(
            r0.start >= (1.15 * SR) as usize && r0.end <= (1.65 * SR) as usize,
            "{r0:?}"
        );
        let mid = (1.4 * SR) as usize;
        let g = db_to_gain(-14.0);
        assert!((audio[1][mid] - x[mid] * g).abs() < 1e-6);
        assert_eq!(audio[0][(0.5 * SR) as usize], x[(0.5 * SR) as usize]);
    }
}
