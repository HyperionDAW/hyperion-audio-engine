//! PitchLab note model: segmentation of a tracked pitch curve into notes, scale snapping and
//! the MIDI guide export.
//!
//! Matches HyperION 1.x behaviour:
//!
//! * the pitch curve keeps only voiced frames with a finite time and a positive MIDI pitch;
//! * a new note starts after a gap over [`MAX_GAP_SECONDS`] or when a frame is more than
//!   [`SPLIT_SEMITONES`] from the running mean of the current note;
//! * each note gets its mean pitch, rounded target, cents, a confidence that combines the
//!   detector score with contour evidence, vibrato depth/rate, drift and ornament flags;
//! * [`nearest_scale_midi`] snaps to the nearest in-scale note within ±7 semitones;
//! * [`midi_guide`] turns notes into beat-timed MIDI notes for `hyperion-midi`'s writer.
//!
//! JSON (de)serialisation of the document belongs to the project/editor side and is not here.

use super::track::PitchFrame;

/// Longest gap between voiced frames inside one note, seconds.
pub const MAX_GAP_SECONDS: f64 = 0.09;
/// Distance from the running mean (semitones) that starts a new note.
pub const SPLIT_SEMITONES: f64 = 0.85;

/// One voiced point of the pitch curve.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CurvePoint {
    /// Seconds from the start of the clip.
    pub time: f64,
    /// Fractional MIDI pitch.
    pub midi: f64,
    /// Frequency in Hz.
    pub hz: f64,
    /// Detector confidence in 0..=1.
    pub confidence: f32,
}

/// Ornament classification of a short or sliding note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrnamentKind {
    /// Large pitch drift on a short note.
    Slide,
    /// Very short, confident note.
    Grace,
    /// Note between two short neighbours.
    Run,
}

/// A detected (and later edited) note.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Note {
    /// Stable id, `note-N`.
    pub id: String,
    /// Output start, seconds.
    pub start: f64,
    /// Output end, seconds.
    pub end: f64,
    /// Start in the source clip, seconds.
    pub source_start: f64,
    /// End in the source clip, seconds.
    pub source_end: f64,
    /// Mean detected pitch (fractional MIDI).
    pub original_midi: f64,
    /// Target pitch (fractional MIDI; whole after detection or snapping).
    pub target_midi: f64,
    /// Mean detected frequency in Hz.
    pub original_hz: f64,
    /// `(original - round(target)) * 100`.
    pub cents_deviation: f64,
    /// Name of the rounded target, e.g. `A4`.
    pub note_name: String,
    /// Editability confidence in 0..=1.
    pub confidence: f32,
    /// RMS deviation from the mean pitch, cents.
    pub vibrato_depth_cents: f32,
    /// Estimated vibrato rate, Hz.
    pub vibrato_rate_hz: f32,
    /// Depth over 12 cents at 3–9 Hz.
    pub vibrato_enabled: bool,
    /// Last minus first frame pitch, cents (0 for two frames or fewer).
    pub drift_cents: f32,
    /// Ornament classification, with strength in 0.2..=1.
    pub ornament: Option<(OrnamentKind, f32)>,
    /// Snap strength in 0..=1.
    pub snap_strength: f32,
    /// Correction strength in 0..=1.
    pub correction_strength: f32,
    /// Formant shift, semitones.
    pub formant_shift: f32,
    /// Gain, dB.
    pub gain_db: f32,
    /// Voiced note (unvoiced notes are not exported).
    pub voiced: bool,
    /// Excluded from edits.
    pub locked: bool,
    /// Silenced.
    pub muted: bool,
    /// Selected in the editor.
    pub selected: bool,
    /// Glide length into this note, ms (0..=250).
    pub transition_in_ms: f32,
    /// Glide length out of this note, ms (0..=250).
    pub transition_out_ms: f32,
    /// Vibrato/wobble scale around the trend; 0 (or less) means neutral (1).
    pub vibrato_amount: f32,
    /// Drift (trend) scale; 0 (or less) means neutral (1).
    pub pitch_drift_amount: f32,
    /// Hand-drawn target curve (source time, MIDI); overrides strength, drift and vibrato.
    pub corrected_curve: Vec<CurvePoint>,
    /// Detected sibilant (not pitch-processed).
    pub sibilant: bool,
    /// Detected breath (not pitch-processed).
    pub breath: bool,
    /// Protected ornament (skipped by Auto Polish).
    pub protected_ornament: bool,
    /// Protected sibilant (not pitch-processed).
    pub protected_sibilant: bool,
    /// Protected breath (not pitch-processed).
    pub protected_breath: bool,
    /// The curve points this note was built from.
    pub curve: Vec<CurvePoint>,
}

impl Note {
    /// Output duration, seconds.
    #[must_use]
    pub fn duration(&self) -> f64 {
        self.end - self.start
    }
}

/// Converts a fractional MIDI note to Hz (A4 = 440).
#[must_use]
pub fn midi_to_hz(midi: f64) -> f64 {
    440.0 * 2.0f64.powf((midi - 69.0) / 12.0)
}

/// Note name with octave, `C-1` for MIDI 0 and `A4` for 69 (sharps only).
#[must_use]
pub fn midi_name(midi: i32) -> String {
    const NAMES: [&str; 12] = [
        "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
    ];
    let pc = midi.rem_euclid(12) as usize;
    format!("{}{}", NAMES[pc], midi.div_euclid(12) - 1)
}

/// The voiced curve of a tracked clip plus the median frame step (seconds between frames, over
/// steps in (0, 0.1]; 0.01 when there are none).
#[must_use]
pub fn curve_from_frames(frames: &[PitchFrame]) -> (Vec<CurvePoint>, f64) {
    let mut steps: Vec<f64> = frames
        .windows(2)
        .map(|w| w[1].time - w[0].time)
        .filter(|&s| s > 0.0 && s <= 0.1)
        .collect();
    let step = if steps.is_empty() {
        0.010
    } else {
        let mid = steps.len() / 2;
        *steps.select_nth_unstable_by(mid, f64::total_cmp).1
    };
    let curve = frames
        .iter()
        .filter(|f| f.voiced && f.time.is_finite() && f.midi.is_finite() && f.midi > 0.0)
        .map(|f| {
            let midi = f64::from(f.midi);
            CurvePoint {
                time: f.time,
                midi,
                hz: if f.hz > 0.0 {
                    f64::from(f.hz)
                } else {
                    midi_to_hz(midi)
                },
                confidence: f.confidence,
            }
        })
        .collect();
    (curve, step)
}

/// Splits a voiced curve into notes. `duration` (seconds, 0 = unknown) clamps the last end.
#[must_use]
pub fn segment(curve: &[CurvePoint], frame_step: f64, duration: f64) -> Vec<Note> {
    let mut notes = Vec::new();
    let Some(first) = curve.first() else {
        return notes;
    };
    let mut start = 0;
    let mut sum = first.midi;
    let mut count = 1usize;
    for i in 1..curve.len() {
        let mean = sum / count as f64;
        let gap = curve[i].time - curve[i - 1].time > MAX_GAP_SECONDS;
        let jump = (curve[i].midi - mean).abs() > SPLIT_SEMITONES;
        if gap || jump {
            finish(&mut notes, curve, start, i - 1, mean, frame_step, duration);
            start = i;
            sum = curve[i].midi;
            count = 1;
        } else {
            sum += curve[i].midi;
            count += 1;
        }
    }
    let mean = sum / count as f64;
    finish(
        &mut notes,
        curve,
        start,
        curve.len() - 1,
        mean,
        frame_step,
        duration,
    );
    mark_ornaments(&mut notes);
    notes
}

fn finish(
    notes: &mut Vec<Note>,
    curve: &[CurvePoint],
    first: usize,
    last: usize,
    mean: f64,
    frame_step: f64,
    duration: f64,
) {
    let start = curve[first].time;
    let mut end = curve[last].time + frame_step;
    if let Some(next) = curve.get(last + 1) {
        end = end.min(next.time);
    }
    if duration > 0.0 {
        end = end.min(duration);
    }
    if end <= start {
        return;
    }
    let points = &curve[first..=last];
    let count = points.len();
    let length = end - start;
    let target = mean.round();

    let mut confidence_sum = 0.0f32;
    let mut squared = 0.0f64;
    let mut sign_changes = 0u32;
    let mut previous = 0.0f64;
    for (k, p) in points.iter().enumerate() {
        confidence_sum += p.confidence;
        let delta = (p.midi - mean) * 100.0;
        squared += delta * delta;
        if k > 0 && ((delta < 0.0 && previous > 0.0) || (delta > 0.0 && previous < 0.0)) {
            sign_changes += 1;
        }
        previous = delta;
    }
    let detector = confidence_sum / count as f32;
    let depth = (squared / count as f64).sqrt() as f32;
    let continuity = (count as f64 * frame_step / length.max(0.001)).clamp(0.0, 1.0) as f32;
    let evidence = (length / 0.25).clamp(0.0, 1.0) as f32;
    let stability = (-depth / 85.0).exp();
    let contour = 0.72 * continuity * evidence * stability;
    let rate = if length > 0.001 {
        (f64::from(sign_changes) * 0.5 / length) as f32
    } else {
        0.0
    };
    let drift = if count > 2 {
        ((points[count - 1].midi - points[0].midi) * 100.0) as f32
    } else {
        0.0
    };
    notes.push(Note {
        id: format!("note-{}", notes.len() + 1),
        start,
        end,
        source_start: start,
        source_end: end,
        original_midi: mean,
        target_midi: target,
        original_hz: midi_to_hz(mean),
        cents_deviation: (mean - target) * 100.0,
        note_name: midi_name(target as i32),
        confidence: detector.max(contour).clamp(0.0, 1.0),
        vibrato_depth_cents: depth,
        vibrato_rate_hz: rate,
        vibrato_enabled: depth > 12.0 && (3.0..=9.0).contains(&rate),
        drift_cents: drift,
        ornament: None,
        snap_strength: 0.0,
        correction_strength: 0.0,
        formant_shift: 0.0,
        gain_db: 0.0,
        voiced: true,
        locked: false,
        muted: false,
        selected: false,
        curve: points.to_vec(),
        ..Note::default()
    });
}

fn mark_ornaments(notes: &mut [Note]) {
    let durations: Vec<f64> = notes.iter().map(Note::duration).collect();
    for (i, note) in notes.iter_mut().enumerate() {
        let very_short = durations[i] < 0.18 && note.confidence > 0.35;
        let fast_run =
            i > 0 && i + 1 < durations.len() && durations[i - 1] < 0.45 && durations[i + 1] < 0.45;
        let slide = note.drift_cents.abs() > 45.0 && durations[i] < 0.5;
        if very_short || fast_run || slide {
            let kind = if slide {
                OrnamentKind::Slide
            } else if very_short {
                OrnamentKind::Grace
            } else {
                OrnamentKind::Run
            };
            let strength = (0.35 + note.drift_cents.abs() / 180.0).clamp(0.2, 1.0);
            note.ornament = Some((kind, strength));
        }
    }
}

/// Scale intervals by name (trimmed, case-insensitive); unknown names fall back to major.
#[must_use]
pub fn scale_intervals(name: &str) -> &'static [u8] {
    match name.trim().to_lowercase().as_str() {
        "chromatic" => &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
        "minor" | "min" | "natural minor" | "aeolian" => &[0, 2, 3, 5, 7, 8, 10],
        "harmonic minor" => &[0, 2, 3, 5, 7, 8, 11],
        "melodic minor" => &[0, 2, 3, 5, 7, 9, 11],
        "dorian" => &[0, 2, 3, 5, 7, 9, 10],
        "phrygian" => &[0, 1, 3, 5, 7, 8, 10],
        "lydian" => &[0, 2, 4, 6, 7, 9, 11],
        "mixolydian" => &[0, 2, 4, 5, 7, 9, 10],
        "locrian" => &[0, 1, 3, 5, 6, 8, 10],
        "pentatonic" | "major pentatonic" => &[0, 2, 4, 7, 9],
        "minor pentatonic" => &[0, 3, 5, 7, 10],
        "blues" => &[0, 3, 5, 6, 7, 10],
        "hijaz" | "phrygian dominant" => &[0, 1, 4, 5, 7, 8, 10],
        _ => &[0, 2, 4, 5, 7, 9, 11],
    }
}

/// Pitch class of a key name (`C`, `C#`/`Db`, … `B`; case-insensitive); unknown keys are C.
#[must_use]
pub fn key_pitch_class(key: &str) -> u8 {
    match key.trim().to_uppercase().as_str() {
        "C#" | "DB" => 1,
        "D" => 2,
        "D#" | "EB" => 3,
        "E" => 4,
        "F" => 5,
        "F#" | "GB" => 6,
        "G" => 7,
        "G#" | "AB" => 8,
        "A" => 9,
        "A#" | "BB" => 10,
        "B" => 11,
        _ => 0,
    }
}

/// 12-bit mask of the scale's pitch classes (bit `i` = pitch class `i`).
#[must_use]
pub fn scale_mask(key: &str, scale: &str) -> u16 {
    let root = key_pitch_class(key);
    scale_intervals(scale)
        .iter()
        .fold(0u16, |mask, &i| mask | 1 << ((root + i) % 12))
}

/// Nearest in-scale MIDI note within ±7 semitones of `round(midi)` (the lower one on a tie),
/// clamped to 0..=127. Chromatic scales just round.
#[must_use]
pub fn nearest_scale_midi(midi: f64, key: &str, scale: &str) -> f64 {
    let mask = scale_mask(key, scale);
    let centre = midi.round();
    if mask == 0xfff {
        return centre;
    }
    let mut best = centre;
    let mut best_distance = f64::INFINITY;
    // Notes further out than a fifth beyond the MIDI range all snap to its edge.
    let c = centre.clamp(-7.0, 134.0) as i32;
    for candidate in c - 7..=c + 7 {
        if mask & (1 << candidate.rem_euclid(12)) == 0 {
            continue;
        }
        let distance = (f64::from(candidate) - midi).abs();
        if distance < best_distance {
            best_distance = distance;
            best = f64::from(candidate);
        }
    }
    best.clamp(0.0, 127.0)
}

/// Snaps every unlocked, unmuted note's target to the scale and sets its snap/correction
/// strength to `strength` (clamped to 0..=1).
pub fn apply_scale_snap(notes: &mut [Note], key: &str, scale: &str, strength: f32) {
    let s = strength.clamp(0.0, 1.0);
    for note in notes.iter_mut().filter(|n| !n.locked && !n.muted) {
        note.target_midi = nearest_scale_midi(note.original_midi, key, scale);
        note.cents_deviation = (note.original_midi - note.target_midi.round()) * 100.0;
        note.snap_strength = s;
        note.correction_strength = s;
        note.note_name = midi_name(note.target_midi.round() as i32);
    }
}

/// A beat-timed MIDI note for the guide track (channel is 1-based).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GuideNote {
    /// Start in project beats.
    pub beat: f64,
    /// Length in beats.
    pub length: f64,
    /// MIDI key 0..=127.
    pub key: u8,
    /// MIDI velocity.
    pub velocity: u8,
    /// MIDI channel, 1-based.
    pub channel: u8,
}

/// MIDI guide of the corrected notes at `bpm` (beats = seconds × bpm / 60), in note order.
///
/// With `selected_only` and at least one selected note, only selected notes are exported.
/// Unvoiced, muted and degenerate notes are skipped; notes starting before 0 are clipped to 0.
/// Keys are the rounded targets, velocity 100, channel 1. Empty for a non-positive bpm.
#[must_use]
pub fn midi_guide(notes: &[Note], bpm: f64, selected_only: bool) -> Vec<GuideNote> {
    if !bpm.is_finite() || bpm <= 0.0 {
        return Vec::new();
    }
    let only_selected = selected_only && notes.iter().any(|n| n.selected);
    let beats = bpm / 60.0;
    notes
        .iter()
        .filter(|n| !only_selected || n.selected)
        .filter(|n| n.voiced && !n.muted)
        .filter(|n| n.start.is_finite() && n.end.is_finite() && n.target_midi.is_finite())
        .filter(|n| n.end > 0.0 && n.end > n.start)
        .map(|n| {
            let start = n.start.max(0.0);
            GuideNote {
                beat: start * beats,
                length: (n.end - start) * beats,
                key: n.target_midi.round().clamp(0.0, 127.0) as u8,
                velocity: 100,
                channel: 1,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(time: f64, midi: f64) -> CurvePoint {
        CurvePoint {
            time,
            midi,
            hz: midi_to_hz(midi),
            confidence: 0.95,
        }
    }

    /// Points every 10 ms from `start` for `seconds` at `midi`.
    fn run(start: f64, seconds: f64, midi: f64) -> Vec<CurvePoint> {
        let n = (seconds / 0.01).round() as usize;
        (0..n)
            .map(|i| point(start + i as f64 * 0.01, midi))
            .collect()
    }

    fn note(start: f64, end: f64, target: f64) -> Note {
        let mut notes = segment(&run(start, end - start, target), 0.01, 0.0);
        let mut n = notes.remove(0);
        n.end = end;
        n
    }

    #[test]
    fn names_and_frequencies() {
        assert_eq!(midi_name(69), "A4");
        assert_eq!(midi_name(60), "C4");
        assert_eq!(midi_name(0), "C-1");
        assert_eq!(midi_name(61), "C#4");
        assert!((midi_to_hz(69.0) - 440.0).abs() < 1e-12);
    }

    #[test]
    fn segments_split_on_gap_and_jump() {
        let mut curve = run(0.0, 0.5, 60.1);
        curve.extend(run(0.5, 0.4, 62.0)); // jump > 0.85 st
        curve.extend(run(1.0, 0.3, 62.0)); // gap 0.1 s > 0.09
        let notes = segment(&curve, 0.01, 0.0);
        assert_eq!(notes.len(), 3);
        assert_eq!(notes[0].id, "note-1");
        assert_eq!(notes[2].id, "note-3");
        assert!((notes[0].original_midi - 60.1).abs() < 1e-9);
        assert_eq!(notes[0].target_midi, 60.0);
        assert!((notes[0].cents_deviation - 10.0).abs() < 1e-6);
        assert_eq!(notes[0].note_name, "C4");
        // End = next point when the note runs into the next one; last + step otherwise.
        assert!((notes[0].end - 0.5).abs() < 1e-9);
        assert!((notes[1].end - 0.9).abs() < 1e-9);
        assert!((notes[2].end - 1.3).abs() < 1e-9);
        assert_eq!(notes[1].curve.len(), 40);
    }

    #[test]
    fn small_moves_stay_in_one_note_and_duration_clamps() {
        let mut curve = run(0.0, 0.3, 60.0);
        curve.extend(run(0.3, 0.3, 60.7));
        let notes = segment(&curve, 0.01, 0.55);
        assert_eq!(notes.len(), 1);
        assert!((notes[0].end - 0.55).abs() < 1e-12);
        assert!((notes[0].drift_cents - 70.0).abs() < 1e-3);
    }

    #[test]
    fn vibrato_is_measured() {
        // 5.5 Hz, ±40 cents for one second.
        let curve: Vec<CurvePoint> = (0..100)
            .map(|i| {
                let t = i as f64 * 0.01;
                point(
                    t,
                    64.0 + 0.4 * (2.0 * core::f64::consts::PI * 5.5 * t + 0.3).sin(),
                )
            })
            .collect();
        let n = &segment(&curve, 0.01, 0.0)[0];
        assert!(n.vibrato_enabled);
        assert!(
            (n.vibrato_depth_cents - 40.0 / 2f32.sqrt()).abs() < 3.0,
            "{}",
            n.vibrato_depth_cents
        );
        assert!(
            (n.vibrato_rate_hz - 5.5).abs() < 0.6,
            "{}",
            n.vibrato_rate_hz
        );
        assert!(n.ornament.is_none());
    }

    #[test]
    fn ornaments_are_flagged() {
        let mut curve = run(0.0, 0.6, 60.0);
        curve.extend(run(0.7, 0.1, 62.0)); // grace
        curve.extend(
            (0..30).map(|i| point(0.9 + i as f64 * 0.01, 64.0 + i as f64 * 0.025)), // slide, 72.5 cents
        );
        let notes = segment(&curve, 0.01, 0.0);
        assert_eq!(notes.len(), 3);
        assert_eq!(notes[0].ornament, None);
        assert_eq!(notes[1].ornament.map(|o| o.0), Some(OrnamentKind::Grace));
        let (kind, strength) = notes[2].ornament.unwrap();
        assert_eq!(kind, OrnamentKind::Slide);
        assert!((strength - (0.35 + 72.5 / 180.0)).abs() < 1e-3);
    }

    #[test]
    fn confidence_uses_contour_evidence() {
        let mut curve = run(0.0, 0.5, 60.0);
        for p in &mut curve {
            p.confidence = 0.3;
        }
        let n = &segment(&curve, 0.01, 0.0)[0];
        assert!((n.confidence - 0.72).abs() < 1e-4, "{}", n.confidence);
    }

    #[test]
    fn curve_from_frames_keeps_voiced_points() {
        let frames: Vec<PitchFrame> = (0..10)
            .map(|i| PitchFrame {
                time: i as f64 * 0.016,
                hz: 220.0,
                midi: 57.0,
                voiced: i % 3 != 0,
                confidence: 0.9,
            })
            .collect();
        let (curve, step) = curve_from_frames(&frames);
        assert_eq!(curve.len(), 6);
        assert!((step - 0.016).abs() < 1e-12);
        assert_eq!(curve_from_frames(&[]).1, 0.01);
    }

    #[test]
    fn scale_snapping_matches_legacy() {
        assert_eq!(nearest_scale_midi(61.4, "C", "Major"), 62.0);
        assert_eq!(nearest_scale_midi(56.2, "A", "Harmonic Minor"), 56.0);
        assert_eq!(nearest_scale_midi(61.4, "C", "Chromatic"), 61.0);
        // Tie between 60 and 62 around 61: the lower wins.
        assert_eq!(nearest_scale_midi(61.0, "C", "major pentatonic"), 60.0);
        let pentatonic = scale_mask("C", "Minor Pentatonic");
        assert_eq!(
            pentatonic,
            (1 << 0) | (1 << 3) | (1 << 5) | (1 << 7) | (1 << 10)
        );
        assert_eq!(scale_mask("F#", "unknown"), scale_mask("Gb", "major"));
        assert_eq!(key_pitch_class(" bb "), 10);
        assert_eq!(nearest_scale_midi(127.6, "C", "Major"), 127.0);

        for scale in [
            "Chromatic",
            "Major",
            "Minor",
            "Harmonic Minor",
            "Melodic Minor",
            "Dorian",
            "Phrygian",
            "Lydian",
            "Mixolydian",
            "Locrian",
            "Pentatonic",
            "Minor Pentatonic",
            "Blues",
            "Hijaz",
        ] {
            for key in ["C", "F#", "A", "Bb"] {
                let mask = scale_mask(key, scale);
                let mut m = 40.0;
                while m <= 80.0 {
                    let s = nearest_scale_midi(m, key, scale);
                    assert!(
                        mask & (1 << (s as i32).rem_euclid(12)) != 0,
                        "{key} {scale} {m} -> {s}"
                    );
                    assert!((s - m).abs() <= 3.5, "{key} {scale} {m} -> {s}");
                    m += 0.37;
                }
            }
        }
    }

    #[test]
    fn scale_snap_skips_locked_and_muted() {
        let mut notes = segment(&run(0.0, 0.3, 61.4), 0.01, 0.0);
        notes.extend(segment(&run(0.0, 0.3, 61.4), 0.01, 0.0));
        notes.extend(segment(&run(0.0, 0.3, 61.4), 0.01, 0.0));
        notes[1].locked = true;
        notes[2].muted = true;
        apply_scale_snap(&mut notes, "C", "Major", 1.5);
        assert_eq!(notes[0].target_midi, 62.0);
        assert_eq!(notes[0].correction_strength, 1.0);
        assert_eq!(notes[0].note_name, "D4");
        assert!((notes[0].cents_deviation + 60.0).abs() < 1e-6);
        assert_eq!(notes[1].target_midi, 61.0);
        assert_eq!(notes[2].snap_strength, 0.0);
    }

    #[test]
    fn midi_guide_matches_legacy() {
        let mut a = note(1.0, 1.5, 62.0);
        let mut b = note(0.0, 0.25, 65.0);
        b.start = -0.25;
        let mut muted = note(2.0, 2.5, 60.0);
        muted.muted = true;
        let mut unvoiced = note(3.0, 3.5, 60.0);
        unvoiced.voiced = false;
        let notes = vec![a.clone(), b.clone(), muted, unvoiced];

        let guide = midi_guide(&notes, 120.0, true);
        assert_eq!(guide.len(), 2);
        assert_eq!(
            guide[0],
            GuideNote {
                beat: 2.0,
                length: 1.0,
                key: 62,
                velocity: 100,
                channel: 1
            }
        );
        assert_eq!(guide[1].beat, 0.0);
        assert!((guide[1].length - 0.5).abs() < 1e-12);
        assert_eq!(guide[1].key, 65);

        b.selected = true;
        a.selected = false;
        let guide = midi_guide(&[a, b], 120.0, true);
        assert_eq!(guide.len(), 1);
        assert_eq!(guide[0].key, 65);
        assert!(midi_guide(&notes, 0.0, false).is_empty());
        assert!(midi_guide(&notes, f64::NAN, false).is_empty());
    }

    #[test]
    fn a_note_far_outside_the_midi_range_snaps_to_its_edge() {
        for (midi, want) in [
            (1.0e12, 127.0),
            (f64::INFINITY, 127.0),
            (-1.0e12, 0.0),
            (f64::NEG_INFINITY, 0.0),
            (200.0, 127.0),
            (-50.0, 0.0),
        ] {
            for scale in ["Major", "Blues"] {
                assert_eq!(nearest_scale_midi(midi, "C", scale), want, "{midi} {scale}");
            }
        }
    }
}
