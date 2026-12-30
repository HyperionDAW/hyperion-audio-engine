//! Master bus stage: a stereo-linked glue compressor, a mid/side width control and
//! a true-peak ceiling limiter with lookahead.
//!
//! Own design from textbook behaviour:
//! - Glue: feed-forward compressor on the larger of the two channel peaks, gain computed in dB
//!   with a quadratic soft knee, smoothed in dB with separate attack and release. Automatic
//!   release is a dual-envelope scheme: a fast envelope that recovers quickly after short
//!   peaks and a slow one that only builds under sustained reduction and then holds the
//!   release back; the deeper of the two applies.
//! - Width: `M = (L + R) / 2`, `S = (L - R) / 2`, `S *= amount`.
//! - Limiter: the audio is delayed by the lookahead; the needed gain (ceiling over the
//!   oversampled true peak of both channels) is held at its minimum over a window, released
//!   exponentially, and averaged over the same window. Because every value in the averaging
//!   window at a peak is at or below that peak's needed gain, the averaged gain never lets the
//!   peak through, and the gain moves without steps.
//!
//! Construction and [`BusStage::prepare`] allocate; processing does not (real-time
//! safe: no allocation, lock, system call or panic path).

use crate::meter::TruePeakDetector;
use crate::smooth::LinearRamp;

/// Lookahead of the limiter in seconds (reported as latency).
pub const LIMITER_LOOKAHEAD_SECONDS: f64 = 0.0015;

/// Glide time of the continuous parameters (makeup, mix, width, ceiling).
const GLIDE_SECONDS: f64 = 0.02;

/// Width of the glue compressor's soft knee in dB (fixed; the stage has no knee control).
const GLUE_KNEE_DB: f32 = 6.0;

/// Attack of the slow envelope of the automatic release: it only builds under reduction that
/// lasts longer than this.
const AUTO_SLOW_ATTACK_SECONDS: f32 = 0.3;

/// Release of the fast and slow envelopes of the automatic release, as factors of the set
/// release time.
const AUTO_FAST_RELEASE: f32 = 0.25;
const AUTO_SLOW_RELEASE: f32 = 4.0;

/// Glue compressor settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlueSettings {
    /// Switched on.
    pub on: bool,
    /// Threshold in dBFS.
    pub threshold_db: f32,
    /// Ratio (1 or more).
    pub ratio: f32,
    /// Attack in milliseconds.
    pub attack_ms: f32,
    /// Release in milliseconds (the centre of the automatic release when that is on).
    pub release_ms: f32,
    /// Programme-dependent release.
    pub auto_release: bool,
    /// Makeup gain in dB.
    pub makeup_db: f32,
    /// Dry/wet mix, 0 to 1.
    pub mix: f32,
}

impl Default for GlueSettings {
    /// Off; automatic release on for when it is switched on.
    fn default() -> Self {
        Self {
            on: false,
            threshold_db: -10.0,
            ratio: 2.0,
            attack_ms: 10.0,
            release_ms: 200.0,
            auto_release: true,
            makeup_db: 0.0,
            mix: 1.0,
        }
    }
}

/// Width settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WidthSettings {
    /// Switched on.
    pub on: bool,
    /// Side gain: 0 mono, 1 unchanged, 2 double side.
    pub amount: f32,
}

impl Default for WidthSettings {
    fn default() -> Self {
        Self {
            on: false,
            amount: 1.0,
        }
    }
}

/// Limiter settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LimiterSettings {
    /// Switched on.
    pub on: bool,
    /// Ceiling in dBTP.
    pub ceiling_dbtp: f32,
    /// Release in milliseconds.
    pub release_ms: f32,
}

impl Default for LimiterSettings {
    fn default() -> Self {
        Self {
            on: false,
            ceiling_dbtp: -1.0,
            release_ms: 100.0,
        }
    }
}

/// All settings of the stage.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct BusStageSettings {
    /// Glue compressor.
    pub glue: GlueSettings,
    /// Width.
    pub width: WidthSettings,
    /// Limiter.
    pub limiter: LimiterSettings,
}

fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

fn coefficient(seconds: f32, sample_rate: f32) -> f32 {
    if seconds <= 0.0 {
        0.0
    } else {
        (-1.0 / (seconds * sample_rate)).exp()
    }
}

/// The glue compressor's state.
#[derive(Debug, Clone)]
struct Glue {
    attack: f32,
    release: f32,
    fast_release: f32,
    slow_attack: f32,
    slow_release: f32,
    /// Smoothed reduction in dB (positive), fast envelope.
    fast: f32,
    /// Slow envelope of the automatic release.
    slow: f32,
    makeup: LinearRamp,
    mix: LinearRamp,
    /// Deepest reduction since the last read, dB.
    deepest: f32,
}

impl Glue {
    fn new() -> Self {
        Self {
            attack: 0.0,
            release: 0.0,
            fast_release: 0.0,
            slow_attack: 0.0,
            slow_release: 0.0,
            fast: 0.0,
            slow: 0.0,
            makeup: LinearRamp::at(1.0),
            mix: LinearRamp::at(1.0),
            deepest: 0.0,
        }
    }

    fn configure(&mut self, s: &GlueSettings, sample_rate: f32) {
        let attack = s.attack_ms.max(0.0) * 0.001;
        let release = s.release_ms.max(1.0) * 0.001;
        self.attack = coefficient(attack, sample_rate);
        self.release = coefficient(release, sample_rate);
        self.fast_release = coefficient(release * AUTO_FAST_RELEASE, sample_rate);
        self.slow_attack = coefficient(AUTO_SLOW_ATTACK_SECONDS, sample_rate);
        self.slow_release = coefficient(release * AUTO_SLOW_RELEASE, sample_rate);
    }

    /// Static reduction in dB (positive) for a level in dB.
    fn reduction_db(s: &GlueSettings, level_db: f32) -> f32 {
        let slope = 1.0 - 1.0 / s.ratio.max(1.0);
        let over = level_db - s.threshold_db;
        let half = GLUE_KNEE_DB * 0.5;
        if over <= -half {
            0.0
        } else if over >= half {
            slope * over
        } else {
            let x = over + half;
            slope * x * x / (2.0 * GLUE_KNEE_DB)
        }
    }

    fn follow(current: f32, target: f32, attack: f32, release: f32) -> f32 {
        let c = if target > current { attack } else { release };
        target + (current - target) * c
    }

    fn process(&mut self, s: &GlueSettings, left: &mut [f32], right: &mut [f32]) {
        for (l, r) in left.iter_mut().zip(right.iter_mut()) {
            let peak = l.abs().max(r.abs());
            // An infinite peak would make the followers NaN for good.
            let target = if peak > 1.0e-9 && peak.is_finite() {
                Self::reduction_db(s, 20.0 * peak.log10())
            } else {
                0.0
            };
            let reduction = if s.auto_release {
                self.fast = Self::follow(self.fast, target, self.attack, self.fast_release);
                self.slow = Self::follow(self.slow, target, self.slow_attack, self.slow_release);
                self.fast.max(self.slow)
            } else {
                self.fast = Self::follow(self.fast, target, self.attack, self.release);
                self.fast
            };
            self.deepest = self.deepest.max(reduction);
            let wet = db_to_gain(-reduction) * self.makeup.tick();
            let mix = self.mix.tick();
            let gain = 1.0 - mix + mix * wet;
            *l *= gain;
            *r *= gain;
        }
    }

    fn reset(&mut self) {
        self.fast = 0.0;
        self.slow = 0.0;
    }
}

/// The limiter's state. Buffers are sized in [`BusStage::prepare`].
#[derive(Debug, Clone)]
struct Limiter {
    detectors: [TruePeakDetector; 2],
    /// Audio delay line per channel, `delay` samples.
    audio: [Vec<f32>; 2],
    /// Needed gains of the last `window + 1` samples (for the minimum: a true peak lies
    /// between two samples, and both must be covered).
    needed: Vec<f32>,
    need_at: usize,
    /// Released gains of the last `window` samples (for the average).
    released: Vec<f32>,
    /// Sum of `released`.
    sum: f64,
    window: usize,
    delay: usize,
    write: usize,
    gate: usize,
    release: f32,
    env: f32,
    ceiling: LinearRamp,
    deepest: f32,
}

impl Limiter {
    fn new(sample_rate: f64) -> Self {
        let lookahead = (LIMITER_LOOKAHEAD_SECONDS * sample_rate).round() as usize;
        let detector_latency = TruePeakDetector::LATENCY;
        let delay = lookahead.max(detector_latency + 1);
        // The averaging window ends where the delayed sample leaves (see module docs).
        let window = delay - detector_latency + 1;
        Self {
            detectors: [
                TruePeakDetector::new(sample_rate),
                TruePeakDetector::new(sample_rate),
            ],
            audio: [vec![0.0; delay], vec![0.0; delay]],
            needed: vec![1.0; window + 1],
            need_at: 0,
            released: vec![1.0; window],
            sum: window as f64,
            window,
            delay,
            write: 0,
            gate: 0,
            release: 0.0,
            env: 1.0,
            ceiling: LinearRamp::at(db_to_gain(LimiterSettings::default().ceiling_dbtp)),
            deepest: 1.0,
        }
    }

    fn configure(&mut self, s: &LimiterSettings, sample_rate: f32) {
        self.release = coefficient(s.release_ms.max(1.0) * 0.001, sample_rate);
    }

    fn reset(&mut self) {
        for d in &mut self.detectors {
            d.reset();
        }
        for a in &mut self.audio {
            a.fill(0.0);
        }
        self.needed.fill(1.0);
        self.need_at = 0;
        self.released.fill(1.0);
        self.sum = self.window as f64;
        self.write = 0;
        self.gate = 0;
        self.env = 1.0;
    }

    fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        for (l, r) in left.iter_mut().zip(right.iter_mut()) {
            // A non-finite sample counts as silence: an infinite peak would need a gain of 0
            // and turn the delayed sample into NaN.
            for s in [&mut *l, &mut *r] {
                if !s.is_finite() {
                    *s = 0.0;
                }
            }
            let ceiling = self.ceiling.tick();
            let peak = self.detectors[0].push(*l).max(self.detectors[1].push(*r));
            let need = if peak > ceiling { ceiling / peak } else { 1.0 };
            self.needed[self.need_at] = need;
            self.need_at = if self.need_at + 1 == self.needed.len() {
                0
            } else {
                self.need_at + 1
            };
            let held = self.needed.iter().fold(1.0f32, |m, &g| m.min(g));
            self.env = if held < self.env {
                held
            } else {
                held + (self.env - held) * self.release
            };
            self.sum += f64::from(self.env) - f64::from(self.released[self.gate]);
            self.released[self.gate] = self.env;
            self.gate = if self.gate + 1 == self.window {
                // Re-sum once per window so rounding never drifts.
                self.sum = self.released.iter().map(|&g| f64::from(g)).sum();
                0
            } else {
                self.gate + 1
            };
            let gain = (self.sum / self.window as f64) as f32;
            self.deepest = self.deepest.min(gain);
            let out_l = self.audio[0][self.write];
            let out_r = self.audio[1][self.write];
            self.audio[0][self.write] = *l;
            self.audio[1][self.write] = *r;
            self.write = if self.write + 1 == self.delay {
                0
            } else {
                self.write + 1
            };
            *l = out_l * gain;
            *r = out_r * gain;
        }
    }
}

/// The master bus stage: glue → width → (master fader, outside) → limiter.
#[derive(Debug, Clone)]
pub struct BusStage {
    settings: BusStageSettings,
    sample_rate: f32,
    glue: Glue,
    width: LinearRamp,
    limiter: Limiter,
}

impl BusStage {
    /// A stage for `sample_rate` with `settings`. Allocates.
    #[must_use]
    pub fn new(sample_rate: f64, settings: BusStageSettings) -> Self {
        let mut stage = Self {
            settings,
            sample_rate: sample_rate as f32,
            glue: Glue::new(),
            width: LinearRamp::at(1.0),
            limiter: Limiter::new(sample_rate),
        };
        stage.prepare(sample_rate);
        stage
    }

    /// Sizes the buffers for `sample_rate` and clears the state. Allocates.
    pub fn prepare(&mut self, sample_rate: f64) {
        self.sample_rate = sample_rate as f32;
        self.limiter = Limiter::new(sample_rate);
        for ramp in [
            &mut self.glue.makeup,
            &mut self.glue.mix,
            &mut self.width,
            &mut self.limiter.ceiling,
        ] {
            ramp.set_duration(sample_rate, GLIDE_SECONDS);
        }
        self.apply(self.settings, true);
        self.glue.reset();
    }

    /// Latency the limiter adds, in samples (0 while it is off).
    #[must_use]
    pub fn latency(&self) -> usize {
        if self.settings.limiter.on {
            self.limiter.delay
        } else {
            0
        }
    }

    /// The current settings.
    #[must_use]
    pub fn settings(&self) -> BusStageSettings {
        self.settings
    }

    /// New settings; continuous values glide. Switching the limiter on or off changes the
    /// latency, which needs a new plan; the stage only clears its delay line then.
    /// Real-time safe.
    pub fn set(&mut self, settings: BusStageSettings) {
        self.apply(settings, false);
    }

    fn apply(&mut self, settings: BusStageSettings, jump: bool) {
        let limiter_switched = settings.limiter.on != self.settings.limiter.on;
        self.settings = settings;
        self.glue.configure(&settings.glue, self.sample_rate);
        self.limiter.configure(&settings.limiter, self.sample_rate);
        let goals = [
            (&mut self.glue.makeup, db_to_gain(settings.glue.makeup_db)),
            (&mut self.glue.mix, settings.glue.mix.clamp(0.0, 1.0)),
            // Switched off, the width glides back to unchanged.
            (
                &mut self.width,
                if settings.width.on {
                    settings.width.amount.clamp(0.0, 2.0)
                } else {
                    1.0
                },
            ),
            (
                &mut self.limiter.ceiling,
                db_to_gain(settings.limiter.ceiling_dbtp.min(0.0)),
            ),
        ];
        for (ramp, goal) in goals {
            if jump {
                ramp.jump(goal);
            } else {
                ramp.glide(goal);
            }
        }
        if limiter_switched {
            self.limiter.reset();
        }
        if !settings.glue.on {
            self.glue.reset();
        }
    }

    /// Glue and width, in place, before the master fader. Real-time safe.
    pub fn process_pre_fader(&mut self, left: &mut [f32], right: &mut [f32]) {
        if self.settings.glue.on {
            self.glue.process(&self.settings.glue, left, right);
        }
        if self.settings.width.on || self.width.is_moving() {
            for (l, r) in left.iter_mut().zip(right.iter_mut()) {
                let amount = self.width.tick();
                let mid = 0.5 * (*l + *r);
                let side = 0.5 * (*l - *r) * amount;
                *l = mid + side;
                *r = mid - side;
            }
        }
    }

    /// The limiter, in place, after the master fader. Real-time safe.
    pub fn process_post_fader(&mut self, left: &mut [f32], right: &mut [f32]) {
        if self.settings.limiter.on {
            self.limiter.process(left, right);
        }
    }

    /// Deepest glue reduction (dB, positive) and limiter reduction (dB, positive) since the
    /// last call; resets both. Real-time safe.
    pub fn take_reduction_db(&mut self) -> (f32, f32) {
        let glue = core::mem::take(&mut self.glue.deepest);
        let limiter = -20.0 * self.limiter.deepest.max(1.0e-9).log10();
        self.limiter.deepest = 1.0;
        (glue, limiter.max(0.0))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use super::*;

    const SR: f64 = 48_000.0;

    fn sine(freq: f64, amp: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| amp * (core::f64::consts::TAU * freq * i as f64 / SR).sin() as f32)
            .collect()
    }

    fn true_peak_db(left: &[f32], right: &[f32]) -> f32 {
        let mut d = [TruePeakDetector::new(SR), TruePeakDetector::new(SR)];
        let mut peak = 0.0f32;
        for (&l, &r) in left.iter().zip(right) {
            peak = peak.max(d[0].push(l)).max(d[1].push(r));
        }
        20.0 * peak.log10()
    }

    #[test]
    fn an_off_stage_is_bit_transparent_and_has_no_latency() {
        let mut stage = BusStage::new(SR, BusStageSettings::default());
        assert_eq!(stage.latency(), 0);
        let x = sine(997.0, 0.9, 4800);
        let (mut l, mut r) = (x.clone(), x.clone());
        stage.process_pre_fader(&mut l, &mut r);
        stage.process_post_fader(&mut l, &mut r);
        assert_eq!(l, x);
        assert_eq!(r, x);
    }

    #[test]
    fn the_limiter_holds_its_true_peak_ceiling_and_reports_its_lookahead() {
        let mut settings = BusStageSettings::default();
        settings.limiter.on = true;
        settings.limiter.ceiling_dbtp = -1.0;
        let mut stage = BusStage::new(SR, settings);
        assert_eq!(stage.latency(), 72);
        // A loud tone with sudden bursts and an inter-sample peak near Nyquist / 4.
        let mut l = sine(11_025.0, 1.4, 48_000);
        let mut r = sine(440.0, 0.3, 48_000);
        for (i, v) in r.iter_mut().enumerate() {
            if (i / 4000) % 2 == 1 {
                *v *= 4.0;
            }
        }
        stage.process_post_fader(&mut l, &mut r);
        let peak = true_peak_db(&l, &r);
        assert!(peak <= -1.0 + 0.1, "true peak {peak} dBTP over the ceiling");
        let (_, gr) = stage.take_reduction_db();
        assert!(gr > 2.0, "it limited: {gr}");
    }

    #[test]
    fn a_non_finite_input_sample_counts_as_silence_in_the_limiter() {
        let mut settings = BusStageSettings::default();
        settings.limiter.on = true;
        let mut stage = BusStage::new(SR, settings);
        let mut l = sine(1000.0, 0.5, 4800);
        let mut r = l.clone();
        l[100] = f32::INFINITY;
        r[200] = f32::NEG_INFINITY;
        l[300] = f32::NAN;
        stage.process_post_fader(&mut l, &mut r);
        assert!(
            l.iter().chain(&r).all(|s| s.is_finite() && s.abs() <= 1.0),
            "the output stays finite and under the ceiling"
        );
    }

    /// Cost of the limiter (its per-sample minimum over the lookahead window grows with the
    /// rate). Run with `--release -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing, not a check"]
    fn measure_limiter_cost_per_rate() {
        for rate in [48_000.0, 96_000.0, 192_000.0] {
            let mut settings = BusStageSettings::default();
            settings.limiter.on = true;
            let mut stage = BusStage::new(rate, settings);
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "one second of frames"
            )]
            let frames = rate as usize;
            let x = sine(440.0, 1.2, frames);
            let mut best = f64::MAX;
            for _ in 0..5 {
                let (mut l, mut r) = (x.clone(), x.clone());
                let start = std::time::Instant::now();
                for (cl, cr) in l.chunks_mut(256).zip(r.chunks_mut(256)) {
                    stage.process_post_fader(cl, cr);
                }
                best = best.min(start.elapsed().as_secs_f64());
            }
            #[allow(clippy::print_stdout, reason = "the measurement is the output")]
            {
                println!(
                    "{rate} Hz: lookahead {} frames, {:.1} ns/frame, {:.2} % of real time",
                    stage.latency(),
                    best * 1e9 / frames as f64,
                    best * 100.0
                );
            }
        }
    }

    #[test]
    fn the_limiter_delays_quiet_audio_by_its_latency_unchanged() {
        let mut settings = BusStageSettings::default();
        settings.limiter.on = true;
        let mut stage = BusStage::new(SR, settings);
        let delay = stage.latency();
        let x = sine(1000.0, 0.25, 2000);
        let (mut l, mut r) = (x.clone(), x.clone());
        stage.process_post_fader(&mut l, &mut r);
        for i in delay..2000 {
            assert!((l[i] - x[i - delay]).abs() < 1e-6, "{i}");
        }
    }

    #[test]
    fn the_glue_compresses_above_its_threshold_by_its_ratio() {
        let mut settings = BusStageSettings::default();
        settings.glue.on = true;
        settings.glue.auto_release = false;
        settings.glue.threshold_db = -20.0;
        settings.glue.ratio = 4.0;
        let mut stage = BusStage::new(SR, settings);
        // A square wave at -8 dBFS: 12 dB over, 9 dB of reduction once settled.
        let amp = db_to_gain(-8.0);
        let mut l: Vec<f32> = (0..48_000)
            .map(|i| if (i / 24) % 2 == 0 { amp } else { -amp })
            .collect();
        let mut r = l.clone();
        stage.process_pre_fader(&mut l, &mut r);
        let out = 20.0 * l[47_000].abs().log10();
        assert!((out - (-17.0)).abs() < 0.3, "{out}");
        // Half mix: the dry signal comes back in.
        settings.glue.mix = 0.5;
        let mut stage = BusStage::new(SR, settings);
        let mut l2: Vec<f32> = (0..48_000)
            .map(|i| if (i / 24) % 2 == 0 { amp } else { -amp })
            .collect();
        let mut r2 = l2.clone();
        stage.process_pre_fader(&mut l2, &mut r2);
        let want = 0.5 * amp + 0.5 * db_to_gain(-17.0);
        assert!((l2[47_000].abs() - want).abs() < 0.01, "{}", l2[47_000]);
    }

    #[test]
    fn the_auto_release_recovers_fast_after_a_short_peak_and_slow_after_a_long_one() {
        let mut settings = BusStageSettings::default();
        settings.glue.on = true;
        settings.glue.threshold_db = -20.0;
        settings.glue.ratio = 4.0;
        settings.glue.attack_ms = 1.0;
        let recovery = |burst: usize| {
            let mut stage = BusStage::new(SR, settings);
            let n = burst + 24_000;
            let mut l: Vec<f32> = (0..n).map(|i| if i < burst { 0.8 } else { 0.01 }).collect();
            let mut r = l.clone();
            stage.process_pre_fader(&mut l, &mut r);
            // Gain 50 ms after the burst, relative to the unity gain of a quiet signal.
            l[burst + 2400] / 0.01
        };
        let short = recovery(480);
        let long = recovery(48_000);
        assert!(short > long + 0.1, "short {short} long {long}");
    }

    #[test]
    fn width_zero_is_mono_and_two_doubles_the_side() {
        let mut settings = BusStageSettings::default();
        settings.width.on = true;
        settings.width.amount = 0.0;
        let mut stage = BusStage::new(SR, settings);
        let (mut l, mut r) = (vec![1.0f32; 8], vec![0.0f32; 8]);
        stage.process_pre_fader(&mut l, &mut r);
        assert!(
            l.iter()
                .zip(&r)
                .all(|(a, b)| (a - 0.5).abs() < 1e-6 && (b - 0.5).abs() < 1e-6)
        );
        settings.width.amount = 2.0;
        let mut stage = BusStage::new(SR, settings);
        let (mut l, mut r) = (vec![1.0f32; 8], vec![0.0f32; 8]);
        stage.process_pre_fader(&mut l, &mut r);
        assert!((l[7] - 1.5).abs() < 1e-6 && (r[7] + 0.5).abs() < 1e-6);
    }

    #[test]
    fn one_infinite_sample_does_not_silence_the_glue_for_good() {
        for auto_release in [true, false] {
            for bad in [f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
                let mut settings = BusStageSettings::default();
                settings.glue.on = true;
                settings.glue.auto_release = auto_release;
                let mut stage = BusStage::new(SR, settings);
                let (mut l, mut r) = (vec![0.01f32; 48_000], vec![0.01f32; 48_000]);
                l[100] = bad;
                stage.process_pre_fader(&mut l, &mut r);
                assert!((l[47_999] - 0.01).abs() < 1e-5, "{bad}: {}", l[47_999]);
                assert!((r[47_999] - 0.01).abs() < 1e-5, "{bad}: {}", r[47_999]);
            }
        }
    }
}
