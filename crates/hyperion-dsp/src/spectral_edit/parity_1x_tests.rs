//! 1.x checks that had no 2.0 test of the same bar: the
//! same fixtures and the same numbers, run through the module registry and [`render`] as the
//! editor runs them.
#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::sync::Arc;

use super::document::Planar;
use super::module::Params;
use super::{DocumentSnapshot, Job, ModuleRegistry, Selection, render};
use crate::random::XorShift32;

pub(super) const SR: f64 = 48_000.0;
pub(super) const TAU: f64 = core::f64::consts::TAU;

pub(super) fn sine(n: usize, hz: f64, amp: f64) -> Vec<f32> {
    (0..n)
        .map(|i| (amp * (TAU * hz * i as f64 / SR).sin()) as f32)
        .collect()
}

fn add(a: &mut [f32], b: &[f32]) {
    for (x, y) in a.iter_mut().zip(b) {
        *x += y;
    }
}

/// Runs the tool `id` with its defaults changed by `set` over `sel` and returns the whole
/// edited file.
pub(super) fn run(id: &str, set: &[(&str, f64)], audio: &Planar, sel: &Selection) -> Planar {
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
    // Splices the edit in like the document does; time tools (wow & flutter) may change the
    // length, as in 1.x.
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

pub(super) fn whole() -> Selection {
    Selection::default()
}

/// Level (dB) of a sine component by Hann-windowed correlation over `t0..t1` s.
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

/// Error of `a` against `reference` over every channel, dB.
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

/// "music rebalance at 0 dB is transparent", "music rebalance removes centred harmonic
/// (vocal) content", "center extract keeps centre, removes sides", "deconstruct at 0 dB is
/// transparent": a centred 600 Hz, a hard-left 1500 Hz and a little noise, 3 s.
#[test]
fn separation_tools_meet_the_1x_bars() {
    let n = (3.0 * SR) as usize;
    let mut r = XorShift32::new(7);
    let mut left = sine(n, 600.0, 0.3);
    add(&mut left, &sine(n, 1500.0, 0.3));
    let mut right = sine(n, 600.0, 0.3);
    for (l, rr) in left.iter_mut().zip(right.iter_mut()) {
        *l += 0.002 * r.next_bipolar();
        *rr += 0.002 * r.next_bipolar();
    }
    let st: Planar = vec![left, right];
    let mut fails = Vec::new();

    let out = run("music-rebalance", &[], &st, &whole());
    let e = error_db(&out, &st);
    eprintln!("music rebalance at 0 dB: {e:.1} dB");
    if e >= -60.0 {
        fails.push(format!("rebalance at 0 dB {e:.1} dB (1.x < -60)"));
    }

    let out = run("music-rebalance", &[("vocals", -60.0)], &st, &whole());
    let centre = tone_db(&st[0], 600.0, 0.5, 2.5) - tone_db(&out[0], 600.0, 0.5, 2.5);
    let side = (tone_db(&st[0], 1500.0, 0.5, 2.5) - tone_db(&out[0], 1500.0, 0.5, 2.5)).abs();
    eprintln!("rebalance vocals -60: centre {centre:.1} dB down, side {side:.2} dB");
    if centre <= 10.0 || side >= 3.0 {
        fails.push(format!(
            "rebalance vocals: centre {centre:.1} (>10), side {side:.2} (<3)"
        ));
    }

    let out = run("center-extract", &[], &st, &whole());
    let side = tone_db(&st[0], 1500.0, 0.5, 2.5) - tone_db(&out[0], 1500.0, 0.5, 2.5);
    let centre = (tone_db(&st[0], 600.0, 0.5, 2.5) - tone_db(&out[0], 600.0, 0.5, 2.5)).abs();
    eprintln!("center extract: side {side:.1} dB down, centre {centre:.2} dB");
    if side <= 20.0 || centre >= 1.0 {
        fails.push(format!(
            "center extract: side {side:.1} (>20), centre {centre:.2} (<1)"
        ));
    }

    let out = run("deconstruct", &[], &st, &whole());
    let e = error_db(&out, &st);
    eprintln!("deconstruct at 0 dB: {e:.1} dB");
    if e >= -60.0 {
        fails.push(format!("deconstruct at 0 dB {e:.1} dB (1.x < -60)"));
    }
    assert!(fails.is_empty(), "{}", fails.join("\n"));
}

/// "phase: invert channel 1" and "channel ops: swap channels".
#[test]
fn phase_invert_and_channel_swap_do_what_1x_did() {
    let n = (4.0 * SR) as usize;
    let a: Planar = vec![sine(n, 440.0, 0.2), sine(n, 440.0, 0.2)];
    let out = run("phase", &[("auto", 0.0), ("invertL", 1.0)], &a, &whole());
    let mean = out[0]
        .iter()
        .zip(&a[0])
        .map(|(o, i)| f64::from((o + i).abs()))
        .sum::<f64>()
        / n as f64;
    assert!(mean < 1e-4, "channel 1 inverted: mean |out + in| {mean}");
    assert_eq!(out[1], a[1], "channel 2 untouched");

    let st: Planar = vec![sine(n, 300.0, 0.2), sine(n, 700.0, 0.2)];
    let out = run("channel-ops", &[("op", 1.0)], &st, &whole());
    let l700 = tone_db(&out[0], 700.0, 1.0, 3.0);
    let r300 = tone_db(&out[1], 300.0, 1.0, 3.0);
    let l300 = tone_db(&out[0], 300.0, 1.0, 3.0);
    assert!(
        l700 > -20.0 && r300 > -20.0 && l300 < -60.0,
        "swap: left 700 Hz {l700:.1}, right 300 Hz {r300:.1}, left 300 Hz {l300:.1} dB"
    );
}

/// Pitch spread and centre of the main partial in 0.2 s windows (finest
/// DFT peak 420..460 Hz in 0.25 Hz steps).
fn pitch_spread(x: &[f32]) -> (f64, f64) {
    let secs = x.len() as f64 / SR;
    let mut f = Vec::new();
    let mut t = 0.4;
    while t + 0.2 < secs - 0.4 {
        let mut best = (440.0, f64::MIN);
        let mut hz = 420.0;
        while hz <= 460.0 {
            let d = tone_db(x, hz, t, t + 0.2);
            if d > best.1 {
                best = (hz, d);
            }
            hz += 0.25;
        }
        f.push(best.0);
        t += 0.1;
    }
    let mean = f.iter().sum::<f64>() / f.len().max(1) as f64;
    let var = f.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / f.len().max(1) as f64;
    (var.sqrt(), mean)
}

/// "wow & flutter steadies the pitch" (spread under 0.35 of before, centre within 1.5 Hz of
/// 440) and "wow & flutter leaves a steady tone alone" (spread under 0.3 Hz, centre within
/// 0.3 Hz).
#[test]
fn wow_and_flutter_steadies_a_wobble_and_leaves_a_steady_tone_alone() {
    let n = (4.0 * SR) as usize;
    let mut ph = 0.0;
    let wob: Vec<f32> = (0..n)
        .map(|i| {
            // 0.75 Hz: three whole cycles, so the true centre is 440 Hz.
            let f = 440.0 * 2f64.powf(25.0 / 1200.0 * (TAU * 0.75 * i as f64 / SR).sin());
            ph += f / SR;
            (0.3 * (TAU * ph).sin() + 0.1 * (2.0 * TAU * ph).sin()) as f32
        })
        .collect();
    let (before, _) = pitch_spread(&wob);
    let out = run("wow-flutter", &[], &vec![wob], &whole());
    let (after, centre) = pitch_spread(&out[0]);
    eprintln!("wow & flutter: spread {before:.2} -> {after:.2} Hz, centre {centre:.2} Hz");
    let mut fails = Vec::new();
    if after >= before * 0.35 || (centre - 440.0).abs() >= 1.5 {
        fails.push(format!(
            "wobble: spread {before:.2} -> {after:.2} (< 0.35x), centre {centre:.2} (440 +-1.5)"
        ));
    }
    let mut steady = sine(n, 440.0, 0.3);
    add(&mut steady, &sine(n, 880.0, 0.1));
    let out = run("wow-flutter", &[], &vec![steady], &whole());
    let (spread, centre) = pitch_spread(&out[0]);
    eprintln!("wow & flutter on a steady tone: spread {spread:.2} Hz, centre {centre:.2} Hz");
    if spread >= 0.3 || (centre - 440.0).abs() >= 0.3 {
        fails.push(format!(
            "steady: spread {spread:.2} (< 0.3), centre {centre:.2} (440 +-0.3)"
        ));
    }
    assert!(fails.is_empty(), "{}", fails.join("\n"));
}

pub(super) fn gauss(n: usize, seed: u32) -> Vec<f32> {
    let mut r = XorShift32::new(seed);
    let mut unit = move || (f64::from(r.next_u32()) + 1.0) / (f64::from(u32::MAX) + 2.0);
    (0..n)
        .map(|_| {
            let (a, b) = (unit(), unit());
            ((-2.0 * a.ln()).sqrt() * (TAU * b).cos()) as f32
        })
        .collect()
}

pub(super) fn rms(x: &[f32]) -> f64 {
    (x.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / x.len().max(1) as f64).sqrt()
}

/// Mean power (dB) of the bins in `lo..=hi` Hz over `t0..t1` s: 2048-point Hann frames,
/// hop 512.
pub(super) fn band_db(x: &[f32], lo: f64, hi: f64, t0: f64, t1: f64) -> f64 {
    const SIZE: usize = 2048;
    let end = ((t1 * SR) as usize).min(x.len());
    let bins: Vec<usize> = (0..=SIZE / 2)
        .filter(|&k| (lo..=hi).contains(&(k as f64 * SR / SIZE as f64)))
        .collect();
    let (mut acc, mut count) = (0.0, 0usize);
    let mut start = (t0 * SR) as usize;
    while start + SIZE <= end {
        for &k in &bins {
            let (mut re, mut im) = (0.0, 0.0);
            for i in 0..SIZE {
                let w = 0.5 - 0.5 * (TAU * i as f64 / SIZE as f64).cos();
                let ph = TAU * (k * i) as f64 / SIZE as f64;
                re += f64::from(x[start + i]) * w * ph.cos();
                im -= f64::from(x[start + i]) * w * ph.sin();
            }
            acc += re * re + im * im;
            count += 1;
        }
        start += SIZE / 4;
    }
    10.0 * (acc / count.max(1) as f64 + 1e-30).log10()
}

/// "spectral repair mode 0..4": a 3 kHz event buried in noise and a 440 Hz tone, repaired in a
/// box around it; more than 18 dB of the event goes and the tone moves less than 1 dB. Then
/// "remove + fill keeps background level" (within 2 dB).
#[test]
fn spectral_repair_modes_and_remove_meet_the_1x_bars() {
    let n = (3.0 * SR) as usize;
    let mut base = sine(n, 440.0, 0.2);
    add(
        &mut base,
        &gauss(n, 3).iter().map(|v| 0.02 * v).collect::<Vec<_>>(),
    );
    let mut damaged = base.clone();
    for (i, v) in damaged
        .iter_mut()
        .enumerate()
        .take((1.48 * SR) as usize)
        .skip((1.40 * SR) as usize)
    {
        *v += (0.5 * (TAU * 3000.0 * i as f64 / SR).sin()) as f32;
    }
    let damaged: Planar = vec![damaged];
    let sel = Selection::rect(1.39, 1.49, 2600.0, 3500.0);
    let mut fails = Vec::new();
    for mode in 0..5 {
        let out = run(
            "spectral-repair",
            &[("mode", f64::from(mode))],
            &damaged,
            &sel,
        );
        let removed =
            tone_db(&damaged[0], 3000.0, 1.40, 1.48) - tone_db(&out[0], 3000.0, 1.40, 1.48);
        let keep = (tone_db(&out[0], 440.0, 1.2, 1.7) - tone_db(&base, 440.0, 1.2, 1.7)).abs();
        let finite = out[0].iter().all(|v| v.is_finite());
        eprintln!("repair mode {mode}: {removed:.1} dB removed, 440 Hz change {keep:.2} dB");
        if !(finite && removed > 18.0 && keep < 1.0) {
            fails.push(format!(
                "mode {mode}: removed {removed:.1} (>18), 440 Hz {keep:.2} (<1)"
            ));
        }
    }
    let out = run("spectral-remove", &[], &damaged, &sel);
    let span = (1.40 * SR) as usize..(1.48 * SR) as usize;
    let change = 20.0 * (rms(&out[0][span.clone()]) / rms(&base[span])).log10();
    eprintln!("remove + fill: background {change:.2} dB");
    if change.abs() >= 2.0 {
        fails.push(format!(
            "remove + fill background {change:.2} dB (within 2)"
        ));
    }
    assert!(fails.is_empty(), "{}", fails.join("\n"));
}

/// "de-clip rebuilds a hard-clipped voice": a 15-harmonic voice with 40 % of every peak cut
/// away; with the threshold just under the clip level the error drops by more than 25 dB.
#[test]
fn declip_rebuilds_a_hard_clipped_voice_like_1x() {
    let n = (3.0 * SR) as usize;
    let mut ph = 0.0;
    let voice: Vec<f32> = (0..n)
        .map(|i| {
            let t = i as f64 / SR;
            ph += (180.0 + 40.0 * (TAU * 0.5 * t).sin()) / SR;
            let y: f64 = (1..=15)
                .map(|h| {
                    let h = f64::from(h);
                    (TAU * ph * h + h).sin() / h.powf(0.8)
                })
                .sum();
            (0.35 * y) as f32
        })
        .collect();
    let level = voice.iter().fold(0.0f32, |m, v| m.max(v.abs())) * 0.6;
    let hard: Vec<f32> = voice.iter().map(|v| v.clamp(-level, level)).collect();
    let threshold = 20.0 * f64::from(level * 0.999).log10();
    let out = run(
        "declip",
        &[("makeup", 0.0), ("auto", 0.0), ("threshold", threshold)],
        &vec![hard.clone()],
        &whole(),
    );
    let before = error_db(&vec![hard], &vec![voice.clone()]);
    let after = error_db(&out, &vec![voice]);
    eprintln!("de-clip voice: {before:.1} -> {after:.1} dB");
    assert!(
        after < before - 25.0,
        "{before:.1} -> {after:.1} dB (1.x: 25 dB better)"
    );
}

/// "de-plosive leaves phrase onsets alone": a deep voice (105 Hz) starting after a pause is
/// not a pop; 20..200 Hz over its onset changes by less than 1.5 dB.
#[test]
fn deplosive_leaves_a_deep_phrase_onset_alone() {
    let n = (4.0 * SR) as usize;
    let mut ph = 0.0;
    let male: Vec<f32> = (0..n)
        .map(|i| {
            if i < SR as usize {
                return 0.0;
            }
            let t = i as f64 / SR;
            ph += (105.0 + 50.0 * (TAU * 0.35 * t).sin() + 3.0 * (TAU * 5.5 * t).sin()) / SR;
            let y: f64 = (1..=12)
                .map(|h| (TAU * ph * f64::from(h)).sin() / f64::from(h))
                .sum();
            (0.12 * y) as f32
        })
        .collect();
    let out = run("deplosive", &[], &vec![male.clone()], &whole());
    let onset = band_db(&male, 20.0, 200.0, 0.98, 1.25) - band_db(&out[0], 20.0, 200.0, 0.98, 1.25);
    eprintln!("de-plosive on a phrase onset: {onset:.2} dB");
    assert!(onset < 1.5, "onset lowered by {onset:.2} dB (1.x < 1.5)");
}
