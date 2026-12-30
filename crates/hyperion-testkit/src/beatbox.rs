//! A synthetic beatboxer for the detector and Beatbox to Drums tests.
//!
//! "dum" is a voiced syllable gliding into "m", "ts" a noise burst, "du(t)" a short pitched
//! syllable with a soft "t". [`Synth::pattern`] plays "dum dum ts" (kick, kick, snare, kick,
//! snare) for three bars and "dudut dudut dudut" from high to low in bar four; [`Room`] adds the
//! rooms (quiet hiss, pink-noise fan with 50 Hz mains hum, half a second of reverb).
//! [`score`] is the onset scorer (30 ms window, each found hit used once).

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::many_single_char_names
)]

use core::f64::consts::{PI, TAU};

use crate::signal::Rng;
use crate::spectrum::fft_in_place;

/// Sample rate of every take.
pub const RATE: f64 = 44_100.0;

/// The room a take is recorded in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Room {
    /// Faint hiss only (0.0005 Gauss).
    Quiet,
    /// Pink noise (a fan, traffic) at 0.06 and 50 Hz mains hum at 0.02.
    Noisy,
    /// A small reverberant room: half a second of decaying reflections.
    Reverb,
}

/// Hit classes of the truth: kick.
pub const KICK: u8 = 0;
/// Hit classes of the truth: snare.
pub const SNARE: u8 = 1;
/// Hit classes of the truth: tom.
pub const TOM: u8 = 2;

/// A synthetic take.
#[derive(Debug, Clone, Default)]
pub struct Take {
    /// The audio (mono, [`RATE`]).
    pub audio: Vec<f32>,
    /// `(seconds in the take, class)` of every hit: [`KICK`], [`SNARE`], [`TOM`].
    pub truth: Vec<(f64, u8)>,
    /// Second of the take where the tom fill (bar four) starts.
    pub fill_start: f64,
}

struct Formant {
    hz: f64,
    bandwidth: f64,
    gain: f64,
}

/// The synthetic beatboxer.
#[derive(Debug, Clone)]
pub struct Synth {
    rng: Rng,
}

fn biquad(x: &mut [f32], b: [f64; 3], a: [f64; 2]) {
    let (mut z1, mut z2) = (0.0f64, 0.0f64);
    for v in x.iter_mut() {
        let input = f64::from(*v);
        let out = b[0] * input + z1;
        z1 = b[1] * input - a[0] * out + z2;
        z2 = b[2] * input - a[1] * out;
        *v = out as f32;
    }
}

/// Quality factor of both noise-shaping filters: 1/sqrt 2, a maximally flat (Butterworth) pair.
const FILTER_Q: f64 = core::f64::consts::FRAC_1_SQRT_2;

/// Second-order high-pass `(b, a)` for a corner of `hz`: the "HPF" biquad of Robert
/// Bristow-Johnson's Audio EQ Cookbook with `Q = 1/sqrt 2`, divided through by `a0`, so the
/// recursion is `y = b0 x + z1`, `z1 = b1 x - a1 y + z2`, `z2 = b2 x - a2 y`.
fn high_pass_coefficients(hz: f64) -> ([f64; 3], [f64; 2]) {
    let (sin_w, cos_w) = (TAU * hz / RATE).sin_cos();
    let alpha = sin_w / (2.0 * FILTER_Q);
    let a0 = 1.0 + alpha;
    let edge = (1.0 + cos_w) / 2.0;
    (
        [edge / a0, -(1.0 + cos_w) / a0, edge / a0],
        [-2.0 * cos_w / a0, (1.0 - alpha) / a0],
    )
}

/// Second-order low-pass `(b, a)` for a corner of `hz`: the "LPF" biquad of the same cookbook
/// (`Q = 1/sqrt 2`), in the same normalised form as [`high_pass_coefficients`].
fn low_pass_coefficients(hz: f64) -> ([f64; 3], [f64; 2]) {
    let (sin_w, cos_w) = (TAU * hz / RATE).sin_cos();
    let alpha = sin_w / (2.0 * FILTER_Q);
    let a0 = 1.0 + alpha;
    let edge = (1.0 - cos_w) / 2.0;
    (
        [edge / a0, (1.0 - cos_w) / a0, edge / a0],
        [-2.0 * cos_w / a0, (1.0 - alpha) / a0],
    )
}

fn high_pass(x: &mut [f32], hz: f64) {
    let (b, a) = high_pass_coefficients(hz);
    biquad(x, b, a);
}

fn low_pass(x: &mut [f32], hz: f64) {
    let (b, a) = low_pass_coefficients(hz);
    biquad(x, b, a);
}

fn resonate(x: &[f32], hz: f64, bandwidth: f64) -> Vec<f32> {
    let r = (-PI * bandwidth / RATE).exp();
    let a1 = 2.0 * r * (TAU * hz / RATE).cos();
    let a2 = -r * r;
    let (mut y1, mut y2) = (0.0f64, 0.0f64);
    x.iter()
        .map(|&v| {
            let out = (1.0 - r) * f64::from(v) + a1 * y1 + a2 * y2;
            y2 = y1;
            y1 = out;
            out as f32
        })
        .collect()
}

fn shape(x: &mut [f32], attack: f64, decay: f64) {
    for (i, v) in x.iter_mut().enumerate() {
        let t = i as f64 / RATE;
        *v *= ((t / attack.max(1.0e-4)).min(1.0) * (-(t - attack).max(0.0) / decay).exp()) as f32;
    }
}

fn peak_of(x: &[f32]) -> f32 {
    x.iter().fold(1.0e-9f32, |p, v| p.max(v.abs()))
}

impl Synth {
    /// A beatboxer with a fixed seed.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self {
            rng: Rng::new(seed),
        }
    }

    fn unit(&mut self) -> f64 {
        // (0, 1]
        ((self.rng.next_u64() >> 11) as f64 + 1.0) / (1u64 << 53) as f64
    }

    fn gauss(&mut self) -> f32 {
        let (u1, u2) = (self.unit(), self.unit());
        ((-2.0 * u1.ln()).sqrt() * (TAU * u2).cos()) as f32
    }

    fn uniform(&mut self, a: f64, b: f64) -> f64 {
        a + (b - a) * self.unit()
    }

    /// A glottal pulse train gliding from `f0a` to `f0b` through the formants; peak 1.
    fn voiced(&mut self, seconds: f64, f0a: f64, f0b: f64, formants: &[Formant]) -> Vec<f32> {
        let n = (seconds * RATE) as usize;
        let mut source = Vec::with_capacity(n);
        let (mut phase, mut tilt) = (0.0f64, 0.0f64);
        for i in 0..n {
            let f0 = (f0a + (f0b - f0a) * i as f64 / (n.saturating_sub(1).max(1)) as f64)
                * (1.0 + 0.004 * (TAU * 5.5 * i as f64 / RATE).sin());
            let next = phase + f0 / RATE;
            tilt = if next.floor() > phase.floor() {
                1.0
            } else {
                0.0
            } + 0.95 * tilt;
            phase = next;
            source.push(tilt as f32 + 0.02 * self.gauss());
        }
        let mut y = vec![0.0f32; n];
        for f in formants {
            let part = resonate(&source, f.hz, f.bandwidth);
            for (o, p) in y.iter_mut().zip(&part) {
                *o += f.gain as f32 * p;
            }
        }
        let peak = peak_of(&y);
        for v in &mut y {
            *v /= peak;
        }
        y
    }

    fn burst(&mut self, seconds: f64, low: f64, high: f64, gain: f32) -> Vec<f32> {
        let mut x: Vec<f32> = (0..(seconds * RATE) as usize)
            .map(|_| self.gauss())
            .collect();
        high_pass(&mut x, low);
        low_pass(&mut x, high.min(RATE * 0.495));
        for v in &mut x {
            *v *= gain;
        }
        x
    }

    fn dum(&mut self, voice: f64) -> Vec<f32> {
        let mut out = self.burst(0.006, 200.0, 3000.0, 0.4);
        // "u" glides into "m" without a new attack: one syllable.
        let u = self.voiced(
            0.25,
            voice * 1.05,
            voice * 0.85,
            &[
                Formant {
                    hz: 300.0,
                    bandwidth: 80.0,
                    gain: 1.0,
                },
                Formant {
                    hz: 850.0,
                    bandwidth: 120.0,
                    gain: 0.5,
                },
                Formant {
                    hz: 2400.0,
                    bandwidth: 200.0,
                    gain: 0.12,
                },
            ],
        );
        let m = self.voiced(
            0.25,
            voice * 1.05,
            voice * 0.85,
            &[
                Formant {
                    hz: 250.0,
                    bandwidth: 60.0,
                    gain: 1.0,
                },
                Formant {
                    hz: 1000.0,
                    bandwidth: 200.0,
                    gain: 0.15,
                },
            ],
        );
        let mut um: Vec<f32> = (0..u.len())
            .map(|i| {
                let x = ((i as f64 / RATE - 0.12) / 0.06).clamp(0.0, 1.0) as f32;
                u[i] * (1.0 - x) + 0.6 * m[i] * x
            })
            .collect();
        shape(&mut um, 0.006, 0.11);
        out.extend(um);
        out
    }

    fn tss(&mut self, seconds: f64) -> Vec<f32> {
        let mut out = self.burst(0.008, 2000.0, 8000.0, 0.8);
        let mut s = self.burst(seconds, 3500.0, 12_000.0, 1.0);
        shape(&mut s, 0.004, seconds * 0.45);
        out.extend(s);
        for v in &mut out {
            *v *= 0.9;
        }
        out
    }

    fn du(&mut self, f0: f64, final_t: bool) -> Vec<f32> {
        let mut out = self.burst(0.005, 200.0, 3000.0, 0.4);
        let mut u = self.voiced(
            0.07,
            f0 * 1.03,
            f0,
            &[
                Formant {
                    hz: 300.0,
                    bandwidth: 80.0,
                    gain: 1.0,
                },
                Formant {
                    hz: 850.0,
                    bandwidth: 120.0,
                    gain: 0.5,
                },
                Formant {
                    hz: 2400.0,
                    bandwidth: 200.0,
                    gain: 0.12,
                },
            ],
        );
        shape(&mut u, 0.005, 0.04);
        out.extend(u);
        if final_t {
            out.resize(out.len() + (0.012 * RATE) as usize, 0.0);
            let t = self.burst(0.012, 2500.0, 8000.0, 0.12);
            out.extend(t);
        }
        out
    }

    fn add_room(&mut self, out: &mut [f32], room: Room) {
        match room {
            Room::Quiet => {
                for v in out.iter_mut() {
                    *v += 0.0005 * self.gauss();
                }
            }
            Room::Noisy => {
                let (mut x1, mut x2, mut x3) = (0.0f64, 0.0f64, 0.0f64);
                let (mut y1, mut y2, mut y3) = (0.0f64, 0.0f64, 0.0f64);
                let mut pink = Vec::with_capacity(out.len());
                for _ in 0..out.len() {
                    let x0 = f64::from(self.gauss());
                    let y0 = 0.049_922_035 * x0 - 0.095_993_537 * x1 + 0.050_612_699 * x2
                        - 0.004_408_786 * x3
                        + 2.494_956_002 * y1
                        - 2.017_265_875 * y2
                        + 0.522_189_400 * y3;
                    (x3, x2, x1) = (x2, x1, x0);
                    (y3, y2, y1) = (y2, y1, y0);
                    pink.push(y0 as f32);
                }
                let peak = peak_of(&pink);
                for (i, v) in out.iter_mut().enumerate() {
                    *v +=
                        0.06 * pink[i] / peak + 0.02 * (TAU * 50.0 * i as f64 / RATE).sin() as f32;
                }
            }
            Room::Reverb => {
                let mut ir: Vec<f32> = (0..(0.5 * RATE) as usize)
                    .map(|i| self.gauss() * (-(i as f64) / (0.12 * RATE)).exp() as f32 * 0.15)
                    .collect();
                ir[0] = 1.0;
                let wet = convolve(out, &ir);
                out.copy_from_slice(&wet[..out.len()]);
            }
        }
    }

    /// "dum dum ts" (kick, kick, snare, kick, snare) for three bars, then "dudut dudut dudut" from
    /// high to low in bar four. `latency`: the input arrives that late (the truth is where it
    /// lands in the take).
    pub fn pattern(
        &mut self,
        voice: f64,
        bpm: f64,
        room: Room,
        lead: f64,
        wobble: f64,
        latency: f64,
    ) -> Take {
        let beat = 60.0 / bpm;
        let mut take = Take::default();
        let mut out = vec![0.0f32; ((lead + 16.0 * beat + 1.0) * RATE) as usize];
        // (beats, class, gain, f0 of a tom, soft final t)
        let mut hits: Vec<(f64, u8, f32, f64, bool)> = Vec::new();
        for bar in 0..3 {
            let o = f64::from(bar) * 4.0;
            hits.push((o, KICK, 1.0, 0.0, false));
            hits.push((o + 1.5, KICK, 0.8, 0.0, false));
            hits.push((o + 2.0, SNARE, 0.9, 0.0, false));
            hits.push((o + 3.0, KICK, 0.85, 0.0, false));
            hits.push((o + 3.5, SNARE, 0.5, 0.0, false));
        }
        let toms = [voice * 1.9, voice * 1.6, voice * 1.3];
        for (k, f0) in toms.iter().enumerate() {
            hits.push((12.0 + k as f64, TOM, 0.8, *f0, false));
            hits.push((12.0 + k as f64 + 0.25, TOM, 0.75, f0 * 0.94, true));
        }
        for (at_beats, kind, gain, f0, final_t) in hits {
            let at = lead + at_beats * beat + wobble * f64::from(self.gauss());
            let sound = match kind {
                KICK => {
                    let v = voice * self.uniform(0.97, 1.03);
                    self.dum(v)
                }
                SNARE => self.tss(0.16),
                _ => self.du(f0, final_t),
            };
            let start = (at * RATE) as usize;
            for (i, s) in sound.iter().enumerate() {
                if let Some(o) = out.get_mut(start + i) {
                    *o += gain * s;
                }
            }
            take.truth.push((at + latency, kind));
        }
        take.fill_start = lead + 12.0 * beat + latency;
        self.add_room(&mut out, room);
        let peak = peak_of(&out);
        for v in &mut out {
            *v *= 0.8 / peak;
        }
        let mut audio = vec![0.0f32; (latency * RATE) as usize];
        audio.extend(out);
        take.audio = audio;
        take
    }

    /// The room alone: no hits.
    pub fn room_tone(&mut self, seconds: f64, room: Room) -> Vec<f32> {
        let mut out = vec![0.0f32; (seconds * RATE) as usize];
        self.add_room(&mut out, room);
        out
    }
}

/// Linear convolution of `x` and `h` by FFT (length `x.len() + h.len() - 1`).
fn convolve(x: &[f32], h: &[f32]) -> Vec<f32> {
    let len = x.len() + h.len() - 1;
    let size = len.next_power_of_two();
    let (mut ar, mut ai) = (vec![0.0f64; size], vec![0.0f64; size]);
    let (mut br, mut bi) = (vec![0.0f64; size], vec![0.0f64; size]);
    for (o, v) in ar.iter_mut().zip(x) {
        *o = f64::from(*v);
    }
    for (o, v) in br.iter_mut().zip(h) {
        *o = f64::from(*v);
    }
    fft_in_place(&mut ar, &mut ai);
    fft_in_place(&mut br, &mut bi);
    let mut cr = vec![0.0f64; size];
    let mut ci = vec![0.0f64; size];
    for i in 0..size {
        cr[i] = ar[i] * br[i] - ai[i] * bi[i];
        ci[i] = ar[i] * bi[i] + ai[i] * br[i];
    }
    // Inverse FFT through the forward one: swap real and imaginary parts.
    fft_in_place(&mut ci, &mut cr);
    cr.iter()
        .take(len)
        .map(|v| (*v / size as f64) as f32)
        .collect()
}

/// The scorer of one take.
#[derive(Debug, Clone, Default)]
pub struct Score {
    /// Onset F1 (matched within the window).
    pub f1: f64,
    /// Class accuracy over the matched onsets.
    pub accuracy: f64,
    /// Matched onsets.
    pub matched: usize,
    /// Mean `|found - labelled|` over matched onsets, in ms.
    pub timing_ms: f64,
    /// Worst `|found - labelled|` over matched onsets, in ms.
    pub worst_ms: f64,
    /// Found hits per class (kick, snare, tom, hat), right class and matched.
    pub right: [usize; 4],
    /// Found hits per class.
    pub written: [usize; 4],
    /// Labelled hits per class.
    pub labelled: [usize; 4],
}

impl Score {
    /// Adds the counts of another take (F1 and accuracy are then taken per take, by the caller).
    pub fn add(&mut self, o: &Score) {
        for c in 0..4 {
            self.right[c] += o.right[c];
            self.written[c] += o.written[c];
            self.labelled[c] += o.labelled[c];
        }
        let sum = self.timing_ms * self.matched as f64 + o.timing_ms * o.matched as f64;
        self.matched += o.matched;
        self.timing_ms = sum / self.matched.max(1) as f64;
        self.worst_ms = self.worst_ms.max(o.worst_ms);
    }
}

/// Onsets matched within `window` seconds (each found hit used once); accuracy over the matched
/// ones. `found`: `(seconds, class)` with class 0 kick, 1 snare, 2 tom, 3 hat.
#[must_use]
pub fn score(found: &[(f64, u8)], truth: &[(f64, u8)], window: f64) -> Score {
    let mut used = vec![false; found.len()];
    let mut s = Score::default();
    let (mut right, mut timing) = (0usize, 0.0f64);
    for (_, class) in found {
        s.written[usize::from((*class).min(3))] += 1;
    }
    for &(at, kind) in truth {
        s.labelled[usize::from(kind.min(3))] += 1;
        let mut best: Option<usize> = None;
        let mut distance = window;
        for (k, (seconds, _)) in found.iter().enumerate() {
            let d = (seconds - at).abs();
            if !used[k] && d <= distance {
                distance = d;
                best = Some(k);
            }
        }
        let Some(best) = best else { continue };
        used[best] = true;
        s.matched += 1;
        timing += distance * 1000.0;
        s.worst_ms = s.worst_ms.max(distance * 1000.0);
        if found[best].1 == kind {
            right += 1;
            s.right[usize::from(kind.min(3))] += 1;
        }
    }
    let precision = s.matched as f64 / found.len().max(1) as f64;
    let recall = s.matched as f64 / truth.len().max(1) as f64;
    s.f1 = if precision + recall > 0.0 {
        2.0 * precision * recall / (precision + recall)
    } else {
        0.0
    };
    s.accuracy = right as f64 / s.matched.max(1) as f64;
    s.timing_ms = timing / s.matched.max(1) as f64;
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_take_has_its_hits_and_a_room_tone_none() {
        let take = Synth::new(1).pattern(140.0, 100.0, Room::Quiet, 0.4, 0.0, 0.0);
        // 3 bars of 5 hits and 6 fill syllables.
        assert_eq!(take.truth.len(), 21);
        assert!((take.fill_start - (0.4 + 12.0 * 0.6)).abs() < 1e-9);
        assert!(take.audio.iter().all(|v| v.is_finite()));
        assert!((peak_of(&take.audio) - 0.8).abs() < 1e-3);
        let late = Synth::new(1).pattern(140.0, 100.0, Room::Reverb, 0.4, 0.0, 0.025);
        assert_eq!(late.audio.len(), take.audio.len() + 1102);
        assert!(late.audio.iter().all(|v| v.is_finite()));
        let tone = Synth::new(2).room_tone(1.0, Room::Noisy);
        assert_eq!(tone.len(), 44_100);
        assert!(peak_of(&tone) > 0.02);
    }

    #[test]
    fn the_scorer_matches_each_found_hit_once() {
        let truth = [(1.0, KICK), (2.0, SNARE)];
        let perfect = score(&[(1.01, 0), (2.0, 1)], &truth, 0.03);
        assert!((perfect.f1 - 1.0).abs() < 1e-12 && (perfect.accuracy - 1.0).abs() < 1e-12);
        assert!((perfect.worst_ms - 10.0).abs() < 1e-6);
        let wrong = score(&[(1.0, 0), (2.0, 0), (5.0, 0)], &truth, 0.03);
        assert!((wrong.accuracy - 0.5).abs() < 1e-12);
        assert!((wrong.f1 - 0.8).abs() < 1e-12);
    }

    /// A deterministic probe: an impulse plus three sines (440 Hz, 5 kHz, 15 kHz).
    fn probe() -> Vec<f32> {
        (0..2048)
            .map(|i| {
                let t = f64::from(i) / RATE;
                let impulse = if i == 0 { 1.0 } else { 0.0 };
                (impulse
                    + 0.5 * (TAU * 440.0 * t).sin()
                    + 0.3 * (TAU * 5000.0 * t).sin()
                    + 0.2 * (TAU * 15_000.0 * t).sin()) as f32
            })
            .collect()
    }

    /// Coefficients and filtered probes recorded from the filters as they were before they were
    /// rewritten from the RBJ cookbook (the tan-based bilinear form): the new code matches the
    /// coefficients to 1e-12 and every 128th filtered sample to 1e-6 (f32 rounding), so the
    /// beatbox takes, and the detector tests built on them, stay the same.
    #[test]
    #[allow(clippy::type_complexity)]
    fn the_rewritten_filters_match_the_recorded_old_output() {
        #[rustfmt::skip]
        let golden: [(f64, [f64; 3], [f64; 2], [f64; 3], [f64; 2], [f32; 16], [f32; 16]); 8] = [
        (200.0, [0.9800524883138364, -1.9601049766276728, 0.9800524883138364], [-1.9597070338155826, 0.9605029194397627], [0.00019897140604503214, 0.0003979428120900643, 0.00019897140604503214], [-1.9597070338155826, 0.9605029194397627],
         [0.9800525, 0.26053908, -0.2634371, -0.39818504, 0.74968636, -0.29584894, -0.137466, -0.22379503, 0.8147993, -0.6697493, 0.026839083, 0.065835886, 0.5111221, -0.7531945, 0.20421237, 0.28194344],
         [0.00019897141, -0.055849615, 0.08438755, 0.037733976, -0.09909679, -0.00371585, 0.10001305, -0.02979156, -0.09034982, 0.060885955, 0.06919906, -0.083780766, -0.041395724, 0.098425284, 0.007400675, -0.100271314]),
        (2000.0, [0.8173653471988667, -1.6347306943977333, 0.8173653471988667], [-1.601092394183619, 0.6683689946118475], [0.016819150107057132, 0.033638300214114264, 0.016819150107057132], [-1.601092394183619, 0.6683689946118475],
         [0.81736535, -0.2706885, 0.30762127, -0.33624342, 0.39440385, -0.4558303, 0.47115117, -0.44814643, 0.43801105, -0.45048764, 0.43882838, -0.37949887, 0.3141093, -0.28376082, 0.26467332, -0.21180938],
         [0.01681915, 0.5213334, -0.0432713, -0.45708984, 0.14410602, 0.46639585, -0.36393267, -0.278127, 0.390573, 0.2155394, -0.53502214, 0.038299534, 0.44889092, -0.11713673, -0.48213488, 0.35267156]),
        (2500.0, [0.777023785204012, -1.554047570408024, 0.777023785204012], [-1.5036953412992213, 0.6043997995168271], [0.025176114554401427, 0.050352229108802854, 0.025176114554401427], [-1.5036953412992216, 0.6043997995168272],
         [0.7770238, -0.2994865, 0.342242, -0.3749954, 0.42237386, -0.4690502, 0.4827119, -0.4661181, 0.4518551, -0.44853416, 0.42778182, -0.3735595, 0.31176403, -0.27077505, 0.23828845, -0.18592334],
         [0.025176115, 0.54834586, -0.099846706, -0.42508218, 0.14858335, 0.47522885, -0.41455686, -0.22617525, 0.37981045, 0.21084562, -0.5657922, 0.09574978, 0.4189487, -0.12455506, -0.48795334, 0.39849642]),
        (3000.0, [0.7385387093993098, -1.4770774187986195, 0.7385387093993098], [-1.407505343915143, 0.5466494936820961], [0.03478603744173827, 0.06957207488347654, 0.03478603744173827], [-1.407505343915143, 0.5466494936820963],
         [0.7385387, -0.32412663, 0.36752236, -0.40050867, 0.4400087, -0.47595754, 0.48566687, -0.4700457, 0.4515871, -0.43749067, 0.4091498, -0.35538667, 0.29409915, -0.2461927, 0.20489989, -0.15123177],
         [0.034786038, 0.5806576, -0.15284051, -0.38717902, 0.13581169, 0.494858, -0.46153373, -0.17729081, 0.35852212, 0.21959618, -0.59624225, 0.14409421, 0.38856074, -0.12076225, -0.49781147, 0.43389758]),
        (3500.0, [0.7017838786302734, -1.4035677572605467, 0.7017838786302734], [-1.3125645041987877, 0.49457101032230594], [0.04550162653087957, 0.09100325306175915, 0.04550162653087957], [-1.3125645041987875, 0.4945710103223058],
         [0.7017839, -0.33931658, 0.38091522, -0.41204637, 0.4448127, -0.4720526, 0.4770255, -0.45990843, 0.43716034, -0.41482842, 0.38010198, -0.32505742, 0.26301667, -0.21017256, 0.16280036, -0.107688144],
         [0.045501627, 0.61756635, -0.20451576, -0.3462195, 0.11378288, 0.52021724, -0.50554174, -0.13214041, 0.3339051, 0.23343445, -0.62390214, 0.18380809, 0.36230478, -0.11511333, -0.5057152, 0.45877066]),
        (8000.0, [0.4316037895941804, -0.8632075791883608, 0.4316037895941804], [-0.508717528105478, 0.21769763027124375], [0.17724502554144145, 0.3544900510828829, 0.17724502554144145], [-0.5087175281054781, 0.21769763027124384],
         [0.4316038, -0.2063508, 0.2301574, -0.2439278, 0.24887611, -0.2437969, 0.22618656, -0.1964828, 0.15837878, -0.11463604, 0.06524794, -0.010856325, -0.044437446, 0.09574653, -0.14133951, 0.18152797],
         [0.17724502, 0.7207701, -0.34509104, -0.25543654, 0.10738966, 0.5153749, -0.5466987, -0.10065945, 0.38978168, 0.11840059, -0.5363062, 0.12472105, 0.4785798, -0.31752774, -0.29482374, 0.29703003]),
        (12000.0, [0.25334788442162626, -0.5066957688432525, 0.25334788442162626], [0.16287479927794404, 0.17626633696444918], [0.3347852840605983, 0.6695705681211966, 0.3347852840605983], [0.1628747992779441, 0.17626633696444916],
         [0.25334787, -0.18640128, 0.19421251, -0.19163688, 0.17941064, -0.15791497, 0.12744477, -0.089470334, 0.046700493, -0.0017061814, -0.043780126, 0.087920345, -0.12795942, 0.16110586, -0.18584372, 0.20167837],
         [0.33478528, 0.67964685, -0.31487358, -0.30149326, 0.18266204, 0.4296883, -0.46744984, -0.18872914, 0.50995994, -0.026754485, -0.39274496, -0.013394333, 0.6334702, -0.49657288, -0.11614432, 0.13979985]),
        (21829.5, [0.00024135904904198666, -0.0004827180980839733, 0.00024135904904198666], [1.955578240315035, 0.9565436765112029], [0.9780304792065593, 1.9560609584131186, 0.9780304792065593], [1.9555782403150346, 0.9565436765112028],
         [0.00024135906, 0.00060556293, -0.00013341317, 0.000108512744, -0.00013168032, 0.00015211887, -0.00016481553, 0.0001688585, -0.0001637961, 0.0001498247, -0.00012793914, 9.956169e-5, -6.613801e-5, 2.9310355e-5, 8.828285e-6, -4.5899047e-5],
         [0.9780305, 0.43500394, -0.039058313, -0.62719166, 0.5613176, 0.036201313, -0.096598074, -0.5395041, 0.8558358, -0.3480787, -0.137971, -0.18999884, 0.7569246, -0.5785893, -0.09994057, 0.2075134]),
        ];
        let probe = probe();
        for (hz, hp_b, hp_a, lp_b, lp_a, hp_samples, lp_samples) in golden {
            let (b, a) = high_pass_coefficients(hz);
            for (new, old) in b.iter().chain(&a).zip(hp_b.iter().chain(&hp_a)) {
                assert!(
                    (new - old).abs() < 1e-12,
                    "{hz} Hz high-pass: {new} vs {old}"
                );
            }
            let (b, a) = low_pass_coefficients(hz);
            for (new, old) in b.iter().chain(&a).zip(lp_b.iter().chain(&lp_a)) {
                assert!(
                    (new - old).abs() < 1e-12,
                    "{hz} Hz low-pass: {new} vs {old}"
                );
            }
            let mut high = probe.clone();
            high_pass(&mut high, hz);
            let mut low = probe.clone();
            low_pass(&mut low, hz);
            for (k, (want_h, want_l)) in hp_samples.iter().zip(&lp_samples).enumerate() {
                assert!(
                    (high[k * 128] - want_h).abs() < 1e-6,
                    "{hz} Hz high-pass sample {k}"
                );
                assert!(
                    (low[k * 128] - want_l).abs() < 1e-6,
                    "{hz} Hz low-pass sample {k}"
                );
            }
        }
    }

    /// The filters do what their names say: the 5 kHz tone passes a 2 kHz high-pass and is cut
    /// by a 1 kHz low-pass, while 100 Hz is the other way round (about -3 dB at the corner).
    #[test]
    fn the_filters_pass_and_cut_the_right_side() {
        let gain = |tone: f64, filter: fn(&mut [f32], f64), corner: f64| {
            let mut x: Vec<f32> = (0..8192)
                .map(|i| (TAU * tone * f64::from(i) / RATE).sin() as f32)
                .collect();
            filter(&mut x, corner);
            let peak = x[4096..].iter().fold(0.0f32, |m, v| m.max(v.abs()));
            f64::from(peak)
        };
        assert!(gain(5000.0, high_pass, 2000.0) > 0.9);
        assert!(gain(100.0, high_pass, 2000.0) < 0.01);
        assert!(gain(100.0, low_pass, 1000.0) > 0.99);
        assert!(gain(5000.0, low_pass, 1000.0) < 0.05);
        let at_corner = gain(2000.0, low_pass, 2000.0);
        assert!(
            (at_corner - core::f64::consts::FRAC_1_SQRT_2).abs() < 0.02,
            "{at_corner}"
        );
    }
}
