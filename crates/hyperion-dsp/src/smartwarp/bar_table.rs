//! The table with which [`super::meter`] finds the first beat of a bar.
//!
//! A conditional logit mixture over the beats that could be the first one, fitted on 6,155
//! readings of about 3,000 pieces in 4/4 whose bars are known: the factory loops, mixes of them
//! and sequenced songs. On pieces the fit has not seen, 78 % of the bar starts are right (34 % with
//! the rule before it), and the chances it gives are true: of the bar starts with a chance above
//! 0.9, 94 % are right.

/// Sixteenths of a bar.
pub(super) const SLOTS: usize = 16;
/// What is known about every sixteenth, see [`Pattern::slots`].
pub(super) const CHANNELS: usize = 7;

/// One of the ways in which bars are played. The score of a beat as the first one is the
/// logarithm of the summed exponentials of its patterns.
#[derive(Debug)]
pub(super) struct Pattern {
    /// How common the pattern is.
    pub bias: f32,
    /// Weights per channel and sixteenth from the first beat on. Hits count against the mean of
    /// their band, changes as five times their distance from the mean change.
    pub slots: [[f32; SLOTS]; CHANNELS],
    /// Weight of the height of the beat's place against the strongest place in the beat.
    pub height: f32,
    /// Weight of ten times the hits behind the middle of the beat.
    pub late: f32,
    /// Weight of ten times the hits before the middle of the beat.
    pub early: f32,
    /// Weight of the start of a loop of whole bars.
    pub start: f32,
}

pub(super) static PATTERNS: [Pattern; 3] = [
    Pattern {
        bias: -0.15,
        slots: [
            // low band
            [
                0.45, -0.56, -0.36, 0.33, 0.13, -0.05, -0.02, -0.27, 0.35, -0.46, -0.07, 0.13, 0.1,
                0.22, 0.1, -0.02,
            ],
            // mid band
            [
                0.11, -0.47, -0.04, 0.48, 0.24, -0.1, 0.18, 0.06, 0.39, -0.02, 0.22, -0.54, 0.22,
                -0.06, -0.01, -0.65,
            ],
            // high band
            [
                0.46, 0.08, 0.44, -0.07, 0.26, -0.12, 0.11, -0.48, -0.18, -0.11, -0.32, -0.05,
                0.03, -0.26, -0.09, 0.3,
            ],
            // chord change, four beats
            [
                0.69, 0.25, -0.22, -0.2, -0.03, 0.18, 0.03, 0.2, 0.5, 0.17, -0.04, -0.22, -0.42,
                -0.52, -0.37, 0.0,
            ],
            // chord change, two beats
            [
                1.42, 0.59, -0.13, -0.26, -0.07, -0.07, -0.39, -0.25, 0.32, 0.0, -0.15, -0.25,
                -0.34, -0.41, -0.27, 0.26,
            ],
            // bass change
            [
                0.85, 0.55, -0.57, -0.82, 0.02, -0.08, -0.31, -0.11, 0.27, 0.07, -0.39, -0.07,
                0.25, -0.19, 0.42, 0.11,
            ],
            // change in density
            [
                -0.3, 0.65, 0.49, -0.31, -0.13, -0.15, -0.16, -1.16, 1.12, 1.28, -0.58, -0.37,
                -0.06, -0.42, 0.0, 0.11,
            ],
        ],
        height: 0.7,
        late: 0.05,
        early: -0.05,
        start: 3.54,
    },
    Pattern {
        bias: -2.57,
        slots: [
            // low band
            [
                0.96, -0.04, -0.69, 0.04, -0.05, -0.38, -0.3, 1.0, -0.86, 0.01, 0.09, -0.65, 0.68,
                -0.26, 0.38, 0.07,
            ],
            // mid band
            [
                0.77, -0.25, -0.53, -0.1, 0.09, -0.4, -0.18, 0.29, 0.38, 0.23, 0.09, -0.47, 0.27,
                -0.13, -0.16, 0.09,
            ],
            // high band
            [
                0.0, -0.09, -0.2, -0.39, 0.2, -0.47, 0.14, 0.38, 0.37, -0.31, 0.01, -0.4, 0.35,
                -0.2, 0.32, 0.29,
            ],
            // chord change, four beats
            [
                0.22, 0.18, 0.1, 0.06, -0.01, -0.08, -0.12, -0.09, 0.01, -0.02, -0.07, -0.05,
                -0.05, -0.1, -0.07, 0.09,
            ],
            // chord change, two beats
            [
                0.53, 0.43, 0.25, 0.08, 0.01, -0.24, -0.43, -0.47, -0.28, -0.24, -0.22, -0.12,
                0.05, 0.12, 0.16, 0.38,
            ],
            // bass change
            [
                0.04, -0.02, -0.15, -0.16, -0.05, 0.03, -0.01, 0.08, 0.05, -0.03, -0.04, 0.19,
                0.03, -0.08, 0.05, 0.05,
            ],
            // change in density
            [
                -0.02, -0.07, -0.19, -0.04, -0.09, -0.09, 0.06, -0.04, 0.39, 0.3, -0.11, -0.14,
                -0.26, -0.19, 0.05, 0.45,
            ],
        ],
        height: 0.27,
        late: -0.2,
        early: -0.43,
        start: 0.5,
    },
    Pattern {
        bias: -2.73,
        slots: [
            // low band
            [
                0.86, -0.2, -0.74, -0.18, -0.34, 0.2, 0.99, -0.2, -0.28, -0.14, 0.72, -0.32, -0.21,
                0.32, -0.42, -0.05,
            ],
            // mid band
            [
                0.52, -0.38, -0.45, 0.25, 0.09, 0.08, 0.14, -0.32, 0.17, -0.09, 0.2, -0.22, 0.23,
                0.03, 0.0, -0.26,
            ],
            // high band
            [
                0.24, -0.41, -0.29, 0.31, -0.13, 0.0, 0.16, -0.29, 0.97, -0.01, 0.13, -0.18, -0.43,
                0.09, 0.07, -0.24,
            ],
            // chord change, four beats
            [
                0.3, 0.19, 0.07, 0.0, -0.03, -0.08, -0.11, -0.11, -0.1, -0.09, -0.08, -0.05, -0.03,
                -0.05, 0.02, 0.16,
            ],
            // chord change, two beats
            [
                0.47, 0.28, 0.12, 0.02, -0.03, -0.13, -0.2, -0.22, -0.22, -0.23, -0.18, -0.08, 0.0,
                -0.01, 0.11, 0.3,
            ],
            // bass change
            [
                0.57, 0.38, -0.07, -0.19, -0.37, -0.27, -0.22, -0.22, -0.25, -0.01, -0.02, -0.04,
                0.01, 0.12, 0.18, 0.4,
            ],
            // change in density
            [
                -0.09, 0.14, 0.12, -0.15, -0.04, 0.02, 0.02, -0.21, 0.03, 0.17, -0.07, -0.09,
                -0.05, 0.0, 0.04, 0.15,
            ],
        ],
        height: 0.03,
        late: -0.18,
        early: 0.03,
        start: 0.26,
    },
];
