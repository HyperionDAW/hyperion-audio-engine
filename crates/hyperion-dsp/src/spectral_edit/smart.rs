//! Smart selection: a log-frequency level grid, the magic wand (grows a region of similar
//! level from a clicked point), harmonic selection (follows a pitch and selects its
//! harmonics) and find-similar (finds stretches where the same bands rise above the
//! background in the same pattern as in the selection).
//!
//! The wand and harmonic tools return [`Selection`]s of kind Shape whose raster uses the
//! same cell-centre mapping as [`MaskRaster::sample`].

use std::sync::Arc;

use super::document::DocumentSnapshot;
use super::noise::analyse_frames;
use super::ops::default_stft_for;
use super::selection::{MaskRaster, Selection};
use super::stft::{EditWindow, OfflineStft, StftLayout};
use super::{Job, SpectralError, gain_to_db, smooth_step};
use crate::spectral::Complex32;

/// Rows of the level grid the wand works on.
pub const GRID_ROWS: usize = 320;
/// Lowest frequency of the level grid, in Hz.
pub const GRID_LOW_HZ: f64 = 20.0;
/// Level of an empty grid cell, in dB.
pub const GRID_FLOOR_DB: f32 = -160.0;
/// Wand tolerance the editor starts with, in dB below the seed.
pub const WAND_DEFAULT_TOLERANCE_DB: f32 = 18.0;
/// Seconds the wand looks either side of the click.
pub const WAND_DEFAULT_SEARCH_SECONDS: f64 = 1.0;
/// Harmonics the harmonic tool selects by default.
pub const HARMONICS_DEFAULT_COUNT: u32 = 8;
/// Width of each selected harmonic by default, in semitones either side. A harmonic is
/// never narrower than its trace on the editor's grid.
pub const HARMONICS_DEFAULT_WIDTH_SEMITONES: f64 = 0.5;
/// Find-similar sensitivity by default (0..=10).
pub const SIMILAR_DEFAULT_SENSITIVITY: f32 = 5.0;
/// Shape name of a wand selection.
pub const WAND_SHAPE: &str = "Magic Wand";
/// Shape name of a harmonic selection.
pub const HARMONICS_SHAPE: &str = "Harmonics";
/// Rows of a harmonic selection's raster.
const HARMONIC_ROWS: usize = 640;
/// Step between the pitches the harmonic tool tries, in cents.
const PITCH_STEP_CENTS: f64 = 10.0;
/// Pitch steps the harmonic tool may move from one frame to the next.
const PITCH_REACH: usize = 6;
/// What a pitch step costs, as a share of a frame's best harmonic sum.
const PITCH_STEP_COST: f32 = 0.03;
/// Half width of a steady partial's trace, in bins of the editor's default grid.
const PARTIAL_HALF_BINS: f64 = 1.7;
/// Seconds of pitch movement that widen a partial's trace.
const PARTIAL_SMEAR_SECONDS: f64 = 0.02;
/// Bands of the find-similar feature.
const SIMILAR_BANDS: usize = 32;
/// How far a cell has to rise above the background to belong to a sound, in dB.
const SIMILAR_MARGIN_DB: f32 = 4.0;
/// Length of the running median that gives the background, in seconds.
const SIMILAR_REST_SECONDS: f64 = 0.05;
/// Weight of what a stretch holds in cells where the selection is quiet: other sounds may
/// play at the same time.
const SIMILAR_OTHER_WEIGHT: f32 = 0.3;
/// Most frames compared per position; a longer selection is compared on a coarser grid.
const SIMILAR_MAX_FRAMES: usize = 96;

/// Levels in dB on a grid of STFT frames × log-spaced frequency rows.
#[derive(Debug, Clone, PartialEq)]
pub struct LogGrid {
    /// Columns (one per STFT frame).
    pub cols: usize,
    /// Rows.
    pub rows: usize,
    /// Left edge of the first column, in seconds.
    pub t0: f64,
    /// Seconds per column.
    pub col_seconds: f64,
    /// `log2(Hz)` of the bottom edge of row 0.
    pub low_log2: f64,
    /// `log2(Hz)` of the top edge of the last row.
    pub high_log2: f64,
    /// Levels, column-major (`col * rows + row`).
    pub db: Vec<f32>,
}

impl LogGrid {
    /// Level at a cell.
    pub fn at(&self, col: usize, row: usize) -> f32 {
        self.db
            .get(col * self.rows + row)
            .copied()
            .unwrap_or(GRID_FLOOR_DB)
    }

    fn row_log2_span(&self) -> f64 {
        (self.high_log2 - self.low_log2) / self.rows as f64
    }

    /// Centre frequency of `row`.
    pub fn row_hz(&self, row: usize) -> f64 {
        (self.low_log2 + (row as f64 + 0.5) * self.row_log2_span()).exp2()
    }

    /// Centre time of `col`.
    pub fn col_time(&self, col: usize) -> f64 {
        self.t0 + (col as f64 + 0.5) * self.col_seconds
    }

    fn col_of(&self, t: f64) -> usize {
        (((t - self.t0) / self.col_seconds).floor().max(0.0) as usize).min(self.cols - 1)
    }

    fn row_of(&self, hz: f64) -> usize {
        let pos = (hz.max(1.0).log2() - self.low_log2) / self.row_log2_span();
        (pos.floor().max(0.0) as usize).min(self.rows - 1)
    }
}

/// The level grid of `t0..t1` (seconds) of `snapshot`: overlap-8 Hann frames of the editor's
/// default size, `rows` log-spaced rows from 20 Hz to Nyquist (a row takes its loudest bin,
/// or interpolates when narrower than a bin), the loudest channel per bin when `channel` is
/// `None`. Levels are 0 dB for a full-scale sine.
///
/// # Errors
/// Cancellation and STFT errors.
pub fn compute_log_grid(
    snapshot: &DocumentSnapshot,
    channel: Option<usize>,
    t0: f64,
    t1: f64,
    rows: usize,
    job: &Job<'_>,
) -> Result<LogGrid, SpectralError> {
    let sr = snapshot.sample_rate;
    let base = default_stft_for(sr, 0);
    let layout = StftLayout::for_resolution(base.order(), 8, EditWindow::Hann);
    let len = snapshot.len();
    let total = layout.num_frames(len).max(1);
    let first = layout
        .frame_for_sample(t0.max(0.0) * sr)
        .clamp(0, total as i64 - 1) as usize;
    let last = (layout.frame_for_sample(t1.max(0.0) * sr) + 1).clamp(first as i64 + 1, total as i64)
        as usize;
    let cols = last - first;
    let rows = rows.max(1);
    let hop = layout.hop() as f64;
    let centre = |f: usize| (layout.frame_start(f) as f64 + layout.size() as f64 * 0.5) / sr;
    let low_log2 = GRID_LOW_HZ.log2();
    let high_log2 = (sr * 0.5).log2();
    let mut grid = LogGrid {
        cols,
        rows,
        t0: centre(first) - 0.5 * hop / sr,
        col_seconds: hop / sr,
        low_log2,
        high_log2,
        db: vec![GRID_FLOOR_DB; cols * rows],
    };
    let channels: Vec<usize> = match channel {
        Some(c) if c < snapshot.channels() => vec![c],
        _ => (0..snapshot.channels()).collect(),
    };
    let bins = layout.bins();
    let bin_of = |hz: f64| hz * layout.size() as f64 / sr;
    let span = grid.row_log2_span();
    // Bin ranges (or an interpolation point) per row.
    let row_bins: Vec<(usize, usize, f64)> = (0..rows)
        .map(|r| {
            let lo = bin_of((low_log2 + r as f64 * span).exp2());
            let hi = bin_of((low_log2 + (r + 1) as f64 * span).exp2());
            let centre = bin_of((low_log2 + (r as f64 + 0.5) * span).exp2());
            (
                lo.ceil() as usize,
                (hi.floor() as usize).min(bins - 1),
                centre,
            )
        })
        .collect();
    let mut stft = OfflineStft::new(layout)?;
    let mut spec = vec![Complex32::default(); bins];
    let mut mag = vec![0.0f32; bins];
    let scale = 4.0 / layout.size() as f32;
    for c in 0..cols {
        if c % 64 == 0 {
            job.check()?;
        }
        mag.fill(0.0);
        for &ch in &channels {
            stft.forward(
                &snapshot.audio[ch],
                layout.frame_start(first + c),
                &mut spec,
            );
            for (m, v) in mag.iter_mut().zip(&spec) {
                *m = m.max(v.norm() * scale);
            }
        }
        for (r, &(lo, hi, centre)) in row_bins.iter().enumerate() {
            let level = if lo <= hi {
                mag[lo..=hi].iter().fold(0.0f32, |a, b| a.max(*b))
            } else {
                let i = (centre.floor().max(0.0) as usize).min(bins - 1);
                let j = (i + 1).min(bins - 1);
                let frac = (centre - i as f64).clamp(0.0, 1.0) as f32;
                mag[i] + (mag[j] - mag[i]) * frac
            };
            grid.db[c * rows + r] = gain_to_db(level, GRID_FLOOR_DB);
        }
    }
    Ok(grid)
}

/// Selects the connected area around a clicked point whose level stays within
/// `tolerance_db` of its loudest nearby cell (the seed: the strongest cell within two
/// columns and three rows of the click). The area grows through edge neighbours over a grid
/// spanning `search_seconds` either side of the click, up to a third of the grid; the
/// result is padded, widened by one cell and softened. `None` without audio.
///
/// # Errors
/// Cancellation and STFT errors.
pub fn magic_wand(
    snapshot: &DocumentSnapshot,
    channel: Option<usize>,
    click_seconds: f64,
    click_hz: f64,
    tolerance_db: f32,
    search_seconds: f64,
    job: &Job<'_>,
) -> Result<Option<Selection>, SpectralError> {
    if snapshot.is_empty() {
        return Ok(None);
    }
    let duration = snapshot.len() as f64 / snapshot.sample_rate;
    let t0 = (click_seconds - search_seconds).clamp(0.0, duration);
    let t1 = (click_seconds + search_seconds).clamp(0.0, duration);
    let g = compute_log_grid(snapshot, channel, t0, t1, GRID_ROWS, job)?;
    let (cc, cr) = (g.col_of(click_seconds), g.row_of(click_hz));
    let mut seed = (cc, cr);
    for c in cc.saturating_sub(2)..=(cc + 2).min(g.cols - 1) {
        for r in cr.saturating_sub(3)..=(cr + 3).min(g.rows - 1) {
            if g.at(c, r) > g.at(seed.0, seed.1) {
                seed = (c, r);
            }
        }
    }
    let floor = g.at(seed.0, seed.1) - tolerance_db;
    let limit = (g.cols * g.rows / 3).max(1);
    let mut filled = vec![false; g.cols * g.rows];
    let mut stack = vec![seed];
    let (mut min_c, mut max_c, mut min_r, mut max_r) = (seed.0, seed.0, seed.1, seed.1);
    let mut count = 0usize;
    while let Some((c, r)) = stack.pop() {
        let i = c * g.rows + r;
        if filled[i] || g.at(c, r) < floor {
            continue;
        }
        filled[i] = true;
        count += 1;
        if count >= limit {
            break;
        }
        (min_c, max_c, min_r, max_r) = (min_c.min(c), max_c.max(c), min_r.min(r), max_r.max(r));
        if c > 0 {
            stack.push((c - 1, r));
        }
        if c + 1 < g.cols {
            stack.push((c + 1, r));
        }
        if r > 0 {
            stack.push((c, r - 1));
        }
        if r + 1 < g.rows {
            stack.push((c, r + 1));
        }
    }
    let (min_c, max_c) = (min_c.saturating_sub(1), (max_c + 1).min(g.cols - 1));
    let (min_r, max_r) = (min_r.saturating_sub(2), (max_r + 2).min(g.rows - 1));
    let (w, h) = (max_c - min_c + 1, max_r - min_r + 1);
    let span = g.row_log2_span();
    let mut raster = MaskRaster::new(
        w,
        h,
        g.col_time(min_c),
        g.col_time(max_c),
        g.low_log2 + (min_r as f64 + 0.5) * span,
        g.low_log2 + (max_r as f64 + 0.5) * span,
    );
    // Widen by one cell (3 × 3 maximum), then soften.
    for x in 0..w {
        for y in 0..h {
            let near = (x.saturating_sub(1)..=(x + 1).min(w - 1)).any(|xx| {
                (y.saturating_sub(1)..=(y + 1).min(h - 1))
                    .any(|yy| filled[(min_c + xx) * g.rows + min_r + yy])
            });
            raster.set(x, y, if near { 1.0 } else { 0.0 });
        }
    }
    raster.blur(1, 1);
    let mut sel = Selection::shape(
        g.t0 + min_c as f64 * g.col_seconds,
        g.t0 + (max_c + 1) as f64 * g.col_seconds,
        Arc::new(raster),
        WAND_SHAPE,
    );
    sel.f0 = (g.low_log2 + min_r as f64 * span).exp2();
    sel.f1 = (g.low_log2 + (max_r + 1) as f64 * span).exp2();
    Ok(Some(sel))
}

/// Harmonic sum of every candidate pitch (in bins): the first `partials` harmonics of a
/// square-root spectrum, read between bins and weighted `1/√h`.
fn harmonic_scores(root: &[f32], candidates: &[f64], partials: u32, out: &mut Vec<f32>) {
    for &bin in candidates {
        let mut score = 0.0f32;
        for h in 1..=partials {
            let pos = bin * f64::from(h);
            let k = pos.floor() as usize;
            if k + 1 >= root.len() {
                break;
            }
            let frac = (pos - k as f64) as f32;
            score += (root[k] + (root[k + 1] - root[k]) * frac) / (h as f32).sqrt();
        }
        out.push(score);
    }
}

/// The most likely pitch line through `scores` (`[frame * candidates + candidate]`): every
/// frame counts the same, a step to a neighbouring candidate costs [`PITCH_STEP_COST`].
/// Returns a candidate position per frame, refined between candidates.
fn pitch_path(scores: &[f32], candidates: usize) -> Vec<f64> {
    let frames = scores.len() / candidates;
    let mut total = vec![0.0f64; candidates];
    let mut next = vec![0.0f64; candidates];
    let mut from = vec![0u32; frames * candidates];
    for (f, row) in scores.chunks_exact(candidates).enumerate() {
        let loudest = row.iter().fold(1e-12f32, |a, b| a.max(*b));
        for j in 0..candidates {
            let mut best = (f64::MIN, j);
            for i in j.saturating_sub(PITCH_REACH)..(j + PITCH_REACH + 1).min(candidates) {
                let v = total[i] - f64::from(PITCH_STEP_COST) * i.abs_diff(j) as f64;
                if v > best.0 {
                    best = (v, i);
                }
            }
            next[j] = best.0 + f64::from(row[j] / loudest);
            from[f * candidates + j] = best.1 as u32;
        }
        std::mem::swap(&mut total, &mut next);
    }
    let mut at = (0..candidates).fold(0, |a, b| if total[b] > total[a] { b } else { a });
    let mut path = vec![0.0f64; frames];
    for f in (0..frames).rev() {
        let row = &scores[f * candidates..(f + 1) * candidates];
        let mut offset = 0.0f32;
        if at > 0 && at + 1 < candidates {
            let bend = row[at - 1] - 2.0 * row[at] + row[at + 1];
            if bend < -1e-12 {
                offset = (0.5 * (row[at - 1] - row[at + 1]) / bend).clamp(-0.5, 0.5);
            }
        }
        path[f] = at as f64 + f64::from(offset);
        at = from[f * candidates + at] as usize;
    }
    path
}

/// Selects `harmonics` harmonics of a pitch inside `t0..t1`. The pitch is the line through
/// `f0_lo..f0_hi` with the best harmonic sums (first eight harmonics, weighted `1/√h`) that
/// does not jump. Each harmonic is selected `width_semitones` either side with soft edges,
/// but never narrower than the trace a partial leaves on the editor's grid, which is wider
/// while the pitch moves, and never so wide that it meets the next harmonic. `None` when
/// the range holds no frame or the search range is empty.
///
/// # Errors
/// Cancellation and STFT errors.
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors the tool's inputs one to one"
)]
pub fn harmonic_select(
    snapshot: &DocumentSnapshot,
    channel: Option<usize>,
    t0: f64,
    t1: f64,
    f0_lo: f64,
    f0_hi: f64,
    harmonics: u32,
    width_semitones: f64,
    job: &Job<'_>,
) -> Result<Option<Selection>, SpectralError> {
    if f0_hi <= f0_lo || snapshot.is_empty() {
        return Ok(None);
    }
    let sr = snapshot.sample_rate;
    // Low pitches need the longer window to tell their partials apart.
    let base = default_stft_for(sr, i32::from(f0_lo < 90.0));
    let layout = StftLayout::for_resolution(base.order(), 8, EditWindow::Hann);
    let size = layout.size() as f64;
    let (pitch_lo, pitch_hi) = (f0_lo.max(sr / size), f0_hi.min(sr * 0.5));
    if pitch_hi <= pitch_lo {
        return Ok(None);
    }
    let total = layout.num_frames(snapshot.len()) as i64;
    let first = layout.frame_for_sample(t0 * sr).clamp(0, total - 1);
    let last = layout.frame_for_sample(t1 * sr).clamp(0, total - 1);
    if last < first {
        return Ok(None);
    }
    let (first, last) = (first as usize, last as usize);
    let frames = last - first + 1;
    let bins = layout.bins();
    let channels: Vec<usize> = match channel {
        Some(c) if c < snapshot.channels() => vec![c],
        _ => (0..snapshot.channels()).collect(),
    };
    let octaves = (pitch_hi / pitch_lo).log2();
    let steps = (octaves * 1200.0 / PITCH_STEP_CENTS).ceil().max(1.0);
    let hz_at = |position: f64| pitch_lo * (octaves * position / steps).exp2();
    let candidates: Vec<f64> = (0..=steps as usize)
        .map(|i| hz_at(i as f64) * size / sr)
        .collect();
    let scored = harmonics.clamp(1, 8);
    let mut stft = OfflineStft::new(layout)?;
    let mut spec = vec![Complex32::default(); bins];
    let mut mag = vec![0.0f32; bins];
    let mut scores = Vec::with_capacity(frames * candidates.len());
    for f in first..=last {
        if (f - first) % 64 == 0 {
            job.check()?;
        }
        mag.fill(0.0);
        for &ch in &channels {
            stft.forward(&snapshot.audio[ch], layout.frame_start(f), &mut spec);
            for (m, v) in mag.iter_mut().zip(&spec) {
                *m += v.norm();
            }
        }
        // The square root keeps one loud partial of another sound from deciding the pitch.
        mag.iter_mut().for_each(|m| *m = m.sqrt());
        harmonic_scores(&mag, &candidates, scored, &mut scores);
    }
    job.check()?;
    let pitch: Vec<f64> = pitch_path(&scores, candidates.len())
        .into_iter()
        .map(hz_at)
        .collect();
    let centre = |f: usize| (layout.frame_start(f) as f64 + size * 0.5) / sr;
    let (c0, mut c1) = (centre(first), centre(last));
    if c1 <= c0 {
        c1 = c0 + layout.hop() as f64 / sr;
    }
    let low_log2 = (f0_lo * 0.8).max(10.0).log2();
    let high_log2 = (sr * 0.5).log2();
    let mut raster = MaskRaster::new(frames, HARMONIC_ROWS, c0, c1, low_log2, high_log2);
    let row_step = (high_log2 - low_log2) / (HARMONIC_ROWS - 1) as f64;
    let row_of = |hz: f64| (hz.max(1.0).log2() - low_log2) / row_step;
    let wide = (width_semitones.max(1e-3) / 12.0).exp2() - 1.0;
    let grid_bin = sr / default_stft_for(sr, 0).size() as f64;
    let hop_seconds = layout.hop() as f64 / sr;
    for (x, &f0) in pitch.iter().enumerate() {
        let (a, b) = (x.saturating_sub(1), (x + 1).min(frames - 1));
        // Hz per second; a selection of one frame has no movement.
        let slope = (pitch[b] - pitch[a]).abs() / ((b - a).max(1) as f64 * hop_seconds);
        for h in 1..=harmonics.max(1) {
            let hz = f0 * f64::from(h);
            if hz >= sr * 0.5 {
                break;
            }
            // The edge falls to one half at 0.556 of its reach, hence the 1.8.
            let trace =
                1.8 * (PARTIAL_HALF_BINS * grid_bin + PARTIAL_SMEAR_SECONDS * slope * f64::from(h));
            let least = (hz * wide).hypot(trace).min(0.45 * f0);
            let half = (hz * wide).max(least);
            let from = row_of(hz - half / 0.9).ceil().max(0.0) as usize;
            let to = row_of(hz + half / 0.9).floor().max(0.0) as usize;
            for y in from..=to.min(HARMONIC_ROWS - 1) {
                let d = ((low_log2 + y as f64 * row_step).exp2() - hz).abs();
                let v = 1.0 - smooth_step((d / half * 0.9) as f32);
                raster.set(x, y, raster.at(x, y).max(v));
            }
        }
    }
    raster.blur(1, 0);
    let mut sel = Selection::shape(c0, c1, Arc::new(raster), HARMONICS_SHAPE);
    sel.f0 = low_log2.exp2();
    sel.f1 = sr * 0.5;
    Ok(Some(sel))
}

/// A stretch that sounds like the selection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SimilarMatch {
    /// Start, in seconds.
    pub t0: f64,
    /// End, in seconds.
    pub t1: f64,
    /// Likeness to the selection, `threshold..=1`.
    pub score: f32,
}

/// The likeness a match needs at `sensitivity` (0..=10): 0.92 down to 0.55.
pub fn similar_threshold(sensitivity: f32) -> f32 {
    0.92 - 0.037 * sensitivity.clamp(0.0, 10.0)
}

/// Running median over `reach` frames either side of `level` (`[frame * SIMILAR_BANDS +
/// band]`), per band; the first and the last frame repeat past the ends.
fn resting_level(level: &[f32], reach: usize) -> Vec<f32> {
    let frames = level.len() / SIMILAR_BANDS;
    let mut out = vec![0.0f32; level.len()];
    if frames == 0 {
        return out;
    }
    let mut sorted = Vec::with_capacity(2 * reach + 2);
    for band in 0..SIMILAR_BANDS {
        let at = |i: usize| level[i.min(frames - 1) * SIMILAR_BANDS + band];
        sorted.clear();
        sorted.extend((0..=2 * reach).map(|i| at(i.saturating_sub(reach))));
        sorted.sort_by(f32::total_cmp);
        for f in 0..frames {
            out[f * SIMILAR_BANDS + band] = sorted[reach];
            let old = at(f.saturating_sub(reach));
            sorted.remove(sorted.partition_point(|v| *v < old).min(2 * reach));
            let new = at(f + 1 + reach);
            sorted.insert(sorted.partition_point(|v| *v < new), new);
        }
    }
    out
}

/// Reads the pattern of a stretch for [`find_similar`].
struct PatternReader<'a> {
    /// Band levels in dB, `[frame * SIMILAR_BANDS + band]`.
    level: &'a [f32],
    /// The running median of `level`.
    rest: &'a [f32],
    frames: usize,
    /// Frames of a stretch.
    len: usize,
    /// Every how many frames the stretch is read.
    stride: usize,
    /// Frames between a stretch and where its background is read.
    gap: usize,
}

impl PatternReader<'_> {
    /// How far each cell rises above the background just before and after the stretch
    /// (the louder of the two), in dB beyond [`SIMILAR_MARGIN_DB`].
    fn rising(&self, start: usize, out: &mut Vec<f32>) {
        out.clear();
        let before = start.saturating_sub(self.gap) * SIMILAR_BANDS;
        let after = (start + self.len + self.gap).min(self.frames - 1) * SIMILAR_BANDS;
        let before = &self.rest[before..before + SIMILAR_BANDS];
        let after = &self.rest[after..after + SIMILAR_BANDS];
        for f in (start..start + self.len).step_by(self.stride) {
            let row = &self.level[f * SIMILAR_BANDS..(f + 1) * SIMILAR_BANDS];
            for ((v, a), b) in row.iter().zip(before).zip(after) {
                out.push((v - a.max(*b) - SIMILAR_MARGIN_DB).max(0.0));
            }
        }
    }

    /// Each cell's level against the mean of the stretch.
    fn centred(&self, start: usize, out: &mut Vec<f32>) {
        out.clear();
        for f in (start..start + self.len).step_by(self.stride) {
            out.extend_from_slice(&self.level[f * SIMILAR_BANDS..(f + 1) * SIMILAR_BANDS]);
        }
        let mean = out.iter().sum::<f32>() / out.len().max(1) as f32;
        out.iter_mut().for_each(|v| *v -= mean);
    }
}

/// Finds other stretches of `snapshot` that hold the same sound as the selection, also when
/// it is louder or quieter there or other material goes on underneath. Both are compared on
/// a grid of 32 log bands over the selection's frequency range (or 40 Hz to Nyquist) by how
/// far each cell rises in dB above the background around the stretch; cells where only the
/// other stretch has something count less. A selection from which nothing rises (the middle
/// of a held note) is compared by its levels alone. A match needs [`similar_threshold`].
/// Matches are local maxima at least half a selection apart, never the selection itself;
/// overlapping matches keep the better one. In time order.
///
/// # Errors
/// Cancellation and STFT errors.
pub fn find_similar(
    snapshot: &DocumentSnapshot,
    selection: &Selection,
    sensitivity: f32,
    job: &mut Job<'_>,
) -> Result<Vec<SimilarMatch>, SpectralError> {
    if selection.is_empty() || snapshot.is_empty() {
        return Ok(Vec::new());
    }
    let sr = snapshot.sample_rate;
    let nyquist = sr * 0.5;
    let limited = selection.has_frequency_limit();
    let lo = if limited && selection.f0 > 20.0 {
        selection.f0
    } else {
        40.0
    };
    let hi = if limited && selection.f1 > lo {
        selection.f1.min(nyquist)
    } else {
        nyquist
    };
    // A short window places attacks well; a low band needs a longer one to tell notes
    // apart. The hop is the same, a quarter of the short window.
    let layout = if hi < 1000.0 {
        StftLayout::for_resolution(default_stft_for(sr, 0).order(), 16, EditWindow::Hann)
    } else {
        StftLayout::for_resolution(default_stft_for(sr, -2).order(), 4, EditWindow::Hann)
    };
    let bins = layout.bins();
    // Bin range of each band (log-spaced edges); a band narrower than a bin takes the bin
    // nearest its centre. Bands average their bins' power, so the feature does not grow
    // with the number of bins a band spans.
    let bin_of = |hz: f64| hz * layout.size() as f64 / sr;
    let edge = |k: usize| lo * (hi / lo).powf(k as f64 / SIMILAR_BANDS as f64);
    let band_bins: Vec<(usize, usize)> = (0..SIMILAR_BANDS)
        .map(|k| {
            let a = (bin_of(edge(k)).ceil() as usize).max(1);
            let b = (bin_of(edge(k + 1)).ceil() as usize).min(bins);
            if a < b {
                (a, b)
            } else {
                let c =
                    (bin_of((edge(k) * edge(k + 1)).sqrt()).round() as usize).clamp(1, bins - 1);
                (c, c + 1)
            }
        })
        .collect();
    let frames = layout.num_frames(snapshot.len());
    let mut power = vec![0.0f32; frames * SIMILAR_BANDS];
    let mut frame_of_channel = 0usize;
    let mut channel = usize::MAX;
    analyse_frames(&snapshot.audio, usize::MAX, &layout, job, |ch, x| {
        if ch != channel {
            channel = ch;
            frame_of_channel = 0;
        }
        let row =
            &mut power[frame_of_channel * SIMILAR_BANDS..(frame_of_channel + 1) * SIMILAR_BANDS];
        for (r, &(a, b)) in row.iter_mut().zip(&band_bins) {
            *r += x[a..b].iter().map(|v| v.norm_sqr()).sum::<f32>() / (b - a) as f32;
        }
        frame_of_channel += 1;
    })?;
    // Levels in dB down to 80 dB below the loudest cell.
    let loudest = power.iter().fold(0.0f32, |a, b| a.max(*b));
    if loudest <= 0.0 {
        job.report(1.0)?;
        return Ok(Vec::new());
    }
    for v in &mut power {
        *v = 10.0 * (*v / loudest + 1e-8).log10();
    }
    let hop_seconds = layout.hop() as f64 / sr;
    let rest_reach = ((SIMILAR_REST_SECONDS / hop_seconds) as usize / 2).max(2);
    let rest = resting_level(&power, rest_reach);
    job.report(0.5)?;
    let qa = layout
        .frame_for_sample(selection.t0 * sr)
        .clamp(0, frames as i64 - 1) as usize;
    let qb = layout
        .frame_for_sample(selection.t1 * sr)
        .clamp(qa as i64 + 1, frames as i64) as usize;
    let len = qb - qa;
    if len == 0 || frames < len {
        return Ok(Vec::new());
    }
    let reader = PatternReader {
        level: &power,
        rest: &rest,
        frames,
        len,
        stride: len.div_ceil(SIMILAR_MAX_FRAMES),
        gap: layout.size() / layout.hop() + rest_reach,
    };
    let mut query = Vec::new();
    reader.rising(qa, &mut query);
    let mut energy = query.iter().map(|v| v * v).sum::<f32>();
    let rises = energy >= query.len() as f32;
    let other = if rises { SIMILAR_OTHER_WEIGHT } else { 1.0 };
    if !rises {
        reader.centred(qa, &mut query);
        energy = query.iter().map(|v| v * v).sum::<f32>();
    }
    energy += 1e-9;
    let positions = frames - len + 1;
    let mut window = Vec::with_capacity(query.len());
    let mut scores = vec![0.0f32; positions];
    for (i, s) in scores.iter_mut().enumerate() {
        if i % 1024 == 0 {
            job.report(0.5 + 0.5 * i as f64 / positions as f64)?;
        }
        if rises {
            reader.rising(i, &mut window);
        } else {
            reader.centred(i, &mut window);
        }
        let (mut common, mut found) = (0.0f32, 0.0f32);
        for (q, w) in query.iter().zip(&window) {
            common += q * w;
            found += if *q > 0.0 { w * w } else { other * w * w };
        }
        // The last term keeps a faint trace of the pattern from scoring like the sound.
        *s = common / (energy * (found + 0.01 * energy)).sqrt();
    }
    let threshold = similar_threshold(sensitivity);
    let reach = len / 2 + 1;
    let mut out: Vec<SimilarMatch> = Vec::new();
    for i in 0..positions {
        let s = scores[i];
        if s < threshold || i.abs_diff(qa) <= len / 2 {
            continue;
        }
        let lo_i = i.saturating_sub(reach);
        let hi_i = (i + reach).min(positions - 1);
        if scores[lo_i..=hi_i].iter().any(|v| *v > s) {
            continue;
        }
        let t0 = (selection.t0 + (i as f64 - qa as f64) * hop_seconds).max(0.0);
        let m = SimilarMatch {
            t0,
            t1: t0 + selection.length_seconds(),
            score: s,
        };
        match out.last_mut() {
            Some(prev) if m.t0 < prev.t1 => {
                if m.score > prev.score {
                    *prev = m;
                }
            }
            _ => out.push(m),
        }
    }
    job.report(1.0)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use super::*;
    use crate::random::XorShift32;

    const SR: f64 = 48_000.0;

    fn snapshot(channels: Vec<Vec<f32>>) -> DocumentSnapshot {
        DocumentSnapshot {
            audio: Arc::new(channels),
            sample_rate: SR,
            revision: 1,
        }
    }

    fn sine(hz: f64, amp: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| amp * (core::f64::consts::TAU * hz * i as f64 / SR).sin() as f32)
            .collect()
    }

    #[test]
    fn the_grid_reads_a_full_scale_sine_at_0_db_on_its_row() {
        let snap = snapshot(vec![sine(1000.0, 1.0, 48_000)]);
        let g = compute_log_grid(&snap, None, 0.2, 0.8, GRID_ROWS, &Job::new()).unwrap();
        assert_eq!(g.rows, GRID_ROWS);
        assert!((g.col_seconds - 256.0 / SR).abs() < 1e-12);
        let c = g.cols / 2;
        let r = g.row_of(1000.0);
        assert!(g.at(c, r).abs() < 1.5, "{}", g.at(c, r));
        assert!(g.at(c, g.row_of(5000.0)) < -60.0);
        assert!((g.row_hz(r) / 1000.0 - 1.0).abs() < 0.02);
    }

    #[test]
    fn the_wand_takes_the_clicked_tone_and_not_the_other() {
        let n = 96_000;
        // A 1 kHz tone from 0.5 to 1.5 s; a 4 kHz tone all along.
        let mut x = sine(4000.0, 0.5, n);
        for (i, v) in sine(1000.0, 0.5, n).iter().enumerate() {
            if (24_000..72_000).contains(&i) {
                x[i] += v;
            }
        }
        let snap = snapshot(vec![x]);
        let sel = magic_wand(
            &snap,
            None,
            1.0,
            1010.0,
            WAND_DEFAULT_TOLERANCE_DB,
            1.0,
            &Job::new(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(sel.shape_name, WAND_SHAPE);
        assert!(sel.t0 > 0.4 && sel.t0 < 0.55, "{}", sel.t0);
        assert!(sel.t1 > 1.45 && sel.t1 < 1.6, "{}", sel.t1);
        assert!(sel.weight(1.0, 1000.0) > 0.9);
        assert!(sel.weight(1.0, 4000.0) < 0.01);
        assert!(sel.weight(1.0, 200.0) < 0.01);
    }

    #[test]
    fn harmonics_follow_a_gliding_pitch() {
        let n = 96_000;
        // 200 Hz rising to 250 Hz over 2 s, five harmonics.
        let mut phase = 0.0f64;
        let x: Vec<f32> = (0..n)
            .map(|i| {
                let f = 200.0 + 50.0 * i as f64 / n as f64;
                phase += core::f64::consts::TAU * f / SR;
                (1..=5)
                    .map(|h| (0.2 / f64::from(h)) * (phase * f64::from(h)).sin())
                    .sum::<f64>() as f32
            })
            .collect();
        let snap = snapshot(vec![x]);
        let sel = harmonic_select(&snap, None, 0.2, 1.8, 150.0, 300.0, 4, 0.5, &Job::new())
            .unwrap()
            .unwrap();
        assert_eq!(sel.shape_name, HARMONICS_SHAPE);
        // At 1 s the pitch is 225 Hz: harmonics 1..=4 selected, the 5th and between not.
        for h in 1..=4 {
            let w = sel.weight(1.0, 225.0 * f64::from(h));
            assert!(w > 0.8, "harmonic {h}: {w}");
        }
        assert!(sel.weight(1.0, 225.0 * 5.0) < 0.05);
        assert!(sel.weight(1.0, 225.0 * 1.5) < 0.05);
        assert!(
            harmonic_select(&snap, None, 0.2, 1.8, 300.0, 150.0, 4, 0.5, &Job::new())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn find_similar_finds_the_repeats_of_a_sound() {
        let mut r = XorShift32::new(3);
        let n = 4 * SR as usize;
        let mut x: Vec<f32> = (0..n).map(|_| 0.002 * r.next_bipolar()).collect();
        // A chirp-like event at 0.5, 1.7 and 3.1 s; a different tone at 2.4 s.
        let event: Vec<f32> = (0..9_600)
            .map(|i| {
                let t = i as f64 / SR;
                (0.4 * (core::f64::consts::TAU * (600.0 + 4000.0 * t) * t).sin()) as f32
            })
            .collect();
        for start in [0.5, 1.7, 3.1] {
            let s = (start * SR) as usize;
            x[s..s + event.len()]
                .iter_mut()
                .zip(&event)
                .for_each(|(a, b)| *a += b);
        }
        let s = (2.4 * SR) as usize;
        x[s..s + 9_600]
            .iter_mut()
            .zip(sine(3000.0, 0.4, 9_600))
            .for_each(|(a, b)| *a += b);
        let snap = snapshot(vec![x]);
        let sel = Selection::time(0.5, 0.7);
        let found =
            find_similar(&snap, &sel, SIMILAR_DEFAULT_SENSITIVITY, &mut Job::new()).unwrap();
        let starts: Vec<f64> = found.iter().map(|m| m.t0).collect();
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            (starts[0] - 1.7).abs() < 0.02 && (starts[1] - 3.1).abs() < 0.02,
            "{starts:?}"
        );
        assert!(
            found
                .iter()
                .all(|m| (m.t1 - m.t0 - 0.2).abs() < 1e-9 && m.score > 0.9)
        );
        assert!((similar_threshold(0.0) - 0.92).abs() < 1e-6);
        assert!((similar_threshold(10.0) - 0.55).abs() < 1e-6);
        assert!(
            find_similar(&snap, &Selection::default(), 5.0, &mut Job::new())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn harmonics_follow_a_vibrato_and_cover_the_partials() {
        const TAU: f64 = core::f64::consts::TAU;
        let n = 96_000;
        // 220 Hz with a vibrato of 30 cents at 5.5 Hz, eight partials; a louder foreign
        // tone halfway between two of them.
        let pitch = |t: f64| 220.0 * (30.0 / 1200.0 * (TAU * 5.5 * t).sin()).exp2();
        let mut phase = 0.0f64;
        let x: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f64 / SR;
                phase += TAU * pitch(t) / SR;
                let voice: f64 = (1..=8)
                    .map(|h| 0.2 / f64::from(h) * (phase * f64::from(h)).sin())
                    .sum();
                (voice + 0.3 * (TAU * 550.0 * t).sin()) as f32
            })
            .collect();
        let snap = snapshot(vec![x]);
        let width = HARMONICS_DEFAULT_WIDTH_SEMITONES;
        let sel = harmonic_select(&snap, None, 0.3, 1.7, 180.0, 270.0, 8, width, &Job::new())
            .unwrap()
            .unwrap();
        for i in 0..130 {
            let t = 0.35 + 0.01 * f64::from(i);
            for h in 1..=8 {
                let hz = pitch(t) * f64::from(h);
                // A Hann window of 2048 samples spreads a partial over 47 Hz either side.
                assert!(sel.weight(t, hz) > 0.9, "{t} s, harmonic {h}");
                assert!(sel.weight(t, hz - 30.0) > 0.5, "{t} s, below harmonic {h}");
                assert!(sel.weight(t, hz + 30.0) > 0.5, "{t} s, above harmonic {h}");
                let between = sel.weight(t, hz + 0.5 * pitch(t));
                assert!(between < 0.05, "{t} s, after harmonic {h}: {between}");
            }
        }
    }

    /// Plucked chords and noise hits every half second, `n` samples.
    fn plucks_and_hits(n: usize) -> Vec<f32> {
        const CHORDS: [[f64; 3]; 3] = [
            [196.0, 247.0, 294.0],
            [220.0, 262.0, 330.0],
            [175.0, 220.0, 262.0],
        ];
        let mut noise = XorShift32::new(21);
        let step = SR as usize / 2;
        (0..n)
            .map(|i| {
                let t = (i % step) as f64 / SR;
                let mut v = 0.15 * (-60.0 * t).exp() * f64::from(noise.next_bipolar());
                for hz in CHORDS[(i / step) % 3] {
                    for h in 1..=5 {
                        let h = f64::from(h);
                        let phase = core::f64::consts::TAU * hz * h * t;
                        v += 0.06 / h * (-3.0 * h * t).exp() * phase.sin();
                    }
                }
                v as f32
            })
            .collect()
    }

    /// Adds a rising tone of 0.2 s at `start` seconds.
    fn add_chirp(x: &mut [f32], start: f64, level: f64) {
        let s = (start * SR).round() as usize;
        for (i, v) in x[s..s + 9_600].iter_mut().enumerate() {
            let t = i as f64 / SR;
            let fade = (t.min(0.2 - t) / 0.005).min(1.0);
            let phase = core::f64::consts::TAU * (600.0 + 4000.0 * t) * t;
            *v += (0.4 * level * fade * phase.sin()) as f32;
        }
    }

    #[test]
    fn find_similar_finds_softer_and_louder_repeats_in_music() {
        let mut x = plucks_and_hits(216_000);
        add_chirp(&mut x, 0.6, 1.0);
        let once = snapshot(vec![x.clone()]);
        let copies = [(1.43, 0.7), (2.31, 1.2), (3.67, 0.8)];
        for (start, level) in copies {
            add_chirp(&mut x, start, level);
        }
        let snap = snapshot(vec![x]);
        for sel in [
            Selection::time(0.6, 0.8),
            Selection::rect(0.6, 0.8, 500.0, 6000.0),
        ] {
            let found =
                find_similar(&snap, &sel, SIMILAR_DEFAULT_SENSITIVITY, &mut Job::new()).unwrap();
            assert_eq!(found.len(), copies.len(), "{found:?}");
            for (m, (start, _)) in found.iter().zip(copies) {
                assert!((m.t0 - start).abs() < 0.005, "{found:?}");
            }
            // The chords and the hits repeat too, but they are not the selected sound.
            let none =
                find_similar(&once, &sel, SIMILAR_DEFAULT_SENSITIVITY, &mut Job::new()).unwrap();
            assert!(none.is_empty(), "{none:?}");
        }
    }

    #[test]
    fn find_similar_compares_a_held_note_by_its_levels() {
        let mut noise = XorShift32::new(5);
        let x: Vec<f32> = sine(500.0, 0.3, 192_000)
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let on = (24_000..72_000).contains(&i) || (120_000..168_000).contains(&i);
                0.0005 * noise.next_bipolar() + if on { *v } else { 0.0 }
            })
            .collect();
        let snap = snapshot(vec![x]);
        let sel = Selection::time(0.8, 1.1);
        let found = find_similar(&snap, &sel, SIMILAR_DEFAULT_SENSITIVITY, &mut Job::new());
        let found = found.unwrap();
        assert!(!found.is_empty());
        for m in &found {
            let inside = |a: f64, b: f64| m.t0 > a - 0.1 && m.t1 < b + 0.1;
            assert!(inside(0.5, 1.5) || inside(2.5, 3.5), "{found:?}");
        }
        assert!(found.iter().any(|m| m.t0 > 2.0), "{found:?}");
    }

    #[test]
    fn the_resting_level_is_a_running_median() {
        // One loud frame in a quiet, slowly rising band.
        let mut level: Vec<f32> = (0..40)
            .flat_map(|f| vec![f as f32; SIMILAR_BANDS])
            .collect();
        level[20 * SIMILAR_BANDS..21 * SIMILAR_BANDS].fill(500.0);
        let rest = resting_level(&level, 3);
        assert_eq!(rest.len(), level.len());
        for f in 0..40usize {
            let mut near: Vec<f32> = (f as i64 - 3..=f as i64 + 3)
                .map(|i| level[i.clamp(0, 39) as usize * SIMILAR_BANDS])
                .collect();
            near.sort_by(f32::total_cmp);
            assert_eq!(rest[f * SIMILAR_BANDS + 7], near[3], "frame {f}");
        }
    }
}
