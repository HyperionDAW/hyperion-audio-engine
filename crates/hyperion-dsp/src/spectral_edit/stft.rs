//! Offline STFT layout, analysis / resynthesis and chunked spectral processing.
//!
//! Layout: FFT size `2^order` (order `8..=15`,
//! default 11), hop `size / overlap` (overlap `2..=16`, default 4), padding `pad = size - hop`.
//! Frame `f` covers samples `f * hop - pad .. f * hop - pad + size` (zero outside the signal),
//! and a signal of `n` samples has `(n + pad + hop - 1) / hop` frames, so every sample lies in
//! `overlap` frames. Windows are periodic. Resynthesis overlap-adds `ifft(X) * w` and divides
//! each sample by `Σ w²` of the frames covering it: an unmodified spectrum comes back exactly
//! (up to float rounding) for any window and overlap.
//!
//! Reused from the crate: [`RealFft`] (FFT backend, legacy scaling: forward unnormalised,
//! inverse `1/N`), [`periodic_hann`] (Hann) and [`bessel_i0`] (Kaiser). Written here because the
//! legacy layout differs: the padded frame grid (the streaming
//! [`Stft`](crate::spectral::Stft) has latency `N - 1`, SmartWarp centres frames on `t * hop`),
//! the periodic Hamming / Blackman-Harris / Kaiser tables (the shared window helpers build
//! symmetric forms) and the `Σ w²` resynthesis normalisation.

use crate::spectral::{Complex32, RealFft, bessel_i0, periodic_hann};

use super::{Job, SpectralError};

/// Analysis / synthesis window of the spectral editor (periodic forms).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EditWindow {
    /// `0.5 - 0.5 cos(2πi/N)` (the default).
    #[default]
    Hann,
    /// `0.54 - 0.46 cos(2πi/N)`.
    Hamming,
    /// Four-term Blackman-Harris (`0.35875, 0.48829, 0.14128, 0.01168`).
    BlackmanHarris,
    /// Kaiser, beta 8.6, `I0(β√(1-r²)) / I0(β)` with `r = 2i/N - 1`.
    Kaiser,
}

/// Kaiser beta of [`EditWindow::Kaiser`] (legacy constant).
pub const KAISER_BETA: f64 = 8.6;

impl EditWindow {
    /// The window table of `size` points.
    pub fn table(self, size: usize) -> Vec<f32> {
        if self == Self::Hann {
            let mut w = vec![0.0; size];
            periodic_hann(&mut w);
            return w;
        }
        let n = size as f64;
        (0..size)
            .map(|i| {
                let x = 2.0 * core::f64::consts::PI * i as f64 / n;
                let v = match self {
                    // Same formula as periodic_hann (taken above).
                    Self::Hann => 0.5 - 0.5 * x.cos(),
                    Self::Hamming => 0.54 - 0.46 * x.cos(),
                    Self::BlackmanHarris => {
                        0.35875 - 0.48829 * x.cos() + 0.14128 * (2.0 * x).cos()
                            - 0.01168 * (3.0 * x).cos()
                    }
                    Self::Kaiser => {
                        let r = 2.0 * i as f64 / n - 1.0;
                        bessel_i0(KAISER_BETA * (1.0 - r * r).max(0.0).sqrt())
                            / bessel_i0(KAISER_BETA)
                    }
                };
                v as f32
            })
            .collect()
    }
}

/// Smallest FFT order of the editor (256 points).
pub const MIN_ORDER: u32 = 8;
/// Largest FFT order of the editor (32768 points).
pub const MAX_ORDER: u32 = 15;
/// Smallest overlap factor.
pub const MIN_OVERLAP: u32 = 2;
/// Largest overlap factor.
pub const MAX_OVERLAP: u32 = 16;
/// Frames processed per chunk by [`process_blocks`] unless told otherwise (legacy default).
pub const DEFAULT_CHUNK_FRAMES: usize = 384;

/// Frame layout of the offline STFT. Build with [`StftLayout::for_resolution`] (clamps) or
/// [`StftLayout::default`] (order 11, overlap 4, Hann).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StftLayout {
    order: u32,
    overlap: u32,
    window: EditWindow,
}

impl Default for StftLayout {
    fn default() -> Self {
        Self {
            order: 11,
            overlap: 4,
            window: EditWindow::Hann,
        }
    }
}

impl StftLayout {
    /// A layout of FFT size `2^order` and `overlap` frames per sample, both clamped to the
    /// editor's ranges (order `8..=15`, overlap `2..=16`).
    pub fn for_resolution(order: u32, overlap: u32, window: EditWindow) -> Self {
        Self {
            order: order.clamp(MIN_ORDER, MAX_ORDER),
            overlap: overlap.clamp(MIN_OVERLAP, MAX_OVERLAP),
            window,
        }
    }

    /// FFT order.
    pub fn order(&self) -> u32 {
        self.order
    }

    /// Overlap factor.
    pub fn overlap(&self) -> u32 {
        self.overlap
    }

    /// Window shape.
    pub fn window(&self) -> EditWindow {
        self.window
    }

    /// FFT size in samples, `2^order`.
    pub fn size(&self) -> usize {
        1 << self.order
    }

    /// Hop in samples, `size / overlap` (at least 1).
    pub fn hop(&self) -> usize {
        (self.size() / self.overlap as usize).max(1)
    }

    /// Non-negative frequency bins, `size / 2 + 1`.
    pub fn bins(&self) -> usize {
        self.size() / 2 + 1
    }

    /// Samples in front of the signal covered by frame 0, `size - hop`.
    pub fn pad(&self) -> usize {
        self.size() - self.hop()
    }

    /// Frames of a signal of `samples` samples, `(samples + pad + hop - 1) / hop` (0 for an
    /// empty signal).
    pub fn num_frames(&self, samples: usize) -> usize {
        if samples == 0 {
            0
        } else {
            (samples + self.pad()).div_ceil(self.hop())
        }
    }

    /// First sample covered by frame `frame` (negative for the leading frames).
    pub fn frame_start(&self, frame: usize) -> i64 {
        frame as i64 * self.hop() as i64 - self.pad() as i64
    }

    /// Time of the centre of `frame` in seconds.
    pub fn frame_centre_seconds(&self, frame: usize, sample_rate: f64) -> f64 {
        (self.frame_start(frame) as f64 + self.size() as f64 * 0.5) / sample_rate
    }

    /// Centre frequency of `bin` in Hz.
    pub fn bin_hz(&self, bin: usize, sample_rate: f64) -> f64 {
        bin as f64 * sample_rate / self.size() as f64
    }

    /// The frame whose centre is closest to `sample` (may be negative or past the end).
    pub fn frame_for_sample(&self, sample: f64) -> i64 {
        ((sample + self.pad() as f64 - self.size() as f64 * 0.5) / self.hop() as f64 + 0.5).floor()
            as i64
    }
}

/// Windowed analysis and synthesis of single frames for one [`StftLayout`].
pub struct OfflineStft {
    layout: StftLayout,
    fft: RealFft,
    window: Vec<f32>,
    frame: Vec<f32>,
}

impl core::fmt::Debug for OfflineStft {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OfflineStft")
            .field("layout", &self.layout)
            .finish_non_exhaustive()
    }
}

impl OfflineStft {
    /// Plans the FFT and the window of `layout`.
    ///
    /// # Errors
    /// [`SpectralError::Fft`] if the FFT cannot be planned.
    pub fn new(layout: StftLayout) -> Result<Self, SpectralError> {
        let size = layout.size();
        Ok(Self {
            layout,
            fft: RealFft::new(size)?,
            window: layout.window().table(size),
            frame: vec![0.0; size],
        })
    }

    /// The layout.
    pub fn layout(&self) -> &StftLayout {
        &self.layout
    }

    /// The window table.
    pub fn window(&self) -> &[f32] {
        &self.window
    }

    /// Windows the `size` samples of `signal` starting at `start` (zero outside the signal) and
    /// writes the unnormalised spectrum to `out[..bins]`.
    pub fn forward(&mut self, signal: &[f32], start: i64, out: &mut [Complex32]) {
        for (i, (x, w)) in self.frame.iter_mut().zip(&self.window).enumerate() {
            let s = start + i as i64;
            *x = usize::try_from(s)
                .ok()
                .and_then(|s| signal.get(s))
                .map_or(0.0, |v| v * w);
        }
        self.fft.forward(&self.frame, out);
    }

    /// Inverse transform of `spectrum[..bins]` (scaled by `1/size`; imaginary parts of DC and
    /// Nyquist ignored) times the synthesis window, into `out[..size]`.
    pub fn inverse(&mut self, spectrum: &[Complex32], out: &mut [f32]) {
        self.fft.inverse(spectrum, out);
        for (o, w) in out.iter_mut().zip(&self.window) {
            *o *= w;
        }
    }
}

/// Complex spectra of a run of frames, `[channel][frame][bin]`, as [`process_blocks`] hands them
/// out: frames `owned()` are resynthesised, the others are read-only context.
#[derive(Debug, Clone, Default)]
pub struct SpectralBlock {
    channels: usize,
    frames: usize,
    bins: usize,
    first_frame: usize,
    owned: core::ops::Range<usize>,
    data: Vec<Complex32>,
}

impl SpectralBlock {
    fn reset(&mut self, channels: usize, frames: usize, bins: usize) {
        self.channels = channels;
        self.frames = frames;
        self.bins = bins;
        self.data.clear();
        self.data
            .resize(channels * frames * bins, Complex32::new(0.0, 0.0));
    }

    /// Channels.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Frames in the block (owned and context).
    pub fn frames(&self) -> usize {
        self.frames
    }

    /// Bins per frame.
    pub fn bins(&self) -> usize {
        self.bins
    }

    /// Absolute index of local frame 0.
    pub fn first_frame(&self) -> usize {
        self.first_frame
    }

    /// Local frames that will be resynthesised.
    pub fn owned(&self) -> core::ops::Range<usize> {
        self.owned.clone()
    }

    fn offset(&self, channel: usize, frame: usize) -> usize {
        (channel * self.frames + frame) * self.bins
    }

    /// Bins of local `frame` of `channel`.
    ///
    /// # Panics
    /// If `channel` or `frame` is out of range.
    pub fn frame(&self, channel: usize, frame: usize) -> &[Complex32] {
        let o = self.offset(channel, frame);
        &self.data[o..o + self.bins]
    }

    /// Mutable bins of local `frame` of `channel`.
    ///
    /// # Panics
    /// If `channel` or `frame` is out of range.
    pub fn frame_mut(&mut self, channel: usize, frame: usize) -> &mut [Complex32] {
        let o = self.offset(channel, frame);
        &mut self.data[o..o + self.bins]
    }
}

/// `Σ w²` of the frames covering each of `samples` samples (the resynthesis divisor).
pub(crate) fn window_energy(layout: &StftLayout, window: &[f32], samples: usize) -> Vec<f32> {
    let mut norm = vec![0.0f32; samples];
    let squared: Vec<f32> = window.iter().map(|w| w * w).collect();
    for f in 0..layout.num_frames(samples) {
        overlap_add(&mut norm, &squared, layout.frame_start(f));
    }
    norm
}

/// Adds `frame` into `dst` starting at sample `start` (parts outside `dst` are dropped).
pub(crate) fn overlap_add(dst: &mut [f32], frame: &[f32], start: i64) {
    for (i, v) in frame.iter().enumerate() {
        if let Ok(s) = usize::try_from(start + i as i64)
            && let Some(d) = dst.get_mut(s)
        {
            *d += v;
        }
    }
}

/// Analyses `input` (planar channels of equal length) in chunks of `chunk_frames` frames plus
/// `context_frames` read-only neighbours on each side, lets `edit` change the block, and
/// resynthesises the owned frames. Returns output channels of the input's length. Progress is
/// reported after each chunk; the cancel flag is checked there too.
///
/// # Errors
/// [`SpectralError::ChannelLengthMismatch`], [`SpectralError::Fft`], [`SpectralError::Cancelled`],
/// or whatever `edit` returns.
pub fn process_blocks<F>(
    input: &[&[f32]],
    layout: &StftLayout,
    context_frames: usize,
    chunk_frames: usize,
    job: &mut Job<'_>,
    mut edit: F,
) -> Result<Vec<Vec<f32>>, SpectralError>
where
    F: FnMut(&mut SpectralBlock) -> Result<(), SpectralError>,
{
    let samples = input.first().map_or(0, |c| c.len());
    if input.iter().any(|c| c.len() != samples) {
        return Err(SpectralError::ChannelLengthMismatch);
    }
    let channels = input.len();
    let mut out = vec![vec![0.0f32; samples]; channels];
    if channels == 0 || samples == 0 {
        job.report(1.0)?;
        return Ok(out);
    }
    let mut stft = OfflineStft::new(*layout)?;
    let size = layout.size();
    let total = layout.num_frames(samples);

    let norm = window_energy(layout, stft.window(), samples);

    let chunk_frames = chunk_frames.max(1);
    let mut block = SpectralBlock::default();
    let mut frame_out = vec![0.0f32; size];
    let mut chunk = 0;
    while chunk < total {
        job.check()?;
        let owned_end = (chunk + chunk_frames).min(total);
        let first = chunk.saturating_sub(context_frames);
        let last = (owned_end + context_frames).min(total);
        block.reset(channels, last - first, layout.bins());
        block.first_frame = first;
        block.owned = chunk - first..owned_end - first;
        for (ch, signal) in input.iter().enumerate() {
            for f in first..last {
                stft.forward(
                    signal,
                    layout.frame_start(f),
                    block.frame_mut(ch, f - first),
                );
            }
        }
        edit(&mut block)?;
        for (ch, dst) in out.iter_mut().enumerate() {
            for f in chunk..owned_end {
                stft.inverse(block.frame(ch, f - first), &mut frame_out);
                overlap_add(dst, &frame_out, layout.frame_start(f));
            }
        }
        job.report(owned_end as f64 / total as f64)?;
        chunk = owned_end;
    }

    for dst in &mut out {
        for (d, &w) in dst.iter_mut().zip(&norm) {
            *d = if w > 1.0e-6 { *d / w } else { 0.0 };
        }
    }
    Ok(out)
}

/// Per-frame convenience over [`process_blocks`]: `edit(channel, absolute_frame, bins)` for every
/// frame of every channel, in order.
///
/// # Errors
/// As [`process_blocks`].
pub fn process_frames<F>(
    input: &[&[f32]],
    layout: &StftLayout,
    job: &mut Job<'_>,
    mut edit: F,
) -> Result<Vec<Vec<f32>>, SpectralError>
where
    F: FnMut(usize, usize, &mut [Complex32]),
{
    process_blocks(input, layout, 0, DEFAULT_CHUNK_FRAMES, job, |b| {
        for ch in 0..b.channels() {
            for f in b.owned() {
                let abs = b.first_frame() + f;
                edit(ch, abs, b.frame_mut(ch, f));
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spectral_edit::{Job, SpectralError};
    use core::sync::atomic::AtomicBool;

    fn signal(n: usize, seed: u32) -> Vec<f32> {
        // Deterministic noise plus two tones.
        let mut x = seed;
        (0..n)
            .map(|i| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = (x >> 8) as f32 / (1u32 << 24) as f32 - 0.5;
                let t = i as f32;
                0.3 * noise + 0.4 * (t * 0.031).sin() + 0.2 * (t * 0.27).cos()
            })
            .collect()
    }

    fn max_err(a: &[f32], b: &[f32]) -> f32 {
        a.iter()
            .zip(b)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0, f32::max)
    }

    #[test]
    fn layout_follows_the_legacy_formulas() {
        let l = StftLayout::default();
        assert_eq!(
            (l.size(), l.hop(), l.pad(), l.bins()),
            (2048, 512, 1536, 1025)
        );
        // (48000 + 1536 + 511) / 512 = 97
        assert_eq!(l.num_frames(48_000), 97);
        assert_eq!(l.num_frames(1), 4);
        assert_eq!(l.num_frames(0), 0);
        assert_eq!(l.frame_start(0), -1536);
        assert_eq!(l.frame_start(3), 0);
        // Frame 1 starts at -1024: its centre is sample 0.
        assert_eq!(l.frame_for_sample(0.0), 1);
        assert_eq!(l.frame_centre_seconds(1, 48_000.0), 0.0);
        assert_eq!(l.frame_for_sample(255.0), 1);
        assert_eq!(l.frame_for_sample(256.0), 2);
        assert_eq!(l.bin_hz(1, 48_000.0), 48_000.0 / 2048.0);

        let c = StftLayout::for_resolution(20, 1, EditWindow::Kaiser);
        assert_eq!(
            (c.order(), c.overlap(), c.size(), c.hop()),
            (15, 2, 32_768, 16_384)
        );
        let c = StftLayout::for_resolution(3, 99, EditWindow::Hann);
        assert_eq!(
            (c.order(), c.overlap(), c.size(), c.hop()),
            (8, 16, 256, 16)
        );
    }

    #[test]
    fn every_sample_is_covered_by_overlap_frames() {
        for overlap in [2, 4, 8] {
            let l = StftLayout::for_resolution(8, overlap, EditWindow::Hann);
            for n in [1usize, 255, 256, 257, 1000] {
                let frames = l.num_frames(n);
                for s in 0..n as i64 {
                    let covering = (0..frames)
                        .filter(|&f| {
                            let a = l.frame_start(f);
                            a <= s && s < a + l.size() as i64
                        })
                        .count();
                    assert_eq!(covering, overlap as usize, "overlap {overlap} n {n} s {s}");
                }
                // The last frame still covers the last sample; one more would not.
                let last = l.frame_start(frames - 1);
                assert!(last < n as i64);
                assert!(l.frame_start(frames) >= n as i64);
            }
        }
    }

    #[test]
    fn windows_match_their_formulas() {
        let n = 256;
        let hann = EditWindow::Hann.table(n);
        assert_eq!(hann[0], 0.0);
        assert!((hann[n / 4] - 0.5).abs() < 1e-6);
        assert!((hann[n / 2] - 1.0).abs() < 1e-6);
        assert!((EditWindow::Hamming.table(n)[0] - 0.08).abs() < 1e-6);
        assert!((EditWindow::BlackmanHarris.table(n)[0] - 6.0e-5).abs() < 1e-7);
        let k = EditWindow::Kaiser.table(n);
        assert!((k[n / 2] - 1.0).abs() < 1e-6);
        assert!((f64::from(k[0]) - 1.0 / bessel_i0(KAISER_BETA)).abs() < 1e-7);
    }

    #[test]
    fn unmodified_spectrum_reconstructs_the_signal() {
        let a = signal(3001, 1);
        let b = signal(3001, 7);
        for window in [
            EditWindow::Hann,
            EditWindow::Hamming,
            EditWindow::BlackmanHarris,
            EditWindow::Kaiser,
        ] {
            for overlap in [2, 4, 8] {
                let l = StftLayout::for_resolution(8, overlap, window);
                let out = process_blocks(
                    &[a.as_slice(), b.as_slice()],
                    &l,
                    2,
                    7,
                    &mut Job::new(),
                    |_| Ok(()),
                )
                .unwrap();
                assert_eq!(out.len(), 2);
                assert_eq!(out[0].len(), a.len());
                let e = max_err(&out[0], &a).max(max_err(&out[1], &b));
                assert!(e < 2e-5, "{window:?} overlap {overlap}: error {e}");
            }
        }
    }

    #[test]
    fn frames_are_visited_once_in_order_with_context() {
        let a = signal(5000, 3);
        let l = StftLayout::for_resolution(9, 4, EditWindow::Hann);
        let total = l.num_frames(a.len());
        let mut owned = Vec::new();
        process_blocks(&[a.as_slice()], &l, 3, 10, &mut Job::new(), |b| {
            assert_eq!(b.channels(), 1);
            assert_eq!(b.bins(), l.bins());
            let first = b.first_frame();
            let r = b.owned();
            // Context: up to 3 frames each side, clipped at the ends.
            assert_eq!(r.start, (first + r.start).min(3));
            assert!(b.frames() - r.end <= 3);
            if first + b.frames() < total {
                assert_eq!(b.frames() - r.end, 3);
            }
            owned.extend(r.map(|f| first + f));
            Ok(())
        })
        .unwrap();
        assert_eq!(owned, (0..total).collect::<Vec<_>>());

        let mut seen = Vec::new();
        process_frames(
            &[a.as_slice(), a.as_slice()],
            &l,
            &mut Job::new(),
            |ch, f, bins| {
                assert_eq!(bins.len(), l.bins());
                seen.push((ch, f));
            },
        )
        .unwrap();
        let expected: Vec<_> = (0..2)
            .flat_map(|c| (0..total).map(move |f| (c, f)))
            .collect();
        assert_eq!(seen, expected);
    }

    #[test]
    fn spectral_gain_scales_and_zeroing_silences() {
        let a = signal(2000, 5);
        let l = StftLayout::for_resolution(8, 4, EditWindow::Hann);
        let half = process_frames(&[a.as_slice()], &l, &mut Job::new(), |_, _, bins| {
            for b in bins {
                *b *= 0.5;
            }
        })
        .unwrap();
        let expected: Vec<f32> = a.iter().map(|v| v * 0.5).collect();
        assert!(max_err(&half[0], &expected) < 2e-5);
        let silent = process_frames(&[a.as_slice()], &l, &mut Job::new(), |_, _, bins| {
            bins.fill(Complex32::new(0.0, 0.0));
        })
        .unwrap();
        assert!(silent[0].iter().all(|&v| v == 0.0));
    }

    #[test]
    fn progress_rises_to_one_and_cancel_stops() {
        let a = signal(20_000, 9);
        let l = StftLayout::for_resolution(8, 4, EditWindow::Hann);
        let mut steps = Vec::new();
        let mut record = |v: f64| steps.push(v);
        process_blocks(
            &[a.as_slice()],
            &l,
            0,
            16,
            &mut Job::new().with_progress(&mut record),
            |_| Ok(()),
        )
        .unwrap();
        assert!(steps.len() > 1);
        assert!(steps.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(steps.last().copied(), Some(1.0));

        let flag = AtomicBool::new(false);
        let mut calls = 0;
        let r = process_blocks(
            &[a.as_slice()],
            &l,
            0,
            16,
            &mut Job::new().with_cancel(&flag),
            |_| {
                calls += 1;
                flag.store(true, core::sync::atomic::Ordering::Relaxed);
                Ok(())
            },
        );
        assert_eq!(r, Err(SpectralError::Cancelled));
        assert_eq!(calls, 1);
    }

    #[test]
    fn bad_input_shapes() {
        let l = StftLayout::default();
        let a: &[f32] = &[0.0; 10];
        let b: &[f32] = &[0.0; 11];
        assert_eq!(
            process_frames(&[a, b], &l, &mut Job::new(), |_, _, _| {}),
            Err(SpectralError::ChannelLengthMismatch)
        );
        let empty: [&[f32]; 0] = [];
        assert_eq!(
            process_frames(&empty, &l, &mut Job::new(), |_, _, _| {}),
            Ok(Vec::new())
        );
        let none: &[f32] = &[];
        let out = process_frames(&[none], &l, &mut Job::new(), |_, _, _| {}).unwrap();
        assert_eq!(out, vec![Vec::<f32>::new()]);
    }
}
