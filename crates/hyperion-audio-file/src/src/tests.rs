#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::float_cmp
)]

use super::*;

fn sine(freq: f64, rate: u32, frames: usize, amp: f64) -> Vec<f32> {
    (0..frames)
        .map(|i| {
            (amp * (2.0 * std::f64::consts::PI * freq * i as f64 / f64::from(rate)).sin()) as f32
        })
        .collect()
}

/// THD+N in dB relative to the fitted sine: least-squares fit of a sine/cosine at `freq`,
/// residual RMS over `[skip, len - skip)`.
pub(crate) fn thd_n_db(x: &[f32], freq: f64, rate: u32, skip: usize) -> f64 {
    let w = 2.0 * std::f64::consts::PI * freq / f64::from(rate);
    let (mut sc, mut ss, mut cc, mut ss2, mut cs) = (0.0, 0.0, 0.0, 0.0, 0.0);
    let range = skip..x.len() - skip;
    for i in range.clone() {
        let (s, c) = (w * i as f64).sin_cos();
        let v = f64::from(x[i]);
        sc += v * c;
        ss += v * s;
        cc += c * c;
        ss2 += s * s;
        cs += c * s;
    }
    let det = cc * ss2 - cs * cs;
    let a = (sc * ss2 - ss * cs) / det; // cosine coefficient
    let b = (ss * cc - sc * cs) / det; // sine coefficient
    let (mut res, mut sig) = (0.0, 0.0);
    for i in range.clone() {
        let (s, c) = (w * i as f64).sin_cos();
        let fit = a * c + b * s;
        res += (f64::from(x[i]) - fit).powi(2);
        sig += fit * fit;
    }
    10.0 * (res / sig).log10()
}

/// Goertzel power of `x` at `freq`, normalized to a unit-amplitude sine (0 dB = full-scale tone).
pub(crate) fn tone_level_db(x: &[f32], freq: f64, rate: u32, skip: usize) -> f64 {
    let w = 2.0 * std::f64::consts::PI * freq / f64::from(rate);
    let (mut re, mut im) = (0.0, 0.0);
    let n = x.len() - 2 * skip;
    for (k, v) in x[skip..x.len() - skip].iter().enumerate() {
        let (s, c) = (w * k as f64).sin_cos();
        re += f64::from(*v) * c;
        im += f64::from(*v) * s;
    }
    let amp = 2.0 * (re * re + im * im).sqrt() / n as f64;
    20.0 * amp.max(1e-12).log10()
}

#[test]
fn identity_when_rates_match() {
    let x = vec![sine(440.0, 48_000, 1000, 0.5)];
    assert_eq!(resample(&x, 48_000, 48_000, SrcQuality::High).unwrap(), x);
}

#[test]
fn rejects_bad_input() {
    assert!(resample(&[vec![0.0]], 0, 48_000, SrcQuality::Draft).is_err());
    assert!(
        resample(
            &[vec![0.0; 3], vec![0.0; 4]],
            44_100,
            48_000,
            SrcQuality::Draft
        )
        .is_err()
    );
    assert_eq!(
        resample(&[vec![]], 44_100, 48_000, SrcQuality::High).unwrap(),
        vec![Vec::<f32>::new()]
    );
}

#[test]
fn output_length_follows_the_rate_ratio() {
    let x = vec![sine(1000.0, 44_100, 44_100, 0.5); 2];
    for q in [
        SrcQuality::Draft,
        SrcQuality::Cubic,
        SrcQuality::Standard,
        SrcQuality::High,
    ] {
        let y = resample(&x, 44_100, 48_000, q).unwrap();
        assert_eq!(y.len(), 2);
        assert_eq!(y[0].len(), 48_000, "{q:?}");
        assert_eq!(y[1].len(), 48_000, "{q:?}");
    }
}

#[test]
fn legacy_linear_reader_is_reproduced_exactly() {
    // 3:2 conversion: read positions 0, 1.5, 3, 4.5, ...
    let x = vec![vec![0.0, 1.0, 2.0, 3.0, 4.0, 5.0]];
    let y = resample(&x, 48_000, 32_000, SrcQuality::Draft).unwrap();
    assert_eq!(y[0], vec![0.0, 1.5, 3.0, 4.5]);
}

#[test]
fn catmull_rom_matches_its_kernel_and_clamps_neighbours() {
    let x = vec![vec![0.0f32, 1.0, 0.0, -1.0, 0.0]];
    let y = resample(&x, 2, 4, SrcQuality::Cubic).unwrap();
    // Even outputs land on source frames; odd ones are mid-points.
    assert_eq!(y[0][0], 0.0);
    assert_eq!(y[0][2], 1.0);
    // Mid-point between 0.0 (i=0) and 1.0 (i=1) with the left neighbour clamped to y[0]:
    let (y0, y1, y2, y3) = (0.0f32, 0.0, 1.0, 0.0);
    let expect = ((-0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3) * 0.125
        + (y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3) * 0.25
        + 0.5 * (y2 - y0) * 0.5)
        + y1;
    assert!((y[0][1] - expect).abs() < 1e-6, "{} vs {expect}", y[0][1]);
}

#[test]
fn sinc_beats_linear_on_thd_and_aliasing() {
    let tone = sine(1000.0, 44_100, 88_200, 0.9);
    let mut results = Vec::new();
    for q in [
        SrcQuality::Draft,
        SrcQuality::Cubic,
        SrcQuality::Standard,
        SrcQuality::High,
    ] {
        let y = resample(std::slice::from_ref(&tone), 44_100, 48_000, q).unwrap();
        results.push((q, thd_n_db(&y[0], 1000.0, 48_000, 4_000)));
    }
    let thd = |q: SrcQuality| results.iter().find(|(k, _)| *k == q).unwrap().1;
    assert!(
        thd(SrcQuality::Draft) > -80.0,
        "linear should be poor: {results:?}"
    );
    assert!(
        thd(SrcQuality::Standard) < thd(SrcQuality::Draft) - 30.0,
        "{results:?}"
    );
    assert!(thd(SrcQuality::High) < -90.0, "{results:?}");

    // Aliasing: a 30 kHz tone at 96 kHz converted to 44.1 kHz must not fold to 14.1 kHz.
    let hi = sine(30_000.0, 96_000, 192_000, 0.9);
    let level = |q: SrcQuality| {
        let y = resample(std::slice::from_ref(&hi), 96_000, 44_100, q).unwrap();
        tone_level_db(&y[0], 14_100.0, 44_100, 4_000)
    };
    let (lin, high) = (level(SrcQuality::Draft), level(SrcQuality::High));
    assert!(
        high < lin - 40.0,
        "alias level: linear {lin:.1} dB, sinc {high:.1} dB"
    );
}
