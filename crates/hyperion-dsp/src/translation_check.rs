//! Translation Check: hear the master as it would sound on a phone speaker, a laptop, earbuds,
//! in a car, on a club PA or in mono.
//!
//! Monitor only. The legacy app runs the simulation in the audio-device callback after the
//! engine has rendered the block, so offline exports, bounces, freezes and recordings never
//! pass through it; the host keeps it on that path.
//!
//! Each profile is a short chain of RBJ biquads (no impulse responses) plus a stereo width.
//! Profiles are loudness matched to the dry programme in two steps:
//! 1. a static gain measured at [`TranslationCheck::prepare`] on partly correlated pink noise
//!    (K-weighted energy dry vs. simulated, clamped to ±12 dB), and
//! 2. a slow programme match (about 2 s) comparing K-weighted energy before and after the
//!    simulation, held while the dry side is silent and clamped to ±9 dB,
//!
//! so switching compares tone, not level. Profile changes cross-fade over 30 ms; a new request
//! waits for a running fade to finish so quick switching never jumps from a half-faded signal.
//! The output passes a soft ceiling above 0.9.
//!
//! # Threads
//! [`TranslationCheck::new`] returns the processor and a [`TranslationCheckControl`]. The
//! processor lives on the audio thread: [`prepare`](TranslationCheck::prepare) runs while the
//! device is stopped (it allocates nothing but measures 3 s of noise per profile on a rate
//! change), [`process`](TranslationCheck::process) is real-time safe. The control is `Clone`
//! and `Send`; the UI selects the profile through it and polls
//! [`generation`](TranslationCheckControl::generation) to learn of a change.

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::Arc;

use crate::biquad::{BiquadCoeffs, BiquadShape};
use crate::random::Lcg48;

/// Listening profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Profile {
    /// No simulation (the block passes untouched).
    #[default]
    Off = 0,
    /// Small single phone speaker: no bass, honky presence, mono.
    Phone,
    /// Two small laptop drivers close together.
    Laptop,
    /// Unsealed consumer earbuds.
    Earbuds,
    /// Car cabin: cabin gain, door-speaker hole in the low mids, dull top.
    Car,
    /// Large club PA: mostly summed, heavy sub, rolled-off air.
    Club,
    /// Mono sum, no filtering.
    Mono,
}

impl Profile {
    /// Number of profiles including [`Off`](Self::Off).
    pub const COUNT: usize = 7;

    /// All profiles in index order.
    pub const ALL: [Self; Self::COUNT] = [
        Self::Off,
        Self::Phone,
        Self::Laptop,
        Self::Earbuds,
        Self::Car,
        Self::Club,
        Self::Mono,
    ];

    /// Profile of a stored index; an index outside the table is clamped to its nearest end.
    pub fn from_index(index: i32) -> Self {
        Self::ALL[index.clamp(0, Self::COUNT as i32 - 1) as usize]
    }

    /// Index (`Off` = 0).
    pub fn index(self) -> usize {
        self as usize
    }

    /// Menu name ("Phone Speaker", "Club / PA", ...).
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Phone => "Phone Speaker",
            Self::Laptop => "Laptop",
            Self::Earbuds => "Earbuds",
            Self::Car => "Car",
            Self::Club => "Club / PA",
            Self::Mono => "Mono",
        }
    }

    /// Short top-bar label ("Phone", "Club", ...).
    pub fn short_name(self) -> &'static str {
        match self {
            Self::Phone => "Phone",
            Self::Club => "Club",
            other => other.name(),
        }
    }
}

/// Most biquad stages a profile uses.
pub const MAX_STAGES: usize = 7;

/// Cross-fade length on a profile change, seconds.
pub const FADE_SECONDS: f64 = 0.03;

/// Time constant of the programme loudness match, seconds.
pub const MATCH_SECONDS: f64 = 2.0;

/// Length of the static calibration noise per profile, seconds.
pub const CALIBRATION_SECONDS: f64 = 3.0;

/// One profile's filter chain.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Curve {
    stages: [BiquadCoeffs; MAX_STAGES],
    count: usize,
    /// Stereo width: side signal scale (0 = mono sum, 1 = untouched).
    pub width: f32,
    /// Static loudness-match gain (linear), set by calibration.
    pub static_gain: f32,
}

impl Default for Curve {
    fn default() -> Self {
        Self {
            stages: [BiquadCoeffs::IDENTITY; MAX_STAGES],
            count: 0,
            width: 1.0,
            static_gain: 1.0,
        }
    }
}

impl Curve {
    fn add(&mut self, c: BiquadCoeffs) {
        if self.count < MAX_STAGES {
            self.stages[self.count] = c;
            self.count += 1;
        }
    }

    /// The active stages in processing order.
    pub fn stages(&self) -> &[BiquadCoeffs] {
        &self.stages[..self.count]
    }
}

fn design(sr: f64, shape: BiquadShape, f: f32, q: f32, db: f32) -> BiquadCoeffs {
    BiquadCoeffs::make(sr, f, db, q, shape)
}
fn hp(sr: f64, f: f32, q: f32) -> BiquadCoeffs {
    design(sr, BiquadShape::HighPass, f, q, 0.0)
}
fn lp(sr: f64, f: f32, q: f32) -> BiquadCoeffs {
    design(sr, BiquadShape::LowPass, f, q, 0.0)
}
fn peak(sr: f64, f: f32, q: f32, db: f32) -> BiquadCoeffs {
    design(sr, BiquadShape::Peak, f, q, db)
}
/// Shelf with slope S = 1 (`Q = 1/√2`), as in the legacy designer.
fn shelf(sr: f64, f: f32, db: f32, high: bool) -> BiquadCoeffs {
    let shape = if high {
        BiquadShape::HighShelf
    } else {
        BiquadShape::LowShelf
    };
    design(sr, shape, f, core::f32::consts::FRAC_1_SQRT_2, db)
}

/// The filter chain and width of `profile` at `sample_rate` (static gain 1, uncalibrated).
pub fn build_curve(profile: Profile, sample_rate: f64) -> Curve {
    let sr = sample_rate;
    let mut c = Curve::default();
    match profile {
        Profile::Phone => {
            c.width = 0.0;
            c.add(hp(sr, 620.0, 0.707));
            c.add(hp(sr, 620.0, 0.707));
            c.add(peak(sr, 1900.0, 1.0, 5.0));
            c.add(peak(sr, 4600.0, 2.0, 3.0));
            c.add(lp(sr, 9000.0, 0.707));
            c.add(lp(sr, 11000.0, 0.707));
        }
        Profile::Laptop => {
            c.width = 0.45;
            c.add(hp(sr, 190.0, 0.707));
            c.add(hp(sr, 190.0, 0.9));
            c.add(peak(sr, 1100.0, 1.2, 4.0));
            c.add(peak(sr, 5200.0, 2.0, 2.0));
            c.add(peak(sr, 380.0, 1.4, -2.0));
            c.add(lp(sr, 15500.0, 0.707));
        }
        Profile::Earbuds => {
            c.width = 1.0;
            c.add(hp(sr, 70.0, 0.6));
            c.add(peak(sr, 320.0, 1.0, -3.0));
            c.add(peak(sr, 3100.0, 1.6, 5.0));
            c.add(shelf(sr, 8500.0, 2.5, true));
            c.add(lp(sr, 17000.0, 0.707));
        }
        Profile::Car => {
            c.width = 0.8;
            c.add(hp(sr, 32.0, 0.707));
            c.add(shelf(sr, 95.0, 6.0, false));
            c.add(peak(sr, 160.0, 1.3, 2.5));
            c.add(peak(sr, 460.0, 1.0, -4.0));
            c.add(shelf(sr, 6800.0, -4.0, true));
            c.add(lp(sr, 14000.0, 0.707));
        }
        Profile::Club => {
            c.width = 0.25;
            c.add(hp(sr, 30.0, 0.707));
            c.add(hp(sr, 30.0, 0.707));
            c.add(shelf(sr, 72.0, 6.0, false));
            c.add(peak(sr, 300.0, 0.9, -3.0));
            c.add(peak(sr, 2500.0, 1.2, 2.0));
            c.add(shelf(sr, 9500.0, -5.0, true));
        }
        Profile::Mono => c.width = 0.0,
        Profile::Off => {}
    }
    c
}

/// The K-weighting prefilter of the loudness match (high shelf +4 dB at 1681.97 Hz, then a
/// 38.13 Hz high-pass with Q 0.5; the legacy RBJ approximation of BS.1770).
pub fn k_weighting(sample_rate: f64) -> [BiquadCoeffs; 2] {
    [
        shelf(sample_rate, 1681.97, 4.0, true),
        hp(sample_rate, 38.13, 0.5),
    ]
}

/// Transposed direct-form-II state.
#[derive(Clone, Copy, Debug, Default)]
struct State {
    z1: f64,
    z2: f64,
}

impl State {
    #[inline(always)]
    fn run(&mut self, c: &BiquadCoeffs, x: f64) -> f64 {
        let y = c.b0 * x + self.z1;
        self.z1 = c.b1 * x - c.a1 * y + self.z2;
        self.z2 = c.b2 * x - c.a2 * y;
        y
    }
}

/// K-weighted value of one sample through a two-stage state pair.
#[inline(always)]
fn k_run(kw: &[BiquadCoeffs; 2], s: &mut [State], x: f64) -> f64 {
    let y = s[0].run(&kw[0], x);
    s[1].run(&kw[1], y)
}

/// Runs `curve` on one stereo sample (mid/side width, then the chain per channel).
#[inline(always)]
fn run_curve(curve: &Curve, st: &mut [State; MAX_STAGES * 2], l: f64, r: f64) -> (f64, f64) {
    let mid = 0.5 * (l + r);
    let side = 0.5 * (l - r) * f64::from(curve.width);
    let (mut l, mut r) = (mid + side, mid - side);
    for (s, c) in curve.stages().iter().enumerate() {
        l = st[s * 2].run(c, l);
        r = st[s * 2 + 1].run(c, r);
    }
    (l, r)
}

/// Soft ceiling: linear up to 0.9, then `0.9 + 0.1·tanh((|x| − 0.9)/0.1)`.
#[inline]
pub fn soft_ceiling(x: f32) -> f32 {
    let a = x.abs();
    if a <= 0.9 {
        return x;
    }
    let shaped = 0.9 + 0.1 * ((a - 0.9) / 0.1).tanh();
    if x < 0.0 { -shaped } else { shaped }
}

#[derive(Debug, Default)]
struct Shared {
    requested: AtomicU8,
    generation: AtomicU64,
    active_blocks: AtomicU64,
}

/// UI-side handle: selects the profile and reads the evidence counters. Lock-free.
#[derive(Clone, Debug)]
pub struct TranslationCheckControl {
    shared: Arc<Shared>,
}

impl TranslationCheckControl {
    /// Requests `profile`; the audio thread picks it up on its next block (after a running
    /// cross-fade). Returns `true` if the request changed (the generation then advances).
    pub fn set_profile(&self, profile: Profile) -> bool {
        let value = profile as u8;
        let changed = self.shared.requested.swap(value, Ordering::AcqRel) != value;
        if changed {
            self.shared.generation.fetch_add(1, Ordering::AcqRel);
        }
        changed
    }

    /// The requested profile.
    pub fn profile(&self) -> Profile {
        Profile::from_index(i32::from(self.shared.requested.load(Ordering::Acquire)))
    }

    /// `true` when a simulation is requested.
    pub fn is_active(&self) -> bool {
        self.profile() != Profile::Off
    }

    /// Counter that advances on every profile change: the UI compares it with the value it
    /// last drew.
    pub fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }

    /// Blocks processed with the simulation audible (evidence that a path did or did not run
    /// through the monitor; the export path must leave it unchanged).
    pub fn processed_blocks(&self) -> u64 {
        self.shared.active_blocks.load(Ordering::Relaxed)
    }
}

/// The monitor processor (audio thread).
#[derive(Debug)]
pub struct TranslationCheck {
    shared: Arc<Shared>,
    prepared: bool,
    sr: f64,
    calibrated_rate: f64,
    curves: [Curve; Profile::COUNT],
    kw: [BiquadCoeffs; 2],
    states: [[State; MAX_STAGES * 2]; Profile::COUNT],
    k_states: [State; 8],
    current: usize,
    previous: usize,
    fade_left: usize,
    fade_length: usize,
    energy_in: f64,
    energy_out: f64,
    match_gain: f64,
    previous_gain: f64,
    energy_coefficient: f64,
}

impl TranslationCheck {
    /// Creates an unprepared processor (passes audio through until [`prepare`](Self::prepare))
    /// and its control handle.
    pub fn new() -> (Self, TranslationCheckControl) {
        let shared = Arc::new(Shared::default());
        let control = TranslationCheckControl {
            shared: Arc::clone(&shared),
        };
        let this = Self {
            shared,
            prepared: false,
            sr: 48000.0,
            calibrated_rate: 0.0,
            curves: [Curve::default(); Profile::COUNT],
            kw: [BiquadCoeffs::IDENTITY; 2],
            states: [[State::default(); MAX_STAGES * 2]; Profile::COUNT],
            k_states: [State::default(); 8],
            current: 0,
            previous: 0,
            fade_left: 0,
            fade_length: 1440,
            energy_in: 0.0,
            energy_out: 0.0,
            match_gain: 1.0,
            previous_gain: 1.0,
            energy_coefficient: 1.0e-5,
        };
        (this, control)
    }

    /// A new control handle for the same processor.
    pub fn control(&self) -> TranslationCheckControl {
        TranslationCheckControl {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Prepares for `sample_rate` (non-finite or below 8 kHz → 48 kHz). Call while the device is
    /// stopped. Curves and the static match depend on the rate only, so a restart at the same
    /// rate (buffer size change, device switch) skips the calibration. Resets the filter state
    /// and starts from [`Profile::Off`] (the requested profile fades in on the next block).
    pub fn prepare(&mut self, sample_rate: f64) {
        self.prepared = false;
        self.sr = if sample_rate.is_finite() && sample_rate >= 8000.0 {
            sample_rate
        } else {
            48000.0
        };
        if self.calibrated_rate != self.sr {
            for p in Profile::ALL {
                self.curves[p.index()] = build_curve(p, self.sr);
            }
            self.kw = k_weighting(self.sr);
            self.calibrate();
            self.calibrated_rate = self.sr;
        }
        self.states = [[State::default(); MAX_STAGES * 2]; Profile::COUNT];
        self.k_states = [State::default(); 8];
        self.current = 0;
        self.previous = 0;
        self.fade_left = 0;
        self.fade_length = ((self.sr * FADE_SECONDS).round() as usize).max(1);
        self.energy_in = 0.0;
        self.energy_out = 0.0;
        self.match_gain = 1.0;
        self.energy_coefficient = 1.0 - (-1.0 / (self.sr * MATCH_SECONDS)).exp();
        self.prepared = true;
    }

    /// The prepared sample rate.
    pub fn sample_rate(&self) -> f64 {
        self.sr
    }

    /// The curve of `profile` (after [`prepare`](Self::prepare): with its static gain).
    pub fn curve(&self, profile: Profile) -> &Curve {
        &self.curves[profile.index()]
    }

    /// Static loudness-match gain of `profile` in dB.
    pub fn static_gain_db(&self, profile: Profile) -> f32 {
        20.0 * self.curves[profile.index()].static_gain.log10()
    }

    /// The profile currently heard (the target of a running fade).
    pub fn current_profile(&self) -> Profile {
        Profile::ALL[self.current]
    }

    /// Processes the master block in place (audio thread; no allocation, no locks).
    ///
    /// `channels[0]` is left, `channels[1]` right (a mono block is treated as L = R and only
    /// `channels[0]` is written). The simulation is stereo: while it is audible, channels from
    /// index 2 on are cleared. Non-finite input samples count as silence. Does nothing before
    /// [`prepare`](Self::prepare) or while `Off` is heard with no fade running.
    pub fn process(&mut self, channels: &mut [&mut [f32]]) {
        if !self.prepared {
            return;
        }
        let target =
            usize::from(self.shared.requested.load(Ordering::Acquire)).min(Profile::COUNT - 1);
        if target != self.current && self.fade_left == 0 {
            self.previous = self.current;
            self.current = target;
            self.fade_left = self.fade_length;
            self.states[self.current] = [State::default(); MAX_STAGES * 2];
            if self.current != 0 {
                self.match_gain = 1.0; // start from the static calibration
            }
        }
        if self.current == 0 && self.fade_left == 0 {
            return;
        }
        self.shared.active_blocks.fetch_add(1, Ordering::Relaxed);

        let Some((first, rest)) = channels.split_first_mut() else {
            return;
        };
        let frames = rest
            .first()
            .map_or(first.len(), |r| first.len().min(r.len()));
        if frames == 0 {
            return;
        }
        let (right, extra) = match rest.split_first_mut() {
            Some((r, extra)) => (Some(&mut **r), extra),
            None => (None, &mut [][..]),
        };
        self.run(&mut first[..frames], right.map(|r| &mut r[..frames]));
        for ch in extra {
            ch.fill(0.0);
        }
    }

    fn run(&mut self, left: &mut [f32], mut right: Option<&mut [f32]>) {
        let finite = |x: f32| if x.is_finite() { f64::from(x) } else { 0.0 };
        for i in 0..left.len() {
            let in_l = finite(left[i]);
            let in_r = right.as_deref().map_or(in_l, |r| finite(r[i]));
            let (mut out_l, mut out_r) = self.profile_sample(self.current, in_l, in_r);

            // Loudness match on the programme (not while the dry side is silent).
            if self.current != 0 {
                let kw = &self.kw;
                let ks = &mut self.k_states;
                let kl = k_run(kw, &mut ks[0..2], in_l);
                let kr = k_run(kw, &mut ks[2..4], in_r);
                let ol = k_run(kw, &mut ks[4..6], out_l);
                let or = k_run(kw, &mut ks[6..8], out_r);
                let c = self.energy_coefficient;
                self.energy_in += c * ((kl * kl + kr * kr) - self.energy_in);
                self.energy_out += c * ((ol * ol + or * or) - self.energy_out);
                if i & 63 == 0 && self.energy_in > 1.0e-7 && self.energy_out > 1.0e-12 {
                    // ±9 dB
                    let wanted = (self.energy_in / self.energy_out)
                        .sqrt()
                        .clamp(0.354, 2.818);
                    self.match_gain += 0.02 * (wanted - self.match_gain);
                }
                out_l *= self.match_gain;
                out_r *= self.match_gain;
            }

            if self.fade_left > 0 {
                let (mut pl, mut pr) = self.profile_sample(self.previous, in_l, in_r);
                if self.previous != 0 {
                    pl *= self.previous_gain;
                    pr *= self.previous_gain;
                }
                let t = 1.0 - self.fade_left as f64 / self.fade_length as f64;
                out_l = pl + (out_l - pl) * t;
                out_r = pr + (out_r - pr) * t;
                self.fade_left -= 1;
                if self.fade_left == 0 {
                    self.previous_gain = self.match_gain;
                }
            } else {
                self.previous_gain = self.match_gain;
            }

            left[i] = soft_ceiling(out_l as f32);
            if let Some(r) = right.as_deref_mut() {
                r[i] = soft_ceiling(out_r as f32);
            }
        }
    }

    #[inline(always)]
    fn profile_sample(&mut self, p: usize, l: f64, r: f64) -> (f64, f64) {
        let curve = &self.curves[p];
        let (l, r) = run_curve(curve, &mut self.states[p], l, r);
        let g = f64::from(curve.static_gain);
        (l * g, r * g)
    }

    /// Static match: K-weighted energy of partly correlated pink noise, dry vs. simulated
    /// (first sixth skipped while the filters settle; gain clamped to 0.25..=4).
    fn calibrate(&mut self) {
        let n = (self.sr * CALIBRATION_SECONDS).round() as usize;
        let mut random = Lcg48::new(0x5eed_1234);
        let kw = self.kw;
        for p in 0..Profile::COUNT {
            let curve = &mut self.curves[p];
            curve.static_gain = 1.0;
            if p == 0 {
                continue;
            }
            let mut st = [State::default(); MAX_STAGES * 2];
            let mut k = [State::default(); 8];
            let (mut pink_a, mut pink_b, mut pink_c) = ([0.0f64; 3], [0.0f64; 3], [0.0f64; 3]);
            let (mut e_in, mut e_out) = (0.0f64, 0.0f64);
            let pink = |b: &mut [f64; 3], white: f64| {
                b[0] = 0.99765 * b[0] + white * 0.099_046_0;
                b[1] = 0.96300 * b[1] + white * 0.296_516_4;
                b[2] = 0.57000 * b[2] + white * 1.052_691_3;
                (b[0] + b[1] + b[2] + white * 0.1848) * 0.2
            };
            for i in 0..n {
                let common = pink(&mut pink_a, random.next_double() * 2.0 - 1.0);
                let l = 0.6 * common + 0.4 * pink(&mut pink_b, random.next_double() * 2.0 - 1.0);
                let r = 0.6 * common + 0.4 * pink(&mut pink_c, random.next_double() * 2.0 - 1.0);
                let (ol, or) = run_curve(curve, &mut st, l, r);
                if i < n / 6 {
                    continue; // let the filters settle
                }
                let kl = k_run(&kw, &mut k[0..2], l);
                let kr = k_run(&kw, &mut k[2..4], r);
                let kol = k_run(&kw, &mut k[4..6], ol);
                let kor = k_run(&kw, &mut k[6..8], or);
                e_in += kl * kl + kr * kr;
                e_out += kol * kol + kor * kor;
            }
            if e_in > 0.0 && e_out > 0.0 {
                curve.static_gain = (e_in / e_out).sqrt().clamp(0.25, 4.0) as f32;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 48000.0;

    /// K-weighted RMS of `ch[from..from + count]` over both channels (the measure the monitor
    /// matches; legacy probe `kRms`).
    fn k_rms(chans: &[Vec<f32>], from: usize, count: usize) -> f64 {
        let kw = k_weighting(SR);
        let mut sum = 0.0;
        for ch in chans {
            let mut s = [State::default(); 2];
            for (i, &x) in ch[..from + count].iter().enumerate() {
                let y = k_run(&kw, &mut s, f64::from(x));
                if i >= from {
                    sum += y * y;
                }
            }
        }
        (sum / (count * chans.len()).max(1) as f64).sqrt()
    }

    /// The legacy probe's programme: pink-ish noise plus a 50 Hz tone, 4 s stereo.
    fn programme() -> Vec<Vec<f32>> {
        let mut random = Lcg48::new(7);
        let n = 48000 * 4;
        let mut chans = vec![vec![0.0f32; n]; 2];
        for ch in &mut chans {
            let mut s = [0.0f32; 3];
            for (i, x) in ch.iter_mut().enumerate() {
                let w = random.next_float() * 2.0 - 1.0;
                s[0] = 0.997 * s[0] + 0.029_591 * w;
                s[1] = 0.985 * s[1] + 0.032_534 * w;
                s[2] = 0.950 * s[2] + 0.048_056 * w;
                let tone = (i as f32 * 2.0 * core::f32::consts::PI * 50.0 / 48000.0).sin();
                *x = 1.8 * (s[0] + s[1] + s[2]) + 0.25 * tone;
            }
        }
        chans
    }

    fn run_blocks(tc: &mut TranslationCheck, chans: &mut [Vec<f32>], block: usize) {
        let n = chans[0].len();
        let mut at = 0;
        while at < n {
            let end = (at + block).min(n);
            let (l, r) = chans.split_at_mut(1);
            let mut view: [&mut [f32]; 2] = [&mut l[0][at..end], &mut r[0][at..end]];
            tc.process(&mut view);
            at = end;
        }
    }

    #[test]
    fn names_and_indices() {
        assert_eq!(Profile::from_index(1), Profile::Phone);
        assert_eq!(Profile::from_index(99), Profile::Mono);
        assert_eq!(Profile::from_index(-3), Profile::Off);
        assert_eq!(Profile::Club.name(), "Club / PA");
        assert_eq!(Profile::Club.short_name(), "Club");
        assert_eq!(Profile::Phone.short_name(), "Phone");
        assert_eq!(Profile::Car.short_name(), "Car");
        for (i, p) in Profile::ALL.iter().enumerate() {
            assert_eq!(p.index(), i);
        }
        assert_eq!(build_curve(Profile::Phone, SR).stages().len(), 6);
        assert_eq!(build_curve(Profile::Earbuds, SR).stages().len(), 5);
        assert!(build_curve(Profile::Mono, SR).stages().is_empty());
    }

    #[test]
    fn off_and_unprepared_pass_through() {
        let (mut tc, control) = TranslationCheck::new();
        let mut chans = programme();
        let dry = chans.clone();
        control.set_profile(Profile::Phone);
        run_blocks(&mut tc, &mut chans, 512); // not prepared
        assert_eq!(chans, dry);
        tc.prepare(SR);
        control.set_profile(Profile::Off);
        run_blocks(&mut tc, &mut chans, 512);
        assert_eq!(chans, dry);
        assert_eq!(control.processed_blocks(), 0);
    }

    /// Legacy probe: every profile is finite, K-weighted loudness matched within 4.5 dB, and the
    /// phone removes 50 Hz.
    #[test]
    fn profiles_are_finite_matched_and_phone_loses_lows() {
        let (mut tc, control) = TranslationCheck::new();
        tc.prepare(SR);
        let source = programme();
        let in_rms = k_rms(&source, 48000 * 3, 48000);
        for p in &Profile::ALL[1..] {
            control.set_profile(*p);
            let mut out = source.clone();
            run_blocks(&mut tc, &mut out, 512);
            assert!(out.iter().flatten().all(|x| x.is_finite()), "{p:?}");
            let db = 20.0 * (k_rms(&out, 48000 * 3, 48000) / in_rms.max(1e-9)).log10();
            assert!(db.abs() < 4.5, "{p:?} {db:.2} dB");
            if *p == Profile::Phone {
                let (mut dot, mut reference) = (0.0f64, 0.0f64);
                for i in 48000 * 3..48000 * 4 {
                    let s = (i as f64 * 2.0 * core::f64::consts::PI * 50.0 / 48000.0).sin();
                    dot += f64::from(out[0][i]) * s;
                    reference += f64::from(source[0][i]) * s;
                }
                let low = dot.abs() / reference.abs().max(1e-9);
                assert!(low < 0.1, "phone 50 Hz ratio {low}");
            }
        }
        assert!(control.processed_blocks() > 0);
        assert_eq!(tc.current_profile(), Profile::Mono);
    }

    /// Legacy probe: a 1 kHz tone with the profile changed every 64 samples never jumps.
    #[test]
    fn fast_switching_does_not_click() {
        let (mut tc, control) = TranslationCheck::new();
        tc.prepare(SR);
        let mut profile = 1;
        let (mut max_step, mut last) = (0.0f64, 0.0f64);
        let mut l = [0.0f32; 64];
        let mut r = [0.0f32; 64];
        for at in (0..48000).step_by(64) {
            for i in 0..64 {
                let v =
                    0.3 * ((at + i) as f32 * 2.0 * core::f32::consts::PI * 1000.0 / 48000.0).sin();
                l[i] = v;
                r[i] = v;
            }
            control.set_profile(Profile::ALL[profile]);
            profile = profile % (Profile::COUNT - 1) + 1;
            tc.process(&mut [&mut l[..], &mut r[..]]);
            for (i, &y) in l.iter().enumerate() {
                if at + i > 0 {
                    max_step = max_step.max((f64::from(y) - last).abs());
                }
                last = f64::from(y);
            }
        }
        assert!(max_step < 0.3, "largest step {max_step}");
    }

    #[test]
    fn same_rate_restart_keeps_the_calibration() {
        let (mut tc, _control) = TranslationCheck::new();
        tc.prepare(44100.0);
        let gains: Vec<f32> = Profile::ALL
            .iter()
            .map(|p| tc.curve(*p).static_gain)
            .collect();
        assert_eq!(tc.calibrated_rate, 44100.0);
        assert_eq!(gains[0], 1.0);
        assert!(
            gains[1..]
                .iter()
                .all(|g| (0.25..=4.0).contains(g) && *g != 1.0)
        );
        // Mono only folds the side away: close to unity on partly correlated noise.
        assert!(tc.static_gain_db(Profile::Mono).abs() < 3.0);
        // Marker: a recalibration would overwrite it.
        tc.curves[1].static_gain = 9.0;
        tc.prepare(44100.0);
        assert_eq!(
            tc.curve(Profile::Phone).static_gain,
            9.0,
            "no recalibration at same rate"
        );
        tc.prepare(f64::NAN); // falls back to 48 kHz: a new rate recalibrates
        assert_eq!(tc.sample_rate(), 48000.0);
        assert_ne!(tc.curve(Profile::Phone).static_gain, 9.0);
        // Deterministic: the same rate calibrated afresh gives the same gains.
        let (mut other, _c) = TranslationCheck::new();
        other.prepare(44100.0);
        let again: Vec<f32> = Profile::ALL
            .iter()
            .map(|p| other.curve(*p).static_gain)
            .collect();
        assert_eq!(gains, again);
    }

    #[test]
    fn mono_block_and_extra_channels() {
        let (mut tc, control) = TranslationCheck::new();
        tc.prepare(SR);
        control.set_profile(Profile::Mono);
        let mut m = vec![0.25f32; 4096];
        tc.process(&mut [&mut m[..]]);
        assert!(m.iter().all(|x| x.is_finite()));
        let mut l = vec![0.5f32; 256];
        let mut r = vec![-0.5f32; 256];
        let mut c = vec![0.7f32; 256];
        tc.process(&mut [&mut l[..], &mut r[..], &mut c[..]]);
        assert!(c.iter().all(|x| *x == 0.0));
        // Anti-phase L/R summed to mono cancels once the fade is over.
        assert!(l[200..].iter().all(|x| x.abs() < 1e-6));
    }

    #[test]
    fn soft_ceiling_shape_and_control_generation() {
        assert_eq!(soft_ceiling(0.5), 0.5);
        assert_eq!(soft_ceiling(-0.9), -0.9);
        assert!(soft_ceiling(3.0) <= 1.0 && soft_ceiling(3.0) > 0.99);
        assert!(soft_ceiling(0.95) < 0.95 && soft_ceiling(0.95) > 0.9);
        assert_eq!(soft_ceiling(-3.0), -soft_ceiling(3.0));
        let (_tc, control) = TranslationCheck::new();
        let g = control.generation();
        assert!(control.set_profile(Profile::Car));
        assert!(!control.set_profile(Profile::Car));
        assert_eq!(control.generation(), g + 1);
        assert!(control.is_active());
        assert_eq!(control.profile(), Profile::Car);
    }
}
