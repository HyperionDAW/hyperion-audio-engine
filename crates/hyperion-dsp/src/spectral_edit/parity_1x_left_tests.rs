//! Last 1.x spectral checks with 1.x's fixtures and bars: STFT round trips at orders 9/11/13, the
//! channel mask on spectral gain, spectral de-noise at 24 dB, every module on the smoke fixture,
//! de-wind, de-reverb and dialogue isolate on their defaults, and the EQ match ratio.
#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::sync::Arc;

use super::document::Planar;
use super::module::{Params, SpectralModule};
use super::stft::{EditWindow, OfflineStft, StftLayout, process_blocks, process_frames};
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

fn add(x: &mut [f32], y: &[f32]) {
    for (a, b) in x.iter_mut().zip(y) {
        *a += *b;
    }
}

/// `tool` with `set` over `sel`; the whole edited file. The same tool instance keeps what it
/// learned.
fn run_tool(
    tool: &dyn SpectralModule,
    set: &[(&str, f64)],
    audio: &Planar,
    sel: &Selection,
) -> Planar {
    let mut p = Params::defaults(tool.params());
    for (k, v) in set {
        assert!(
            p.set(tool.params(), k, *v),
            "{}: no parameter {k}",
            tool.id()
        );
    }
    let snap = DocumentSnapshot {
        audio: Arc::new(audio.clone()),
        sample_rate: SR,
        revision: 1,
    };
    let r = render(&snap, sel, tool, &p, &mut Job::new())
        .unwrap_or_else(|e| panic!("{}: {e}", tool.id()));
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

fn tool(id: &str) -> Arc<dyn SpectralModule> {
    ModuleRegistry::with_builtin().get(id).unwrap()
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

/// Error against `reference` in dB, over every channel from sample `s0`.
fn error_db(a: &Planar, reference: &Planar, s0: usize) -> f64 {
    let (mut e, mut r) = (0.0f64, 0.0f64);
    for (x, y) in a.iter().zip(reference) {
        for (p, q) in x.iter().zip(y).skip(s0) {
            e += (f64::from(*p) - f64::from(*q)).powi(2);
            r += f64::from(*q).powi(2);
        }
    }
    10.0 * ((e + 1e-20) / (r + 1e-20)).log10()
}

/// RMS of `x` over `t0..t1` s.
fn rms(x: &[f32], t0: f64, t1: f64) -> f64 {
    let part = &x[(t0 * SR) as usize..((t1 * SR) as usize).min(x.len())];
    (part.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / part.len().max(1) as f64).sqrt()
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

/// A gliding 12-harmonic tone with vibrato over `from..to` s, syllables
/// (65 % on, 4 a second) unless `syllables` is off.
fn make_voice(n: usize, from: f64, to: f64, amp: f64, base_hz: f64, syllables: bool) -> Vec<f32> {
    let mut out = vec![0f32; n];
    let mut phase = 0.0f64;
    let a = ((from * SR) as usize).min(n);
    let b = ((to * SR) as usize).min(n);
    for (i, o) in out.iter_mut().enumerate().take(b).skip(a) {
        let t = i as f64 / SR;
        let f0 = base_hz + 50.0 * (TAU * 0.35 * t).sin() + 3.0 * (TAU * 5.5 * t).sin();
        phase += f0 / SR;
        let y: f64 = (1..=12)
            .map(|h| (TAU * phase * f64::from(h)).sin() / f64::from(h))
            .sum();
        let syl = if !syllables || (t * 4.0) % 1.0 < 0.65 {
            1.0
        } else {
            0.05
        };
        *o = (amp * y * syl) as f32;
    }
    out
}

/// 0.3 noise on 2 x 30000 samples comes back below -100 dB
/// at orders 9, 11 and 13 with overlap 2, 4 and 8, and through blocks of 7 frames with 33
/// frames of context at order 11.
#[test]
fn stft_round_trips_at_orders_9_11_13_and_with_33_context_frames_below_minus_100_db() {
    let a = gauss(30_000, 0.3, 7);
    let b = gauss(30_000, 0.3, 8);
    let input: Planar = vec![a.clone(), b.clone()];
    for order in [9, 11, 13] {
        for ov in [2, 4, 8] {
            let l = StftLayout::for_resolution(order, ov, EditWindow::Hann);
            let out = process_frames(&[&a, &b], &l, &mut Job::new(), |_, _, _| {}).unwrap();
            let e = error_db(&out, &input, 0);
            assert!(e < -100.0, "#1 order {order} overlap {ov}: {e:.1} dB");
        }
    }
    let l = StftLayout::for_resolution(11, 4, EditWindow::Hann);
    let out = process_blocks(&[&a, &b], &l, 33, 7, &mut Job::new(), |_| Ok(())).unwrap();
    let e = error_db(&out, &input, 0);
    assert!(e < -100.0, "#2 blocks with context 33: {e:.1} dB");
}

/// Spectral gain -40 on a box 1-2 s x 4-6.5 kHz with channel mask 2
/// changes only the second channel: 5 kHz drops > 30 dB there, < 0.1 dB on the first.
#[test]
fn a_channel_mask_keeps_spectral_gain_to_its_channel() {
    let n = (SR * 3.0) as usize;
    let mut x = vec![0f32; n];
    add_sine(&mut x, 1000.0, 0.3, 0.0, 1e9);
    add_sine(&mut x, 5000.0, 0.3, 0.0, 1e9);
    let a: Planar = vec![x.clone(), x];
    let mut sel = Selection::rect(1.0, 2.0, 4000.0, 6500.0);
    sel.channel_mask = 2;
    let out = run_tool(tool("spectral-gain").as_ref(), &[("gain", -40.0)], &a, &sel);
    let left = (tone_db(&a[0], 5000.0, 1.2, 1.8) - tone_db(&out[0], 5000.0, 1.2, 1.8)).abs();
    let right = tone_db(&a[1], 5000.0, 1.2, 1.8) - tone_db(&out[1], 5000.0, 1.2, 1.8);
    assert!(
        left < 0.1 && right > 30.0,
        "#6 channel mask: channel 1 {left:.2} dB, channel 2 {right:.1} dB down"
    );
}

/// A gliding voice with syllables from 1 s in 0.03
/// noise; the profile learned on 0-0.9 s, reduction 24 dB. The error to the clean voice from
/// 1.5 s falls by > 6 dB and the noise-only part (0.1-0.8 s) by > 16 dB.
#[test]
fn spectral_denoise_at_24_db_meets_the_1x_bars() {
    let n = (SR * 4.0) as usize;
    let mut clean = vec![0f32; n];
    let mut phase = 0.0f64;
    for (i, d) in clean.iter_mut().enumerate().skip(SR as usize) {
        let t = i as f64 / SR;
        let f0 = 150.0 + 60.0 * (TAU * 0.35 * t).sin() + 4.0 * (TAU * 5.5 * t).sin();
        phase += f0 / SR;
        let y: f64 = (1..=12)
            .map(|h| (TAU * phase * f64::from(h)).sin() / f64::from(h))
            .sum();
        let syl = if (t * 4.0) % 1.0 < 0.65 { 1.0 } else { 0.05 };
        *d = (0.12 * y * syl) as f32;
    }
    let mut noisy = clean.clone();
    add(&mut noisy, &gauss(n, 0.03, 11));
    let (clean, noisy): (Planar, Planar) = (vec![clean], vec![noisy]);
    let dn = tool("spectral-denoise");
    let learn: Planar = vec![noisy[0][..(0.9 * SR) as usize].to_vec()];
    dn.learn(&learn, SR, &Params::defaults(dn.params()), &mut Job::new())
        .unwrap();
    let out = run_tool(
        dn.as_ref(),
        &[("reduction", 24.0)],
        &noisy,
        &Selection::default(),
    );
    let s0 = (1.5 * SR) as usize;
    let gain = error_db(&noisy, &clean, s0) - error_db(&out, &clean, s0);
    let residual = 20.0 * (rms(&out[0], 0.1, 0.8) / rms(&noisy[0], 0.1, 0.8)).log10();
    eprintln!("denoise 24: SNR +{gain:.1} dB, noise-only {residual:.1} dB");
    assert!(
        gain > 6.0,
        "#11 de-noise improves the SNR > 6 dB: {gain:.1}"
    );
    assert!(
        residual < -16.0,
        "#12 de-noise removes the noise-only part < -16 dB: {residual:.1}"
    );
}

/// Every module, after learning on the first
/// second, runs on the whole file and on 1-1.5 s of a stereo 3 s fixture and returns finite
/// samples within +-8 and the replaced length (unless it changes length, rate or layout).
#[test]
fn every_module_runs_learned_on_the_whole_file_and_a_selection() {
    let n = (SR * 3.0) as usize;
    let mut l = gauss(n, 0.02, 33);
    let mut r = gauss(n, 0.02, 34);
    for h in 1..=6 {
        add_sine(&mut l, 200.0 * f64::from(h), 0.1 / f64::from(h), 0.0, 1e9);
        add_sine(&mut r, 200.0 * f64::from(h), 0.1 / f64::from(h), 0.0, 1e9);
    }
    add_sine(&mut l, 1500.0, 0.1, 0.0, 99.0);
    let a: Planar = vec![l, r];
    let snap = DocumentSnapshot {
        audio: Arc::new(a.clone()),
        sample_rate: SR,
        revision: 1,
    };
    let learn: Planar = a.iter().map(|c| c[..SR as usize].to_vec()).collect();
    let reg = ModuleRegistry::with_builtin();
    let mut bad = Vec::new();
    let mut runs = 0;
    for m in reg.iter() {
        let p = Params::defaults(m.params());
        if m.learn_label().is_some() {
            // A learn that finds nothing to learn here (no room decay) is fine, as in 1.x.
            let _ = m.learn(&learn, SR, &p, &mut Job::new());
        }
        for sel in [Selection::default(), Selection::time(1.0, 1.5)] {
            let whole = sel.is_empty();
            if (whole && m.needs_selection()) || (!whole && m.whole_file_only()) {
                continue;
            }
            runs += 1;
            let what = if whole { "whole file" } else { "selection" };
            match render(&snap, &sel, m.as_ref(), &p, &mut Job::new()) {
                Ok(res) => {
                    let finite = res
                        .audio
                        .iter()
                        .flatten()
                        .all(|v| v.is_finite() && v.abs() <= 8.0);
                    // The tools that change the length in 1.x: Time/Pitch, Resample and Wow & Flutter.
                    let reshapes = res.new_sample_rate > 0.0
                        || res.audio.len() != a.len()
                        || matches!(m.id(), "time-pitch" | "resample" | "wow-flutter");
                    let length = reshapes || res.audio.iter().all(|c| c.len() == res.replaced);
                    if !finite || !length {
                        bad.push(format!(
                            "{} ({what}): finite {finite}, length {length}",
                            m.id()
                        ));
                    }
                }
                Err(e) => bad.push(format!("{} ({what}): {e}", m.id())),
            }
        }
    }
    eprintln!("module smoke: {runs} runs");
    assert!(runs >= 60, "#34 module smoke ran {runs} cases");
    assert!(bad.is_empty(), "#34 module smoke: {bad:?}");
}

/// De-wind on its defaults takes > 6 dB of the 20-200 Hz rumble before
/// the voice and keeps the voice's 900-3000 Hz band within 1.5 dB.
#[test]
fn dewind_on_its_defaults_cuts_the_1x_rumble_by_6_db() {
    let n = (SR * 4.0) as usize;
    let mut s = make_voice(n, 1.0, 4.0, 0.12, 220.0, false);
    let g = gauss(n, 1.0, 17);
    let mut lp = 0.0f32;
    for (i, (v, gi)) in s.iter_mut().zip(&g).enumerate() {
        lp += 0.02 * (gi - lp);
        let gust = 0.6 + 0.4 * (TAU * 0.7 * i as f64 / SR).sin() as f32;
        *v += 0.5 * gust * lp;
    }
    let a: Planar = vec![s];
    let out = run_tool(tool("dewind").as_ref(), &[], &a, &Selection::default());
    let cut = band_db(&a[0], 20.0, 200.0, 0.1, 0.9) - band_db(&out[0], 20.0, 200.0, 0.1, 0.9);
    let body =
        (band_db(&out[0], 900.0, 3000.0, 1.5, 3.5) - band_db(&a[0], 900.0, 3000.0, 1.5, 3.5)).abs();
    eprintln!("dewind: cut {cut:.1} dB, voice {body:.2} dB");
    assert!(
        cut > 6.0 && body < 1.5,
        "#38 de-wind: {cut:.1} dB cut (> 6), voice {body:.2} dB (< 1.5)"
    );
}

/// Bursts every 0.8 s in a 0.8 s room; de-reverb on its defaults lowers
/// the 200-4000 Hz tail at 1.25-1.75 s by > 3 dB and keeps the direct burst within 2 dB.
#[test]
fn dereverb_on_its_defaults_shortens_the_1x_tail_by_3_db() {
    let n = (SR * 4.0) as usize;
    let mut dry = vec![0f32; n];
    let mut t = 0.2;
    while t < 3.5 {
        for h in 1..=6 {
            add_sine(
                &mut dry,
                300.0 * f64::from(h),
                0.15 / f64::from(h),
                t,
                t + 0.12,
            );
        }
        t += 0.8;
    }
    let ir_len = SR as usize;
    let g = gauss(ir_len, 1.0, 23);
    let ir: Vec<f32> = (0..ir_len)
        .map(|i| (0.012 * f64::from(g[i]) * (-6.9 * i as f64 / (0.8 * SR)).exp()) as f32)
        .collect();
    let mut wet = dry.clone();
    let first = (0.01 * SR) as usize;
    for (i, d) in dry.iter().enumerate() {
        if *d == 0.0 {
            continue;
        }
        for k in first..ir_len.min(n - i) {
            wet[i + k] += d * ir[k];
        }
    }
    let a: Planar = vec![wet];
    let out = run_tool(tool("dereverb").as_ref(), &[], &a, &Selection::default());
    let tail =
        band_db(&a[0], 200.0, 4000.0, 1.25, 1.75) - band_db(&out[0], 200.0, 4000.0, 1.25, 1.75);
    let direct = (band_db(&out[0], 200.0, 4000.0, 1.0, 1.12)
        - band_db(&a[0], 200.0, 4000.0, 1.0, 1.12))
    .abs();
    eprintln!("dereverb: tail {tail:.1} dB, direct {direct:.2} dB");
    assert!(
        tail > 3.0 && direct < 2.0,
        "#39 de-reverb: {tail:.1} dB less tail (> 3), direct {direct:.2} dB (< 2)"
    );
}

/// A voice from 0.5 s in 0.03 noise; dialogue isolate on its defaults
/// lowers the background against the voice by > 8 dB and keeps the voice band within 3 dB.
#[test]
fn dialogue_isolate_on_its_defaults_keeps_the_voice_within_3_db() {
    let n = (SR * 4.0) as usize;
    let clean = make_voice(n, 0.5, 4.0, 0.12, 150.0, true);
    let mut s = clean.clone();
    add(&mut s, &gauss(n, 0.03, 51));
    let a: Planar = vec![s];
    let out = run_tool(
        tool("dialogue-isolate").as_ref(),
        &[],
        &a,
        &Selection::default(),
    );
    let rel =
        |x: &[f32]| band_db(x, 200.0, 8000.0, 0.05, 0.45) - band_db(x, 300.0, 3000.0, 1.0, 4.0);
    let lower = rel(&a[0]) - rel(&out[0]);
    let voice = (band_db(&out[0], 300.0, 3000.0, 1.0, 4.0)
        - band_db(&clean, 300.0, 3000.0, 1.0, 4.0))
    .abs();
    eprintln!("dialogue isolate: background {lower:.1} dB lower, voice {voice:.2} dB");
    assert!(
        lower > 8.0 && voice < 3.0,
        "#43 dialogue isolate: {lower:.1} dB lower (> 8), voice {voice:.2} dB (< 3)"
    );
}

/// Noise brightened by a +9 dB high shelf at 2 kHz is learned as the
/// reference; EQ match on its defaults moves the 4-10 kHz vs 200-800 Hz tilt of the plain
/// noise > 60 % of the way to the reference.
#[test]
fn eq_match_on_its_defaults_moves_the_tilt_60_percent_to_the_reference() {
    let n = (SR * 4.0) as usize;
    let noise: Planar = vec![gauss(n, 0.05, 61)];
    let bright = run_tool(
        tool("eq").as_ref(),
        &[
            ("on3", 1.0),
            ("type3", 3.0),
            ("freq3", 2000.0),
            ("gain3", 9.0),
        ],
        &noise,
        &Selection::default(),
    );
    let em = tool("eq-match");
    em.learn(&bright, SR, &Params::defaults(em.params()), &mut Job::new())
        .unwrap();
    let out = run_tool(em.as_ref(), &[], &noise, &Selection::default());
    let tilt =
        |x: &[f32]| band_db(x, 4000.0, 10_000.0, 0.0, 4.0) - band_db(x, 200.0, 800.0, 0.0, 4.0);
    let (t_ref, t_in, t_out) = (tilt(&bright[0]), tilt(&noise[0]), tilt(&out[0]));
    let share = (t_out - t_in) / (t_ref - t_in);
    eprintln!(
        "eq match: tilt {t_in:.1} -> {t_out:.1} (ref {t_ref:.1}), {:.0} %",
        100.0 * share
    );
    assert!(
        t_ref - t_in > 3.0 && share > 0.6,
        "#51 EQ match: tilt {t_in:.1} -> {t_out:.1} (ref {t_ref:.1}) dB, {:.0} % (> 60 %)",
        100.0 * share
    );
}
