//! Prints THD+N and aliasing of every SRC quality.
//! `cargo run --release -p hyperion-audio-file --example src_quality`
#![allow(
    clippy::print_stdout,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::needless_range_loop,
    clippy::unwrap_used
)]

use hyperion_audio_file::src::{SrcQuality, resample};

fn sine(freq: f64, rate: u32, frames: usize) -> Vec<f32> {
    (0..frames)
        .map(|i| {
            (0.9 * (2.0 * std::f64::consts::PI * freq * i as f64 / f64::from(rate)).sin()) as f32
        })
        .collect()
}

fn fit_residual_db(x: &[f32], freq: f64, rate: u32, skip: usize) -> f64 {
    let w = 2.0 * std::f64::consts::PI * freq / f64::from(rate);
    let (mut sc, mut ss, mut cc, mut s2, mut cs) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for i in skip..x.len() - skip {
        let (s, c) = (w * i as f64).sin_cos();
        let v = f64::from(x[i]);
        sc += v * c;
        ss += v * s;
        cc += c * c;
        s2 += s * s;
        cs += c * s;
    }
    let det = cc * s2 - cs * cs;
    let (a, b) = ((sc * s2 - ss * cs) / det, (ss * cc - sc * cs) / det);
    let (mut res, mut sig) = (0.0, 0.0);
    for i in skip..x.len() - skip {
        let (s, c) = (w * i as f64).sin_cos();
        let fit = a * c + b * s;
        res += (f64::from(x[i]) - fit).powi(2);
        sig += fit * fit;
    }
    10.0 * (res / sig).log10()
}

fn tone_db(x: &[f32], freq: f64, rate: u32, skip: usize) -> f64 {
    let w = 2.0 * std::f64::consts::PI * freq / f64::from(rate);
    let (mut re, mut im) = (0.0, 0.0);
    for (k, v) in x[skip..x.len() - skip].iter().enumerate() {
        let (s, c) = (w * k as f64).sin_cos();
        re += f64::from(*v) * c;
        im += f64::from(*v) * s;
    }
    let n = (x.len() - 2 * skip) as f64;
    20.0 * (2.0 * (re * re + im * im).sqrt() / n).max(1e-12).log10()
}

fn main() {
    let tone = sine(1000.0, 44_100, 176_400);
    let hi = sine(30_000.0, 96_000, 384_000);
    let near = sine(20_000.0, 48_000, 192_000);
    println!(
        "quality   THD+N 1k 44.1->48 (dB)   alias 30k@96k->44.1k @14.1k (dB)   20k@48k->44.1k THD+N (dB)   time 10 s stereo 44.1->48 (ms)"
    );
    for q in [
        SrcQuality::Draft,
        SrcQuality::Cubic,
        SrcQuality::Standard,
        SrcQuality::High,
    ] {
        let y = resample(std::slice::from_ref(&tone), 44_100, 48_000, q).unwrap();
        let thd = fit_residual_db(&y[0], 1000.0, 48_000, 4000);
        let a = resample(std::slice::from_ref(&hi), 96_000, 44_100, q).unwrap();
        let alias = tone_db(&a[0], 14_100.0, 44_100, 4000);
        let n = resample(std::slice::from_ref(&near), 48_000, 44_100, q).unwrap();
        let near_thd = fit_residual_db(&n[0], 20_000.0, 44_100, 4000);
        let ten: Vec<Vec<f32>> = vec![tone[..44_100].to_vec(); 2];
        let t = std::time::Instant::now();
        let _ = resample(&ten, 44_100, 48_000, q).unwrap();
        println!(
            "{q:?}  {thd:.1}  {alias:.1}  {near_thd:.1}  {:.1}",
            t.elapsed().as_secs_f64() * 1e3
        );
    }
}
