//! Repeating sounds: the same piece of audio dropped in several times over the music (a
//! producer tag, a vocal chop, a sound effect).
//!
//! Strong foreground frames are compared at every lag up to a minute by how many of their
//! loudest spectral peaks they share (peaks survive a mix: what else plays only adds peaks);
//! runs of matching frames become candidate pairs. A pair counts only when the two stretches
//! are the same audio: a phase-coherent cross-spectrum over the cells both hold at the same
//! level, high over both halves and only at the pair's own offset. Pairs are grouped into sounds, the copies aligned and their edges
//! grown while they still agree, and a template is taken from the cleanest copy. Sounds that
//! fill much of their span are loops or riffs and are left to the other layers.

use super::super::SpectralError;
use super::super::smooth_step;
use super::super::stft::{OfflineStft, StftLayout};
use super::pitch::Contour;
use super::spectra::{Spectra, percentile};
use crate::spectral::Complex32;

/// Peaks kept per frame.
const PEAKS_PER_FRAME: usize = 12;
/// Shared peaks that make two frames a full match.
const FULL_MATCH: u32 = 4;
/// Longest repeating sound, seconds.
const MAX_SECONDS: f64 = 6.0;
/// Peak share that starts a run of matching frames, and that keeps it going.
const RUN_START: f32 = 0.85;
const RUN_KEEP: f32 = 0.6;
/// Phase coherence that proves two stretches are the same audio.
const PROOF: f32 = 0.9;
/// Residual below which a stretch and the same stretch one loop away are the same sound.
const LOOP_SAME: f32 = 0.2;
/// Lag score (1 - residual, averaged) a song must reach at some lag to count as built on an
/// exact loop; hand-played parts stay below it.
const LOOP_LAG_SCORE: f32 = 0.85;
/// Share of a stretch's power the compared cells must hold in a separated part.
const ISOLATED_SHARE: f32 = 0.5;
/// Most candidate pairs checked for coherence.
const MAX_PAIRS: usize = 400;

/// One repeating sound: where each copy starts (frames), how long it is, and the power of
/// its cleanest copy (`[frame * rows + row]`).
#[derive(Debug, Clone)]
pub(super) struct Tag {
    pub starts: Vec<usize>,
    pub len: usize,
    pub template: Vec<f32>,
}

/// Complex spectra of single frames of the mono mix, for the coherence test.
struct Coherence<'a> {
    sp: &'a Spectra,
    fg: &'a [f32],
    mid: Vec<f32>,
    layout: StftLayout,
    stft: OfflineStft,
    row_of_bin: Vec<usize>,
    first_bin: usize,
    xa: Vec<Complex32>,
    xb: Vec<Complex32>,
    cross: Vec<Complex32>,
    ea: Vec<f32>,
    eb: Vec<f32>,
    /// Least share of each stretch's power that must sit in the compared cells (0 in a mix,
    /// where other music may cover most of a drop-in).
    min_share: f32,
}

impl<'a> Coherence<'a> {
    fn new(
        audio: &[Vec<f32>],
        len: usize,
        layout: StftLayout,
        sp: &'a Spectra,
        fg: &'a [f32],
        min_share: f32,
    ) -> Result<Self, SpectralError> {
        let channels = audio.len().clamp(1, 2);
        let mid = (0..len)
            .map(|i| {
                audio
                    .iter()
                    .take(2)
                    .map(|c| c.get(i).copied().unwrap_or(0.0))
                    .sum::<f32>()
                    / channels as f32
            })
            .collect();
        let bins = sp.bins;
        Ok(Self {
            sp,
            fg,
            mid,
            layout,
            stft: OfflineStft::new(layout)?,
            row_of_bin: (0..bins)
                .map(|k| sp.row_index(k as f64 * sp.bin_hz))
                .collect(),
            first_bin: sp.bin_of(150.0).max(1),
            xa: vec![Complex32::default(); bins],
            xb: vec![Complex32::default(); bins],
            cross: Vec::new(),
            ea: Vec::new(),
            eb: Vec::new(),
            min_share,
        })
    }

    /// How consistently `len` frames at `a` and at `b` line up in phase (0..1): per bin, the
    /// phase difference of the two copies must hold still across the frames. Only cells both
    /// copies hold in the foreground at about the same level (within 6 dB) count, so what
    /// else plays under each copy does not count against it. A held tone also holds still;
    /// the caller tells it apart by moving the offset.
    fn of(&mut self, a: usize, b: usize, len: usize) -> f32 {
        let (sp, rows, bins) = (self.sp, self.sp.rows, self.sp.bins);
        self.cross.clear();
        self.cross.resize(bins, Complex32::default());
        self.ea.clear();
        self.ea.resize(bins, 0.0);
        self.eb.clear();
        self.eb.resize(bins, 0.0);
        let (mut ta, mut tb) = (0f64, 0f64);
        for k in 0..len {
            let (fa, fb) = (a + k, b + k);
            if fa >= sp.frames || fb >= sp.frames {
                break;
            }
            self.stft
                .forward(&self.mid, self.layout.frame_start(fa), &mut self.xa);
            self.stft
                .forward(&self.mid, self.layout.frame_start(fb), &mut self.xb);
            for bin in self.first_bin..bins {
                let r = self.row_of_bin[bin];
                let (ga, gb) = (self.fg[fa * rows + r], self.fg[fb * rows + r]);
                let (pa, pb) = (self.xa[bin].norm_sqr(), self.xb[bin].norm_sqr());
                ta += f64::from(pa);
                tb += f64::from(pb);
                if ga < 0.35 || gb < 0.35 || pa > 4.0 * pb || pb > 4.0 * pa {
                    continue;
                }
                self.cross[bin] += self.xa[bin] * self.xb[bin].conj();
                self.ea[bin] += pa;
                self.eb[bin] += pb;
            }
        }
        let (mut num, mut den, mut ma, mut mb) = (0f64, 0f64, 0f64, 0f64);
        for bin in self.first_bin..bins {
            if self.ea[bin] > 0.0 && self.eb[bin] > 0.0 {
                num += f64::from(self.cross[bin].norm());
                den += f64::from((self.ea[bin] * self.eb[bin]).sqrt());
                ma += f64::from(self.ea[bin]);
                mb += f64::from(self.eb[bin]);
            }
        }
        // Alone in its part, a copy fills its own cells: two stretches that agree only in a
        // corner of their power are not the same audio.
        let share = (ma / (ta + 1e-30)).min(mb / (tb + 1e-30));
        if share < f64::from(self.min_share) {
            return 0.0;
        }
        if den > 0.0 { (num / den) as f32 } else { 0.0 }
    }
}

/// How different `len` frames at `a` and at `b` sound (0 = the same, 1 = unrelated): the
/// share of the audible cells of the grid (within 60 dB of the louder frame's loudest row)
/// whose levels differ by more than 6 dB. Rows are wide enough that a loop whose length is
/// not a whole number of frames still matches, and counting cells rather than energy lets a
/// quiet drop-in over a loud loop count where it sounds.
fn row_residual(sp: &Spectra, a: usize, b: usize, len: usize) -> f32 {
    let (mut differ, mut audible) = (0u32, 0u32);
    for k in 0..len {
        let (fa, fb) = (a + k, b + k);
        if fa >= sp.frames || fb >= sp.frames {
            break;
        }
        let (ra, rb) = (
            &sp.row_db[fa * sp.rows..(fa + 1) * sp.rows],
            &sp.row_db[fb * sp.rows..(fb + 1) * sp.rows],
        );
        let top = ra.iter().chain(rb).copied().fold(f32::MIN, f32::max);
        for (&da, &db) in ra.iter().zip(rb) {
            if da.max(db) > top - 60.0 {
                audible += 1;
                if (da - db).abs() > 6.0 {
                    differ += 1;
                }
            }
        }
    }
    if audible > 0 {
        differ as f32 / audible as f32
    } else {
        1.0
    }
}

/// True when the `len` frames at `a` come back as the same sound one loop away (`lag` frames
/// before or after): loop material, not something dropped on top of it.
fn is_loop(sp: &Spectra, a: usize, len: usize, lag: Option<usize>) -> bool {
    let Some(lag) = lag else { return false };
    (a + lag + len <= sp.frames && row_residual(sp, a, a + lag, len) < LOOP_SAME)
        || (a >= lag && row_residual(sp, a, a - lag, len) < LOOP_SAME)
}

/// A run of matching frames: `len` frames at `a` sound like those at `b`.
#[derive(Debug, Clone, Copy)]
struct Pair {
    a: usize,
    b: usize,
    len: usize,
    sim: f32,
}

/// The loudest spectral peaks of every frame as row sets: what a mixture of sounds keeps of
/// each of them, so a drop-in over different music still matches itself.
struct Peaks {
    words: usize,
    /// `[frame * words ..]`: rows holding a peak.
    sets: Vec<u64>,
    /// The same sets widened by one row each way.
    wide: Vec<u64>,
    /// Frames loud enough to compare.
    strong: Vec<bool>,
}

impl Peaks {
    /// `isolated`: the input is one separated part, where the median frame is the part itself
    /// (a singer who sings most of the time) rather than the music under it, so only the
    /// distance from the loudest frames gates a frame.
    fn new(sp: &Spectra, fg: &[f32], isolated: bool) -> Self {
        let (n, rows) = (sp.frames, sp.rows);
        let words = rows.div_ceil(64);
        let r0 = sp.row_index(200.0).max(2);
        let r1 = sp
            .row_index(8000f64.min(sp.sample_rate * 0.45))
            .min(rows.saturating_sub(2));
        let mut sets = vec![0u64; n * words];
        let mut wide = vec![0u64; n * words];
        let mut total = vec![-200f32; n];
        let mut level = vec![-200f32; rows];
        let mut found: Vec<(f32, usize)> = Vec::with_capacity(rows);
        for f in 0..n {
            let mut sum = 0f32;
            for (r, l) in level.iter_mut().enumerate() {
                let e = fg[f * rows + r] * power(sp, f, r);
                if (r0..r1).contains(&r) {
                    sum += e;
                }
                *l = 10.0 * e.max(1e-20).log10();
            }
            total[f] = 10.0 * sum.max(1e-20).log10();
            let top = level[r0..r1].iter().copied().fold(-200.0, f32::max);
            found.clear();
            for r in r0..r1 {
                let l = level[r];
                if l > top - 30.0
                    && fg[f * rows + r] >= 0.35
                    && l > level[r - 1]
                    && l >= level[r + 1]
                    && l >= level[r - 2]
                    && l >= level[r + 2]
                {
                    found.push((l, r));
                }
            }
            found.sort_by(|a, b| b.0.total_cmp(&a.0));
            found.truncate(PEAKS_PER_FRAME);
            for &(_, r) in &found {
                sets[f * words + r / 64] |= 1 << (r % 64);
                for w in r.saturating_sub(1)..=(r + 1).min(rows - 1) {
                    wide[f * words + w / 64] |= 1 << (w % 64);
                }
            }
        }
        let mut sorted = total.clone();
        let median = percentile(&mut sorted, 0.5);
        let p98 = percentile(&mut sorted, 0.98);
        let gate = if isolated {
            p98 - 30.0
        } else {
            (median - 4.0).max(p98 - 30.0)
        };
        Self {
            words,
            sets,
            wide,
            strong: total.iter().map(|&e| e > gate).collect(),
        }
    }

    /// How many peaks the two frames share (within a row, counted both ways), as a share of
    /// [`FULL_MATCH`]: a drop-in under other music keeps a few of its own peaks, not most of
    /// the frame's.
    fn shared(&self, a: usize, b: usize) -> f32 {
        let w = self.words;
        let (sa, wb) = (
            &self.sets[a * w..(a + 1) * w],
            &self.wide[b * w..(b + 1) * w],
        );
        let (sb, wa) = (
            &self.sets[b * w..(b + 1) * w],
            &self.wide[a * w..(a + 1) * w],
        );
        let ab: u32 = sa.iter().zip(wb).map(|(x, y)| (x & y).count_ones()).sum();
        let ba: u32 = sb.iter().zip(wa).map(|(x, y)| (x & y).count_ones()).sum();
        ab.min(ba).min(FULL_MATCH) as f32 / FULL_MATCH as f32
    }
}

/// Runs of matching frames at every lag from 1.5 s to a minute, best first.
fn candidate_pairs(sp: &Spectra, peaks: &Peaks) -> Vec<Pair> {
    let n = sp.frames;
    let min_lag = sp.frames_in(1.5);
    let max_lag = n.saturating_sub(2).min(sp.frames_in(60.0));
    let min_len = sp.frames_in(0.45);
    let max_len = sp.frames_in(MAX_SECONDS);
    let mut pairs = Vec::new();
    let mut sim = vec![0f32; n];
    let mut both = vec![false; n];
    let mut smooth = vec![0f32; n];
    for lag in min_lag..=max_lag {
        let m = n - lag;
        for f in 0..m {
            both[f] = peaks.strong[f] && peaks.strong[f + lag];
            sim[f] = if both[f] {
                peaks.shared(f, f + lag)
            } else {
                0.0
            };
        }
        // Averaged over the frames loud enough to compare: the short quiet gaps of a spoken
        // drop-in (between syllables) neither count against it nor break its run.
        let (mut acc, mut count) = (0f32, 0u32);
        for f in 0..m {
            acc += sim[f];
            count += u32::from(both[f]);
            if f >= 6 {
                acc -= sim[f - 6];
                count -= u32::from(both[f - 6]);
            }
            smooth[f] = if count > 0 { acc / count as f32 } else { 0.0 };
        }
        let mut f = 0;
        while f < m {
            if smooth[f] < RUN_START {
                f += 1;
                continue;
            }
            // The average trails by three frames; start the run where it rose.
            let start = f.saturating_sub(3);
            let mut s = 0f32;
            while f < m && smooth[f] >= RUN_KEEP {
                s += smooth[f];
                f += 1;
            }
            let len = f - start;
            if (min_len..=max_len).contains(&len) {
                pairs.push(Pair {
                    a: start,
                    b: start + lag,
                    len,
                    sim: s / len as f32,
                });
            }
        }
    }
    pairs.sort_by(|x, y| y.sim.total_cmp(&x.sim));
    let mut kept: Vec<Pair> = Vec::new();
    for p in pairs {
        let near = kept
            .iter()
            .any(|q| (q.b - q.a).abs_diff(p.b - p.a) <= 4 && q.a.abs_diff(p.a) <= 4);
        if !near {
            kept.push(p);
            if kept.len() >= MAX_PAIRS {
                break;
            }
        }
    }
    kept
}

/// Index of the occurrence overlapping `start..start + len` by more than half the shorter,
/// widened to cover it, or a new one.
fn occurrence(occ: &mut Vec<(usize, usize)>, start: usize, len: usize) -> usize {
    let end = start + len;
    if let Some(i) = occ.iter().position(|&(s, e)| {
        let ov = e.min(end).saturating_sub(s.max(start));
        2 * ov > (e - s).min(len)
    }) {
        let (s, e) = occ[i];
        occ[i] = (s.min(start), e.max(end));
        i
    } else {
        occ.push((start, end));
        occ.len() - 1
    }
}

fn root(parent: &mut [usize], mut x: usize) -> usize {
    while parent[x] != x {
        parent[x] = parent[parent[x]];
        x = parent[x];
    }
    x
}

/// Adds the other places where the opening `probe` frames of the first copy come back as
/// the same audio. A sampled loop gains a copy every bar this way, and is then dropped as a
/// loop; a drop-in may gain a copy the pair search missed.
fn more_copies(
    peaks: &Peaks,
    coh: &mut Coherence<'_>,
    starts: &mut Vec<usize>,
    length: usize,
    probe: usize,
    n: usize,
) {
    let s0 = starts[0];
    let mut found = Vec::new();
    let mut p = 0;
    while p + probe <= n {
        let free = starts
            .iter()
            .chain(&found)
            .all(|&s: &usize| p + probe <= s || p >= s + length);
        if free {
            let like = (0..probe).map(|k| peaks.shared(s0 + k, p + k)).sum::<f32>() / probe as f32;
            if like >= RUN_START {
                let best = (p.saturating_sub(2)..=(p + 2).min(n - probe))
                    .map(|q| (coh.of(s0, q, probe), q))
                    .fold((0f32, p), |a, b| if b.0 > a.0 { b } else { a });
                if best.0 >= PROOF {
                    found.push(best.1);
                    p = best.1 + probe;
                    continue;
                }
            }
        }
        p += 1;
    }
    starts.extend(found);
    starts.sort_unstable();
    starts.dedup();
}

/// True when the `win` frames at `a` and at `b` keep sharing their loudest peaks: in a mix,
/// the music around a drop-in also lines up in phase here and there, but its peaks change
/// from copy to copy. They must share more than with `b` moved a little either way: frames
/// crowded with peaks (held chords, a busy bed) share some at any offset by chance, and only
/// the copy itself lines up at its own.
fn peaks_agree(peaks: &Peaks, a: usize, b: usize, win: usize) -> bool {
    let like = |b: usize| (0..win).map(|k| peaks.shared(a + k, b + k)).sum::<f32>();
    let own = like(b);
    let frames = peaks.strong.len();
    own >= RUN_KEEP * win as f32
        && [b.checked_sub(6), b.checked_sub(3), Some(b + 3), Some(b + 6)]
            .into_iter()
            .flatten()
            .filter(|&o| o + win <= frames)
            .all(|o| like(o) < own)
}

/// Power of cell `(f, r)`.
fn power(sp: &Spectra, f: usize, r: usize) -> f32 {
    10f32.powf(sp.row_db[f * sp.rows + r] / 10.0)
}

/// The song's loop length in frames: the shortest lag between 1 and 8 s at which the grid
/// comes back nearly the same (within 0.02 of the best lag's score), when some lag does.
fn loop_lag(sp: &Spectra, peaks: &Peaks) -> Option<usize> {
    let n = sp.frames;
    let (lo, hi) = (sp.frames_in(1.0), sp.frames_in(8.0).min(n / 2));
    if lo >= hi {
        return None;
    }
    // Every other strong frame is enough to rank the lags.
    let scores: Vec<f32> = (lo..hi)
        .map(|lag| {
            let (mut s, mut m) = (0f32, 0f32);
            for f in (0..n - lag)
                .step_by(2)
                .filter(|&f| peaks.strong[f] && peaks.strong[f + lag])
            {
                s += 1.0 - row_residual(sp, f, f + lag, 1).min(1.0);
                m += 1.0;
            }
            if m > 0.0 { s / m } else { 0.0 }
        })
        .collect();
    let best = scores.iter().copied().fold(0f32, f32::max);
    if best < LOOP_LAG_SCORE {
        return None;
    }
    scores
        .iter()
        .position(|&s| s >= best - 0.02)
        .map(|i| lo + i)
}

/// Finds the repeating sounds of the analysed audio (`isolated`: one separated part, such as
/// the vocal stem).
///
/// # Errors
/// [`SpectralError::Fft`] if the FFT cannot be planned.
pub(super) fn find_tags(
    audio: &[Vec<f32>],
    len: usize,
    layout: StftLayout,
    sp: &Spectra,
    fg: &[f32],
    isolated: bool,
) -> Result<Vec<Tag>, SpectralError> {
    let (n, rows) = (sp.frames, sp.rows);
    if n < 8 {
        return Ok(Vec::new());
    }
    let peaks = Peaks::new(sp, fg, isolated);
    let pairs = candidate_pairs(sp, &peaks);
    if pairs.is_empty() {
        return Ok(Vec::new());
    }
    let mut coh = Coherence::new(
        audio,
        len,
        layout,
        sp,
        fg,
        if isolated { ISOLATED_SHARE } else { 0.0 },
    )?;
    let lag = loop_lag(sp, &peaks);
    let proven: Vec<Pair> = pairs
        .into_iter()
        .filter(|p| {
            // A copy lines up only at its own offset; a held tone lines up at any offset.
            // Both halves must hold: a sung note can line up with itself for a moment. The
            // closer the copies agree, the less the offset must lose: held chords under a
            // drop-in still line up a little when the copies are moved apart.
            let half = p.len / 2;
            let at = coh
                .of(p.a, p.b, half)
                .min(coh.of(p.a + half, p.b + half, p.len - half));
            let off = coh.of(p.a, p.b + 3, p.len).max(coh.of(p.a, p.b - 3, p.len));
            at >= PROOF && off < at - (0.1 + 2.0 * (1.0 - at)).min(0.25)
        })
        .collect();

    // Occurrences linked by proven pairs form groups.
    let mut occ: Vec<(usize, usize)> = Vec::new();
    let mut links = Vec::with_capacity(proven.len());
    for p in &proven {
        let x = occurrence(&mut occ, p.a, p.len);
        let y = occurrence(&mut occ, p.b, p.len);
        links.push((x, y));
    }
    let mut parent: Vec<usize> = (0..occ.len()).collect();
    for &(x, y) in &links {
        let (rx, ry) = (root(&mut parent, x), root(&mut parent, y));
        parent[ry] = rx;
    }
    let near = sp.frames_in(0.3);
    let max_len = sp.frames_in(MAX_SECONDS);
    let mut tags = Vec::new();
    for g in 0..occ.len() {
        if root(&mut parent, g) != g {
            continue;
        }
        let mut spans: Vec<(usize, usize)> = (0..occ.len())
            .filter(|&i| root(&mut parent, i) == g)
            .map(|i| occ[i])
            .collect();
        // Fragments close together are one copy.
        spans.sort_unstable();
        let mut copies: Vec<(usize, usize)> = Vec::new();
        for s in spans {
            match copies.last_mut() {
                Some(last) if s.0 <= last.1 + near => last.1 = last.1.max(s.1),
                _ => copies.push(s),
            }
        }
        if copies.len() < 2 {
            continue;
        }
        let mut length = copies
            .iter()
            .map(|c| c.1 - c.0)
            .min()
            .unwrap_or(1)
            .clamp(1, max_len);
        // Align every copy on the first by the offset that agrees best.
        let mut starts: Vec<usize> = copies.iter().map(|c| c.0).collect();
        let probe = length.min(12);
        for j in 1..starts.len() {
            let base = starts[j];
            let mut best = (coh.of(starts[0], base, probe), base);
            for d in 1..=3usize {
                for s in [base.saturating_sub(d), base + d] {
                    if s + probe <= n {
                        let c = coh.of(starts[0], s, probe);
                        if c > best.0 {
                            best = (c, s);
                        }
                    }
                }
            }
            starts[j] = best.1;
        }
        more_copies(
            &peaks,
            &mut coh,
            &mut starts,
            length,
            length.min(sp.frames_in(0.5)),
            n,
        );
        // Grow the edges while every copy still agrees with the first.
        let (step, win, reach) = (2usize, 6usize, sp.frames_in(1.0));
        let mut grown = 0;
        while grown < reach && length + step <= max_len && starts.iter().all(|&s| s >= step) {
            let first = starts[0] - step;
            let agree = starts[1..].iter().all(|&s| {
                peaks_agree(&peaks, first, s - step, win) && coh.of(first, s - step, win) >= 0.7
            });
            if !agree || is_loop(sp, first, win, lag) {
                break;
            }
            for s in &mut starts {
                *s -= step;
            }
            length += step;
            grown += step;
        }
        grown = 0;
        while grown < reach
            && length + step <= max_len
            && starts.iter().all(|&s| s + length + step <= n)
        {
            let at = length + step - win.min(length + step);
            let first = starts[0] + at;
            let agree = starts[1..].iter().all(|&s| {
                peaks_agree(&peaks, first, s + at, win) && coh.of(first, s + at, win) >= 0.7
            });
            if !agree || is_loop(sp, first, win, lag) {
                break;
            }
            length += step;
            grown += step;
        }
        // A copy added late may run past the end; every copy keeps the length all of them have.
        let last = starts.iter().copied().max().unwrap_or(0);
        length = length.min(n.saturating_sub(last));
        if length < sp.frames_in(0.45) {
            continue;
        }
        // Overlapping copies after alignment are one stretch heard twice: not a drop-in. Copies
        // closer than the shortest pair lag are a pattern that keeps coming back (a beat or a
        // riff), not a drop-in either.
        let near = sp.frames_in(1.5);
        if starts.windows(2).any(|w| w[1] < w[0] + length.max(near)) {
            continue;
        }
        // Copies that come back one loop later as the same audio are the loop itself.
        if starts.iter().all(|&s| is_loop(sp, s, length, lag)) {
            continue;
        }
        // A sound that fills much of its span is a loop or a riff.
        let span = starts[starts.len() - 1] + length - starts[0];
        if (length * starts.len()) as f32 > 0.6 * span as f32 {
            continue;
        }
        // Template: the cleanest copy (least power on top), capped by every other copy.
        let energy = |s: usize| -> f32 {
            (s..(s + length).min(n))
                .map(|f| (0..rows).map(|r| power(sp, f, r)).sum::<f32>())
                .sum()
        };
        let clean = (0..starts.len())
            .min_by(|&x, &y| energy(starts[x]).total_cmp(&energy(starts[y])))
            .unwrap_or(0);
        let mut template = vec![0f32; length * rows];
        for k in 0..length {
            let fc = starts[clean] + k;
            for r in 0..rows {
                let mut v = fg[fc * rows + r] * power(sp, fc, r);
                for (j, &s) in starts.iter().enumerate() {
                    if j != clean {
                        v = v.min(power(sp, s + k, r));
                    }
                }
                template[k * rows + r] = v;
            }
        }
        tags.push(Tag {
            starts,
            len: length,
            template,
        });
    }
    tags.sort_by_key(|t| t.starts[0]);
    Ok(tags)
}

/// Marks the contours that belong to a repeating sound: mostly inside one copy, with the same
/// pitch at the same place in another copy. They stop counting as sung and as melody.
pub(super) fn claim_contours(tags: &[Tag], contours: &mut [Contour]) {
    for c in 0..contours.len() {
        let (start, end) = (contours[c].start, contours[c].end());
        let length = end - start;
        let voiced: Vec<(usize, f32)> = contours[c]
            .cents
            .iter()
            .enumerate()
            .filter(|(_, x)| **x > 0.0)
            .map(|(k, &x)| (start + k, x))
            .collect();
        if voiced.is_empty() {
            continue;
        }
        let claimed = tags.iter().any(|t| {
            t.starts.iter().enumerate().any(|(ci, &s)| {
                let ov = (s + t.len).min(end).saturating_sub(s.max(start));
                if 10 * ov < 6 * length {
                    return false;
                }
                let matched = voiced
                    .iter()
                    .filter(|&&(f, x)| {
                        let Some(rel) = f.checked_sub(s) else {
                            return false;
                        };
                        t.starts.iter().enumerate().any(|(oj, &o)| {
                            oj != ci
                                && contours.iter().any(|other| {
                                    other.at(o + rel).is_some_and(|y| (y - x).abs() < 60.0)
                                })
                        })
                    })
                    .count();
                2 * matched >= voiced.len()
            })
        });
        if claimed {
            contours[c].vocal = false;
            contours[c].in_tag = true;
        }
    }
}

/// Mask of one repeating sound: the template's share of each cell in every copy, faded in
/// and out over 80 ms (at least two frames).
pub(super) fn tag_mask(t: &Tag, sp: &Spectra) -> Vec<f32> {
    let rows = sp.rows;
    let mut mask = vec![0f32; sp.frames * rows];
    let fade = sp.frames_in(0.08).max(2);
    for &s in &t.starts {
        let from = s.saturating_sub(fade);
        let to = (s + t.len + fade).min(sp.frames);
        for f in from..to {
            let head = smooth_step((f + fade - s) as f32 / fade as f32);
            let tail = smooth_step((s + t.len + fade - f) as f32 / fade as f32);
            let edge = head.min(tail);
            let k = f.saturating_sub(s).min(t.len - 1);
            for r in 0..rows {
                let share = (t.template[k * rows + r] / (power(sp, f, r) + 1e-20)).clamp(0.0, 1.0);
                let cell = &mut mask[f * rows + r];
                *cell = cell.max(edge * share);
            }
        }
    }
    mask
}

/// "1:05.3".
pub(super) fn time_text(seconds: f64) -> String {
    let s = (seconds.max(0.0) * 10.0).round() / 10.0;
    let m = (s / 60.0).floor();
    format!("{}:{:04.1}", m as u64, s - 60.0 * m)
}
