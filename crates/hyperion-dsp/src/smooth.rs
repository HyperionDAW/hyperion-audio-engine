//! Parameter ramps: a value that moves to a new goal over a fixed number of samples, so that a
//! gain, a frequency or a mix amount changes without a click. Also here: the one-pole smoother
//! used by HyperEQ / HyperComp and the per-block [`GainRamp`] used by the mixer fader.
//!
//! A [`Ramp`] has a length in samples. Gliding to a new goal starts from wherever the ramp is
//! now and covers the whole length again; the last sample of a glide is the goal itself, so a
//! ramp never stops a rounding error short. Two shapes:
//!
//! * [`Additive`]: equal steps, `step = (goal - value) / length`, `value += step` per sample.
//! * [`Geometric`]: equal ratios, `ratio = exp((ln|goal| - ln|value|) / length)`,
//!   `value *= ratio` per sample (the textbook way to glide a gain in dB or a pitch in Hz;
//!   neither end may be zero).
//!
//! A length given in seconds becomes `floor(seconds * sample_rate)` samples.

use crate::num::Float;

/// How a [`Ramp`] moves from one value to the next.
pub trait RampShape: Copy + Default + 'static {
    /// Where a ramp made with `Default` rests.
    const REST: f64;
    /// The per-sample increment that takes `from` to `to` in `steps` samples.
    fn increment<F: Float>(from: F, to: F, steps: i32) -> F;
    /// One sample further.
    fn apply<F: Float>(value: F, increment: F) -> F;
    /// `n` samples further at once.
    fn apply_n<F: Float>(value: F, increment: F, n: i32) -> F;
}

/// Equal steps (a straight line).
#[derive(Clone, Copy, Debug, Default)]
pub struct Additive;

/// Equal ratios (a straight line in dB or in octaves).
#[derive(Clone, Copy, Debug, Default)]
pub struct Geometric;

impl RampShape for Additive {
    const REST: f64 = 0.0;
    #[inline(always)]
    fn increment<F: Float>(from: F, to: F, steps: i32) -> F {
        (to - from) / F::from_f64(f64::from(steps))
    }
    #[inline(always)]
    fn apply<F: Float>(value: F, increment: F) -> F {
        value + increment
    }
    #[inline(always)]
    fn apply_n<F: Float>(value: F, increment: F, n: i32) -> F {
        value + increment * F::from_f64(f64::from(n))
    }
}

impl RampShape for Geometric {
    const REST: f64 = 1.0;
    #[inline(always)]
    fn increment<F: Float>(from: F, to: F, steps: i32) -> F {
        ((to.abs().ln() - from.abs().ln()) / F::from_f64(f64::from(steps))).exp()
    }
    #[inline(always)]
    fn apply<F: Float>(value: F, increment: F) -> F {
        value * increment
    }
    #[inline(always)]
    fn apply_n<F: Float>(value: F, increment: F, n: i32) -> F {
        value * increment.powf(F::from_f64(f64::from(n)))
    }
}

/// A value that glides to its goal over a fixed number of samples.
///
/// Real-time safe: no allocation, one countdown test per sample.
#[derive(Clone, Copy, Debug)]
pub struct Ramp<F: Float = f32, S: RampShape = Additive> {
    /// The value of the last sample produced.
    value: F,
    goal: F,
    increment: F,
    /// Samples left in the glide in progress (0: resting at `goal`).
    left: i32,
    /// Samples a glide takes (0 or less: a new goal is taken at once).
    length: i32,
    _shape: core::marker::PhantomData<S>,
}

/// `f32` ramp with equal steps.
pub type LinearRamp = Ramp<f32, Additive>;
/// `f32` ramp with equal ratios.
pub type GeometricRamp = Ramp<f32, Geometric>;

impl<F: Float, S: RampShape> Default for Ramp<F, S> {
    fn default() -> Self {
        Self::at(F::from_f64(S::REST))
    }
}

impl<F: Float, S: RampShape> Ramp<F, S> {
    /// A ramp resting at `value`, with no length yet: until a length is set, every new goal is
    /// taken at once.
    pub fn at(value: F) -> Self {
        Self {
            value,
            goal: value,
            increment: F::ZERO,
            left: 0,
            length: 0,
            _shape: core::marker::PhantomData,
        }
    }

    /// Sets the glide length to `floor(seconds * sample_rate)` samples and comes to rest at the
    /// goal.
    pub fn set_duration(&mut self, sample_rate: f64, seconds: f64) {
        self.set_steps((seconds * sample_rate).floor() as i32);
    }

    /// Sets the glide length in samples and comes to rest at the goal.
    pub fn set_steps(&mut self, steps: i32) {
        self.length = steps;
        self.jump(self.goal);
    }

    /// The value the next [`glide`](Self::glide) or [`jump`](Self::jump) starts from: the last
    /// sample produced.
    #[inline(always)]
    pub fn value(&self) -> F {
        self.value
    }

    /// Where the ramp is heading.
    #[inline(always)]
    pub fn goal(&self) -> F {
        self.goal
    }

    /// `true` while a glide is under way.
    #[inline(always)]
    pub fn is_moving(&self) -> bool {
        self.left > 0
    }

    /// Takes `goal` at once, with no glide.
    pub fn jump(&mut self, goal: F) {
        self.value = goal;
        self.goal = goal;
        self.left = 0;
    }

    /// Glides from the current value to `goal` over the ramp's length. A goal that is the same
    /// as the current one (see [`same_goal`]) leaves a glide in progress alone.
    pub fn glide(&mut self, goal: F) {
        if same_goal(goal, self.goal) {
            return;
        }
        if self.length > 0 {
            self.goal = goal;
            self.left = self.length;
            self.increment = S::increment(self.value, goal, self.length);
        } else {
            self.jump(goal);
        }
    }

    /// The next sample's value.
    #[inline(always)]
    pub fn tick(&mut self) -> F {
        match self.left {
            left if left <= 0 => self.goal,
            1 => {
                self.left = 0;
                self.value = self.goal;
                self.value
            }
            _ => {
                self.left -= 1;
                self.value = S::apply(self.value, self.increment);
                self.value
            }
        }
    }

    /// Moves `n` samples on at once (the same as `n` [`tick`](Self::tick)s) and returns the
    /// value reached.
    pub fn advance(&mut self, n: i32) -> F {
        if n < self.left {
            self.left -= n;
            self.value = S::apply_n(self.value, self.increment, n);
            self.value
        } else {
            self.jump(self.goal);
            self.goal
        }
    }

    /// Multiplies `samples` in place by the ramp, one tick per sample.
    pub fn scale(&mut self, samples: &mut [F]) {
        if self.is_moving() {
            samples.iter_mut().for_each(|s| *s *= self.tick());
        } else {
            let gain = self.goal;
            samples.iter_mut().for_each(|s| *s *= gain);
        }
    }

    /// Writes `input` times the ramp to `output`, one tick per sample (the shorter slice
    /// bounds the block).
    pub fn scale_into(&mut self, output: &mut [F], input: &[F]) {
        let pairs = output.iter_mut().zip(input);
        if self.is_moving() {
            pairs.for_each(|(o, i)| *o = *i * self.tick());
        } else {
            let gain = self.goal;
            pairs.for_each(|(o, i)| *o = *i * gain);
        }
    }
}

/// How far apart, relative to the larger magnitude, two goals may be and still count as the
/// same: 2^-20 (about one part per million, −120 dB as a level change).
pub const SAME_GOAL_RELATIVE: f64 = 1.0 / 1_048_576.0;
/// How far apart two goals near zero may be and still count as the same:
/// [`crate::num::QUIET_FLOOR`] (2^-40, −241 dBFS).
pub const SAME_GOAL_ABSOLUTE: f64 = crate::num::QUIET_FLOOR;

/// Whether `a` and `b` are the same goal for a ramp, so that setting one again does not
/// restart a glide: equal (equal infinities included), or apart by at most
/// [`SAME_GOAL_ABSOLUTE`], or by at most [`SAME_GOAL_RELATIVE`] of the larger magnitude. NaN
/// is never the same as anything. The rule is the same for `f32` and `f64` ramps.
///
/// Why these tolerances: a target that is sent again (automation, a UI
/// echo, a value that went through text or a `f32` parameter) often differs from the current
/// goal only by rounding, and restarting the glide for it would bend a ramp that should run
/// straight. Every parameter a ramp carries (gains, mix amounts, frequencies, times) is
/// inaudibly changed by one part per million, which also covers the rounding of a value that
/// passed through `f32` (2^-24 relative) with room to spare. Near zero a relative test
/// fails, so an absolute floor takes over at the level the DSP already treats as silence.
///
/// The tolerance never lets the goal drift: each new target is compared with the goal that
/// is in force, not with the last target sent, so a slow automation curve made of steps below
/// the tolerance restarts the glide as soon as it has moved by more than the tolerance in
/// total. The goal therefore never lags the sent target by more than the tolerance itself.
#[inline(always)]
fn same_goal<F: Float>(a: F, b: F) -> bool {
    let (a, b) = (a.to_f64(), b.to_f64());
    if a == b {
        return true;
    }
    let apart = (a - b).abs();
    apart <= SAME_GOAL_ABSOLUTE || apart <= SAME_GOAL_RELATIVE * a.abs().max(b.abs())
}

/// One-pole smoother with `coeff = 1 - exp(-1 / (sample_rate * seconds))` (HyperEQ,
/// HyperComp gain smoothing). `y += coeff * (target - y)`.
#[derive(Clone, Copy, Debug)]
pub struct OnePoleSmoother {
    coeff: f32,
    value: f32,
}

impl OnePoleSmoother {
    /// Creates a smoother at `initial` with the given time constant.
    ///
    /// The legacy HyperEQ code floors the rate at 1000 Hz; this does the same.
    pub fn new(initial: f32, sample_rate: f64, seconds: f64) -> Self {
        let mut s = Self {
            coeff: 1.0,
            value: initial,
        };
        s.set_time(sample_rate, seconds);
        s
    }

    /// Recomputes the coefficient.
    pub fn set_time(&mut self, sample_rate: f64, seconds: f64) {
        let rate = sample_rate.max(1000.0);
        let t = seconds.max(1.0e-6);
        self.coeff = (1.0 - (-1.0 / (rate * t)).exp()) as f32;
    }

    /// Jumps to `v`.
    pub fn snap(&mut self, v: f32) {
        self.value = v;
    }

    /// Advances one sample towards `target` and returns the new value.
    #[inline(always)]
    pub fn next(&mut self, target: f32) -> f32 {
        self.value += self.coeff * (target - self.value);
        self.value
    }

    /// Current value.
    pub fn value(&self) -> f32 {
        self.value
    }
}

/// Multiplies `samples` by a gain that starts at `from` and grows by `(to - from) / n` per
/// sample, the gain summed up in `f32`. The block therefore ends one step short of `to` (the
/// next block starts there). The legacy mixer fader, channel gains and makeup stages all moved
/// their gain this way, so the same summation keeps 1.x renders identical.
#[inline]
pub fn scale_by_accumulated_ramp(samples: &mut [f32], from: f32, to: f32) {
    let step = (to - from) / samples.len() as f32;
    samples.iter_mut().fold(from, |gain, sample| {
        *sample *= gain;
        gain + step
    });
}

/// [`scale_by_accumulated_ramp`] from `start` to `end`, or a constant gain when they are equal.
pub fn scale_by_ramp(samples: &mut [f32], start: f32, end: f32) {
    if start == end {
        samples.iter_mut().for_each(|sample| *sample *= start);
    } else {
        scale_by_accumulated_ramp(samples, start, end);
    }
}

/// Click-free mixer gain: remembers the previous block's gain and ramps to the new one (minus the
/// balance law which lives in
/// [`crate::pan`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct GainRamp {
    last: Option<f32>,
}

impl GainRamp {
    /// Forgets the previous gain; the next block starts at its target (no ramp).
    pub fn reset(&mut self) {
        self.last = None;
    }

    /// Applies the gain change since the previous block as a ramp over `samples`.
    ///
    /// Same thresholds as the legacy code: a ramp only if the change exceeds `1e-5`,
    /// otherwise a constant gain unless it is within `1e-7` of unity (then untouched).
    pub fn apply(&mut self, samples: &mut [f32], target: f32) {
        let from = self.last.unwrap_or(target);
        if (from - target).abs() > 1.0e-5 {
            scale_by_ramp(samples, from, target);
        } else if (target - 1.0).abs() > 1.0e-7 {
            for s in samples {
                *s *= target;
            }
        }
        self.last = Some(target);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::golden;

    /// Every observable value of a fixed script of ramps (linear and multiplicative, `f32` and
    /// `f64`): retargets mid-ramp, a repeated target, a zero-length ramp, skips and gain
    /// application. Compared bit for bit with `tests/golden/ramp_script.f64`.
    fn ramp_script() -> Vec<f64> {
        let mut out = Vec::new();
        let mut lin = LinearRamp::at(0.0);
        lin.set_duration(48_000.0, 0.0011);
        for (k, target) in [
            (0, 1.0f32),
            (17, -0.3),
            (40, -0.3),
            (41, 0.7),
            (90, 0.7 + 1e-9),
        ] {
            while out.len() < k {
                out.push(f64::from(lin.tick()));
            }
            lin.glide(target);
        }
        for _ in 0..60 {
            out.push(f64::from(lin.tick()));
        }
        lin.glide(2.0);
        out.push(f64::from(lin.advance(7)));
        out.push(f64::from(lin.tick()));
        out.push(f64::from(lin.advance(1_000)));
        let mut gains = golden::noise(64, 7)
            .into_iter()
            .map(|v| v as f32)
            .collect::<Vec<_>>();
        lin.glide(0.25);
        lin.scale(&mut gains);
        out.extend(gains.iter().map(|&v| f64::from(v)));
        let input = gains.clone();
        lin.glide(-1.5);
        lin.scale_into(&mut gains, &input);
        out.extend(gains.iter().map(|&v| f64::from(v)));

        let mut mul = GeometricRamp::at(1.0);
        mul.set_duration(44_100.0, 0.002);
        mul.glide(0.001);
        for _ in 0..30 {
            out.push(f64::from(mul.tick()));
        }
        mul.glide(8.0);
        out.push(f64::from(mul.advance(13)));
        for _ in 0..80 {
            out.push(f64::from(mul.tick()));
        }

        let mut wide = Ramp::<f64, Additive>::at(0.5);
        wide.set_steps(37);
        wide.glide(-0.125);
        for _ in 0..20 {
            out.push(wide.tick());
        }
        wide.set_steps(0);
        wide.glide(3.0);
        out.push(wide.tick());
        out.push(wide.value());
        out.push(wide.goal());
        let mut wide_mul = Ramp::<f64, Geometric>::default();
        wide_mul.set_steps(11);
        wide_mul.glide(440.0);
        for _ in 0..14 {
            out.push(wide_mul.tick());
        }
        out.push(if wide_mul.is_moving() { 1.0 } else { 0.0 });
        out
    }

    #[test]
    #[ignore = "recorder: run once from the old implementation"]
    fn record_ramp_golden() {
        golden::record_f64("ramp_script.f64", &ramp_script());
    }

    #[test]
    fn ramps_match_the_recorded_script() {
        golden::assert_f64("ramp_script.f64", &ramp_script());
    }

    #[test]
    fn same_goal_follows_the_stated_tolerances() {
        // Rounding echoes are the same goal, real moves are not, for both widths.
        assert!(same_goal(0.7f32, 0.7f32 + f32::EPSILON));
        assert!(same_goal(
            1000.0f64,
            1000.0 * (1.0 + 0.9 * SAME_GOAL_RELATIVE)
        ));
        assert!(!same_goal(
            1000.0f64,
            1000.0 * (1.0 + 1.1 * SAME_GOAL_RELATIVE)
        ));
        assert!(same_goal(0.0f64, 0.9 * SAME_GOAL_ABSOLUTE));
        assert!(!same_goal(0.0f64, 1e-9));
        assert!(!same_goal(0.5f32, 0.5001));
        assert!(same_goal(f64::INFINITY, f64::INFINITY));
        assert!(!same_goal(f64::NAN, f64::NAN));
    }

    #[test]
    fn slow_automation_restarts_only_on_real_moves_and_never_lags() {
        // A curve that creeps by a tenth of the tolerance per block: the glide restarts only
        // once the creep adds up past the tolerance, and the goal is never further than the
        // tolerance from the target sent.
        let mut r = Ramp::<f64, Additive>::at(1.0);
        r.set_steps(64);
        let step = 0.1 * SAME_GOAL_RELATIVE;
        let mut restarts = 0;
        let mut target = 1.0f64;
        for _ in 0..1000 {
            target += step;
            let before = r.goal();
            r.glide(target);
            if r.goal() != before {
                restarts += 1;
            }
            assert!((r.goal() - target).abs() <= SAME_GOAL_RELATIVE * target.abs());
            for _ in 0..64 {
                r.tick();
            }
        }
        // About one restart per ten steps, not one per step.
        assert!((80..=110).contains(&restarts), "{restarts}");
        // A real automation move restarts every time.
        let mut r = LinearRamp::at(0.0);
        r.set_steps(32);
        for k in 1..=20 {
            r.glide(k as f32 * 0.01);
            assert!(r.is_moving());
            assert_eq!(r.goal(), k as f32 * 0.01);
        }
    }

    #[test]
    fn linear_ramp_hits_target_in_exactly_n_steps() {
        let mut s = LinearRamp::at(0.0);
        s.set_steps(4);
        s.glide(1.0);
        let v: Vec<f32> = (0..6).map(|_| s.tick()).collect();
        assert_eq!(v, vec![0.25, 0.5, 0.75, 1.0, 1.0, 1.0]);
        assert!(!s.is_moving());
    }

    #[test]
    fn zero_length_ramp_snaps() {
        let mut s = LinearRamp::at(0.0);
        s.glide(0.7);
        assert_eq!(s.tick(), 0.7);
    }

    #[test]
    fn set_duration_uses_floor_of_seconds_times_rate() {
        let mut s = LinearRamp::at(0.0);
        s.set_duration(44100.0, 0.02);
        s.glide(1.0);
        let mut n = 0;
        while s.is_moving() {
            s.tick();
            n += 1;
        }
        assert_eq!(n, 882);
    }

    #[test]
    fn retarget_restarts_from_current_value() {
        let mut s = LinearRamp::at(0.0);
        s.set_steps(10);
        s.glide(1.0);
        for _ in 0..5 {
            s.tick();
        }
        let mid = s.value();
        s.glide(0.0);
        assert!(s.is_moving());
        let first = s.tick();
        assert!((first - (mid - mid / 10.0)).abs() < 1e-6);
    }

    #[test]
    fn multiplicative_octave_in_twelve_steps() {
        let mut s = GeometricRamp::at(440.0);
        s.set_steps(12);
        s.glide(880.0);
        let mut last = 440.0;
        for _ in 0..12 {
            let v = s.tick();
            let ratio = v / last;
            assert!((ratio - 2f32.powf(1.0 / 12.0)).abs() < 1e-3, "{ratio}");
            last = v;
        }
        assert_eq!(last, 880.0);
    }

    #[test]
    fn advance_matches_repeated_ticks() {
        let mut a = LinearRamp::at(0.0);
        let mut b = LinearRamp::at(0.0);
        for s in [&mut a, &mut b] {
            s.set_steps(100);
            s.glide(1.0);
        }
        for _ in 0..30 {
            a.tick();
        }
        let v = b.advance(30);
        assert!((a.value() - v).abs() < 1e-5);
        assert_eq!(b.advance(1000), 1.0);
    }

    #[test]
    fn scale_ramps_and_then_holds() {
        let mut s = LinearRamp::at(0.0);
        s.set_steps(4);
        s.glide(1.0);
        let mut buf = [1.0f32; 6];
        s.scale(&mut buf);
        assert_eq!(buf, [0.25, 0.5, 0.75, 1.0, 1.0, 1.0]);
    }

    #[test]
    fn gain_ramp_is_one_step_short_of_end() {
        let mut buf = [1.0f32; 4];
        scale_by_ramp(&mut buf, 0.0, 1.0);
        assert_eq!(buf, [0.0, 0.25, 0.5, 0.75]);
    }

    #[test]
    fn mixer_gain_ramp_first_block_is_constant() {
        let mut r = GainRamp::default();
        let mut a = [1.0f32; 4];
        r.apply(&mut a, 0.5);
        assert_eq!(a, [0.5; 4]);
        let mut b = [1.0f32; 4];
        r.apply(&mut b, 1.0);
        assert_eq!(b, [0.5, 0.625, 0.75, 0.875]);
        let mut c = [0.3f32; 4];
        r.apply(&mut c, 1.0);
        assert_eq!(c, [0.3; 4]);
    }

    #[test]
    fn one_pole_converges() {
        let mut s = OnePoleSmoother::new(0.0, 48000.0, 0.005);
        let mut v = 0.0;
        for _ in 0..4800 {
            v = s.next(1.0);
        }
        assert!((v - 1.0).abs() < 1e-3);
    }
}
