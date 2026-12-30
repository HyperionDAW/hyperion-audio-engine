//! Note editing: move a note's pitch, timing, level, vibrato, drift and formants.
//!
//! An edited note is first taken out of the audio with a harmonic comb that follows its
//! original pitch curve. It is then played back in with a bank of sine partials that
//! follow the new curve. The partial levels are measured per frame and per channel from the
//! original, so place and timbre carry over. Unless the formants are shifted, a transposed
//! note keeps its spectral envelope where it was in Hz. Everything else in the file is left
//! alone.

use super::super::document::Planar;
use super::super::stft::{OfflineStft, process_frames};
use super::super::{Job, SpectralError, db_to_gain, smooth_step};
use super::pitch::hz_of_cents;
use super::{LayerAnalysis, LayerNote};
use crate::spectral::Complex32;

/// Partials measured and resynthesised per note.
const PARTIALS: usize = 40;

/// Changes to one note. [`NoteEdit::default`] changes nothing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NoteEdit {
    /// Transposition, cents.
    pub pitch_cents: f32,
    /// Move in time, seconds.
    pub time_shift: f64,
    /// Level change, dB.
    pub gain_db: f32,
    /// Depth of the performed vibrato: 0 flat, 1 as sung, 2 twice as deep.
    pub vibrato_scale: f32,
    /// Extra vibrato depth, cents (sine amplitude), in phase with the performed vibrato.
    pub vibrato_add_cents: f32,
    /// Rate of the extra vibrato, Hz.
    pub vibrato_rate_hz: f32,
    /// How far slow pitch drift is pulled to the note's median, 0..1.
    pub drift_flatten: f32,
    /// Formant shift, semitones.
    pub formant_semis: f32,
    /// Remove the note.
    pub deleted: bool,
}

impl Default for NoteEdit {
    fn default() -> Self {
        Self {
            pitch_cents: 0.0,
            time_shift: 0.0,
            gain_db: 0.0,
            vibrato_scale: 1.0,
            vibrato_add_cents: 0.0,
            vibrato_rate_hz: 5.5,
            drift_flatten: 0.0,
            formant_semis: 0.0,
            deleted: false,
        }
    }
}

impl NoteEdit {
    /// Whether the edit leaves the note as it is (the vibrato rate alone changes nothing).
    pub fn is_identity(&self) -> bool {
        !self.deleted
            && self.pitch_cents.abs() < 0.5
            && self.time_shift.abs() < 1e-4
            && self.gain_db.abs() < 0.01
            && (self.vibrato_scale - 1.0).abs() < 1e-3
            && self.vibrato_add_cents.abs() < 0.5
            && self.drift_flatten < 1e-3
            && self.formant_semis.abs() < 0.01
    }

    /// Whether every number of the edit is finite.
    fn is_finite(&self) -> bool {
        self.time_shift.is_finite()
            && [
                self.pitch_cents,
                self.gain_db,
                self.vibrato_scale,
                self.vibrato_add_cents,
                self.vibrato_rate_hz,
                self.drift_flatten,
                self.formant_semis,
            ]
            .iter()
            .all(|v| v.is_finite())
    }
}

/// The note's pitch with gaps bridged by straight lines (edges hold the nearest value).
fn bridged(cents: &[f32]) -> Vec<f32> {
    let voiced: Vec<usize> = (0..cents.len()).filter(|&i| cents[i] > 0.0).collect();
    let (Some(&first), Some(&last)) = (voiced.first(), voiced.last()) else {
        return cents.to_vec();
    };
    let mut out = cents.to_vec();
    for x in &mut out[..first] {
        *x = cents[first];
    }
    for x in &mut out[last + 1..] {
        *x = cents[last];
    }
    for w in voiced.windows(2) {
        let (a, b) = (w[0], w[1]);
        for i in a + 1..b {
            let t = (i - a) as f32 / (b - a) as f32;
            out[i] = cents[a] + (cents[b] - cents[a]) * t;
        }
    }
    out
}

/// The new pitch curve of `note` under `edit`: the curve is split into its slow part (a
/// ±0.1 s moving average: the note and its drift) and its fast part (vibrato and jitter);
/// drift is pulled towards the median, vibrato scaled, extra vibrato added, then everything
/// transposed. Gaps stay gaps (`-1`).
pub fn edited_curve(note: &LayerNote, frame_rate: f64, edit: &NoteEdit) -> Vec<f32> {
    let n = note.cents.len();
    let filled = bridged(&note.cents);
    let half = ((0.1 * frame_rate) as usize).max(1);
    let mut prefix = vec![0f64; n + 1];
    for i in 0..n {
        prefix[i + 1] = prefix[i] + f64::from(filled[i]);
    }
    let slow: Vec<f32> = (0..n)
        .map(|i| {
            let lo = i.saturating_sub(half);
            let hi = (i + half).min(n - 1);
            ((prefix[hi + 1] - prefix[lo]) / (hi - lo + 1) as f64) as f32
        })
        .collect();
    let fast: Vec<f32> = filled.iter().zip(&slow).map(|(f, s)| f - s).collect();
    let w = std::f64::consts::TAU * f64::from(edit.vibrato_rate_hz);
    // Line the added vibrato up with the performed one at that rate.
    let phase = if edit.vibrato_add_cents.abs() > 0.0 {
        let (mut s, mut c) = (0f64, 0f64);
        for (i, &v) in fast.iter().enumerate() {
            let t = i as f64 / frame_rate;
            s += f64::from(v) * (w * t).sin();
            c += f64::from(v) * (w * t).cos();
        }
        if s.abs() + c.abs() > 1e-6 {
            c.atan2(s)
        } else {
            0.0
        }
    } else {
        0.0
    };
    let keep_drift = 1.0 - edit.drift_flatten.clamp(0.0, 1.0);
    (0..n)
        .map(|i| {
            if note.cents[i] <= 0.0 {
                return -1.0;
            }
            let t = i as f64 / frame_rate;
            let base = note.median_cents + (slow[i] - note.median_cents) * keep_drift;
            base + fast[i] * edit.vibrato_scale
                + edit.vibrato_add_cents * (w * t + phase).sin() as f32
                + edit.pitch_cents
        })
        .collect()
}

/// Highest partial frequency, Hz.
fn partial_limit(sample_rate: f64) -> f64 {
    (0.45 * sample_rate).min(12_000.0)
}

/// Removal mask on the layer grid: the harmonic comb of every note along its original
/// curve, with the neighbouring frames at 60 %.
fn removal_mask(a: &LayerAnalysis, notes: &[&LayerNote]) -> Vec<f32> {
    let rows = a.rows;
    let bin_hz = a.layout.bin_hz(1, a.sample_rate);
    let top = partial_limit(a.sample_rate);
    let mut mask = vec![0f32; a.frames * rows];
    for note in notes {
        for (k, &c) in note.cents.iter().enumerate() {
            if c <= 0.0 {
                continue;
            }
            let f0 = hz_of_cents(c);
            for (df, weight) in [(-1i64, 0.6f32), (0, 1.0), (1, 0.6)] {
                let f = (note.start_frame + k) as i64 + df;
                if f < 0 || f >= a.frames as i64 {
                    continue;
                }
                let f = f as usize;
                let mut h = 1;
                loop {
                    let hz = f0 * f64::from(h);
                    if hz >= top {
                        break;
                    }
                    // Fully out across the window's main lobe (±2 bins, or 0.45 semitone
                    // when wider), then a smooth edge one bin wide.
                    let inner = (2.0 * bin_hz).max(hz * ((0.45f64 / 12.0).exp2() - 1.0));
                    let outer = inner + bin_hz;
                    if h > 4 && f0 < 2.0 * outer + bin_hz {
                        break;
                    }
                    let rc = a.row_for_hz(hz);
                    let below = (
                        rc - a.row_for_hz((hz - inner).max(1.0)),
                        rc - a.row_for_hz((hz - outer).max(1.0)),
                    );
                    let above = (a.row_for_hz(hz + inner) - rc, a.row_for_hz(hz + outer) - rc);
                    let r0 = (rc - below.1).floor().max(0.0) as usize;
                    let r1 = ((rc + above.1).ceil().max(0.0) as usize).min(rows - 1);
                    for r in r0..=r1 {
                        let d = r as f64 - rc;
                        let (inn, out) = if d < 0.0 { below } else { above };
                        let d = d.abs();
                        let v = if d <= inn {
                            1.0
                        } else {
                            1.0 - smooth_step(((d - inn) / (out - inn).max(1e-6)) as f32)
                        } * weight;
                        let cell = &mut mask[f * rows + r];
                        *cell = cell.max(v);
                    }
                    h += 1;
                }
            }
        }
    }
    mask
}

/// Partial amplitudes of `note` in one channel, `[frame][partial]` (0 where unvoiced or
/// above the limit).
///
/// Each amplitude comes from the energy of the bins within 0.45 f0 of the partial (at least
/// ±1.5 bins), through Parseval: a sine of amplitude `A` puts `(A/2)² · N · Σw²` into the
/// positive-frequency bins around it, for any window. A peak bin alone reads far too low
/// once vibrato smears an upper partial across several bins within one frame, or when the
/// tracked pitch is a little off; that made resynthesised sung notes several dB quieter.
fn measure_partials(
    signal: &[f32],
    a: &LayerAnalysis,
    note: &LayerNote,
    stft: &mut OfflineStft,
    spec: &mut [Complex32],
) -> Vec<[f32; PARTIALS]> {
    let bins = a.layout.bins();
    let bin_hz = a.layout.bin_hz(1, a.sample_rate);
    let window_energy: f64 = stft.window().iter().map(|w| f64::from(*w).powi(2)).sum();
    let scale = 4.0 / (a.layout.size() as f64 * window_energy).max(1e-30);
    let top = partial_limit(a.sample_rate);
    let mut out = vec![[0f32; PARTIALS]; note.cents.len()];
    let mut power = vec![0f64; bins];
    for (k, &c) in note.cents.iter().enumerate() {
        let f = note.start_frame + k;
        if c <= 0.0 || f >= a.frames {
            continue;
        }
        stft.forward(signal, a.layout.frame_start(f), spec);
        for (p, x) in power.iter_mut().zip(spec.iter()) {
            *p = f64::from(x.re).powi(2) + f64::from(x.im).powi(2);
        }
        let f0 = hz_of_cents(c);
        let half = (0.45 * f0 / bin_hz).max(1.5);
        for (h, slot) in out[k].iter_mut().enumerate() {
            let hz = f0 * (h + 1) as f64;
            let centre = hz / bin_hz;
            if hz > top || centre + 1.0 >= bins as f64 {
                break;
            }
            let lo = (centre - half).ceil().max(1.0) as usize;
            let hi = ((centre + half).floor() as usize).min(bins - 2);
            let energy: f64 = power.get(lo..=hi).map_or(0.0, |band| band.iter().sum());
            *slot = (energy * scale).sqrt() as f32;
        }
    }
    out
}

/// Level of the original spectral envelope at `hz` in one frame, from the measured partials
/// of a fundamental `f0` (interpolated in dB between partials; ramps to 0 below `f0`).
fn envelope(amps: &[f32; PARTIALS], hz: f64, f0: f64) -> f32 {
    let pos = hz / f0;
    if pos < 1.0 {
        return amps[0] * pos.max(0.0) as f32;
    }
    let h0 = pos.floor() as usize;
    if h0 >= PARTIALS {
        return 0.0;
    }
    let a0 = amps[h0 - 1].max(1e-7);
    let a1 = if h0 < PARTIALS { amps[h0] } else { 0.0 }.max(1e-7);
    let t = (pos - h0 as f64) as f32;
    let db = 20.0 * a0.log10() * (1.0 - t) + 20.0 * a1.log10() * t;
    10f32.powf(db / 20.0)
}

/// Renders the edits (`(note index, edit)`) into a copy of `audio`, the analysed file. Each
/// edited note (deleted ones too) is removed along its original curve; every edited note
/// that is not deleted is then resynthesised along its new curve, moved and scaled. Edits
/// that change nothing, edits with a number that is not finite (unless the note is deleted) and
/// indices past `notes` are skipped.
///
/// # Errors
/// [`SpectralError::Cancelled`] when `job` is cancelled; [`SpectralError::Fft`] if the FFT
/// cannot be planned.
pub fn render_note_edits(
    audio: &[Vec<f32>],
    a: &LayerAnalysis,
    notes: &[LayerNote],
    edits: &[(usize, NoteEdit)],
    job: &mut Job<'_>,
) -> Result<Planar, SpectralError> {
    let mut active: Vec<(usize, NoteEdit)> = edits
        .iter()
        .copied()
        .filter(|(i, e)| *i < notes.len() && !e.is_identity() && (e.deleted || e.is_finite()))
        .collect();
    active.sort_by_key(|e| e.0);
    active.dedup_by_key(|e| e.0);
    if active.is_empty() || a.frames == 0 {
        return Ok(audio.to_vec());
    }
    let sr = a.sample_rate;

    // Take the edited notes out.
    let targets: Vec<&LayerNote> = active.iter().map(|&(i, _)| &notes[i]).collect();
    let mask = removal_mask(a, &targets);
    let rows = a.rows;
    let layout = a.layout;
    let bin_rows: Vec<f64> = (0..layout.bins())
        .map(|b| {
            a.row_for_hz(layout.bin_hz(b, sr).max(1.0))
                .clamp(0.0, (rows - 1) as f64)
        })
        .collect();
    let input: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
    let mut out = job.scoped(0.0, 0.5, |j| {
        process_frames(&input, &layout, j, |_, frame, bins| {
            let fa = (frame as f64).min((a.frames - 1) as f64);
            let f0 = fa.floor() as usize;
            let f1 = (f0 + 1).min(a.frames - 1);
            let tf = (fa - f0 as f64) as f32;
            for (x, &row) in bins.iter_mut().zip(&bin_rows) {
                let r0 = row.floor() as usize;
                let r1 = (r0 + 1).min(rows - 1);
                let tr = (row - r0 as f64) as f32;
                let at = |f: usize, r: usize| mask[f * rows + r];
                let m0 = at(f0, r0) + (at(f0, r1) - at(f0, r0)) * tr;
                let m1 = at(f1, r0) + (at(f1, r1) - at(f1, r0)) * tr;
                *x *= 1.0 - (m0 + (m1 - m0) * tf).clamp(0.0, 1.0);
            }
        })
    })?;

    // Play them back in along their new curves.
    let frame_rate = sr / layout.hop() as f64;
    let mut stft = OfflineStft::new(layout)?;
    let mut spec = vec![Complex32::default(); layout.bins()];
    let top = partial_limit(sr);
    let fade = ((0.008 * sr) as usize).max(16);
    let total = active.len();
    for (done, &(index, edit)) in active.iter().enumerate() {
        job.report(0.5 + 0.5 * done as f64 / total as f64)?;
        if edit.deleted {
            continue;
        }
        let note = &notes[index];
        let len = note.cents.len();
        if len == 0 {
            continue;
        }
        let curve = edited_curve(note, frame_rate, &edit);
        let formant = (f64::from(edit.formant_semis) / 12.0).exp2();
        let gain = db_to_gain(edit.gain_db);
        let s0 = (a.frame_seconds(note.start_frame as f64) * sr)
            .floor()
            .max(0.0) as usize;
        let s1 = (a.frame_seconds((note.end_frame() - 1) as f64) * sr)
            .ceil()
            .max(0.0) as usize;
        let shift = (edit.time_shift * sr).round() as i64;
        let span = s1.saturating_sub(s0) + 1;
        for (ch, signal) in audio.iter().enumerate() {
            let amps = measure_partials(signal, a, note, &mut stft, &mut spec);
            let mut phase = [0f64; PARTIALS];
            for s in s0..=s1 {
                let o = s as i64 + shift;
                if o < 0 || o >= out[ch].len() as i64 {
                    continue;
                }
                let kf = (a.seconds_to_frame(s as f64 / sr) - note.start_frame as f64)
                    .clamp(0.0, (len - 1) as f64);
                let k0 = kf.floor() as usize;
                let k1 = (k0 + 1).min(len - 1);
                let (v0, v1) = (note.cents[k0] > 0.0, note.cents[k1] > 0.0);
                let (k0, k1, t) = match (v0, v1) {
                    (false, false) => continue,
                    (true, false) => (k0, k0, 0.0),
                    (false, true) => (k1, k1, 0.0),
                    (true, true) => (k0, k1, kf - k0 as f64),
                };
                let lerp = |x: f32, y: f32| x + (y - x) * t as f32;
                let old_c = lerp(note.cents[k0], note.cents[k1]);
                let new_c = lerp(curve[k0], curve[k1]);
                let new_f0 = hz_of_cents(new_c);
                let i = s - s0;
                let env = ((i + 1).min(span - i) as f32 / fade as f32).min(1.0);
                let direct = (new_c - old_c).abs() < 1.0 && (formant - 1.0).abs() < 1e-6;
                let (f0a, f0b) = (hz_of_cents(note.cents[k0]), hz_of_cents(note.cents[k1]));
                let mut y = 0f64;
                for h in 0..PARTIALS {
                    let hz = new_f0 * (h + 1) as f64;
                    if hz > top {
                        break;
                    }
                    let amp = if direct {
                        lerp(amps[k0][h], amps[k1][h])
                    } else {
                        let probe = hz / formant;
                        lerp(
                            envelope(&amps[k0], probe, f0a),
                            envelope(&amps[k1], probe, f0b),
                        )
                    };
                    phase[h] += std::f64::consts::TAU * hz / sr;
                    y += f64::from(amp) * phase[h].sin();
                }
                out[ch][o as usize] += y as f32 * env * gain;
            }
        }
    }
    job.report(1.0)?;
    Ok(out)
}
