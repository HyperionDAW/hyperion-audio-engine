//! Track sample tap: the latest post-fader samples of a track, for a live spectrum behind
//! the console's EQ curve (Advanced Mixer).
//!
//! The audio thread writes the track's mono mix (the mean of left and right) into a ring of
//! atomics only while a reader asks for it ([`MeterBank::track_samples`]); the reader copies
//! the newest samples out and does its transform on its own thread ([`SpectrumReader`]), so
//! the audio thread never runs an FFT.
//!
//! Real-time rules: the ring is allocated with the plan; the audio thread writes relaxed
//! atomics between two counters (a sequence lock: `begun` before the samples, `written`
//! after) and never waits. A reader that raced the writer across the samples it copied sees
//! it in the counters and reports nothing for that call.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};

use hyperion_core::AudioView;
use hyperion_dsp::spectral::{Complex32, FftError, RealFft};
use hyperion_rt::AtomicF32;

use super::MeterBank;
use crate::session::TrackId;

/// Samples the ring keeps per track.
pub const TAP_CAPACITY: usize = 4096;
/// Most samples one read returns (half the ring, so a read has room to race a block).
pub const MAX_TAP_READ: usize = TAP_CAPACITY / 2;

/// Ring position of sample number `sample`.
fn ring_slot(sample: u64) -> usize {
    usize::try_from(sample % TAP_CAPACITY as u64).unwrap_or(0)
}

/// One track's ring.
#[derive(Debug)]
pub(crate) struct SampleTap {
    wanted: AtomicBool,
    /// Samples the writer has started to write (total since the plan began).
    begun: AtomicU64,
    /// Samples written completely.
    written: AtomicU64,
    samples: Box<[AtomicF32]>,
}

impl SampleTap {
    /// An empty ring. Allocates (control thread).
    pub(crate) fn new() -> Self {
        Self {
            wanted: AtomicBool::new(false),
            begun: AtomicU64::new(0),
            written: AtomicU64::new(0),
            samples: (0..TAP_CAPACITY).map(|_| AtomicF32::new(0.0)).collect(),
        }
    }

    /// A reader asks for samples.
    pub(crate) fn request(&self) {
        self.wanted.store(true, Ordering::Relaxed);
    }

    /// Whether a reader asked since the last call (clears it). A relaxed load, and a swap
    /// only when asked. Real-time safe.
    pub(crate) fn take_request(&self) -> bool {
        self.wanted.load(Ordering::Relaxed) && self.wanted.swap(false, Ordering::Relaxed)
    }

    /// Appends the block's mono mix (non-finite samples count as zero). Real-time safe.
    pub(crate) fn push(&self, view: &AudioView<'_>) {
        let frames = view.frames();
        if frames == 0 || view.num_channels() == 0 {
            return;
        }
        let left = view.channel(0);
        let right = view.get_channel(1).unwrap_or(left);
        let start = self.written.load(Ordering::Relaxed);
        let end = start + frames as u64;
        self.begun.store(end, Ordering::Relaxed);
        fence(Ordering::Release);
        // Only the newest `TAP_CAPACITY` samples of a long block can stay in the ring.
        let skip = frames.saturating_sub(TAP_CAPACITY);
        for (i, (l, r)) in left.iter().zip(right).enumerate().skip(skip) {
            let mono = 0.5 * (l + r);
            let mono = if mono.is_finite() { mono } else { 0.0 };
            let slot = ring_slot(start + i as u64);
            if let Some(cell) = self.samples.get(slot) {
                cell.store(mono, Ordering::Relaxed);
            }
        }
        self.written.store(end, Ordering::Release);
    }

    /// Copies the newest `out.len()` samples (at most [`MAX_TAP_READ`]), oldest first.
    /// `false` when fewer were written, or when the writer overwrote some of them meanwhile.
    pub(crate) fn read_latest(&self, out: &mut [f32]) -> bool {
        let n = out.len();
        if n == 0 || n > MAX_TAP_READ {
            return false;
        }
        let written = self.written.load(Ordering::Acquire);
        if written < n as u64 {
            return false;
        }
        let first = written - n as u64;
        for (i, o) in out.iter_mut().enumerate() {
            let slot = ring_slot(first + i as u64);
            *o = self
                .samples
                .get(slot)
                .map_or(0.0, |c| c.load(Ordering::Relaxed));
        }
        fence(Ordering::Acquire);
        let begun = self.begun.load(Ordering::Relaxed);
        // Slot of sample `s` is reused by sample `s + TAP_CAPACITY`: intact while every
        // sample begun stays below `first + TAP_CAPACITY`.
        begun <= first + TAP_CAPACITY as u64
    }
}

impl MeterBank {
    /// The newest post-fader samples of `id` (mono: the mean of left and right), taken at
    /// the same point as [`rms`](Self::rms), oldest first into `out` (at most
    /// [`MAX_TAP_READ`] samples). `false` for a track not in the plan, before enough was
    /// written, or when the audio thread overwrote them while they were copied (call again).
    ///
    /// Opt-in by reading, like [`short_term_lufs`](Self::short_term_lufs): a track is tapped
    /// only while someone calls this for it, and stops about 5 s after the last call. A
    /// track nobody reads costs the audio thread one relaxed load per block.
    pub fn track_samples(&self, id: TrackId, out: &mut [f32]) -> bool {
        let Some(tap) = self.track_tap(id) else {
            return false;
        };
        tap.request();
        tap.read_latest(out)
    }
}

/// Turns a track's tapped samples into a magnitude spectrum (Hann window), on the reader's
/// thread. One per view; allocates only in [`new`](Self::new).
pub struct SpectrumReader {
    fft: RealFft,
    window: Vec<f32>,
    samples: Vec<f32>,
    spectrum: Vec<Complex32>,
    levels: Vec<f32>,
    /// Sum of the window, for the amplitude scale.
    window_sum: f32,
}

impl core::fmt::Debug for SpectrumReader {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SpectrumReader")
            .field("size", &self.samples.len())
            .finish_non_exhaustive()
    }
}

impl SpectrumReader {
    /// A reader of `size` samples: even, from 16 up to [`MAX_TAP_READ`] (clamped). The
    /// resolution is `sample_rate / size` Hz per bin.
    ///
    /// # Errors
    /// The FFT planner's error (not expected for the even sizes this asks for).
    pub fn new(size: usize) -> Result<Self, FftError> {
        let size = (size.clamp(16, MAX_TAP_READ) / 2) * 2;
        #[allow(clippy::cast_precision_loss, reason = "window position")]
        let window: Vec<f32> = (0..size)
            .map(|i| {
                let x = core::f64::consts::TAU * i as f64 / size as f64;
                #[allow(clippy::cast_possible_truncation, reason = "a window value")]
                let w = (0.5 - 0.5 * x.cos()) as f32;
                w
            })
            .collect();
        let window_sum = window.iter().sum::<f32>().max(1e-9);
        let fft = RealFft::new(size)?;
        let bins = fft.bins();
        Ok(Self {
            fft,
            window,
            samples: vec![0.0; size],
            spectrum: vec![Complex32::default(); bins],
            levels: vec![0.0; bins],
            window_sum,
        })
    }

    /// Samples per transform.
    pub fn size(&self) -> usize {
        self.samples.len()
    }

    /// Width of one bin in Hz at `sample_rate`.
    pub fn bin_hz(&self, sample_rate: f64) -> f64 {
        #[allow(clippy::cast_precision_loss, reason = "a transform size")]
        let size = self.samples.len() as f64;
        sample_rate / size
    }

    /// The spectrum of `id`'s newest samples: per bin (0 to Nyquist) the level in dBFS of a
    /// sine at that bin's frequency (floored at -140). `None` when
    /// [`MeterBank::track_samples`] has nothing this time (the first calls after the view
    /// opens, a track not in the plan, a raced read).
    pub fn read(&mut self, meters: &MeterBank, id: TrackId) -> Option<&[f32]> {
        if !meters.track_samples(id, &mut self.samples) {
            return None;
        }
        for (s, w) in self.samples.iter_mut().zip(&self.window) {
            *s *= w;
        }
        self.fft.forward(&self.samples, &mut self.spectrum);
        let scale = 2.0 / self.window_sum;
        for (level, x) in self.levels.iter_mut().zip(&self.spectrum) {
            let amplitude = x.norm() * scale;
            *level = (20.0 * amplitude.max(1e-7).log10()).max(-140.0);
        }
        Some(&self.levels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperion_core::AudioBuffer;

    fn block(tap: &SampleTap, values: &[f32]) {
        let mut buffer = AudioBuffer::new(2, values.len());
        buffer.set_frames(values.len());
        buffer.channel_mut(0).copy_from_slice(values);
        buffer.channel_mut(1).copy_from_slice(values);
        tap.push(&buffer.view());
    }

    #[test]
    fn the_tap_returns_the_newest_samples_in_order_across_the_ring_seam() {
        let tap = SampleTap::new();
        let mut out = [0.0f32; 8];
        assert!(!tap.read_latest(&mut out));
        #[allow(clippy::cast_precision_loss, reason = "test ramp")]
        let ramp: Vec<f32> = (0..TAP_CAPACITY + 5).map(|i| i as f32).collect();
        for chunk in ramp.chunks(512) {
            block(&tap, chunk);
        }
        assert!(tap.read_latest(&mut out));
        #[allow(clippy::cast_precision_loss, reason = "test ramp")]
        let expect: Vec<f32> = (TAP_CAPACITY - 3..TAP_CAPACITY + 5)
            .map(|i| i as f32)
            .collect();
        assert_eq!(out.to_vec(), expect);
        let mut too_long = vec![0.0f32; MAX_TAP_READ + 1];
        assert!(!tap.read_latest(&mut too_long));
        // A block longer than the ring keeps its newest samples.
        let long: Vec<f32> = vec![7.0; TAP_CAPACITY + 100];
        block(&tap, &long);
        assert!(tap.read_latest(&mut out));
        assert!(out.iter().all(|v| (*v - 7.0).abs() < 1e-6));
    }

    #[test]
    fn a_read_that_raced_the_writer_reports_nothing() {
        let tap = SampleTap::new();
        let ones = vec![1.0f32; TAP_CAPACITY];
        block(&tap, &ones);
        // The writer has begun a block that reuses the slots of the samples a read wants.
        tap.begun.store(
            tap.written.load(Ordering::Relaxed) + MAX_TAP_READ as u64 + 1,
            Ordering::Relaxed,
        );
        let mut out = vec![0.0f32; MAX_TAP_READ];
        assert!(!tap.read_latest(&mut out));
        // A shorter read of the newest samples is still intact.
        let mut short = vec![0.0f32; MAX_TAP_READ - 2];
        assert!(tap.read_latest(&mut short));
    }

    #[test]
    fn mono_and_bad_samples_and_the_request_flag() {
        let tap = SampleTap::new();
        assert!(!tap.take_request());
        tap.request();
        assert!(tap.take_request());
        assert!(!tap.take_request());
        let mut buffer = AudioBuffer::new(1, 4);
        buffer.set_frames(4);
        buffer
            .channel_mut(0)
            .copy_from_slice(&[0.5, f32::NAN, -0.25, f32::INFINITY]);
        tap.push(&buffer.view());
        let mut out = [9.0f32; 4];
        assert!(tap.read_latest(&mut out));
        let expect = [0.5f32, 0.0, -0.25, 0.0];
        assert!(
            out.iter().zip(&expect).all(|(a, b)| (a - b).abs() < 1e-9),
            "{out:?}"
        );
    }

    #[test]
    fn the_spectrum_reader_sizes_and_bins() {
        let size = |n: usize| SpectrumReader::new(n).map_or(0, |r| r.size());
        assert_eq!(size(1001), 1000);
        assert_eq!(size(1), 16);
        assert_eq!(size(1 << 20), MAX_TAP_READ);
        let reader = SpectrumReader::new(1000).ok();
        let bin = reader.map_or(0.0, |r| r.bin_hz(48_000.0));
        assert!((bin - 48.0).abs() < 1e-9);
    }
}
