//! Partitioned FFT convolution with zero added latency.
//!
//! The impulse response is split into the first `B` taps (the *head*), convolved directly per
//! sample, and the rest, cut into `B`-tap partitions that are convolved in the frequency domain
//! (overlap-save, `2B` FFT, frequency-domain delay line). Because every tail partition lags the
//! input by at least one block, its contribution to output block `m + 1` is fully known at the
//! end of block `m`, so the combined output equals the exact linear convolution with **no**
//! latency, for any input block size.
//!
//! **Work spreading.** Only the newest input spectrum is unknown before a block boundary; every
//! partition that multiplies an older spectrum is accumulated incrementally while the block's
//! samples arrive, in proportion to the samples processed. The boundary call therefore does just
//! the forward FFT, the partitions that need the newest spectrum (one for [`Convolver`], none
//! for later [`MultiLevelConvolver`] levels) and the inverse FFT, instead of the whole tail.
//! Output is unchanged up to float summation order; latency stays zero.
//!
//! [`MultiLevelConvolver`] adds non-uniform partitions (sizes doubling up to a maximum) for long
//! responses, with the same zero-latency guarantee.
//!
//! This is the structure of the stock Convolution Reverb (head 512 → [`Convolver::new`] with
//! `block = 512`) and the HyperAmp cabinet. Building a convolver allocates; do it on a worker
//! thread and hand the finished object to the audio thread (see RT rules), never rebuild on it.

use crate::spectral::{Complex32, RealFft};

const ZERO: Complex32 = Complex32::new(0.0, 0.0);

/// Direct-form head: newest-first history doubled for contiguous access.
struct Head {
    taps: Vec<f32>,
    hist: Vec<f32>,
    pos: usize,
}

impl Head {
    fn new(ir: &[f32], len: usize) -> Self {
        let mut taps = vec![0.0f32; len];
        let n = ir.len().min(len);
        taps[..n].copy_from_slice(&ir[..n]);
        Self {
            taps,
            hist: vec![0.0; 2 * len],
            pos: 0,
        }
    }

    fn reset(&mut self) {
        self.hist.fill(0.0);
        self.pos = 0;
    }

    /// Writes the direct-form output of `x` into `y` (overwrites).
    #[inline]
    fn process(&mut self, x: &[f32], y: &mut [f32]) {
        let hl = self.taps.len();
        for (xi, yi) in x.iter().zip(y.iter_mut()) {
            self.pos = if self.pos == 0 { hl - 1 } else { self.pos - 1 };
            self.hist[self.pos] = *xi;
            self.hist[self.pos + hl] = *xi;
            *yi = dot(&self.taps, &self.hist[self.pos..self.pos + hl]);
        }
    }
}

/// One uniform-partitioned stage: `parts` partitions of `size` taps starting at IR offset
/// `lag * size` (`lag >= 1`), with incremental (spread) accumulation.
struct Level {
    size: usize,
    /// `start / size`: how many blocks the first partition lags the input.
    lag: usize,
    fft: RealFft,
    parts: Vec<Vec<Complex32>>,
    fdl: Vec<Vec<Complex32>>,
    /// Slot of the newest input spectrum.
    fdl_pos: usize,
    in_blk: Vec<f32>,
    prev_blk: Vec<f32>,
    fft_in: Vec<f32>,
    /// Partial sum for the next output block (spread partitions).
    acc: Vec<Complex32>,
    time_out: Vec<f32>,
    /// Contribution of this level to the current `size`-sample output block.
    out: Vec<f32>,
    /// Samples of the current input block received so far.
    filled: usize,
    /// First partition whose input spectrum is known before the boundary (0 if `lag >= 2`).
    first_spread: usize,
    /// Next partition index to accumulate during the current block.
    spread_next: usize,
}

impl Level {
    fn new(ir: &[f32], shape: LevelShape) -> Result<Self, ConvolverError> {
        let LevelShape {
            size,
            start,
            partitions,
        } = shape;
        let mut fft = RealFft::new(2 * size).map_err(|_| ConvolverError::InvalidBlock(size))?;
        let bins = size + 1;
        let mut tmp = vec![0.0f32; 2 * size];
        let mut parts = Vec::with_capacity(partitions);
        for p in 0..partitions {
            let a = start + p * size;
            let b = (a + size).min(ir.len());
            tmp.fill(0.0);
            if a < b {
                tmp[..b - a].copy_from_slice(&ir[a..b]);
            }
            let mut spec = vec![ZERO; bins];
            fft.forward(&tmp, &mut spec);
            parts.push(spec);
        }
        let lag = (start / size).max(1);
        let first_spread = if lag >= 2 { 0 } else { 1.min(partitions) };
        Ok(Self {
            size,
            lag,
            fft,
            parts,
            fdl: vec![vec![ZERO; bins]; (partitions + lag - 1).max(1)],
            fdl_pos: 0,
            in_blk: vec![0.0; size],
            prev_blk: vec![0.0; size],
            fft_in: vec![0.0; 2 * size],
            acc: vec![ZERO; bins],
            time_out: vec![0.0; 2 * size],
            out: vec![0.0; size],
            filled: 0,
            first_spread,
            spread_next: first_spread,
        })
    }

    fn reset(&mut self) {
        for f in &mut self.fdl {
            f.fill(ZERO);
        }
        self.fdl_pos = 0;
        self.in_blk.fill(0.0);
        self.prev_blk.fill(0.0);
        self.acc.fill(ZERO);
        self.out.fill(0.0);
        self.filled = 0;
        self.spread_next = self.first_spread;
    }

    /// Adds `parts[p] * fdl[slot]` into `acc`.
    #[inline]
    fn mac(acc: &mut [Complex32], h: &[Complex32], x: &[Complex32]) {
        for ((a, h), xv) in acc.iter_mut().zip(h).zip(x) {
            a.re += h.re * xv.re - h.im * xv.im;
            a.im += h.re * xv.im + h.im * xv.re;
        }
    }

    /// Accumulates spread partitions up to `end` (exclusive), before the newest spectrum of the
    /// current block is inserted: output block `j + 1` needs `X_{j + 1 - lag - p}`, and with
    /// `X_{j-1}` newest that is slot `fdl_pos + lag + p - 2`.
    fn spread_until(&mut self, end: usize) {
        let n = self.fdl.len();
        while self.spread_next < end {
            let p = self.spread_next;
            let slot = (self.fdl_pos + self.lag + p - 2) % n;
            Self::mac(&mut self.acc, &self.parts[p], &self.fdl[slot]);
            self.spread_next += 1;
        }
    }

    /// Adds this level's output for `x` into `y` and stores `x`; `x.len()` must not cross the
    /// level's block boundary. Runs the boundary step when the block completes.
    #[inline]
    fn process(&mut self, x: &[f32], y: &mut [f32]) {
        let pos = self.filled;
        let n = x.len();
        for (yi, o) in y.iter_mut().zip(&self.out[pos..pos + n]) {
            *yi += *o;
        }
        self.in_blk[pos..pos + n].copy_from_slice(x);
        self.filled += n;
        // Spread work in proportion to the samples received.
        let count = self.parts.len();
        let spread = count - self.first_spread;
        let target = self.first_spread + (spread * self.filled).div_ceil(self.size);
        self.spread_until(target.min(count));
        if self.filled == self.size {
            self.filled = 0;
            self.step();
        }
    }

    /// Block boundary: transform the completed block, add the partitions that need it, inverse
    /// transform into `out`.
    fn step(&mut self) {
        let l = self.size;
        self.spread_until(self.parts.len());
        self.fft_in[..l].copy_from_slice(&self.prev_blk);
        self.fft_in[l..].copy_from_slice(&self.in_blk);
        self.prev_blk.copy_from_slice(&self.in_blk);
        let n = self.fdl.len();
        self.fdl_pos = if self.fdl_pos == 0 {
            n - 1
        } else {
            self.fdl_pos - 1
        };
        let input = core::mem::take(&mut self.fft_in);
        self.fft.forward(&input, &mut self.fdl[self.fdl_pos]);
        self.fft_in = input;
        // Partitions that use the newest spectrum (lag 1: partition 0 only).
        for p in 0..self.first_spread {
            let slot = (self.fdl_pos + self.lag - 1 + p) % n;
            Self::mac(&mut self.acc, &self.parts[p], &self.fdl[slot]);
        }
        if self.parts.is_empty() {
            self.out.fill(0.0);
        } else {
            self.fft.inverse(&self.acc, &mut self.time_out);
            self.out.copy_from_slice(&self.time_out[l..]);
        }
        self.acc.fill(ZERO);
        self.spread_next = self.first_spread;
    }
}

/// Zero-latency convolver for one channel (uniform partitions).
pub struct Convolver {
    block: usize,
    head: Head,
    tail: Option<Level>,
    ir_len: usize,
}

impl core::fmt::Debug for Convolver {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Convolver")
            .field("block", &self.block)
            .field("ir_len", &self.ir_len)
            .field(
                "partitions",
                &(self.tail.as_ref().map_or(0, |t| t.parts.len()) + 1),
            )
            .finish()
    }
}

/// Error from [`Convolver::new`] and [`MultiLevelConvolver::new`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConvolverError {
    /// `block` must be an even number >= 2.
    InvalidBlock(usize),
    /// The impulse response is empty.
    EmptyImpulse,
}

impl core::fmt::Display for ConvolverError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidBlock(b) => write!(f, "convolver block size {b} must be even and >= 2"),
            Self::EmptyImpulse => write!(f, "impulse response is empty"),
        }
    }
}

impl std::error::Error for ConvolverError {}

impl Convolver {
    /// Builds a convolver for `ir` with partition (and head) size `block`. Allocates and
    /// transforms the whole response; not real-time safe.
    ///
    /// # Errors
    /// [`ConvolverError`] for an invalid block size or an empty response.
    pub fn new(ir: &[f32], block: usize) -> Result<Self, ConvolverError> {
        if block < 2 || !block.is_multiple_of(2) {
            return Err(ConvolverError::InvalidBlock(block));
        }
        if ir.is_empty() {
            return Err(ConvolverError::EmptyImpulse);
        }
        let n_parts = ir.len().saturating_sub(block).div_ceil(block);
        let tail = if n_parts == 0 {
            None
        } else {
            Some(Level::new(
                ir,
                LevelShape {
                    size: block,
                    start: block,
                    partitions: n_parts,
                },
            )?)
        };
        Ok(Self {
            block,
            head: Head::new(ir, block),
            tail,
            ir_len: ir.len(),
        })
    }

    /// Length of the impulse response in samples.
    pub fn ir_len(&self) -> usize {
        self.ir_len
    }

    /// Partition / head size.
    pub fn block(&self) -> usize {
        self.block
    }

    /// Added latency: always 0.
    pub fn latency(&self) -> usize {
        0
    }

    /// Clears all signal state (keeps the impulse response).
    pub fn reset(&mut self) {
        self.head.reset();
        if let Some(t) = &mut self.tail {
            t.reset();
        }
    }

    /// Convolves `input` into `output` (same length; the shorter wins).
    pub fn process(&mut self, input: &[f32], output: &mut [f32]) {
        let len = input.len().min(output.len());
        let mut done = 0;
        while done < len {
            let filled = self.tail.as_ref().map_or(0, |t| t.filled);
            let n = (len - done).min(self.block - filled);
            let x = &input[done..done + n];
            let y = &mut output[done..done + n];
            self.head.process(x, y);
            if let Some(t) = &mut self.tail {
                t.process(x, y);
            }
            done += n;
        }
    }
}

/// Zero-latency convolver with **non-uniform** partitions, for long impulse responses
/// (convolution reverbs, cabinets with room tails).
///
/// The first `head` taps are convolved directly per sample; the rest is covered by levels of
/// uniform partitions whose size doubles from `head` up to `max_block` (Gardner-style
/// scheduling: each level starts at an IR offset that is a multiple of, and at least, its own
/// partition size, so every level's result is ready one of its blocks ahead and the sum is the
/// exact linear convolution with no latency for any input chunking). Long tails therefore use
/// few large FFTs instead of many small ones.
///
/// Partition products are spread over each level's block (see the module docs), but the forward
/// and inverse FFT of a level still run in the call that completes its block, so the call on a
/// boundary of the largest level costs two FFTs of `2 * max_block` points more than the others.
/// Construction allocates and transforms the IR: build on a worker thread and hand the finished
/// object to the audio thread.
pub struct MultiLevelConvolver {
    head: Head,
    levels: Vec<Level>,
    ir_len: usize,
}

impl core::fmt::Debug for MultiLevelConvolver {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MultiLevelConvolver")
            .field("head", &self.head.taps.len())
            .field("ir_len", &self.ir_len)
            .field("levels", &self.levels().collect::<Vec<_>>())
            .finish()
    }
}

/// Shape of one level of a [`MultiLevelConvolver`] (see [`MultiLevelConvolver::levels`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LevelShape {
    /// Partition (and FFT block) size in samples; the FFT length is twice this.
    pub size: usize,
    /// IR offset of the first partition.
    pub start: usize,
    /// Number of partitions.
    pub partitions: usize,
}

impl MultiLevelConvolver {
    /// Builds a convolver for `ir` with a direct head of `head` taps (>= 2; also the smallest
    /// partition size) and partitions growing by doubling up to `max_block` (rounded down to
    /// `head * 2^k`, at least `head`). Not real-time safe.
    ///
    /// # Errors
    /// [`ConvolverError::InvalidBlock`] for `head < 2`, [`ConvolverError::EmptyImpulse`] for an
    /// empty response.
    pub fn new(ir: &[f32], head: usize, max_block: usize) -> Result<Self, ConvolverError> {
        if head < 2 {
            return Err(ConvolverError::InvalidBlock(head));
        }
        if ir.is_empty() {
            return Err(ConvolverError::EmptyImpulse);
        }
        let shapes = Self::schedule(ir.len(), head, max_block);
        let mut levels = Vec::with_capacity(shapes.len());
        for s in &shapes {
            levels.push(Level::new(ir, *s)?);
        }
        Ok(Self {
            head: Head::new(ir, head),
            levels,
            ir_len: ir.len(),
        })
    }

    /// The partition layout [`new`](Self::new) uses for an IR of `ir_len` samples: the first
    /// level holds three partitions of `head`, every later one two partitions of twice the
    /// previous size, and the `max_block` level takes the remainder.
    pub fn schedule(ir_len: usize, head: usize, max_block: usize) -> Vec<LevelShape> {
        let head = head.max(1);
        let mut max_l = head;
        while max_l * 2 <= max_block {
            max_l *= 2;
        }
        let mut shapes = Vec::new();
        let (mut start, mut size) = (head, head);
        while start < ir_len {
            let cover = (ir_len - start).div_ceil(size);
            // At least two partitions, ending on a multiple of the next (doubled) size.
            let mut count = 2;
            if !(start / size + count).is_multiple_of(2) {
                count += 1;
            }
            if size == max_l || cover <= count {
                shapes.push(LevelShape {
                    size,
                    start,
                    partitions: cover,
                });
                break;
            }
            shapes.push(LevelShape {
                size,
                start,
                partitions: count,
            });
            start += count * size;
            size *= 2;
        }
        shapes
    }

    /// Partition layout of this convolver.
    pub fn levels(&self) -> impl Iterator<Item = LevelShape> + '_ {
        self.levels.iter().map(|l| LevelShape {
            size: l.size,
            start: l.lag * l.size,
            partitions: l.parts.len(),
        })
    }

    /// Length of the impulse response in samples.
    pub fn ir_len(&self) -> usize {
        self.ir_len
    }

    /// Direct-form head length (smallest partition size).
    pub fn head(&self) -> usize {
        self.head.taps.len()
    }

    /// Added latency: always 0.
    pub fn latency(&self) -> usize {
        0
    }

    /// Clears all signal state (keeps the impulse response).
    pub fn reset(&mut self) {
        self.head.reset();
        for l in &mut self.levels {
            l.reset();
        }
    }

    /// Convolves `input` into `output` (same length; the shorter wins).
    pub fn process(&mut self, input: &[f32], output: &mut [f32]) {
        let len = input.len().min(output.len());
        let hl = self.head.taps.len();
        let mut done = 0;
        while done < len {
            // Chunks never cross a block boundary of any level (all sizes are head * 2^k and
            // every level's block is aligned to a multiple of its size).
            let filled = self.levels.first().map_or(0, |l| l.filled);
            let n = (len - done).min(hl - filled);
            let x = &input[done..done + n];
            let y = &mut output[done..done + n];
            self.head.process(x, y);
            for l in &mut self.levels {
                l.process(x, y);
            }
            done += n;
        }
    }
}

/// Dot product with eight independent accumulators (vectorises without reordering surprises).
#[inline]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0.0f32; 8];
    let mut ca = a.chunks_exact(8);
    let mut cb = b.chunks_exact(8);
    for (x, y) in (&mut ca).zip(&mut cb) {
        for k in 0..8 {
            acc[k] += x[k] * y[k];
        }
    }
    let mut s = (acc[0] + acc[4]) + (acc[1] + acc[5]) + ((acc[2] + acc[6]) + (acc[3] + acc[7]));
    for (x, y) in ca.remainder().iter().zip(cb.remainder()) {
        s += x * y;
    }
    s
}

/// One-shot FFT convolution of `x` with `h` (length `x.len() + h.len() - 1`). Allocates;
/// for offline use (IR design, tests, offline render).
pub fn convolve_offline(x: &[f32], h: &[f32]) -> Vec<f32> {
    if x.is_empty() || h.is_empty() {
        return Vec::new();
    }
    let out_len = x.len() + h.len() - 1;
    let n = out_len.next_power_of_two().max(2);
    let Ok(mut fft) = RealFft::new(n) else {
        return Vec::new();
    };
    let bins = fft.bins();
    let mut a = vec![Complex32::new(0.0, 0.0); bins];
    let mut b = vec![Complex32::new(0.0, 0.0); bins];
    fft.forward(x, &mut a);
    fft.forward(h, &mut b);
    for (p, q) in a.iter_mut().zip(&b) {
        *p *= *q;
    }
    let mut y = vec![0.0f32; n];
    fft.inverse(&a, &mut y);
    y.truncate(out_len);
    y
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::random::Lcg48;

    fn noise(n: usize, seed: i64) -> Vec<f32> {
        let mut r = Lcg48::new(seed);
        (0..n).map(|_| r.next_float() * 2.0 - 1.0).collect()
    }

    fn direct(x: &[f32], h: &[f32]) -> Vec<f32> {
        let mut y = vec![0.0f64; x.len()];
        for n in 0..x.len() {
            for (k, hk) in h.iter().enumerate() {
                if k > n {
                    break;
                }
                y[n] += f64::from(*hk) * f64::from(x[n - k]);
            }
        }
        y.iter().map(|v| *v as f32).collect()
    }

    fn run(conv: &mut Convolver, x: &[f32], chunk: usize) -> Vec<f32> {
        let mut y = vec![0.0f32; x.len()];
        for (xi, yi) in x.chunks(chunk).zip(y.chunks_mut(chunk)) {
            conv.process(xi, yi);
        }
        y
    }

    #[test]
    fn matches_direct_convolution_for_all_ir_and_chunk_sizes() {
        let x = noise(3000, 1);
        for (ir_len, block) in [
            (1usize, 8usize),
            (5, 8),
            (8, 8),
            (9, 8),
            (100, 16),
            (777, 64),
            (2000, 128),
        ] {
            let h = noise(ir_len, 100 + ir_len as i64);
            let expect = direct(&x, &h);
            for chunk in [1usize, 7, 64, 513, 3000] {
                let mut c = Convolver::new(&h, block).unwrap();
                let y = run(&mut c, &x, chunk);
                let worst = y
                    .iter()
                    .zip(&expect)
                    .map(|(a, b)| (a - b).abs())
                    .fold(0.0f32, f32::max);
                assert!(
                    worst < 2e-4 * (ir_len as f32).sqrt().max(1.0),
                    "ir={ir_len} block={block} chunk={chunk}: {worst}"
                );
            }
        }
    }

    #[test]
    fn impulse_reproduces_ir_with_zero_latency() {
        let h = noise(1500, 9);
        let mut c = Convolver::new(&h, 64).unwrap();
        let mut x = vec![0.0f32; 1600];
        x[0] = 1.0;
        let y = run(&mut c, &x, 256);
        for i in 0..1500 {
            assert!((y[i] - h[i]).abs() < 1e-4, "i={i}");
        }
        assert_eq!(c.latency(), 0);
    }

    #[test]
    fn reset_clears_state() {
        let h = noise(300, 4);
        let mut c = Convolver::new(&h, 32).unwrap();
        let x = noise(500, 5);
        let a = run(&mut c, &x, 100);
        c.reset();
        let b = run(&mut c, &x, 100);
        for (p, q) in a.iter().zip(&b) {
            assert!((p - q).abs() < 1e-6);
        }
    }

    #[test]
    fn invalid_arguments() {
        assert_eq!(
            Convolver::new(&[1.0], 3).unwrap_err(),
            ConvolverError::InvalidBlock(3)
        );
        assert_eq!(
            Convolver::new(&[], 8).unwrap_err(),
            ConvolverError::EmptyImpulse
        );
    }

    #[test]
    fn offline_convolution_matches_direct() {
        let x = noise(300, 11);
        let h = noise(50, 12);
        let y = convolve_offline(&x, &h);
        assert_eq!(y.len(), 349);
        let d = direct(&[x.clone(), vec![0.0; 49]].concat(), &h);
        for i in 0..349 {
            assert!((y[i] - d[i]).abs() < 1e-3, "i={i}");
        }
    }

    #[test]
    fn multilevel_matches_direct_convolution() {
        let x = noise(4000, 21);
        for (ir_len, head, max_block) in [
            (1usize, 4usize, 64usize),
            (3, 4, 64),
            (4, 4, 64),
            (13, 4, 64),
            (100, 8, 32),
            (1000, 8, 64),
            (3333, 16, 256),
            (3999, 2, 4096),
        ] {
            let h = noise(ir_len, 300 + ir_len as i64);
            let expect = direct(&x, &h);
            for chunk in [1usize, 5, 64, 777, 4000] {
                let mut c = MultiLevelConvolver::new(&h, head, max_block).unwrap();
                let mut y = vec![0.0f32; x.len()];
                for (xi, yi) in x.chunks(chunk).zip(y.chunks_mut(chunk)) {
                    c.process(xi, yi);
                }
                let worst = y
                    .iter()
                    .zip(&expect)
                    .map(|(a, b)| (a - b).abs())
                    .fold(0.0f32, f32::max);
                assert!(
                    worst < 2e-4 * (ir_len as f32).sqrt().max(1.0),
                    "ir={ir_len} head={head} max={max_block} chunk={chunk}: {worst}"
                );
            }
        }
    }

    #[test]
    fn multilevel_matches_uniform_convolver_on_long_ir() {
        let h = noise(30000, 77);
        let x = noise(40000, 78);
        let mut uni = Convolver::new(&h, 64).unwrap();
        let mut ml = MultiLevelConvolver::new(&h, 64, 2048).unwrap();
        let (mut a, mut b) = (vec![0.0f32; x.len()], vec![0.0f32; x.len()]);
        for ((xi, ai), bi) in x.chunks(300).zip(a.chunks_mut(300)).zip(b.chunks_mut(300)) {
            uni.process(xi, ai);
            ml.process(xi, bi);
        }
        let worst = a
            .iter()
            .zip(&b)
            .map(|(p, q)| (p - q).abs())
            .fold(0.0f32, f32::max);
        assert!(worst < 1e-2, "{worst}");
        ml.reset();
        let mut c = vec![0.0f32; x.len()];
        for (xi, ci) in x.chunks(1024).zip(c.chunks_mut(1024)) {
            ml.process(xi, ci);
        }
        assert!(b.iter().zip(&c).all(|(p, q)| (p - q).abs() < 1e-5));
    }

    #[test]
    fn multilevel_schedule_is_contiguous_and_aligned() {
        // 8 s at 48 kHz, head 512 (the stock Convolution Reverb shape).
        let ir_len = 384_000;
        let shapes = MultiLevelConvolver::schedule(ir_len, 512, 16384);
        let mut expect_start = 512;
        for s in &shapes {
            assert_eq!(s.start, expect_start);
            assert!(s.start >= s.size && s.start.is_multiple_of(s.size), "{s:?}");
            expect_start += s.size * s.partitions;
        }
        assert!(expect_start >= ir_len && expect_start - ir_len < shapes.last().unwrap().size);
        assert_eq!(shapes.last().unwrap().size, 16384);
        assert_eq!(
            shapes[0],
            LevelShape {
                size: 512,
                start: 512,
                partitions: 3
            }
        );
        // Short IR: only the head.
        assert!(MultiLevelConvolver::schedule(300, 512, 16384).is_empty());
        assert_eq!(
            MultiLevelConvolver::new(&[1.0], 1, 8).unwrap_err(),
            ConvolverError::InvalidBlock(1)
        );
        assert_eq!(
            MultiLevelConvolver::new(&[], 8, 8).unwrap_err(),
            ConvolverError::EmptyImpulse
        );
    }

    #[test]
    fn tail_work_is_spread_over_the_block() {
        // With host chunks of a quarter block, every chunk accumulates about a quarter of the
        // partitions; the boundary chunk adds only the newest-spectrum partition.
        let h = noise(64 * 41, 3);
        let mut c = Convolver::new(&h, 64).unwrap();
        let x = noise(64, 4);
        let mut y = vec![0.0f32; 16];
        let tail = c.tail.as_ref().unwrap();
        assert_eq!((tail.first_spread, tail.parts.len()), (1, 40));
        let mut seen = Vec::new();
        for q in 0..4 {
            c.process(&x[q * 16..q * 16 + 16], &mut y);
            seen.push(c.tail.as_ref().unwrap().spread_next);
        }
        // 39 spread partitions: 10, 20, 30 after the first three chunks, reset after the step.
        assert_eq!(seen, vec![11, 21, 31, 1]);
        let ml = MultiLevelConvolver::new(&noise(5000, 5), 16, 256).unwrap();
        assert!(ml.levels[1..].iter().all(|l| l.first_spread == 0));
    }
}
