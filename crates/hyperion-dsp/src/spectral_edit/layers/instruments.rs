//! Instruments of the layer finder: the lead melody line, the drum kit, the bass and the
//! music bed (keys, plucked strings, pads), split off what the voices left.

use super::super::smooth_step;
use super::spectra::{Spectra, median_of, percentile};
use crate::random::XorShift32;

/// Non-negative factorisation `V ≈ W·H` under the KL divergence, with multiplicative updates.
/// `v` is `[frame * rows + row]`; `w` is `[row * k + comp]` and comes back with columns that
/// sum to 1; the returned `H` is `[comp * frames + frame]`.
///
/// `W` learns on every `frame_step`-th frame for `learn_iters` iterations (pulled back towards
/// its start by `anchor` after each), then `H` is fitted on all frames for `final_iters`.
#[allow(clippy::too_many_arguments)]
pub(super) fn nmf_kl(
    v: &[f32],
    frames: usize,
    rows: usize,
    w: &mut [f32],
    k: usize,
    learn_iters: usize,
    frame_step: usize,
    final_iters: usize,
    anchor: f32,
) -> Vec<f32> {
    const EPS: f32 = 1e-12;
    normalise_columns(w, rows, k, None);
    let w0 = w.to_vec();
    let learn: Vec<usize> = (0..frames).step_by(frame_step.max(1)).collect();
    let mut wh = vec![0f32; rows];
    let mut ratio = vec![0f32; rows];

    let fit_h =
        |w: &[f32], frames_of: &[usize], h: &mut [f32], wh: &mut [f32], ratio: &mut [f32]| {
            let n = frames_of.len();
            for (fi, &f) in frames_of.iter().enumerate() {
                let col = &v[f * rows..(f + 1) * rows];
                for r in 0..rows {
                    let mut s = 0.0;
                    for c in 0..k {
                        s += w[r * k + c] * h[c * n + fi];
                    }
                    wh[r] = s;
                    ratio[r] = col[r] / (s + EPS);
                }
                for c in 0..k {
                    let mut num = 0.0;
                    for r in 0..rows {
                        num += w[r * k + c] * ratio[r];
                    }
                    h[c * n + fi] *= num;
                }
            }
        };
    let init_h = |frames_of: &[usize]| {
        let n = frames_of.len();
        let mut h = vec![0f32; k * n];
        for (fi, &f) in frames_of.iter().enumerate() {
            let e: f32 = v[f * rows..(f + 1) * rows].iter().sum();
            for c in 0..k {
                h[c * n + fi] = e / k as f32 + 1e-9;
            }
        }
        h
    };

    let n = learn.len();
    let mut h = init_h(&learn);
    let mut num = vec![0f32; rows * k];
    for _ in 0..learn_iters {
        fit_h(w, &learn, &mut h, &mut wh, &mut ratio);
        // W update with the new H.
        num.iter_mut().for_each(|x| *x = 0.0);
        let mut hsum = vec![0f32; k];
        for (fi, &f) in learn.iter().enumerate() {
            let col = &v[f * rows..(f + 1) * rows];
            for r in 0..rows {
                let mut s = 0.0;
                for c in 0..k {
                    s += w[r * k + c] * h[c * n + fi];
                }
                let q = col[r] / (s + EPS);
                for c in 0..k {
                    num[r * k + c] += h[c * n + fi] * q;
                }
            }
            for (c, hs) in hsum.iter_mut().enumerate() {
                *hs += h[c * n + fi];
            }
        }
        for r in 0..rows {
            for c in 0..k {
                w[r * k + c] *= num[r * k + c] / (hsum[c] + EPS);
            }
        }
        normalise_columns(w, rows, k, Some((&mut h, n)));
        if anchor > 0.0 {
            for (x, x0) in w.iter_mut().zip(&w0) {
                *x = (1.0 - anchor) * *x + anchor * x0;
            }
        }
    }
    let all: Vec<usize> = (0..frames).collect();
    let mut h = init_h(&all);
    for _ in 0..final_iters {
        fit_h(w, &all, &mut h, &mut wh, &mut ratio);
    }
    h
}

/// Scales each column of `w` to sum 1, moving the scale into the matching row of `h`.
fn normalise_columns(w: &mut [f32], rows: usize, k: usize, h: Option<(&mut [f32], usize)>) {
    let mut sums = vec![0f32; k];
    for r in 0..rows {
        for (c, s) in sums.iter_mut().enumerate() {
            *s += w[r * k + c];
        }
    }
    for r in 0..rows {
        for c in 0..k {
            if sums[c] > 0.0 {
                w[r * k + c] /= sums[c];
            }
        }
    }
    if let Some((h, n)) = h {
        for c in 0..k {
            for x in &mut h[c * n..(c + 1) * n] {
                *x *= sums[c];
            }
        }
    }
}

/// One onset found on an activation curve.
#[derive(Debug, Clone, Copy)]
pub(super) struct Hit {
    pub peak: usize,
    pub onset: usize,
    pub end: usize,
    pub attack: f64,
    pub decay: f64,
}

/// Onsets of `act`: local maxima (±2 frames) at least `rel` of its 97th percentile and well
/// above the frames just before, at least 3 frames apart, each with its onset and end.
pub(super) fn find_hits(act: &[f32], frame_rate: f64, rel: f32) -> Vec<Hit> {
    let n = act.len();
    if n < 5 {
        return Vec::new();
    }
    let mut sorted = act.to_vec();
    let top = percentile(&mut sorted, 0.97);
    if top <= 0.0 {
        return Vec::new();
    }
    let back = (0.3 * frame_rate).round() as usize;
    let forward = (3.0 * frame_rate).round() as usize;
    let mut hits: Vec<Hit> = Vec::new();
    for f in 0..n {
        let x = act[f];
        if x < rel * top {
            continue;
        }
        let lo = f.saturating_sub(2);
        let hi = (f + 2).min(n - 1);
        if act[lo..=hi].iter().any(|&y| y > x) {
            continue;
        }
        let prev_min = act[f.saturating_sub(4)..f]
            .iter()
            .copied()
            .fold(f32::INFINITY, f32::min);
        let prev_min = if prev_min.is_finite() { prev_min } else { 0.0 };
        if x < 1.8 * prev_min + 0.02 * top {
            continue;
        }
        if hits.last().is_some_and(|h| f - h.peak < 3) {
            continue;
        }
        let mut onset = f;
        while onset > 0
            && f - onset < back
            && act[onset - 1] < act[onset]
            && act[onset - 1] > 0.3 * x
        {
            onset -= 1;
        }
        onset = onset.saturating_sub(1);
        let mut end = f;
        while end + 1 < n && end - f < forward && act[end + 1] > 0.35 * x {
            end += 1;
        }
        hits.push(Hit {
            peak: f,
            onset,
            end,
            attack: (f - onset) as f64 / frame_rate,
            decay: (end - f) as f64 / frame_rate,
        });
    }
    for i in 0..hits.len().saturating_sub(1) {
        if hits[i].end >= hits[i + 1].onset {
            let gap = (hits[i + 1].peak - hits[i].peak) as f64 / frame_rate + 0.25;
            hits[i].decay = hits[i].decay.max(gap);
        }
    }
    hits
}

/// Share of the remaining (non-voice) part that goes to the drums, the bass and the rest,
/// each `[frame * rows + row]`.
pub(super) struct Split {
    pub drums: Vec<f32>,
    pub bass: Vec<f32>,
    pub music: Vec<f32>,
}

/// Splits the remainder by a harmonic/percussive estimate on the row grid (median across
/// time against median across frequency) and a low-frequency weight.
pub(super) fn split_rest(sp: &Spectra, rest: &[f32], drum_stem: bool) -> Split {
    let (frames, rows) = (sp.frames, sp.rows);
    let tr = sp.frames_in(0.1).max(4);
    let fr = 10;
    let mut drums = vec![0f32; frames * rows];
    let mut bass = vec![0f32; frames * rows];
    let mut music = vec![0f32; frames * rows];
    let mut buf = Vec::with_capacity(2 * tr.max(fr) + 1);
    let low_row = sp.row_of(120.0);
    let high_row = sp.row_of(250.0);
    for f in 0..frames {
        for r in 0..rows {
            let i = f * rows + r;
            buf.clear();
            buf.extend(
                (f.saturating_sub(tr)..=(f + tr).min(frames - 1)).map(|g| sp.row_db[g * rows + r]),
            );
            let h_db = percentile(&mut buf, 0.5);
            buf.clear();
            buf.extend(
                (r.saturating_sub(fr)..=(r + fr).min(rows - 1)).map(|q| sp.row_db[f * rows + q]),
            );
            let p_db = percentile(&mut buf, 0.5);
            let h = 10f32.powf(h_db / 10.0);
            let p = 10f32.powf(p_db / 10.0);
            let perc = p * p / (h * h + p * p + 1e-30);
            let low = if (r as f64) <= low_row {
                1.0
            } else if (r as f64) >= high_row {
                0.0
            } else {
                (1.0 - (r as f64 - low_row) / (high_row - low_row)) as f32
            };
            let perc_w = perc.powf(1.4) * (1.0 - 0.4 * low);
            let rem = rest[i];
            if drum_stem {
                drums[i] = rem;
            } else {
                drums[i] = rem * perc_w;
                bass[i] = rem * (1.0 - perc_w) * low;
                music[i] = (rem - drums[i] - bass[i]).max(0.0);
            }
        }
    }
    Split { drums, bass, music }
}

/// Gaussian bump over log frequency.
fn bump(hz: f64, centre: f64, width_oct: f64) -> f64 {
    let d = (hz / centre).log2() / width_oct;
    (-0.5 * d * d).exp()
}

/// Rising ramp between `a` and `b` Hz.
fn ramp(hz: f64, a: f64, b: f64) -> f64 {
    f64::from(smooth_step(((hz - a) / (b - a)) as f32))
}

/// Linear power of every cell weighted by `mask`.
fn weighted_power(sp: &Spectra, mask: &[f32]) -> Vec<f32> {
    mask.iter()
        .zip(&sp.row_db)
        .map(|(m, d)| m * 10f32.powf(d / 10.0))
        .collect()
}

/// One instrument part found by the factorisation.
pub(super) struct Part {
    pub mask: Vec<f32>,
    pub hits: Vec<Hit>,
    /// 0 kick, 1 snare, 2 hats, 3 percussion for drums; 0 piano, 1 guitar, 2 pad for music.
    pub class: usize,
    pub energy_share: f32,
    pub segments: Vec<(f64, f64)>,
}

/// `W·H` of the components in `comps` at `(frame, row)`.
fn component_sum(
    w: &[f32],
    h: &[f32],
    k: usize,
    frames: usize,
    comps: &[usize],
    f: usize,
    r: usize,
) -> f32 {
    comps
        .iter()
        .map(|&c| w[r * k + c] * h[c * frames + f])
        .sum()
}

/// Splits the drum share into kick, snare, hats and percussion with a six-template
/// factorisation. Low, sustained components are bass that leaked in; their share moves to
/// `bass`. Returns the classes that hit at least twice.
pub(super) fn drum_parts(
    sp: &Spectra,
    drums: &mut [f32],
    bass: &mut [f32],
    drum_stem: bool,
) -> Vec<Part> {
    let (frames, rows) = (sp.frames, sp.rows);
    let mut v = weighted_power(sp, drums);
    let total: f32 = v.iter().sum();
    // What the percussive estimate leaves on steady pitched sound (the quiet cells between
    // the partials of a held tone) is not a drum: below 2 % of the file's power there are no
    // drums to name, and the cells stay with the rest.
    let whole: f32 = sp.row_db.iter().map(|d| 10f32.powf(d / 10.0)).sum();
    if total <= 0.02 * whole || frames < 5 {
        return Vec::new();
    }
    // A whole drum stem keeps the kick's low end, which outweighs the rest by orders of
    // magnitude and pulls every component to it; factorise magnitudes there instead.
    if drum_stem {
        for x in &mut v {
            *x = x.sqrt();
        }
    }
    const K: usize = 6;
    let mut w = vec![0f32; rows * K];
    for r in 0..rows {
        let hz = sp.hz_of(r as f64);
        let t = [
            bump(hz, 60.0, 0.6) + 0.02,
            0.8 * bump(hz, 200.0, 0.45)
                + 0.35 * ramp(hz, 800.0, 2000.0) * (1.0 - 0.5 * ramp(hz, 8000.0, 18_000.0))
                + 0.02,
            ramp(hz, 6000.0, 11_000.0) * (1.0 - 0.3 * ramp(hz, 16_000.0, 20_000.0)) + 0.003,
            0.8 * ramp(hz, 3000.0, 6000.0) + 0.01,
            bump(hz, 150.0, 0.6) + 0.15 * bump(hz, 1200.0, 1.0) + 0.02,
            bump(hz, 1500.0, 0.6) + 0.02,
        ];
        for (c, x) in t.iter().enumerate() {
            w[r * K + c] = *x as f32;
        }
    }
    let mut h = nmf_kl(&v, frames, rows, &mut w, K, 40, 3, 20, 0.3);

    // Classify each component by where its spectrum sits and how it sustains.
    let band = |c: usize, lo: f64, hi: f64, w: &[f32]| -> f32 {
        (0..rows)
            .filter(|&r| (lo..hi).contains(&sp.hz_of(r as f64)))
            .map(|r| w[r * K + c])
            .sum()
    };
    let sustain = |c: usize| -> f32 {
        let mut a = h[c * frames..(c + 1) * frames].to_vec();
        let p95 = percentile(&mut a, 0.95);
        let med = percentile(&mut a, 0.5);
        if p95 > 0.0 { med / p95 } else { 0.0 }
    };
    let classify = |lo: f32, hi: f32, bright: f32, lo_t: f32, bright_t: f32| -> usize {
        if lo > lo_t {
            0
        } else if hi > 0.5 {
            2
        } else if bright > bright_t && (bright_t < 0.2 || lo < 0.3) {
            1
        } else {
            3
        }
    };
    let mut class = [3usize; K];
    for (c, cl) in class.iter_mut().enumerate() {
        let lo = band(c, 0.0, 150.0, &w);
        let hi = band(c, 5000.0, f64::INFINITY, &w);
        let bright = band(c, 1000.0, 9000.0, &w);
        *cl = classify(lo, hi, bright, 0.45, 0.25);
        // A drum stem has no bass to leak in: its low ringing is the kick's tail.
        if lo > 0.45 && sustain(c) > 0.3 && !drum_stem {
            *cl = 4;
        }
    }
    // Components that always move together are one drum: classify their sum.
    let mut parent: Vec<usize> = (0..K).collect();
    fn root(p: &mut [usize], mut x: usize) -> usize {
        while p[x] != x {
            p[x] = p[p[x]];
            x = p[x];
        }
        x
    }
    for a in 0..K {
        for b in a + 1..K {
            if class[a] == 4 || class[b] == 4 {
                continue;
            }
            if correlation(
                &h[a * frames..(a + 1) * frames],
                &h[b * frames..(b + 1) * frames],
            ) > 0.75
            {
                let (ra, rb) = (root(&mut parent, a), root(&mut parent, b));
                parent[rb] = ra;
            }
        }
    }
    let energy: Vec<f32> = (0..K)
        .map(|c| {
            let hs: f32 = h[c * frames..(c + 1) * frames].iter().sum();
            hs
        })
        .collect();
    for g in 0..K {
        let members: Vec<usize> = (0..K).filter(|&c| root(&mut parent, c) == g).collect();
        if members.len() < 2 {
            continue;
        }
        let e: f32 = members.iter().map(|&c| energy[c]).sum::<f32>().max(1e-12);
        let mix = |lo: f64, hi: f64| -> f32 {
            members
                .iter()
                .map(|&c| energy[c] / e * band(c, lo, hi, &w))
                .sum()
        };
        let cl = classify(
            mix(0.0, 150.0),
            mix(5000.0, f64::INFINITY),
            mix(1000.0, 9000.0),
            0.6,
            0.12,
        );
        for &c in &members {
            class[c] = cl;
        }
    }
    // Classes with almost no energy join the class of the nearest kept component.
    let e_total: f32 = energy.iter().sum::<f32>().max(1e-12);
    let centroid = |c: usize| -> f64 {
        let (mut s, mut n) = (0f64, 0f64);
        for r in 0..rows {
            let x = f64::from(w[r * K + c]);
            s += x * sp.hz_of(r as f64).log2();
            n += x;
        }
        if n > 0.0 { s / n } else { 0.0 }
    };
    for cl in 0..4 {
        let e: f32 = (0..K).filter(|&c| class[c] == cl).map(|c| energy[c]).sum();
        if e > 0.0 && e < 0.003 * e_total {
            for c in (0..K).filter(|&c| class[c] == cl).collect::<Vec<_>>() {
                let target = (0..K)
                    .filter(|&o| class[o] != cl && class[o] < 4)
                    .min_by(|&a, &b| {
                        (centroid(a) - centroid(c))
                            .abs()
                            .total_cmp(&(centroid(b) - centroid(c)).abs())
                    });
                if let Some(t) = target {
                    class[c] = class[t];
                }
            }
        }
    }
    // Percussion that always lands with the snare is the snare.
    let comp_hits: Vec<Vec<Hit>> = (0..K)
        .map(|c| find_hits(&h[c * frames..(c + 1) * frames], sp.frame_rate, 0.25))
        .collect();
    for c in 0..K {
        if class[c] != 3 || comp_hits[c].is_empty() {
            continue;
        }
        let snare_peaks: Vec<usize> = (0..K)
            .filter(|&o| class[o] == 1)
            .flat_map(|o| comp_hits[o].iter().map(|h| h.peak))
            .collect();
        let with = comp_hits[c]
            .iter()
            .filter(|h| snare_peaks.iter().any(|&p| p.abs_diff(h.peak) <= 1))
            .count();
        if with as f32 >= 0.8 * comp_hits[c].len() as f32 {
            class[c] = 1;
        }
    }

    let mut class = class.to_vec();
    let mut k = K;
    if drum_stem
        && let Some((w2, h2, class2)) = refit_kick_and_snare(&v, sp, &w, &class, &comp_hits)
    {
        k = class2.len();
        (w, h, class) = (w2, h2, class2);
    }

    // Power shares per class, then move the leaked bass out of the drums.
    let groups: Vec<Vec<usize>> = (0..5)
        .map(|cl| (0..k).filter(|&c| class[c] == cl).collect())
        .collect();
    let mut shares = vec![vec![0f32; frames * rows]; 5];
    for f in 0..frames {
        for r in 0..rows {
            let p: Vec<f32> = groups
                .iter()
                .map(|g| {
                    let s = component_sum(&w, &h, k, frames, g, f, r);
                    s * s
                })
                .collect();
            let sum: f32 = p.iter().sum::<f32>() + 1e-30;
            for (cl, s) in shares.iter_mut().enumerate() {
                s[f * rows + r] = p[cl] / sum;
            }
        }
    }
    for i in 0..frames * rows {
        let leak = drums[i] * shares[4][i];
        bass[i] += leak;
        drums[i] -= leak;
        let kept = 1.0 - shares[4][i];
        for s in shares.iter_mut().take(4) {
            s[i] = if kept > 1e-6 { s[i] / kept } else { 0.0 };
        }
    }

    let mut parts = Vec::new();
    for (cl, group) in groups.iter().enumerate().take(4) {
        if group.is_empty() {
            continue;
        }
        let mut act = vec![0f32; frames];
        for &c in group {
            for (a, x) in act.iter_mut().zip(&h[c * frames..(c + 1) * frames]) {
                *a += x;
            }
        }
        let hits = find_hits(&act, sp.frame_rate, 0.25);
        if hits.len() < 2 {
            continue;
        }
        let mask: Vec<f32> = drums.iter().zip(&shares[cl]).map(|(d, s)| d * s).collect();
        let segments = hits
            .iter()
            .map(|h| {
                let end = h.end.min(h.onset + sp.frames_in(0.4)).max(h.onset + 1);
                (sp.seconds(h.onset as f64), sp.seconds(end as f64))
            })
            .collect();
        parts.push(Part {
            mask,
            hits,
            class: cl,
            energy_share: 0.0,
            segments: super::voices::join_segments(segments, 0.0),
        });
    }
    parts
}

/// In a drum stem the snare usually lands on a kick hit, and a template that starts between
/// the two takes the snare's body together with the top of the kick's sweep. Their spectra
/// are learned from the hits instead: the kick from its hits without a snare, the snare from
/// its hits less that kick. `H` is then fitted again with those two and the cymbal and
/// percussion components kept as they were. `None` without two of each kind of hit.
fn refit_kick_and_snare(
    v: &[f32],
    sp: &Spectra,
    w: &[f32],
    class: &[usize],
    comp_hits: &[Vec<Hit>],
) -> Option<(Vec<f32>, Vec<f32>, Vec<usize>)> {
    let (frames, rows) = (sp.frames, sp.rows);
    let k = class.len();
    let peaks = |cl: usize| -> Vec<usize> {
        let mut p: Vec<usize> = (0..k)
            .filter(|&c| class[c] == cl)
            .flat_map(|c| comp_hits[c].iter().map(|x| x.peak))
            .collect();
        p.sort_unstable();
        p.dedup_by(|a, b| a.abs_diff(*b) <= 1);
        p
    };
    let (kicks, snares) = (peaks(0), peaks(1));
    let kick_only: Vec<usize> = kicks
        .iter()
        .copied()
        .filter(|&p| !snares.iter().any(|&q| q.abs_diff(p) <= 2))
        .collect();
    if kick_only.len() < 2 || snares.len() < 2 {
        return None;
    }
    // Mean spectrum over the first frames of the given hits.
    let mean = |at: &[usize]| -> Vec<f32> {
        let mut m = vec![0f32; rows];
        let mut n = 0f32;
        for &p in at {
            for f in p..(p + 3).min(frames) {
                for (x, y) in m.iter_mut().zip(&v[f * rows..(f + 1) * rows]) {
                    *x += y;
                }
                n += 1.0;
            }
        }
        m.iter_mut().for_each(|x| *x /= n.max(1.0));
        m
    };
    let kick = mean(&kick_only);
    let both = mean(&snares);
    // Rows where the kick alone is near what the two give are the kick's, whatever its hits
    // differ by from one to the next.
    let snare: Vec<f32> = both
        .iter()
        .zip(&kick)
        .map(|(&b, &k)| if b > 2.0 * k { b - k } else { 0.0 })
        .collect();
    let peak = snare.iter().copied().fold(0.0, f32::max);
    if peak <= 0.0 {
        return None;
    }
    let keep: Vec<usize> = (0..k).filter(|&c| matches!(class[c], 2 | 3)).collect();
    let k2 = 2 + keep.len();
    let mut w2 = vec![0f32; rows * k2];
    let kick_peak = kick.iter().copied().fold(0.0, f32::max);
    for r in 0..rows {
        w2[r * k2] = kick[r] + 1e-3 * kick_peak;
        w2[r * k2 + 1] = snare[r] + 1e-3 * peak;
        for (j, &c) in keep.iter().enumerate() {
            w2[r * k2 + 2 + j] = w[r * k + c];
        }
    }
    let h2 = nmf_kl(v, frames, rows, &mut w2, k2, 0, 1, 40, 0.0);
    let mut class2 = vec![0, 1];
    class2.extend(keep.iter().map(|&c| class[c]));
    Some((w2, h2, class2))
}

/// Two activation curves of one sound: they move together over time, or both hold steady
/// (spread under a fifth of their mean, where a correlation means nothing).
fn same_source(a: &[f32], b: &[f32]) -> bool {
    let steady = |v: &[f32]| {
        let n = v.len().max(1) as f32;
        let mean = v.iter().sum::<f32>() / n;
        let var = v.iter().map(|x| (x - mean) * (x - mean)).sum::<f32>() / n;
        mean > 0.0 && var.sqrt() < 0.2 * mean
    };
    (steady(a) && steady(b)) || correlation(a, b) > 0.85
}

/// Pearson correlation of two curves.
fn correlation(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().max(1) as f32;
    let ma = a.iter().sum::<f32>() / n;
    let mb = b.iter().sum::<f32>() / n;
    let (mut sab, mut saa, mut sbb) = (0f32, 0f32, 0f32);
    for (x, y) in a.iter().zip(b) {
        let (dx, dy) = (x - ma, y - mb);
        sab += dx * dy;
        saa += dx * dx;
        sbb += dy * dy;
    }
    if saa > 0.0 && sbb > 0.0 {
        sab / (saa * sbb).sqrt()
    } else {
        0.0
    }
}

/// Splits the music bed into struck keys, plucked strings and held pads with an eight-part
/// factorisation, keeping classes with at least 6 % of its energy.
pub(super) fn music_parts(sp: &Spectra, music: &[f32]) -> Vec<Part> {
    let (frames, rows) = (sp.frames, sp.rows);
    let v = weighted_power(sp, music);
    let total: f32 = v.iter().sum();
    if total <= 0.0 || frames < 5 {
        return Vec::new();
    }
    const K: usize = 8;
    let mut rng = XorShift32::new(97);
    let mut w = vec![0f32; rows * K];
    let (lo, hi) = (90f64.log2(), 5000f64.log2());
    for c in 0..K {
        let centre = lo + (c as f64 + 0.5) / K as f64 * (hi - lo);
        for r in 0..rows {
            let d = (sp.hz_of(r as f64).log2() - centre) / 1.6;
            let jitter = 1.0 + 0.5 * f64::from(rng.next_bipolar());
            w[r * K + c] = ((-0.5 * d * d).exp() * jitter + 0.05) as f32;
        }
    }
    let h = nmf_kl(&v, frames, rows, &mut w, K, 50, 2, 20, 0.0);

    // Energy of each component in the model.
    let energy: Vec<f32> = (0..K)
        .map(|c| h[c * frames..(c + 1) * frames].iter().sum())
        .collect();
    let e_total = energy.iter().sum::<f32>().max(1e-12);
    let seconds = frames as f64 / sp.frame_rate;
    let mut class = [usize::MAX; K];
    for c in 0..K {
        if energy[c] < 0.04 * e_total {
            continue;
        }
        let act = &h[c * frames..(c + 1) * frames];
        let hits = find_hits(act, sp.frame_rate, 0.2);
        let rate = hits.len() as f64 / seconds.max(1e-9);
        let mut a = act.to_vec();
        let p95 = percentile(&mut a, 0.95);
        let sustain = if p95 > 0.0 {
            percentile(&mut a, 0.5) / p95
        } else {
            0.0
        };
        let attack = median_of(&hits.iter().map(|h| h.attack as f32).collect::<Vec<_>>());
        let decay = median_of(&hits.iter().map(|h| h.decay as f32).collect::<Vec<_>>());
        class[c] = if rate < 0.3 || sustain > 0.5 || attack > 0.09 {
            2
        } else if decay >= 0.45 {
            0
        } else {
            1
        };
    }
    // One group per class, with its activation over time.
    let activation = |group: &[usize]| {
        let mut act = vec![0f32; frames];
        for &c in group {
            for (a, x) in act.iter_mut().zip(&h[c * frames..(c + 1) * frames]) {
                *a += x;
            }
        }
        act
    };
    let mut groups: Vec<(usize, Vec<usize>, f32)> = Vec::new();
    for cl in 0..3 {
        let group: Vec<usize> = (0..K).filter(|&c| class[c] == cl).collect();
        let share: f32 = group.iter().map(|&c| energy[c]).sum::<f32>() / e_total;
        if !group.is_empty() && share >= 0.06 {
            groups.push((cl, group, share));
        }
    }
    // Groups that rise and fall together are one sound split by the model (a single tone
    // would otherwise read as keys plus guitar): they become one part, named after the
    // larger one.
    'merge: loop {
        for i in 0..groups.len() {
            for j in i + 1..groups.len() {
                if same_source(&activation(&groups[i].1), &activation(&groups[j].1)) {
                    let (cl_j, comps_j, share_j) = groups.remove(j);
                    let gi = &mut groups[i];
                    if share_j > gi.2 {
                        gi.0 = cl_j;
                    }
                    gi.1.extend(comps_j);
                    gi.2 += share_j;
                    continue 'merge;
                }
            }
        }
        break;
    }
    let mut parts = Vec::new();
    for (cl, group, share) in groups {
        let all: Vec<usize> = (0..K).collect();
        let mut mask = vec![0f32; frames * rows];
        for f in 0..frames {
            for r in 0..rows {
                let s = component_sum(&w, &h, K, frames, &group, f, r);
                let t = component_sum(&w, &h, K, frames, &all, f, r) + 1e-30;
                mask[f * rows + r] = music[f * rows + r] * s / t;
            }
        }
        let act = activation(&group);
        let mut sorted = act.clone();
        let gate = 0.15 * percentile(&mut sorted, 0.95);
        let mut ranges = Vec::new();
        let mut start = None;
        for (f, &x) in act.iter().enumerate() {
            match (x > gate, start) {
                (true, None) => start = Some(f),
                (false, Some(s)) => {
                    ranges.push((sp.seconds(s as f64), sp.seconds(f as f64)));
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(s) = start {
            ranges.push((sp.seconds(s as f64), sp.seconds(frames as f64)));
        }
        parts.push(Part {
            mask,
            hits: Vec::new(),
            class: cl,
            energy_share: share,
            segments: super::voices::join_segments(ranges, 0.3),
        });
    }
    parts
}
