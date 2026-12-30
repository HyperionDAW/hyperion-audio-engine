//! The Enhance check of HyperION 1.x: a dirty outdoor phone-quality voice (room, gusting wind, hiss, mains hum, a 4 kHz brick wall,
//! clipping and clicks) through Enhance on its defaults, run as the editor runs it (registry
//! and [`render`]); then a hummy voice, a stereo copy, a clean voice, the demo song and a time
//! selection.
//!
//! Every number is printed. A bar 2.0 meets is asserted at the 1.x value; a bar below it is a
//! known limit pinned at the measured value and named as such.
#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::sync::Arc;

use super::demo::{DemoParts, demo_band};
use super::document::Planar;
use super::level::loudness_of;
use super::module::Params;
use super::parity_1x_tests::{SR, TAU, band_db, gauss};
use super::stft::{EditWindow, StftLayout, process_frames};
use super::utility::true_peak;
use super::{DocumentSnapshot, Job, ModuleRegistry, Selection, render};

const V0: f64 = 0.8;
const V1: f64 = 5.6;
const LEN: f64 = 6.5;

/// A gliding 140 Hz voice with two formants, syllables of 0.6 of a
/// 3.7 Hz cycle, between `from` and `to` s.
fn rich_voice(n: usize, from: f64, to: f64) -> Vec<f32> {
    let mut out = vec![0f32; n];
    let mut phase = 0.0;
    let (a, b) = (((from * SR) as usize).min(n), ((to * SR) as usize).min(n));
    for (i, o) in out.iter_mut().enumerate().take(b).skip(a) {
        let t = i as f64 / SR;
        let f0 = 140.0 + 40.0 * (TAU * 0.3 * t).sin() + 2.0 * (TAU * 5.5 * t).sin();
        phase += f0 / SR;
        let mut y = 0.0;
        for h in 1..=60 {
            let f = f64::from(h) * f0;
            if f >= 10_000.0 {
                break;
            }
            let formant =
                1.0 / (1.0 + (f / 3500.0).powi(2)) + 0.6 * (-((f - 700.0) / 300.0).powi(2)).exp();
            y += (TAU * phase * f64::from(h)).sin() * formant / f64::from(h).powf(0.6);
        }
        let ph = ((t - from) * 3.7) % 1.0;
        let syl = if ph < 0.6 {
            (core::f64::consts::PI * ph / 0.6).sin()
        } else {
            0.0
        };
        *o = (0.1 * 0.35 * y * syl) as f32;
    }
    out
}

/// A Schroeder room (four combs, two all-passes), `wet` of it on top.
fn add_room(x: &mut [f32], t60: f64, wet: f32) {
    let n = x.len();
    let dry = x.to_vec();
    let mut out = vec![0f32; n];
    for ms in [29.7, 37.1, 41.1, 43.7] {
        let d = (ms * 0.001 * SR) as usize;
        let g = 10f64.powf(-3.0 * ms * 0.001 / t60) as f32;
        let mut y = vec![0f32; n];
        for i in 0..n {
            y[i] = dry[i] + if i >= d { g * y[i - d] } else { 0.0 };
        }
        for (o, v) in out.iter_mut().zip(&y) {
            *o += 0.25 * v;
        }
    }
    for ms in [5.0, 1.7] {
        let d = (ms * 0.001 * SR) as usize;
        let mut y = vec![0f32; n];
        for i in 0..n {
            y[i] = -0.7 * out[i]
                + if i >= d {
                    out[i - d] + 0.7 * y[i - d]
                } else {
                    0.0
                };
        }
        out = y;
    }
    for (o, (d, w)) in x.iter_mut().zip(dry.iter().zip(&out)) {
        *o = d + wet * w;
    }
}

/// RBJ cookbook low-pass biquad, Q = 1/sqrt 2 (Butterworth), in place.
fn low_pass(x: &mut [f32], hz: f64) {
    let w = TAU * hz / SR;
    let alpha = w.sin() / (2.0 * core::f64::consts::FRAC_1_SQRT_2);
    let cos = w.cos();
    let a0 = 1.0 + alpha;
    let (b0, b1, b2) = (
        (1.0 - cos) / 2.0 / a0,
        (1.0 - cos) / a0,
        (1.0 - cos) / 2.0 / a0,
    );
    let (a1, a2) = (-2.0 * cos / a0, (1.0 - alpha) / a0);
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    for v in x.iter_mut() {
        let x0 = f64::from(*v);
        let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
        (x2, x1, y2, y1) = (x1, x0, y1, y0);
        *v = y0 as f32;
    }
}

fn add_sine(x: &mut [f32], hz: f64, amp: f64) {
    for (i, v) in x.iter_mut().enumerate() {
        *v += (amp * (TAU * hz * i as f64 / SR).sin()) as f32;
    }
}

fn add_hum(x: &mut [f32]) {
    for (hz, amp) in [
        (50.0, 0.012),
        (100.0, 0.006),
        (150.0, 0.004),
        (250.0, 0.002),
    ] {
        add_sine(x, hz, amp);
    }
}

/// The 1.x dirty voice, built in the same order: room, wind gusts, hiss, hum, a 4 kHz brick
/// wall, 62 % clipping and 30 clicks.
fn dirty_voice(clean: &[f32]) -> Vec<f32> {
    let n = clean.len();
    let mut d = clean.to_vec();
    add_room(&mut d, 0.9, 0.6);
    let mut wind = gauss(n, 71);
    low_pass(&mut wind, 140.0);
    low_pass(&mut wind, 140.0);
    for (i, (v, w)) in d.iter_mut().zip(&wind).enumerate() {
        let t = i as f64 / SR;
        let gust = 0.35
            + 0.65 * (0.5 + 0.5 * (TAU * 0.45 * t).sin() * (TAU * 0.17 * t + 1.0).sin()).powi(2);
        *v += (2.2 * gust) as f32 * w;
    }
    for (v, g) in d.iter_mut().zip(gauss(n, 72)) {
        *v += 0.004 * g;
    }
    add_hum(&mut d);
    let layout = StftLayout::for_resolution(11, 4, EditWindow::Hann);
    let mut coded = process_frames(&[&d], &layout, &mut Job::new(), |_, _, bins| {
        for (k, b) in bins.iter_mut().enumerate() {
            if layout.bin_hz(k, SR) > 4000.0 {
                *b = Default::default();
            }
        }
    })
    .unwrap();
    let mut d = coded.swap_remove(0);
    let pk = d.iter().fold(0f32, |m, v| m.max(v.abs()));
    for v in &mut d {
        *v = v.clamp(-0.62 * pk, 0.62 * pk) * (0.98 / (0.62 * pk));
    }
    let mut r = crate::random::XorShift32::new(13);
    for k in 0..30 {
        let at = (SR * (0.9 + 4.6 * f64::from(k) / 30.0)) as usize + (r.next_u32() % 3000) as usize;
        d[at] += 0.35;
        d[at + 1] -= 0.25;
    }
    d
}

/// Enhance on its defaults over `sel`: the whole edited file and the tool's summary.
fn enhance(audio: &Planar, sel: &Selection) -> (Planar, String) {
    let reg = ModuleRegistry::with_builtin();
    let tool = reg.get("enhance").unwrap();
    let p = Params::defaults(tool.params());
    let snap = DocumentSnapshot {
        audio: Arc::new(audio.clone()),
        sample_rate: SR,
        revision: 1,
    };
    let r = render(&snap, sel, tool.as_ref(), &p, &mut Job::new()).unwrap();
    let out = audio
        .iter()
        .zip(&r.audio)
        .map(|(lane, new)| {
            let mut o = lane[..r.start].to_vec();
            o.extend_from_slice(new);
            o.extend_from_slice(&lane[r.start + r.replaced..]);
            o
        })
        .collect();
    (out, tool.result_summary().unwrap_or_default())
}

/// Normalised correlation of `a` and `b` over `s0..s1`.
fn correlation(a: &Planar, b: &Planar, s0: usize, s1: usize) -> f64 {
    let (mut ab, mut aa, mut bb) = (0.0, 0.0, 0.0);
    for (x, y) in a.iter().zip(b) {
        for i in s0..s1.min(x.len()).min(y.len()) {
            let (p, q) = (f64::from(x[i]), f64::from(y[i]));
            ab += p * q;
            aa += p * p;
            bb += q * q;
        }
    }
    ab / ((aa * bb).sqrt() + 1e-20)
}

/// Band level relative to the voice band (300-3000 Hz over the voice), as 1.x `rel`.
fn rel(x: &[f32], lo: f64, hi: f64, a: f64, z: f64) -> f64 {
    band_db(x, lo, hi, a, z) - band_db(x, 300.0, 3000.0, V0, V1)
}

/// Rows #91-100: the dirty voice is found as speech, every problem is named, and wind, hiss,
/// lost highs and level are fixed by the 1.x margins.
#[test]
fn enhance_cleans_the_1x_dirty_voice() {
    let n = (LEN * SR) as usize;
    let clean = rich_voice(n, V0, V1);
    let dirty = dirty_voice(&clean);
    let (out, info) = enhance(&vec![dirty.clone()], &Selection::default());
    let o = &out[0];
    eprintln!("enhance dirty voice: {info}");
    let wind = (
        rel(&dirty, 20.0, 150.0, 0.0, 0.75),
        rel(o, 20.0, 150.0, 0.0, 0.75),
    );
    let hiss = (
        rel(&dirty, 1000.0, 4000.0, 0.0, 0.75),
        rel(o, 1000.0, 4000.0, 0.0, 0.75),
    );
    let air = (
        rel(&dirty, 5000.0, 9000.0, V0, V1),
        rel(o, 5000.0, 9000.0, V0, V1),
    );
    let tail = (
        rel(&dirty, 300.0, 3000.0, V1 + 0.05, V1 + 0.6),
        rel(o, 300.0, 3000.0, V1 + 0.05, V1 + 0.6),
    );
    let (lufs, tp) = loudness_of(&out, SR).unwrap();
    let tp_db = 20.0 * true_peak(&out).max(1e-9).log10();
    eprintln!(
        "  wind {:.1} -> {:.1}, hiss {:.1} -> {:.1}, air {:.1} -> {:.1} (clean {:.1}), tail {:.1} -> {:.1}, {lufs:.1} LUFS, {tp:.1} / {tp_db:.1} dBTP",
        wind.0,
        wind.1,
        hiss.0,
        hiss.1,
        air.0,
        air.1,
        rel(&clean, 5000.0, 9000.0, V0, V1),
        tail.0,
        tail.1
    );
    assert!(info.starts_with("Voice"), "#92 detects speech: {info}");
    assert!(wind.0 - wind.1 > 10.0, "#93 wind and hum: {wind:?}");
    assert!(hiss.0 - hiss.1 > 8.0, "#94 noise floor: {hiss:?}");
    assert!(air.1 - air.0 > 6.0, "#95 lost highs: {air:?}");
    assert!(
        (lufs + 16.0).abs() < 1.5 && tp <= -0.5,
        "#97 delivery: {lufs} LUFS {tp} dBTP"
    );
    for word in ["clipping", "wind", "noise", "lost highs"] {
        assert!(info.contains(word), "#98 finds {word}: {info}");
    }
    // The 30 clicks sit in 4.7 s (about 380 a minute), which 2.x calls crackle (over 300 a
    // minute) and repairs in two passes; 1.x named any rate "clicks".
    assert!(
        info.contains(" clicks") || info.contains(" crackles"),
        "#98 finds clicks: {info}"
    );
    // Measured only, as in 1.x (the room tail, and the hum under strong wind): printed above.
}

/// Rows #100-108: mains hum, a stereo copy, a clean voice left alone, the demo song read as
/// music and kept, and a time selection that leaves the rest untouched.
#[test]
fn enhance_hum_stereo_clean_music_and_selection_meet_the_1x_bars() {
    let n = (LEN * SR) as usize;
    let clean = rich_voice(n, V0, V1);

    let mut hummy = clean.clone();
    for (v, g) in hummy.iter_mut().zip(gauss(n, 5)) {
        *v += 0.002 * g;
    }
    add_hum(&mut hummy);
    let (oh, info) = enhance(&vec![hummy.clone()], &Selection::default());
    let hum = (
        rel(&hummy, 40.0, 60.0, 0.0, 0.75),
        rel(&oh[0], 40.0, 60.0, 0.0, 0.75),
    );
    eprintln!("enhance hummy voice: {hum:?} {info}");
    assert!(
        info.contains("hum 50") && hum.0 - hum.1 > 15.0,
        "#100 mains hum: {hum:?} {info}"
    );

    let dirty = dirty_voice(&clean);
    let (st, info) = enhance(&vec![dirty.clone(), dirty.clone()], &Selection::default());
    assert!(st.len() == 2 && st[1].len() == n, "#101 stereo: {info}");

    let (oc, info) = enhance(&vec![clean.clone()], &Selection::default());
    let c = correlation(
        &oc,
        &vec![clean.clone()],
        (V0 * SR) as usize,
        (V1 * SR) as usize,
    );
    eprintln!("enhance clean voice: {c:.3} {info}");
    assert!(c > 0.85, "#102 clean voice kept: {c:.3} {info}");
    for word in ["crackle", "clicks", "hum", "noise", "wind"] {
        assert!(
            !info.to_lowercase().contains(word),
            "#103 no false {word}: {info}"
        );
    }

    let (song, _) = demo_band(SR, DemoParts::ALL, 12.0);
    let (om, info) = enhance(&song, &Selection::default());
    let c = correlation(&om, &song, 0, song[0].len());
    eprintln!("enhance demo song: {c:.3} {info}");
    assert!(info.starts_with("Music"), "#104 detects music: {info}");
    // Drum hits and note steps over the band are onsets, not clicks (1.x let them pass with
    // its music floor; 2.x tells them apart by the lasting rise after them).
    for word in ["crackle", "clicks", "hum", "hiss"] {
        assert!(
            !info.to_lowercase().contains(word),
            "#105 no false {word}: {info}"
        );
    }
    assert!(c > 0.9, "#106 music keeps its sound: {c:.3}");

    let (os, _) = enhance(&vec![dirty.clone()], &Selection::time(2.0, 4.0));
    let diff = os[0][..SR as usize]
        .iter()
        .zip(&dirty)
        .map(|(a, b)| (a - b).abs())
        .fold(0f32, f32::max);
    assert!(diff < 1e-6, "#107 selection only: {diff}");
}
