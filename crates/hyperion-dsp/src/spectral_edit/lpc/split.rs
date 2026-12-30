//! Takes a click apart from the sound it was added to.
//!
//! Where a long click lies on a voice or a chord, inventing the sound under it anew costs more
//! than the click does. Here both parts are described and the samples are shared between them:
//! the sound follows its autoregressive model, the click is a second random process that starts
//! at a given sample, dies away and is either white or rings at one pitch. For one such shape
//! the best click is the solution of a banded system; which shape it is, the likelihood of the
//! samples decides (Godsill and Rayner, *Digital Audio Restoration*).

use core::f64::consts::TAU;
use core::ops::Range;

use fearless_simd::{Simd, dispatch};

use super::banded::Banded;
use super::{ArModel, dot};
use crate::ops;

/// Samples at the start of a ringing click that are free: they drive the ring.
const DRIVE: usize = 2;

/// The random process a click is taken for.
#[derive(Debug, Clone, Copy)]
struct Shape {
    /// Mean square of the first samples (of what drives them, with a ring).
    power: f64,
    /// Samples until the amplitude has fallen to `1 / e`.
    decay: f64,
    ring: Option<Ring>,
}

#[derive(Debug, Clone, Copy)]
struct Ring {
    /// Cycles per sample.
    pitch: f64,
    /// How far the click may stray from a pure ring: power of what drives it later on over
    /// that at the start.
    freedom: f64,
}

impl Shape {
    /// The neighbour of this shape in `direction`: up or down in power and decay, and with a
    /// ring in pitch and freedom, by the factors `steps`.
    fn neighbour(self, direction: usize, steps: &[f64; 4], longest: f64) -> Self {
        /// Highest pitch searched (20 kHz at 48 kHz).
        const TOP: f64 = 0.4167;
        let step = steps[direction / 2];
        let by = if direction.is_multiple_of(2) {
            step
        } else {
            1.0 / step
        };
        let mut next = self;
        match (direction / 2, &mut next.ring) {
            (0, _) => next.power *= by,
            (1, _) => next.decay = (self.decay * by).min(longest / 1.15),
            (2, Some(ring)) => ring.pitch = (ring.pitch * by).min(TOP),
            (_, Some(ring)) => ring.freedom = (ring.freedom * by).clamp(1e-8, 0.3),
            (_, None) => {}
        }
        next
    }
}

/// The system of one click, solved for one shape after another.
struct Splitter {
    /// Autocorrelation of the model's coefficients over the error power.
    ac: Vec<f64>,
    /// What the error with the click in it says about the click, over the error power.
    pull: Vec<f64>,
    /// Factor of the system of the shape solved last.
    system: Banded,
    /// Its solution, solved with that factor but not yet with the transposed one.
    half: Vec<f64>,
    /// Variance of what drives each sample of the click.
    drive: Vec<f64>,
    /// One over that; the [`DRIVE`] samples after the click have none.
    trust: Vec<f64>,
}

impl Splitter {
    /// For the `len` samples from `z[start]` on, in sound with the error level `level`.
    fn new(z: &[f64], start: usize, len: usize, ar: &ArModel, level: f64) -> Self {
        let w = ar.order() + 1;
        let power = level * level;
        let error = ar.error(z, start, (start + len + w - 1).min(z.len()));
        Self {
            ac: (0..w)
                .map(|lag| dot(&ar.fwd[..w - lag], &ar.fwd[lag..]) / power)
                .collect(),
            pull: (0..len)
                .map(|i| {
                    let e = &error[i.min(error.len())..(i + w).min(error.len())];
                    dot(&ar.fwd[..e.len()], e) / power
                })
                .collect(),
            system: Banded::new(len, w - 1),
            half: vec![0.0; len],
            drive: vec![0.0; len],
            trust: vec![0.0; len + DRIVE],
        }
    }

    /// The log-likelihood of the samples with the most likely click of `shape` over that
    /// without a click, `None` when the system cannot be solved. [`Self::click`] gives the
    /// click itself.
    fn solve(&mut self, shape: &Shape) -> Option<f64> {
        dispatch!(ops::level(), simd => self.solve_in(simd, shape))
    }

    #[inline(always)]
    fn solve_in<S: Simd>(&mut self, simd: S, shape: &Shape) -> Option<f64> {
        let len = self.half.len();
        let fall = (-2.0 / shape.decay).exp();
        let mut power = shape.power;
        // The ring as a recursion: c_t + c1 c_(t-1) + c2 c_(t-2) = drive.
        let (mut c1, mut c2) = (0.0, 0.0);
        if let Some(ring) = shape.ring {
            c1 = -2.0 * fall.sqrt() * (TAU * ring.pitch).cos();
            c2 = fall;
            power *= ring.freedom;
        }
        for (t, (d, trust)) in self.drive.iter_mut().zip(&mut self.trust).enumerate() {
            *d = 1e-14
                + match shape.ring {
                    None => power + 1e-6 * shape.power,
                    Some(_) if t < DRIVE => shape.power,
                    Some(_) => power,
                };
            *trust = 1.0 / *d;
            power *= fall;
        }
        for (k, trust) in self.trust.windows(1 + DRIVE).enumerate() {
            let (now, next, later) = (trust[0], trust[1], trust[2]);
            let column = self.system.set(k, &self.ac);
            column[0] += 1e-9 * self.ac[0] + now + c1 * c1 * next + c2 * c2 * later;
            column[1] += c1 * next + c1 * c2 * later;
            column[2] += c2 * later;
        }
        if self.system.factor(simd) < len {
            return None;
        }
        self.half.copy_from_slice(&self.pull);
        self.system.forward(simd, &mut self.half);
        let found = dot(&self.half, &self.half);
        // The sum of the logarithms, four samples at a time.
        let mut spread = 0.0;
        for (group, drive) in self.drive.chunks(4).enumerate() {
            let each = drive.iter().enumerate().map(|(i, drive)| {
                let root = self.system.diagonal(4 * group + i);
                drive * root * root
            });
            spread += each.product::<f64>().ln();
        }
        let gain = 0.5 * (found - spread);
        gain.is_finite().then_some(gain)
    }

    /// The most likely click of the shape solved last.
    fn click(&self) -> Vec<f64> {
        let mut click = self.half.clone();
        dispatch!(ops::level(), _simd => self.system.backward(&mut click));
        click
    }
}

/// The best shape of a search, and its click.
struct Found {
    gain: f64,
    shape: Shape,
    click: Vec<f64>,
}

/// The most likely click in `z[at]`, in sound with the model `ar` (of order 2 or more) and the
/// error level `level`. `size` is a guess of the amplitude of its first samples, `longest` the
/// length a click may have and `scale` the sample rate over 48 kHz. `None` when the sound
/// alone is as likely.
pub(super) fn most_likely_click(
    z: &[f64],
    at: Range<usize>,
    ar: &ArModel,
    level: f64,
    size: f64,
    longest: usize,
    scale: f64,
) -> Option<Vec<f64>> {
    /// Lowest pitch of a ring on the first look (700 Hz), and pitches per octave.
    const LOWEST: f64 = 700.0 / 48_000.0;
    const PER_OCTAVE: f64 = 6.0;
    let longest = longest as f64;
    let mut splitter = Splitter::new(z, at.start, at.len(), ar, level);
    let mut look = |shape: Shape, best: &mut Option<Found>| {
        if let Some(gain) = splitter.solve(&shape)
            && best.as_ref().is_none_or(|b| gain > b.gain)
        {
            *best = Some(Found {
                gain,
                shape,
                click: splitter.click(),
            });
        }
    };
    // The best of some shapes, then the best of its neighbours at ever smaller distance.
    let mut climb = |first: &mut dyn Iterator<Item = Shape>, directions: usize| {
        let mut best = None;
        for shape in first {
            look(shape, &mut best);
        }
        let mut steps = [4.0, 1.7, 1.06, 10.0];
        for _ in 0..6 {
            for direction in 0..directions {
                if let Some(Found { shape, .. }) = best {
                    look(shape.neighbour(direction, &steps, longest), &mut best);
                }
            }
            steps = steps.map(f64::sqrt);
        }
        best
    };
    let mut plain = [24.0, 6.0, 1.5].into_iter().flat_map(|share| {
        [1.0, 100.0].map(|more| Shape {
            power: more * size * size,
            decay: longest / share,
            ring: None,
        })
    });
    let white = climb(&mut plain, 4).filter(|w| w.gain > 0.0)?;
    let mut rings = (0..24u8).map(|k| Shape {
        power: white.shape.power,
        decay: longest / 4.0,
        ring: Some(Ring {
            pitch: LOWEST * (f64::from(k) / PER_OCTAVE).exp2() / scale,
            freedom: 1e-2,
        }),
    });
    let ringing = climb(&mut rings, 8).filter(|r| r.gain > white.gain);
    Some(ringing.unwrap_or(white).click)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::random::XorShift32;

    /// Three clicks of 3 ms, thirty times as loud as what drives the sound under them. The
    /// prototype leaves at most a seventeenth of the energy of each, whether the size it is
    /// told is right or a tenth of that.
    #[test]
    fn a_click_is_told_from_the_sound_under_it() {
        const LEN: usize = 144;
        const NOISE: f64 = 0.01;
        let mut r = XorShift32::new(7);
        let mut sound = vec![0.0f64; 1000];
        for t in 2..sound.len() {
            let drive = NOISE * f64::from(r.next_bipolar());
            sound[t] = 1.6 * sound[t - 1] - 0.8 * sound[t - 2] + drive;
        }
        let ar = ArModel::new(vec![1.0, -1.6, 0.8]);
        let level = NOISE / 3.0f64.sqrt();
        let energy = |v: &[f64]| dot(v, v);
        let click = |shape: &mut dyn FnMut(f64) -> f64| -> Vec<f64> {
            let times = (0..LEN).map(|t| t as f64);
            times.map(|t| 0.3 * (-t / 20.0).exp() * shape(t)).collect()
        };
        let ring = |hz: f64| move |t: f64| (TAU * hz / 48_000.0 * t).cos();
        let mut noise = XorShift32::new(8);
        for (name, click) in [
            ("high ring", click(&mut ring(4_000.0))),
            ("low ring", click(&mut ring(900.0))),
            ("noise", click(&mut |_| f64::from(noise.next_bipolar()))),
        ] {
            let mut z = sound.clone();
            for (z, c) in z[500..].iter_mut().zip(&click) {
                *z += c;
            }
            for size in [0.3, 0.03] {
                let found = most_likely_click(&z, 500..700, &ar, level, size, LEN, 1.0).unwrap();
                assert_eq!(found.len(), 200);
                let left: Vec<f64> = click.iter().zip(&found).map(|(a, b)| a - b).collect();
                let share = energy(&left) / energy(&click);
                assert!(share < 0.1, "{name}, size {size}: {share:.3} left");
            }
        }
        // Where there is none, none is found, or next to nothing.
        let found = most_likely_click(&sound, 500..700, &ar, level, 0.03, LEN, 1.0);
        assert!(found.is_none_or(|c| energy(&c) < 1e-4));
    }
}
