//! Voices of the layer finder: sung contours chained into phrases, phrases grouped into
//! singers, and the harmonic-comb masks that follow each singer.

use super::super::smooth_step;
use super::LayerOptions;
use super::pitch::{Contour, hz_of_cents, shared_partials_apart};
use super::spectra::{Spectra, median_of};

/// Sung contours that follow one another closely, with matching pitch, timbre and place.
#[derive(Debug, Clone, Default)]
pub(super) struct Phrase {
    pub contours: Vec<usize>,
    pub start: usize,
    pub end: usize,
    pub median_cents: f32,
    pub pan: f32,
    pub level_db: f32,
    pub tilt: f32,
    /// Voiced frames.
    pub weight: f32,
}

/// Recomputes a phrase's summary from its contours.
fn summarise(p: &mut Phrase, contours: &[Contour]) {
    let mut pitches = Vec::new();
    let (mut w, mut pan, mut level, mut tilt) = (0f32, 0f32, 0f32, 0f32);
    p.start = usize::MAX;
    p.end = 0;
    for &i in &p.contours {
        let c = &contours[i];
        p.start = p.start.min(c.start);
        p.end = p.end.max(c.end());
        pitches.extend(c.cents.iter().copied().filter(|&x| x > 0.0));
        let v = c.voiced() as f32;
        w += v;
        pan += v * c.pan;
        level += v * c.level_db;
        tilt += v * c.tilt;
    }
    p.median_cents = median_of(&pitches);
    p.weight = w;
    let w = w.max(1e-9);
    p.pan = pan / w;
    p.level_db = level / w;
    p.tilt = tilt / w;
}

/// Chains sung contours into phrases: a contour joins the phrase whose last contour ended at
/// most 0.35 s before it starts and is the closest in pitch, tilt and pan.
pub(super) fn build_phrases(contours: &[Contour], frame_rate: f64) -> Vec<Phrase> {
    let mut sung: Vec<usize> = (0..contours.len()).filter(|&i| contours[i].vocal).collect();
    sung.sort_by_key(|&i| contours[i].start);
    let max_gap = (0.35 * frame_rate).round() as i64;
    let mut phrases: Vec<Phrase> = Vec::new();
    let mut tails: Vec<usize> = Vec::new();
    for i in sung {
        let c = &contours[i];
        let mut best: Option<(f32, usize)> = None;
        for (p, &tail) in tails.iter().enumerate() {
            let t = &contours[tail];
            let gap = c.start as i64 - t.end() as i64;
            if !(-1..=max_gap).contains(&gap) {
                continue;
            }
            let d = (c.median_cents - t.median_cents).abs() / 500.0
                + (c.tilt - t.tilt).abs() / 8.0
                + (c.pan - t.pan).abs() * 3.0;
            if d < 1.0 && best.is_none_or(|b| d < b.0) {
                best = Some((d, p));
            }
        }
        if let Some((_, p)) = best {
            phrases[p].contours.push(i);
            tails[p] = i;
        } else {
            phrases.push(Phrase {
                contours: vec![i],
                ..Phrase::default()
            });
            tails.push(i);
        }
    }
    for p in &mut phrases {
        summarise(p, contours);
    }
    phrases
}

/// A high, dark phrase near a phrase an octave or a twelfth below is that singer's partial:
/// move it down onto the fundamental.
pub(super) fn fix_phrase_ghosts(phrases: &mut [Phrase], contours: &mut [Contour], frame_rate: f64) {
    let near = (1.5 * frame_rate).round() as i64;
    for i in 0..phrases.len() {
        let p = &phrases[i];
        if hz_of_cents(p.median_cents) < 400.0 || p.tilt > -11.0 {
            continue;
        }
        for k in [2f32, 3.0] {
            let shift = 1200.0 * k.log2();
            let target = phrases[i].median_cents - shift;
            let found = phrases.iter().enumerate().any(|(j, o)| {
                j != i
                    && o.tilt >= -11.0
                    && (o.median_cents - target).abs() <= 350.0
                    && (o.start as i64 - phrases[i].end as i64) <= near
                    && (phrases[i].start as i64 - o.end as i64) <= near
            });
            if found {
                for &c in &phrases[i].contours {
                    for x in contours[c].cents.iter_mut().filter(|x| **x > 0.0) {
                        *x -= shift;
                    }
                    contours[c].median_cents -= shift;
                    contours[c].tilt += 6.0 * k.log2();
                }
                summarise(&mut phrases[i], contours);
                break;
            }
        }
    }
}

/// One singer: phrases and the pitch it sings at every frame (0 where silent).
#[derive(Debug, Clone)]
pub(super) struct Voice {
    pub phrases: Vec<usize>,
    pub track: Vec<f32>,
}

impl Voice {
    fn build(phrases: Vec<usize>, all: &[Phrase], contours: &[Contour], frames: usize) -> Self {
        let mut track = vec![0f32; frames];
        let mut best = vec![0f32; frames];
        for &p in &phrases {
            for &ci in &all[p].contours {
                let c = &contours[ci];
                for (k, &x) in c.cents.iter().enumerate() {
                    let f = c.start + k;
                    if x > 0.0 && f < frames && c.salience[k] > best[f] {
                        best[f] = c.salience[k];
                        track[f] = x;
                    }
                }
            }
        }
        Self { phrases, track }
    }

    /// Frames with a pitch.
    pub fn active(&self) -> usize {
        self.track.iter().filter(|&&x| x > 0.0).count()
    }

    /// Median sung pitch, cents.
    pub fn median_cents(&self) -> f32 {
        let v: Vec<f32> = self.track.iter().copied().filter(|&x| x > 0.0).collect();
        median_of(&v)
    }

    fn weighted(&self, all: &[Phrase], f: impl Fn(&Phrase) -> f32) -> f32 {
        let (mut s, mut w) = (0f32, 0f32);
        for &p in &self.phrases {
            s += all[p].weight * f(&all[p]);
            w += all[p].weight;
        }
        if w > 0.0 { s / w } else { 0.0 }
    }

    /// Mean level, dB.
    pub fn level(&self, all: &[Phrase]) -> f32 {
        self.weighted(all, |p| p.level_db)
    }

    /// Mean pan.
    pub fn pan(&self, all: &[Phrase]) -> f32 {
        self.weighted(all, |p| p.pan)
    }

    fn tilt(&self, all: &[Phrase]) -> f32 {
        self.weighted(all, |p| p.tilt)
    }
}

/// Distance between two phrases (pitch, timbre, place, level).
fn phrase_distance(a: &Phrase, b: &Phrase) -> f32 {
    (a.median_cents - b.median_cents).abs() / 900.0
        + (a.tilt - b.tilt).abs() / 7.0
        + (a.pan - b.pan).abs() * 3.0
        + (a.level_db - b.level_db).abs() / 14.0
}

/// Frames where both phrases have a sung pitch.
fn phrase_overlap(a: &Phrase, b: &Phrase, contours: &[Contour]) -> f32 {
    if a.end <= b.start || b.end <= a.start {
        return 0.0;
    }
    let mut n = 0;
    for &ca in &a.contours {
        for &cb in &b.contours {
            let (x, y) = (&contours[ca], &contours[cb]);
            for f in x.start.max(y.start)..x.end().min(y.end()) {
                if x.at(f).is_some() && y.at(f).is_some() {
                    n += 1;
                }
            }
        }
    }
    n as f32
}

/// Groups phrases into singers and keeps up to `max_voices` of them.
pub(super) fn find_voices(
    phrases: &[Phrase],
    contours: &mut [Contour],
    sp: &Spectra,
    opts: &LayerOptions,
) -> Vec<Voice> {
    let (frames, frame_rate) = (sp.frames, sp.frame_rate);
    let n = phrases.len();
    if n == 0 {
        return Vec::new();
    }
    // Average linkage over phrase pairs weighted by their lengths; singers sing one line at a
    // time, so clusters that overlap a lot never merge.
    let mut dist_sum = vec![0f32; n * n];
    let mut dist_w = vec![0f32; n * n];
    let mut overlap = vec![0f32; n * n];
    for i in 0..n {
        for j in i + 1..n {
            let w = phrases[i].weight * phrases[j].weight;
            let d = phrase_distance(&phrases[i], &phrases[j]);
            let o = phrase_overlap(&phrases[i], &phrases[j], contours);
            for (a, b) in [(i, j), (j, i)] {
                dist_sum[a * n + b] = w * d;
                dist_w[a * n + b] = w;
                overlap[a * n + b] = o;
            }
        }
    }
    let mut members: Vec<Vec<usize>> = (0..n).map(|i| vec![i]).collect();
    let mut voiced: Vec<f32> = phrases.iter().map(|p| p.weight).collect();
    let mut alive = vec![true; n];
    let threshold = 0.85
        + (1.0 - opts.voice_split.clamp(0.0, 1.0)) * 1.4
        + if opts.isolated_stem { 0.6 } else { 0.0 };
    let tolerance = (0.12 * frame_rate) as f32;
    loop {
        let mut best: Option<(f32, usize, usize)> = None;
        for i in (0..n).filter(|&i| alive[i]) {
            for j in (i + 1..n).filter(|&j| alive[j]) {
                let ratio =
                    (overlap[i * n + j] - tolerance).max(0.0) / voiced[i].min(voiced[j]).max(1.0);
                if ratio > 0.35 {
                    continue;
                }
                let d = dist_sum[i * n + j] / dist_w[i * n + j].max(1e-12) + ratio * 1.5;
                if best.is_none_or(|b| d < b.0) {
                    best = Some((d, i, j));
                }
            }
        }
        let Some((d, i, j)) = best else { break };
        if d > threshold {
            break;
        }
        alive[j] = false;
        let moved = std::mem::take(&mut members[j]);
        members[i].extend(moved);
        voiced[i] += voiced[j];
        for k in 0..n {
            if k != i && alive[k] {
                dist_sum[i * n + k] += dist_sum[j * n + k];
                dist_w[i * n + k] += dist_w[j * n + k];
                overlap[i * n + k] += overlap[j * n + k];
                dist_sum[k * n + i] = dist_sum[i * n + k];
                dist_w[k * n + i] = dist_w[i * n + k];
                overlap[k * n + i] = overlap[i * n + k];
            }
        }
    }
    let mut voices: Vec<Voice> = members
        .into_iter()
        .filter(|m| !m.is_empty())
        .map(|m| Voice::build(m, phrases, contours, frames))
        .collect();
    voices.sort_by_key(|v| std::cmp::Reverse(v.active()));

    fold_partial_trails(&mut voices, phrases, contours, frames, frame_rate);
    drop_undertone_ghosts(&mut voices, phrases, contours, sp);

    // Keep long enough singers, up to the limit.
    let min_frames = (1.0 * frame_rate) as usize;
    let mut kept: Vec<Voice> = Vec::new();
    for v in voices {
        let dur = v.active();
        if v.tilt(phrases) < -11.5 && (dur as f64) < 3.0 * frame_rate {
            continue;
        }
        if dur < min_frames || kept.len() >= opts.max_voices {
            continue;
        }
        // A line that comes back exactly, loop after loop, is a sample in the beat: it joins
        // the music bed. Sung lines get more benefit of the doubt.
        let (share, copies) = loop_copy_share(&v, sp);
        // Where a sung line covers part of the loop, its copies stop matching there; most of
        // the cluster's phrases being copies still gives the loop away.
        let copy_phrases = v
            .phrases
            .iter()
            .filter(|&&p| {
                let span = phrases[p].start..phrases[p].end;
                let n = span.clone().filter(|&f| v.track[f] > 0.0).count() / 2;
                let c = copies.iter().filter(|f| span.contains(f)).count();
                n >= 4 && 2 * c >= n
            })
            .count();
        let mostly_copies = 2 * copy_phrases > v.phrases.len();
        if share >= 0.36
            && (mean_vocal_score(&v, phrases, contours) < 0.85 || share >= 0.4 || mostly_copies)
        {
            for &p in &v.phrases {
                for &c in &phrases[p].contours {
                    contours[c].vocal = false;
                }
            }
            continue;
        }
        kept.push(v);
    }
    merge_streams(&mut kept, phrases, frames, frame_rate);
    kept
}

/// A quieter, darker cluster sitting an octave or more above another one most of the time is
/// that singer's upper partials: fold it into the lower singer.
fn fold_partial_trails(
    voices: &mut Vec<Voice>,
    phrases: &[Phrase],
    contours: &mut [Contour],
    frames: usize,
    frame_rate: f64,
) {
    let reach = (0.3 * frame_rate).round() as usize;
    loop {
        let mut action: Option<(usize, usize, f32)> = None;
        'search: for hi in 0..voices.len() {
            let hi_pitch = voices[hi].median_cents();
            let lows: Vec<usize> = (0..voices.len())
                .filter(|&lo| lo != hi && hi_pitch - voices[lo].median_cents() >= 700.0)
                .collect();
            if lows.is_empty() {
                continue;
            }
            // Low activity, widened by the reach, per low cluster.
            let mut counts = vec![0usize; lows.len()];
            let mut any = 0usize;
            let active_hi: Vec<usize> =
                (0..frames).filter(|&f| voices[hi].track[f] > 0.0).collect();
            for &f in &active_hi {
                let lo_f = f.saturating_sub(reach);
                let hi_f = (f + reach).min(frames - 1);
                let mut hit_any = false;
                for (k, &lo) in lows.iter().enumerate() {
                    if voices[lo].track[lo_f..=hi_f].iter().any(|&x| x > 0.0) {
                        counts[k] += 1;
                        hit_any = true;
                    }
                }
                if hit_any {
                    any += 1;
                }
            }
            if (any as f32) < 0.6 * active_hi.len() as f32 {
                continue;
            }
            let Some((k, _)) = counts.iter().enumerate().max_by_key(|e| e.1) else {
                continue;
            };
            let lo = lows[k];
            let drop = voices[lo].level(phrases) - voices[hi].level(phrases);
            let steeper = voices[hi].tilt(phrases) < voices[lo].tilt(phrases) - 1.0;
            if drop >= 8.0 || (drop >= 4.0 && steeper) {
                let interval = hi_pitch - voices[lo].median_cents();
                let ratio = (interval / 1200.0).exp2().round().max(1.0);
                action = Some((hi, lo, 1200.0 * ratio.log2()));
                break 'search;
            }
        }
        let Some((hi, lo, shift)) = action else { break };
        for &p in &voices[hi].phrases {
            for &c in &phrases[p].contours {
                for x in contours[c].cents.iter_mut().filter(|x| **x > 0.0) {
                    *x -= shift;
                }
                contours[c].median_cents -= shift;
            }
        }
        let mut merged = voices[lo].phrases.clone();
        merged.extend(voices[hi].phrases.iter().copied());
        voices[lo] = Voice::build(merged, phrases, contours, frames);
        voices.remove(hi);
    }
}

/// A cluster that sings only while a longer singer does, one or two octaves or a twelfth below it
/// note for note, is a pitch read off that singer's partials, not a second singer: its
/// contours stop counting as sung and the cluster is dropped. A frame whose shared partials
/// sit elsewhere in the panorama than its own is a singer of its own there, not a reading.
fn drop_undertone_ghosts(
    voices: &mut Vec<Voice>,
    phrases: &[Phrase],
    contours: &mut [Contour],
    sp: &Spectra,
) {
    let reach = (0.05 * sp.frame_rate).round().max(1.0) as usize;
    let under_at = |f: usize, x: f32, y: f32, ks: &[(f32, usize)]| {
        ks.iter().any(|&(k, every)| {
            (y - x - k).abs() < 100.0 && !shared_partials_apart(sp, f, hz_of_cents(x), every)
        })
    };
    let whole = [(1200.0, 2), (1902.0, 3), (2400.0, 4)];
    let part = [(702.0, 3), (1200.0, 2), (1902.0, 3), (2400.0, 4)];
    let mut ghost = vec![false; voices.len()];
    for lo in 0..voices.len() {
        let lo_frames: Vec<usize> = (0..voices[lo].track.len())
            .filter(|&f| voices[lo].track[f] > 0.0)
            .collect();
        if lo_frames.is_empty() {
            continue;
        }
        for hi in (0..voices.len()).filter(|&hi| hi != lo && !ghost[hi]) {
            if voices[hi].active() < lo_frames.len() {
                continue;
            }
            let track = &voices[hi].track;
            let under = lo_frames
                .iter()
                .filter(|&&f| {
                    let x = voices[lo].track[f];
                    let (a, b) = (f.saturating_sub(reach), (f + reach).min(track.len() - 1));
                    track[a..=b]
                        .iter()
                        .any(|&y| y > 0.0 && under_at(f, x, y, &whole))
                })
                .count();
            if under as f32 >= 0.5 * lo_frames.len() as f32 {
                ghost[lo] = true;
                break;
            }
        }
    }
    let mut k = 0;
    voices.retain(|v| {
        let keep = !ghost[k];
        k += 1;
        if !keep {
            for &p in &v.phrases {
                for &c in &phrases[p].contours {
                    contours[c].vocal = false;
                }
            }
        }
        keep
    });
    // The same, phrase by phrase: a short line read off another singer's partials can join a
    // real singer's cluster by register.
    let frames = voices.first().map_or(0, |v| v.track.len());
    for lo in 0..voices.len() {
        let mut dropped = Vec::new();
        for &p in &voices[lo].phrases {
            let (mut n, mut under) = (0usize, 0usize);
            for &ci in &phrases[p].contours {
                let c = &contours[ci];
                for (k, &x) in c.cents.iter().enumerate() {
                    let f = c.start + k;
                    if x <= 0.0 || f >= frames {
                        continue;
                    }
                    n += 1;
                    let (a, b) = (f.saturating_sub(reach), (f + reach).min(frames - 1));
                    let hit = (0..voices.len()).filter(|&hi| hi != lo).any(|hi| {
                        voices[hi].track[a..=b]
                            .iter()
                            .any(|&y| y > 0.0 && under_at(f, x, y, &part))
                    });
                    if hit {
                        under += 1;
                    }
                }
            }
            if n > 0 && under as f32 >= 0.5 * n as f32 {
                dropped.push(p);
            }
        }
        if dropped.is_empty() || dropped.len() == voices[lo].phrases.len() {
            continue;
        }
        for &p in &dropped {
            for &c in &phrases[p].contours {
                contours[c].vocal = false;
            }
        }
        let kept: Vec<usize> = voices[lo]
            .phrases
            .iter()
            .copied()
            .filter(|p| !dropped.contains(p))
            .collect();
        voices[lo] = Voice::build(kept, phrases, contours, frames);
    }
}

/// Merges singers that are one voice: duplicates of the same line, one line whose notes were
/// dealt out between two clusters (where another singer covered part of it), or the same
/// register and place taking turns.
fn merge_streams(voices: &mut Vec<Voice>, phrases: &[Phrase], frames: usize, frame_rate: f64) {
    let reach = (0.1 * frame_rate).round().max(1.0) as usize;
    loop {
        let mut pair = None;
        'outer: for i in 0..voices.len() {
            for j in i + 1..voices.len() {
                let (a, b) = (&voices[i], &voices[j]);
                let mut diffs = Vec::new();
                for f in 0..frames {
                    if a.track[f] > 0.0 && b.track[f] > 0.0 {
                        diffs.push((a.track[f] - b.track[f]).abs());
                    }
                }
                let pan_gap = (a.pan(phrases) - b.pan(phrases)).abs();
                let same_sound = pan_gap < 0.1 && (a.tilt(phrases) - b.tilt(phrases)).abs() < 2.5;
                // Where a low line's notes change, its old note can linger as a contour of its
                // own under the new one, up to a minor third away: in one place and timbre that
                // is still one line.
                let near = if same_sound { 400.0 } else { 250.0 };
                let duplicate = diffs.len() > 10 && median_of(&diffs) < near;
                let shorter = a.active().min(b.active()) as f32;
                // Taking turns: the same register and place, or one place and timbre over
                // a singer's range (an octave and a bit). Notes doubled by chord instruments
                // elsewhere in the panorama pull a singer's place toward them by a quarter or
                // so, so the same register allows that much.
                let interval = (a.median_cents() - b.median_cents()).abs();
                let turns = ((interval < 500.0 && pan_gap < 0.3)
                    || (interval < 1300.0 && same_sound))
                    && (diffs.len() as f32) < 0.25 * shorter;
                let (short, long) = if a.active() <= b.active() {
                    (a, b)
                } else {
                    (b, a)
                };
                let dealt = (0..frames)
                    .filter(|&f| short.track[f] > 0.0)
                    .filter(|&f| {
                        let x = short.track[f];
                        let (lo, hi) = (f.saturating_sub(reach), (f + reach).min(frames - 1));
                        long.track[lo..=hi]
                            .iter()
                            .any(|&y| y > 0.0 && (y - x).abs() < 150.0)
                    })
                    .count();
                let interleaved = shorter > 0.0 && dealt as f32 >= 0.5 * shorter;
                // A line in the same place that keeps sitting a fifth, an octave, a twelfth
                // or two octaves under a singer is that singer read low where its partials
                // win (a fifth under: every other partial of the singer is one of its own).
                let under = (0..frames)
                    .filter(|&f| short.track[f] > 0.0)
                    .filter(|&f| {
                        let x = short.track[f];
                        let (lo, hi) = (f.saturating_sub(reach), (f + reach).min(frames - 1));
                        long.track[lo..=hi].iter().any(|&y| {
                            y > 0.0
                                && [702.0, 1200.0, 1902.0, 2400.0]
                                    .iter()
                                    .any(|k| (y - x - k).abs() < 100.0)
                        })
                    })
                    .count();
                let read_low = pan_gap < 0.15 && shorter > 0.0 && under as f32 >= 0.4 * shorter;
                if duplicate || interleaved || turns || read_low {
                    pair = Some((i, j));
                    break 'outer;
                }
            }
        }
        let Some((i, j)) = pair else { break };
        let other = voices.remove(j);
        let v = &mut voices[i];
        v.phrases.extend(other.phrases);
        for (t, o) in v.track.iter_mut().zip(other.track) {
            if *t <= 0.0 {
                *t = o;
            }
        }
    }
}

/// Half-width of a partial in rows at `hz`: a bit over a bin, or a third of a semitone.
fn row_width(sp: &Spectra, hz: f64) -> f64 {
    let bw = (1.2 * sp.bin_hz).max(hz * ((0.35f64 / 12.0).exp2() - 1.0));
    (sp.row_of(hz + bw) - sp.row_of(hz)).max(0.6)
}

/// Paints the harmonic comb of `contour` into `mask` (`[frame * rows + row]`): every partial
/// that stands above its neighbours, as strong as it stands out. With `consonants`, the
/// foreground above 4 kHz joins too (sibilants and breaths).
pub(super) fn add_comb(
    mask: &mut [f32],
    contour: &Contour,
    sp: &Spectra,
    fg: &[f32],
    consonants: bool,
) {
    let rows = sp.rows;
    let top = (0.45 * sp.sample_rate).min(16_000.0).min(10_000.0);
    let high_row = sp.row_index(4000.0);
    for (k, &cents) in contour.cents.iter().enumerate() {
        if cents <= 0.0 {
            continue;
        }
        let f = contour.start + k;
        if f >= sp.frames {
            break;
        }
        let f0 = hz_of_cents(cents);
        let mut h = 1usize;
        loop {
            let hz = f0 * h as f64;
            if hz >= top {
                break;
            }
            let b = sp.bin_of(hz);
            if b + 3 >= sp.bins {
                break;
            }
            let width = row_width(sp, hz);
            if h > 4 && sp.row_of(hz) - sp.row_of(f0 * (h - 1) as f64) < 2.0 * width + 1.0 {
                break;
            }
            let lo = b.saturating_sub(3);
            let mean = (lo..=b + 3).map(|x| sp.db(f, x)).sum::<f32>() / (b + 4 - lo) as f32;
            let strength = ((sp.db(f, b) - mean - 1.0) / 6.0).clamp(0.0, 1.0);
            if strength > 0.0 {
                let rc = sp.row_of(hz);
                let r0 = (rc - width).floor().max(0.0) as usize;
                let r1 = ((rc + width).ceil() as usize).min(rows - 1);
                for r in r0..=r1 {
                    let d = ((r as f64 - rc).abs() / (width + 0.5)) as f32;
                    let v = strength * (1.0 - smooth_step(d));
                    let cell = &mut mask[f * rows + r];
                    *cell = cell.max(v);
                }
            }
            h += 1;
        }
        if consonants {
            for r in high_row..rows {
                let v = 0.6 * ((fg[f * rows + r] - 0.5) / 0.4).clamp(0.0, 1.0);
                let cell = &mut mask[f * rows + r];
                *cell = cell.max(v);
            }
        }
    }
}

/// Lets each cell ring into its neighbours a little: `max(self, 0.6 · max(prev, next))`.
pub(super) fn smooth_time(mask: &mut [f32], frames: usize, rows: usize) {
    let src = mask.to_vec();
    for f in 0..frames {
        for r in 0..rows {
            let prev = if f > 0 { src[(f - 1) * rows + r] } else { 0.0 };
            let next = if f + 1 < frames {
                src[(f + 1) * rows + r]
            } else {
                0.0
            };
            let cell = &mut mask[f * rows + r];
            *cell = cell.max(0.6 * prev.max(next));
        }
    }
}

/// Sorts `ranges` and joins those less than `gap` apart.
pub(super) fn join_segments(mut ranges: Vec<(f64, f64)>, gap: f64) -> Vec<(f64, f64)> {
    ranges.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out: Vec<(f64, f64)> = Vec::new();
    for r in ranges {
        match out.last_mut() {
            Some(last) if r.0 - last.1 <= gap => last.1 = last.1.max(r.1),
            _ => out.push(r),
        }
    }
    out
}

/// Mean vocal score of a voice's contours, weighted by their voiced frames.
fn mean_vocal_score(v: &Voice, phrases: &[Phrase], contours: &[Contour]) -> f32 {
    let (mut s, mut w) = (0f32, 0f32);
    for &p in &v.phrases {
        for &c in &phrases[p].contours {
            let n = contours[c].voiced() as f32;
            s += n * contours[c].vocal_score;
            w += n;
        }
    }
    if w > 0.0 { s / w } else { 0.0 }
}

/// Share of a voice's frames that are exact copies of the same line one or two loop lengths
/// away: same pitch within 8 cents and the same first six partial levels within 3 dB. A sung
/// line never repeats that exactly; a sampled loop in the beat does.
fn loop_copy_share(v: &Voice, sp: &Spectra) -> (f32, Vec<usize>) {
    let frames = v.track.len().min(sp.frames);
    let sampled: Vec<usize> = (0..frames)
        .filter(|&f| v.track[f] > 0.0)
        .step_by(2)
        .collect();
    if sampled.len() < 8 {
        return (0.0, Vec::new());
    }
    let pitch_near = |f: usize, g: i64, tol: f32| -> bool {
        (g - 1..=g + 1).any(|h| {
            usize::try_from(h)
                .ok()
                .filter(|&h| h < frames)
                .is_some_and(|h| v.track[h] > 0.0 && (v.track[h] - v.track[f]).abs() < tol)
        })
    };
    // Lags at which the pitch line comes back, best six at least 0.3 s apart.
    let min_lag = sp.frames_in(1.5);
    let max_lag = (frames / 2).min(sp.frames_in(16.0));
    let mut scored: Vec<(f32, usize)> = (min_lag..=max_lag)
        .map(|lag| {
            let hits = sampled
                .iter()
                .filter(|&&f| {
                    pitch_near(f, f as i64 + lag as i64, 35.0)
                        || pitch_near(f, f as i64 - lag as i64, 35.0)
                })
                .count();
            (hits as f32 / sampled.len() as f32, lag)
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    let apart = sp.frames_in(0.3);
    let mut lags: Vec<usize> = Vec::new();
    for (_, lag) in scored {
        if lags.iter().all(|&l| l.abs_diff(lag) >= apart) {
            lags.push(lag);
            if lags.len() == 6 {
                break;
            }
        }
    }
    // Partial levels of the line at frame f, dB.
    let partials = |f: usize, cents: f32| -> [f32; 6] {
        let hz = hz_of_cents(cents);
        core::array::from_fn(|h| {
            let r = sp.row_index(hz * (h + 1) as f64);
            sp.row_db[f * sp.rows + r]
        })
    };
    let exact = |f: usize, g: usize| -> bool {
        if v.track[g] <= 0.0 || (v.track[g] - v.track[f]).abs() >= 8.0 {
            return false;
        }
        let (a, b) = (partials(f, v.track[f]), partials(g, v.track[g]));
        let top = a.iter().copied().fold(f32::MIN, f32::max);
        let diffs: Vec<f32> = a
            .iter()
            .zip(&b)
            .filter(|(x, _)| **x >= top - 24.0)
            .map(|(x, y)| (x - y).abs())
            .collect();
        !diffs.is_empty() && median_of(&diffs) < 3.0
    };
    let mut best: (f32, Vec<usize>) = (0.0, Vec::new());
    for &lag in &lags {
        let copies: Vec<usize> = sampled
            .iter()
            .copied()
            .filter(|&f| {
                [-2i64, -1, 1, 2].iter().any(|&m| {
                    usize::try_from(f as i64 + m * lag as i64)
                        .ok()
                        .filter(|&g| g < frames)
                        .is_some_and(|g| {
                            (g.saturating_sub(1)..=(g + 1).min(frames - 1)).any(|h| exact(f, h))
                        })
                })
            })
            .collect();
        let share = copies.len() as f32 / sampled.len() as f32;
        if share > best.0 {
            best = (share, copies);
        }
    }
    best
}
