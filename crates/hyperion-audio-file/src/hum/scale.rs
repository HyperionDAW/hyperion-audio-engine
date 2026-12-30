//! Key and scale helpers of the hum-to-MIDI note snapping.

const SHARPS: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];
const FLATS: [&str; 12] = [
    "C", "Db", "D", "Eb", "E", "F", "Gb", "G", "Ab", "A", "Bb", "B",
];

/// Pitch class (0 = C) of a key name such as `"C"`, `"F#"`, `"Bb minor"`; unknown names give 0.
pub fn key_root(key: &str) -> i32 {
    let name = key.trim().split(' ').next().unwrap_or("");
    for i in 0..12 {
        if name.eq_ignore_ascii_case(SHARPS[i]) || name.eq_ignore_ascii_case(FLATS[i]) {
            return i as i32;
        }
    }
    0
}

/// Semitone steps of a scale name (empty = chromatic / no snapping). Matching is by substring
/// like the legacy code: `"harmonic minor"`, `"dorian"`, `"pentatonic minor"`, ...; unknown names
/// give the major scale.
pub fn scale_steps(scale: &str) -> Vec<i32> {
    let s = scale.to_lowercase();
    if s.is_empty() || s.contains("chromatic") {
        return Vec::new();
    }
    let v = |a: &[i32]| a.to_vec();
    if s.contains("harmonic") {
        v(&[0, 2, 3, 5, 7, 8, 11])
    } else if s.contains("melodic") {
        v(&[0, 2, 3, 5, 7, 9, 11])
    } else if s.contains("dorian") {
        v(&[0, 2, 3, 5, 7, 9, 10])
    } else if s.contains("phrygian") {
        v(&[0, 1, 3, 5, 7, 8, 10])
    } else if s.contains("mixolydian") {
        // Before Lydian: its name contains "lydian".
        v(&[0, 2, 4, 5, 7, 9, 10])
    } else if s.contains("lydian") {
        v(&[0, 2, 4, 6, 7, 9, 11])
    } else if s.contains("blues") {
        v(&[0, 3, 5, 6, 7, 10])
    } else if s.contains("pentatonic") {
        if s.contains("minor") {
            v(&[0, 3, 5, 7, 10])
        } else {
            v(&[0, 2, 4, 7, 9])
        }
    } else if s.contains("minor") {
        v(&[0, 2, 3, 5, 7, 8, 10])
    } else {
        v(&[0, 2, 4, 5, 7, 9, 11])
    }
}

/// Nearest scale note to `note` in `key`/`scale`; a tie keeps the lower one.
pub fn snap_to_scale(note: i32, key: &str, scale: &str) -> i32 {
    let steps = scale_steps(scale);
    if steps.is_empty() {
        return note;
    }
    let root = key_root(key);
    for distance in 0..=6 {
        for candidate in [note - distance, note + distance] {
            if steps.contains(&(candidate - root).rem_euclid(12)) {
                return candidate.clamp(0, 127);
            }
        }
    }
    note
}
