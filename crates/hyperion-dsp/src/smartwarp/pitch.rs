//! SmartWarp pitch analysis: spectral peaks, concert tuning, chroma, key, bar chords and the
//! percussive share of a clip.
//!
//! - **Tuning**: amplitude-weighted circular mean of every 80–2500 Hz spectral peak's
//!   deviation from the nearest equal-tempered semitone (A440); its resultant length is the
//!   confidence.
//! - **Chroma**: tuning-corrected peaks (MIDI 28–98, within 0.4 semitone of a note) add
//!   `sqrt(amplitude) * (1 - 2 * distance)` to their pitch class per frame; notes below MIDI 55
//!   also feed a bass chroma.
//! - **Key**: Pearson correlation of the clip chroma with the Krumhansl–Kessler major and
//!   minor profiles in all 24 keys; relative major/minor is settled later by bass and cadence.
//! - **Chords**: best of 24 major/minor triad templates (cosine) with a bonus when the bass
//!   agrees with the root.
//! - **Percussive share**: median-filter HPSS (17 frames × 17 bins) over at most 30 s.

use crate::spectral::{RealFft, periodic_hann};

use super::analysis::frame_size_for;

/// Energy per pitch class (C = 0 … B = 11).
pub type Chroma = [f32; 12];

/// A major or minor triad (`root < 0`: no chord, silence or unpitched).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Chord {
    /// Root pitch class 0..12, or -1 for no chord.
    pub root: i32,
    /// Minor triad.
    pub minor: bool,
    /// Template score (cosine plus bass bonus).
    pub score: f32,
}

impl Default for Chord {
    fn default() -> Self {
        Self {
            root: -1,
            minor: false,
            score: 0.0,
        }
    }
}

impl Chord {
    /// `"N"` for no chord, otherwise the root name with an `m` suffix for minor (`"Am"`).
    pub fn name(&self) -> String {
        if self.root < 0 {
            "N".to_owned()
        } else {
            format!(
                "{}{}",
                note_name(self.root),
                if self.minor { "m" } else { "" }
            )
        }
    }
}

/// Sharp-spelled name of a pitch class (`0 = "C"`), `"?"` outside 0..12.
pub fn note_name(pitch_class: i32) -> &'static str {
    const NAMES: [&str; 12] = [
        "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
    ];
    usize::try_from(pitch_class)
        .ok()
        .and_then(|i| NAMES.get(i))
        .copied()
        .unwrap_or("?")
}

/// Chroma transposed up by `semitones` (negative = down).
pub fn rotate_chroma(c: &Chroma, semitones: i32) -> Chroma {
    let mut out = [0.0; 12];
    for (pc, &v) in c.iter().enumerate() {
        out[(pc as i32 + semitones).rem_euclid(12) as usize] = v;
    }
    out
}

/// Pearson correlation of two chroma vectors (the cosine of what is left after each one's
/// mean is taken off, so a flat or all-positive chroma does not look alike everything); 0 when
/// either is (near) silent or flat.
pub fn chroma_correlation(a: &Chroma, b: &Chroma) -> f32 {
    let mean = |c: &Chroma| c.iter().map(|&v| f64::from(v)).sum::<f64>() / 12.0;
    let (ma, mb) = (mean(a), mean(b));
    let (mut ab, mut aa, mut bb) = (0.0f64, 0.0f64, 0.0f64);
    for (&x, &y) in a.iter().zip(b) {
        let (x, y) = (f64::from(x) - ma, f64::from(y) - mb);
        ab += x * y;
        aa += x * x;
        bb += y * y;
    }
    if aa > 1.0e-12 && bb > 1.0e-12 {
        (ab / (aa * bb).sqrt()) as f32
    } else {
        0.0
    }
}

/// Cosine similarity of two chroma vectors; 0 when either is (near) silent.
pub fn chroma_cosine(a: &Chroma, b: &Chroma) -> f32 {
    let (mut ab, mut aa, mut bb) = (0.0f64, 0.0f64, 0.0f64);
    for (&x, &y) in a.iter().zip(b) {
        let (x, y) = (f64::from(x), f64::from(y));
        ab += x * y;
        aa += x * x;
        bb += y * y;
    }
    if aa > 1.0e-12 && bb > 1.0e-12 {
        (ab / (aa * bb).sqrt()) as f32
    } else {
        0.0
    }
}

/// How well each of the twelve scales fits a chroma: the fit of the major key on that note plus
/// the fit of its relative minor, which uses the same seven notes. `None` for a silent or a
/// flat chroma.
pub(crate) fn scale_fit(chroma: &Chroma) -> Option<[f64; 12]> {
    let keys = crate::key_profile::detect(&chroma.map(f64::from), None)?.scores;
    Some(core::array::from_fn(|note| {
        keys[2 * note] + keys[2 * ((note + 9) % 12) + 1]
    }))
}

/// How much two clips share their scale when the second one is moved up by `semitones`
/// (0 = nothing in common, 1 = the same notes with the same weight).
pub(crate) fn scale_likeness(a: &[f64; 12], b: &[f64; 12], semitones: i32) -> f64 {
    let (mut ab, mut aa, mut bb) = (0.0f64, 0.0f64, 0.0f64);
    for (note, &y) in b.iter().enumerate() {
        let x = a[(note as i32 + semitones).rem_euclid(12) as usize];
        ab += x * y;
        aa += x * x;
        bb += y * y;
    }
    if aa > 1.0e-12 && bb > 1.0e-12 {
        0.5 + 0.5 * ab / (aa * bb).sqrt()
    } else {
        0.5
    }
}

/// The share of `b`'s notes, moved up by `semitones`, that `a` hardly plays (0 = `a` plays them
/// all). Overtones leave a little of every note, so the mean of each clip's four weakest notes is
/// taken off first.
pub(crate) fn foreign_notes(a: &Chroma, b: &Chroma, semitones: i32) -> f64 {
    let shares = |chroma: &Chroma| {
        let notes = chroma.map(f64::from);
        let mut sorted = notes;
        sorted.sort_by(f64::total_cmp);
        let floor = sorted[..4].iter().sum::<f64>() / 4.0;
        let own = notes.map(|v| (v - floor).max(0.0));
        let sum = own.iter().sum::<f64>().max(1.0e-12);
        own.map(|v| v / sum)
    };
    let (a, b) = (shares(a), shares(b));
    b.iter()
        .enumerate()
        .map(|(note, share)| {
            let there = a[(note as i32 + semitones).rem_euclid(12) as usize];
            // A note with its fair twelfth of the weight belongs to `a`.
            share * (1.0 - 12.0 * there).max(0.0)
        })
        .sum()
}

/// Chroma scaled to unit length (unchanged when silent).
pub fn normalised(mut c: Chroma) -> Chroma {
    let sum: f64 = c.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
    if sum > 1.0e-18 {
        let len = sum.sqrt();
        for v in &mut c {
            *v = (f64::from(*v) / len) as f32;
        }
    }
    c
}

/// Best of the 24 major/minor triads for `chroma`, +0.12 when the dominant bass pitch class
/// (at least 30 % of the bass energy) is the root. No chord when `energy <= silent_below`.
pub fn best_chord(chroma: &Chroma, bass: &Chroma, energy: f32, silent_below: f32) -> Chord {
    let mut best = Chord::default();
    if energy <= silent_below {
        return best;
    }
    let bass_total: f32 = bass.iter().sum();
    let mut bass_root = -1;
    let mut bass_peak = 0.0f32;
    for (pc, &v) in bass.iter().enumerate() {
        if v > bass_peak {
            bass_peak = v;
            bass_root = pc as i32;
        }
    }
    if bass_total <= 0.0 || bass_peak < bass_total * 0.3 {
        bass_root = -1;
    }
    for root in 0..12 {
        for minor in [false, true] {
            let mut t = [0.0f32; 12];
            t[root as usize] = 1.0;
            t[((root + if minor { 3 } else { 4 }) % 12) as usize] = 1.0;
            t[((root + 7) % 12) as usize] = 1.0;
            let score = chroma_cosine(chroma, &t) + if bass_root == root { 0.12 } else { 0.0 };
            if score > best.score {
                best = Chord { root, minor, score };
            }
        }
    }
    best
}

/// Pitch content of a peak-normalised mono clip.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct PitchData {
    pub tuning_cents: f64,
    pub tuning_confidence: f32,
    pub chroma: Chroma,
    pub frame_times: Vec<f64>,
    pub frames: Vec<Chroma>,
    pub bass_frames: Vec<Chroma>,
    pub key_root: i32,
    pub key_minor: bool,
    pub key_confidence: f32,
    /// Correlation per key, index `root * 2 + minor`.
    pub key_scores: [f64; 24],
    /// Share of the sounding frames that one harmonic series explains: a single melodic line
    /// (a lead, a voice, a bowed instrument) reads near 1, chords and full mixes far below.
    pub mono_ratio: f32,
}

/// One spectral peak: frame index, frequency (Hz) and interpolated amplitude.
struct Peak {
    frame: usize,
    frequency: f64,
    amplitude: f32,
}

/// Spectral peaks (≈170 ms frames, 75 % overlap), tuning, chroma and key of `x`.
pub(crate) fn analyse_pitch(x: &[f32], rate: f64) -> PitchData {
    let mut d = PitchData {
        key_root: -1,
        ..PitchData::default()
    };
    let n = frame_size_for(0.17 * rate);
    let hop = n / 4;
    let bins = n / 2 + 1;
    let Ok(mut fft) = RealFft::new(n) else {
        return d;
    };
    let mut window = vec![0.0f32; n];
    periodic_hann(&mut window);
    let frames = x.len() / hop + 1;
    let k_lo = ((55.0 * n as f64 / rate).floor() as usize).max(2);
    let k_hi = ((4200.0 * n as f64 / rate).ceil() as usize).min(bins - 3);
    let mut frame = vec![0.0f32; n];
    let mut mag = vec![0.0f32; bins];
    let mut peaks = Vec::new();
    let mut loudest = 0.0f32;
    for t in 0..frames {
        load_frame(x, t * hop, &window, &mut frame);
        fft.magnitudes(&frame, &mut mag);
        let frame_max = mag[k_lo..=k_hi].iter().fold(0.0f32, |m, &v| m.max(v));
        for k in k_lo..=k_hi {
            let m = mag[k];
            if m <= frame_max * 0.01
                || m <= mag[k - 1]
                || m < mag[k + 1]
                || m <= mag[k - 2]
                || m < mag[k + 2]
            {
                continue;
            }
            // Parabolic interpolation on log magnitudes.
            let alpha = (f64::from(mag[k - 1]) + 1.0e-12).ln();
            let beta = (f64::from(m) + 1.0e-12).ln();
            let gamma = (f64::from(mag[k + 1]) + 1.0e-12).ln();
            let denominator = alpha - 2.0 * beta + gamma;
            let delta = if denominator < 0.0 {
                (0.5 * (alpha - gamma) / denominator).clamp(-0.5, 0.5)
            } else {
                0.0
            };
            let amplitude = (beta - 0.25 * (alpha - gamma) * delta).exp() as f32;
            peaks.push(Peak {
                frame: t,
                frequency: (k as f64 + delta) * rate / n as f64,
                amplitude,
            });
            loudest = loudest.max(amplitude);
        }
    }
    let floor = loudest * 1.0e-3;

    // Tuning: circular mean of the deviation from the semitone grid.
    let (mut sx, mut sy, mut sw) = (0.0f64, 0.0f64, 0.0f64);
    for p in &peaks {
        if p.amplitude < floor || p.frequency < 80.0 || p.frequency > 2500.0 {
            continue;
        }
        let cents = 1200.0 * (p.frequency / 440.0).log2();
        let deviation = cents - 100.0 * (cents / 100.0).round();
        let angle = std::f64::consts::TAU * deviation / 100.0;
        let w = f64::from(p.amplitude);
        sx += w * angle.cos();
        sy += w * angle.sin();
        sw += w;
    }
    if sw > 0.0 {
        d.tuning_cents = sy.atan2(sx) * 100.0 / std::f64::consts::TAU;
        d.tuning_confidence = ((sx * sx + sy * sy).sqrt() / sw) as f32;
    }

    d.frame_times = (0..frames).map(|t| (t * hop) as f64 / rate).collect();
    d.frames = vec![[0.0; 12]; frames];
    d.bass_frames = vec![[0.0; 12]; frames];
    let mut total = [0.0f32; 12];
    for p in &peaks {
        if p.amplitude < floor {
            continue;
        }
        let midi = 69.0 + 12.0 * (p.frequency / 440.0).log2() - d.tuning_cents / 100.0;
        if !(28.0..=98.0).contains(&midi) {
            continue;
        }
        let note = midi.round();
        let distance = (midi - note).abs();
        if distance > 0.4 {
            continue;
        }
        let weight = (f64::from(p.amplitude).sqrt() * (1.0 - 2.0 * distance)) as f32;
        let pc = (note as usize) % 12;
        d.frames[p.frame][pc] += weight;
        total[pc] += weight;
        if midi < 55.0 {
            d.bass_frames[p.frame][pc] += weight;
        }
    }
    d.chroma = normalised(total);

    // A single melodic line: its own pitch (not its harmonics, which spell a different chord)
    // decides the chroma and the key.
    let line = fundamental_track(&peaks, frames, floor, d.tuning_cents);
    d.mono_ratio = line.ratio;
    if line.ratio >= MONO_MIN_RATIO {
        d.frames = line.frames;
        d.chroma = normalised(line.total);
        assign_key(&mut d, Some(&line.last));
        // Settled here by the melody's own notes: no relative-key second guess on top of it.
        d.key_scores = [0.0; 24];
        return d;
    }
    assign_key(&mut d, None);
    d
}

/// Key of `d.chroma` from the shared detector ([`crate::key_profile`]), so Smart Match, Detect
/// Key, HyperTune and the score all name the same key for the same melody. `last` is the
/// pitch-class weight of the melody's ending (a single line only).
fn assign_key(d: &mut PitchData, last: Option<&Chroma>) {
    let wide = |c: &Chroma| c.map(f64::from);
    let total = wide(&d.chroma);
    let last = last.map(wide);
    match crate::key_profile::detect(&total, last.as_ref()) {
        Some(fit) => {
            d.key_scores = fit.scores;
            d.key_root = fit.root as i32;
            d.key_minor = fit.minor;
            d.key_confidence = ((fit.score - fit.second) / fit.score * 4.0).clamp(0.0, 1.0) as f32;
        }
        None => {
            d.key_root = -1;
            d.key_confidence = 0.0;
        }
    }
}

/// Smallest [`PitchData::mono_ratio`] at which a clip is read as one melodic line.
const MONO_MIN_RATIO: f32 = 0.6;
/// A frame is voiced when one harmonic series explains at least this share of its peaks.
const VOICED_SHARE: f32 = 0.6;
/// Frames quieter than this share of the loudest frame are silence.
const SILENT_SHARE: f32 = 0.05;

/// The fundamentals of a clip frame by frame.
struct Line {
    /// Pitch class of each voiced frame's fundamental, weighted by the frame's loudness.
    frames: Vec<Chroma>,
    /// The same, summed over the clip.
    total: Chroma,
    /// The same over the last 15 % of the voiced frames (where a melody comes home).
    last: Chroma,
    /// Voiced share of the sounding frames.
    ratio: f32,
}

/// The fundamental of every frame: the peak whose harmonics (1..=8, 3 % tolerance) carry the
/// most amplitude, voiced when that series explains [`VOICED_SHARE`] of the frame's peaks. A
/// harmonic of the true pitch scores lower than the pitch itself, so an overtone is not taken
/// for the note.
fn fundamental_track(peaks: &[Peak], frames: usize, floor: f32, tuning_cents: f64) -> Line {
    let mut line = Line {
        frames: vec![[0.0; 12]; frames],
        total: [0.0; 12],
        last: [0.0; 12],
        ratio: 0.0,
    };
    let mut sums = vec![0.0f32; frames];
    for p in peaks.iter().filter(|p| p.amplitude >= floor) {
        sums[p.frame] += p.amplitude;
    }
    let loudest = sums.iter().fold(0.0f32, |m, &v| m.max(v));
    let (mut active, mut voiced) = (0usize, Vec::new());
    let mut i = 0;
    while i < peaks.len() {
        let frame = peaks[i].frame;
        let mut j = i;
        while j < peaks.len() && peaks[j].frame == frame {
            j += 1;
        }
        let list: Vec<&Peak> = peaks[i..j]
            .iter()
            .filter(|p| p.amplitude >= floor && (70.0..=2600.0).contains(&p.frequency))
            .collect();
        i = j;
        if sums[frame] < loudest * SILENT_SHARE || list.is_empty() {
            continue;
        }
        active += 1;
        let harmonic = |f0: f64, h: i32| {
            let target = f0 * f64::from(h);
            list.iter()
                .filter(|q| (q.frequency - target).abs() <= target * 0.03)
                .map(|q| q.amplitude)
                .fold(0.0f32, f32::max)
        };
        let mut best = (0.0f32, 0.0f64);
        for c in list.iter().filter(|c| c.frequency <= 1100.0) {
            let salience: f32 = (1..=8)
                .map(|h| harmonic(c.frequency, h) * 0.85f32.powi(h - 1))
                .sum();
            if salience > best.0 {
                best = (salience, c.frequency);
            }
        }
        if best.1 <= 0.0 {
            continue;
        }
        let explained: f32 = list
            .iter()
            .filter(|q| {
                (1..=10).any(|h| {
                    let target = best.1 * f64::from(h);
                    (q.frequency - target).abs() <= target * 0.03
                })
            })
            .map(|q| q.amplitude)
            .sum();
        let all: f32 = list.iter().map(|q| q.amplitude).sum();
        if all <= 0.0 || explained / all < VOICED_SHARE {
            continue;
        }
        let midi = 69.0 + 12.0 * (best.1 / 440.0).log2() - tuning_cents / 100.0;
        let pc = (midi.round() as i64).rem_euclid(12) as usize;
        let weight = sums[frame].sqrt();
        line.frames[frame][pc] += weight;
        line.total[pc] += weight;
        voiced.push((frame, pc, weight));
    }
    if active >= 8 {
        line.ratio = voiced.len() as f32 / active as f32;
    }
    let from = voiced.len() - voiced.len() * 15 / 100;
    for &(_, pc, weight) in &voiced[from.min(voiced.len())..] {
        line.last[pc] += weight;
    }
    line
}

/// Hann-windowed frame centred on `centre`; outside the signal is silence.
fn load_frame(x: &[f32], centre: usize, window: &[f32], out: &mut [f32]) {
    let start = centre as i64 - (window.len() / 2) as i64;
    for (i, (o, w)) in out.iter_mut().zip(window).enumerate() {
        let s = start + i as i64;
        *o = if s >= 0 && (s as usize) < x.len() {
            x[s as usize] * w
        } else {
            0.0
        };
    }
}

/// Share of percussive energy (0..=1) by median-filter HPSS over the middle 30 s at most;
/// 0.5 when the clip is too short (< 20 frames) or silent.
pub(crate) fn percussive_share(x: &[f32], rate: f64) -> f32 {
    let n = frame_size_for(0.046 * rate);
    let hop = n / 4;
    let bins = n / 2 + 1;
    let limit = x.len().min((30.0 * rate) as usize);
    let start = (x.len() - limit) / 2;
    let frames = limit / hop + 1;
    if frames < 20 {
        return 0.5;
    }
    let Ok(mut fft) = RealFft::new(n) else {
        return 0.5;
    };
    let mut window = vec![0.0f32; n];
    periodic_hann(&mut window);
    let region = &x[start..start + limit];
    let mut frame = vec![0.0f32; n];
    let mut mag = vec![0.0f32; frames * bins];
    for t in 0..frames {
        load_frame(region, t * hop, &window, &mut frame);
        fft.magnitudes(&frame, &mut mag[t * bins..(t + 1) * bins]);
    }
    let (mut harmonic, mut percussive) = (0.0f64, 0.0f64);
    let mut scratch = [0.0f32; 17];
    for t in 0..frames {
        for k in 1..bins {
            for (i, s) in scratch.iter_mut().enumerate() {
                let tt = (t + i).saturating_sub(8).min(frames - 1);
                *s = mag[tt * bins + k];
            }
            let h = f64::from(*scratch.select_nth_unstable_by(8, f32::total_cmp).1);
            for (i, s) in scratch.iter_mut().enumerate() {
                let kk = (k + i).saturating_sub(8).clamp(1, bins - 1);
                *s = mag[t * bins + kk];
            }
            let p = f64::from(*scratch.select_nth_unstable_by(8, f32::total_cmp).1);
            harmonic += h * h;
            percussive += p * p;
        }
    }
    if harmonic + percussive > 0.0 {
        (percussive / (harmonic + percussive)) as f32
    } else {
        0.5
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chroma_helpers() {
        let mut c = [0.0f32; 12];
        c[9] = 1.0; // A
        c[0] = 0.8; // C
        c[4] = 0.9; // E
        let up = rotate_chroma(&c, 3);
        assert!(
            (up[0] - 1.0).abs() < 1e-6 && (up[3] - 0.8).abs() < 1e-6 && (up[7] - 0.9).abs() < 1e-6
        );
        let back = rotate_chroma(&up, -3);
        assert!(back.iter().zip(&c).all(|(a, b)| (a - b).abs() < 1e-9));
        assert!((chroma_cosine(&c, &c) - 1.0).abs() < 1e-6);
        assert!(chroma_cosine(&c, &[0.0; 12]).abs() < 1e-9);
        let n = normalised(c);
        assert!((n.iter().map(|v| v * v).sum::<f32>() - 1.0).abs() < 1e-5);
        let chord = best_chord(&c, &[0.0; 12], 1.0, 0.0);
        assert_eq!(chord.name(), "Am");
        let mut bass = [0.0f32; 12];
        bass[9] = 1.0;
        assert!(best_chord(&c, &bass, 1.0, 0.0).score > chord.score);
        assert_eq!(best_chord(&c, &bass, 0.1, 0.5).name(), "N");
        assert_eq!(note_name(1), "C#");
        assert_eq!(note_name(12), "?");
    }

    /// A bowed-like melody: every note carries eight harmonics falling as 1/h.
    fn melody(rate: f64, notes: &[(f64, f64)]) -> Vec<f32> {
        let mut out = Vec::new();
        for &(hz, seconds) in notes {
            let n = (seconds * rate) as usize;
            for i in 0..n {
                let t = i as f64 / rate;
                let fade = ((t * 40.0).min(1.0) * ((seconds - t) * 40.0).clamp(0.0, 1.0)) as f32;
                let v: f64 = (1..=8)
                    .map(|h| (std::f64::consts::TAU * hz * f64::from(h) * t).sin() / f64::from(h))
                    .sum();
                out.push(0.2 * fade * v as f32);
            }
        }
        out
    }

    #[test]
    fn a_melodic_line_is_read_by_its_own_pitch_not_by_its_harmonics() {
        // G minor, held on G (the harmonics of G spell B and D: a major or B minor chroma).
        let rate = 22_050.0;
        let (g3, a3, bb3, c4, d4, f3) = (196.0, 220.0, 233.08, 261.63, 293.66, 174.61);
        let notes: Vec<(f64, f64)> = [g3, bb3, d4, g3, f3, g3, a3, bb3, c4, bb3, a3, g3, g3]
            .iter()
            .map(|&hz| (hz, 0.5))
            .chain([(g3, 1.5)])
            .collect();
        let x = melody(rate, &notes);
        let p = analyse_pitch(&x, rate);
        assert!(p.mono_ratio >= MONO_MIN_RATIO, "{}", p.mono_ratio);
        assert_eq!((p.key_root, p.key_minor), (7, true), "root {}", p.key_root);
        // Chords are not a line: three notes at once are not read as a melody.
        let chord: Vec<f32> = (0..(rate * 6.0) as usize)
            .map(|i| {
                let t = i as f64 / rate;
                [196.0, 246.94, 293.66]
                    .iter()
                    .map(|hz| (std::f64::consts::TAU * hz * t).sin() as f32 * 0.1)
                    .sum()
            })
            .collect();
        assert!(analyse_pitch(&chord, rate).mono_ratio < MONO_MIN_RATIO);
    }

    #[test]
    fn percussive_share_separates_tone_from_clicks() {
        let rate = 48_000.0;
        let tone: Vec<f32> = (0..96_000)
            .map(|i| (std::f64::consts::TAU * 440.0 * f64::from(i) / rate).sin() as f32 * 0.5)
            .collect();
        let mut clicks = vec![0.0f32; 96_000];
        for i in (0..96_000).step_by(4800) {
            clicks[i] = 1.0;
        }
        let ht = percussive_share(&tone, rate);
        let pc = percussive_share(&clicks, rate);
        assert!(ht < 0.2 && pc > 0.8, "tone {ht} clicks {pc}");
        assert!((percussive_share(&tone[..1000], rate) - 0.5).abs() < 1e-6);
    }
}
