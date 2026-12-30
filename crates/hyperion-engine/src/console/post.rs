//! The console stages behind the insert chain: four-band EQ, gate and compressor, in the order
//! the strip asks for.
//!
//! The dynamics are stereo linked: one detector follows the louder of the first two channels
//! and one gain moves both. Further channels pass untouched (tracks run on two channels).
//!
//! Every move is smoothed. EQ coefficients ramp like the input stage's filters. Switching the
//! gate or the compressor on or off fades its effect in or out over one block, and the stage is
//! skipped once it is off and faded out. Changing the order cross-fades over one block from the
//! old order to the new one; both run for that block, on a copy of the stage state that is
//! dropped afterwards.

use hyperion_dsp::biquad::{BiquadCoeffs, BiquadShape};

use super::{CHANNELS, ConsoleBandKind, ConsoleDesc, ConsoleOrder, EQ_BANDS, RampedFilter};

/// The key signal of a keyed compressor for one block: the track's sidechain input. Empty
/// slices are silence (no sidechain route, or a block shorter than the track's).
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Key<'a> {
    left: &'a [f32],
    right: &'a [f32],
}

impl<'a> Key<'a> {
    /// The key from the first two channels of the sidechain input (`right`: `None` on a mono
    /// key, which is then heard on both sides).
    pub(super) fn new(left: &'a [f32], right: Option<&'a [f32]>) -> Self {
        Self {
            left,
            right: right.unwrap_or(left),
        }
    }

    /// The louder channel's level at frame `i` (0 past the end).
    #[inline]
    fn peak(&self, i: usize) -> f32 {
        let l = self.left.get(i).map_or(0.0, |s| s.abs());
        let r = self.right.get(i).map_or(0.0, |s| s.abs());
        l.max(r)
    }

    /// Frames `start..start + n` (what exists of them).
    fn part(&self, start: usize, n: usize) -> Self {
        let cut = |s: &'a [f32]| {
            s.get(start.min(s.len())..(start + n).min(s.len()))
                .unwrap_or(&[])
        };
        Self {
            left: cut(self.left),
            right: cut(self.right),
        }
    }
}

/// Frames per chunk while the order cross-fades (the old order runs on a stack copy).
const FADE_CHUNK: usize = 64;
/// The gate closes this far below its threshold, so that a level hovering at the threshold
/// does not chatter.
pub(super) const GATE_HYSTERESIS_DB: f32 = 4.0;
/// Release of the gate's level detector, in seconds: long enough to bridge the gaps between
/// the peaks of a 20 Hz wave without falling through the hysteresis.
const GATE_DETECTOR_SECONDS: f32 = 0.05;
/// Reduction under which the compressor counts as fully released, in dB. A gain of
/// `10^(-1e-6 / 20)` differs from 1 by about one `f32` step, so dropping it changes nothing
/// audible, and it lets the released compressor skip its gain computation.
const COMP_RELEASED_DB: f32 = 1e-6;
/// `20 * log10(2)`: decibels per octave of gain.
const DB_PER_LOG2: f32 = 6.020_6;

fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

fn gain_to_db(gain: f32) -> f32 {
    20.0 * gain.max(1e-9).log10()
}

/// `log2(x)` for a positive, normal `x`, to within 3e-6 (about 2e-5 dB). The exponent comes
/// from the bits; the mantissa is folded into `[1/sqrt 2, sqrt 2]` and goes through the first
/// four terms of the `atanh` series. Costs one division and no library call, where `log10`
/// is a call per sample.
#[inline]
fn fast_log2(x: f32) -> f32 {
    let bits = x.to_bits();
    #[allow(clippy::cast_possible_wrap, reason = "an 8-bit exponent field")]
    let mut exponent = ((bits >> 23) & 0xff) as i32 - 127;
    let mut m = f32::from_bits((bits & 0x007f_ffff) | 0x3f80_0000);
    if m > core::f32::consts::SQRT_2 {
        m *= 0.5;
        exponent += 1;
    }
    // log2(m) = 2 / ln 2 * atanh(s) with s = (m - 1) / (m + 1), |s| <= 0.172.
    let s = (m - 1.0) / (m + 1.0);
    let s2 = s * s;
    let series = s * (1.0 + s2 * (1.0 / 3.0 + s2 * (1.0 / 5.0 + s2 * (1.0 / 7.0))));
    #[allow(clippy::cast_precision_loss, reason = "a small exponent")]
    let e = exponent as f32;
    e + 2.0 / core::f32::consts::LN_2 * series
}

/// `2^x` for `x` in `-126..=0` (lower values give `2^-126`), to within 2e-5 relative (about
/// 1e-4 dB): the integer part goes into the exponent bits, the fraction through the Taylor
/// series of `e^(f ln 2)` up to the sixth power.
#[inline]
fn fast_exp2(x: f32) -> f32 {
    let x = x.clamp(-126.0, 0.0);
    let whole = x.floor();
    let f = x - whole;
    let poly = 1.0
        + f * (core::f32::consts::LN_2
            + f * (0.240_226_5
                + f * (0.055_504_1 + f * (0.009_618_1 + f * (0.001_333_4 + f * 0.000_154_0)))));
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "whole is in -126..=0, so the biased exponent is in 1..=127"
    )]
    let scale = f32::from_bits(((whole as i32 + 127) as u32) << 23);
    scale * poly
}

/// One-pole smoothing coefficient for a time constant of `ms` milliseconds.
fn coefficient(ms: f32, sample_rate: f64) -> f32 {
    #[allow(clippy::cast_possible_truncation, reason = "a sample rate")]
    let samples = ms * 0.001 * sample_rate as f32;
    if samples > 1e-3 {
        (-1.0 / samples).exp()
    } else {
        0.0
    }
}

/// A value that moves linearly to its target over the block it was set in.
#[derive(Debug, Clone, Copy)]
struct BlockRamp {
    value: f32,
    target: f32,
    step: f32,
    left: usize,
}

impl BlockRamp {
    const fn at(value: f32) -> Self {
        Self {
            value,
            target: value,
            step: 0.0,
            left: 0,
        }
    }

    /// Heads for `target` over the next `frames` samples.
    fn begin(&mut self, target: f32, frames: usize) {
        self.target = target;
        #[allow(clippy::float_cmp, reason = "exact: a finished ramp holds its target")]
        if frames == 0 || target == self.value {
            self.value = target;
            self.left = 0;
            return;
        }
        #[allow(clippy::cast_precision_loss, reason = "block length")]
        let step = (target - self.value) / frames as f32;
        self.step = step;
        self.left = frames;
    }

    #[inline]
    fn next(&mut self) -> f32 {
        if self.left > 0 {
            self.left -= 1;
            self.value = if self.left == 0 {
                self.target
            } else {
                self.value + self.step
            };
        }
        self.value
    }

    fn still_at(&self, value: f32) -> bool {
        #[allow(clippy::float_cmp, reason = "exact: a finished ramp holds its target")]
        let at = self.left == 0 && self.value == value;
        at
    }
}

/// Gate / expander: closes to `range` below `threshold` and opens above it.
#[derive(Debug, Clone, Copy)]
struct Gate {
    on: bool,
    open_level: f32,
    close_level: f32,
    closed_gain: f32,
    attack: f32,
    release: f32,
    detector_release: f32,
    /// Detector level (linear peak with release).
    level: f32,
    open: bool,
    /// Gain (linear, 1 = open).
    gain: f32,
    /// Share of the gate's effect, faded in and out with its switch.
    wet: BlockRamp,
    /// Lowest gain of the last block, faded share included.
    lowest: f32,
}

impl Gate {
    fn new() -> Self {
        Self {
            on: false,
            open_level: 0.0,
            close_level: 0.0,
            closed_gain: 1.0,
            attack: 0.0,
            release: 0.0,
            detector_release: 0.0,
            level: 0.0,
            open: true,
            gain: 1.0,
            wet: BlockRamp::at(0.0),
            lowest: 1.0,
        }
    }

    fn configure(&mut self, desc: &ConsoleDesc, sample_rate: f64) {
        let g = &desc.dynamics.gate;
        self.on = g.on;
        self.open_level = db_to_gain(g.threshold_db);
        self.close_level = db_to_gain(g.threshold_db - GATE_HYSTERESIS_DB);
        self.closed_gain = db_to_gain(g.range_db);
        self.attack = coefficient(g.attack_ms, sample_rate);
        self.release = coefficient(g.release_ms, sample_rate);
        self.detector_release = coefficient(GATE_DETECTOR_SECONDS * 1000.0, sample_rate);
    }

    fn idle(&self) -> bool {
        !self.on && self.wet.still_at(0.0)
    }

    fn begin(&mut self, frames: usize) {
        self.wet.begin(if self.on { 1.0 } else { 0.0 }, frames);
        self.lowest = 1.0;
    }

    /// Faded out and off: forget the state, so that switching on starts open.
    fn settle(&mut self) {
        if self.idle() {
            self.level = 0.0;
            self.open = true;
            self.gain = 1.0;
        }
    }

    #[inline]
    fn gain_for(&mut self, peak: f32) -> f32 {
        self.level = if peak > self.level {
            peak
        } else {
            peak + (self.level - peak) * self.detector_release
        };
        if self.open {
            self.open = self.level >= self.close_level;
        } else {
            self.open = self.level > self.open_level;
        }
        let (target, coef) = if self.open {
            (1.0, self.attack)
        } else {
            (self.closed_gain, self.release)
        };
        self.gain = target + (self.gain - target) * coef;
        let wet = self.wet.next();
        let g = 1.0 + (self.gain - 1.0) * wet;
        self.lowest = self.lowest.min(g);
        g
    }
}

/// Feed-forward compressor with a soft knee, on the louder channel's peak level in dB.
#[derive(Debug, Clone, Copy)]
struct Comp {
    on: bool,
    threshold_db: f32,
    /// `1 / ratio - 1` (0 at ratio 1, towards -1 at high ratios).
    slope: f32,
    knee_db: f32,
    /// Linear level where the knee starts: below it the static reduction is 0, so the
    /// detector needs no logarithm.
    knee_start: f32,
    attack: f32,
    release: f32,
    /// Smoothed gain reduction in dB (0 or more; exactly 0 once released).
    reduction: f32,
    makeup: BlockRamp,
    wet: BlockRamp,
    /// Highest reduction of the last block in dB, faded share included.
    highest: f32,
}

impl Comp {
    fn new() -> Self {
        Self {
            on: false,
            threshold_db: 0.0,
            slope: 0.0,
            knee_db: 0.0,
            knee_start: 1.0,
            attack: 0.0,
            release: 0.0,
            reduction: 0.0,
            makeup: BlockRamp::at(1.0),
            wet: BlockRamp::at(0.0),
            highest: 0.0,
        }
    }

    fn configure(&mut self, desc: &ConsoleDesc, sample_rate: f64) {
        let c = &desc.dynamics.comp;
        self.on = c.on;
        self.threshold_db = c.threshold_db;
        self.slope = 1.0 / c.ratio.max(1.0) - 1.0;
        self.knee_db = c.knee_db.max(0.0);
        self.knee_start = db_to_gain(self.threshold_db - self.knee_db * 0.5);
        self.attack = coefficient(c.attack_ms, sample_rate);
        self.release = coefficient(c.release_ms, sample_rate);
    }

    fn makeup_target(desc: &ConsoleDesc) -> f32 {
        db_to_gain(desc.dynamics.comp.makeup_db)
    }

    fn idle(&self) -> bool {
        !self.on && self.wet.still_at(0.0)
    }

    fn begin(&mut self, makeup: f32, frames: usize) {
        self.wet.begin(if self.on { 1.0 } else { 0.0 }, frames);
        self.makeup.begin(makeup, frames);
        self.highest = 0.0;
    }

    fn settle(&mut self) {
        if self.idle() {
            self.reduction = 0.0;
        }
    }

    /// Static gain reduction in dB for an input level of `x` dB.
    #[inline]
    fn static_reduction(&self, x: f32) -> f32 {
        let over = x - self.threshold_db;
        let half = self.knee_db * 0.5;
        if over <= -half {
            0.0
        } else if over < half {
            let into = over + half;
            -self.slope * into * into / (2.0 * self.knee_db)
        } else {
            -self.slope * over
        }
    }

    /// The gain for one sample whose (linked) peak level is `peak`.
    ///
    /// Below the knee the level is not converted to dB at all, and a released compressor
    /// (reduction exactly 0) applies its makeup alone. Above the knee the dB conversions use
    /// [`fast_log2`] and [`fast_exp2`]; measured against `log10`/`powf` the gain differs by
    /// less than 0.001 dB. Measured on one 64-frame stereo block at 48 kHz (release settings,
    /// x86-64-v2, a loaded shared machine, best of seven runs): 1.56 us with `log10`/`powf`,
    /// 0.94 us in this form on a loud signal; 0.64 us against 0.31 us under the threshold.
    #[inline]
    fn gain_for(&mut self, peak: f32) -> f32 {
        let target = if peak > self.knee_start {
            self.static_reduction(DB_PER_LOG2 * fast_log2(peak))
        } else {
            0.0
        };
        let coef = if target > self.reduction {
            self.attack
        } else {
            self.release
        };
        let reduction = target + (self.reduction - target) * coef;
        self.reduction = if reduction < COMP_RELEASED_DB {
            0.0
        } else {
            reduction
        };
        let wet = self.wet.next();
        let makeup = self.makeup.next();
        self.highest = self.highest.max(self.reduction * wet);
        #[allow(clippy::float_cmp, reason = "exact: a released compressor stores 0")]
        let g = if self.reduction == 0.0 {
            makeup
        } else {
            makeup * fast_exp2(-self.reduction * (1.0 / DB_PER_LOG2))
        };
        1.0 + (g - 1.0) * wet
    }
}

/// EQ, gate and compressor of one track, with their running state. Holds no heap memory.
#[derive(Debug, Clone, Copy)]
pub(super) struct PostStages {
    bands: [RampedFilter; EQ_BANDS],
    gate: Gate,
    comp: Comp,
    /// The order the stages ran in until a change; the next block cross-fades from it.
    fade_from: Option<ConsoleOrder>,
    /// Gate and compressor reduction of the last block in dB (0 or more).
    reduction: (f32, f32),
    /// The compressor detects on the key (taken from the strip each block).
    keyed: bool,
}

impl PostStages {
    pub(super) fn new() -> Self {
        Self {
            bands: [RampedFilter::default(); EQ_BANDS],
            gate: Gate::new(),
            comp: Comp::new(),
            fade_from: None,
            reduction: (0.0, 0.0),
            keyed: false,
        }
    }

    /// Points every stage at `desc`, the EQ reaching it over `ramp` samples (0: at once).
    pub(super) fn retarget(&mut self, desc: &ConsoleDesc, sample_rate: f64, ramp: i32) {
        for (filter, band) in self.bands.iter_mut().zip(desc.eq.bands.iter()) {
            let shape = match band.kind {
                ConsoleBandKind::LowShelf => BiquadShape::LowShelf,
                ConsoleBandKind::Bell => BiquadShape::Peak,
                ConsoleBandKind::HighShelf => BiquadShape::HighShelf,
            };
            // A band at 0 dB is exactly the pass-through, so that it costs nothing at rest.
            #[allow(clippy::float_cmp, reason = "exactly 0 dB")]
            let flat = band.gain_db == 0.0;
            let c = if desc.eq.on && band.on && !flat {
                BiquadCoeffs::make(sample_rate, band.hz, band.gain_db, band.q, shape)
            } else {
                BiquadCoeffs::IDENTITY
            };
            if ramp > 0 {
                filter.target(0, c, ramp);
            } else {
                filter.snap(0, c);
            }
        }
        self.gate.configure(desc, sample_rate);
        self.comp.configure(desc, sample_rate);
    }

    /// The gate and the compressor that are on work in full from the first sample (a new
    /// plan): a fade over the first block would make the start depend on the block length.
    pub(super) fn start_settled(&mut self, desc: &ConsoleDesc) {
        if self.gate.on {
            self.gate.wet = BlockRamp::at(1.0);
        }
        if self.comp.on {
            self.comp.wet = BlockRamp::at(1.0);
            self.comp.makeup = BlockRamp::at(Comp::makeup_target(desc));
        }
    }

    /// Starts the next block in `from`'s order and cross-fades to the current one (an order
    /// change). A second change before that block keeps the first old order.
    pub(super) fn fade_from(&mut self, from: ConsoleOrder) {
        if self.fade_from.is_none() {
            self.fade_from = Some(from);
        }
    }

    /// Every stage at a pass-through: EQ bands flat, gate and compressor faded out and at
    /// rest. A following retarget ramps them in from there ([`super::ConsoleRt::start_from`]).
    pub(super) fn pass_through(&mut self) {
        for band in &mut self.bands {
            band.snap(0, BiquadCoeffs::IDENTITY);
            band.reset();
        }
        self.gate.wet = BlockRamp::at(0.0);
        self.comp.wet = BlockRamp::at(0.0);
        self.comp.makeup = BlockRamp::at(1.0);
        self.fade_from = None;
        self.reset();
    }

    /// Opens the gate, releases the compressor and clears the EQ memory (a locate).
    pub(super) fn reset(&mut self) {
        for band in &mut self.bands {
            band.reset();
        }
        self.gate.level = 0.0;
        self.gate.open = true;
        self.gate.gain = 1.0;
        self.comp.reduction = 0.0;
    }

    /// Gate and compressor reduction of the last block in dB (0 or more).
    pub(super) fn reduction(&self) -> (f32, f32) {
        self.reduction
    }

    fn eq_at_rest(&self) -> bool {
        self.bands.iter().all(RampedFilter::at_rest)
    }

    /// Runs the stages over one block of the first two channels (`right`: `None` on a mono
    /// buffer). A keyed compressor ([`ConsoleComp::keyed`](super::ConsoleComp::keyed)) detects
    /// on `key`; otherwise `key` is not read. Real-time safe.
    pub(super) fn process(
        &mut self,
        desc: &ConsoleDesc,
        left: &mut [f32],
        right: Option<&mut [f32]>,
        key: Key<'_>,
    ) {
        let frames = left.len();
        let fade_from = self.fade_from.take();
        if frames == 0
            || (fade_from.is_none() && self.eq_at_rest() && self.gate.idle() && self.comp.idle())
        {
            self.reduction = (0.0, 0.0);
            return;
        }
        self.keyed = desc.dynamics.comp.keyed;
        self.gate.begin(frames);
        self.comp.begin(Comp::makeup_target(desc), frames);
        match fade_from {
            Some(old) if old != desc.order => {
                self.cross_fade(old, desc.order, left, right, key);
            }
            _ => self.run(desc.order, left, right, key),
        }
        self.gate.settle();
        self.comp.settle();
        self.reduction = (-gain_to_db(self.gate.lowest).min(0.0), self.comp.highest);
    }

    /// One block in `old` order on a copy of the state and in `new` order on the real one,
    /// faded from the first to the second.
    fn cross_fade(
        &mut self,
        old: ConsoleOrder,
        new: ConsoleOrder,
        left: &mut [f32],
        mut right: Option<&mut [f32]>,
        key: Key<'_>,
    ) {
        let frames = left.len();
        let mut before = *self;
        let mut start = 0;
        while start < frames {
            let n = FADE_CHUNK.min(frames - start);
            let mut l_old = [0.0f32; FADE_CHUNK];
            let mut r_old = [0.0f32; FADE_CHUNK];
            let l = &mut left[start..start + n];
            l_old[..n].copy_from_slice(l);
            let mut r = right.as_deref_mut().map(|r| &mut r[start..start + n]);
            if let Some(r) = r.as_deref() {
                r_old[..n].copy_from_slice(r);
            }
            let has_right = r.is_some();
            let k = key.part(start, n);
            before.run(
                old,
                &mut l_old[..n],
                has_right.then_some(&mut r_old[..n]),
                k,
            );
            self.run(new, l, r.as_deref_mut(), k);
            #[allow(clippy::cast_precision_loss, reason = "block length")]
            let step = 1.0 / frames as f32;
            for i in 0..n {
                #[allow(clippy::cast_precision_loss, reason = "block length")]
                let w = (start + i + 1) as f32 * step;
                l[i] = l_old[i] + (l[i] - l_old[i]) * w;
                if let Some(r) = r.as_deref_mut() {
                    r[i] = r_old[i] + (r[i] - r_old[i]) * w;
                }
            }
            start += n;
        }
    }

    fn run(
        &mut self,
        order: ConsoleOrder,
        left: &mut [f32],
        mut right: Option<&mut [f32]>,
        key: Key<'_>,
    ) {
        match order {
            ConsoleOrder::EqThenDyn => {
                self.eq(left, right.as_deref_mut());
                self.dynamics(left, right, key);
            }
            ConsoleOrder::DynThenEq => {
                self.dynamics(left, right.as_deref_mut(), key);
                self.eq(left, right);
            }
        }
    }

    fn eq(&mut self, left: &mut [f32], right: Option<&mut [f32]>) {
        for band in &mut self.bands {
            if !band.at_rest() {
                band.process(0, left);
            }
        }
        if let Some(right) = right {
            for band in &mut self.bands {
                if !band.at_rest() {
                    band.process(1, right);
                }
            }
        }
    }

    fn dynamics(&mut self, left: &mut [f32], mut right: Option<&mut [f32]>, key: Key<'_>) {
        let gate = !self.gate.idle();
        let comp = !self.comp.idle();
        if !gate && !comp {
            return;
        }
        for i in 0..left.len() {
            let r = right.as_deref().map_or(0.0, |r| r[i].abs());
            let peak = left[i].abs().max(r);
            let mut g = 1.0;
            if gate {
                g = self.gate.gain_for(peak);
            }
            if comp {
                // The compressor hears the gate's output, or the key when keyed.
                let level = if self.keyed { key.peak(i) } else { peak * g };
                g *= self.comp.gain_for(level);
            }
            left[i] *= g;
            if let Some(r) = right.as_deref_mut() {
                r[i] *= g;
            }
        }
    }
}

const _: () = assert!(CHANNELS >= 2, "the dynamics link two channels");

#[cfg(test)]
mod fast_math_tests {
    use super::{DB_PER_LOG2, db_to_gain, fast_exp2, fast_log2, gain_to_db};

    #[test]
    fn fast_log2_matches_log10_in_db_over_the_detector_range() {
        // From below the lowest knee start (-72 dB) to well over full scale.
        let mut x = 1e-5f32;
        let mut worst = 0.0f32;
        while x < 64.0 {
            worst = worst.max((DB_PER_LOG2 * fast_log2(x) - gain_to_db(x)).abs());
            x *= 1.000_3;
        }
        assert!(worst < 1e-4, "{worst} dB");
        assert!(fast_log2(1.0).abs() < 1e-7);
        assert!((fast_log2(0.5) + 1.0).abs() < 1e-6);
    }

    #[test]
    fn fast_exp2_matches_powf_in_db_over_the_reduction_range() {
        let mut db = 0.0f32;
        let mut worst = 0.0f32;
        while db < 120.0 {
            let fast = fast_exp2(-db / DB_PER_LOG2);
            worst = worst.max((gain_to_db(fast) - gain_to_db(db_to_gain(-db))).abs());
            db += 0.003;
        }
        assert!(worst < 1e-3, "{worst} dB");
        assert!((fast_exp2(0.0) - 1.0).abs() < 1e-7);
        assert!(fast_exp2(-1_000.0) > 0.0, "clamped, never zero or denormal");
    }
}
