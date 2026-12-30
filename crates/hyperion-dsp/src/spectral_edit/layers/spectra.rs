//! The analysis grid of the layer finder: quantised per-bin level and pan, a log-frequency row
//! grid, and the foreground share of every cell (how much of it does not repeat).

use super::super::stft::{OfflineStft, StftLayout};
use super::super::{Job, SpectralError};
use crate::spectral::Complex32;

/// Floor of the quantised levels, dB.
pub(super) const FLOOR_DB: f32 = -110.0;
/// Steps per dB of the 8-bit level code (about 0.43 dB per step).
const DB_STEPS: f32 = 2.3;

/// Per-frame level and pan of the analysed audio.
#[derive(Debug, Clone)]
pub(super) struct Spectra {
    pub sample_rate: f64,
    pub frames: usize,
    pub bins: usize,
    pub rows: usize,
    pub bin_hz: f64,
    pub frame_rate: f64,
    pub low_log2: f64,
    pub high_log2: f64,
    /// `[frame * bins + bin]`: level code, see [`Spectra::db`].
    db_q: Vec<u8>,
    /// `[frame * bins + bin]`: pan, -127 left .. 127 right.
    pan_q: Vec<i8>,
    /// `[frame * rows + row]`: mean power of the row's bins, dB.
    pub row_db: Vec<f32>,
    /// `[frame * rows + row]`: energy-weighted pan of the row's bins, -1..1.
    pub row_pan: Vec<f32>,
}

impl Spectra {
    /// Level of `bin` in `frame`, dB (at least [`FLOOR_DB`]).
    pub fn db(&self, frame: usize, bin: usize) -> f32 {
        f32::from(self.db_q[frame * self.bins + bin]) / DB_STEPS + FLOOR_DB
    }

    /// Pan of `bin` in `frame`, -1..1.
    pub fn pan(&self, frame: usize, bin: usize) -> f32 {
        f32::from(self.pan_q[frame * self.bins + bin]) / 127.0
    }

    /// The bin nearest `hz` (may be past the last bin).
    pub fn bin_of(&self, hz: f64) -> usize {
        (hz / self.bin_hz).round().max(0.0) as usize
    }

    /// Fractional row of `hz`.
    pub fn row_of(&self, hz: f64) -> f64 {
        row_of_hz(hz, self.low_log2, self.high_log2, self.rows)
    }

    /// Centre frequency of a fractional row.
    pub fn hz_of(&self, row: f64) -> f64 {
        hz_of_row(row, self.low_log2, self.high_log2, self.rows)
    }

    /// Row nearest `hz`, clamped into the grid.
    pub fn row_index(&self, hz: f64) -> usize {
        (self.row_of(hz).round().max(0.0) as usize).min(self.rows - 1)
    }

    /// Seconds per frame.
    pub fn seconds(&self, frames: f64) -> f64 {
        frames / self.frame_rate
    }

    /// Frames in `seconds` (at least 1).
    pub fn frames_in(&self, seconds: f64) -> usize {
        ((seconds * self.frame_rate).round() as usize).max(1)
    }
}

/// Fractional row of `hz` on a log grid from `2^low` to `2^high` Hz.
pub(super) fn row_of_hz(hz: f64, low: f64, high: f64, rows: usize) -> f64 {
    (hz.max(1e-3).log2() - low) / (high - low) * (rows - 1) as f64
}

/// Inverse of [`row_of_hz`].
pub(super) fn hz_of_row(row: f64, low: f64, high: f64, rows: usize) -> f64 {
    (low + row / (rows - 1) as f64 * (high - low)).exp2()
}

/// Measures level and pan per bin and per row. Mono files read the one channel as both sides.
pub(super) fn analyse_spectra(
    audio: &[Vec<f32>],
    len: usize,
    sample_rate: f64,
    layout: &StftLayout,
    rows: usize,
    job: &mut Job<'_>,
) -> Result<Spectra, SpectralError> {
    let frames = layout.num_frames(len);
    let bins = layout.bins();
    let bin_hz = layout.bin_hz(1, sample_rate);
    let low_log2 = 30f64.log2();
    let high_log2 = (sample_rate * 0.5).log2();
    let mut sp = Spectra {
        sample_rate,
        frames,
        bins,
        rows,
        bin_hz,
        frame_rate: sample_rate / layout.hop() as f64,
        low_log2,
        high_log2,
        db_q: vec![0; frames * bins],
        pan_q: vec![0; frames * bins],
        row_db: vec![FLOOR_DB; frames * rows],
        row_pan: vec![0.0; frames * rows],
    };

    let row_bins = row_table(&sp);

    let left = &audio[0][..len.min(audio[0].len())];
    let right = audio.get(1).map_or(left, |r| &r[..len.min(r.len())]);
    let mut stft = OfflineStft::new(*layout)?;
    let mut spec_l = vec![Complex32::default(); bins];
    let mut spec_r = vec![Complex32::default(); bins];
    let mut mono = vec![0f32; bins];
    let mut energy_pan = vec![(0f32, 0f32); bins];
    let scale = 4.0 / layout.size() as f32;
    for f in 0..frames {
        if f % 64 == 0 {
            job.report(0.15 * f as f64 / frames.max(1) as f64)?;
        }
        stft.forward(left, layout.frame_start(f), &mut spec_l);
        if audio.len() > 1 {
            stft.forward(right, layout.frame_start(f), &mut spec_r);
        } else {
            spec_r.copy_from_slice(&spec_l);
        }
        let base = f * bins;
        for b in 0..bins {
            let l = spec_l[b].norm() * scale;
            let r = spec_r[b].norm() * scale;
            let m = 0.5 * (l + r);
            mono[b] = m;
            let db = 20.0 * m.max(1e-12).log10();
            sp.db_q[base + b] = ((db - FLOOR_DB) * DB_STEPS).round().clamp(0.0, 255.0) as u8;
            let pan = (r - l) / (l + r + 1e-12);
            sp.pan_q[base + b] = (pan * 127.0).round().clamp(-127.0, 127.0) as i8;
            energy_pan[b] = (m * m, pan);
        }
        let row_base = f * rows;
        for (r, &(first, last, centre)) in row_bins.iter().enumerate() {
            let (power, pan) = if first <= last {
                let mut e = 0.0;
                let mut p = 0.0;
                for &(eb, pb) in &energy_pan[first..=last] {
                    e += eb;
                    p += eb * pb;
                }
                let n = (last - first + 1) as f32;
                (e / n, if e > 0.0 { p / e } else { 0.0 })
            } else {
                // Narrower than a bin: interpolate between the neighbouring bins in dB.
                let b0 = (centre.floor().max(0.0) as usize).min(bins - 1);
                let b1 = (b0 + 1).min(bins - 1);
                let t = (centre - b0 as f64).clamp(0.0, 1.0) as f32;
                let d0 = 20.0 * mono[b0].max(1e-12).log10();
                let d1 = 20.0 * mono[b1].max(1e-12).log10();
                let db = d0 + (d1 - d0) * t;
                (
                    10f32.powf(db / 10.0),
                    energy_pan[b0].1 + (energy_pan[b1].1 - energy_pan[b0].1) * t,
                )
            };
            sp.row_db[row_base + r] = (10.0 * power.max(1e-30).log10()).max(FLOOR_DB);
            sp.row_pan[row_base + r] = pan;
        }
    }
    Ok(sp)
}

/// Bands of the frame vectors used to compare frames.
const SIMILARITY_BANDS: usize = 48;

/// Foreground share of every cell, `[frame * rows + row]`, 0..1: one minus the share of power
/// a repeating background explains. The background of a frame is the median of the frames
/// one loop period away (when the music loops) or of its most similar frames.
///
/// With `isolated` (the input is one separated part) everything within 70 dB of the loudest
/// cell counts as foreground.
pub(super) fn foreground(
    sp: &Spectra,
    isolated: bool,
    job: &mut Job<'_>,
) -> Result<Vec<f32>, SpectralError> {
    let (frames, rows) = (sp.frames, sp.rows);
    let mut fg = vec![0f32; frames * rows];
    if isolated {
        let peak = sp.row_db.iter().copied().fold(FLOOR_DB, f32::max);
        for (o, &d) in fg.iter_mut().zip(&sp.row_db) {
            *o = ((d - (peak - 70.0)) / 10.0).clamp(0.0, 1.0);
        }
        return Ok(fg);
    }

    // Normalised frame vectors over the musical range of rows.
    let first_row = 40.min(rows / 4);
    let last_row = rows.saturating_sub(20).max(first_row + SIMILARITY_BANDS);
    let span = (last_row - first_row) as f64 / SIMILARITY_BANDS as f64;
    let mut vectors = vec![0f32; frames * SIMILARITY_BANDS];
    for f in 0..frames {
        let v = &mut vectors[f * SIMILARITY_BANDS..(f + 1) * SIMILARITY_BANDS];
        for (k, out) in v.iter_mut().enumerate() {
            let a = first_row + (k as f64 * span) as usize;
            let b = (first_row + ((k + 1) as f64 * span) as usize)
                .max(a + 1)
                .min(rows);
            let a = a.min(b - 1);
            let row = &sp.row_db[f * rows + a..f * rows + b];
            *out = row.iter().sum::<f32>() / row.len() as f32;
        }
        let mean = v.iter().sum::<f32>() / v.len() as f32;
        let mut norm = 0.0;
        for x in v.iter_mut() {
            *x -= mean;
            norm += *x * *x;
        }
        let norm = norm.sqrt();
        if norm > 1e-9 {
            for x in v.iter_mut() {
                *x /= norm;
            }
        }
    }
    let vec_of = |f: usize| &vectors[f * SIMILARITY_BANDS..(f + 1) * SIMILARITY_BANDS];
    let dot =
        |a: usize, b: usize| -> f32 { vec_of(a).iter().zip(vec_of(b)).map(|(x, y)| x * y).sum() };

    let period = loop_period(frames, sp.frame_rate, &dot);
    job.report(0.18)?;

    let near = sp.frames_in(0.4);
    let reach = sp.frames_in(30.0);
    let mut set1: Vec<usize> = Vec::with_capacity(16);
    let mut set24: Vec<usize> = Vec::with_capacity(32);
    let mut similar: Vec<(f32, usize)> = Vec::new();
    let mut values = Vec::with_capacity(32);
    for f in 0..frames {
        if f % 32 == 0 {
            job.report(0.18 + 0.22 * f as f64 / frames.max(1) as f64)?;
        }
        set1.clear();
        set24.clear();
        if period > 0.0 {
            for mult in [1.0, 2.0, 4.0] {
                for k in -8i32..=8 {
                    if k == 0 {
                        continue;
                    }
                    let g = f as i64 + (f64::from(k) * mult * period).round() as i64;
                    if (0..frames as i64).contains(&g) {
                        if mult < 1.5 {
                            set1.push(g as usize)
                        } else {
                            set24.push(g as usize)
                        }
                    }
                }
            }
        }
        let use1 = set1.len() >= 4;
        let use24 = set24.len() >= 3;
        let mut fallback = false;
        if !use1 && !use24 {
            similar.clear();
            let lo = f.saturating_sub(reach);
            let hi = (f + reach).min(frames - 1);
            let mut g = lo;
            while g <= hi {
                if g.abs_diff(f) >= near {
                    similar.push((dot(f, g), g));
                }
                g += 2;
            }
            if similar.len() >= 3 {
                let k = similar.len().min(9);
                similar.select_nth_unstable_by(k - 1, |a, b| b.0.total_cmp(&a.0));
                similar.truncate(k);
                fallback = true;
            }
        }
        for r in 0..rows {
            let cur = sp.row_db[f * rows + r];
            let bg = if use1 || use24 {
                let mut bg = f32::NEG_INFINITY;
                if use1 {
                    values.clear();
                    values.extend(set1.iter().map(|&g| sp.row_db[g * rows + r]));
                    bg = bg.max(percentile(&mut values, 0.5));
                }
                if use24 {
                    values.clear();
                    values.extend(set24.iter().map(|&g| sp.row_db[g * rows + r]));
                    bg = bg.max(percentile(&mut values, 0.4));
                }
                Some(bg)
            } else if fallback {
                values.clear();
                values.extend(similar.iter().map(|&(_, g)| sp.row_db[g * rows + r]));
                Some(percentile(&mut values, 0.5))
            } else {
                None
            };
            fg[f * rows + r] = bg.map_or(0.0, |bg| {
                let bg = bg.min(cur);
                1.0 - 10f32.powf((bg - cur) / 10.0)
            });
        }
    }
    Ok(fg)
}

/// The loop length of the music in frames (fractional), or 0 when it does not loop clearly.
fn loop_period(frames: usize, frame_rate: f64, dot: &dyn Fn(usize, usize) -> f32) -> f64 {
    let min_lag = ((0.8 * frame_rate).round() as usize).max(2);
    let max_lag = (frames / 3).min((8.0 * frame_rate).round() as usize);
    if max_lag < 2 * min_lag {
        return 0.0;
    }
    let mut ac = vec![0f32; max_lag + 1];
    for (lag, out) in ac.iter_mut().enumerate().skip(min_lag) {
        let mut sum = 0.0;
        let mut n = 0;
        let mut f = 0;
        while f + lag < frames {
            sum += dot(f, f + lag);
            n += 1;
            f += 2;
        }
        *out = if n > 0 { sum / n as f32 } else { 0.0 };
    }
    let mut best = (0.0f64, f32::NEG_INFINITY);
    let mut p = min_lag as f64;
    while p <= max_lag as f64 * 0.5 {
        let mut sum = 0.0;
        let mut n = 0;
        let mut k = 1.0;
        while (k * p).round() as usize <= max_lag {
            sum += ac[(k * p).round() as usize];
            n += 1;
            k += 1.0;
        }
        if n >= 2 {
            let score = sum / n as f32;
            if score > best.1 + 0.01 {
                best = (p, score);
            }
        }
        p += 0.25;
    }
    if best.1 < 0.6 { 0.0 } else { best.0 }
}

/// The element at fraction `p` (0..1) of `v` in sorted order (reorders `v`).
pub(super) fn percentile(v: &mut [f32], p: f32) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    let k = ((v.len() - 1) as f32 * p.clamp(0.0, 1.0)) as usize;
    let (_, x, _) = v.select_nth_unstable_by(k, f32::total_cmp);
    *x
}

/// Median of a copy of `v`.
pub(super) fn median_of(v: &[f32]) -> f32 {
    let mut c = v.to_vec();
    percentile(&mut c, 0.5)
}

/// Bins of each row: those within half a row of its centre, and the fractional centre bin for
/// rows narrower than a bin (they interpolate).
fn row_table(sp: &Spectra) -> Vec<(usize, usize, f64)> {
    (0..sp.rows)
        .map(|r| {
            let lo = sp.hz_of(r as f64 - 0.5) / sp.bin_hz;
            let hi = sp.hz_of(r as f64 + 0.5) / sp.bin_hz;
            let first = lo.ceil().max(0.0) as usize;
            let last = (hi.floor().max(0.0) as usize).min(sp.bins - 1);
            (first, last, sp.hz_of(r as f64) / sp.bin_hz)
        })
        .collect()
}

/// Power per cell of the layer grid, `[frame * rows + row]`: the mean power of the row's
/// bins, averaged over the first two channels.
pub(super) fn row_power(
    audio: &[Vec<f32>],
    len: usize,
    sample_rate: f64,
    layout: &StftLayout,
    rows: usize,
    job: &Job<'_>,
) -> Result<Vec<f32>, SpectralError> {
    let frames = layout.num_frames(len);
    let bins = layout.bins();
    let grid = Spectra {
        sample_rate,
        frames,
        bins,
        rows,
        bin_hz: layout.bin_hz(1, sample_rate),
        frame_rate: sample_rate / layout.hop() as f64,
        low_log2: 30f64.log2(),
        high_log2: (sample_rate * 0.5).log2(),
        db_q: Vec::new(),
        pan_q: Vec::new(),
        row_db: Vec::new(),
        row_pan: Vec::new(),
    };
    let table = row_table(&grid);
    let channels = audio.len().clamp(1, 2);
    let mut out = vec![0f32; frames * rows];
    let mut stft = OfflineStft::new(*layout)?;
    let mut spec = vec![Complex32::default(); bins];
    let mut power = vec![0f32; bins];
    let norm = 4.0 / layout.size() as f32;
    for f in 0..frames {
        if f % 64 == 0 {
            job.check()?;
        }
        power.iter_mut().for_each(|p| *p = 0.0);
        for ch in audio.iter().take(channels) {
            stft.forward(&ch[..len.min(ch.len())], layout.frame_start(f), &mut spec);
            for (p, x) in power.iter_mut().zip(&spec) {
                *p += x.norm_sqr() * norm * norm / channels as f32;
            }
        }
        for (r, &(first, last, centre)) in table.iter().enumerate() {
            out[f * rows + r] = if first <= last {
                power[first..=last].iter().sum::<f32>() / (last - first + 1) as f32
            } else {
                let c = centre.clamp(0.0, bins as f64 - 1.001);
                let b0 = c.floor() as usize;
                let t = (c - b0 as f64) as f32;
                power[b0] + (power[b0 + 1] - power[b0]) * t
            };
        }
    }
    Ok(out)
}
