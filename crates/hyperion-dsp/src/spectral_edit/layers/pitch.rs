//! Pitched lines of the layer finder: several pitch candidates per frame from harmonic
//! salience, joined into contours, with harmonic ghosts removed and every contour described
//! (pitch movement, timbre, level, pan, how voice-like it is).

use super::super::{Job, SpectralError};
use super::spectra::{FLOOR_DB, Spectra, median_of};

/// Lowest candidate pitch, Hz.
const LOW_HZ: f64 = 70.0;
/// Highest candidate pitch, Hz.
const HIGH_HZ: f64 = 1050.0;
/// Candidate spacing, cents.
const STEP_CENTS: f64 = 20.0;
/// Pitch candidates kept per frame.
const PEAKS_PER_FRAME: usize = 4;

/// Cents above 1 Hz.
pub(super) fn cents_of(hz: f64) -> f32 {
    (1200.0 * hz.max(1e-3).log2()) as f32
}

/// Inverse of [`cents_of`].
pub(super) fn hz_of_cents(cents: f32) -> f64 {
    (f64::from(cents) / 1200.0).exp2()
}

/// One pitch candidate of a frame.
#[derive(Debug, Clone, Copy)]
pub(super) struct Peak {
    pub cents: f32,
    pub salience: f32,
}

/// A pitched line: one pitch per frame from `start` (values `<= 0` are gaps), and what it
/// sounds like.
#[derive(Debug, Clone, Default)]
pub(super) struct Contour {
    pub start: usize,
    pub cents: Vec<f32>,
    pub salience: Vec<f32>,
    pub median_cents: f32,
    pub pitch_std: f32,
    pub vibrato: f32,
    pub vibrato_cents: f32,
    pub flatness: f32,
    pub mean_salience: f32,
    pub pan: f32,
    pub level_db: f32,
    pub formant_share: f32,
    pub richness: f32,
    pub foreground: f32,
    /// Slope of the partial levels, dB per octave.
    pub tilt: f32,
    pub vocal_score: f32,
    pub vocal: bool,
    /// Part of a repeating sound (see `tags`): neither sung nor melody.
    pub in_tag: bool,
}

impl Contour {
    /// One past the last frame.
    pub fn end(&self) -> usize {
        self.start + self.cents.len()
    }

    /// Frames with a pitch.
    pub fn voiced(&self) -> usize {
        self.cents.iter().filter(|&&c| c > 0.0).count()
    }

    /// Pitch at absolute frame `f`, if voiced there.
    pub fn at(&self, f: usize) -> Option<f32> {
        f.checked_sub(self.start)
            .and_then(|i| self.cents.get(i))
            .copied()
            .filter(|&c| c > 0.0)
    }
}

/// Peakiness of every bin of a frame: level above the local mean (±12 bins) less 2 dB, 0
/// below -80 dB. Returns `(raw, foreground_weighted)`.
fn peakiness(sp: &Spectra, fg: &[f32], f: usize, raw: &mut [f32], weighted: &mut [f32]) {
    let bins = sp.bins;
    let mut prefix = vec![0f32; bins + 1];
    for b in 0..bins {
        prefix[b + 1] = prefix[b] + sp.db(f, b);
    }
    for b in 0..bins {
        let lo = b.saturating_sub(12);
        let hi = (b + 12).min(bins - 1);
        let mean = (prefix[hi + 1] - prefix[lo]) / (hi - lo + 1) as f32;
        let db = sp.db(f, b);
        let p = if db < -80.0 {
            0.0
        } else {
            (db - mean - 2.0).max(0.0)
        };
        raw[b] = p;
        let row = sp.row_index(b as f64 * sp.bin_hz);
        weighted[b] = p * (0.3 + 0.7 * fg[f * sp.rows + row]);
    }
}

/// Whether the odd partials of `f0` (1, 3, 5, 7) are much weaker than its even ones (2, 4,
/// 6, 8): then it is the octave below a pitch whose partials are the even ones, and the odd
/// ones are only chord notes of other instruments that happen to land there.
fn odd_weak(sp: &Spectra, weighted: &[f32], f0: f64) -> bool {
    let mean = |hs: [f64; 4]| {
        let (mut sum, mut n) = (0f32, 0f32);
        for h in hs {
            let b = sp.bin_of(f0 * h);
            if b < sp.bins {
                sum += around(weighted, b);
                n += 1.0;
            }
        }
        sum / n.max(1.0)
    };
    mean([1.0, 3.0, 5.0, 7.0]) < ODD_SHARE * mean([2.0, 4.0, 6.0, 8.0])
}

/// See [`odd_weak`].
const ODD_SHARE: f32 = 0.45;

/// Largest value of `v` around `b` (±1).
fn around(v: &[f32], b: usize) -> f32 {
    let lo = b.saturating_sub(1);
    let hi = (b + 1).min(v.len() - 1);
    if lo > hi {
        return 0.0;
    }
    v[lo..=hi].iter().copied().fold(0.0, f32::max)
}

/// Whether the partials of `f0` that a pitch `every` times higher shares (every `every`-th)
/// sit elsewhere in the panorama than its own ones: two singers an octave (or two octaves)
/// apart in different places, not one sound and a pitch read off its partials, whose partials
/// all sit in one place. Only partials that stand out as peaks count, and the lower pitch
/// needs at least two of its own. A twelfth below is left to the ghost rules: there the "own"
/// partials are as often a third instrument's (a guitar's chord tone) as a singer's.
pub(super) fn shared_partials_apart(sp: &Spectra, f: usize, f0: f64, every: usize) -> bool {
    if !every.is_multiple_of(2) {
        return false;
    }
    // (pan sum, weight, loudest dB, peaks) per side.
    let (mut shared, mut own) = ((0f32, 0f32, FLOOR_DB, 0), (0f32, 0f32, FLOOR_DB, 0));
    for h in 1..=8 {
        let hz = f0 * h as f64;
        let b = sp.bin_of(hz);
        if b >= sp.bins {
            break;
        }
        if prominence(sp, f, hz) < 4.0 {
            continue;
        }
        let db = sp.db(f, b);
        let e = 10f32.powf(db / 10.0);
        let side = if h % every == 0 {
            &mut shared
        } else {
            &mut own
        };
        side.0 += e * sp.pan(f, b);
        side.1 += e;
        side.2 = side.2.max(db);
        side.3 += 1;
    }
    shared.3 > 0
        && own.3 >= 2
        && own.2 >= shared.2 - 20.0
        && (shared.0 / shared.1 - own.0 / own.1).abs() > 0.2
}

/// Salience of `f0` (as in [`pitch_peaks`]) from its partials that are not multiples of
/// `skip`: what of it does not come from a note `skip` times higher.
fn own_salience(sp: &Spectra, weighted: &[f32], f0: f64, skip: usize) -> f32 {
    let harmonics = (5000.0 / f0).clamp(3.0, 16.0) as usize;
    let (mut sum, mut wsum, mut hits, mut n) = (0.0, 0.0, 0usize, 0usize);
    let mut w = 1.0;
    for h in 1..=harmonics {
        let b = sp.bin_of(f0 * h as f64);
        if b >= sp.bins {
            break;
        }
        if h % skip != 0 {
            let v = around(weighted, b);
            sum += w * v;
            wsum += w;
            n += 1;
            if v > 3.0 {
                hits += 1;
            }
        }
        w *= 0.88;
    }
    if wsum > 0.0 {
        sum / wsum * (hits as f32 / n.max(1) as f32).sqrt()
    } else {
        0.0
    }
}

/// Up to four pitch candidates per frame, strongest first.
pub(super) fn pitch_peaks(
    sp: &Spectra,
    fg: &[f32],
    job: &mut Job<'_>,
) -> Result<Vec<Vec<Peak>>, SpectralError> {
    let count = (1200.0 * (HIGH_HZ / LOW_HZ).log2() / STEP_CENTS) as usize + 1;
    let hz: Vec<f64> = (0..count)
        .map(|i| LOW_HZ * (i as f64 * STEP_CENTS / 1200.0).exp2())
        .collect();
    let octave = (1200.0 / STEP_CENTS).round() as usize;
    let twelfth = (1902.0 / STEP_CENTS).round() as usize;
    let mut raw = vec![0f32; sp.bins];
    let mut weighted = vec![0f32; sp.bins];
    let mut sal = vec![0f32; count];
    let mut out = Vec::with_capacity(sp.frames);
    for f in 0..sp.frames {
        if f % 32 == 0 {
            job.report(0.40 + 0.20 * f as f64 / sp.frames.max(1) as f64)?;
        }
        peakiness(sp, fg, f, &mut raw, &mut weighted);
        for (s, &f0) in sal.iter_mut().zip(&hz) {
            let harmonics = (5000.0 / f0).clamp(3.0, 16.0) as usize;
            let (mut sum, mut wsum, mut hits) = (0.0, 0.0, 0usize);
            let mut w = 1.0;
            for h in 1..=harmonics {
                let b = sp.bin_of(f0 * h as f64);
                if b >= sp.bins {
                    break;
                }
                let v = around(&weighted, b);
                sum += w * v;
                wsum += w;
                if v > 3.0 {
                    hits += 1;
                }
                w *= 0.88;
            }
            *s = if wsum > 0.0 {
                sum / wsum * (hits as f32 / harmonics as f32).sqrt()
            } else {
                0.0
            };
        }
        let top = sal.iter().copied().fold(0.0, f32::max);
        let mut cands: Vec<usize> = (1..count - 1)
            .filter(|&i| {
                sal[i] > 4.5 && sal[i] > 0.2 * top && sal[i] >= sal[i - 1] && sal[i] >= sal[i + 1]
            })
            .collect();
        cands.sort_by(|&a, &b| sal[b].total_cmp(&sal[a]));
        let mut peaks: Vec<Peak> = Vec::with_capacity(PEAKS_PER_FRAME);
        let all = cands.clone();
        for mut i in cands {
            // A candidate an octave below another one without odd partials (3, 5, 7) of its
            // own is a sub-harmonic of it.
            let upper = all
                .iter()
                .any(|&o| (o as i64 - (i + octave) as i64).abs() <= 2);
            if upper {
                let f0 = hz[i];
                let lone = |h: f64| {
                    let b = sp.bin_of(f0 * h);
                    b < sp.bins && around(&raw, b) > 3.0
                };
                if [3.0, 5.0, 7.0].iter().filter(|&&h| lone(h)).count() < 2
                    || odd_weak(sp, &weighted, f0)
                {
                    continue;
                }
            }
            // A strong partial can win over its fundamental; look an octave and a twelfth
            // down and move there when the lower pitch explains this one.
            for (down, support) in [(octave, [3usize, 5, 7]), (twelfth, [2, 4, 5])] {
                let Some(centre) = i.checked_sub(down) else {
                    continue;
                };
                let lo = centre.saturating_sub(1);
                let hi = (centre + 1).min(count - 1);
                let j = (lo..=hi)
                    .max_by(|&a, &b| sal[a].total_cmp(&sal[b]))
                    .unwrap_or(centre);
                let f0 = hz[j];
                let b0 = sp.bin_of(f0);
                if b0 >= sp.bins {
                    continue;
                }
                let present = around(&raw, b0) > 4.0;
                // A lower pitch whose own partials (those this one does not share) are far
                // weaker than this one is chord notes under a louder line, not its root.
                let ratio = if down == octave { 2 } else { 3 };
                let own = own_salience(sp, &weighted, f0, ratio);
                // Not when the shared partials sit elsewhere in the panorama: this is a
                // singer of its own above a lower one.
                let switch = if shared_partials_apart(sp, f, f0, ratio) {
                    false
                } else if present {
                    sal[j] >= 0.85 * sal[i] && sal[i] <= 2.0 * own
                } else {
                    sal[i] <= 1.5 * own
                        && support
                            .iter()
                            .filter(|&&h| {
                                let b = sp.bin_of(f0 * h as f64);
                                b < sp.bins && around(&raw, b) > 3.0
                            })
                            .count()
                            >= 2
                };
                if switch {
                    i = j;
                    break;
                }
            }
            // Parabolic refinement of the peak position.
            let mut pos = i as f32;
            if i > 0 && i + 1 < count {
                let (a, b, c) = (sal[i - 1], sal[i], sal[i + 1]);
                let d = a - 2.0 * b + c;
                if d < 0.0 {
                    pos += (0.5 * (a - c) / d).clamp(-0.5, 0.5);
                }
            }
            let cents = cents_of(LOW_HZ) + pos * STEP_CENTS as f32;
            // An octave below an accepted pitch without odd partials of its own is a
            // sub-harmonic of it.
            let f0 = hz_of_cents(cents);
            let lone = |h: f64| {
                let b = sp.bin_of(f0 * h);
                b < sp.bins && around(&raw, b) > 3.0
            };
            let sub = [3.0, 5.0, 7.0].iter().filter(|&&h| lone(h)).count() < 2
                || odd_weak(sp, &weighted, f0);
            let ghost = peaks.iter().any(|p| {
                let d = cents - p.cents;
                d.abs() < 60.0
                    || [(1200.0, 2), (1902.0, 3), (2400.0, 4)]
                        .iter()
                        .any(|&(h, every)| {
                            (d - h).abs() < 45.0
                                && !shared_partials_apart(sp, f, hz_of_cents(p.cents), every)
                        })
                    || ((d + 1200.0).abs() < 45.0 && sub)
            });
            if ghost {
                continue;
            }
            peaks.push(Peak {
                cents,
                salience: sal[i],
            });
            if peaks.len() == PEAKS_PER_FRAME {
                break;
            }
        }
        out.push(peaks);
    }
    Ok(out)
}

/// Joins frame peaks into contours: each live line takes the nearest unused peak within 80
/// cents, dies after 6 silent frames, and is kept when it has at least 0.13 s of pitch.
pub(super) fn track_contours(peaks: &[Vec<Peak>], frame_rate: f64) -> Vec<Contour> {
    struct Live {
        c: Contour,
        last: f32,
        silent: usize,
    }
    let min_voiced = (0.13 * frame_rate).ceil() as usize;
    let mut live: Vec<Live> = Vec::new();
    let mut done = Vec::new();
    let finish = |l: Live, done: &mut Vec<Contour>| {
        let mut c = l.c;
        while c.cents.last().is_some_and(|&x| x <= 0.0) {
            c.cents.pop();
            c.salience.pop();
        }
        if c.voiced() >= min_voiced {
            done.push(c);
        }
    };
    for (f, frame) in peaks.iter().enumerate() {
        let mut used = vec![false; frame.len()];
        // Strongest lines pick first.
        live.sort_by(|a, b| {
            let sa =
                a.c.salience
                    .iter()
                    .rev()
                    .find(|&&s| s > 0.0)
                    .copied()
                    .unwrap_or(0.0);
            let sb =
                b.c.salience
                    .iter()
                    .rev()
                    .find(|&&s| s > 0.0)
                    .copied()
                    .unwrap_or(0.0);
            sb.total_cmp(&sa)
        });
        for l in &mut live {
            let best = frame
                .iter()
                .enumerate()
                .filter(|(k, p)| !used[*k] && (p.cents - l.last).abs() < 80.0)
                .min_by(|a, b| {
                    (a.1.cents - l.last)
                        .abs()
                        .total_cmp(&(b.1.cents - l.last).abs())
                });
            if let Some((k, p)) = best {
                used[k] = true;
                l.c.cents.push(p.cents);
                l.c.salience.push(p.salience);
                l.last = p.cents;
                l.silent = 0;
            } else {
                l.c.cents.push(-1.0);
                l.c.salience.push(0.0);
                l.silent += 1;
            }
        }
        let (dead, keep): (Vec<Live>, Vec<Live>) = live.into_iter().partition(|l| l.silent > 6);
        live = keep;
        for l in dead {
            finish(l, &mut done);
        }
        for (k, p) in frame.iter().enumerate() {
            if !used[k] {
                live.push(Live {
                    c: Contour {
                        start: f,
                        cents: vec![p.cents],
                        salience: vec![p.salience],
                        ..Contour::default()
                    },
                    last: p.cents,
                    silent: 0,
                });
            }
        }
    }
    for l in live {
        finish(l, &mut done);
    }
    done.sort_by_key(|c| c.start);
    done
}

/// Cuts a line where its sound moves across the panorama and stays there: two parts on one
/// pitch, one handing over to the other (a centred bass note, then a singer on the side
/// singing it), are two lines, not one that drifts.
pub(super) fn split_at_pan_jumps(contours: &mut Vec<Contour>, sp: &Spectra) {
    // At least this long on either side of a cut.
    let side = (0.4 * sp.frame_rate).round() as usize;
    let mut out = Vec::with_capacity(contours.len());
    let mut todo: Vec<Contour> = std::mem::take(contours);
    while let Some(c) = todo.pop() {
        let n = c.cents.len();
        if n < 2 * side {
            out.push(c);
            continue;
        }
        // Pan of each voiced frame: energy-weighted over the first six partials.
        let pans: Vec<Option<f32>> = (0..n)
            .map(|k| {
                let cents = c.cents[k];
                if cents <= 0.0 {
                    return None;
                }
                let f = c.start + k;
                let f0 = hz_of_cents(cents);
                let (mut w, mut p) = (0f32, 0f32);
                for h in 1..=6 {
                    let b = sp.bin_of(f0 * h as f64);
                    if b >= sp.bins {
                        break;
                    }
                    let e = 10f32.powf(sp.db(f, b) / 10.0);
                    w += e;
                    p += e * sp.pan(f, b);
                }
                (w > 0.0).then(|| p / w)
            })
            .collect();
        let mean = |r: std::ops::Range<usize>| {
            let v: Vec<f32> = pans[r].iter().flatten().copied().collect();
            (v.len() * 2 >= side).then(|| v.iter().sum::<f32>() / v.len() as f32)
        };
        let cut = (side..=n - side)
            .filter_map(|k| Some((k, (mean(k - side..k)? - mean(k..k + side)?).abs())))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .filter(|&(_, jump)| jump > 0.3);
        let Some((k, _)) = cut else {
            out.push(c);
            continue;
        };
        let tail = Contour {
            start: c.start + k,
            cents: c.cents[k..].to_vec(),
            salience: c.salience[k..].to_vec(),
            ..Contour::default()
        };
        let head = Contour {
            start: c.start,
            cents: c.cents[..k].to_vec(),
            salience: c.salience[..k].to_vec(),
            ..Contour::default()
        };
        todo.push(head);
        todo.push(tail);
    }
    out.sort_by_key(|c| c.start);
    *contours = out;
}

/// How far the bin nearest `hz` stands above its neighbours (±4 bins), dB (0 when below).
fn prominence(sp: &Spectra, f: usize, hz: f64) -> f32 {
    let b = sp.bin_of(hz);
    if b >= sp.bins {
        return 0.0;
    }
    let lo = b.saturating_sub(4);
    let hi = (b + 4).min(sp.bins - 1);
    let peak = (b.saturating_sub(1)..=(b + 1).min(sp.bins - 1))
        .map(|k| sp.db(f, k))
        .fold(FLOOR_DB, f32::max);
    let mean = (lo..=hi).map(|k| sp.db(f, k)).sum::<f32>() / (hi - lo + 1) as f32;
    (peak - mean).max(0.0)
}

/// [`odd_weak`] on one frame of the spectrum.
fn odd_weak_at(sp: &Spectra, f: usize, f0: f64) -> bool {
    let mean = |hs: [f64; 4]| hs.iter().map(|&h| prominence(sp, f, f0 * h)).sum::<f32>() / 4.0;
    mean([1.0, 3.0, 5.0, 7.0]) < ODD_SHARE * mean([2.0, 4.0, 6.0, 8.0])
}

/// Whether the bin nearest `hz` stands at least 4 dB above its neighbours (±4 bins).
fn own_energy(sp: &Spectra, f: usize, hz: f64) -> bool {
    let b = sp.bin_of(hz);
    if b >= sp.bins {
        return false;
    }
    let lo = b.saturating_sub(4);
    let hi = (b + 4).min(sp.bins - 1);
    let peak = (b.saturating_sub(1)..=(b + 1).min(sp.bins - 1))
        .map(|k| sp.db(f, k))
        .fold(FLOOR_DB, f32::max);
    let mean = (lo..=hi).map(|k| sp.db(f, k)).sum::<f32>() / (hi - lo + 1) as f32;
    peak - mean >= 4.0
}

/// Drops contours that are mostly a partial of a simultaneous contour (an octave, a twelfth
/// or two octaves above it), or an octave below one without energy of their own.
pub(super) fn remove_ghosts(contours: &mut Vec<Contour>, sp: &Spectra, isolated: bool) {
    let mut order: Vec<usize> = (0..contours.len()).collect();
    let strength = |c: &Contour| c.salience.iter().sum::<f32>() / c.voiced().max(1) as f32;
    order.sort_by(|&a, &b| strength(&contours[a]).total_cmp(&strength(&contours[b])));
    let mut dead = vec![false; contours.len()];
    let mut trims = vec![(0usize, 0usize); contours.len()];
    let frames = contours.iter().map(Contour::end).max().unwrap_or(0);
    let mut by_frame: Vec<Vec<usize>> = vec![Vec::new(); frames];
    for (j, c) in contours.iter().enumerate() {
        for list in &mut by_frame[c.start..c.end()] {
            list.push(j);
        }
    }
    for &i in &order {
        let c = &contours[i];
        let mut ghost_frames = 0;
        let mut ghost = vec![false; c.cents.len()];
        for (k, &cents) in c.cents.iter().enumerate() {
            if cents <= 0.0 {
                continue;
            }
            let f = c.start + k;
            let f0 = hz_of_cents(cents);
            let quiet = !own_energy(sp, f, f0) && !own_energy(sp, f, 3.0 * f0);
            let odd_quiet = (!own_energy(sp, f, 3.0 * f0) && !own_energy(sp, f, 5.0 * f0))
                || odd_weak_at(sp, f, f0);
            // Energy at the pitch itself proves little when another line sounds a few
            // semitones away: its partial spills into the same rows.
            let crowded = by_frame[f].iter().any(|&j| {
                j != i
                    && !dead[j]
                    && contours[j]
                        .at(f)
                        .is_some_and(|o| (cents - o).abs() > 100.0 && (cents - o).abs() < 500.0)
            });
            let explained = by_frame[f].iter().any(|&j| {
                if j == i || dead[j] {
                    return false;
                }
                let Some(other) = contours[j].at(f) else {
                    return false;
                };
                let d = cents - other;
                // A partial only counts as explained by a lower line whose odd partials sound,
                // and whose own pitch or octave sounds.
                let of = hz_of_cents(other);
                let other_sounds = (own_energy(sp, f, 3.0 * of) || own_energy(sp, f, 5.0 * of))
                    && (own_energy(sp, f, of) || own_energy(sp, f, 2.0 * of))
                    && !odd_weak_at(sp, f, of);
                // A partial of a line sums only some of that line's partials, so it reads
                // weaker than the line; one clearly stronger is a line of its own, and the
                // line under it a pitch read off every second or third of its partials.
                let o = &contours[j];
                let louder = c.salience[k] > 1.25 * o.salience[f - o.start];
                ([(1200.0, 2), (1902.0, 3), (2400.0, 4)]
                    .iter()
                    .any(|&(h, every)| {
                        (d - h).abs() < 45.0 && !shared_partials_apart(sp, f, of, every)
                    })
                    && other_sounds
                    && !louder)
                    || ((d + 1200.0).abs() < 45.0 && odd_quiet)
                    // A twelfth under a line, without its own pitch or octave: a pitch read
                    // off every third partial (an odd-partial tone such as a square wave).
                    || ((d + 1902.0).abs() < 45.0
                        && (crowded || !own_energy(sp, f, f0))
                        && !own_energy(sp, f, 2.0 * f0))
            });
            if explained || (isolated && quiet) {
                ghost_frames += 1;
                ghost[k] = true;
            }
        }
        if ghost_frames as f32 >= 0.6 * c.voiced() as f32 {
            dead[i] = true;
        } else {
            // A line that is real for a while and then runs on as a partial of another
            // (one singer's note, then a pitch read off the other singer's partials) keeps
            // only its own part: long ghost runs at either end are cut off.
            trims[i] = (
                ghost_run(&c.cents, &ghost, false),
                ghost_run(&c.cents, &ghost, true),
            );
        }
    }
    for (c, &(front, back)) in contours.iter_mut().zip(&trims) {
        if front + back == 0 || front + back >= c.cents.len() {
            continue;
        }
        let end = c.cents.len() - back;
        c.cents = c.cents[front..end].to_vec();
        c.salience = c.salience[front..end].to_vec();
        c.start += front;
        let pitches: Vec<f32> = c.cents.iter().copied().filter(|&x| x > 0.0).collect();
        c.median_cents = median_of(&pitches);
    }
    drop_parallel_copies(contours, &mut dead);
    let mut k = 0;
    contours.retain(|_| {
        k += 1;
        !dead[k - 1]
    });
}

/// Length of the run at one end of a line (the back end when `back`) that holds only ghost
/// frames and gaps, ending at its last ghost frame; zero when it holds fewer than eight ghost
/// frames.
fn ghost_run(cents: &[f32], ghost: &[bool], back: bool) -> usize {
    let n = cents.len();
    let at = |k: usize| if back { n - 1 - k } else { k };
    let (mut len, mut count) = (0, 0);
    for k in 0..n {
        let f = at(k);
        if ghost[f] {
            count += 1;
            len = k + 1;
        } else if cents[f] > 0.0 {
            break;
        }
    }
    if count >= 8 { len } else { 0 }
}

/// Two lines an octave, a twelfth or two octaves apart that bend together cent for cent
/// (the same vibrato, the same glides) are one sound read twice: a partial of it or a
/// pitch read off its partials. The weaker of the two goes. Two parts that really play an
/// octave apart drift against each other by more than that.
fn drop_parallel_copies(contours: &[Contour], dead: &mut [bool]) {
    let strength = |c: &Contour| c.salience.iter().sum::<f32>() / c.voiced().max(1) as f32;
    let mut order: Vec<usize> = (0..contours.len()).collect();
    order.sort_by(|&a, &b| strength(&contours[a]).total_cmp(&strength(&contours[b])));
    for &i in &order {
        let c = &contours[i];
        let n = c.voiced();
        if n < 5 {
            continue;
        }
        let copied = (0..contours.len()).any(|j| {
            if j == i || dead[j] {
                return false;
            }
            // A fifth or sixth partial bending with the line under it is that line's partial
            // however strong it reads; nearer copies go only when weaker.
            let far_partial = |gap: f32| (gap + 2786.0).abs() < 40.0 || (gap + 3102.0).abs() < 40.0;
            let weaker = strength(&contours[j]) >= strength(c);
            let o = &contours[j];
            let (a, b) = (c.start.max(o.start), c.end().min(o.end()));
            if b <= a {
                return false;
            }
            let pairs: Vec<(f32, f32)> =
                (a..b).filter_map(|f| Some((c.at(f)?, o.at(f)?))).collect();
            if (pairs.len() as f32) < 0.6 * n as f32 {
                return false;
            }
            let gap = median_of(&pairs.iter().map(|p| p.1 - p.0).collect::<Vec<_>>());
            let Some(&h) = [
                -3102f32, -2786.0, -2400.0, -1902.0, -1200.0, 1200.0, 1902.0, 2400.0,
            ]
            .iter()
            .find(|&&h| (gap - h).abs() < 40.0) else {
                return false;
            };
            if !weaker && !far_partial(gap) {
                return false;
            }
            let m = pairs.len() as f32;
            let mean_c = pairs.iter().map(|p| p.0).sum::<f32>() / m;
            let own = (pairs.iter().map(|p| (p.0 - mean_c).powi(2)).sum::<f32>() / m).sqrt();
            let drift = (pairs.iter().map(|p| (p.1 - p.0 - h).powi(2)).sum::<f32>() / m).sqrt();
            own > 10.0 && drift < 0.4 * own
        });
        if copied {
            dead[i] = true;
        }
    }
}

/// Fills in the description of every contour and decides which are sung.
pub(super) fn describe(contours: &mut [Contour], sp: &Spectra, fg: &[f32]) {
    // Every line's pitch, frame by frame, to tell which partials a line shares with another.
    let frames = contours.iter().map(Contour::end).max().unwrap_or(0);
    let mut by_frame: Vec<Vec<(usize, f32)>> = vec![Vec::new(); frames];
    for (i, c) in contours.iter().enumerate() {
        for (k, &x) in c.cents.iter().enumerate() {
            if x > 0.0 {
                by_frame[c.start + k].push((i, x));
            }
        }
    }
    for (i, c) in contours.iter_mut().enumerate() {
        let shared = |f: usize, hz: f64| {
            by_frame[f].iter().any(|&(j, x)| {
                if j == i {
                    return false;
                }
                let ratio = hz / hz_of_cents(x);
                let m = ratio.round();
                (1.0..=10.0).contains(&m) && (1200.0 * (ratio / m).log2()).abs() < 50.0
            })
        };
        describe_one(c, sp, fg, &shared);
    }
}

fn describe_one(c: &mut Contour, sp: &Spectra, fg: &[f32], shared: &dyn Fn(usize, f64) -> bool) {
    let voiced: Vec<(usize, f32)> = c
        .cents
        .iter()
        .enumerate()
        .filter(|(_, x)| **x > 0.0)
        .map(|(k, &x)| (k, x))
        .collect();
    let n = voiced.len().max(1) as f32;
    let pitches: Vec<f32> = voiced.iter().map(|v| v.1).collect();
    c.median_cents = median_of(&pitches);
    c.mean_salience = voiced.iter().map(|&(k, _)| c.salience[k]).sum::<f32>() / n;

    // Pitch movement around a straight line through the contour.
    let (mut sx, mut sy, mut sxx, mut sxy) = (0f64, 0f64, 0f64, 0f64);
    for &(k, y) in &voiced {
        let (x, y) = (k as f64, f64::from(y));
        sx += x;
        sy += y;
        sxx += x * x;
        sxy += x * y;
    }
    let m = f64::from(n);
    let den = m * sxx - sx * sx;
    let slope = if den.abs() > 1e-9 {
        (m * sxy - sx * sy) / den
    } else {
        0.0
    };
    let icept = (sy - slope * sx) / m;
    let resid: Vec<(f64, f64)> = voiced
        .iter()
        .map(|&(k, y)| (k as f64, f64::from(y) - (icept + slope * k as f64)))
        .collect();
    c.pitch_std = (resid.iter().map(|r| r.1 * r.1).sum::<f64>() / m).sqrt() as f32;
    let steps: Vec<f32> = voiced.windows(2).map(|w| (w[1].1 - w[0].1).abs()).collect();
    c.flatness = if steps.is_empty() {
        1.0
    } else {
        steps.iter().filter(|&&s| s < 6.0).count() as f32 / steps.len() as f32
    };
    // Modulation spectrum of the pitch, 1..12 Hz in 0.5 Hz steps.
    let (mut total, mut vib, mut vib_peak) = (0f64, 0f64, 0f64);
    let mut rate = 1.0;
    while rate <= 12.0 + 1e-9 {
        let w = 2.0 * std::f64::consts::PI * rate / sp.frame_rate;
        let (mut re, mut im) = (0.0, 0.0);
        for &(x, r) in &resid {
            re += r * (w * x).cos();
            im -= r * (w * x).sin();
        }
        let p = re * re + im * im;
        total += p;
        if (4.0..=8.0).contains(&rate) {
            vib += p;
            vib_peak = vib_peak.max(p);
        }
        rate += 0.5;
    }
    c.vibrato = if total > 0.0 {
        (vib / total) as f32
    } else {
        0.0
    };
    c.vibrato_cents = (2.0 * vib_peak.sqrt() / m) as f32;

    // Partials, frame by frame.
    let mut rel = [0f64; 10];
    let mut rel_n = [0f64; 10];
    // Pan per audible partial (within 30 dB of the frame's strongest), one vote each; the
    // contour's pan is their median, so partials it shares with a louder source elsewhere in
    // the panorama (another singer a twelfth above, say) do not drag it over.
    let mut pans: Vec<(f32, f64)> = Vec::new();
    let (mut level, mut formant, mut all_e, mut rich, mut fore) = (0f64, 0f64, 0f64, 0f64, 0f64);
    for &(k, cents) in &voiced {
        let f = c.start + k;
        let f0 = hz_of_cents(cents);
        let mut dbs = [f32::NAN; 10];
        let mut partial_pan = [0f32; 10];
        let mut strongest = FLOOR_DB;
        let (mut fg_sum, mut fg_n) = (0f32, 0f32);
        for (h, slot) in dbs.iter_mut().enumerate() {
            let hz = f0 * (h + 1) as f64;
            let b = sp.bin_of(hz);
            if b >= sp.bins {
                break;
            }
            let db = sp.db(f, b);
            *slot = db;
            strongest = strongest.max(db);
            let e = f64::from(10f32.powf(db / 10.0));
            all_e += e;
            if (300.0..=3500.0).contains(&hz) {
                formant += e;
            }
            partial_pan[h] = sp.pan(f, b);
            if hz < 5000.0 {
                fg_sum += fg[f * sp.rows + sp.row_index(hz)];
                fg_n += 1.0;
            }
        }
        // Partials that sit on another line's partials (a singer an octave above, whose
        // partials are every second one of these) are left out when any are left.
        let mut audible: Vec<(f32, bool)> = Vec::new();
        for (h, &db) in dbs.iter().enumerate() {
            if !db.is_nan() {
                rel[h] += f64::from(db - strongest);
                rel_n[h] += 1.0;
                if db >= strongest - 30.0 {
                    audible.push((partial_pan[h], shared(f, f0 * (h + 1) as f64)));
                }
            }
        }
        let any_own = audible.iter().any(|a| !a.1);
        pans.extend(
            audible
                .iter()
                .filter(|a| !any_own || !a.1)
                .map(|a| (a.0, 1.0)),
        );
        level += f64::from(strongest);
        if fg_n > 0.0 {
            fore += f64::from(fg_sum / fg_n);
        }
        let mut resolved = 0;
        for h in 1..=14 {
            let hz = f0 * h as f64;
            if !(150.0..=5000.0).contains(&hz) {
                continue;
            }
            let b = sp.bin_of(hz);
            if b + 3 >= sp.bins || b < 3 {
                continue;
            }
            let mean = (b - 3..=b + 3).map(|x| sp.db(f, x)).sum::<f32>() / 7.0;
            if sp.db(f, b) >= mean + 4.0 {
                resolved += 1;
            }
        }
        rich += f64::from(resolved);
    }
    c.level_db = (level / m) as f32;
    c.pan = weighted_median(&mut pans);
    c.formant_share = if all_e > 0.0 {
        (formant / all_e) as f32
    } else {
        0.0
    };
    c.richness = (rich / m) as f32;
    c.foreground = (fore / m) as f32;
    // Tilt: regression of the mean partial levels on octaves above the fundamental.
    let pts: Vec<(f64, f64)> = (0..10)
        .filter(|&h| rel_n[h] > 0.0)
        .map(|h| (((h + 1) as f64).log2(), rel[h] / rel_n[h]))
        .collect();
    c.tilt = if pts.len() >= 2 {
        let k = pts.len() as f64;
        let (sx, sy) = pts.iter().fold((0.0, 0.0), |a, p| (a.0 + p.0, a.1 + p.1));
        let sxx: f64 = pts.iter().map(|p| p.0 * p.0).sum();
        let sxy: f64 = pts.iter().map(|p| p.0 * p.1).sum();
        let d = k * sxx - sx * sx;
        if d.abs() > 1e-9 {
            ((k * sxy - sx * sy) / d) as f32
        } else {
            0.0
        }
    } else {
        0.0
    };

    let hz = hz_of_cents(c.median_cents);
    let seconds = c.cents.len() as f64 / sp.frame_rate;
    let mut s = 0.15;
    s += 0.25 * ((c.pitch_std - 9.0) / 20.0).clamp(0.0, 1.0);
    s += 0.25 * ((c.vibrato_cents - 4.0) / 12.0).clamp(0.0, 1.0);
    s -= 0.35 * ((c.flatness - 0.6) / 0.35).clamp(0.0, 1.0);
    s += 0.15 * ((c.formant_share - 0.8) / 0.15).clamp(-1.0, 1.0);
    s += 0.35 * ((c.foreground - 0.2) / 0.3).clamp(-1.0, 1.0);
    if !(80.0..=1000.0).contains(&hz) {
        s -= 0.3;
    }
    if c.richness < 3.0 {
        s -= 0.5;
    }
    if seconds < 0.16 {
        s -= 0.1;
    }
    c.vocal_score = s.clamp(0.0, 1.0);
    // A held sung note looks like the background to the most-similar-frames estimate (its own
    // frames a moment apart are the best match), and a low male note can sit under 90 Hz: a
    // clear vibrato on a rich harmonic line still marks either as sung. Pads, basses and plucks
    // hold their pitch.
    let sung = c.vibrato >= 0.7 && c.vibrato_cents >= 15.0 && c.richness >= 6.0;
    let (low_hz, min_fore) = if sung { (75.0, 0.2) } else { (90.0, 0.33) };
    // A bass note beating against a low voice a semitone or two away wobbles like a vibrato,
    // but not at a steady rate, and its partials keep no vowel: low and plain, it stays bass.
    // A fair vibrato over many resolved partials with some vowel in them is still a voice: a
    // beating bass keeps few partials or none in the vowel range.
    let voiced_low = c.vibrato >= 0.6 && c.richness >= 10.0 && c.formant_share >= 0.6;
    let low_plain = hz < 150.0 && !sung && !voiced_low && c.formant_share < 0.7;
    c.vocal = c.vocal_score >= 0.42 && hz >= low_hz && c.foreground >= min_fore && !low_plain;
}

/// One singer sings one note at a time: of two overlapping sung contours in the same register
/// and place, the much weaker one stops counting as sung.
pub(super) fn prune_monophonic(contours: &mut [Contour]) {
    let n = contours.len();
    for i in 0..n {
        for j in i + 1..n {
            let (a, b) = (&contours[i], &contours[j]);
            if !a.vocal || !b.vocal {
                continue;
            }
            let lo = a.start.max(b.start);
            let hi = a.end().min(b.end());
            let shorter = a.cents.len().min(b.cents.len());
            if hi <= lo || 2 * (hi - lo) < shorter {
                continue;
            }
            if (a.median_cents - b.median_cents).abs() >= 900.0 || (a.pan - b.pan).abs() >= 0.1 {
                continue;
            }
            let sa = a.foreground * a.mean_salience;
            let sb = b.foreground * b.mean_salience;
            let weak = if sa < 0.6 * sb {
                i
            } else if sb < 0.6 * sa {
                j
            } else {
                continue;
            };
            // A line that runs on well past the other (the singer's next note, read off the
            // last one's partials for a while) loses only the overlap.
            let c = &mut contours[weak];
            if 2 * (hi - lo) < c.cents.len() {
                cut_frames(c, lo, hi);
            } else {
                c.vocal = false;
            }
        }
    }
}

/// Unvoices frames `lo..hi` of `c`, dropping them outright at either end.
fn cut_frames(c: &mut Contour, lo: usize, hi: usize) {
    for f in lo..hi {
        c.cents[f - c.start] = -1.0;
        c.salience[f - c.start] = 0.0;
    }
    let front = c.cents.iter().take_while(|&&x| x <= 0.0).count();
    let back = c.cents[front..]
        .iter()
        .rev()
        .take_while(|&&x| x <= 0.0)
        .count();
    let end = c.cents.len() - back;
    c.cents = c.cents[front..end].to_vec();
    c.salience = c.salience[front..end].to_vec();
    c.start += front;
}

/// Median of `(value, weight)` pairs by weight (0 when empty or weightless).
fn weighted_median(pairs: &mut [(f32, f64)]) -> f32 {
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let total: f64 = pairs.iter().map(|p| p.1).sum();
    if total <= 0.0 {
        return 0.0;
    }
    let mut run = 0.0;
    for &(v, w) in pairs.iter() {
        run += w;
        if run >= 0.5 * total {
            return v;
        }
    }
    0.0
}
