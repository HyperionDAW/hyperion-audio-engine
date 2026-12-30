//! Separation tools: Music Rebalance (vocals, bass, percussion, the rest), Center Extract
//! (centre against sides), Deconstruct (tonal, noisy and transient parts) and De-bleed (one
//! channel leaking into the other). Dialogue Isolate has a file of its own.
//!
//! All are soft masks over one STFT, so the parts always sum back to the input and neutral
//! settings leave it unchanged. Harmonic and percussive parts come from median filters
//! across time and across frequency; the centre from how alike the two channels are.
//! Music Rebalance refines its shares in two more passes, in which every part is estimated
//! again from its own share of the mix (iterated Wiener masks, "kernel additive modelling").
//! Deconstruct weighs the powers of the parts against a noise floor read from the medians.

use std::sync::{Arc, RwLock};

use super::document::Planar;
use super::module::{
    Learned, ModuleCategory, ModuleError, ParamSpec, ParamUnit, Params, SpectralModule,
};
use super::ops::{Region, default_stft_for};
use super::repair::smooth_bins;
use super::stft::{DEFAULT_CHUNK_FRAMES, OfflineStft, SpectralBlock, StftLayout, process_blocks};
use super::{Job, SpectralError, db_to_gain, smooth_step};
use crate::spectral::Complex32;

/// Owned frames per block of the median-filtered tools.
const MEDIAN_CHUNK_FRAMES: usize = 256;

/// Gain of a part's level control: -60 dB and below mute it.
pub(super) fn part_gain(params: &Params, id: &str) -> f32 {
    let db = params.get(id) as f32;
    if db <= -59.5 { 0.0 } else { db_to_gain(db) }
}

/// Running median of `v` over `radius` values either side (fewer at the ends) into `out`;
/// `sorted` is scratch.
fn running_median(v: &[f32], radius: usize, sorted: &mut Vec<f32>, out: &mut [f32]) {
    running_percentile(v, radius, 50, sorted, out);
}

/// The value at `percent` in the order of the `radius` values either side (fewer at the ends)
/// of every value of `v`, into `out`; `sorted` is scratch.
pub(super) fn running_percentile(
    v: &[f32],
    radius: usize,
    percent: usize,
    sorted: &mut Vec<f32>,
    out: &mut [f32],
) {
    sorted.clear();
    sorted.extend_from_slice(&v[..radius.min(v.len())]);
    sorted.sort_unstable_by(f32::total_cmp);
    for (i, o) in out.iter_mut().enumerate() {
        if let Some(new) = v.get(i + radius) {
            let to = sorted.partition_point(|x| x.total_cmp(new).is_lt());
            sorted.insert(to, *new);
        }
        if i > radius {
            let old = v[i - radius - 1];
            let from = sorted.partition_point(|x| x.total_cmp(&old).is_lt());
            sorted.remove(from);
        }
        *o = sorted[(sorted.len() * percent / 100).min(sorted.len() - 1)];
    }
}

/// Median across frequency of every cell of `mags` (`[frame][bin]` flat), over `radius`
/// bins either side: what is broadband (attacks, noise) stays, partials vanish.
fn median_over_bins(mags: &[f32], bins: usize, radius: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; mags.len()];
    let mut sorted = Vec::with_capacity(2 * radius + 2);
    for (row, o) in mags.chunks_exact(bins).zip(out.chunks_exact_mut(bins)) {
        running_median(row, radius, &mut sorted, o);
    }
    out
}

/// Median across time of every cell of `mags` (`[frame][bin]` flat), over `radius` frames
/// either side: what is steady stays, attacks vanish.
fn median_over_frames(mags: &[f32], bins: usize, radius: usize) -> Vec<f32> {
    let frames = mags.len() / bins;
    let mut out = vec![0.0f32; mags.len()];
    let mut sorted = Vec::with_capacity(2 * radius + 2);
    let mut column = vec![0.0f32; frames];
    let mut filtered = vec![0.0f32; frames];
    for b in 0..bins {
        for (f, c) in column.iter_mut().enumerate() {
            *c = mags[f * bins + b];
        }
        running_median(&column, radius, &mut sorted, &mut filtered);
        for (f, c) in filtered.iter().enumerate() {
            out[f * bins + b] = *c;
        }
    }
    out
}

/// `a * b`, cell by cell.
fn product(a: &[f32], b: &[f32]) -> Vec<f32> {
    a.iter().zip(b).map(|(x, y)| x * y).collect()
}

/// Weight of `hz` in a band from `lo` to `hi` with smooth skirts `soft` octaves either side
/// of each edge (0 outside, 1 well inside).
pub fn band_weight(hz: f64, lo: f64, hi: f64, soft: f64) -> f32 {
    if hz <= 0.0 {
        return 0.0;
    }
    let (o, l, h) = (hz.log2(), lo.log2(), hi.log2());
    if o < l - soft || o > h + soft {
        return 0.0;
    }
    let mut w = 1.0f32;
    if o < l + soft {
        w *= smooth_step(((o - (l - soft)) / (2.0 * soft)) as f32);
    }
    if o > h - soft {
        w *= 1.0 - smooth_step(((o - (h - soft)) / (2.0 * soft)) as f32);
    }
    w
}

/// How centred one bin of a stereo pair is, `0..=1`: equal levels and equal phase give 1.
/// Silence counts as centred.
pub fn centreness(l: Complex32, r: Complex32) -> f32 {
    let energy = l.norm_sqr() + r.norm_sqr();
    if energy < 1e-20 {
        return 1.0;
    }
    let level = 2.0 * (l * r.conj()).norm() / energy;
    let phase = 0.5 + 0.5 * (l.arg() - r.arg()).cos();
    (level * phase).clamp(0.0, 1.0)
}

/// Magnitudes of every frame of `block` (owned and context), `[frame][bin]` flat: the mean
/// of the first two channels' magnitudes, or the one channel's.
fn block_magnitudes(block: &SpectralBlock) -> Vec<f32> {
    let (frames, bins) = (block.frames(), block.bins());
    let stereo = block.channels() >= 2;
    let mut out = Vec::with_capacity(frames * bins);
    for f in 0..frames {
        let l = block.frame(0, f);
        if stereo {
            let r = block.frame(1, f);
            out.extend(l.iter().zip(r).map(|(a, b)| 0.5 * (a.norm() + b.norm())));
        } else {
            out.extend(l.iter().map(|a| a.norm()));
        }
    }
    out
}

/// Levels of every frame of `block` (owned and context), `[frame][bin]` flat: the root mean
/// square over the channels.
fn block_levels(block: &SpectralBlock) -> Vec<f32> {
    let bins = block.bins();
    let mut out = vec![0.0f32; block.frames() * bins];
    for (f, row) in out.chunks_exact_mut(bins).enumerate() {
        for ch in 0..block.channels() {
            for (o, x) in row.iter_mut().zip(block.frame(ch, f)) {
                *o += x.norm_sqr();
            }
        }
        for o in row.iter_mut() {
            *o = (*o / block.channels() as f32).sqrt();
        }
    }
    out
}

/// Runs `gain_of(block, owned index, local frame) -> per-bin gains` over `audio` in blocks
/// and multiplies every channel's bins by the gains.
fn apply_block_gains<F>(
    audio: &mut Planar,
    layout: &StftLayout,
    context: usize,
    chunk: usize,
    job: &mut Job<'_>,
    mut gains_for: F,
) -> Result<(), SpectralError>
where
    F: FnMut(&SpectralBlock) -> Vec<Vec<f32>>,
{
    let input: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
    let out = process_blocks(&input, layout, context, chunk, job, |block| {
        let gains = gains_for(block);
        for (k, f) in block.owned().enumerate() {
            for ch in 0..block.channels() {
                for (x, g) in block.frame_mut(ch, f).iter_mut().zip(&gains[k]) {
                    *x *= *g;
                }
            }
        }
        Ok(())
    })?;
    *audio = out;
    Ok(())
}

// --------------------------------------------------------------------- music rebalance

/// Music Rebalance: turns vocals, bass, percussion and everything else up or down in a mix.
/// Vocals are centred, in the voice band and move; bass is steady and below the crossover;
/// percussion is broadband or rises suddenly in the lows; the rest is steady and to the
/// sides.
#[derive(Debug, Default)]
pub struct MusicRebalanceTool;

pub(super) const fn part(id: &'static str, name: &'static str, default: f64) -> ParamSpec {
    ParamSpec::range(id, name, ParamUnit::Db, -60.0, 12.0, default).with_step(0.1)
}

pub(super) const fn separation(default: f64) -> ParamSpec {
    ParamSpec::range(
        "separation",
        "Separation",
        ParamUnit::Percent,
        0.0,
        100.0,
        default,
    )
    .with_step(1.0)
}

const REBALANCE_PARAMS: &[ParamSpec] = &[
    part("vocals", "Vocals", 0.0),
    part("bass", "Bass", 0.0),
    part("percussion", "Percussion", 0.0),
    part("other", "Other", 0.0),
    separation(60.0),
    ParamSpec::range(
        "bassCut",
        "Bass crossover",
        ParamUnit::Hz,
        80.0,
        400.0,
        220.0,
    )
    .with_step(1.0),
    ParamSpec::choice("quality", "Quality", &["Fast (2048)", "High (4096)"], 1),
];

/// Passes that estimate the parts again from their own shares.
const REBALANCE_PASSES: usize = 2;
/// Centredness assumed for a mono file, which says nothing about the position.
const MONO_CENTRE: f32 = 0.65;
/// Part of a level held for a long time in the centre that counts as an instrument there
/// rather than as the voice.
const HELD_CENTRE: f32 = 0.3;
/// Keeps the shares of silent cells finite.
const TINY_LEVEL: f32 = 1e-30;

/// Shares of vocals, bass and percussion in every cell of a block, `[frame][bin]` flat; the
/// rest of each cell belongs to the other instruments.
struct RebalanceShares {
    vocals: Vec<f32>,
    bass: Vec<f32>,
    percussion: Vec<f32>,
}

/// How [`MusicRebalanceTool`] reads a mix: filter lengths and what each bin can hold.
struct RebalanceReader {
    /// Exponent of the Wiener masks.
    power: f32,
    /// Exponent of [`centreness`].
    sharp: f32,
    /// Frames either side for a steady partial, a bass note and a held chord.
    steady: usize,
    bass: usize,
    held: usize,
    /// Bins either side for a broadband attack.
    broad: usize,
    /// Below the bass crossover, per bin.
    low: Vec<f32>,
    /// In the voice band, and in that band with its lowest notes, per bin.
    voice: Vec<f32>,
    voice_low: Vec<f32>,
    /// Where a sudden rise is a drum, per bin.
    drum: Vec<f32>,
    /// Lows that are bass wherever they are panned, per bin.
    deep: Vec<f32>,
}

impl RebalanceReader {
    fn new(layout: &StftLayout, sample_rate: f64, separation: f32, crossover: f64) -> Self {
        let hop = layout.hop() as f64;
        let radius = |seconds: f64| ((seconds * sample_rate / hop).round() as usize).max(4);
        let weights = |weight: &dyn Fn(f64) -> f32| -> Vec<f32> {
            (0..layout.bins())
                .map(|b| weight(layout.bin_hz(b, sample_rate)))
                .collect()
        };
        let below = |hz: f64, edge: f64, soft: f64| 1.0 - band_weight(hz, edge, sample_rate, soft);
        Self {
            power: 1.0 + separation * 5.0 / 3.0,
            sharp: 1.0 + 5.0 * separation,
            steady: radius(0.1),
            bass: radius(0.18),
            held: radius(0.35),
            broad: ((250.0 * layout.size() as f64 / sample_rate).round() as usize).max(4),
            low: weights(&|hz| below(hz, crossover, 0.35)),
            voice: weights(&|hz| band_weight(hz, 140.0, 9000.0, 0.4)),
            voice_low: weights(&|hz| band_weight(hz, 100.0, 9000.0, 0.2)),
            drum: weights(&|hz| {
                below(hz, crossover.min(160.0), 0.35).max(0.6 * below(hz, crossover, 0.35))
            }),
            deep: weights(&|hz| below(hz, 120.0, 0.4)),
        }
    }

    /// Frames the shares read either side of a frame.
    fn context(&self) -> usize {
        self.held.max(self.steady + REBALANCE_PASSES * self.bass)
    }

    /// Square roots of how centred and how far to the sides every cell of `block` is.
    fn positions(&self, block: &SpectralBlock) -> (Vec<f32>, Vec<f32>) {
        let cells = block.frames() * block.bins();
        if block.channels() < 2 {
            return (
                vec![MONO_CENTRE.sqrt(); cells],
                vec![(1.0 - MONO_CENTRE).sqrt(); cells],
            );
        }
        let mut centre = Vec::with_capacity(cells);
        for f in 0..block.frames() {
            let pair = block.frame(0, f).iter().zip(block.frame(1, f));
            centre.extend(pair.map(|(l, r)| centreness(*l, *r).powf(self.sharp)));
        }
        let side = centre.iter().map(|c| (1.0 - *c).max(0.0).sqrt()).collect();
        for c in &mut centre {
            *c = c.sqrt();
        }
        (centre, side)
    }

    /// The shares of the parts in every frame of `block` (owned and context).
    fn shares(&self, block: &SpectralBlock) -> RebalanceShares {
        let bins = block.bins();
        let mags = block_magnitudes(block);
        let (centre, side) = self.positions(block);
        let held = median_over_frames(&mags, bins, self.held);
        // How far each cell stands above the notes around it: a drum hit in the lows.
        let mut rise = median_over_frames(&mags, bins, self.bass);
        for (r, m) in rise.iter_mut().zip(&mags) {
            *r = (*m - *r).max(0.0);
        }
        // What a cell can hold of the bass and of the other instruments, by its position.
        let bass_fit = |i: usize| {
            let (low, deep) = (self.low[i % bins], self.deep[i % bins]);
            low * (deep + (1.0 - deep) * centre[i])
        };
        let other_fit = |i: usize| (1.0 - self.low[i % bins] * self.deep[i % bins]) * side[i];

        // Start: steady against broadband, split by band and position.
        let steady = median_over_frames(&mags, bins, self.steady);
        let broad = median_over_bins(&mags, bins, self.broad);
        let mut vocals = vec![0.0f32; mags.len()];
        let mut bass = vocals.clone();
        let mut percussion = vocals.clone();
        for i in 0..mags.len() {
            let b = i % bins;
            let h = steady[i].powf(self.power);
            let h = h / (h + broad[i].powf(self.power) + TINY_LEVEL);
            vocals[i] = h * (1.0 - self.low[b]) * centre[i] * centre[i] * self.voice[b];
            bass[i] = h * bass_fit(i) * bass_fit(i);
            percussion[i] = 1.0 - h;
        }

        for _ in 0..REBALANCE_PASSES {
            let rest: Vec<f32> = (0..mags.len())
                .map(|i| mags[i] * (1.0 - percussion[i] - bass[i] - vocals[i]).max(0.0))
                .collect();
            let steady_rest = median_over_frames(&rest, bins, self.steady);
            let steady_bass = median_over_frames(&product(&mags, &bass), bins, self.bass);
            let broad = median_over_bins(&product(&mags, &percussion), bins, self.broad);
            for i in 0..mags.len() {
                let (b, ce) = (i % bins, centre[i]);
                let high = 1.0 - self.low[b];
                let sung = mags[i] * vocals[i] * self.voice[b] * high;
                let sung_low = 0.5 * rise[i] * self.low[b] * self.voice_low[b];
                let struck = broad[i] * (0.5 + 0.5 * ce);
                let held_centre = HELD_CENTRE * held[i] * high * ce;
                let v = (ce * sung.max(sung_low)).powf(self.power);
                let p = struck.max(self.drum[b] * rise[i]).powf(self.power);
                let l = (steady_bass[i] * bass_fit(i)).powf(self.power);
                let o = (steady_rest[i] * other_fit(i))
                    .max(held_centre)
                    .powf(self.power);
                let total = v + p + l + o + TINY_LEVEL;
                vocals[i] = v / total;
                bass[i] = l / total;
                percussion[i] = p / total;
            }
        }
        RebalanceShares {
            vocals,
            bass,
            percussion,
        }
    }
}

impl SpectralModule for MusicRebalanceTool {
    fn id(&self) -> &'static str {
        "music-rebalance"
    }
    fn name(&self) -> &'static str {
        "Music Rebalance"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Separation
    }
    fn params(&self) -> &'static [ParamSpec] {
        REBALANCE_PARAMS
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let sr = region.sample_rate;
        let layout = default_stft_for(sr, i32::from(params.choice("quality") == 1));
        let sep = (params.get("separation") / 100.0) as f32;
        let (gv, gb, gp, go) = (
            part_gain(params, "vocals"),
            part_gain(params, "bass"),
            part_gain(params, "percussion"),
            part_gain(params, "other"),
        );
        let reader = RebalanceReader::new(&layout, sr, sep, params.get("bassCut"));
        let mut mid = vec![Complex32::new(0.0, 0.0); layout.bins()];
        let input: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
        let out = process_blocks(
            &input,
            &layout,
            reader.context(),
            MEDIAN_CHUNK_FRAMES,
            job,
            |block| {
                let shares = reader.shares(block);
                let (bins, stereo) = (block.bins(), block.channels() >= 2);
                for f in block.owned() {
                    let row = f * bins..(f + 1) * bins;
                    let vocals = &shares.vocals[row.clone()];
                    let bass = &shares.bass[row.clone()];
                    let percussion = &shares.percussion[row];
                    if stereo {
                        let pair = block.frame(0, f).iter().zip(block.frame(1, f));
                        for (m, (l, r)) in mid.iter_mut().zip(pair) {
                            *m = (*l + *r) * 0.5;
                        }
                    }
                    for ch in 0..block.channels() {
                        // Vocals and bass sit in the centre: they take only the middle of a
                        // stereo pair, and what they leave of their share stays with the
                        // other instruments.
                        let centred = stereo && ch < 2;
                        for (b, x) in block.frame_mut(ch, f).iter_mut().enumerate() {
                            let middle = if centred { mid[b] } else { *x };
                            *x = *x * (go + (gp - go) * percussion[b])
                                + middle * ((gv - go) * vocals[b] + (gb - go) * bass[b]);
                        }
                    }
                }
                Ok(())
            },
        )?;
        *audio = out;
        Ok(())
    }
}

// ---------------------------------------------------------------------- center extract

/// Center Extract: keeps, removes or rebalances what is panned to the centre of a stereo
/// mix against what is to the sides.
#[derive(Debug, Default)]
pub struct CenterExtractTool;

const CENTER_PARAMS: &[ParamSpec] = &[
    part("center", "Center", 0.0),
    part("sides", "Sides", -60.0),
    ParamSpec::range(
        "width",
        "Center width",
        ParamUnit::Percent,
        0.0,
        100.0,
        50.0,
    )
    .with_step(1.0),
    ParamSpec::range("low", "Keep lows below", ParamUnit::Hz, 0.0, 300.0, 0.0).with_step(1.0),
];

impl SpectralModule for CenterExtractTool {
    fn id(&self) -> &'static str {
        "center-extract"
    }
    fn name(&self) -> &'static str {
        "Center Extract"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Separation
    }
    fn params(&self) -> &'static [ParamSpec] {
        CENTER_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.2
    }
    fn requires_stereo(&self) -> bool {
        true
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        if audio.len() < 2 {
            return Err(ModuleError::Refused("this tool needs a stereo file"));
        }
        let sr = region.sample_rate;
        let layout = default_stft_for(sr, 0);
        let gc = part_gain(params, "center");
        let gs = part_gain(params, "sides");
        let sharp = 1.0 + (1.0 - (params.get("width") / 100.0) as f32) * 14.0;
        let keep_below = params.get("low");
        let bins = layout.bins();
        let mut pair: Planar = audio[..2].to_vec();
        apply_block_gains(&mut pair, &layout, 0, DEFAULT_CHUNK_FRAMES, job, |block| {
            block
                .owned()
                .map(|f| {
                    (0..bins)
                        .map(|b| {
                            if keep_below > 0.0 && layout.bin_hz(b, sr) < keep_below {
                                return 1.0;
                            }
                            let c =
                                centreness(block.frame(0, f)[b], block.frame(1, f)[b]).powf(sharp);
                            gc * c + gs * (1.0 - c)
                        })
                        .collect()
                })
                .collect()
        })?;
        for (dst, src) in audio.iter_mut().zip(pair) {
            *dst = src;
        }
        Ok(())
    }
}

// ------------------------------------------------------------------------- deconstruct

/// Deconstruct: splits the sound into tonal partials, noise (breath, air, hiss) and
/// transients, each with its own level.
#[derive(Debug, Default)]
pub struct DeconstructTool;

/// Noise power above what the median of the floor says (it moves from frame to frame).
const NOISE_MARGIN: f32 = 1.4;
/// Below about this frequency partials are too close for the median across frequency, so a
/// drum shows only as a sudden rise.
const DECONSTRUCT_LOW_HZ: f64 = 300.0;

/// How [`DeconstructTool`] reads a sound: filter lengths and the weight of the lows.
struct DeconstructReader {
    /// Exponent of the Wiener masks, on powers.
    power: f32,
    /// Bins either side of the noise floor.
    broad: usize,
    /// Frames either side for the noise floor and for a steady low partial.
    floor: usize,
    steady: usize,
    /// Weight of the lows, per bin.
    low: Vec<f32>,
    /// Bins with any weight in `low`.
    low_bins: usize,
}

impl DeconstructReader {
    fn new(layout: &StftLayout, sample_rate: f64, separation: f32) -> Self {
        let frames = |seconds: f64| (seconds * sample_rate / layout.hop() as f64).round() as usize;
        let low: Vec<f32> = (0..layout.bins())
            .map(|b| {
                let hz = layout.bin_hz(b, sample_rate);
                1.0 - band_weight(hz, DECONSTRUCT_LOW_HZ, sample_rate, 0.5)
            })
            .collect();
        Self {
            power: 0.5 + 1.5 * separation,
            broad: ((300.0 * layout.size() as f64 / sample_rate).round() as usize).max(4),
            floor: frames(0.3).max(4),
            steady: frames(0.15).max(3),
            low_bins: low.iter().take_while(|w| **w > 0.0).count(),
            low,
        }
    }

    /// Frames the shares read either side of a frame.
    fn context(&self) -> usize {
        self.floor.max(self.steady)
    }

    /// How steady the lowest [`low_bins`](Self::low_bins) bins are, `0..=1`, `[frame][low
    /// bin]` flat: the level around each frame against the level in it. A partial may move
    /// by a bin or by 3 % (vibrato) meanwhile.
    fn steadiness(&self, mags: &[f32], bins: usize) -> Vec<f32> {
        let low = self.low_bins;
        let mut near = Vec::with_capacity(mags.len() / bins * low);
        for row in mags.chunks_exact(bins) {
            near.extend((0..low).map(|b| {
                let reach = 1 + (0.03 * b as f32) as usize;
                row[b.saturating_sub(reach)..(b + reach + 1).min(bins)]
                    .iter()
                    .fold(0.0f32, |m, v| m.max(*v))
            }));
        }
        let mut steady = median_over_frames(&near, low, self.steady);
        for (rest, row) in steady.chunks_exact_mut(low).zip(mags.chunks_exact(bins)) {
            for (s, m) in rest.iter_mut().zip(row) {
                *s = (*s / m.max(1e-12)).min(1.0).powi(2);
            }
        }
        steady
    }

    /// The tonal and the transient share of every cell of `block` (`[frame][bin]` flat); the
    /// rest is noise.
    fn shares(&self, block: &SpectralBlock) -> (Vec<f32>, Vec<f32>) {
        let bins = block.bins();
        let mags = block_levels(block);
        let broad = median_over_bins(&mags, bins, self.broad);
        let floor = median_over_frames(&broad, bins, self.floor);
        let steady = self.steadiness(&mags, bins);
        let mut tonal = vec![0.0f32; mags.len()];
        let mut transient = tonal.clone();
        for i in 0..mags.len() {
            let (f, b) = (i / bins, i % bins);
            // The median of the power of noise is ln 2 of its mean.
            let noise = floor[i] * floor[i] / core::f32::consts::LN_2 * NOISE_MARGIN;
            let burst = (broad[i] * broad[i] / core::f32::consts::LN_2 - noise).max(0.0);
            let above = (mags[i] * mags[i] - 2.0 * (noise + burst)).max(0.0);
            let struck = if b < self.low_bins {
                above * self.low[b] * (1.0 - steady[f * self.low_bins + b])
            } else {
                0.0
            };
            let t = (above - struck).max(0.0).powf(self.power);
            let c = (burst + struck).powf(self.power);
            let total = t + c + noise.powf(self.power) + TINY_LEVEL;
            tonal[i] = t / total;
            transient[i] = c / total;
        }
        (tonal, transient)
    }
}

const DECONSTRUCT_PARAMS: &[ParamSpec] = &[
    part("tonal", "Tonal", 0.0),
    part("noise", "Noise", 0.0),
    part("transient", "Transient", 0.0),
    separation(60.0),
];

impl SpectralModule for DeconstructTool {
    fn id(&self) -> &'static str {
        "deconstruct"
    }
    fn name(&self) -> &'static str {
        "Deconstruct"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Separation
    }
    fn params(&self) -> &'static [ParamSpec] {
        DECONSTRUCT_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.4
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let sr = region.sample_rate;
        let layout = default_stft_for(sr, 1);
        let sep = (params.get("separation") / 100.0) as f32;
        let (gt, gn, gtr) = (
            part_gain(params, "tonal"),
            part_gain(params, "noise"),
            part_gain(params, "transient"),
        );
        let reader = DeconstructReader::new(&layout, sr, sep);
        apply_block_gains(
            audio,
            &layout,
            reader.context(),
            MEDIAN_CHUNK_FRAMES,
            job,
            |block| {
                let bins = block.bins();
                let (tonal, transient) = reader.shares(block);
                block
                    .owned()
                    .map(|f| {
                        let row = f * bins..(f + 1) * bins;
                        tonal[row.clone()]
                            .iter()
                            .zip(&transient[row])
                            .map(|(t, c)| gn + (gt - gn) * t + (gtr - gn) * c)
                            .collect()
                    })
                    .collect()
            },
        )?;
        Ok(())
    }
}

// --------------------------------------------------------------------------- de-bleed

/// How strongly one channel leaks into the other, per bin.
#[derive(Debug, Clone, PartialEq)]
pub struct BleedTransfer {
    /// Magnitude gain from the source channel to the other, per bin.
    pub gain: Vec<f32>,
    /// FFT size it was measured with.
    pub fft_size: usize,
    /// Source channel (0 or 1).
    pub source: usize,
    /// Sample rate it was measured at.
    pub sample_rate: f64,
}

/// De-bleed: removes the sound of one channel that leaked into the other (a headphone
/// click track, a second microphone). Learning on a passage where the other channel holds
/// only the leak gives the best result; without it the leak is estimated.
#[derive(Debug, Default)]
pub struct DebleedTool {
    transfer: RwLock<Option<Arc<BleedTransfer>>>,
}

const DEBLEED_PARAMS: &[ParamSpec] = &[
    ParamSpec::choice(
        "source",
        "Bleed source",
        &["Channel 1 (left)", "Channel 2 (right)"],
        0,
    ),
    ParamSpec::range(
        "strength",
        "Strength",
        ParamUnit::Percent,
        0.0,
        200.0,
        100.0,
    )
    .with_step(1.0),
    ParamSpec::range("floor", "Max reduction", ParamUnit::Db, 3.0, 60.0, 30.0).with_step(0.5),
    ParamSpec::range("smooth", "Smoothing", ParamUnit::Percent, 0.0, 100.0, 40.0).with_step(1.0),
];

/// Calls `visit(source bins, other bins)` for every `step`-th frame of the pair.
fn pair_frames(
    src: &[f32],
    dst: &[f32],
    layout: &StftLayout,
    step: usize,
    job: &Job<'_>,
    mut visit: impl FnMut(&[Complex32], &[Complex32]),
) -> Result<(), SpectralError> {
    let mut stft = OfflineStft::new(*layout)?;
    let mut a = vec![Complex32::new(0.0, 0.0); layout.bins()];
    let mut b = a.clone();
    for f in (0..layout.num_frames(src.len())).step_by(step.max(1)) {
        if f % 64 == 0 {
            job.check()?;
        }
        let start = layout.frame_start(f);
        stft.forward(src, start, &mut a);
        stft.forward(dst, start, &mut b);
        visit(&a, &b);
    }
    Ok(())
}

impl DebleedTool {
    /// The learned transfer, if any.
    pub fn transfer(&self) -> Option<Arc<BleedTransfer>> {
        self.transfer.read().ok().and_then(|t| t.clone())
    }

    fn set_transfer(&self, t: Option<BleedTransfer>) {
        if let Ok(mut slot) = self.transfer.write() {
            *slot = t.map(Arc::new);
        }
    }

    /// The leak estimated without learning: per bin, the 10th percentile of the level
    /// ratio over every second frame (the leak is the floor of what the other channel holds
    /// relative to the source).
    fn estimate(
        src: &[f32],
        dst: &[f32],
        layout: &StftLayout,
        job: &Job<'_>,
    ) -> Result<Vec<f32>, SpectralError> {
        let mut ratios: Vec<Vec<f32>> = vec![Vec::new(); layout.bins()];
        pair_frames(src, dst, layout, 2, job, |a, b| {
            for ((r, x), y) in ratios.iter_mut().zip(a).zip(b) {
                let s = x.norm();
                if s > 1e-6 {
                    r.push(y.norm() / s);
                }
            }
        })?;
        let mut h: Vec<f32> = ratios
            .iter_mut()
            .map(|r| {
                if r.is_empty() {
                    0.0
                } else {
                    let k = r.len() / 10;
                    *r.select_nth_unstable_by(k, f32::total_cmp).1
                }
            })
            .collect();
        smooth_bins(&mut h, 4);
        Ok(h)
    }
}

impl SpectralModule for DebleedTool {
    fn id(&self) -> &'static str {
        "debleed"
    }
    fn name(&self) -> &'static str {
        "De-bleed"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Separation
    }
    fn params(&self) -> &'static [ParamSpec] {
        DEBLEED_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.3
    }
    fn requires_stereo(&self) -> bool {
        true
    }
    fn learn_label(&self) -> Option<&'static str> {
        Some("Learn Bleed")
    }
    fn learn(
        &self,
        audio: &Planar,
        sample_rate: f64,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<Learned, ModuleError> {
        if audio.len() < 2 {
            return Err(ModuleError::Refused("De-bleed needs a stereo file"));
        }
        let src = params.choice("source").min(1);
        let dst = 1 - src;
        let layout = default_stft_for(sample_rate, 0);
        let mut num = vec![0.0f64; layout.bins()];
        let mut den = vec![0.0f64; layout.bins()];
        pair_frames(&audio[src], &audio[dst], &layout, 1, job, |a, b| {
            for (((n, d), x), y) in num.iter_mut().zip(den.iter_mut()).zip(a).zip(b) {
                *n += f64::from(y.norm()) * f64::from(x.norm());
                *d += f64::from(x.norm_sqr());
            }
        })?;
        let mut gain: Vec<f32> = num
            .iter()
            .zip(&den)
            .map(|(&n, &d)| if d > 1e-20 { (n / d) as f32 } else { 0.0 })
            .collect();
        smooth_bins(&mut gain, 3);
        self.set_transfer(Some(BleedTransfer {
            gain,
            fft_size: layout.size(),
            source: src,
            sample_rate,
        }));
        Ok(Learned {
            summary: format!(
                "Learned how channel {} bleeds into channel {}.",
                src + 1,
                dst + 1
            ),
            suggested: Vec::new(),
        })
    }
    fn learned_summary(&self) -> Option<String> {
        self.transfer()
            .map(|t| format!("Bleed transfer learned (source channel {})", t.source + 1))
    }
    fn forget(&self) {
        self.set_transfer(None);
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        if audio.len() < 2 {
            return Err(ModuleError::Refused("De-bleed needs a stereo file"));
        }
        let sr = region.sample_rate;
        let layout = default_stft_for(sr, 0);
        let src = params.choice("source").min(1);
        let dst = 1 - src;
        let strength = (params.get("strength") / 100.0) as f32;
        let floor = db_to_gain(-params.get("floor") as f32);
        let smooth = (params.get("smooth") / 100.0) as f32;
        let h = match self.transfer() {
            Some(t)
                if t.fft_size == layout.size()
                    && t.source == src
                    && (t.sample_rate - sr).abs() <= 1.0 =>
            {
                t.gain.clone()
            }
            _ => Self::estimate(&audio[src], &audio[dst], &layout, job)?,
        };
        let mut state = vec![1.0f32; layout.bins()];
        let pair = [audio[src].as_slice(), audio[dst].as_slice()];
        let out = process_blocks(&pair, &layout, 0, DEFAULT_CHUNK_FRAMES, job, |block| {
            for f in block.owned() {
                let s: Vec<f32> = block.frame(0, f).iter().map(|v| v.norm()).collect();
                for (b, x) in block.frame_mut(1, f).iter_mut().enumerate() {
                    let bleed = strength * h[b] * s[b];
                    let mag = x.norm();
                    let g = if mag > 0.0 {
                        (1.0 - bleed * bleed / (mag * mag)).max(0.0)
                    } else {
                        1.0
                    }
                    .max(floor);
                    state[b] = if g < state[b] {
                        g
                    } else {
                        state[b] * smooth + g * (1.0 - smooth)
                    };
                    *x *= state[b].sqrt();
                }
            }
            Ok(())
        })?;
        if let Some(cleaned) = out.into_iter().nth(1) {
            audio[dst] = cleaned;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use super::*;
    use crate::random::XorShift32;
    use crate::spectral_edit::noise::percentile;
    use crate::spectral_edit::utility::rms;
    use crate::spectral_edit::utility::tests::{SR, run, sine};

    fn noise(seconds: f64, amp: f32, seed: u32) -> Vec<f32> {
        let mut r = XorShift32::new(seed);
        (0..(seconds * SR) as usize)
            .map(|_| amp * r.next_bipolar())
            .collect()
    }

    fn mid(x: &[f32]) -> Vec<f32> {
        x[9600..x.len() - 9600].to_vec()
    }

    fn max_diff(a: &[f32], b: &[f32]) -> f32 {
        a.iter()
            .zip(b)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0, f32::max)
    }

    #[test]
    fn neutral_settings_leave_the_audio_alone() {
        let x = sine(330.0, 0.2, 1.0)
            .iter()
            .zip(noise(1.0, 0.05, 1))
            .map(|(a, b)| a + b)
            .collect::<Vec<_>>();
        type Case<'a> = (&'a dyn SpectralModule, Vec<(&'a str, f64)>);
        let tools: [Case<'_>; 2] = [(&MusicRebalanceTool, vec![]), (&DeconstructTool, vec![])];
        for (tool, set) in tools {
            let mut a = vec![x.clone(), x.clone()];
            run(tool, &mut a, &set).unwrap();
            assert!(max_diff(&mid(&a[0]), &mid(&x)) < 1e-3, "{}", tool.id());
        }
        let mut c = vec![x.clone(), x.clone()];
        run(&CenterExtractTool, &mut c, &[("sides", 0.0)]).unwrap();
        assert!(max_diff(&mid(&c[0]), &mid(&x)) < 1e-3);
    }

    #[test]
    fn rebalance_mutes_percussion_and_keeps_the_tone() {
        // A steady tone plus clicks every 0.25 s.
        let mut x = sine(440.0, 0.2, 2.0);
        for k in 0..8 {
            let at = (f64::from(k) * 0.25 * SR) as usize + 100;
            for v in &mut x[at..at + 24] {
                *v += 0.8;
            }
        }
        let mut a = vec![x.clone()];
        run(&MusicRebalanceTool, &mut a, &[("percussion", -60.0)]).unwrap();
        // The clicks are mostly gone: the peak drops towards the tone's.
        let peak = mid(&a[0]).iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(peak < 0.5, "{peak}");
        // The tone stays.
        let tone = rms(&[a[0][30_000..34_000].to_vec()]);
        assert!(tone > 0.1, "{tone}");
    }

    #[test]
    fn a_running_percentile_is_the_percentile_of_each_window() {
        let v = noise(0.01, 1.0, 9);
        let mut sorted = Vec::new();
        for (radius, percent) in [(1usize, 50usize), (4, 50), (30, 15), (30, 100), (1000, 50)] {
            let mut out = vec![0.0f32; v.len()];
            running_percentile(&v, radius, percent, &mut sorted, &mut out);
            for (i, o) in out.iter().enumerate() {
                let end = (i + radius + 1).min(v.len());
                let mut window = v[i.saturating_sub(radius)..end].to_vec();
                let wanted = percentile(&mut window, percent);
                assert_eq!(*o, wanted, "{i} of radius {radius}, {percent} %");
            }
        }
    }

    /// How far `out` is from a scaled copy of `part`, in dB (higher is better).
    fn match_db(out: &[Vec<f32>], part: &[Vec<f32>]) -> f64 {
        let (mut dot, mut own, mut all) = (0.0f64, 0.0f64, 0.0f64);
        for (o, p) in out.iter().zip(part) {
            for (x, y) in mid(o).into_iter().zip(mid(p)) {
                let (x, y) = (f64::from(x), f64::from(y));
                dot += x * y;
                own += y * y;
                all += x * x;
            }
        }
        let kept = dot * dot / own;
        10.0 * (kept / (all - kept).max(1e-12)).log10()
    }

    /// Runs `tool` with every part of `ids` muted except `keep`.
    fn solo(tool: &dyn SpectralModule, mix: &Planar, ids: &[&str], keep: &str) -> Planar {
        let muted: Vec<(&str, f64)> = ids
            .iter()
            .filter(|id| **id != keep)
            .map(|id| (*id, -60.0))
            .collect();
        let mut a = mix.clone();
        run(tool, &mut a, &muted).unwrap();
        a
    }

    fn sum(parts: &[&Planar]) -> Planar {
        let mut out = parts[0].clone();
        for part in &parts[1..] {
            for (o, p) in out.iter_mut().zip(*part) {
                for (x, y) in o.iter_mut().zip(p) {
                    *x += y;
                }
            }
        }
        out
    }

    /// Eight partials over 220 Hz with a vibrato of ±30 cents.
    fn sung_note(seconds: f64) -> Vec<f32> {
        let mut phase = 0.0f64;
        (0..(seconds * SR) as usize)
            .map(|i| {
                let turn = core::f64::consts::TAU;
                let sway = (turn * 5.5 * i as f64 / SR).sin();
                phase += turn * 220.0 * (30.0 / 1200.0 * sway).exp2() / SR;
                (1..=8)
                    .map(|h| 0.2 * (phase * f64::from(h)).sin() / f64::from(h))
                    .sum::<f64>() as f32
            })
            .collect()
    }

    const REBALANCE_IDS: [&str; 4] = ["vocals", "bass", "percussion", "other"];

    #[test]
    fn rebalance_splits_bass_notes_from_kicks_and_the_sides() {
        let n = (3.0 * SR) as usize;
        let turn = core::f64::consts::TAU;
        let (mut bass, mut kicks) = (vec![0.0f32; n], vec![0.0f32; n]);
        for k in 0..6 {
            let hz = [55.0, 49.0, 65.0][k % 3];
            for i in 0..24_000 {
                let t = i as f64 / SR;
                let level = 0.2 * (t.min(0.5 - t) / 0.01).min(1.0);
                let wave = (turn * hz * t).sin() + 0.3 * (turn * 2.0 * hz * t).sin();
                bass[k * 24_000 + i] = (level * wave) as f32;
            }
            for i in 0..9_600 {
                let t = i as f64 / SR;
                let level = 0.4 * (-20.0 * t).exp() * ((0.2 - t) / 0.02).min(1.0);
                kicks[k * 24_000 + 10_000 + i] = (level * (turn * 80.0 * t).sin()) as f32;
            }
        }
        let bass = vec![bass.clone(), bass];
        let kicks = vec![kicks.clone(), kicks];
        let side = vec![sine(196.0, 0.1, 3.0), vec![0.0; n]];
        let mix = sum(&[&bass, &kicks, &side]);
        let tool = MusicRebalanceTool;
        let parts = REBALANCE_IDS.map(|id| solo(&tool, &mix, &REBALANCE_IDS, id));
        // The prototype reaches 16, 9 and 29 dB (6, -7 and 25 dB before the bass and the
        // kicks were told apart).
        let scores = [
            match_db(&parts[1], &bass),
            match_db(&parts[2], &kicks),
            match_db(&parts[3], &side),
        ];
        assert!(scores[0] > 12.0, "{scores:?}");
        assert!(scores[1] > 5.0, "{scores:?}");
        assert!(scores[2] > 20.0, "{scores:?}");
        // The parts add up to the mix.
        let whole = sum(&[&parts[0], &parts[1], &parts[2], &parts[3]]);
        for (a, b) in whole.iter().zip(&mix) {
            assert!(max_diff(&mid(a), &mid(b)) < 1e-4);
        }
    }

    #[test]
    fn rebalance_splits_a_centred_voice_from_a_wide_chord() {
        let voice = sung_note(3.0);
        let voice = vec![voice.clone(), voice];
        let chord = |notes: [f64; 3]| {
            let notes = notes.map(|hz| vec![sine(hz, 0.08, 3.0)]);
            sum(&[&notes[0], &notes[1], &notes[2]]).remove(0)
        };
        let sides = vec![
            chord([261.63, 392.0, 587.33]),
            chord([329.63, 493.88, 783.99]),
        ];
        let mix = sum(&[&voice, &sides]);
        let sung = solo(&MusicRebalanceTool, &mix, &REBALANCE_IDS, "vocals");
        let rest = solo(&MusicRebalanceTool, &mix, &REBALANCE_IDS, "other");
        // 11.5 and 13.8 dB in the prototype.
        let scores = (match_db(&sung, &voice), match_db(&rest, &sides));
        assert!(scores.0 > 8.5 && scores.1 > 10.5, "{scores:?}");
    }

    #[test]
    fn deconstruct_splits_a_sung_note_from_air_and_hits() {
        const IDS: [&str; 3] = ["tonal", "noise", "transient"];
        let note = vec![sung_note(3.0)];
        let mut r = XorShift32::new(11);
        let air: Planar = vec![
            (0..note[0].len())
                .map(|_| 0.02 * r.next_bipolar())
                .collect(),
        ];
        let mut hits: Planar = vec![vec![0.0; note[0].len()]];
        for k in 1..8 {
            for i in 0..400 {
                hits[0][k * 18_000 + i] += 0.5 * r.next_bipolar() * (-(i as f32) / 80.0).exp();
            }
        }
        let mix = sum(&[&note, &air, &hits]);
        let parts = IDS.map(|id| solo(&DeconstructTool, &mix, &IDS, id));
        // The prototype reaches 34, 8.0 and 8.8 dB (a plain harmonic / percussive split
        // leaves the noise below 0 dB).
        let scores = [
            match_db(&parts[0], &note),
            match_db(&parts[1], &air),
            match_db(&parts[2], &hits),
        ];
        assert!(scores[0] > 28.0, "{scores:?}");
        assert!(scores[1] > 6.0, "{scores:?}");
        assert!(scores[2] > 6.0, "{scores:?}");
        let whole = sum(&[&parts[0], &parts[1], &parts[2]]);
        assert!(max_diff(&mid(&whole[0]), &mid(&mix[0])) < 1e-4);
    }

    #[test]
    fn deconstruct_leaves_a_clean_note_and_plain_noise_in_one_part() {
        let off = |out: &Planar, x: &Planar| {
            let left: Vec<f32> = mid(&out[0])
                .iter()
                .zip(mid(&x[0]))
                .map(|(a, b)| a - b)
                .collect();
            20.0 * (rms(&[left]) / rms(&[mid(&x[0])])).log10()
        };
        // -38 and -16 dB in the prototype (-33 and -4 dB before).
        let note = vec![sung_note(2.0)];
        let mut a = note.clone();
        run(
            &DeconstructTool,
            &mut a,
            &[("noise", -60.0), ("transient", -60.0)],
        )
        .unwrap();
        assert!(off(&a, &note) < -32.0, "{}", off(&a, &note));
        let air = vec![noise(2.0, 0.02, 11)];
        let mut b = air.clone();
        run(
            &DeconstructTool,
            &mut b,
            &[("tonal", -60.0), ("transient", -60.0)],
        )
        .unwrap();
        assert!(off(&b, &air) < -11.0, "{}", off(&b, &air));
    }

    #[test]
    fn center_extract_keeps_the_centre_and_drops_a_side() {
        let centre = sine(500.0, 0.2, 1.0);
        let side = noise(1.0, 0.2, 2);
        let l: Vec<f32> = centre.iter().zip(&side).map(|(c, s)| c + s).collect();
        let r = centre.clone();
        let mut a = vec![l, r];
        run(&CenterExtractTool, &mut a, &[("width", 0.0)]).unwrap();
        // Left now holds mostly the centre tone.
        let left_side: Vec<f32> = mid(&a[0])
            .iter()
            .zip(mid(&centre))
            .map(|(x, c)| x - c)
            .collect();
        assert!(rms(&[left_side]) < 0.5 * rms(&[mid(&side)]));
        let mut mono = vec![centre];
        assert!(run(&CenterExtractTool, &mut mono, &[]).is_err());
    }

    #[test]
    fn deconstruct_takes_out_the_noise_and_keeps_the_partial() {
        let tone = sine(1000.0, 0.3, 2.0);
        let hiss = noise(2.0, 0.05, 3);
        let x: Vec<f32> = tone.iter().zip(&hiss).map(|(a, b)| a + b).collect();
        let mut a = vec![x];
        run(
            &DeconstructTool,
            &mut a,
            &[("noise", -60.0), ("transient", -60.0)],
        )
        .unwrap();
        let left: Vec<f32> = mid(&a[0])
            .iter()
            .zip(mid(&tone))
            .map(|(x, t)| x - t)
            .collect();
        assert!(rms(&[left]) < 0.5 * rms(&[mid(&hiss)]), "noise left");
        assert!(rms(&[mid(&a[0])]) > 0.8 * rms(&[mid(&tone)]));
    }

    #[test]
    fn debleed_removes_a_learned_leak() {
        let click = noise(2.0, 0.3, 5);
        let voice = sine(300.0, 0.2, 2.0);
        let leak: Vec<f32> = click.iter().map(|c| 0.25 * c).collect();
        let tool = DebleedTool::default();
        // Learn on a passage where channel 2 holds only the leak.
        tool.learn(
            &vec![click[..48_000].to_vec(), leak[..48_000].to_vec()],
            SR,
            &Params::defaults(DEBLEED_PARAMS),
            &mut Job::new(),
        )
        .unwrap();
        assert_eq!(
            tool.learned_summary().unwrap(),
            "Bleed transfer learned (source channel 1)"
        );
        let r: Vec<f32> = voice.iter().zip(&leak).map(|(v, l)| v + l).collect();
        let mut a = vec![click.clone(), r];
        run(&tool, &mut a, &[]).unwrap();
        assert_eq!(a[0], click, "the source stays");
        let left: Vec<f32> = mid(&a[1])
            .iter()
            .zip(mid(&voice))
            .map(|(x, v)| x - v)
            .collect();
        assert!(rms(&[left]) < 0.5 * rms(&[mid(&leak)]));
        // Blind estimate without learning also lowers it.
        let blind = DebleedTool::default();
        let r2: Vec<f32> = voice.iter().zip(&leak).map(|(v, l)| v + l).collect();
        let mut b = vec![click, r2];
        run(&blind, &mut b, &[]).unwrap();
        let left2: Vec<f32> = mid(&b[1])
            .iter()
            .zip(mid(&voice))
            .map(|(x, v)| x - v)
            .collect();
        assert!(rms(&[left2]) < 0.8 * rms(&[mid(&leak)]));
    }

    #[test]
    fn band_weight_and_centreness_behave_at_their_edges() {
        assert_eq!(band_weight(0.0, 100.0, 1000.0, 0.25), 0.0);
        assert_eq!(band_weight(300.0, 100.0, 1000.0, 0.25), 1.0);
        assert_eq!(band_weight(10_000.0, 100.0, 1000.0, 0.25), 0.0);
        assert!((band_weight(100.0, 100.0, 1000.0, 0.25) - 0.5).abs() < 1e-3);
        let a = Complex32::new(0.3, 0.1);
        assert!((centreness(a, a) - 1.0).abs() < 1e-6);
        assert!(centreness(a, -a) < 1e-6);
        assert!(centreness(a, Complex32::new(0.0, 0.0)) < 1e-6);
    }
}
