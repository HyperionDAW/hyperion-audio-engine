//! Linear-phase equaliser engine: applies the *magnitude* of a chain of biquad bands without
//! their phase shift, at the price of a fixed delay.
//!
//! # Method
//! The magnitudes of the bands are evaluated on the bins of a long FFT and multiplied together.
//! A spectrum of real, non-negative numbers belongs to an impulse response that is symmetric
//! around time zero, so it moves no frequency against another. That response is cut to
//! `±HALF` taps with a raised-cosine taper over its outer quarter and applied by overlap-save
//! convolution. The symmetric response needs `HALF` samples of the future, which is where most
//! of the reported delay comes from; the rest is the block size of the convolution.
//!
//! Every band may work on left and right, on the mid or on the side signal, so a bin is in
//! general a real 2x2 matrix. The cheap forms (untouched, one curve for both channels, one curve
//! per channel) are recognised and handled without the full matrix. An untouched spectrum copies
//! the delayed input, bit for bit.
//!
//! # Time
//! The caller hands over the state of the bands at every hop boundary. The hop of the output
//! that lies between two boundaries is a linear crossfade between the filters of those two
//! boundaries, so moving bands (automation, dynamics) follow with the resolution of one hop
//! (21 ms at 48 kHz) and stay aligned with the sound that moved them.
//!
//! All work is done in the audio call in small, fixed portions (one per slot of a hop), so the
//! result is the same for every host block size and for real-time and offline rendering. Nothing
//! allocates after [`LinearPhaseEq::new`].
//!
//! Own derivation from the definition of the discrete Fourier transform and the published RBJ
//! biquad magnitudes; no other implementation was consulted.

use std::sync::{Arc, OnceLock};

use realfft::num_complex::Complex;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};

use crate::biquad::BiquadCoeffs;

/// Bands one engine can chain.
pub const MAX_BANDS: usize = 8;

/// Hop, taps on each side of the centre, FFT and slot sizes at 44.1/48 kHz.
const HOP: usize = 1024;
const HALF: usize = 4 * HOP;
const FFT: usize = 2 * HALF + HOP;
const SLOT: usize = 64;
/// Hops an FFT window spans.
const WINDOW_HOPS: usize = FFT / HOP;
/// Hops between a boundary and the output that needs its filter, minus the design's lead.
const SNAPSHOTS: usize = 4;

/// Index of the left, right, mid and side curves in [`ZeroPhaseBand::sections`].
const LEFT: usize = 0;
const RIGHT: usize = 1;
const MID: usize = 2;
const SIDE: usize = 3;

/// One band as the engine sees it: a biquad section per signal path, cascaded `stages` times.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ZeroPhaseBand {
    /// Sections of the left, right, mid and side path.
    pub sections: [BiquadCoeffs; 4],
    /// How often the section is cascaded (1..=4).
    pub stages: i32,
    /// Weights of the stereo, mid and side placement.
    pub weights: [f32; 3],
    /// How much of the band is heard (0 = off, 1 = on).
    pub amount: f32,
}

impl ZeroPhaseBand {
    /// A band that is switched off.
    pub const OFF: Self = Self {
        sections: [BiquadCoeffs::IDENTITY; 4],
        stages: 1,
        weights: [1.0, 0.0, 0.0],
        amount: 0.0,
    };

    /// Whether the band changes anything.
    fn acts(&self) -> bool {
        self.amount > 0.0
            && self
                .sections
                .iter()
                .any(|c| c.b0 != 1.0 || c.b1 != c.a1 || c.b2 != c.a2)
    }
}

/// The bands at one hop boundary.
pub type BandSet = [ZeroPhaseBand; MAX_BANDS];

/// `|H|²` of a biquad as a ratio of two quadratics in `φ = sin²(ω/2)`.
#[derive(Debug, Clone, Copy)]
struct Power {
    numerator: [f64; 3],
    denominator: [f64; 3],
    stages: i32,
}

impl Power {
    fn new(c: &BiquadCoeffs, stages: i32) -> Self {
        // |x0 + x1 z⁻¹ + x2 z⁻²|² on the unit circle, with cos ω = 1 - 2φ.
        let quadratic = |x0: f64, x1: f64, x2: f64| {
            let sum = x0 + x1 + x2;
            [
                sum * sum,
                -4.0 * (x0 * x1 + 4.0 * x0 * x2 + x1 * x2),
                16.0 * x0 * x2,
            ]
        };
        Self {
            numerator: quadratic(c.b0, c.b1, c.b2),
            denominator: quadratic(1.0, c.a1, c.a2),
            stages: stages.clamp(1, 4),
        }
    }

    #[inline]
    fn magnitude(&self, phi: f64) -> f32 {
        let at = |q: &[f64; 3]| q[0] + phi * (q[1] + phi * q[2]);
        let ratio = (at(&self.numerator).max(0.0) / at(&self.denominator).max(1.0e-30)).min(1.0e12);
        let magnitude = match self.stages {
            1 => ratio.sqrt(),
            2 => ratio,
            3 => ratio * ratio.sqrt(),
            _ => ratio * ratio,
        };
        magnitude as f32
    }
}

/// Which parts of the 2x2 matrix a spectrum uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// The input, untouched.
    Untouched,
    /// One curve for every channel (part 0).
    Common,
    /// One curve per channel (parts 0 and 3).
    PerChannel,
    /// Left and right mix (all four parts, row by row).
    Matrix,
}

impl Shape {
    fn of(bands: &BandSet, stereo: bool) -> Self {
        let mut shape = Self::Untouched;
        for band in bands.iter().filter(|b| b.acts()) {
            let needed = if !stereo {
                Self::Common
            } else if band.weights[1] > 0.0 || band.weights[2] > 0.0 {
                Self::Matrix
            } else if band.sections[LEFT] == band.sections[RIGHT] {
                Self::Common
            } else {
                Self::PerChannel
            };
            shape = match (shape, needed) {
                (Self::Matrix, _) | (_, Self::Matrix) => Self::Matrix,
                (Self::PerChannel, _) | (_, Self::PerChannel) => Self::PerChannel,
                _ => Self::Common,
            };
        }
        shape
    }

    const fn uses(self, part: usize) -> bool {
        match self {
            Self::Untouched => false,
            Self::Common => part == 0,
            Self::PerChannel => part == 0 || part == 3,
            Self::Matrix => true,
        }
    }
}

#[derive(Debug)]
struct Spectrum {
    shape: Shape,
    parts: [Vec<f32>; 4],
}

/// Transforms and tables of one size; shared by every engine of that size.
struct Tables {
    forward: Arc<dyn RealToComplex<f32>>,
    inverse: Arc<dyn ComplexToReal<f32>>,
    /// `sin²(ω/2)` of every bin.
    phi: Vec<f64>,
    /// Taper of the taps `0..=half`, including the scale of the three transforms.
    taper: Vec<f32>,
}

impl Tables {
    fn new(scale: usize) -> Self {
        let fft = FFT * scale;
        let half = HALF * scale;
        let mut planner = RealFftPlanner::<f32>::new();
        let normalise = 1.0 / (fft as f64 * fft as f64);
        let flat = half - half / 4;
        Self {
            forward: planner.plan_fft_forward(fft),
            inverse: planner.plan_fft_inverse(fft),
            phi: (0..=fft / 2)
                .map(|k| {
                    (core::f64::consts::PI * k as f64 / fft as f64)
                        .sin()
                        .powi(2)
                })
                .collect(),
            taper: (0..=half)
                .map(|n| {
                    let past = n.saturating_sub(flat) as f64 / (half - flat) as f64;
                    let gain = (core::f64::consts::FRAC_PI_2 * past).cos().powi(2);
                    (gain * normalise) as f32
                })
                .collect(),
        }
    }

    fn shared(scale: usize) -> Arc<Self> {
        static TABLES: [OnceLock<Arc<Tables>>; 4] = [const { OnceLock::new() }; 4];
        let index = scale.trailing_zeros() as usize;
        match TABLES.get(index) {
            Some(cell) => Arc::clone(cell.get_or_init(|| Arc::new(Self::new(scale)))),
            None => Arc::new(Self::new(scale)),
        }
    }
}

/// The engine; see the module documentation.
pub struct LinearPhaseEq {
    tables: Arc<Tables>,
    stereo: bool,
    hop: usize,
    half: usize,
    fft: usize,
    slot: usize,
    latency: usize,
    /// Last `fft` input samples per channel.
    input: [Vec<f32>; 2],
    /// Filtered output of two hops per channel.
    output: [Vec<f32>; 2],
    /// Next index to write in `input`, to read in `output`.
    write: usize,
    read: usize,
    /// Samples into the current slot and slots into the current hop.
    slot_fill: usize,
    slot_index: usize,
    /// Hop boundaries passed, modulo twice the window.
    boundary: usize,
    snapshots: [BandSet; SNAPSHOTS],
    newest: usize,
    designed: Option<BandSet>,
    designing: bool,
    /// Filter of the older boundary (`spectra[current]`) and, when it differs, of the newer.
    spectra: [Spectrum; 2],
    current: usize,
    pending: bool,
    /// Input spectra of the current window.
    bins: [Vec<Complex<f32>>; 2],
    work_bins: Vec<Complex<f32>>,
    work_time: Vec<f32>,
    scratch: Vec<Complex<f32>>,
}

impl core::fmt::Debug for LinearPhaseEq {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LinearPhaseEq")
            .field("fft", &self.fft)
            .field("latency", &self.latency)
            .finish_non_exhaustive()
    }
}

/// Size factor for a sample rate: the filter keeps its length in milliseconds.
fn scale_for(sample_rate: f64) -> usize {
    if sample_rate <= 50_000.0 {
        1
    } else if sample_rate <= 100_000.0 {
        2
    } else if sample_rate <= 200_000.0 {
        4
    } else {
        8
    }
}

impl LinearPhaseEq {
    /// The delay at `sample_rate` in samples.
    #[must_use]
    pub fn latency_at(sample_rate: f64) -> usize {
        (HALF + HOP + 4 * SLOT) * scale_for(sample_rate)
    }

    /// Allocates an engine for one or two channels.
    #[must_use]
    pub fn new(sample_rate: f64, stereo: bool) -> Self {
        let scale = scale_for(sample_rate);
        let tables = Tables::shared(scale);
        let (hop, half, fft) = (HOP * scale, HALF * scale, FFT * scale);
        let bins = fft / 2 + 1;
        let second = |n: usize| if stereo { n } else { 0 };
        let spectrum = || Spectrum {
            shape: Shape::Untouched,
            parts: [
                vec![0.0; bins],
                vec![0.0; second(bins)],
                vec![0.0; second(bins)],
                vec![0.0; second(bins)],
            ],
        };
        let zero = Complex::new(0.0, 0.0);
        let scratch = tables
            .forward
            .get_scratch_len()
            .max(tables.inverse.get_scratch_len());
        let mut engine = Self {
            stereo,
            hop,
            half,
            fft,
            slot: SLOT * scale,
            latency: Self::latency_at(sample_rate),
            input: [vec![0.0; fft], vec![0.0; second(fft)]],
            output: [vec![0.0; 2 * hop], vec![0.0; second(2 * hop)]],
            write: 0,
            read: 0,
            slot_fill: 0,
            slot_index: 0,
            boundary: 0,
            snapshots: [[ZeroPhaseBand::OFF; MAX_BANDS]; SNAPSHOTS],
            newest: 0,
            designed: None,
            designing: false,
            spectra: [spectrum(), spectrum()],
            current: 0,
            pending: false,
            bins: [vec![zero; bins], vec![zero; second(bins)]],
            work_bins: vec![zero; bins],
            work_time: vec![0.0; fft],
            scratch: vec![zero; scratch],
            tables,
        };
        engine.restart(&[ZeroPhaseBand::OFF; MAX_BANDS]);
        engine
    }

    /// The delay in samples.
    #[must_use]
    pub fn latency(&self) -> usize {
        self.latency
    }

    /// Samples after the end of the input until the output is silent (delay included).
    #[must_use]
    pub fn tail(&self) -> usize {
        self.latency + self.half
    }

    /// Starts again from silence with these bands. Real-time safe (clears the buffers).
    pub fn restart(&mut self, bands: &BandSet) {
        for buffer in self.input.iter_mut().chain(&mut self.output) {
            buffer.fill(0.0);
        }
        self.write = 0;
        // Output time -latency, modulo the two hops of the output ring.
        self.read = self.hop - 4 * self.slot;
        self.slot_fill = 0;
        // No window has been transformed yet, so the slots of the first hop have no work.
        self.slot_index = usize::MAX;
        self.boundary = 0;
        self.snapshots = [*bands; SNAPSHOTS];
        self.newest = 0;
        self.designed = None;
        self.designing = false;
        for spectrum in &mut self.spectra {
            spectrum.shape = Shape::Untouched;
        }
        self.current = 0;
        self.pending = false;
    }

    /// How many samples the next [`process`](Self::process) may take.
    #[must_use]
    pub fn room(&self) -> usize {
        self.slot - self.slot_fill
    }

    /// Takes at most [`room`](Self::room) input samples and writes as many delayed samples: the
    /// untouched input to `dry` and the filtered one to `wet`. All slices have the length of
    /// `left`; the second channel is ignored by a mono engine. `bands` is asked for the state of
    /// the bands after these samples when they complete a hop.
    pub fn process(
        &mut self,
        left: &[f32],
        right: &[f32],
        dry: [&mut [f32]; 2],
        wet: [&mut [f32]; 2],
        bands: impl FnOnce() -> BandSet,
    ) {
        let n = left.len().min(self.room());
        let channels = if self.stereo { 2 } else { 1 };
        let sources = [left, right];
        for (channel, (dry, wet)) in dry.into_iter().zip(wet).enumerate().take(channels) {
            let (input, output) = (&mut self.input[channel], &self.output[channel]);
            let mut write = self.write;
            let mut delayed = (self.write + self.fft - self.latency) % self.fft;
            let mut read = self.read;
            for ((&x, dry), wet) in sources[channel][..n].iter().zip(dry).zip(wet) {
                input[write] = if x.is_finite() { x } else { 0.0 };
                *dry = input[delayed];
                *wet = output[read];
                write += 1;
                delayed += 1;
                read += 1;
                if write == self.fft {
                    write = 0;
                }
                if delayed == self.fft {
                    delayed = 0;
                }
                if read == output.len() {
                    read = 0;
                }
            }
        }
        self.write = (self.write + n) % self.fft;
        self.read = (self.read + n) % (2 * self.hop);
        self.slot_fill += n;
        if self.slot_fill < self.slot {
            return;
        }
        self.slot_fill = 0;
        if self.write.is_multiple_of(self.hop) {
            self.boundary = (self.boundary + 1) % (2 * WINDOW_HOPS);
            self.newest = (self.newest + 1) % SNAPSHOTS;
            self.snapshots[self.newest] = bands();
            self.slot_index = 0;
        } else if self.slot_index != usize::MAX {
            self.slot_index += 1;
        }
        self.work();
    }

    /// The portion of work of the current slot.
    fn work(&mut self) {
        match self.slot_index {
            0 => self.transform_window(),
            1 => self.filter(self.current, false),
            2 if self.pending => {
                self.pending = false;
                self.current = 1 - self.current;
                self.filter(self.current, true);
            }
            slot @ 3..=7 => {
                if slot == 3 {
                    self.begin_design();
                }
                if self.designing {
                    self.design_magnitudes(slot - 3, 5);
                }
            }
            slot @ 8..=11 if self.designing => {
                self.finish_part(slot - 8);
                if slot == 11 {
                    self.designing = false;
                    self.pending = true;
                }
            }
            _ => {}
        }
    }

    /// Spectra of the last `fft` input samples.
    fn transform_window(&mut self) {
        for channel in 0..if self.stereo { 2 } else { 1 } {
            let (newer, older) = self.input[channel].split_at(self.write);
            self.work_time[..older.len()].copy_from_slice(older);
            self.work_time[older.len()..].copy_from_slice(newer);
            // Lengths are fixed at construction, so the transforms cannot fail.
            let _ = self.tables.forward.process_with_scratch(
                &mut self.work_time,
                &mut self.bins[channel],
                &mut self.scratch,
            );
        }
    }

    /// Filters the middle hop of the window with `spectra[index]` into the output ring;
    /// `fade` crossfades from what is there instead of replacing it.
    fn filter(&mut self, index: usize, fade: bool) {
        let hop = self.hop;
        // The hop of output time (boundary - 5) * hop, modulo two hops.
        let start = if self.boundary % 2 == 1 { 0 } else { hop };
        // Where the window started when it was transformed.
        let window = (self.boundary % WINDOW_HOPS) * hop;
        let centre = (window + self.half) % self.fft;
        let step = 1.0 / hop as f32;
        let shape = self.spectra[index].shape;
        for channel in 0..if self.stereo { 2 } else { 1 } {
            let filtered = if shape == Shape::Untouched {
                &self.input[channel][centre..centre + hop]
            } else {
                let parts = &self.spectra[index].parts;
                match shape {
                    Shape::Matrix => {
                        let row = 2 * channel;
                        let pairs = self.bins[0].iter().zip(&self.bins[1]);
                        let gains = parts[row].iter().zip(&parts[row + 1]);
                        for ((y, (l, r)), (a, b)) in self.work_bins.iter_mut().zip(pairs).zip(gains)
                        {
                            *y = l * a + r * b;
                        }
                    }
                    _ => {
                        let part = if shape == Shape::PerChannel {
                            3 * channel
                        } else {
                            0
                        };
                        let pairs = self.bins[channel].iter().zip(&parts[part]);
                        for (y, (x, gain)) in self.work_bins.iter_mut().zip(pairs) {
                            *y = x * gain;
                        }
                    }
                }
                self.transform_to_time();
                &self.work_time[self.half..self.half + hop]
            };
            let target = &mut self.output[channel][start..start + hop];
            if fade {
                for (i, (out, &new)) in target.iter_mut().zip(filtered).enumerate() {
                    *out += (new - *out) * (i as f32 * step);
                }
            } else {
                target.copy_from_slice(filtered);
            }
        }
    }

    /// `work_bins` to `work_time`.
    fn transform_to_time(&mut self) {
        // The first and the last bin of a real signal are real.
        if let Some(first) = self.work_bins.first_mut() {
            first.im = 0.0;
        }
        if let Some(last) = self.work_bins.last_mut() {
            last.im = 0.0;
        }
        let _ = self.tables.inverse.process_with_scratch(
            &mut self.work_bins,
            &mut self.work_time,
            &mut self.scratch,
        );
    }

    /// Decides whether the filter of the next boundary needs a design.
    fn begin_design(&mut self) {
        let bands = self.snapshots[(self.newest + 1) % SNAPSHOTS];
        if self.designed == Some(bands) {
            return;
        }
        self.designed = Some(bands);
        self.designing = true;
        self.spectra[1 - self.current].shape = Shape::of(&bands, self.stereo);
    }

    /// Multiplies the band curves over one of `portions` ranges of bins.
    fn design_magnitudes(&mut self, portion: usize, portions: usize) {
        let Some(bands) = &self.designed else { return };
        let count = self.tables.phi.len();
        let range = portion * count / portions..(portion + 1) * count / portions;
        let phi = &self.tables.phi[range.clone()];
        let spectrum = &mut self.spectra[1 - self.current];
        let shape = spectrum.shape;
        if shape == Shape::Untouched {
            return;
        }
        let [a, b, c, d] = &mut spectrum.parts;
        if shape != Shape::Matrix {
            for (part, curve) in [(LEFT, a), (RIGHT, d)] {
                if part == RIGHT && shape == Shape::Common {
                    continue;
                }
                let curve = &mut curve[range.clone()];
                curve.fill(1.0);
                for band in bands.iter().filter(|b| b.acts()) {
                    let power = Power::new(&band.sections[part], band.stages);
                    for (gain, &phi) in curve.iter_mut().zip(phi) {
                        *gain *= 1.0 + band.amount * (power.magnitude(phi) - 1.0);
                    }
                }
            }
            return;
        }
        let (a, b) = (&mut a[range.clone()], &mut b[range.clone()]);
        let (c, d) = (&mut c[range.clone()], &mut d[range]);
        a.fill(1.0);
        b.fill(0.0);
        c.fill(0.0);
        d.fill(1.0);
        for band in bands.iter().filter(|b| b.acts()) {
            let power = band.sections.map(|s| Power::new(&s, band.stages));
            let sum: f32 = band.weights.iter().sum();
            let [ws, wm, wd] = band.weights.map(|w| w / sum.max(1.0e-6));
            let amount = band.amount;
            for (i, &phi) in phi.iter().enumerate() {
                let mid = power[MID].magnitude(phi);
                let side = power[SIDE].magnitude(phi);
                // Mid and side placements in left/right terms: both keep the other half of the
                // signal as it is.
                let same = wm * (mid + 1.0) * 0.5 + wd * (1.0 + side) * 0.5;
                let cross = wm * (mid - 1.0) * 0.5 + wd * (1.0 - side) * 0.5;
                let ll = 1.0 + amount * (ws * power[LEFT].magnitude(phi) + same - 1.0);
                let rr = 1.0 + amount * (ws * power[RIGHT].magnitude(phi) + same - 1.0);
                let x = amount * cross;
                let (a0, b0, c0, d0) = (a[i], b[i], c[i], d[i]);
                a[i] = ll * a0 + x * c0;
                b[i] = ll * b0 + x * d0;
                c[i] = x * a0 + rr * c0;
                d[i] = x * b0 + rr * d0;
            }
        }
    }

    /// Turns the wanted magnitudes of one part into those of the tapered response.
    fn finish_part(&mut self, part: usize) {
        let next = 1 - self.current;
        if !self.spectra[next].shape.uses(part) {
            return;
        }
        for (bin, &gain) in self
            .work_bins
            .iter_mut()
            .zip(&self.spectra[next].parts[part])
        {
            *bin = Complex::new(gain, 0.0);
        }
        self.transform_to_time();
        let taper = &self.tables.taper;
        self.work_time[0] *= taper[0];
        for n in 1..=self.half {
            self.work_time[n] *= taper[n];
            self.work_time[self.fft - n] *= taper[n];
        }
        self.work_time[self.half + 1..self.fft - self.half].fill(0.0);
        let _ = self.tables.forward.process_with_scratch(
            &mut self.work_time,
            &mut self.work_bins,
            &mut self.scratch,
        );
        // The response is symmetric, so its spectrum is real.
        for (gain, bin) in self.spectra[next].parts[part]
            .iter_mut()
            .zip(&self.work_bins)
        {
            *gain = bin.re;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::biquad::BiquadShape;

    const RATE: f64 = 48_000.0;

    fn band(shape: BiquadShape, frequency: f32, gain: f32, q: f32, stages: i32) -> ZeroPhaseBand {
        ZeroPhaseBand {
            sections: [BiquadCoeffs::make(RATE, frequency, gain, q, shape); 4],
            stages,
            weights: [1.0, 0.0, 0.0],
            amount: 1.0,
        }
    }

    fn set(bands: &[ZeroPhaseBand]) -> BandSet {
        core::array::from_fn(|i| bands.get(i).copied().unwrap_or(ZeroPhaseBand::OFF))
    }

    /// Runs `left`/`right` through a fresh engine in blocks of `block`; returns dry and wet.
    fn render(
        bands: &BandSet,
        left: &[f32],
        right: Option<&[f32]>,
        block: usize,
    ) -> ([Vec<f32>; 2], [Vec<f32>; 2]) {
        let mut engine = LinearPhaseEq::new(RATE, right.is_some());
        engine.restart(bands);
        let right = right.unwrap_or(left);
        let empty = || [vec![0.0; left.len()], vec![0.0; left.len()]];
        let (mut dry, mut wet) = (empty(), empty());
        let mut at = 0;
        while at < left.len() {
            let to = left.len().min(at + block.min(engine.room()));
            let [dry_l, dry_r] = &mut dry;
            let [wet_l, wet_r] = &mut wet;
            engine.process(
                &left[at..to],
                &right[at..to],
                [&mut dry_l[at..to], &mut dry_r[at..to]],
                [&mut wet_l[at..to], &mut wet_r[at..to]],
                || *bands,
            );
            at = to;
        }
        (dry, wet)
    }

    fn noise(seed: u32, n: usize) -> Vec<f32> {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (f64::from(x) / f64::from(u32::MAX) - 0.5) as f32
            })
            .collect()
    }

    /// Response of a measured impulse response at `frequency` around `centre`: gain and phase.
    fn response(ir: &[f32], centre: usize, frequency: f64) -> (f64, f64) {
        let w = core::f64::consts::TAU * frequency / RATE;
        let (mut re, mut im) = (0.0, 0.0);
        for (n, &x) in ir.iter().enumerate() {
            let angle = w * (n as f64 - centre as f64);
            re += f64::from(x) * angle.cos();
            im -= f64::from(x) * angle.sin();
        }
        (re.hypot(im), im.atan2(re))
    }

    #[test]
    fn untouched_bands_delay_the_input_bit_for_bit() {
        let latency = LinearPhaseEq::latency_at(RATE);
        assert_eq!(latency, 5376);
        let (l, r) = (noise(1, 30_000), noise(2, 30_000));
        let flat = set(&[band(BiquadShape::from_index(0), 500.0, 0.0, 1.0, 1)]);
        let (dry, wet) = render(&flat, &l, Some(&r), 480);
        for (channel, input) in [l, r].iter().enumerate() {
            assert!(dry[channel][..latency].iter().all(|&x| x == 0.0));
            assert_eq!(dry[channel][latency..], input[..30_000 - latency]);
            assert_eq!(dry[channel], wet[channel]);
        }
    }

    #[test]
    fn magnitude_follows_the_bands_and_the_phase_stays_flat() {
        let bands = set(&[
            band(BiquadShape::from_index(3), 80.0, 0.0, 0.707, 2),
            band(BiquadShape::from_index(0), 1000.0, 9.0, 2.0, 1),
            band(BiquadShape::from_index(2), 8000.0, -6.0, 0.8, 1),
        ]);
        let latency = LinearPhaseEq::latency_at(RATE);
        // At several places of a hop: the filter must not depend on where the sound starts.
        for offset in [0usize, 1, 700] {
            let mut input = vec![0.0f32; 24_000];
            input[offset] = 1.0;
            let (_, wet) = render(&bands, &input, None, 512);
            let ir = &wet[0];
            for frequency in [
                60.0, 100.0, 300.0, 1000.0, 1500.0, 5000.0, 12_000.0, 20_000.0,
            ] {
                let wanted: f64 = bands
                    .iter()
                    .filter(|b| b.acts())
                    .map(|b| b.sections[0].magnitude_at(RATE, frequency).powi(b.stages))
                    .product();
                let (gain, phase) = response(ir, latency + offset, frequency);
                let error = 20.0 * (gain / wanted).log10();
                assert!(error.abs() < 0.05, "{frequency} Hz: {error} dB");
                assert!(phase.abs() < 1.0e-3, "{frequency} Hz: {phase} rad");
            }
        }
    }

    #[test]
    fn block_size_does_not_change_a_sample() {
        let bands = set(&[
            band(BiquadShape::from_index(0), 300.0, 6.0, 1.0, 1),
            ZeroPhaseBand {
                weights: [0.0, 1.0, 0.0],
                ..band(BiquadShape::from_index(4), 9000.0, 0.0, 0.707, 4)
            },
        ]);
        let (l, r) = (noise(3, 20_000), noise(4, 20_000));
        let reference = render(&bands, &l, Some(&r), 64).1;
        for block in [1, 37, 4096] {
            assert_eq!(render(&bands, &l, Some(&r), block).1, reference);
        }
    }

    #[test]
    fn mid_and_side_bands_leave_the_other_half_alone() {
        let bell = band(BiquadShape::from_index(0), 1000.0, 12.0, 0.7, 1);
        let x = noise(5, 20_000);
        let inverted: Vec<f32> = x.iter().map(|v| -v).collect();
        for (weights, same, other) in [
            ([0.0, 1.0, 0.0], &inverted, &x),
            ([0.0, 0.0, 1.0], &x, &inverted),
        ] {
            let bands = set(&[ZeroPhaseBand { weights, ..bell }]);
            // The half the band does not work on comes out as it went in.
            let (dry, wet) = render(&bands, &x, Some(same), 512);
            let worst = |a: &[f32], b: &[f32]| {
                a.iter()
                    .zip(b)
                    .map(|(a, b)| (a - b).abs())
                    .fold(0.0, f32::max)
            };
            assert!(worst(&dry[0], &wet[0]) < 1.0e-5);
            assert!(worst(&dry[1], &wet[1]) < 1.0e-5);
            // The other half is filtered like a stereo band would.
            let (_, wet) = render(&bands, &x, Some(other), 512);
            let (_, stereo) = render(&set(&[bell]), &x, Some(other), 512);
            assert!(worst(&wet[0], &stereo[0]) < 1.0e-5);
            assert!(worst(&wet[1], &stereo[1]) < 1.0e-5);
        }
    }

    #[test]
    fn every_rate_has_the_same_length_in_time() {
        for (rate, factor) in [(44_100.0, 1), (96_000.0, 2), (192_000.0, 4), (384_000.0, 8)] {
            assert_eq!(LinearPhaseEq::latency_at(rate), 5376 * factor);
            let engine = LinearPhaseEq::new(rate, false);
            assert_eq!(engine.latency(), 5376 * factor);
            assert_eq!(engine.tail(), (5376 + 4096) * factor);
        }
    }
}
