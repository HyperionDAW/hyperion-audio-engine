//! The one key detector every "what key is this?" answer goes through: Detect Key, Smart Match,
//! HyperTune and the score a hummed line writes. They all hand over a 12-bin pitch-class
//! weight (the whole piece, plus the share of the last part where a melody comes home), and get
//! the same answer, so one melody never reads A minor in one window and G major in another.
//!
//! The fit is Pearson correlation with the Krumhansl-Kessler major and minor profiles. A
//! melody's relative major and minor share every note, so when the other mode scores within
//! [`RELATIVE_MARGIN`] the one whose tonic the melody holds longest and ends on wins.

/// Krumhansl-Kessler major profile, from the tonic up.
const MAJOR: [f64; 12] = [
    6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88,
];
/// Krumhansl-Kessler minor profile, from the tonic up.
const MINOR: [f64; 12] = [
    6.33, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17,
];
/// How close the relative key may score and still win on the tonic it holds.
pub const RELATIVE_MARGIN: f64 = 0.1;

/// The detector's answer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeyFit {
    /// Tonic pitch class, 0 = C.
    pub root: usize,
    /// Minor mode.
    pub minor: bool,
    /// Correlation of the chosen key, -1..1.
    pub score: f64,
    /// Best correlation of any other key than the best one (before the relative-key call).
    pub second: f64,
    /// Correlation of every key, index `root * 2 + minor`.
    pub scores: [f64; 24],
}

/// Pearson correlation of two 12-bin vectors; 0 when either is flat.
fn pearson(a: &[f64; 12], b: &[f64; 12]) -> f64 {
    let ma = a.iter().sum::<f64>() / 12.0;
    let mb = b.iter().sum::<f64>() / 12.0;
    let (mut ab, mut aa, mut bb) = (0.0, 0.0, 0.0);
    for i in 0..12 {
        let (x, y) = (a[i] - ma, b[i] - mb);
        ab += x * y;
        aa += x * x;
        bb += y * y;
    }
    if aa > 1.0e-18 && bb > 1.0e-18 {
        ab / (aa * bb).sqrt()
    } else {
        0.0
    }
}

/// The key of `total` (pitch-class weights over the whole piece), `last` the same over the last
/// part (`None` = no ending to listen to). `None` when `total` carries no weight or fits no key.
#[must_use]
pub fn detect(total: &[f64; 12], last: Option<&[f64; 12]>) -> Option<KeyFit> {
    if !total.iter().all(|v| v.is_finite()) || total.iter().all(|v| *v <= 0.0) {
        return None;
    }
    let mut scores = [0.0; 24];
    let (mut best, mut second, mut at) = (f64::MIN, f64::MIN, 0);
    for root in 0..12 {
        for (mode, profile) in [&MAJOR, &MINOR].into_iter().enumerate() {
            // The profile turned so its tonic sits on `root`.
            let mut turned = [0.0; 12];
            for (i, w) in profile.iter().enumerate() {
                turned[(root + i) % 12] = *w;
            }
            let score = pearson(total, &turned);
            scores[root * 2 + mode] = score;
            if score > best {
                second = best;
                best = score;
                at = root * 2 + mode;
            } else if score > second {
                second = score;
            }
        }
    }
    if best <= 0.0 {
        return None;
    }
    let (mut root, mut minor) = (at / 2, at % 2 == 1);
    let relative = if minor {
        (root + 3) % 12
    } else {
        (root + 9) % 12
    };
    let own = scores[root * 2 + usize::from(minor)];
    let other = scores[relative * 2 + usize::from(!minor)];
    if other >= own - RELATIVE_MARGIN && held(total, last, relative) > held(total, last, root) {
        root = relative;
        minor = !minor;
    }
    Some(KeyFit {
        root,
        minor,
        score: scores[root * 2 + usize::from(minor)],
        second,
        scores,
    })
}

/// How much the piece rests on pitch class `pc`: its share of the whole, plus half its share of
/// the ending.
fn held(total: &[f64; 12], last: Option<&[f64; 12]>, pc: usize) -> f64 {
    let share = |c: &[f64; 12]| c[pc] / c.iter().fold(1.0e-12_f64, |m, v| m.max(*v));
    share(total) + last.map_or(0.0, |l| 0.5 * share(l))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Weights of a scale's degrees on `root`, tonic and fifth heavier.
    fn melody(root: usize, minor: bool) -> [f64; 12] {
        let steps: [usize; 7] = if minor {
            [0, 2, 3, 5, 7, 8, 10]
        } else {
            [0, 2, 4, 5, 7, 9, 11]
        };
        let mut c = [0.0; 12];
        for (i, s) in steps.iter().enumerate() {
            c[(root + s) % 12] = if i == 0 {
                3.0
            } else if i == 4 {
                2.0
            } else {
                1.0
            };
        }
        c
    }

    #[test]
    fn every_key_is_found_from_its_own_scale() {
        for root in 0..12 {
            for minor in [false, true] {
                let k = detect(&melody(root, minor), None).unwrap();
                assert_eq!((k.root, k.minor), (root, minor), "{root} {minor}");
            }
        }
    }

    #[test]
    fn detect_key_and_the_note_histogram_name_the_same_key() {
        use crate::quick_analysis::{Found, detect_key};
        // A line in A minor: A C E D C B A (MIDI), sine tones with a long final A.
        let line = [69, 72, 76, 74, 72, 71, 69];
        let rate = 44_100.0_f64;
        let mut audio = Vec::new();
        let mut histogram = [0.0_f64; 12];
        for (i, midi) in line.iter().enumerate() {
            let seconds = if i == line.len() - 1 { 1.5 } else { 0.5 };
            let hz = 440.0 * 2.0_f64.powf((f64::from(*midi) - 69.0) / 12.0);
            let frames = (seconds * rate) as usize;
            for t in 0..frames {
                audio.push((0.4 * (std::f64::consts::TAU * hz * t as f64 / rate).sin()) as f32);
            }
            histogram[(*midi as usize) % 12] += seconds;
        }
        let mut last = [0.0_f64; 12];
        last[9] = 1.0;
        let from_notes = detect(&histogram, Some(&last)).unwrap();
        let Ok(Found::Key { root, minor, .. }) = detect_key(&audio, rate) else {
            panic!("no key");
        };
        assert_eq!((from_notes.root, from_notes.minor), (9, true));
        assert_eq!((root, minor), (from_notes.root, from_notes.minor));
    }

    #[test]
    fn silence_has_no_key() {
        assert_eq!(detect(&[0.0; 12], None), None);
        assert_eq!(detect(&[1.0; 12], None), None);
    }

    #[test]
    fn a_melody_that_comes_home_on_a_minor_is_a_minor_not_c_major() {
        // The same seven notes (the white keys), with A held and the line ending on A.
        let mut total = [1.0; 12];
        for pc in [1, 3, 6, 8, 10] {
            total[pc] = 0.0;
        }
        total[9] = 1.6;
        let mut last = [0.0; 12];
        last[9] = 1.0;
        let k = detect(&total, Some(&last)).unwrap();
        assert_eq!((k.root, k.minor), (9, true));
        // Ending on C instead gives C major from the very same notes.
        total[9] = 1.0;
        total[0] = 1.6;
        let mut last = [0.0; 12];
        last[0] = 1.0;
        let k = detect(&total, Some(&last)).unwrap();
        assert_eq!((k.root, k.minor), (0, false));
    }
}
