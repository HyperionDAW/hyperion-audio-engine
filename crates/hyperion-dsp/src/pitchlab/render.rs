//! PitchLab offline renderer: turns edited notes into per-sample control curves and renders the
//! corrected audio with the [`joint`] shifter.
//!
//! Matches HyperION 1.x behaviour: the same render, in memory. The caller reads the source
//! audio and writes the result; nothing here touches files.
//!
//! * A [`TimeMap`] built from the notes' edited and source bounds gives each output sample its
//!   source position (stretched and moved notes, linear between notes).
//! * Each output sample takes its note by output time. Pitch-processed notes contribute a
//!   correction in semitones (see [`correction_at`]), a formant shift and a per-note lifter.
//!   Every note contributes its gain (muted = silence).
//! * Short inactive gaps (≤ 30 ms) between processed spans are bridged, adjacent notes with a
//!   transition get a smoothstep glide, then correction, formant and gain are smoothed with a
//!   zero-phase one-pole (6 / 10 / 4 ms). The wet mask and the gain ramp rise over 10 / 4 ms
//!   inside active spans.
//! * Ratios are `2^(correction / 12)`, warps `(preserve ? ratio : 1) · 2^(-formant / 12)`.
//! * Long renders are split into blocks, cut in quiet spans where possible, otherwise joined
//!   with phase continuity and a linear crossfade.
//! * Gain applies after the shifter (soft limit above 0.98 when boosting), samples are
//!   sanitised (NaN → 0, ±4), and the take gets 3 ms edge fades.

use super::joint::{self, Controls, JoinPhase, JoinState, JointError, JointParams};
use super::notes::{CurvePoint, Note, midi_to_hz};
use core::fmt;

/// Margin of source samples read around the positions a block needs.
const READ_MARGIN: f64 = 2048.0 + 256.0;
/// Shifter hop; joined blocks align their source read to it.
const JOIN_ALIGN: usize = 128;

/// Piecewise-linear map from output (edited) time to source time.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TimeMap {
    /// `(output seconds, source seconds)`, output non-decreasing, source increasing.
    anchors: Vec<(f64, f64)>,
}

impl TimeMap {
    /// Builds the map from the notes' edited (`start`/`end`) and source bounds. `duration`
    /// (seconds, 0 = unknown) pins the end back onto the identity when there is room.
    #[must_use]
    pub fn build(notes: &[Note], duration: f64) -> Self {
        let mut pairs: Vec<(f64, f64)> = Vec::with_capacity(notes.len() * 2);
        for n in notes {
            let (s0, s1) = (n.source_start, n.source_end);
            if s0.is_finite() && s1.is_finite() && s1 > s0 {
                pairs.push((s0, n.start));
                pairs.push((s1, n.end));
            }
        }
        pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut anchors: Vec<(f64, f64)> = Vec::with_capacity(pairs.len() + 2);
        for (src, out) in pairs {
            if let Some(last) = anchors.last_mut() {
                if (src - last.1).abs() <= 1e-9 {
                    last.0 = last.0.max(out);
                    continue;
                }
                let out = out.max(last.0);
                anchors.push((out, src));
            } else {
                anchors.push((out, src));
            }
        }
        if let Some(&(out, src)) = anchors.first()
            && out > 0.05
            && src > 0.05
            && (out - src).abs() > 1e-9
        {
            anchors.insert(0, (0.0, 0.0));
        }
        if let Some(&(out, src)) = anchors.last()
            && duration > 0.0
            && duration - out > 0.05
            && duration - src > 0.05
            && (out - src).abs() > 1e-9
        {
            anchors.push((duration, duration));
        }
        Self { anchors }
    }

    /// Source time of output time `t` (unit slope before the first and after the last anchor).
    #[must_use]
    pub fn source_at(&self, t: f64) -> f64 {
        let (Some(&(o0, s0)), Some(&(on, sn))) = (self.anchors.first(), self.anchors.last()) else {
            return t;
        };
        if t <= o0 {
            return s0 + (t - o0);
        }
        if t >= on {
            return sn + (t - on);
        }
        let j = self.anchors.partition_point(|a| a.0 <= t).max(1);
        let (oa, sa) = self.anchors[j - 1];
        let (ob, sb) = self.anchors[j];
        let span = ob - oa;
        if span <= 1e-12 {
            sb
        } else {
            sa + (sb - sa) * (t - oa) / span
        }
    }

    /// Whether every anchor maps a time onto itself.
    #[must_use]
    pub fn is_identity(&self) -> bool {
        self.anchors.iter().all(|(o, s)| (o - s).abs() <= 1e-9)
    }

    /// The anchors, `(output seconds, source seconds)`.
    #[must_use]
    pub fn anchors(&self) -> &[(f64, f64)] {
        &self.anchors
    }
}

/// Whether a note is pitch-processed (not locked, muted, sibilant or breath, nor protected as
/// one).
#[must_use]
pub fn needs_pitch_processing(n: &Note) -> bool {
    !(n.locked || n.muted || n.sibilant || n.breath || n.protected_sibilant || n.protected_breath)
}

/// `(slope per second, centre time, first time, last time)` of a note's pitch trend.
type DriftLine = (f64, f64, f64, f64);

/// Least-squares line of a note's pitch curve.
fn drift_line(curve: &[CurvePoint]) -> Option<DriftLine> {
    if curve.len() < 2 {
        return None;
    }
    let n = curve.len() as f64;
    let mt = curve.iter().map(|p| p.time).sum::<f64>() / n;
    let mm = curve.iter().map(|p| p.midi).sum::<f64>() / n;
    let (mut cov, mut var) = (0.0, 0.0);
    for p in curve {
        cov += (p.time - mt) * (p.midi - mm);
        var += (p.time - mt) * (p.time - mt);
    }
    let slope = if var > 1e-12 { cov / var } else { 0.0 };
    Some((slope, mt, curve[0].time, curve[curve.len() - 1].time))
}

/// Linear interpolation of a curve's MIDI at `t`, holding the end values outside it.
fn curve_midi(curve: &[CurvePoint], t: f64, fallback: f64) -> f64 {
    let (Some(first), Some(last)) = (curve.first(), curve.last()) else {
        return fallback;
    };
    if t <= first.time {
        return first.midi;
    }
    if t >= last.time {
        return last.midi;
    }
    let j = curve.partition_point(|p| p.time <= t).max(1);
    let (a, b) = (&curve[j - 1], &curve[j]);
    let span = b.time - a.time;
    if span <= 0.0 {
        a.midi
    } else {
        a.midi + (b.midi - a.midi) * (t - a.time) / span
    }
}

/// Pitch correction in semitones (clamped to ±12) of `note` at source time `t`.
///
/// Locked or muted notes get 0. A hand-drawn [`Note::corrected_curve`] wins outright.
/// Otherwise the note's detected curve is split into its mean, a least-squares trend and the
/// wobble around it; the mean moves toward the target by `max(correction, snap)` strength, and
/// the trend and wobble are scaled by `pitch_drift_amount` and `vibrato_amount` (≤ 0.0001 =
/// unchanged).
#[must_use]
pub fn correction_at(note: &Note, t: f64) -> f64 {
    correction_with_line(note, t, drift_line(&note.curve))
}

fn correction_with_line(note: &Note, t: f64, line: Option<DriftLine>) -> f64 {
    if note.locked || note.muted {
        return 0.0;
    }
    let mean = note.original_midi;
    let original = curve_midi(&note.curve, t, mean);
    if !note.corrected_curve.is_empty() {
        let desired = curve_midi(&note.corrected_curve, t, note.target_midi);
        return (desired - original).clamp(-12.0, 12.0);
    }
    let strength = f64::from(note.correction_strength.max(note.snap_strength)).clamp(0.0, 1.0);
    let scale = |v: f32| if v > 0.0001 { f64::from(v) } else { 1.0 };
    let (vib, drift) = (scale(note.vibrato_amount), scale(note.pitch_drift_amount));
    let trend = line.map_or(0.0, |(slope, centre, first, last)| {
        slope * (t.clamp(first, last) - centre)
    });
    let wobble = original - mean - trend;
    let centre = mean + (note.target_midi - mean) * strength;
    let desired = centre + trend * drift + wobble * vib;
    (desired - original).clamp(-12.0, 12.0)
}

/// How long renders are split.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlockSize {
    /// One pass up to 2^21 samples × channels, otherwise blocks of 2^19 / channels.
    #[default]
    Auto,
    /// Always one pass.
    OnePass,
    /// Blocks of this many samples (one pass when the region is at most twice as long).
    /// Smaller values than two of the 20 ms joins between blocks count as that length.
    Samples(usize),
}

/// Renderer options.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RenderOptions {
    /// Keep formants when shifting pitch (warp follows the ratio).
    pub preserve_formants: bool,
    /// Block splitting.
    pub block_size: BlockSize,
    /// Shifter parameters; `lifter` is replaced by the sample-rate default.
    pub shifter: JointParams,
}

/// The rendered region, on the output (edited) timeline.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Region {
    /// Start, seconds.
    pub offset_seconds: f64,
    /// Length in seconds; `None` = to the end.
    pub length_seconds: Option<f64>,
}

/// Renderer errors.
#[derive(Debug, Clone, PartialEq)]
pub enum RenderError {
    /// No notes: run the analysis first.
    MissingAnalysis,
    /// Only mono and stereo sources, all channels the same length.
    InvalidChannels,
    /// The source has no samples.
    EmptySource,
    /// `cancel` returned `true`.
    Cancelled,
    /// The shifter failed.
    Shifter(JointError),
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingAnalysis => {
                f.write_str("HyperTune analysis is missing; run Analyze first")
            }
            Self::InvalidChannels => {
                f.write_str("source must be mono or stereo with equal lengths")
            }
            Self::EmptySource => f.write_str("source audio is empty"),
            Self::Cancelled => f.write_str("render cancelled"),
            Self::Shifter(e) => write!(f, "pitch processing failed: {e}"),
        }
    }
}

impl std::error::Error for RenderError {}

/// One render block, in samples relative to the region start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Block {
    keep_start: usize,
    keep_end: usize,
    render_start: usize,
    render_end: usize,
    crossfade: usize,
}

/// Renders the corrected region of `source` (1–2 channels at `sample_rate`) for the edited
/// `notes`. `duration` is the document duration in seconds (0 = unknown). Returns one `f32`
/// buffer per channel of the region's length. `progress` receives 0..=1; `cancel` is polled
/// regularly.
///
/// # Errors
/// See [`RenderError`].
#[allow(clippy::too_many_arguments)]
pub fn render_corrected(
    notes: &[Note],
    duration: f64,
    source: &[&[f32]],
    sample_rate: f64,
    region: Region,
    options: &RenderOptions,
    progress: &dyn Fn(f32),
    cancel: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<Vec<f32>>, RenderError> {
    if notes.is_empty() {
        return Err(RenderError::MissingAnalysis);
    }
    let ch = source.len();
    if !(1..=2).contains(&ch) || source.iter().any(|c| c.len() != source[0].len()) {
        return Err(RenderError::InvalidChannels);
    }
    let len = source[0].len();
    if len == 0 {
        return Err(RenderError::EmptySource);
    }
    progress(0.02);
    let sr = if sample_rate > 1.0 {
        sample_rate
    } else {
        44_100.0
    };
    let offset = ((region.offset_seconds.max(0.0) * sr).round() as usize).min(len - 1);
    let total = region
        .length_seconds
        .map_or(len - offset, |l| (l * sr).round().max(0.0) as usize)
        .clamp(1, len - offset);

    let mut sorted: Vec<&Note> = notes.iter().collect();
    sorted.sort_by(|a, b| a.start.total_cmp(&b.start));
    let map = TimeMap::build(notes, duration);
    let mut blocks = plan_blocks(&sorted, &map, sr, offset, total, ch, options.block_size);
    let default_lifter = (sr * 0.0011).round().clamp(16.0, 256.0);
    let mut shifter = options.shifter.clone();
    shifter.lifter = default_lifter;

    let mut out = vec![vec![0.0f32; total]; ch];
    let mut tail: Vec<Vec<f32>> = Vec::new();
    let mut carry: Option<JoinPhase> = None;
    let count = blocks.len();
    for b in 0..count {
        if cancel() {
            return Err(RenderError::Cancelled);
        }
        let block = blocks[b];
        let next_xf = blocks.get(b + 1).map_or(0, |n| n.crossfade);
        let mut join = JoinState::default();
        if next_xf > 0 {
            let next_start = blocks[b + 1].render_start;
            join.capture_at = Some((next_start - block.render_start) as f64);
        }
        if let Some(start) = carry.take() {
            join.start_fraction = start.output_index.fract();
            join.start = Some(start);
        }
        let joining = join.capture_at.is_some() || join.start.is_some();
        let ctx = BlockCtx {
            notes: &sorted,
            map: &map,
            sr,
            abs_start: offset + block.render_start,
            count: block.render_end - block.render_start,
            preserve_formants: options.preserve_formants,
            default_lifter,
        };
        let span = 0.02 + 0.97 * b as f32 / count as f32;
        progress(span);
        let rendered = ctx.render(
            source,
            &shifter,
            joining,
            if joining { Some(&mut join) } else { None },
            cancel,
        )?;
        progress(0.02 + 0.97 * (b + 1) as f32 / count as f32);

        let from = block.keep_start - block.render_start;
        let to = block.keep_end - block.render_start;
        let mut rendered = rendered;
        if block.crossfade > 0 && !tail.is_empty() {
            let xf = block.crossfade.min(to - from);
            for (c, r) in rendered.iter_mut().enumerate() {
                for i in 0..xf {
                    let w = (i as f32 + 0.5) / block.crossfade as f32;
                    let old = tail[c].get(i).copied().unwrap_or(0.0);
                    r[from + i] = old + (r[from + i] - old) * w;
                }
            }
        }
        tail = if next_xf > 0 {
            rendered
                .iter()
                .map(|r| r[to..(to + next_xf).min(r.len())].to_vec())
                .collect()
        } else {
            Vec::new()
        };
        for (o, r) in out.iter_mut().zip(&rendered) {
            o[block.keep_start..block.keep_end].copy_from_slice(&r[from..to]);
        }
        if let Some(captured) = join.captured.take()
            && b + 1 < count
        {
            let candidate = block.render_start + captured.output_index.floor() as usize;
            if candidate <= blocks[b + 1].keep_start {
                blocks[b + 1].render_start = candidate;
                carry = Some(captured);
            }
        }
    }
    apply_edge_fades(&mut out, sr);
    progress(1.0);
    Ok(out)
}

/// Linear 3 ms (16..=512 samples) fade-in and fade-out on the take's edges.
fn apply_edge_fades(out: &mut [Vec<f32>], sr: f64) {
    let fade = ((sr * 0.003) as usize).clamp(16, 512);
    for c in out {
        let n = c.len();
        let f = fade.min(n);
        for i in 0..f {
            let g = i as f32 / f as f32;
            c[i] *= g;
            c[n - 1 - i] *= g;
        }
    }
}

/// Plans the render blocks (see the module docs).
fn plan_blocks(
    sorted: &[&Note],
    map: &TimeMap,
    sr: f64,
    offset: usize,
    total: usize,
    ch: usize,
    size: BlockSize,
) -> Vec<Block> {
    let one = vec![Block {
        keep_start: 0,
        keep_end: total,
        render_start: 0,
        render_end: total,
        crossfade: 0,
    }];
    let fallback_xf = 64usize.max((sr * 0.020).round() as usize);
    let bs = match size {
        BlockSize::OnePass => return one,
        BlockSize::Auto if total * ch <= 1 << 21 => return one,
        BlockSize::Auto => (1usize << 19) / ch,
        // Half a block must hold one join, else the blocks do not move on.
        BlockSize::Samples(s) => s.max(2 * fallback_xf),
    };
    if total <= 2 * bs {
        return one;
    }
    let reach = 0.035f64.max(1300.0 / sr);
    let off = offset as f64;
    let clampi = |v: f64| v.clamp(0.0, total as f64) as usize;
    let mut busy: Vec<(usize, usize)> = Vec::new();
    for n in sorted {
        if needs_pitch_processing(n) || n.muted || n.gain_db.abs() > 1e-6 {
            busy.push((
                clampi(((n.start - reach) * sr).floor() - off),
                clampi(((n.end + reach) * sr).ceil() - off),
            ));
        }
    }
    for w in map.anchors().windows(2) {
        let ((oa, sa), (ob, sb)) = (w[0], w[1]);
        if ((ob - oa) - (sb - sa)).abs() > 1e-9 {
            busy.push((
                clampi((oa * sr).floor() - off),
                clampi((ob * sr).ceil() - off),
            ));
        }
    }
    busy.sort_unstable();
    let mut quiet: Vec<(usize, usize)> = Vec::new();
    let mut at = 0usize;
    for (a, b) in busy {
        if a > at {
            quiet.push((at, a));
        }
        at = at.max(b);
    }
    if at < total {
        quiet.push((at, total));
    }

    let lead = 8192usize.max((sr * 0.5).round() as usize);
    let mut blocks = Vec::new();
    let mut start = 0usize;
    let mut pending_xf = 0usize;
    while total - start > 2 * bs {
        let ideal = start + bs;
        let lo = start + bs / 2;
        let hi = (total - bs / 2).min(start + 3 * bs);
        let mut best: Option<usize> = None;
        for &(qa, qb) in &quiet {
            let (a, b) = (qa.max(lo), qb.min(hi));
            if a < b {
                let c = ideal.clamp(a, b - 1);
                if best.is_none_or(|x| c.abs_diff(ideal) < x.abs_diff(ideal)) {
                    best = Some(c);
                }
            }
        }
        let (cut, xf) = if let Some(c) = best {
            (c, 0)
        } else {
            let mut cut = ideal;
            let mut widest = 0.0f64;
            for w in sorted.windows(2) {
                let gap = w[1].start - w[0].end;
                let centre =
                    (0.5 * (w[1].start + w[0].end) * sr).round() - off - (fallback_xf / 2) as f64;
                if gap > widest
                    && centre >= lo as f64
                    && centre <= hi.saturating_sub(fallback_xf) as f64
                {
                    widest = gap;
                    cut = centre as usize;
                }
            }
            (cut, fallback_xf)
        };
        blocks.push(Block {
            keep_start: start,
            keep_end: cut,
            render_start: start,
            render_end: cut,
            crossfade: pending_xf,
        });
        pending_xf = xf;
        start = cut;
    }
    blocks.push(Block {
        keep_start: start,
        keep_end: total,
        render_start: start,
        render_end: total,
        crossfade: pending_xf,
    });
    for k in 0..blocks.len() {
        if blocks[k].crossfade > 0 {
            blocks[k].render_start = blocks[k].keep_start.saturating_sub(lead);
        }
        if let Some(next_xf) = blocks.get(k + 1).map(|n| n.crossfade)
            && next_xf > 0
        {
            blocks[k].render_end = total.min(blocks[k].keep_end + next_xf + lead);
        }
    }
    blocks
}

/// Everything one block render needs.
struct BlockCtx<'a> {
    notes: &'a [&'a Note],
    map: &'a TimeMap,
    sr: f64,
    /// Absolute output sample of the block's first rendered sample.
    abs_start: usize,
    count: usize,
    preserve_formants: bool,
    default_lifter: f64,
}

impl BlockCtx<'_> {
    fn render(
        &self,
        source: &[&[f32]],
        shifter: &JointParams,
        joining: bool,
        join: Option<&mut JoinState>,
        cancel: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<Vec<f32>>, RenderError> {
        let (sr, count) = (self.sr, self.count);
        let len = source[0].len();
        let identity = self.map.is_identity();
        let mut pos: Vec<f64> = (0..count)
            .map(|i| {
                let o = (self.abs_start + i) as f64;
                if identity {
                    o
                } else {
                    let p = self.map.source_at(o / sr) * sr;
                    if (p - p.round()).abs() < 1e-6 {
                        p.round()
                    } else {
                        p
                    }
                }
            })
            .collect();
        let min = pos.iter().copied().fold(f64::INFINITY, f64::min);
        let max = pos.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let mut read_start = ((min.floor() - READ_MARGIN).max(0.0) as usize).min(len - 1);
        if joining {
            read_start -= read_start % JOIN_ALIGN;
        }
        let read_end = ((max.ceil() + READ_MARGIN).max(0.0) as usize).clamp(read_start + 1, len);
        let src: Vec<Vec<f64>> = source
            .iter()
            .map(|c| {
                c[read_start..read_end]
                    .iter()
                    .map(|&v| f64::from(sanitise(v)))
                    .collect()
            })
            .collect();
        let rs = read_start as f64;
        for p in &mut pos {
            *p -= rs;
        }

        // Per-sample curves.
        let mut correction = vec![0.0f64; count];
        let mut formant = vec![0.0f64; count];
        let mut gain = vec![1.0f64; count];
        let mut lifter = vec![self.default_lifter; count];
        let mut pitch_active = vec![false; count];
        let mut gain_active = vec![false; count];
        let mut lines: Vec<Option<Option<DriftLine>>> = vec![None; self.notes.len()];
        let mut cursor = 0usize;
        for i in 0..count {
            if i % 4096 == 0 && cancel() {
                return Err(RenderError::Cancelled);
            }
            let rate = if count < 2 {
                1.0
            } else if i + 1 < count {
                pos[i + 1] - pos[i]
            } else {
                pos[i] - pos[i - 1]
            };
            let mut active = (rate - 1.0).abs() > 1e-6;
            let t = (self.abs_start + i) as f64 / sr;
            while cursor < self.notes.len() && self.notes[cursor].end < t {
                cursor += 1;
            }
            if let Some(&n) = self.notes.get(cursor).filter(|n| n.start <= t) {
                let k = cursor;
                if needs_pitch_processing(n) {
                    let line = *lines[k].get_or_insert_with(|| drift_line(&n.curve));
                    let source_time = (pos[i] + rs) / sr;
                    correction[i] = correction_with_line(n, source_time, line);
                    formant[i] = f64::from(n.formant_shift).clamp(-12.0, 12.0);
                    let f0 = if n.original_hz > 20.0 {
                        n.original_hz
                    } else {
                        midi_to_hz(n.original_midi)
                    };
                    lifter[i] = (0.5 * sr / f0.clamp(50.0, 1500.0)).clamp(16.0, 256.0);
                    active |= correction[i].abs() > 0.003 || formant[i].abs() > 0.01;
                }
                gain[i] = if n.muted {
                    0.0
                } else {
                    10f64.powf(f64::from(n.gain_db) / 20.0)
                };
                gain_active[i] = (gain[i] - 1.0).abs() > 1e-7;
            }
            pitch_active[i] = active;
        }
        bridge_short_gaps(
            &mut pitch_active,
            &mut [&mut correction, &mut formant],
            (sr * 0.030).round() as usize,
        );
        self.glide(&mut correction, &mut pitch_active);
        smooth_zero_phase(&mut correction, 1.0 - (-1.0 / (sr * 0.006)).exp());
        smooth_zero_phase(&mut formant, 1.0 - (-1.0 / (sr * 0.010)).exp());
        smooth_zero_phase(&mut gain, 1.0 - (-1.0 / (sr * 0.004)).exp());
        let mask = ramp_inside_active(&pitch_active, sr * 0.010);
        let gain_ramp = ramp_inside_active(&gain_active, sr * 0.004);

        let mut ratios = vec![1.0f64; count];
        let mut warps = vec![1.0f64; count];
        let mut any_warp = false;
        for i in 0..count {
            if mask[i] > 0.0 {
                ratios[i] = 2f64.powf(correction[i] / 12.0).clamp(0.5, 2.0);
                let base = if self.preserve_formants {
                    ratios[i]
                } else {
                    1.0
                };
                warps[i] = (base * 2f64.powf(-formant[i] / 12.0)).clamp(0.25, 4.0);
                any_warp |= (warps[i] - 1.0).abs() > 1e-6;
            }
        }
        let controls = Controls {
            source_positions: &pos,
            ratios: &ratios,
            warps: any_warp.then_some(warps.as_slice()),
            mask: &mask,
            lifters: any_warp.then_some(lifter.as_slice()),
        };
        let mut dest = vec![vec![0.0f64; count]; src.len()];
        joint::render_mapped(&src, &controls, &mut dest, shifter, join, cancel).map_err(|e| {
            if e == JointError::Cancelled {
                RenderError::Cancelled
            } else {
                RenderError::Shifter(e)
            }
        })?;

        Ok(dest
            .iter()
            .map(|d| {
                d.iter()
                    .enumerate()
                    .map(|(i, &v)| {
                        let r = v as f32;
                        if gain_ramp[i] <= 0.0 {
                            sanitise(r)
                        } else {
                            let g = (1.0 + (gain[i] - 1.0) * gain_ramp[i]) as f32;
                            let scaled = r * g;
                            if g > 1.0 {
                                soft_limit(scaled)
                            } else {
                                sanitise(scaled)
                            }
                        }
                    })
                    .collect()
            })
            .collect())
    }

    /// Smoothstep glides between adjacent processed notes with a transition (gap ≤ 30 ms).
    fn glide(&self, correction: &mut [f64], active: &mut [bool]) {
        let count = correction.len();
        if count == 0 {
            return;
        }
        let abs = self.abs_start as f64;
        for w in self.notes.windows(2) {
            let (a, b) = (w[0], w[1]);
            let ms = f64::from(a.transition_out_ms.max(b.transition_in_ms));
            if ms < 1.0
                || !needs_pitch_processing(a)
                || !needs_pitch_processing(b)
                || b.start - a.end > 0.030
            {
                continue;
            }
            let half = (ms * 0.0005)
                .min(0.25 * (a.end - a.start))
                .min(0.25 * (b.end - b.start));
            let boundary = 0.5 * (a.end + b.start);
            let idx =
                |t: f64| ((t * self.sr).round() - abs).clamp(0.0, (count - 1) as f64) as usize;
            let (first, last) = (idx(boundary - half), idx(boundary + half));
            if last < first + 2 || !(active[first] || active[last]) {
                continue;
            }
            let (c0, c1) = (correction[first], correction[last]);
            let span = (last - first) as f64;
            for k in first + 1..last {
                let t = (k - first) as f64 / span;
                correction[k] = c0 + (c1 - c0) * t * t * (3.0 - 2.0 * t);
                active[k] = true;
            }
        }
    }
}

/// Activates inactive runs of at most `max_gap` samples between two active runs and bridges
/// each curve linearly across them.
fn bridge_short_gaps(active: &mut [bool], curves: &mut [&mut Vec<f64>], max_gap: usize) {
    let n = active.len();
    let mut i = 0;
    while i < n {
        if active[i] {
            i += 1;
            continue;
        }
        let gs = i;
        while i < n && !active[i] {
            i += 1;
        }
        let ge = i;
        let gl = ge - gs;
        if gs > 0 && ge < n && gl <= max_gap {
            for k in gs..ge {
                active[k] = true;
                let frac = (k - gs + 1) as f64 / (gl + 1) as f64;
                for c in curves.iter_mut() {
                    let (a, b) = (c[gs - 1], c[ge]);
                    c[k] = a + (b - a) * frac;
                }
            }
        }
    }
}

/// Forward then backward one-pole pass (`state += (x - state) · alpha`).
fn smooth_zero_phase(x: &mut [f64], alpha: f64) {
    let Some(&first) = x.first() else {
        return;
    };
    let mut s = first;
    for v in x.iter_mut() {
        s += (*v - s) * alpha;
        *v = s;
    }
    s = x[x.len() - 1];
    for v in x.iter_mut().rev() {
        s += (*v - s) * alpha;
        *v = s;
    }
}

/// Per-sample `clamp(d / ramp, 0, 1)` where `d` is the distance to the nearest inactive sample
/// (runs touching an edge are unbounded there); inactive samples are 0.
fn ramp_inside_active(active: &[bool], ramp: f64) -> Vec<f64> {
    let n = active.len();
    // Distance to the nearest inactive sample on each side; usize::MAX = none on that side.
    let step = |prev: Option<usize>, on: bool| match (on, prev) {
        (false, _) => 0,
        (true, None | Some(usize::MAX)) => usize::MAX,
        (true, Some(d)) => d + 1,
    };
    let mut left = vec![0usize; n];
    for i in 0..n {
        left[i] = step(i.checked_sub(1).map(|j| left[j]), active[i]);
    }
    let mut out = vec![0.0; n];
    let mut next: Option<usize> = None;
    for i in (0..n).rev() {
        let right = step(next, active[i]);
        next = Some(right);
        let d = left[i].min(right);
        out[i] = if d == usize::MAX {
            1.0
        } else {
            (d as f64 / ramp.max(1e-12)).clamp(0.0, 1.0)
        };
    }
    out
}

/// NaN/infinity → 0, clamp to ±4.
fn sanitise(x: f32) -> f32 {
    if x.is_finite() {
        x.clamp(-4.0, 4.0)
    } else {
        0.0
    }
}

/// Sanitise, then above 0.98 bend into `0.98 + tanh(over) · 0.02`.
fn soft_limit(x: f32) -> f32 {
    let x = sanitise(x);
    let a = x.abs();
    if a <= 0.98 {
        x
    } else {
        x.signum() * (0.98 + (a - 0.98).tanh() * 0.02)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pitchlab::notes::segment;
    use core::f64::consts::PI;

    const SR: f64 = 44_100.0;

    fn never() -> bool {
        false
    }

    /// Note over `[start, end)` at a flat `midi`, with a 10 ms detected curve.
    fn flat_note(start: f64, end: f64, midi: f64) -> Note {
        let n = ((end - start) / 0.01).round() as usize;
        let curve: Vec<CurvePoint> = (0..n)
            .map(|i| CurvePoint {
                time: start + i as f64 * 0.01,
                midi,
                hz: midi_to_hz(midi),
                confidence: 0.95,
            })
            .collect();
        let mut note = segment(&curve, 0.01, 0.0).remove(0);
        note.end = end;
        note.source_end = end;
        note
    }

    /// Sine with 5 ms linear edges over `[from, to)`, amplitude 0.5.
    fn add_sine(x: &mut [f32], hz: f64, from: f64, to: f64) {
        let edge = 0.005;
        for (i, v) in x.iter_mut().enumerate() {
            let t = i as f64 / SR;
            if t < from || t >= to {
                continue;
            }
            let g = ((t - from) / edge).min((to - t) / edge).min(1.0);
            *v += (0.5 * g * (2.0 * PI * hz * t).sin()) as f32;
        }
    }

    /// Frequency by interpolated upward zero crossings over `[from, to)` seconds.
    fn frequency(x: &[f32], from: f64, to: f64) -> f64 {
        let (a, b) = ((from * SR) as usize, (to * SR) as usize);
        let mut crossings = Vec::new();
        for i in a..b - 1 {
            if x[i] <= 0.0 && x[i + 1] > 0.0 {
                crossings.push(i as f64 + f64::from(x[i] / (x[i] - x[i + 1])));
            }
        }
        let n = crossings.len();
        (n - 1) as f64 / (crossings[n - 1] - crossings[0]) * SR
    }

    fn rms(x: &[f32], from: f64, to: f64) -> f64 {
        let s = &x[(from * SR) as usize..(to * SR) as usize];
        (s.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>() / s.len() as f64).sqrt()
    }

    fn run(notes: &[Note], x: &[f32], options: &RenderOptions) -> Vec<f32> {
        let duration = x.len() as f64 / SR;
        render_corrected(
            notes,
            duration,
            &[x],
            SR,
            Region::default(),
            options,
            &|_| {},
            &never,
        )
        .unwrap()
        .remove(0)
    }

    fn two_note_source() -> (Vec<Note>, Vec<f32>) {
        let mut x = vec![0.0f32; (2.0 * SR) as usize];
        add_sine(&mut x, 220.0, 0.5, 1.0);
        add_sine(&mut x, midi_to_hz(59.0), 1.0, 1.5);
        (
            vec![flat_note(0.5, 1.0, 57.0), flat_note(1.0, 1.5, 59.0)],
            x,
        )
    }

    #[test]
    fn time_map_follows_edits() {
        // Legato reconcile: n1 starts at 0.7 out / 0.8 source, n0 ends there too.
        let mut a = flat_note(0.4, 0.8, 57.0);
        let mut b = flat_note(0.8, 1.2, 59.0);
        a.end = 0.7;
        b.start = 0.7;
        let map = TimeMap::build(&[a, b], 2.0);
        assert!((map.source_at(0.7) - 0.8).abs() < 1e-9);
        assert!((map.source_at(0.2) - 0.2).abs() < 1e-9);
        assert!(!map.is_identity());

        // Stretch 1.5: source 0.5..1.0 plays over 0.5..1.25.
        let mut n = flat_note(0.5, 1.0, 57.0);
        n.end = 1.25;
        let map = TimeMap::build(&[n], 3.0);
        assert!((map.source_at(0.875) - 0.75).abs() < 1e-9);
        assert!((map.source_at(1.25) - 1.0).abs() < 1e-9);
        // The end is pinned back onto the identity at the document duration.
        assert!((map.source_at(2.9) - (1.0 + 2.0 * 1.65 / 1.75)).abs() < 1e-9);
        assert!((map.source_at(3.5) - 3.5).abs() < 1e-9);
        assert!(TimeMap::build(&[flat_note(0.5, 1.0, 57.0)], 3.0).is_identity());
        assert_eq!(TimeMap::default().source_at(1.5), 1.5);
    }

    #[test]
    fn correction_follows_strength_drift_and_vibrato() {
        let mut n = flat_note(0.2, 0.6, 60.3);
        n.target_midi = 60.0;
        n.correction_strength = 0.5;
        assert!((correction_at(&n, 0.4) + 0.15).abs() < 1e-9);
        n.snap_strength = 1.0;
        assert!((correction_at(&n, 0.4) + 0.3).abs() < 1e-9);
        n.locked = true;
        assert_eq!(correction_at(&n, 0.4), 0.0);
        n.locked = false;
        n.corrected_curve = vec![CurvePoint {
            time: 0.0,
            midi: 61.0,
            hz: 0.0,
            confidence: 1.0,
        }];
        assert!((correction_at(&n, 0.4) - 0.7).abs() < 1e-9);

        // Vibrato 0.5 halves the wobble (strength 0, drift neutral).
        let curve: Vec<CurvePoint> = (0..100)
            .map(|i| {
                let t = i as f64 * 0.01;
                CurvePoint {
                    time: t,
                    midi: 57.0 + 0.5 * (2.0 * PI * 5.5 * t).sin(),
                    hz: 0.0,
                    confidence: 0.9,
                }
            })
            .collect();
        let mut v = Note {
            original_midi: 57.0,
            target_midi: 57.0,
            curve: curve.clone(),
            vibrato_amount: 0.5,
            ..Note::default()
        };
        let (mut orig, mut corr) = (0.0f64, 0.0f64);
        for p in &curve {
            orig = orig.max((p.midi - 57.0).abs());
            corr = corr.max((p.midi + correction_at(&v, p.time) - 57.0).abs());
        }
        assert!((corr / orig - 0.5).abs() < 0.08, "{}", corr / orig);
        v.vibrato_amount = 0.0;
        assert!(correction_at(&v, 0.33).abs() < 1e-12);
    }

    #[test]
    fn neutral_render_is_transparent() {
        let (notes, x) = two_note_source();
        let y = run(&notes, &x, &RenderOptions::default());
        let worst = (512..x.len() - 512)
            .map(|i| (y[i] - x[i]).abs())
            .fold(0.0f32, f32::max);
        assert!(worst < 2e-6, "{worst}");
    }

    #[test]
    fn retune_moves_pitch_and_leaves_the_neighbour() {
        let (mut notes, x) = two_note_source();
        notes[0].target_midi = 60.0;
        notes[0].correction_strength = 1.0;
        let y = run(&notes, &x, &RenderOptions::default());
        let f = frequency(&y, 0.6, 0.9);
        assert!((f / midi_to_hz(60.0) - 1.0).abs() < 0.01, "{f}");
        let worst = ((SR as usize) + 1..x.len() - 512)
            .map(|i| (y[i] - x[i]).abs())
            .fold(0.0f32, f32::max);
        assert!(worst < 2e-6, "{worst}");
    }

    #[test]
    fn octave_up_without_formant_preservation() {
        let mut x = vec![0.0f32; (2.0 * SR) as usize];
        add_sine(&mut x, 220.0, 0.5, 1.5);
        let mut n = flat_note(0.5, 1.5, 57.0);
        n.target_midi = 69.0;
        n.correction_strength = 1.0;
        let y = run(&[n.clone()], &x, &RenderOptions::default());
        let f = frequency(&y, 0.7, 1.3);
        assert!((f - 440.0).abs() < 4.4, "{f}");

        n.target_midi = 54.0;
        let options = RenderOptions {
            preserve_formants: true,
            ..RenderOptions::default()
        };
        let y = run(&[n], &x, &options);
        let f = frequency(&y, 0.7, 1.3);
        assert!((f / midi_to_hz(54.0) - 1.0).abs() < 0.01, "{f}");
        assert!(rms(&y, 0.7, 1.3) > 0.2);
    }

    #[test]
    fn stretched_note_keeps_pitch_and_moves_the_rest() {
        let mut x = vec![0.0f32; (3.0 * SR) as usize];
        add_sine(&mut x, 220.0, 0.5, 1.0);
        add_sine(&mut x, 330.0, 1.3, 1.5);
        let mut a = flat_note(0.5, 1.0, 57.0);
        let b = flat_note(1.3, 1.5, 64.0);
        a.end = 1.25;
        let y = run(&[a, b], &x, &RenderOptions::default());
        let f = frequency(&y, 0.6, 1.15);
        assert!((f - 220.0).abs() < 2.5, "{f}");
        assert!(rms(&y, 0.6, 1.2) > 0.25);
        assert!(rms(&y, 1.33, 1.47) > 0.25);
        let f = frequency(&y, 1.33, 1.47);
        assert!((f - 330.0).abs() < 3.5, "{f}");
        assert!(rms(&y, 1.6, 2.9) < 0.01);
    }

    #[test]
    fn mute_and_gain_apply_after_the_shifter() {
        let (mut notes, x) = two_note_source();
        notes[0].muted = true;
        notes[1].gain_db = -6.0;
        let y = run(&notes, &x, &RenderOptions::default());
        assert!(rms(&y, 0.55, 0.95) < 1e-4);
        let ratio = rms(&y, 1.1, 1.4) / rms(&x, 1.1, 1.4);
        assert!((ratio - 10f64.powf(-6.0 / 20.0)).abs() < 0.01, "{ratio}");
    }

    #[test]
    fn blocks_join_without_gaps() {
        // One long corrected note: no quiet span, so blocks are joined and crossfaded.
        let mut x = vec![0.0f32; (4.0 * SR) as usize];
        add_sine(&mut x, 220.0, 0.1, 3.9);
        let mut n = flat_note(0.1, 3.9, 57.0);
        n.target_midi = 59.0;
        n.correction_strength = 1.0;
        let options = RenderOptions {
            block_size: BlockSize::Samples(40_000),
            ..RenderOptions::default()
        };
        let blocks = plan_blocks(
            &[&n],
            &TimeMap::default(),
            SR,
            0,
            x.len(),
            1,
            options.block_size,
        );
        assert!(blocks.len() >= 3);
        assert!(blocks[1].crossfade > 0);
        let y = run(&[n], &x, &options);
        let target = midi_to_hz(59.0);
        let mut t = 0.3;
        while t < 3.6 {
            let f = frequency(&y, t, t + 0.1);
            assert!((f / target - 1.0).abs() < 0.01, "{t}: {f}");
            assert!(rms(&y, t, t + 0.1) > 0.28, "{t}");
            t += 0.1;
        }
    }

    #[test]
    fn quiet_cuts_need_no_crossfade() {
        let notes = [flat_note(0.5, 1.0, 57.0), flat_note(3.0, 3.5, 57.0)];
        let refs: Vec<&Note> = notes.iter().collect();
        let blocks = plan_blocks(
            &refs,
            &TimeMap::default(),
            SR,
            0,
            (4.0 * SR) as usize,
            1,
            BlockSize::Samples(50_000),
        );
        assert!(blocks.iter().all(|b| b.crossfade == 0));
        assert_eq!(blocks.first().unwrap().keep_start, 0);
        assert_eq!(blocks.last().unwrap().keep_end, (4.0 * SR) as usize);
        for w in blocks.windows(2) {
            assert_eq!(w[0].keep_end, w[1].keep_start);
        }
    }

    #[test]
    fn curve_helpers() {
        let mut active = vec![true, true, false, false, true, false, true, false];
        let mut c = vec![0.0, 1.0, 9.0, 9.0, 4.0, 9.0, 6.0, 9.0];
        bridge_short_gaps(&mut active, &mut [&mut c], 2);
        assert_eq!(
            active,
            vec![true; 7].into_iter().chain([false]).collect::<Vec<_>>()
        );
        assert!(
            (c[2] - 2.0).abs() < 1e-12 && (c[3] - 3.0).abs() < 1e-12 && (c[5] - 5.0).abs() < 1e-12
        );

        let m = ramp_inside_active(&[false, true, true, true, true, false, true, true], 2.0);
        assert_eq!(m, vec![0.0, 0.5, 1.0, 1.0, 0.5, 0.0, 0.5, 1.0]);

        let mut s = vec![1.0; 50];
        smooth_zero_phase(&mut s, 0.3);
        assert!(s.iter().all(|&v| (v - 1.0).abs() < 1e-12));

        assert_eq!(sanitise(f32::NAN), 0.0);
        assert_eq!(sanitise(9.0), 4.0);
        assert_eq!(soft_limit(0.5), 0.5);
        assert!(soft_limit(1.5) < 1.0 && soft_limit(1.5) > 0.98);
        assert!(soft_limit(-1.5) > -1.0);
    }

    #[test]
    fn errors() {
        let x = vec![0.0f32; 100];
        let r = |notes: &[Note], src: &[&[f32]]| {
            render_corrected(
                notes,
                0.0,
                src,
                SR,
                Region::default(),
                &RenderOptions::default(),
                &|_| {},
                &never,
            )
        };
        let n = [flat_note(0.0, 0.05, 57.0)];
        assert_eq!(r(&[], &[&x]), Err(RenderError::MissingAnalysis));
        assert_eq!(r(&n, &[]), Err(RenderError::InvalidChannels));
        assert_eq!(r(&n, &[&x[..10], &x]), Err(RenderError::InvalidChannels));
        assert_eq!(r(&n, &[&[]]), Err(RenderError::EmptySource));
        let cancelled = render_corrected(
            &n,
            0.0,
            &[&x],
            SR,
            Region::default(),
            &RenderOptions::default(),
            &|_| {},
            &|| true,
        );
        assert_eq!(cancelled, Err(RenderError::Cancelled));
    }

    #[test]
    fn region_selects_output_samples() {
        let (notes, x) = two_note_source();
        let region = Region {
            offset_seconds: 0.5,
            length_seconds: Some(0.25),
        };
        let y = render_corrected(
            &notes,
            2.0,
            &[&x],
            SR,
            region,
            &RenderOptions::default(),
            &|_| {},
            &never,
        )
        .unwrap();
        assert_eq!(y[0].len(), (0.25 * SR) as usize);
        let o = (0.5 * SR) as usize;
        assert!((600..y[0].len() - 600).all(|i| (y[0][i] - x[o + i]).abs() < 2e-6));
    }

    #[test]
    fn a_tiny_block_size_still_cuts_blocks_that_move_on() {
        let total = (0.2 * SR) as usize;
        let plan = |notes: &[&Note], size: usize| {
            plan_blocks(
                notes,
                &TimeMap::default(),
                SR,
                0,
                total,
                1,
                BlockSize::Samples(size),
            )
        };
        // The last sample before a changed note is the only quiet place: a half block of 0
        // samples would cut there again and again.
        let mut n = flat_note(0.035 + 1.5 / SR, 0.15, 57.0);
        n.gain_db = -3.0;
        for size in [0, 1, 2, 3, 100] {
            for notes in [&[][..], &[&n][..]] {
                let blocks = plan(notes, size);
                assert!(blocks.len() <= 20, "{size}: {} blocks", blocks.len());
                assert!(blocks.iter().all(|b| b.keep_end > b.keep_start), "{size}");
                assert_eq!(blocks.first().unwrap().keep_start, 0);
                assert_eq!(blocks.last().unwrap().keep_end, total);
            }
        }
    }
}
