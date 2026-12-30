//! The curves of the input stage's drive, one per [`ConsoleCharacter`].
//!
//! Every curve takes the drive gain `g` in front and gives `1 / sqrt(g)` back behind, so a
//! quiet signal comes out `sqrt(g)` louder whatever the character, and only loud parts
//! differ:
//!
//! * Clean: `tanh`, symmetric (odd harmonics).
//! * Tube: `tanh` with a bias in front that is taken out again behind, so the two half-waves
//!   bend differently (even harmonics too); a 10 Hz high-pass removes the offset this leaves.
//! * Tape: an algebraic curve `v / sqrt(1 + v^2)`, rounder than `tanh` at the knee, followed
//!   by a gentle one-pole low-pass that comes down from 18 kHz to 8 kHz as the drive rises.
//! * Transformer: the signal is split at 200 Hz (a one-pole low-pass and the rest); each part
//!   goes through `tanh`, the low band driven twice as hard and given back half as loud, so
//!   the lows saturate first while a quiet signal still passes flat.
//!
//! The filters keep per-channel state ([`DriveState`]); none of this allocates.

use super::{CHANNELS, ConsoleCharacter};

/// Bias of the Tube curve, in units of the driven signal.
const TUBE_BIAS: f32 = 0.35;
/// Corner of the Tube curve's offset filter, in Hz.
const TUBE_DC_HZ: f64 = 10.0;
/// Corner of the Transformer curve's low band, in Hz.
const TRANSFORMER_LOW_HZ: f64 = 200.0;
/// How much harder the Transformer curve drives its low band.
const TRANSFORMER_LOW_DRIVE: f32 = 2.0;
/// Corner of the Tape curve's low-pass at no drive and at full drive, in Hz.
const TAPE_TONE_HZ: (f64, f64) = (18_000.0, 8_000.0);

/// Filter memory of the stateful curves, per channel.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct DriveState {
    /// Transformer: the input's low band.
    low: [f32; CHANNELS],
    /// Tape: the low-passed output.
    tone: [f32; CHANNELS],
    /// Tube: the offset filter's last input and output.
    dc_in: [f32; CHANNELS],
    dc_out: [f32; CHANNELS],
}

impl DriveState {
    /// Forgets the filter memory (a locate, or a character that comes back in).
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Filter coefficients of one block.
#[derive(Debug, Clone, Copy)]
pub(super) struct DriveCoeffs {
    low: f32,
    tone: f32,
    dc: f32,
    /// `1 / (1 - tanh(TUBE_BIAS)^2)`: brings the Tube curve's slope at 0 back to that of
    /// Clean.
    tube_slope: f32,
    tube_offset: f32,
}

/// One-pole low-pass coefficient for a corner at `hz`.
fn one_pole(hz: f64, sample_rate: f64) -> f32 {
    #[allow(clippy::cast_possible_truncation, reason = "a coefficient in 0..1")]
    let a = (1.0 - (-core::f64::consts::TAU * hz / sample_rate).exp()) as f32;
    a
}

impl DriveCoeffs {
    /// The coefficients at drive amount `drive` (0..=1).
    pub(super) fn new(drive: f32, sample_rate: f64) -> Self {
        let (from, to) = TAPE_TONE_HZ;
        let tone_hz = from + (to - from) * f64::from(drive.clamp(0.0, 1.0));
        let t = TUBE_BIAS.tanh();
        #[allow(clippy::cast_possible_truncation, reason = "a coefficient in 0..1")]
        let dc = (1.0 - core::f64::consts::TAU * TUBE_DC_HZ / sample_rate) as f32;
        Self {
            low: one_pole(TRANSFORMER_LOW_HZ, sample_rate),
            tone: one_pole(tone_hz.min(sample_rate * 0.45), sample_rate),
            dc,
            tube_slope: 1.0 / (1.0 - t * t),
            tube_offset: t,
        }
    }
}

/// The driven sample `x` of channel `k` in `character`: gain `g` in front, `sg = sqrt(g)`.
/// Real-time safe.
#[inline]
pub(super) fn shape(
    character: ConsoleCharacter,
    x: f32,
    g: f32,
    sg: f32,
    k: usize,
    state: &mut DriveState,
    c: &DriveCoeffs,
) -> f32 {
    match character {
        ConsoleCharacter::Clean => (x * g).tanh() / sg,
        ConsoleCharacter::Tube => {
            let y = ((x * g + TUBE_BIAS).tanh() - c.tube_offset) * c.tube_slope / sg;
            let out = y - state.dc_in[k] + c.dc * state.dc_out[k];
            state.dc_in[k] = y;
            state.dc_out[k] = out;
            out
        }
        ConsoleCharacter::Tape => {
            let v = x * g;
            let y = v / (1.0 + v * v).sqrt() / sg;
            state.tone[k] += (y - state.tone[k]) * c.tone;
            state.tone[k]
        }
        ConsoleCharacter::Transformer => {
            state.low[k] += (x - state.low[k]) * c.low;
            let low = state.low[k];
            let high = x - low;
            (g * high).tanh() / sg
                + (g * TRANSFORMER_LOW_DRIVE * low).tanh() / (sg * TRANSFORMER_LOW_DRIVE)
        }
    }
}

/// Steps of [`RAW_LEVEL_DB`]: drive 0, 1/24, ..., 1 (one dB of drive gain apart).
const LEVEL_STEPS: usize = 25;

/// Level of each curve, in dB relative to its input, for a 1 kHz sine with a -18 dBFS peak at
/// 48 kHz, with no makeup, at the drive amounts of [`LEVEL_STEPS`]; rows in the order Clean,
/// Tube, Tape, Transformer. Measured by `tests::print_raw_drive_levels`; [`makeup`] undoes
/// it so that the drive bends the sound without moving the level of a signal at that level.
const RAW_LEVEL_DB: [[f32; LEVEL_STEPS]; 4] = [
    // Clean
    [
        -0.034, 0.457, 0.945, 1.431, 1.914, 2.392, 2.865, 3.330, 3.787, 4.234, 4.667, 5.085, 5.483,
        5.858, 6.204, 6.518, 6.793, 7.025, 7.206, 7.335, 7.406, 7.416, 7.366, 7.256, 7.091,
    ],
    // Tube
    [
        -0.016, 0.479, 0.972, 1.464, 1.953, 2.439, 2.922, 3.401, 3.874, 4.340, 4.797, 5.243, 5.676,
        6.091, 6.485, 6.853, 7.189, 7.487, 7.739, 7.940, 8.082, 8.160, 8.172, 8.116, 7.996,
    ],
    // Tape
    [
        -0.060, 0.426, 0.909, 1.388, 1.861, 2.328, 2.787, 3.236, 3.673, 4.096, 4.500, 4.884, 5.243,
        5.572, 5.869, 6.128, 6.345, 6.518, 6.642, 6.717, 6.741, 6.715, 6.641, 6.519, 6.353,
    ],
    // Transformer
    [
        -0.031, 0.461, 0.951, 1.439, 1.923, 2.404, 2.878, 3.348, 3.809, 4.261, 4.701, 5.127, 5.535,
        5.922, 6.284, 6.616, 6.913, 7.170, 7.382, 7.545, 7.654, 7.708, 7.705, 7.647, 7.537,
    ],
];

/// The makeup gain (linear) behind `character` at drive amount `drive` (0..=1): undoes
/// [`RAW_LEVEL_DB`], interpolated in dB between its steps. Real-time safe.
pub(super) fn makeup(character: ConsoleCharacter, drive: f32) -> f32 {
    let row = match character {
        ConsoleCharacter::Clean => &RAW_LEVEL_DB[0],
        ConsoleCharacter::Tube => &RAW_LEVEL_DB[1],
        ConsoleCharacter::Tape => &RAW_LEVEL_DB[2],
        ConsoleCharacter::Transformer => &RAW_LEVEL_DB[3],
    };
    #[allow(clippy::cast_precision_loss, reason = "a small table")]
    let at = if drive.is_finite() {
        drive.clamp(0.0, 1.0) * (LEVEL_STEPS - 1) as f32
    } else {
        0.0
    };
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "0..=24 by the clamp"
    )]
    let lower = (at as usize).min(LEVEL_STEPS - 2);
    #[allow(clippy::cast_precision_loss, reason = "a small table")]
    let t = at - lower as f32;
    let (a, b) = (
        row.get(lower).copied().unwrap_or(0.0),
        row.get(lower + 1).copied().unwrap_or(0.0),
    );
    let level = a + (b - a) * t;
    10f32.powf(-level / 20.0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::cast_precision_loss, reason = "test code")]

    use super::*;

    const SR: f64 = 48_000.0;

    fn run(character: ConsoleCharacter, input: &[f32], g: f32) -> Vec<f32> {
        let c = DriveCoeffs::new(0.5, SR);
        let mut state = DriveState::default();
        input
            .iter()
            .map(|&x| shape(character, x, g, g.sqrt(), 0, &mut state, &c))
            .collect()
    }

    fn sine(hz: f32, level: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| level * (core::f32::consts::TAU * hz * i as f32 / 48_000.0).sin())
            .collect()
    }

    /// Amplitude of harmonic `h` of `hz` in the second half of `y` (a single-bin DFT).
    fn harmonic(y: &[f32], hz: f32, h: f32) -> f32 {
        let tail = &y[y.len() / 2..];
        let (mut re, mut im) = (0.0f32, 0.0f32);
        for (i, s) in tail.iter().enumerate() {
            let p = core::f32::consts::TAU * hz * h * i as f32 / 48_000.0;
            re += s * p.cos();
            im += s * p.sin();
        }
        2.0 * (re * re + im * im).sqrt() / tail.len() as f32
    }

    #[test]
    fn a_quiet_signal_comes_out_sqrt_g_louder_in_every_character() {
        let g = 4.0;
        let input = sine(1_000.0, 0.001, 9_600);
        for character in [
            ConsoleCharacter::Clean,
            ConsoleCharacter::Tube,
            ConsoleCharacter::Tape,
            ConsoleCharacter::Transformer,
        ] {
            let out = run(character, &input, g);
            let gain = harmonic(&out, 1_000.0, 1.0) / 0.001;
            // Tape's tone filter takes a little off at 1 kHz.
            assert!((gain - 2.0).abs() < 0.05, "{character:?}: {gain}");
        }
    }

    #[test]
    fn tube_adds_even_harmonics_and_no_offset_where_clean_adds_none() {
        let input = sine(200.0, 0.5, 48_000);
        let clean = run(ConsoleCharacter::Clean, &input, 8.0);
        let tube = run(ConsoleCharacter::Tube, &input, 8.0);
        let second = |y: &[f32]| harmonic(y, 200.0, 2.0) / harmonic(y, 200.0, 1.0);
        assert!(second(&clean) < 1e-3, "{}", second(&clean));
        assert!(second(&tube) > 0.02, "{}", second(&tube));
        let tail = &tube[24_000..];
        let mean = tail.iter().sum::<f32>() / tail.len() as f32;
        assert!(mean.abs() < 1e-3, "{mean}");
    }

    #[test]
    fn transformer_bends_the_lows_more_than_the_highs() {
        // Third harmonic over the fundamental, at 60 Hz and at 3 kHz, same level.
        let third = |hz: f32, character| {
            let y = run(character, &sine(hz, 0.25, 48_000), 4.0);
            harmonic(&y, hz, 3.0) / harmonic(&y, hz, 1.0)
        };
        let (low, high) = (
            third(60.0, ConsoleCharacter::Transformer),
            third(3_000.0, ConsoleCharacter::Transformer),
        );
        assert!(low > 2.0 * high, "{low} {high}");
    }

    #[test]
    fn tape_softens_the_top_end() {
        let at = |hz: f32, character| {
            let y = run(character, &sine(hz, 0.01, 48_000), 4.0);
            harmonic(&y, hz, 1.0)
        };
        let tape = at(12_000.0, ConsoleCharacter::Tape) / at(12_000.0, ConsoleCharacter::Clean);
        assert!(tape < 0.9, "{tape}");
    }

    /// RMS out over RMS in of a 1 kHz sine with peak `peak` through `character` at drive
    /// `drive` (0..=1), in dB, before any level compensation.
    fn raw_gain_db(character: ConsoleCharacter, drive: f32, peak: f32, hz: f32) -> f32 {
        let g = 10f32.powf(drive * 24.0 / 20.0);
        let c = DriveCoeffs::new(drive, SR);
        let mut state = DriveState::default();
        let input = sine(hz, peak, 48_000);
        let out: Vec<f32> = input
            .iter()
            .map(|&x| shape(character, x, g, g.sqrt(), 0, &mut state, &c))
            .collect();
        let rms = |y: &[f32]| (y[9_600..].iter().map(|v| v * v).sum::<f32>() / 38_400.0).sqrt();
        20.0 * (rms(&out) / rms(&input)).log10()
    }

    const CHARACTERS: [ConsoleCharacter; 4] = [
        ConsoleCharacter::Clean,
        ConsoleCharacter::Tube,
        ConsoleCharacter::Tape,
        ConsoleCharacter::Transformer,
    ];

    /// Level after the makeup, in dB relative to the input.
    fn compensated_db(character: ConsoleCharacter, drive: f32, peak: f32, hz: f32) -> f32 {
        raw_gain_db(character, drive, peak, hz) + 20.0 * makeup(character, drive).log10()
    }

    #[test]
    fn a_minus_18_dbfs_sine_keeps_its_level_at_every_drive_in_every_character() {
        // Peak -18 dBFS, 1 kHz; every 1 % of the knob and the walk's 54 %.
        for character in CHARACTERS {
            for step in (0..=100).map(|p| p as f32 / 100.0).chain([0.54]) {
                let db = compensated_db(character, step, 0.125_89, 1_000.0);
                assert!(db.abs() <= 0.5, "{character:?} at {step}: {db} dB");
            }
        }
    }

    #[test]
    #[ignore = "prints the level table after the makeup"]
    fn print_compensated_drive_levels() {
        for (label, peak, hz) in [
            ("peak -18 dBFS, 1 kHz", 0.125_89, 1_000.0),
            ("peak -15 dBFS, 1 kHz", 0.177_83, 1_000.0),
            ("peak -18 dBFS, 100 Hz", 0.125_89, 100.0),
        ] {
            println!("{label}");
            for character in CHARACTERS {
                let row: Vec<String> = [0.0, 0.25, 0.5, 0.54, 0.75, 1.0]
                    .iter()
                    .map(|&d| format!("{:+.2}", compensated_db(character, d, peak, hz)))
                    .collect();
                println!("  {character:?}: {}", row.join(" "));
            }
        }
    }

    #[test]
    #[ignore = "prints the raw level table"]
    fn print_raw_drive_levels() {
        for character in CHARACTERS {
            let row: Vec<String> = (0..=24)
                .map(|d| {
                    format!(
                        "{:.3}",
                        raw_gain_db(character, d as f32 / 24.0, 0.125_89, 1_000.0)
                    )
                })
                .collect();
            println!("{character:?}: [{}]", row.join(", "));
        }
    }
}
