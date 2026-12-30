//! Topology-preserving-transform (TPT) filters (V. Zavalishin, "The Art of VA Filter Design"): the
//! HyperShine `Svf`, the Linkwitz-Riley 4th-order crossover and the legacy DC blockers / one-pole
//! sections.
//!
//! All of these are single-channel; instantiate one per channel.

use crate::num::{Float, flush_tiny};
use core::f64::consts::{PI, SQRT_2};

/// One trapezoidal integrator in zero-delay-feedback form (V. Zavalishin, *The Art of VA Filter
/// Design*, ch. 3): with the prewarped gain `g`, `out = input * g + state` and
/// `state' = input * g + out`.
#[derive(Clone, Copy, Debug)]
struct Integrator<F: Float> {
    state: F,
}

impl<F: Float> Integrator<F> {
    const ZERO: Self = Self { state: F::ZERO };

    #[inline(always)]
    fn tick(&mut self, input: F, g: F) -> F {
        let out = input * g + self.state;
        self.state = input * g + out;
        out
    }
}

// ---------------------------------------------------------------------------------------
// HyperShine SVF
// ---------------------------------------------------------------------------------------

/// The `f32` TPT SVF used by HyperShine (stable under modulation). Exposes all three taps after
/// each [`tick`](Self::tick).
#[derive(Clone, Copy, Debug)]
pub struct Svf {
    a1: f32,
    a2: f32,
    a3: f32,
    /// Damping `k = 1 / Q`.
    pub k: f32,
    ic1: f32,
    ic2: f32,
    /// Low-pass output of the last tick.
    pub lp: f32,
    /// Band-pass output of the last tick.
    pub bp: f32,
    /// High-pass output of the last tick.
    pub hp: f32,
}

impl Default for Svf {
    #[allow(clippy::approx_constant)] // legacy default `1.4142f`, kept bit-exact
    fn default() -> Self {
        Self {
            a1: 0.0,
            a2: 0.0,
            a3: 0.0,
            k: 1.4142,
            ic1: 0.0,
            ic2: 0.0,
            lp: 0.0,
            bp: 0.0,
            hp: 0.0,
        }
    }
}

impl Svf {
    /// Sets cutoff (clamped to `10 ..= 0.45 * rate`) and `Q` (floored at 0.05).
    pub fn set(&mut self, hz: f32, q: f32, rate: f64) {
        let f = f64::from(hz).clamp(10.0, rate * 0.45);
        let g = (PI * f / rate).tan() as f32;
        self.k = 1.0 / q.max(0.05);
        self.a1 = 1.0 / (1.0 + g * (g + self.k));
        self.a2 = g * self.a1;
        self.a3 = g * self.a2;
    }

    /// Clears state and outputs.
    pub fn clear(&mut self) {
        self.ic1 = 0.0;
        self.ic2 = 0.0;
        self.lp = 0.0;
        self.bp = 0.0;
        self.hp = 0.0;
    }

    /// Runs one sample; results land in `lp`, `bp`, `hp`.
    #[inline(always)]
    pub fn tick(&mut self, v0: f32) {
        let v3 = v0 - self.ic2;
        let v1 = self.a1 * self.ic1 + self.a2 * v3;
        let v2 = self.ic2 + self.a2 * self.ic1 + self.a3 * v3;
        self.ic1 = 2.0 * v1 - self.ic1;
        self.ic2 = 2.0 * v2 - self.ic2;
        self.lp = v2;
        self.bp = v1;
        self.hp = v0 - self.k * v1 - v2;
    }

    /// Band-pass normalised to unity gain at the centre frequency.
    pub fn band_unity(&self) -> f32 {
        self.k * self.bp
    }
}

// ---------------------------------------------------------------------------------------
// Band splitter (4th-order crossover)
// ---------------------------------------------------------------------------------------

/// Which output [`BandSplitter::process`] returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitTap {
    /// The two bands added back together: flat in level, with the splitter's phase. Put it
    /// on a path that skips the split so both paths line up in phase.
    Recombined,
    /// The band above the split point, falling at 24 dB/oct below it.
    High,
    /// The band below the split point, falling at 24 dB/oct above it.
    Low,
}

/// The three taps of one 2nd-order section for one sample.
#[derive(Clone, Copy, Debug)]
struct Taps<F: Float> {
    low: F,
    band: F,
    high: F,
}

/// State of one 2nd-order state-variable section: two [`Integrator`]s closed in a feedback loop
/// (Zavalishin, ch. 4: damping `R`, high-pass solved from the loop as
/// `hp = (x - (g + R) s1 - s2) / (1 + R g + g^2)`); the coefficients are passed in.
#[derive(Clone, Copy, Debug)]
struct Section<F: Float> {
    first: Integrator<F>,
    second: Integrator<F>,
}

impl<F: Float> Section<F> {
    const ZERO: Self = Self {
        first: Integrator::ZERO,
        second: Integrator::ZERO,
    };

    #[inline(always)]
    fn tick(&mut self, g: F, loop_weight: F, norm: F, x: F) -> Taps<F> {
        let high = norm * (x - loop_weight * self.first.state - self.second.state);
        let band = self.first.tick(high, g);
        let low = self.second.tick(band, g);
        Taps { low, band, high }
    }

    fn snap(&mut self) {
        self.first.state = flush_tiny(self.first.state);
        self.second.state = flush_tiny(self.second.state);
    }
}

/// Splits a signal into two bands at one frequency, 24 dB/oct on each side, such that the
/// bands add back to a flat (all-pass) response.
///
/// Each band is two equal Butterworth sections in a row (`Q = 1/sqrt(2)`, damping
/// `sqrt(2)`), the squared-Butterworth crossover described by S. Linkwitz, "Active crossover
/// networks for non-coincident drivers", JAES 24(1), 1976, and S. Linkwitz and R. Riley,
/// "Passive crossover networks for noncoincident drivers", JAES 26(3), 1978. The sections are
/// trapezoidal state-variable loops (Zavalishin, *The Art of VA Filter Design*, ch. 4). The
/// sum of the bands equals `low - sqrt(2) band + high` of the first section, an all-pass.
///
/// # Formulation
/// * The loop of a section solves `x = high + R·band + low` exactly (the high-pass is taken
///   from that equation), so the all-pass `low − R·band + high` is computed as
///   `x − 2R·band`: one multiply-add on the input instead of re-adding three taps, and the
///   input itself carries the full-precision part of the result.
/// * [`process_split`](Self::process_split) returns `high = all-pass − low`, so the two
///   bands add back to the all-pass up to one rounding.
/// * The coefficients `g`, `R + g` and `1/(1 + R·g + g²)` are all formed in `f64` from the
///   split frequency and narrowed once, so the `f32` and `f64` splitters share one design.
///
/// The goldens `tpt_lr_*.f64` and `split_points.f64` pin this.
#[derive(Clone, Copy, Debug)]
pub struct BandSplitter<F: Float = f32> {
    g: F,
    /// `2R`, the weight of the band tap in the all-pass `x − 2R·band`.
    two_damping: F,
    loop_weight: F,
    norm: F,
    first: Section<F>,
    second: Section<F>,
    cutoff: f64,
    sample_rate: f64,
    /// Selects the output of [`process`](Self::process).
    pub tap: SplitTap,
}

impl<F: Float> BandSplitter<F> {
    /// A splitter whose [`process`](Self::process) returns `tap`, splitting at `split_hz`
    /// (below Nyquist) for `sample_rate`.
    pub fn new(tap: SplitTap, split_hz: f64, sample_rate: f64) -> Self {
        let mut f = Self {
            g: F::ZERO,
            two_damping: F::ZERO,
            loop_weight: F::ZERO,
            norm: F::ZERO,
            first: Section::ZERO,
            second: Section::ZERO,
            cutoff: split_hz,
            sample_rate,
            tap,
        };
        f.update();
        f
    }

    /// Sets the sample rate and clears the state.
    pub fn prepare(&mut self, sample_rate: f64) {
        self.sample_rate = sample_rate;
        self.update();
        self.reset();
    }

    /// Sets the crossover frequency in Hz (must be below Nyquist).
    pub fn set_cutoff(&mut self, hz: f64) {
        self.cutoff = hz;
        self.update();
    }

    /// Clears the state.
    pub fn reset(&mut self) {
        self.first = Section::ZERO;
        self.second = Section::ZERO;
    }

    /// Flushes tiny state values to zero.
    pub fn flush_tiny_state(&mut self) {
        self.first.snap();
        self.second.snap();
    }

    fn update(&mut self) {
        let g = (PI * self.cutoff / self.sample_rate).tan();
        let damping = SQRT_2;
        self.g = F::from_f64(g);
        self.two_damping = F::from_f64(2.0 * damping);
        self.loop_weight = F::from_f64(damping + g);
        self.norm = F::from_f64(1.0 / (1.0 + g * (damping + g)));
    }

    /// All-pass response of the first section: `low − R·band + high`, which the loop
    /// identity `x = high + R·band + low` turns into `x − 2R·band`.
    #[inline(always)]
    fn all_pass(&self, x: F, a: &Taps<F>) -> F {
        x - self.two_damping * a.band
    }

    /// Processes one sample and returns the output selected by [`tap`](Self::tap).
    #[inline(always)]
    pub fn process(&mut self, x: F) -> F {
        let (g, w, n) = (self.g, self.loop_weight, self.norm);
        let a = self.first.tick(g, w, n, x);
        match self.tap {
            SplitTap::Recombined => self.all_pass(x, &a),
            SplitTap::Low => self.second.tick(g, w, n, a.low).low,
            SplitTap::High => self.second.tick(g, w, n, a.high).high,
        }
    }

    /// Processes one sample and returns `(low, high)` at once (cheaper than two passes). The
    /// high band is the all-pass minus the low band, so that `low + high` is the all-pass.
    #[inline(always)]
    pub fn process_split(&mut self, x: F) -> (F, F) {
        let (g, w, n) = (self.g, self.loop_weight, self.norm);
        let a = self.first.tick(g, w, n, x);
        let low = self.second.tick(g, w, n, a.low).low;
        (low, self.all_pass(x, &a) - low)
    }
}

// ---------------------------------------------------------------------------------------
// DC blockers and one-pole sections
// ---------------------------------------------------------------------------------------

/// First-order DC blocker `y = x - x1 + r * y1` (legacy shapers, HyperComp tube path, VocalMix).
///
/// Legacy coefficients: shapers `1 - 2π·5/sr`, HyperComp `1 - 2π·12/sr` (both `f32`,
/// [`DcBlocker::from_hz_linear`]); VocalMix `exp(-2π·10/sr)` in `f64` ([`DcBlocker::from_hz_exp`]).
#[derive(Clone, Copy, Debug)]
pub struct DcBlocker<F: Float = f32> {
    r: F,
    x1: F,
    y1: F,
}

impl<F: Float> DcBlocker<F> {
    /// Creates a blocker with an explicit pole radius.
    pub fn with_coefficient(r: F) -> Self {
        Self {
            r,
            x1: F::ZERO,
            y1: F::ZERO,
        }
    }

    /// Pole `1 - 2π f / sr` (the form used by the shaper effects and HyperComp).
    pub fn from_hz_linear(hz: f64, sample_rate: f64) -> Self {
        Self::with_coefficient(F::from_f64(1.0 - 2.0 * PI * hz / sample_rate))
    }

    /// Pole `exp(-2π f / sr)` (the form used by the VocalMix foundation).
    pub fn from_hz_exp(hz: f64, sample_rate: f64) -> Self {
        Self::with_coefficient(F::from_f64((-2.0 * PI * hz / sample_rate).exp()))
    }

    /// Clears the state.
    pub fn reset(&mut self) {
        self.x1 = F::ZERO;
        self.y1 = F::ZERO;
    }

    /// Processes one sample.
    #[inline(always)]
    pub fn process(&mut self, x: F) -> F {
        let y = x - self.x1 + self.r * self.y1;
        self.x1 = x;
        self.y1 = y;
        y
    }
}

/// One-pole low-pass `y += a (x - y)`, with `a = 1 - exp(-1 / (ms · 0.001 · sr))` for time-constant
/// based use (detectors, damping) or set directly.
#[derive(Clone, Copy, Debug, Default)]
pub struct OnePole {
    /// Smoothing coefficient `a`.
    pub a: f32,
    /// Current output.
    pub y: f32,
}

impl OnePole {
    /// `a` for a time constant in milliseconds (`1 - exp(-1 / (0.001·ms·sr))`).
    pub fn coeff_from_ms(ms: f32, sample_rate: f64) -> f32 {
        1.0 - (-1.0 / (0.001 * ms * sample_rate as f32)).exp()
    }

    /// Creates a one-pole with a time constant in ms.
    pub fn from_ms(ms: f32, sample_rate: f64) -> Self {
        Self {
            a: Self::coeff_from_ms(ms, sample_rate),
            y: 0.0,
        }
    }

    /// Processes one sample.
    #[inline(always)]
    pub fn process(&mut self, x: f32) -> f32 {
        self.y += self.a * (x - self.y);
        self.y
    }

    /// Clears the output.
    pub fn reset(&mut self) {
        self.y = 0.0;
    }
}

/// One-pole power follower with separate attack/release (HyperShine detector):
/// `v += (x² > v ? attack : release) · (x² - v)`.
#[derive(Clone, Copy, Debug, Default)]
pub struct PowerFollower {
    attack: f32,
    release: f32,
    /// Current smoothed power.
    pub value: f32,
}

impl PowerFollower {
    /// Sets the time constants in ms.
    pub fn set(&mut self, attack_ms: f32, release_ms: f32, rate: f64) {
        self.attack = OnePole::coeff_from_ms(attack_ms, rate);
        self.release = OnePole::coeff_from_ms(release_ms, rate);
    }

    /// Feeds one squared sample.
    #[inline(always)]
    pub fn tick(&mut self, x2: f32) {
        let a = if x2 > self.value {
            self.attack
        } else {
            self.release
        };
        self.value += a * (x2 - self.value);
    }

    /// Clears the follower.
    pub fn clear(&mut self) {
        self.value = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(f: f64, sr: f64, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| (2.0 * PI * f * i as f64 / sr).sin() as f32)
            .collect()
    }

    fn rms(v: &[f32]) -> f32 {
        (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt()
    }

    #[test]
    fn hyper_shine_svf_taps_sum_to_input() {
        let mut s = Svf::default();
        s.set(1000.0, 0.7, 48000.0);
        for x in sine(300.0, 48000.0, 1000) {
            s.tick(x);
            // hp = x - k*bp - lp  =>  hp + k*bp + lp == x
            assert!((s.hp + s.k * s.bp + s.lp - x).abs() < 1e-5);
        }
    }

    #[test]
    fn hyper_shine_svf_band_unity_at_centre() {
        let mut s = Svf::default();
        s.set(1000.0, 2.0, 48000.0);
        let out: Vec<f32> = sine(1000.0, 48000.0, 9600)
            .iter()
            .map(|&x| {
                s.tick(x);
                s.band_unity()
            })
            .collect();
        assert!((rms(&out[4800..]) - 0.707).abs() < 0.01);
    }

    #[test]
    fn svf_lowpass_attenuates_highs() {
        let mut s = Svf::default();
        s.set(500.0, 0.707, 48000.0);
        let lp: Vec<f32> = sine(8000.0, 48000.0, 9600)
            .iter()
            .map(|&x| {
                s.tick(x);
                s.lp
            })
            .collect();
        // Two poles: 8 kHz is four octaves above 500 Hz, so about -48 dB.
        let db = 20.0 * (rms(&lp[4800..]) / 0.707).log10();
        assert!(db < -40.0, "{db}");
        s.clear();
        let pass: Vec<f32> = sine(50.0, 48000.0, 9600)
            .iter()
            .map(|&x| {
                s.tick(x);
                s.lp
            })
            .collect();
        assert!((rms(&pass[4800..]) - 0.707).abs() < 0.01);
    }

    #[test]
    fn svf_highpass_blocks_dc() {
        let mut s = Svf::default();
        s.set(100.0, 0.707, 48000.0);
        let mut hp = 1.0;
        for _ in 0..48_000 {
            s.tick(1.0);
            hp = s.hp;
        }
        assert!(hp.abs() < 1e-4, "{hp}");
        // ... and passes a tone well above the cutoff.
        s.clear();
        let out: Vec<f32> = sine(5000.0, 48000.0, 9600)
            .iter()
            .map(|&x| {
                s.tick(x);
                s.hp
            })
            .collect();
        assert!((rms(&out[4800..]) - 0.707).abs() < 0.01);
    }

    #[test]
    fn lr4_halves_are_minus_6db_at_crossover_and_sum_flat() {
        let sr = 48000.0;
        let mut lo = BandSplitter::<f32>::new(SplitTap::Low, 1000.0, 48000.0);
        let mut hi = BandSplitter::<f32>::new(SplitTap::Low, 1000.0, 48000.0);
        let mut ap = BandSplitter::<f32>::new(SplitTap::Low, 1000.0, 48000.0);
        for f in [&mut lo, &mut hi, &mut ap] {
            f.prepare(sr);
            f.set_cutoff(1000.0);
        }
        hi.tap = SplitTap::High;
        ap.tap = SplitTap::Recombined;
        for freq in [100.0, 1000.0, 7000.0] {
            lo.reset();
            hi.reset();
            let x = sine(freq, sr, 24000);
            let l: Vec<f32> = x.iter().map(|&v| lo.process(v)).collect();
            let h: Vec<f32> = x.iter().map(|&v| hi.process(v)).collect();
            if freq == 1000.0 {
                let db = 20.0 * (rms(&l[12000..]) / rms(&x[12000..])).log10();
                assert!((db + 6.02).abs() < 0.2, "{db}");
            }
            let sum: Vec<f32> = l.iter().zip(&h).map(|(a, b)| a + b).collect();
            let g = rms(&sum[12000..]) / rms(&x[12000..]);
            assert!((g - 1.0).abs() < 0.01, "{freq}: {g}");
        }
        // The all-pass tap equals low + high exactly (same arithmetic structure within f32 error).
        lo.reset();
        hi.reset();
        let x = sine(333.0, sr, 4000);
        for &v in &x {
            let sum = lo.process(v) + hi.process(v);
            let a = ap.process(v);
            assert!((sum - a).abs() < 1e-4);
        }
    }

    #[test]
    fn lr4_split_matches_two_pass_low() {
        let mut a = BandSplitter::<f32>::new(SplitTap::Low, 1000.0, 48000.0);
        let mut b = BandSplitter::<f32>::new(SplitTap::Low, 1000.0, 48000.0);
        for f in [&mut a, &mut b] {
            f.prepare(44100.0);
            f.set_cutoff(180.0);
        }
        for v in sine(90.0, 44100.0, 2000) {
            let (low, high) = a.process_split(v);
            let low2 = b.process(v);
            assert_eq!(low, low2);
            assert!(high.is_finite());
        }
    }

    #[test]
    fn dc_blocker_removes_dc_both_forms() {
        let mut a = DcBlocker::<f32>::from_hz_linear(5.0, 48000.0);
        let mut b = DcBlocker::<f64>::from_hz_exp(10.0, 48000.0);
        let (mut ya, mut yb) = (1.0, 1.0);
        for _ in 0..480_000 {
            ya = a.process(1.0);
            yb = b.process(1.0);
        }
        assert!(ya.abs() < 1e-3 && yb.abs() < 1e-6);
        let r = 1.0 - 2.0 * PI * 5.0 / 48000.0;
        assert!((f64::from(DcBlocker::<f32>::from_hz_linear(5.0, 48000.0).r) - r).abs() < 1e-7);
    }

    #[test]
    fn one_pole_and_power_follower() {
        let mut p = OnePole::from_ms(5.0, 48000.0);
        let mut y = 0.0;
        for _ in 0..2400 {
            y = p.process(1.0);
        }
        assert!((y - 1.0).abs() < 1e-3);
        let mut f = PowerFollower::default();
        f.set(1.0, 100.0, 48000.0);
        for _ in 0..480 {
            f.tick(1.0);
        }
        let up = f.value;
        assert!(up > 0.5);
        for _ in 0..48 {
            f.tick(0.0);
        }
        assert!(f.value < up && f.value > 0.1 * up);
    }
}

#[cfg(test)]
mod tpt_golden_tests {
    use super::*;
    use crate::golden;

    const N: usize = 6000;

    fn input() -> Vec<f64> {
        let noise = golden::noise(N, 0x1234_5678);
        let sweep = golden::sweep(N);
        noise
            .iter()
            .zip(&sweep)
            .map(|(n, s)| 0.3 * n + 0.5 * s)
            .collect()
    }

    /// Linkwitz-Riley: mode 0 = `process`, 1/2 = low/high of `process_split`.
    fn lr_run<F: Float>(mode: u8) -> Vec<f64> {
        let mut f = BandSplitter::<F>::new(SplitTap::Low, 2000.0, 48000.0);
        input()
            .iter()
            .enumerate()
            .map(|(i, &v)| {
                match i {
                    600 => f.set_cutoff(150.0),
                    1500 => {
                        f.tap = SplitTap::High;
                        f.set_cutoff(4000.0);
                    }
                    2500 => {
                        f.tap = SplitTap::Recombined;
                        f.set_cutoff(800.0);
                    }
                    3500 => {
                        f.tap = SplitTap::Low;
                        f.set_cutoff(1000.0);
                    }
                    4500 => f.prepare(44100.0),
                    5000 => f.flush_tiny_state(),
                    _ => {}
                }
                let x = F::from_f64(v);
                match mode {
                    0 => f.process(x).to_f64(),
                    1 => f.process_split(x).0.to_f64(),
                    _ => f.process_split(x).1.to_f64(),
                }
            })
            .collect()
    }

    /// [`Svf`] with cutoff and `Q` changes while running; each frame gives `lp`, `bp`, `hp`.
    fn svf_run() -> Vec<f64> {
        let mut s = Svf::default();
        s.set(2000.0, 0.707, 48000.0);
        let mut out = Vec::with_capacity(3 * N);
        for (i, &v) in input().iter().enumerate() {
            match i {
                1500 => s.set(150.0, 4.0, 48000.0),
                3000 => s.set(9000.0, 0.3, 48000.0),
                4500 => s.set(700.0, 1.5, 44100.0),
                5200 => s.clear(),
                _ => {}
            }
            s.tick(v as f32);
            out.extend([f64::from(s.lp), f64::from(s.bp), f64::from(s.hp)]);
        }
        out
    }

    #[test]
    #[ignore = "records tests/golden/svf_taps.f64; run once, then rerun the assert in a separate run"]
    fn record_svf_taps() {
        golden::record_f64("svf_taps.f64", &svf_run());
    }

    #[test]
    fn svf_taps_match_recorded_output() {
        golden::assert_f64("svf_taps.f64", &svf_run());
    }

    /// Every tap of a fresh crossover at fixed split points and rates, `process` then
    /// `process_split` (low, high), in `f32` and `f64`. The all-pass is formed as
    /// `x − 2R·band`.
    fn split_points() -> Vec<f64> {
        let x = input();
        let mut out = Vec::new();
        for (rate, hz) in [
            (48000.0, 100.0),
            (48000.0, 1000.0),
            (44100.0, 5000.0),
            (96000.0, 15000.0),
        ] {
            for tap in [SplitTap::Low, SplitTap::High, SplitTap::Recombined] {
                let mut a = BandSplitter::<f32>::new(tap, hz, rate);
                let mut b = BandSplitter::<f64>::new(tap, hz, rate);
                out.extend(x[..1500].iter().map(|&v| f64::from(a.process(v as f32))));
                out.extend(x[..1500].iter().map(|&v| b.process(v)));
            }
            let mut a = BandSplitter::<f32>::new(SplitTap::Low, hz, rate);
            for &v in &x[..1500] {
                let (l, h) = a.process_split(v as f32);
                out.extend([f64::from(l), f64::from(h)]);
            }
        }
        out
    }

    #[test]
    #[ignore = "records tests/golden/split_points.f64 (the all-pass formulation)"]
    fn record_split_points() {
        golden::record_f64("split_points.f64", &split_points());
    }

    #[test]
    fn crossover_split_points_match_recorded_output() {
        golden::assert_f64("split_points.f64", &split_points());
    }

    #[test]
    #[ignore = "records tests/golden/tpt_lr_*.f64 (the all-pass formulation)"]
    fn record_linkwitz_riley() {
        for m in 0..3 {
            golden::record_f64(&format!("tpt_lr_f32_{m}.f64"), &lr_run::<f32>(m));
            golden::record_f64(&format!("tpt_lr_f64_{m}.f64"), &lr_run::<f64>(m));
        }
    }

    #[test]
    fn linkwitz_riley_matches_recorded_output() {
        for m in 0..3 {
            golden::assert_f64(&format!("tpt_lr_f32_{m}.f64"), &lr_run::<f32>(m));
            golden::assert_f64(&format!("tpt_lr_f64_{m}.f64"), &lr_run::<f64>(m));
        }
    }
}
