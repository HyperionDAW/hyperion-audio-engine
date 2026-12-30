//! Building blocks of the sound-design effects: an interpolating stereo delay line, a Hilbert
//! (90°) phase splitter, LFO shapes, musical note divisions and the equal-power pan used by the
//! legacy SoundDesign products.
//!
//! * [`HermiteDelay`]: circular stereo delay, 4-point Hermite (Catmull-Rom form) fractional reads,
//!   power-of-two buffer; allocation only in [`HermiteDelay::prepare`].
//! * [`HilbertPair`]: O. Niemitalo's 8th-order all-pass pair ("Hilbert transform" design notes),
//!   accurate to well under a degree from about 15 Hz to 0.47 fs.
//! * [`lfo_value`]: sine / triangle / square / saw up / saw down / random shapes with a smoothing
//!   amount.

use core::f64::consts::PI;

/// Stereo circular delay line with 4-point Hermite reads.
#[derive(Clone, Debug, Default)]
pub struct HermiteDelay {
    buffers: [Vec<f32>; 2],
    mask: usize,
    write: usize,
}

impl HermiteDelay {
    /// Creates an unprepared line.
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocates a line that can delay by up to `maximum_delay_samples`.
    pub fn prepare(&mut self, maximum_delay_samples: usize) {
        let mut size = 1usize;
        while size < maximum_delay_samples + 8 {
            size <<= 1;
        }
        self.buffers = [vec![0.0; size], vec![0.0; size]];
        self.mask = size - 1;
        self.write = 0;
    }

    /// `true` once [`prepare`](Self::prepare) has been called.
    pub fn is_prepared(&self) -> bool {
        self.mask > 0
    }

    /// Largest delay that can be read.
    pub fn capacity(&self) -> usize {
        self.mask.saturating_sub(4)
    }

    /// Clears the contents and rewinds the write position.
    pub fn clear(&mut self) {
        for b in &mut self.buffers {
            b.fill(0.0);
        }
        self.write = 0;
    }

    /// Writes one stereo frame.
    #[inline]
    pub fn push(&mut self, l: f32, r: f32) {
        if self.mask == 0 {
            return;
        }
        self.buffers[0][self.write] = l;
        self.buffers[1][self.write] = r;
        self.write = (self.write + 1) & self.mask;
    }

    /// Reads the sample written `delay` samples before the most recent push (`delay >= 1`,
    /// clamped to the capacity).
    ///
    /// Between one and two samples the cubic asks for one sample more than has been written;
    /// the newest one stands in for it, so nothing old from the far end of the ring is heard.
    #[inline]
    pub fn read(&self, channel: usize, delay: f64) -> f32 {
        if self.mask == 0 {
            return 0.0;
        }
        let delay = delay.clamp(1.0, self.capacity() as f64);
        let position = self.write as f64 - delay;
        let base = position.floor();
        let f = (position - base) as f32;
        let i = base as i64;
        let last = if delay > 1.0 && delay < 2.0 {
            i + 1
        } else {
            i + 2
        };
        self.hermite(channel, i, last, f)
    }

    /// Reads at an absolute (unwrapped) position with linear interpolation (slice playback).
    #[inline]
    pub fn at(&self, channel: usize, absolute: f64) -> f32 {
        if self.mask == 0 {
            return 0.0;
        }
        let b = &self.buffers[channel & 1];
        let base = absolute.floor();
        let f = (absolute - base) as f32;
        let i = base as i64;
        let a = b[(i & self.mask as i64) as usize];
        let c = b[((i + 1) & self.mask as i64) as usize];
        a + (c - a) * f
    }

    /// Current write position.
    pub fn write_position(&self) -> usize {
        self.write
    }

    /// The cubic through the samples at `i - 1`, `i`, `i + 1` and `last`, at `i + f`.
    #[inline]
    fn hermite(&self, channel: usize, i: i64, last: i64, f: f32) -> f32 {
        let b = &self.buffers[channel & 1];
        let m = self.mask as i64;
        let xm1 = b[((i - 1) & m) as usize];
        let x0 = b[(i & m) as usize];
        let x1 = b[((i + 1) & m) as usize];
        let x2 = b[(last & m) as usize];
        let c1 = 0.5 * (x1 - xm1);
        let c2 = xm1 - 2.5 * x0 + 2.0 * x1 - 0.5 * x2;
        let c3 = 0.5 * (x2 - xm1) + 1.5 * (x0 - x1);
        ((c3 * f + c2) * f + c1) * f + x0
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Stage {
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

impl Stage {
    #[inline]
    fn process(&mut self, x: f64, c: f64) -> f64 {
        let y = c * (x + self.y2) - self.x2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// 90° phase splitter: returns an in-phase and a quadrature version of the input (the in-phase
/// path carries one sample of delay so the pair is exactly 90° apart).
#[derive(Clone, Copy, Debug, Default)]
pub struct HilbertPair {
    a: [Stage; 4],
    b: [Stage; 4],
    delayed: f64,
}

/// All-pass coefficients of the in-phase branch, squared before use. This table and [`KB`] are
/// the published pair of O. Niemitalo's "Hilbert transform" design notes.
const KA: [f64; 4] = [
    0.692_387_8,
    0.936_065_432_295_9,
    0.988_229_522_686_0,
    0.998_748_845_273_7,
];
/// All-pass coefficients of the quadrature branch (see [`KA`]).
const KB: [f64; 4] = [
    0.402_192_116_242_6,
    0.856_171_088_242_0,
    0.972_290_954_565_1,
    0.995_288_479_127_8,
];

impl HilbertPair {
    /// Creates a cleared pair.
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears the state.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Returns `(in_phase, quadrature)`.
    #[inline]
    pub fn process(&mut self, x: f32) -> (f32, f32) {
        let (mut i, mut q) = (f64::from(x), f64::from(x));
        for s in 0..4 {
            i = self.a[s].process(i, KA[s] * KA[s]);
        }
        for s in 0..4 {
            q = self.b[s].process(q, KB[s] * KB[s]);
        }
        let in_phase = self.delayed;
        self.delayed = i;
        (in_phase as f32, q as f32)
    }
}

/// Names of the LFO shapes in parameter order.
pub const LFO_SHAPE_NAMES: [&str; 6] =
    ["Sine", "Triangle", "Square", "Saw Up", "Saw Down", "Random"];

/// Bipolar (-1..1) value of an LFO shape at `phase` (any real; the fraction is used). `smooth`
/// (0..1) rounds the hard edges; `held` / `next` are the sample-and-hold values of shape 5.
pub fn lfo_value(shape: i32, phase: f64, smooth: f32, held: f32, next: f32) -> f32 {
    let phase = phase - phase.floor();
    let p = phase as f32;
    let tri = 1.0 - 4.0 * (p - 0.5).abs();
    match shape {
        1 => tri,
        2 => {
            let edge = (smooth * 0.25).max(0.001);
            let s = (core::f32::consts::TAU * p).sin();
            (s / edge).clamp(-1.0, 1.0)
        }
        3 => {
            let saw = 2.0 * p - 1.0;
            if smooth <= 0.0 {
                saw
            } else {
                saw + (tri - saw) * smooth * 0.6
            }
        }
        4 => {
            let saw = 1.0 - 2.0 * p;
            if smooth <= 0.0 {
                saw
            } else {
                saw + (tri - saw) * smooth * 0.6
            }
        }
        5 => {
            if smooth <= 0.0 {
                held
            } else {
                let t = ((p - (1.0 - smooth)) / smooth.max(0.001)).clamp(0.0, 1.0);
                let w = 0.5 - 0.5 * (core::f64::consts::PI as f32 * t).cos();
                held + (next - held) * w
            }
        }
        _ => (core::f32::consts::TAU * p).sin(),
    }
}

/// Names of the note divisions in parameter order.
pub const DIVISION_NAMES: [&str; 16] = [
    "1/1", "1/2", "1/2.", "1/2T", "1/4", "1/4.", "1/4T", "1/8", "1/8.", "1/8T", "1/16", "1/16.",
    "1/16T", "1/32", "1/32T", "1/64",
];

/// Length of a note division in beats (quarter notes).
pub fn division_beats(index: i32) -> f64 {
    const BEATS: [f64; 16] = [
        4.0,
        2.0,
        3.0,
        4.0 / 3.0,
        1.0,
        1.5,
        2.0 / 3.0,
        0.5,
        0.75,
        1.0 / 3.0,
        0.25,
        0.375,
        1.0 / 6.0,
        0.125,
        1.0 / 12.0,
        0.0625,
    ];
    BEATS[index.clamp(0, 15) as usize]
}

/// Index of the division closest (in octaves) to `beats`.
pub fn nearest_division(beats: f64) -> i32 {
    let mut best = 0;
    let mut best_err = 1.0e9;
    for i in 0..16 {
        let err = (division_beats(i) / beats.max(1.0e-6)).log2().abs();
        if err < best_err {
            best_err = err;
            best = i;
        }
    }
    best
}

/// Equal-power pan gains for `pan` in -1..1 (centre = `sqrt(2)·cos(π/4)` = 1 on both sides).
pub fn equal_power_pan(pan: f32) -> (f32, f32) {
    let angle = (pan.clamp(-1.0, 1.0) + 1.0) * 0.25 * core::f32::consts::PI;
    (
        angle.cos() * core::f32::consts::SQRT_2,
        angle.sin() * core::f32::consts::SQRT_2,
    )
}

/// Tone-control one-pole low-pass / high-pass pair (two channels).
#[derive(Clone, Copy, Debug)]
pub struct ToneOnePole {
    coefficient: f32,
    state: [f32; 2],
}

impl Default for ToneOnePole {
    fn default() -> Self {
        Self {
            coefficient: 1.0,
            state: [0.0; 2],
        }
    }
}

impl ToneOnePole {
    /// Sets the corner frequency (clamped to `5 Hz ..= 0.49 fs`).
    pub fn set_lowpass(&mut self, hz: f32, sample_rate: f64) {
        let hz = hz.clamp(5.0, (sample_rate * 0.49) as f32);
        self.coefficient = 1.0 - (-(2.0 * PI) as f32 * hz / sample_rate as f32).exp();
    }

    /// Clears the state.
    pub fn reset(&mut self) {
        self.state = [0.0; 2];
    }

    /// Low-pass of channel `c` (0/1).
    #[inline]
    pub fn lowpass(&mut self, x: f32, c: usize) -> f32 {
        let s = &mut self.state[c & 1];
        *s += (x - *s) * self.coefficient;
        *s
    }

    /// High-pass of channel `c` (0/1).
    #[inline]
    pub fn highpass(&mut self, x: f32, c: usize) -> f32 {
        x - self.lowpass(x, c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_reads_integer_and_fractional_positions() {
        let mut d = HermiteDelay::new();
        d.prepare(100);
        assert!(d.is_prepared() && d.capacity() >= 100);
        for i in 0..50 {
            d.push(i as f32, -(i as f32));
        }
        // Most recent push is 49; delay 1 returns the sample before write = 49.
        assert_eq!(d.read(0, 1.0), 49.0);
        assert_eq!(d.read(1, 10.0), -40.0);
        // A ramp is reproduced exactly by the cubic at fractional positions.
        assert!((d.read(0, 10.5) - 39.5).abs() < 1e-4);
        assert_eq!(d.read(0, 0.2), 49.0); // clamped to 1
        d.clear();
        assert_eq!(d.read(0, 5.0), 0.0);
        assert!((HermiteDelay::new().read(0, 3.0)).abs() == 0.0);
    }

    /// Loud material fills the whole ring, then something quiet follows. The shortest reads
    /// hold nothing of the loud past: silence reads as silence, a level as that level, and a
    /// slow tone stays next to its own samples. The other positions of the ring are untouched
    /// by the rule: from two samples on the cubic is the one it always was.
    #[test]
    #[allow(clippy::float_cmp, reason = "exact values")]
    fn the_shortest_reads_hold_nothing_of_the_old_material() {
        const DELAYS: [f64; 7] = [1.0, 1.01, 1.25, 1.5, 1.99, 2.0, 2.5];
        // Every place of the write position in the ring, the wrap included.
        for extra in 0..40usize {
            let mut d = HermiteDelay::new();
            d.prepare(20);
            let ring = d.mask + 1;
            for k in 0..ring + extra {
                let loud = if k % 2 == 0 { 1.0 } else { -1.0 };
                d.push(loud, 1.0);
            }
            // Four new samples: all that a read of up to 2.5 samples may use.
            for _ in 0..4 {
                d.push(0.0, 0.25);
            }
            for delay in DELAYS {
                assert_eq!(d.read(0, delay), 0.0, "silence at {delay}, {extra}");
                assert_eq!(d.read(1, delay), 0.25, "a level at {delay}, {extra}");
            }
        }
        // A steady 100 Hz tone behind the loud material.
        let mut d = HermiteDelay::new();
        d.prepare(100);
        for _ in 0..500 {
            d.push(1.0, -1.0);
        }
        let tone = |t: f64| 0.1 * (2.0 * PI * 100.0 * t / 48_000.0).sin();
        for k in 0..100 {
            let x = tone(f64::from(k)) as f32;
            d.push(x, -x);
            if k < 4 {
                continue;
            }
            for delay in DELAYS {
                let expected = tone(f64::from(k) + 1.0 - delay) as f32;
                for (c, expected) in [(0, expected), (1, -expected)] {
                    let error = (d.read(c, delay) - expected).abs();
                    assert!(error < 2.0e-4, "tone at {delay}, sample {k}: {error}");
                }
            }
        }
    }

    /// The rule for the shortest reads changes no other read by a bit.
    #[test]
    fn reads_outside_one_to_two_samples_keep_the_plain_cubic() {
        let mut d = HermiteDelay::new();
        d.prepare(60);
        let mut x = 0.37f32;
        for _ in 0..200 {
            x = 3.9 * x * (1.0 - x);
            d.push(x - 0.5, 0.5 - x);
            for delay in [1.0, 2.0, 2.000_1, 2.5, 3.0, 17.3, 59.9, 60.0] {
                let position = d.write_position() as f64 - delay;
                let base = position.floor();
                let i = base as i64;
                let plain = d.hermite(0, i, i + 2, (position - base) as f32);
                assert_eq!(d.read(0, delay).to_bits(), plain.to_bits(), "{delay}");
            }
        }
    }

    #[test]
    fn absolute_reads_interpolate_linearly() {
        let mut d = HermiteDelay::new();
        d.prepare(32);
        for i in 0..20 {
            d.push(i as f32, 0.0);
        }
        assert!((d.at(0, 5.5) - 5.5).abs() < 1e-6);
    }

    #[test]
    fn hilbert_pair_is_ninety_degrees_across_the_band() {
        for hz in [100.0f64, 1000.0, 5000.0, 15000.0] {
            let sr = 48000.0;
            let mut h = HilbertPair::new();
            let (mut ii, mut qq, mut iq) = (0.0f64, 0.0f64, 0.0f64);
            let n = 24000;
            for k in 0..n {
                let x = (2.0 * PI * hz * k as f64 / sr).sin() as f32;
                let (i, q) = h.process(x);
                if k > 4000 {
                    ii += f64::from(i) * f64::from(i);
                    qq += f64::from(q) * f64::from(q);
                    iq += f64::from(i) * f64::from(q);
                }
            }
            // equal magnitude, zero correlation (quadrature)
            assert!((ii / qq - 1.0).abs() < 0.02, "{hz}: {}", ii / qq);
            assert!(
                (iq / (ii * qq).sqrt()).abs() < 0.02,
                "{hz}: {}",
                iq / (ii * qq).sqrt()
            );
        }
    }

    #[test]
    fn lfo_shapes_have_expected_extremes() {
        assert!((lfo_value(0, 0.25, 0.0, 0.0, 0.0) - 1.0).abs() < 1e-6);
        assert!((lfo_value(1, 0.5, 0.0, 0.0, 0.0) - 1.0).abs() < 1e-6);
        assert!((lfo_value(1, 0.0, 0.0, 0.0, 0.0) + 1.0).abs() < 1e-6);
        assert_eq!(lfo_value(2, 0.25, 0.0, 0.0, 0.0), 1.0);
        assert_eq!(lfo_value(2, 0.75, 0.0, 0.0, 0.0), -1.0);
        assert!((lfo_value(3, 0.0, 0.0, 0.0, 0.0) + 1.0).abs() < 1e-6);
        assert!((lfo_value(4, 0.0, 0.0, 0.0, 0.0) - 1.0).abs() < 1e-6);
        assert_eq!(lfo_value(5, 0.3, 0.0, 0.7, -0.2), 0.7);
        assert!((lfo_value(5, 0.999, 1.0, 0.7, -0.2) - (-0.2)).abs() < 0.05);
        assert!((lfo_value(0, 1.25, 0.0, 0.0, 0.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn divisions_and_pan() {
        assert_eq!(division_beats(4), 1.0);
        assert_eq!(division_beats(99), 0.0625);
        assert_eq!(nearest_division(0.5), 7);
        assert_eq!(nearest_division(1.0), 4);
        assert_eq!(DIVISION_NAMES[7], "1/8");
        let (l, r) = equal_power_pan(0.0);
        assert!((l - 1.0).abs() < 1e-6 && (r - 1.0).abs() < 1e-6);
        let (l, r) = equal_power_pan(-1.0);
        assert!((l - core::f32::consts::SQRT_2).abs() < 1e-6 && r.abs() < 1e-6);
    }

    #[test]
    fn tone_one_pole_splits_signal() {
        let mut p = ToneOnePole::default();
        p.set_lowpass(1000.0, 48000.0);
        let mut last = 0.0;
        for _ in 0..4800 {
            last = p.lowpass(1.0, 0);
        }
        assert!((last - 1.0).abs() < 1e-3);
        assert!(p.highpass(1.0, 0).abs() < 0.1);
    }
}
