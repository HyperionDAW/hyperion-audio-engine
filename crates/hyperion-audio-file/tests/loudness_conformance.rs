//! EBU Tech 3341 (loudness metering, "EBU Mode") and Tech 3342 (loudness range) conformance
//! signals, synthesised here, with the tolerances the standards give:
//!
//! * momentary / short-term / integrated: +-0.1 LU of the expected value;
//! * loudness range: +-1 LU;
//! * true peak: +0.2 / -0.4 dB (Tech 3341 section 2, "True-peak").
//!
//! A stereo 997 Hz sine at X dBFS (both channels in phase) measures X LUFS.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use hyperion_audio_file::loudness::{LoudnessReport, analyse};

const FS: f64 = 48_000.0;

fn db(x: f64) -> f64 {
    10f64.powf(x / 20.0)
}

/// `seconds` of a sine at `hz`, peak `level_dbfs`, phase continuing from `start` samples.
fn tone(rate: f64, hz: f64, level_dbfs: f64, seconds: f64, start: usize) -> Vec<f32> {
    let a = db(level_dbfs);
    (0..(rate * seconds).round() as usize)
        .map(|i| (a * (std::f64::consts::TAU * hz * (start + i) as f64 / rate).sin()) as f32)
        .collect()
}

/// Concatenates `(level_dbfs, seconds)` segments of a 997 Hz sine, stereo.
fn program(segments: &[(f64, f64)]) -> Vec<f32> {
    let mut v: Vec<f32> = Vec::new();
    for (level, secs) in segments {
        let n = v.len();
        v.extend(tone(FS, 997.0, *level, *secs, n));
    }
    v
}

fn stereo(segments: &[(f64, f64)]) -> LoudnessReport {
    let s = program(segments);
    analyse(&[&s, &s], FS)
}

fn near(got: f32, want: f64, tol: f64, what: &str) {
    assert!(
        (f64::from(got) - want).abs() <= tol,
        "{what}: got {got}, want {want} +-{tol}"
    );
}

#[test]
fn tech3341_case1_minus_23_dbfs_20s() {
    let r = stereo(&[(-23.0, 20.0)]);
    near(r.momentary_max_lufs, -23.0, 0.1, "M");
    near(r.short_term_max_lufs, -23.0, 0.1, "S");
    near(r.integrated_lufs, -23.0, 0.1, "I");
}

#[test]
fn tech3341_case2_minus_33_dbfs_20s() {
    let r = stereo(&[(-33.0, 20.0)]);
    near(r.momentary_max_lufs, -33.0, 0.1, "M");
    near(r.short_term_max_lufs, -33.0, 0.1, "S");
    near(r.integrated_lufs, -33.0, 0.1, "I");
}

#[test]
fn tech3341_case3_relative_gate() {
    // 10 s @ -36, 60 s @ -23, 10 s @ -36 -> I = -23 (the -36 sections fall under the -10 LU gate).
    let r = stereo(&[(-36.0, 10.0), (-23.0, 60.0), (-36.0, 10.0)]);
    near(r.integrated_lufs, -23.0, 0.1, "I");
}

#[test]
fn tech3341_case4_absolute_gate() {
    // 10 s @ -72, 10 s @ -36, 60 s @ -23, 10 s @ -36, 10 s @ -72 -> I = -23.
    let r = stereo(&[
        (-72.0, 10.0),
        (-36.0, 10.0),
        (-23.0, 60.0),
        (-36.0, 10.0),
        (-72.0, 10.0),
    ]);
    near(r.integrated_lufs, -23.0, 0.1, "I");
}

#[test]
fn tech3341_case5_gating_with_a_loud_part() {
    // 20 s @ -26, 20 s @ -20, 20 s @ -26 -> I = -23.0.
    let r = stereo(&[(-26.0, 20.0), (-20.0, 20.0), (-26.0, 20.0)]);
    near(r.integrated_lufs, -23.0, 0.1, "I");
}

#[test]
fn bs1770_surround_5_1_channel_weights() {
    // Analytic BS.1770 value: LUFS = 10 log10(sum G_i * ms_i) with a sine's ms = 0.5 * a^2 and
    // G = 1 for L/R/C, 1.41 for Ls/Rs, LFE excluded. L, R, C at -28 dBFS and Ls, Rs at -24 dBFS
    // (1 kHz) -> -20.97 LUFS.
    let front = tone(FS, 1000.0, -28.0, 20.0, 0);
    let surround = tone(FS, 1000.0, -24.0, 20.0, 0);
    let lfe = tone(FS, 60.0, -10.0, 20.0, 0);
    let r = analyse(&[&front, &front, &front, &lfe, &surround, &surround], FS);
    let want = 10.0 * (0.5 * (3.0 * db(-28.0).powi(2) + 2.0 * 1.41 * db(-24.0).powi(2))).log10();
    near(r.integrated_lufs, want, 0.1, "I");
    near(r.short_term_max_lufs, want, 0.1, "S");
}

#[test]
fn tech3341_momentary_and_short_term_track_a_level_step() {
    // 5 s of silence then a -23 dBFS tone: after 400 ms the momentary max is -23, and the 3 s
    // window needs the whole 3 s to reach -23.
    let r = stereo(&[(-90.0, 5.0), (-23.0, 3.2)]);
    near(r.momentary_max_lufs, -23.0, 0.1, "M");
    near(r.short_term_max_lufs, -23.0, 0.2, "S");
    // Less than 3 s of the tone: short-term never reaches it.
    let short = stereo(&[(-90.0, 5.0), (-23.0, 2.0)]);
    assert!(short.short_term_max_lufs < -24.0, "{short:?}");
}

#[test]
fn tech3342_lra_cases() {
    // (segments, expected LRA in LU), tolerance +-1 LU.
    let cases: [(&[(f64, f64)], f64); 4] = [
        (&[(-20.0, 20.0), (-30.0, 20.0)], 10.0),
        (&[(-20.0, 20.0), (-15.0, 20.0)], 5.0),
        (&[(-40.0, 20.0), (-20.0, 20.0)], 20.0),
        (
            &[
                (-50.0, 20.0),
                (-35.0, 20.0),
                (-20.0, 20.0),
                (-35.0, 20.0),
                (-50.0, 20.0),
            ],
            15.0,
        ),
    ];
    for (i, (seg, want)) in cases.iter().enumerate() {
        let r = stereo(seg);
        near(r.range_lu, *want, 1.0, &format!("LRA case {}", i + 1));
    }
}

/// `fs/4` sine of `peak` linear amplitude with a phase offset, both channels.
fn quarter_fs(peak: f64, phase_deg: f64, rate: f64, seconds: f64) -> Vec<f32> {
    let w = std::f64::consts::TAU * rate / 4.0 / rate;
    (0..(rate * seconds) as usize)
        .map(|i| (peak * (w * i as f64 + phase_deg.to_radians()).sin()) as f32)
        .collect()
}

#[test]
fn true_peak_is_exact_for_the_oversampled_grid() {
    // 45 degrees: the samples sit at 0.707 of the crest (-9.03 dBFS for a -6.02 dB crest) and
    // the 4x grid lands on the crest itself.
    let s = quarter_fs(0.5, 45.0, FS, 3.0);
    let r = analyse(&[&s, &s], FS);
    near(r.sample_peak_dbfs, -9.03, 0.1, "sample peak");
    let want = -6.02;
    assert!(
        r.true_peak_dbtp as f64 >= want - 0.4 && r.true_peak_dbtp as f64 <= want + 0.2,
        "{r:?}"
    );
}

#[test]
fn true_peak_phase_sweep_at_fs_over_4() {
    // BS.1770 Annex 2: 4x oversampling can miss the crest by at most a quarter of the grid step
    // (11.25 degrees at fs/4), i.e. 0.17 dB. Tech 3341 allows +0.2 / -0.4 dB. The sine fades in
    // over 20 ms: starting at full amplitude on sample 1 makes the band-limited interpolation
    // ring (Gibbs) and reads up to +0.22 dB high, which is the stimulus, not the detector.
    let want = -6.02;
    let (mut worst_hi, mut worst_lo) = (f64::MIN, f64::MAX);
    for phase in [0.0, 11.25, 22.5, 33.75, 45.0, 56.25, 67.5, 78.75] {
        let mut s = quarter_fs(0.5, phase, FS, 3.0);
        let fade = (0.020 * FS) as usize;
        for (i, v) in s.iter_mut().take(fade).enumerate() {
            *v *= i as f32 / fade as f32;
        }
        let r = analyse(&[&s, &s], FS);
        let err = f64::from(r.true_peak_dbtp) - want;
        worst_hi = worst_hi.max(err);
        worst_lo = worst_lo.min(err);
        assert!(
            (-0.4..=0.2).contains(&err),
            "phase {phase}: {err:+.3} dB, {r:?}"
        );
    }
    println!("true-peak error over the phase sweep: {worst_lo:+.3} .. {worst_hi:+.3} dB");
}

#[test]
fn true_peak_of_a_full_scale_pair_reports_an_over() {
    // Two adjacent full-scale samples of the same sign (+1, +1) surrounded by silence reconstruct
    // above 0 dBFS between them: the classic inter-sample over.
    let mut s = vec![0.0f32; 48_000];
    for k in 0..8 {
        s[1000 + k * 4000] = 1.0;
        s[1001 + k * 4000] = 1.0;
    }
    let r = analyse(&[&s, &s], FS);
    assert!(r.sample_peak_dbfs <= 0.01, "{r:?}");
    assert!(r.true_peak_dbtp > 0.5, "{r:?}");
}

#[test]
fn true_peak_matches_the_sample_peak_for_a_low_frequency_sine() {
    // Tech 3341 style: a 500 Hz sine at -6 dBFS: true peak -6.0 dBTP within tolerance.
    let s = tone(FS, 500.0, -6.0, 3.0, 0);
    let r = analyse(&[&s, &s], FS);
    near(r.true_peak_dbtp, -6.0, 0.3, "TP");
}

#[test]
fn rates_other_than_48k_measure_the_same_loudness() {
    for rate in [44_100.0, 96_000.0] {
        let s = tone(rate, 997.0, -23.0, 20.0, 0);
        let r = analyse(&[&s, &s], rate);
        near(r.integrated_lufs, -23.0, 0.1, &format!("I @ {rate}"));
    }
}
