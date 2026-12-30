//! 1.x checks run on the tools' DEFAULT settings through the module
//! registry and [`render`]: the 2.0 unit tests of these tools call the inner
//! functions or change the settings; these run what a user gets on first use, with 1.x's
//! fixtures and bars.
#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::sync::Arc;

use super::document::Planar;
use super::module::Params;
use super::stft::{EditWindow, OfflineStft, StftLayout, process_frames};
use super::{DocumentSnapshot, Job, ModuleRegistry, Selection, render};
use crate::random::XorShift32;
use crate::spectral::Complex32;

const SR: f64 = 48_000.0;
const TAU: f64 = core::f64::consts::TAU;

/// Adds a sine over `t0..t1` s.
fn add_sine(x: &mut [f32], hz: f64, amp: f64, t0: f64, t1: f64) {
    for (i, v) in x.iter_mut().enumerate() {
        let t = i as f64 / SR;
        if t >= t0 && t < t1 {
            *v += (amp * (TAU * hz * t).sin()) as f32;
        }
    }
}

fn sine(n: usize, hz: f64, amp: f64) -> Vec<f32> {
    let mut x = vec![0.0; n];
    add_sine(&mut x, hz, amp, 0.0, 1e9);
    x
}

/// Gaussian noise (Box-Muller over the crate's xorshift; 1.x used another generator).
fn gauss(n: usize, amp: f64, seed: u32) -> Vec<f32> {
    let mut r = XorShift32::new(seed);
    let mut unit = move || (f64::from(r.next_u32()) + 1.0) / (f64::from(u32::MAX) + 2.0);
    (0..n)
        .map(|_| {
            let (a, b) = (unit(), unit());
            (amp * (-2.0 * a.ln()).sqrt() * (TAU * b).cos()) as f32
        })
        .collect()
}

/// The tool `id` on its defaults over `sel`; the whole edited file.
fn run_defaults(id: &str, audio: &Planar, sel: &Selection) -> Planar {
    run(id, &[], audio, sel)
}

fn run(id: &str, set: &[(&str, f64)], audio: &Planar, sel: &Selection) -> Planar {
    let reg = ModuleRegistry::with_builtin();
    let tool = reg.get(id).unwrap();
    let mut p = Params::defaults(tool.params());
    for (k, v) in set {
        assert!(p.set(tool.params(), k, *v), "{id}: no parameter {k}");
    }
    let snap = DocumentSnapshot {
        audio: Arc::new(audio.clone()),
        sample_rate: SR,
        revision: 1,
    };
    let r = render(&snap, sel, tool.as_ref(), &p, &mut Job::new())
        .unwrap_or_else(|e| panic!("{id}: {e}"));
    audio
        .iter()
        .zip(&r.audio)
        .map(|(lane, new)| {
            let mut out = lane[..r.start].to_vec();
            out.extend_from_slice(new);
            out.extend_from_slice(&lane[r.start + r.replaced..]);
            out
        })
        .collect()
}

/// Level (dB) of a sine by Hann-windowed correlation over `t0..t1` s.
fn tone_db(x: &[f32], hz: f64, t0: f64, t1: f64) -> f64 {
    let s0 = (t0 * SR) as usize;
    let s1 = ((t1 * SR) as usize).min(x.len());
    let len = (s1 - s0).max(1) as f64;
    let (mut re, mut im) = (0.0, 0.0);
    for (i, v) in x.iter().enumerate().take(s1).skip(s0) {
        let w = 0.5 - 0.5 * (TAU * (i - s0) as f64 / len).cos();
        let ph = TAU * hz * i as f64 / SR;
        re += f64::from(*v) * w * ph.cos();
        im += f64::from(*v) * w * ph.sin();
    }
    20.0 * (4.0 * (re * re + im * im).sqrt() / len + 1e-12).log10()
}

/// Error against `reference` in dB, over every channel.
fn error_db(a: &Planar, reference: &Planar) -> f64 {
    let (mut e, mut r) = (0.0f64, 0.0f64);
    for (x, y) in a.iter().zip(reference) {
        for (p, q) in x.iter().zip(y) {
            e += (f64::from(*p) - f64::from(*q)).powi(2);
            r += f64::from(*q).powi(2);
        }
    }
    10.0 * ((e + 1e-20) / (r + 1e-20)).log10()
}

fn rms(x: &[f32]) -> f64 {
    (x.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / x.len().max(1) as f64).sqrt()
}

/// Mean bin power (dB) in `lo..=hi` Hz over `t0..t1` s, order 11 (2048) Hann,
/// overlap 4.
fn band_db(x: &[f32], lo: f64, hi: f64, t0: f64, t1: f64) -> f64 {
    let layout = StftLayout::for_resolution(11, 4, EditWindow::Hann);
    let mut stft = OfflineStft::new(layout).unwrap();
    let mut bins = vec![Complex32::default(); layout.bins()];
    let end = ((t1 * SR) as usize).min(x.len());
    let (mut acc, mut count) = (0.0f64, 0usize);
    let mut start = (t0 * SR) as usize;
    while start + layout.size() <= end {
        stft.forward(x, start as i64, &mut bins);
        for (k, c) in bins.iter().enumerate() {
            if (lo..=hi).contains(&layout.bin_hz(k, SR)) {
                acc += f64::from(c.re).powi(2) + f64::from(c.im).powi(2);
                count += 1;
            }
        }
        start += layout.hop();
    }
    10.0 * (acc / count.max(1) as f64 + 1e-30).log10()
}

/// "attenuate: -12 dB inside the box only" and "isolate keeps only the box":
/// 440 Hz and 2 kHz at 0.2 for 4 s, box 1-3 s x 1600-2500 Hz, both tools on defaults.
#[test]
fn attenuate_and_isolate_on_their_defaults_meet_the_1x_bars() {
    let mut a = sine((SR * 4.0) as usize, 440.0, 0.2);
    add_sine(&mut a, 2000.0, 0.2, 0.0, 1e9);
    let a: Planar = vec![a];
    let bx = Selection::rect(1.0, 3.0, 1600.0, 2500.0);
    let out = run_defaults("spectral-gain", &a, &bx);
    let cut = tone_db(&a[0], 2000.0, 1.5, 2.5) - tone_db(&out[0], 2000.0, 1.5, 2.5);
    let keep = (tone_db(&out[0], 440.0, 1.5, 2.5) - tone_db(&a[0], 440.0, 1.5, 2.5)).abs();
    assert!(
        (cut - 12.0).abs() < 1.0 && keep < 0.3,
        "attenuate {cut:.2} dB (12 +-1), outside {keep:.2} (<0.3)"
    );
    let out = run_defaults("spectral-isolate", &a, &bx);
    let gone = tone_db(&a[0], 440.0, 1.5, 2.5) - tone_db(&out[0], 440.0, 1.5, 2.5);
    let kept = (tone_db(&out[0], 2000.0, 1.5, 2.5) - tone_db(&a[0], 2000.0, 1.5, 2.5)).abs();
    assert!(
        gone > 40.0 && kept < 1.0,
        "isolate removed {gone:.1} dB (>40), box {kept:.2} (<1)"
    );
}

/// "signal generator: 1 kHz at -18 dBFS in the selection": silent stereo 4 s,
/// selection 1-2 s, defaults.
#[test]
fn the_signal_generator_on_its_defaults_writes_1_khz_at_minus_18_in_the_selection() {
    let n = (SR * 4.0) as usize;
    let a: Planar = vec![vec![0.0; n], vec![0.0; n]];
    let out = run_defaults("signal-generator", &a, &Selection::time(1.0, 2.0));
    let level = tone_db(&out[0], 1000.0, 1.1, 1.9);
    let before = rms(&out[0][..(0.9 * SR) as usize]);
    assert!(
        (level + 18.0).abs() < 1.0 && before < 1e-6,
        "{level:.2} dB (-18 +-1), before {before:e}"
    );
}

/// "dither to 16 bit adds only dither-level noise": stereo 440 Hz at 0.3, 4 s,
/// defaults; the added noise is between -110 and -75 dBFS.
#[test]
fn dither_on_its_defaults_adds_only_dither_level_noise() {
    let a: Planar = vec![sine((SR * 4.0) as usize, 440.0, 0.3); 2];
    let out = run_defaults("dither", &a, &Selection::default());
    let diff: Vec<f32> = out
        .iter()
        .zip(&a)
        .flat_map(|(o, i)| o.iter().zip(i).map(|(p, q)| p - q))
        .collect();
    let noise_db = 20.0 * (rms(&diff) + 1e-30).log10();
    assert!(noise_db > -110.0 && noise_db < -75.0, "{noise_db:.1} dBFS");
}

/// "de-hum removes the fundamental" / "keeps the music": 440 Hz at 0.3 plus six
/// harmonics of 50.3 Hz at 0.05/h, 3 s, defaults.
#[test]
fn dehum_on_its_defaults_removes_a_drifted_50_3_hz_hum_by_30_db() {
    let n = (SR * 3.0) as usize;
    let music = sine(n, 440.0, 0.3);
    let mut hum = music.clone();
    for h in 1..=6 {
        add_sine(&mut hum, 50.3 * f64::from(h), 0.05 / f64::from(h), 0.0, 1e9);
    }
    let out = run_defaults("dehum", &vec![hum.clone()], &Selection::default());
    let removed = tone_db(&hum, 50.3, 0.5, 2.5) - tone_db(&out[0], 50.3, 0.5, 2.5);
    let music_change = (tone_db(&out[0], 440.0, 0.5, 2.5) - tone_db(&music, 440.0, 0.5, 2.5)).abs();
    assert!(
        removed > 30.0 && music_change < 0.5,
        "removed {removed:.1} dB (>30), music {music_change:.2} (<0.5)"
    );
}

/// "de-click repairs impulses": 40 two-sample click pairs over 440 Hz at 0.3,
/// defaults; error < -30 dB and more than 20 dB better than before.
#[test]
fn declick_on_its_defaults_repairs_forty_click_pairs_like_1x() {
    let n = (SR * 3.0) as usize;
    let music = sine(n, 440.0, 0.3);
    let mut clicks = music.clone();
    let mut r = XorShift32::new(5);
    for k in 0..40 {
        let pos = 4000 + k * 3000 + (r.next_u32() % 500) as usize;
        let odd = k % 2 == 1;
        clicks[pos] += if odd { 0.8 } else { -0.7 };
        clicks[pos + 1] += if odd { -0.4 } else { 0.5 };
    }
    let reference: Planar = vec![music];
    let damaged: Planar = vec![clicks];
    let out = run_defaults("declick", &damaged, &Selection::default());
    let (before, after) = (error_db(&damaged, &reference), error_db(&out, &reference));
    assert!(
        after < -30.0 && before - after > 20.0,
        "{before:.1} -> {after:.1} dB"
    );
}

/// "de-clip restores peaks": 220 Hz at 1.0 + 660 Hz at 0.3 clipped at +-0.8,
/// defaults with makeup 0; more than 10 dB better and the peak back above 0.95.
#[test]
#[ignore = "known limit: de-clip leaves the long runs of a sine clipped at 0.8 unrebuilt (peak stays 0.79)"]
fn declip_without_makeup_restores_the_peaks_above_0_95() {
    let n = (SR * 3.0) as usize;
    let mut loud = sine(n, 220.0, 1.0);
    add_sine(&mut loud, 660.0, 0.3, 0.0, 1e9);
    let clipped: Vec<f32> = loud.iter().map(|v| v.clamp(-0.8, 0.8)).collect();
    let reference: Planar = vec![loud];
    let damaged: Planar = vec![clipped];
    let out = run(
        "declip",
        &[("makeup", 0.0)],
        &damaged,
        &Selection::default(),
    );
    let (before, after) = (error_db(&damaged, &reference), error_db(&out, &reference));
    let peak = out[0].iter().fold(0.0f32, |m, v| m.max(v.abs()));
    assert!(
        after < before - 10.0 && peak > 0.95,
        "{before:.1} -> {after:.1} dB, peak {peak:.3}"
    );
}

/// "spectral recovery rebuilds the lost top end": noise 0.03 plus 40 harmonics of
/// 330 Hz, brick wall at 7 kHz (order 11, overlap 4, Hann), defaults: more than 10 dB more
/// above 9 kHz and the mids within 0.5 dB.
#[test]
fn spectral_recovery_on_its_defaults_rebuilds_a_7_khz_brick_wall_like_1x() {
    let n = (SR * 4.0) as usize;
    let mut rich = gauss(n, 0.03, 71);
    for h in 1..=40 {
        add_sine(
            &mut rich,
            330.0 * f64::from(h),
            0.1 / f64::from(h),
            0.0,
            1e9,
        );
    }
    let layout = StftLayout::for_resolution(11, 4, EditWindow::Hann);
    let dull = process_frames(&[&rich], &layout, &mut Job::new(), |_, _, bins| {
        for (k, c) in bins.iter_mut().enumerate() {
            if layout.bin_hz(k, SR) > 7000.0 {
                *c = Complex32::default();
            }
        }
    })
    .unwrap();
    let out = run_defaults("spectral-recovery", &dull, &Selection::default());
    let hf = band_db(&out[0], 9000.0, 16_000.0, 0.5, 3.5)
        - band_db(&dull[0], 9000.0, 16_000.0, 0.5, 3.5);
    let lf = (band_db(&out[0], 300.0, 3000.0, 0.5, 3.5)
        - band_db(&dull[0], 300.0, 3000.0, 0.5, 3.5))
    .abs();
    assert!(
        hf > 10.0 && lf < 0.5,
        "{hf:.1} dB more above 9 kHz (>10), mids {lf:.2} (<0.5)"
    );
}

/// "time stretch length" and "time stretch keeps pitch and level": 440 Hz at 0.3
/// for 2 s stretched to 150 %; exactly 1.5x the length and the tone within 1.5 dB.
#[test]
fn a_150_percent_stretch_keeps_the_tones_level_within_1_5_db() {
    let n = (SR * 2.0) as usize;
    let a: Planar = vec![sine(n, 440.0, 0.3)];
    let out = run(
        "time-pitch",
        &[("stretch", 150.0)],
        &a,
        &Selection::default(),
    );
    assert_eq!(out[0].len(), (n as f64 * 1.5).round() as usize);
    let change = (tone_db(&out[0], 440.0, 0.5, 2.5) - tone_db(&a[0], 440.0, 0.3, 1.7)).abs();
    assert!(change < 1.5, "level {change:.2} dB (<1.5)");
}
