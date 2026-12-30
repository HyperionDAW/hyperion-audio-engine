//! Polyphonic notes: several simultaneous pitches per frame (chords, bass under a melody),
//! joined into notes on the semitone grid of the song's tuning.
//!
//! Per frame, tonal peaks are scored as partials of every candidate pitch on a third-of-a-
//! semitone grid; the strongest candidate with its fundamental present becomes a voice, its
//! partials are taken out (keeping what a smooth harmonic envelope cannot explain, in case
//! another note shares them), and the search repeats until the next voice is much weaker.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::super::stft::{EditWindow, OfflineStft, StftLayout};
use super::super::{Job, SpectralError, db_to_gain};
use super::spectra::percentile;
use super::{LayerAnalysis, LayerNote};
use crate::spectral::Complex32;

/// What [`track_poly_notes`] looks for.
#[derive(Debug, Clone, PartialEq)]
pub struct PolyNoteOptions {
    /// Lowest note, MIDI number.
    pub low_midi: i32,
    /// Highest note, MIDI number.
    pub high_midi: i32,
    /// Most simultaneous notes.
    pub max_voices: usize,
    /// A further note needs at least this share of the frame's strongest note's salience.
    pub relative_floor: f32,
    /// Shortest note, seconds.
    pub min_seconds: f64,
    /// Layer the notes are given (`None` leaves them unassigned).
    pub layer: Option<usize>,
}

impl Default for PolyNoteOptions {
    fn default() -> Self {
        Self {
            low_midi: 28,
            high_midi: 100,
            max_voices: 8,
            relative_floor: 0.28,
            min_seconds: 0.07,
            layer: None,
        }
    }
}

/// Partials scored per candidate.
const HARMONICS: usize = 10;
/// Peaks kept per frame.
const MAX_PEAKS: usize = 60;
/// Salience below which no voice is taken.
const MIN_SALIENCE: f32 = 14.0;

/// MIDI number of a pitch in cents above 1 Hz.
fn midi_of(cents: f32) -> f32 {
    (cents - super::pitch::cents_of(440.0)) / 100.0 + 69.0
}

#[derive(Debug, Clone, Copy)]
struct TonalPeak {
    hz: f32,
    db: f32,
}

#[derive(Debug, Clone, Copy)]
struct Voice {
    cents: f32,
    level_db: f32,
    salience: f32,
}

/// Runs `visit(frame, scratch)` over `0..frames` on up to eight threads, reporting
/// `from..to` progress; the first error stops all of them.
fn for_frames<S: Send, T: Send>(
    frames: usize,
    job: &mut Job<'_>,
    from: f64,
    to: f64,
    make: impl Fn() -> Result<S, SpectralError> + Sync,
    visit: impl Fn(usize, &mut S) -> T + Sync,
) -> Result<Vec<T>, SpectralError> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |p| (p.get() / 2).max(1))
        .min(8);
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    const BATCH: usize = 16;
    let run = |out: &mut Vec<(usize, T)>| -> Result<(), SpectralError> {
        let mut scratch = make()?;
        loop {
            if stop.load(Ordering::Relaxed) {
                return Err(SpectralError::Cancelled);
            }
            let first = next.fetch_add(BATCH, Ordering::Relaxed);
            if first >= frames {
                return Ok(());
            }
            for f in first..(first + BATCH).min(frames) {
                out.push((f, visit(f, &mut scratch)));
            }
        }
    };
    let mut all: Vec<(usize, T)> = Vec::with_capacity(frames);
    let mut err = None;
    std::thread::scope(|s| {
        let handles: Vec<_> = (1..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut out = Vec::new();
                    run(&mut out).map(|()| out)
                })
            })
            .collect();
        // This thread works too and reports progress between batches.
        let mut mine = Vec::new();
        match make() {
            Ok(mut scratch) => loop {
                let done = next.load(Ordering::Relaxed).min(frames);
                if let Err(e) = job.report(from + (to - from) * done as f64 / frames.max(1) as f64)
                {
                    stop.store(true, Ordering::Relaxed);
                    err = Some(e);
                    break;
                }
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let first = next.fetch_add(BATCH, Ordering::Relaxed);
                if first >= frames {
                    break;
                }
                for f in first..(first + BATCH).min(frames) {
                    mine.push((f, visit(f, &mut scratch)));
                }
            },
            Err(e) => {
                stop.store(true, Ordering::Relaxed);
                err = Some(e);
            }
        }
        all.extend(mine);
        for h in handles {
            match h.join() {
                Ok(Ok(out)) => all.extend(out),
                Ok(Err(e)) => {
                    err.get_or_insert(e);
                }
                Err(_) => {
                    err.get_or_insert(SpectralError::Cancelled);
                }
            }
        }
    });
    if let Some(e) = err {
        return Err(e);
    }
    all.sort_by_key(|e| e.0);
    Ok(all.into_iter().map(|e| e.1).collect())
}

/// Tracks the notes of `audio` (all channels mixed to mid) on the frame grid of `grid`.
///
/// # Errors
/// [`SpectralError::Cancelled`] when `job` is cancelled; [`SpectralError::Fft`] if the FFT
/// cannot be planned.
pub fn track_poly_notes(
    audio: &[Vec<f32>],
    grid: &LayerAnalysis,
    opts: &PolyNoteOptions,
    job: &mut Job<'_>,
) -> Result<Vec<LayerNote>, SpectralError> {
    track_in(audio, grid, opts, job, 0.0, 1.0)
}

/// [`track_poly_notes`] reporting progress over `from..to`.
pub(super) fn track_in(
    audio: &[Vec<f32>],
    grid: &LayerAnalysis,
    opts: &PolyNoteOptions,
    job: &mut Job<'_>,
    from: f64,
    to: f64,
) -> Result<Vec<LayerNote>, SpectralError> {
    let at = |x: f64| from + (to - from) * x;
    let len = audio.iter().map(Vec::len).min().unwrap_or(0);
    if grid.frames < 4 || len == 0 {
        return Ok(Vec::new());
    }
    let sr = grid.sample_rate;
    let scale = 1.0 / audio.len() as f32;
    let mid: Vec<f32> = (0..len)
        .map(|i| audio.iter().map(|c| c[i]).sum::<f32>() * scale)
        .collect();

    // A window twice as long as the grid's, centred on the grid's frames.
    let layout = StftLayout::for_resolution(grid.layout.order() + 1, 4, EditWindow::Hann);
    let size = layout.size();
    let bins = layout.bins();
    let bin_hz = sr / size as f64;
    let b_lo = ((25.0 / bin_hz).floor() as usize).max(2);
    let b_hi = ((6000f64.min(0.45 * sr) / bin_hz).ceil() as usize).min(bins - 3);
    if b_lo >= b_hi {
        return Ok(Vec::new());
    }
    let reach = |b: usize| ((b as f64 * 0.09) as usize).max(4);
    let db_top = (b_hi + reach(b_hi) + 2).min(bins - 1);
    let norm = 4.0 / size as f32;
    let half = grid.layout.size() as i64 / 2 - size as i64 / 2;

    struct Scratch {
        stft: OfflineStft,
        spec: Vec<Complex32>,
        db: Vec<f32>,
        prefix: Vec<f32>,
    }
    let peaks: Vec<Vec<TonalPeak>> = for_frames(
        grid.frames,
        job,
        from,
        at(0.7),
        || {
            Ok(Scratch {
                stft: OfflineStft::new(layout)?,
                spec: vec![Complex32::default(); bins],
                db: vec![0.0; bins],
                prefix: vec![0.0; bins + 1],
            })
        },
        |f, s| {
            s.stft
                .forward(&mid, grid.layout.frame_start(f) + half, &mut s.spec);
            for b in 0..=db_top {
                let p = s.spec[b].norm_sqr() * norm * norm;
                s.db[b] = 10.0 * p.max(1e-20).log10();
                s.prefix[b + 1] = s.prefix[b] + s.db[b];
            }
            let db = &s.db;
            let mut out = Vec::new();
            for b in b_lo..=b_hi {
                let y = db[b];
                if !(y > db[b - 1] && y >= db[b + 1] && y >= db[b - 2] && y >= db[b + 2]) {
                    continue;
                }
                let k = reach(b);
                let lo = b.saturating_sub(k);
                let hi = (b + k).min(db_top);
                let mean = (s.prefix[hi + 1] - s.prefix[lo]) / (hi - lo + 1) as f32;
                if y - mean < 6.0 {
                    continue;
                }
                let (y0, y2) = (db[b - 1], db[b + 1]);
                let den = y0 - 2.0 * y + y2;
                let d = if den.abs() > 1e-6 {
                    (0.5 * (y0 - y2) / den).clamp(-0.5, 0.5)
                } else {
                    0.0
                };
                out.push(TonalPeak {
                    hz: ((b as f64 + f64::from(d)) * bin_hz) as f32,
                    db: y - 0.25 * (y0 - y2) * d,
                });
            }
            if out.len() > MAX_PEAKS {
                out.sort_by(|a, b| b.db.total_cmp(&a.db));
                out.truncate(MAX_PEAKS);
            }
            out
        },
    )?;
    let frame_max: Vec<f32> = peaks
        .iter()
        .map(|p| p.iter().map(|x| x.db).fold(-200.0, f32::max))
        .collect();
    let global_max = frame_max.iter().copied().fold(-200.0, f32::max);
    if global_max < -150.0 {
        return Ok(Vec::new());
    }

    let low = opts.low_midi;
    let high = opts.high_midi.max(low + 1);
    let points = ((high - low) * 3 + 1) as usize;
    let weights: Vec<f32> = (0..HARMONICS).map(|h| 0.86f32.powi(h as i32)).collect();
    let voices: Vec<Vec<Voice>> = for_frames(
        grid.frames,
        job,
        at(0.7),
        at(0.9),
        || Ok(()),
        |f, ()| {
            frame_voices(
                &peaks[f],
                (global_max - 60.0).max(frame_max[f] - 42.0),
                low,
                points,
                &weights,
                opts,
            )
        },
    )?;

    // Tuning: circular mean of the voices' offsets from equal temperament.
    let (mut sx, mut sy) = (0f64, 0f64);
    for v in voices.iter().flatten() {
        let ph = std::f64::consts::TAU * f64::from(midi_of(v.cents));
        sx += f64::from(v.salience) * ph.cos();
        sy += f64::from(v.salience) * ph.sin();
    }
    let tuning = if sx == 0.0 && sy == 0.0 {
        0.0
    } else {
        (sy.atan2(sx) / std::f64::consts::TAU) as f32
    };

    let frame_rate = sr / grid.layout.hop() as f64;
    let notes = link(&voices, tuning, frame_rate, opts);
    job.report(at(0.95))?;
    let notes = clean(notes, global_max);
    job.report(to)?;
    Ok(notes)
}

/// The voices of one frame, strongest first.
fn frame_voices(
    peaks: &[TonalPeak],
    floor_db: f32,
    low: i32,
    points: usize,
    weights: &[f32],
    opts: &PolyNoteOptions,
) -> Vec<Voice> {
    let mut amp: Vec<f32> = peaks.iter().map(|p| (p.db - floor_db).max(0.0)).collect();
    let mut out = Vec::new();
    let mut first = 0.0;
    // `slot[g * H + h]`: best contribution of a peak as partial `h + 1` of grid point `g`.
    let mut slot = vec![0f32; points * HARMONICS];
    let mut owner = vec![usize::MAX; points * HARMONICS];
    for v in 0..opts.max_voices {
        slot.iter_mut().for_each(|x| *x = 0.0);
        owner.iter_mut().for_each(|x| *x = usize::MAX);
        for (pi, p) in peaks.iter().enumerate() {
            if amp[pi] <= 0.0 {
                continue;
            }
            for h in 1..=HARMONICS {
                let m = 69.0 + 12.0 * (f64::from(p.hz) / (h as f64 * 440.0)).log2();
                let gp = (m - f64::from(low)) * 3.0;
                if gp < -1.0 {
                    break;
                }
                if gp > points as f64 {
                    continue;
                }
                let tol = 35.0 + 4.0 * h as f64;
                for g in [gp.floor(), gp.ceil()] {
                    if g < 0.0 || g >= points as f64 {
                        continue;
                    }
                    let dev = (gp - g).abs() * 100.0 / 3.0;
                    if dev > tol {
                        continue;
                    }
                    let w = amp[pi] * (1.0 - 0.5 * dev / tol) as f32;
                    let i = g as usize * HARMONICS + h - 1;
                    if w > slot[i] {
                        slot[i] = w;
                        owner[i] = pi;
                    }
                }
            }
        }
        let mut best: Option<(usize, f32)> = None;
        for g in 0..points {
            let s = &slot[g * HARMONICS..(g + 1) * HARMONICS];
            if s[0] <= 0.0 {
                continue;
            }
            let mut sal: f32 = s.iter().zip(weights).map(|(x, w)| x * w).sum();
            let present = s.iter().filter(|&&x| x > 0.0).count();
            if present < 2 && s[0] < 24.0 {
                sal *= 0.3;
            }
            if best.is_none_or(|b| sal > b.1) {
                best = Some((g, sal));
            }
        }
        let Some((g, sal)) = best else { break };
        if v == 0 {
            first = sal;
        }
        if sal < MIN_SALIENCE || sal < opts.relative_floor * first {
            break;
        }
        // Pitch: weighted mean of the first four partials' implied fundamentals.
        let (mut sum, mut wsum, mut level) = (0f64, 0f64, -200f32);
        for h in 1..=4 {
            let i = g * HARMONICS + h - 1;
            if owner[i] == usize::MAX {
                continue;
            }
            let p = peaks[owner[i]];
            let w = f64::from(slot[i]) / h as f64;
            sum += w * f64::from(super::pitch::cents_of(f64::from(p.hz) / h as f64));
            wsum += w;
            level = level.max(p.db);
        }
        if wsum <= 0.0 {
            break;
        }
        out.push(Voice {
            cents: (sum / wsum) as f32,
            level_db: level,
            salience: sal,
        });
        // Take the partials out; keep what a smooth envelope over the neighbours leaves.
        let gain_of = |h: usize| -> Option<f32> {
            let o = owner[g * HARMONICS + h - 1];
            (o != usize::MAX).then(|| db_to_gain(peaks[o].db))
        };
        for h in 1..=HARMONICS {
            let o = owner[g * HARMONICS + h - 1];
            if o == usize::MAX || amp[o] <= 0.0 {
                continue;
            }
            let a = db_to_gain(peaks[o].db);
            let expect = if h == 1 {
                a
            } else {
                match (
                    gain_of(h - 1),
                    if h < HARMONICS { gain_of(h + 1) } else { None },
                ) {
                    (Some(x), Some(y)) => 0.5 * (x + y),
                    (Some(x), None) | (None, Some(x)) => x,
                    (None, None) => a,
                }
            };
            let rest = a - a.min(expect);
            amp[o] = if rest < 0.35 * a {
                0.0
            } else {
                (20.0 * rest.log10() - floor_db).max(0.0)
            };
        }
        let fundamental = owner[g * HARMONICS];
        if fundamental != usize::MAX {
            amp[fundamental] = 0.0;
        }
    }
    out
}

/// Joins frame voices into notes on the tuned semitone grid.
fn link(
    voices: &[Vec<Voice>],
    tuning: f32,
    frame_rate: f64,
    opts: &PolyNoteOptions,
) -> Vec<LayerNote> {
    struct Building {
        q: i32,
        misses: usize,
        last: f32,
        note: LayerNote,
    }
    let min_frames = ((opts.min_seconds * frame_rate).ceil() as usize).max(2);
    let max_gap = ((0.08 * frame_rate).round() as usize).max(1);
    let semitone = |c: f32| (midi_of(c) - tuning).round() as i32;
    let mut out = Vec::new();
    let close = |b: Building, out: &mut Vec<LayerNote>| {
        let mut n = b.note;
        while n.cents.last().is_some_and(|&c| c <= 0.0) {
            n.cents.pop();
            n.level_db.pop();
        }
        let mut voiced: Vec<f32> = n.cents.iter().copied().filter(|&c| c > 0.0).collect();
        if voiced.len() < min_frames {
            return;
        }
        n.median_cents = percentile(&mut voiced, 0.5);
        out.push(n);
    };
    let mut active: Vec<Building> = Vec::new();
    for (f, frame) in voices.iter().enumerate() {
        let mut claimed = vec![false; frame.len()];
        let mut i = 0;
        while i < active.len() {
            let q = active[i].q;
            let last = active[i].last;
            let found = frame
                .iter()
                .enumerate()
                .position(|(k, v)| !claimed[k] && semitone(v.cents) == q)
                .or_else(|| {
                    frame.iter().enumerate().position(|(k, v)| {
                        !claimed[k]
                            && (semitone(v.cents) - q).abs() == 1
                            && (v.cents - last).abs() <= 60.0
                    })
                });
            let Some(k) = found else {
                let b = &mut active[i];
                b.misses += 1;
                b.note.cents.push(-1.0);
                b.note.level_db.push(-110.0);
                i += 1;
                continue;
            };
            claimed[k] = true;
            let v = frame[k];
            // A clearly louder frame after the note settled is a new attack.
            let reattack = {
                let n = &active[i].note;
                if n.cents.len() >= min_frames {
                    let recent: Vec<f32> = n
                        .cents
                        .iter()
                        .zip(&n.level_db)
                        .rev()
                        .filter(|(c, _)| **c > 0.0)
                        .take(3)
                        .map(|(_, l)| *l)
                        .collect();
                    let quiet = recent.iter().copied().fold(f32::INFINITY, f32::min);
                    !recent.is_empty() && v.level_db - quiet >= 8.0
                } else {
                    false
                }
            };
            if reattack {
                let old = std::mem::replace(
                    &mut active[i].note,
                    LayerNote {
                        layer: opts.layer,
                        start_frame: f,
                        ..LayerNote::default()
                    },
                );
                let tmp = Building {
                    q,
                    misses: 0,
                    last,
                    note: old,
                };
                close(tmp, &mut out);
            }
            let b = &mut active[i];
            b.note.cents.push(v.cents);
            b.note.level_db.push(v.level_db);
            b.misses = 0;
            b.last = v.cents;
            i += 1;
        }
        let (dead, keep): (Vec<Building>, Vec<Building>) =
            active.into_iter().partition(|b| b.misses > max_gap);
        active = keep;
        for b in dead {
            close(b, &mut out);
        }
        for (k, v) in frame.iter().enumerate() {
            if claimed[k] {
                continue;
            }
            let q = semitone(v.cents);
            if active.iter().any(|b| b.q == q) {
                continue;
            }
            active.push(Building {
                q,
                misses: 0,
                last: v.cents,
                note: LayerNote {
                    layer: opts.layer,
                    start_frame: f,
                    cents: vec![v.cents],
                    level_db: vec![v.level_db],
                    median_cents: 0.0,
                },
            });
        }
    }
    for b in active {
        close(b, &mut out);
    }
    out
}

/// Drops faint notes and notes that are an upper partial of a louder simultaneous note.
fn clean(notes: Vec<LayerNote>, global_max: f32) -> Vec<LayerNote> {
    let mean_level = |n: &LayerNote| {
        let v: Vec<f32> = n
            .cents
            .iter()
            .zip(&n.level_db)
            .filter(|(c, _)| **c > 0.0)
            .map(|(_, l)| *l)
            .collect();
        v.iter().sum::<f32>() / v.len().max(1) as f32
    };
    let levels: Vec<f32> = notes.iter().map(mean_level).collect();
    let mut keep: Vec<bool> = levels.iter().map(|&l| l >= global_max - 50.0).collect();
    for b in 0..notes.len() {
        if !keep[b] {
            continue;
        }
        for a in 0..notes.len() {
            if a == b {
                continue;
            }
            let up = notes[b].median_cents - notes[a].median_cents;
            if up < 1100.0 {
                continue;
            }
            let overlap = notes[a]
                .end_frame()
                .min(notes[b].end_frame())
                .saturating_sub(notes[a].start_frame.max(notes[b].start_frame));
            if (overlap as f32) < 0.6 * notes[b].cents.len() as f32 {
                continue;
            }
            let partial = (2..=6).any(|h| (up - 1200.0 * (h as f32).log2()).abs() < 40.0);
            if partial && levels[b] < levels[a] - 2.0 {
                keep[b] = false;
                break;
            }
        }
    }
    let mut out: Vec<LayerNote> = notes
        .into_iter()
        .zip(keep)
        .filter(|e| e.1)
        .map(|e| e.0)
        .collect();
    out.sort_by(|a, b| {
        a.start_frame
            .cmp(&b.start_frame)
            .then(a.median_cents.total_cmp(&b.median_cents))
    });
    out
}

/// The layer that holds most of a note's first four partials (weighted 1/h), among `among`
/// when given, and its share of the partials over all layers.
pub fn dominant_layer_of(
    note: &LayerNote,
    a: &LayerAnalysis,
    among: Option<&[usize]>,
) -> Option<(usize, f32)> {
    let mut score = vec![0f32; a.layers.len()];
    let mut total = 0f32;
    for (k, &c) in note.cents.iter().enumerate() {
        let f = note.start_frame + k;
        if c <= 0.0 || f >= a.frames {
            continue;
        }
        let f0 = super::pitch::hz_of_cents(c);
        for h in 1..=4 {
            let r = a.row_for_hz(f0 * f64::from(h)).round();
            if r < 0.0 || r >= a.rows as f64 {
                break;
            }
            let r = r as usize;
            for (l, layer) in a.layers.iter().enumerate() {
                let v = f32::from(layer.mask[f * a.rows + r]) / (255.0 * h as f32);
                score[l] += v;
                total += v;
            }
        }
    }
    let allowed = |l: usize| among.is_none_or(|s| s.contains(&l));
    let best =
        (0..score.len())
            .filter(|&l| allowed(l))
            .fold(None, |b: Option<usize>, l| match b {
                Some(x) if score[x] >= score[l] => Some(x),
                _ => Some(l),
            })?;
    let share = if total > 0.0 {
        score[best] / total
    } else {
        0.0
    };
    Some((best, share))
}

/// Whether two notes are the same note: they overlap for at least 40 % of the shorter and
/// their pitches are within 80 cents (folded to the nearest octave with `octaves`).
pub fn notes_duplicate(a: &LayerNote, b: &LayerNote, octaves: bool) -> bool {
    let overlap = a.end_frame().min(b.end_frame()) as i64 - a.start_frame.max(b.start_frame) as i64;
    let need = (0.4 * a.cents.len().min(b.cents.len()) as f64) as i64;
    if overlap < need {
        return false;
    }
    let mut d = (a.median_cents - b.median_cents).abs();
    if octaves {
        d = (d - 1200.0 * (d / 1200.0).round()).abs();
    }
    d < 80.0
}
