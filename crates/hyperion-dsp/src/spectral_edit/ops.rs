//! Selection-aware spectral operations: the in-memory STFT matrix, masked gain (attenuate,
//! isolate), blending a processed region back through the selection mask, and the removed
//! component ("delta") of an edit.
//! They behave as in 1.x.

use core::ops::Range;

use crate::spectral::Complex32;

use super::document::Planar;
use super::lpc::fill::{Carried, widened};
use super::selection::Selection;
use super::stft::{
    EditWindow, OfflineStft, StftLayout, overlap_add, process_frames, window_energy,
};
use super::{Job, SpectralError, db_to_gain, smooth_step};

/// Largest matrix [`SpectralMatrix::analyse`] builds: 1400 MiB (legacy).
pub const MAX_MATRIX_BYTES: usize = 1400 << 20;

/// Processing layout for a sample rate (a window of about 43 ms): order 11, 12 above 64 kHz,
/// 13 above 128 kHz, 10 below 30 kHz, plus `extra_order`; overlap 4, Hann.
pub fn default_stft_for(sample_rate: f64, extra_order: i32) -> StftLayout {
    let mut order: i32 = 11;
    if sample_rate > 64_000.0 {
        order = 12;
    }
    if sample_rate > 128_000.0 {
        order = 13;
    }
    if sample_rate < 30_000.0 {
        order = 10;
    }
    let order = u32::try_from((order + extra_order).max(0)).unwrap_or(0);
    StftLayout::for_resolution(order, 4, EditWindow::Hann)
}

/// The full complex STFT of a buffer, kept in memory (`[channel][frame][bin]`), for edits that
/// need to look across the whole region.
#[derive(Debug, Clone)]
pub struct SpectralMatrix {
    layout: StftLayout,
    channels: usize,
    frames: usize,
    bins: usize,
    samples: usize,
    data: Vec<Complex32>,
}

impl SpectralMatrix {
    /// Bytes the matrix of `channels × samples` would take.
    pub fn estimate_bytes(layout: &StftLayout, channels: usize, samples: usize) -> usize {
        channels * layout.num_frames(samples) * layout.bins() * size_of::<Complex32>()
    }

    /// Analyses `input`. `None` when the matrix would exceed [`MAX_MATRIX_BYTES`].
    ///
    /// # Errors
    /// [`SpectralError::ChannelLengthMismatch`], [`SpectralError::Fft`].
    pub fn analyse(input: &[Vec<f32>], layout: &StftLayout) -> Result<Option<Self>, SpectralError> {
        let samples = input.first().map_or(0, Vec::len);
        if input.iter().any(|c| c.len() != samples) {
            return Err(SpectralError::ChannelLengthMismatch);
        }
        if Self::estimate_bytes(layout, input.len(), samples) > MAX_MATRIX_BYTES {
            return Ok(None);
        }
        let frames = layout.num_frames(samples);
        let bins = layout.bins();
        let mut m = Self {
            layout: *layout,
            channels: input.len(),
            frames,
            bins,
            samples,
            data: vec![Complex32::new(0.0, 0.0); input.len() * frames * bins],
        };
        let mut stft = OfflineStft::new(*layout)?;
        for (ch, signal) in input.iter().enumerate() {
            for f in 0..frames {
                stft.forward(signal, layout.frame_start(f), m.frame_mut(ch, f));
            }
        }
        Ok(Some(m))
    }

    /// The layout.
    pub fn layout(&self) -> &StftLayout {
        &self.layout
    }

    /// Channels.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Frames.
    pub fn frames(&self) -> usize {
        self.frames
    }

    /// Bins per frame.
    pub fn bins(&self) -> usize {
        self.bins
    }

    /// Samples of the analysed signal.
    pub fn samples(&self) -> usize {
        self.samples
    }

    /// Bins of `frame` of `channel`.
    ///
    /// # Panics
    /// If `channel` or `frame` is out of range.
    pub fn frame(&self, channel: usize, frame: usize) -> &[Complex32] {
        let o = (channel * self.frames + frame) * self.bins;
        &self.data[o..o + self.bins]
    }

    /// Mutable bins of `frame` of `channel`.
    ///
    /// # Panics
    /// If `channel` or `frame` is out of range.
    pub fn frame_mut(&mut self, channel: usize, frame: usize) -> &mut [Complex32] {
        let o = (channel * self.frames + frame) * self.bins;
        &mut self.data[o..o + self.bins]
    }

    /// Resynthesises the matrix (overlap-add, divided by the window energy).
    ///
    /// # Errors
    /// [`SpectralError::Fft`].
    pub fn synthesise(&self) -> Result<Planar, SpectralError> {
        let mut stft = OfflineStft::new(self.layout)?;
        let norm = window_energy(&self.layout, stft.window(), self.samples);
        let mut frame = vec![0.0f32; self.layout.size()];
        let mut out = vec![vec![0.0f32; self.samples]; self.channels];
        for (ch, dst) in out.iter_mut().enumerate() {
            for f in 0..self.frames {
                stft.inverse(self.frame(ch, f), &mut frame);
                overlap_add(dst, &frame, self.layout.frame_start(f));
            }
            for (d, &w) in dst.iter_mut().zip(&norm) {
                *d = if w > 1.0e-6 { *d / w } else { 0.0 };
            }
        }
        Ok(out)
    }
}

/// Where a region sits: its sample rate and the absolute sample index of its first sample (the
/// selection uses absolute times).
#[derive(Debug, Clone, Copy)]
pub struct Region<'a> {
    /// Sample rate.
    pub sample_rate: f64,
    /// Absolute index of the region's first sample.
    pub start: usize,
    /// The selection.
    pub selection: &'a Selection,
}

impl Region<'_> {
    fn time_of(&self, sample: f64) -> f64 {
        (self.start as f64 + sample) / self.sample_rate
    }

    /// Every sample the selection touches, of a region of `len` samples.
    pub(super) fn place(&self, len: usize) -> Range<usize> {
        /// Share of a sample by which an edge may miss a whole sample through rounding.
        const EXACT: f64 = 1e-4;
        let sel = self.selection;
        let inside = |edge: f64| (edge as i64 - self.start as i64).clamp(0, len as i64) as usize;
        let start = inside((sel.t0 * self.sample_rate + EXACT).floor());
        let end = inside((sel.t1 * self.sample_rate - EXACT).ceil());
        start..end.max(start)
    }

    /// Samples within which a changed place and the sound around it give way to each other: the
    /// feather of the selection, at least 1 ms.
    pub(super) fn ramp(&self) -> usize {
        let ms = f64::from(self.selection.feather_ms.max(1.0));
        (ms * 0.001 * self.sample_rate).round() as usize
    }
}

/// Applies the gain law `gain_for(w)` (`w` = mask weight `0..=1`) inside the selection and
/// `outside_gain` outside it, to the selected channels of `audio`. A pure time selection is
/// gained per sample; anything with a frequency limit per STFT bin (one order smaller for
/// selections under 80 ms; overlap time weighting so short events are fully caught).
///
/// # Errors
/// [`SpectralError::Cancelled`] and the STFT errors.
pub fn apply_masked_gain(
    audio: &mut [Vec<f32>],
    region: &Region<'_>,
    gain_for: impl Fn(f32) -> f32,
    outside_gain: f32,
    job: &mut Job<'_>,
) -> Result<(), SpectralError> {
    let sel = region.selection;
    let channels = audio.len();
    if !sel.has_frequency_limit() {
        for (ch, data) in audio.iter_mut().enumerate() {
            if !sel.includes_channel(ch) {
                continue;
            }
            for (i, d) in data.iter_mut().enumerate() {
                let w = if sel.is_empty() {
                    1.0
                } else {
                    sel.time_weight(region.time_of(i as f64))
                };
                *d *= if w > 0.0 {
                    gain_for(w) * w + outside_gain * (1.0 - w)
                } else {
                    outside_gain
                };
            }
            job.report((ch + 1) as f64 / channels as f64)?;
        }
        return Ok(());
    }
    let sr = region.sample_rate;
    let layout = default_stft_for(sr, if sel.length_seconds() < 0.08 { -1 } else { 0 });
    let half_window = layout.size() as f64 * 0.5 / sr;
    let hz: Vec<f64> = (0..layout.bins()).map(|b| layout.bin_hz(b, sr)).collect();
    let input: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
    let out = process_frames(&input, &layout, job, |ch, frame, bins| {
        if !sel.includes_channel(ch) {
            return;
        }
        let t = region.time_of(layout.frame_start(frame) as f64 + layout.size() as f64 * 0.5);
        let tw = sel.frame_time_weight(t, half_window, true);
        if tw <= 0.0 {
            if outside_gain != 1.0 {
                bins.iter_mut().for_each(|b| *b *= outside_gain);
            }
            return;
        }
        for (b, &f) in bins.iter_mut().zip(&hz) {
            let g = gain_for(sel.frequency_weight_at(t, f));
            *b *= tw * g + (1.0 - tw) * outside_gain;
        }
    })?;
    for (ch, (dst, src)) in audio.iter_mut().zip(out).enumerate() {
        if sel.includes_channel(ch) {
            *dst = src;
        }
    }
    Ok(())
}

/// Attenuate / Gain: `gain_db` inside the selection (`1 + w (g - 1)`), unchanged outside. With a
/// pure time selection the feather is for the sound that runs into the place; what begins or
/// ends right at an edge gets the whole gain there.
///
/// # Errors
/// As [`apply_masked_gain`].
pub fn spectral_gain(
    audio: &mut [Vec<f32>],
    region: &Region<'_>,
    gain_db: f32,
    job: &mut Job<'_>,
) -> Result<(), SpectralError> {
    let g = db_to_gain(gain_db);
    let sel = region.selection;
    if sel.has_frequency_limit() || sel.is_empty() {
        return apply_masked_gain(audio, region, |w| 1.0 + w * (g - 1.0), 1.0, job);
    }
    let channels = audio.len();
    for (ch, data) in audio.iter_mut().enumerate() {
        if !sel.includes_channel(ch) {
            continue;
        }
        let place = widened(data, &region.place(data.len()), region.sample_rate);
        gain_place(data, &place, g, region.ramp());
        job.report((ch + 1) as f64 / channels as f64)?;
    }
    Ok(())
}

/// Applies `gain` to `x[place]`. The sound around, carried on into the place, keeps its level at
/// the edge and comes down (or up) to the gain within `ramp` samples.
fn gain_place(x: &mut [f32], place: &Range<usize>, gain: f32, ramp: usize) {
    let ramp = ramp.min(place.len() / 2);
    if ramp == 0 {
        x[place.clone()].iter_mut().for_each(|v| *v *= gain);
        return;
    }
    let carried = Carried::new(x, place, ramp);
    // What is left of the way from 1 to the gain, `i` samples inside an edge.
    let rest = |i: usize| {
        let w = smooth_step(i as f32 / ramp as f32);
        (1.0 - w * w) * (1.0 - gain)
    };
    // Without sound to carry on, the place itself is the best guess of it.
    let around = |side: &[f64], i: usize, own: f32| side.get(i).map_or(own, |&v| v as f32);
    let len = place.len();
    for (i, v) in x[place.clone()].iter_mut().enumerate() {
        let own = *v;
        let j = len - 1 - i;
        *v = gain * own;
        if i < ramp {
            *v += rest(i) * around(&carried.before, i, own);
        }
        if j < ramp {
            *v += rest(j) * around(&carried.after, j, own);
        }
    }
}

/// Isolate Selection: keeps the selected sound, the rest of the selected time range goes down
/// to `residual_db` (-99 dB and below is silence); outside the time range unchanged, or also at
/// the residual with `silence_outside`.
///
/// # Errors
/// As [`apply_masked_gain`].
pub fn spectral_isolate(
    audio: &mut [Vec<f32>],
    region: &Region<'_>,
    residual_db: f32,
    silence_outside: bool,
    job: &mut Job<'_>,
) -> Result<(), SpectralError> {
    let residual = if residual_db <= -99.0 {
        0.0
    } else {
        db_to_gain(residual_db)
    };
    let outside = if silence_outside { residual } else { 1.0 };
    apply_masked_gain(
        audio,
        region,
        |w| residual + w * (1.0 - residual),
        outside,
        job,
    )
}

/// Blends `processed` into `original` through the selection mask (in place in `processed`):
/// unselected channels revert; a time selection crossfades per sample; a selection with a
/// frequency limit adds `ISTFT(W · STFT(processed - original))` to the original.
///
/// # Errors
/// [`SpectralError::Cancelled`] and the STFT errors.
pub fn blend_with_selection(
    original: &[Vec<f32>],
    processed: &mut [Vec<f32>],
    region: &Region<'_>,
    job: &mut Job<'_>,
) -> Result<(), SpectralError> {
    let sel = region.selection;
    let channels = original.len().min(processed.len());
    if sel.is_empty() {
        for ch in 0..channels {
            if !sel.includes_channel(ch) {
                processed[ch].copy_from_slice(&original[ch]);
            }
        }
        return Ok(());
    }
    if !sel.has_frequency_limit() {
        for ch in 0..channels {
            let (o, p) = (&original[ch], &mut processed[ch]);
            if !sel.includes_channel(ch) {
                p.copy_from_slice(o);
                continue;
            }
            for (i, (pv, &ov)) in p.iter_mut().zip(o).enumerate() {
                let w = sel.time_weight(region.time_of(i as f64));
                *pv = ov + w * (*pv - ov);
            }
        }
        return Ok(());
    }
    let diff: Planar = (0..channels)
        .map(|ch| {
            processed[ch]
                .iter()
                .zip(&original[ch])
                .map(|(p, o)| p - o)
                .collect()
        })
        .collect();
    let sr = region.sample_rate;
    let layout = default_stft_for(sr, 0);
    let hz: Vec<f64> = (0..layout.bins()).map(|b| layout.bin_hz(b, sr)).collect();
    let input: Vec<&[f32]> = diff.iter().map(Vec::as_slice).collect();
    let zero = Complex32::new(0.0, 0.0);
    let masked = process_frames(&input, &layout, job, |ch, frame, bins| {
        let t = region.time_of(layout.frame_start(frame) as f64 + layout.size() as f64 * 0.5);
        if !sel.includes_channel(ch) || sel.time_weight(t) <= 0.0 {
            bins.fill(zero);
            return;
        }
        for (b, &f) in bins.iter_mut().zip(&hz) {
            *b *= sel.weight(t, f);
        }
    })?;
    for ch in 0..channels {
        for ((p, &o), &m) in processed[ch].iter_mut().zip(&original[ch]).zip(&masked[ch]) {
            *p = o + m;
        }
    }
    Ok(())
}

/// The component an edit removed (`original - replacement` over the replaced range), for
/// "listen to what is removed". Silence when the edit changed the length.
pub fn delta_of(
    original: &[Vec<f32>],
    start: usize,
    replaced: usize,
    replacement: &[Vec<f32>],
) -> Planar {
    let len = replacement.first().map_or(0, Vec::len);
    if replaced != len || original.is_empty() {
        return vec![vec![0.0; len]; replacement.len()];
    }
    replacement
        .iter()
        .enumerate()
        .map(|(ch, r)| {
            let o = &original[ch.min(original.len() - 1)][start..start + len];
            o.iter().zip(r).map(|(o, r)| o - r).collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 48_000.0;

    fn tones(len: usize, freqs: &[f64]) -> Vec<f32> {
        (0..len)
            .map(|i| {
                freqs
                    .iter()
                    .map(|f| (2.0 * core::f64::consts::PI * f * i as f64 / SR).sin() * 0.3)
                    .sum::<f64>() as f32
            })
            .collect()
    }

    /// Amplitude of `freq` in `x[a..b]` (Hann-windowed single-bin DFT, normalised to a sine's
    /// peak).
    fn level(x: &[f32], a: usize, b: usize, freq: f64) -> f64 {
        let n = b - a;
        let (mut re, mut im, mut wsum) = (0.0, 0.0, 0.0);
        for (k, &v) in x[a..b].iter().enumerate() {
            let w = 0.5 - 0.5 * (2.0 * core::f64::consts::PI * k as f64 / n as f64).cos();
            let ph = 2.0 * core::f64::consts::PI * freq * (a + k) as f64 / SR;
            re += f64::from(v) * w * ph.cos();
            im += f64::from(v) * w * ph.sin();
            wsum += w;
        }
        2.0 * (re * re + im * im).sqrt() / wsum
    }

    fn db(x: f64) -> f64 {
        20.0 * x.log10()
    }

    #[test]
    fn default_layout_follows_the_sample_rate() {
        assert_eq!(default_stft_for(44_100.0, 0).order(), 11);
        assert_eq!(default_stft_for(96_000.0, 0).order(), 12);
        assert_eq!(default_stft_for(192_000.0, 0).order(), 13);
        assert_eq!(default_stft_for(22_050.0, 0).order(), 10);
        assert_eq!(default_stft_for(48_000.0, -1).order(), 10);
        assert_eq!(default_stft_for(8_000.0, -9).order(), 8, "clamped");
        let l = default_stft_for(48_000.0, 0);
        assert_eq!((l.overlap(), l.window()), (4, EditWindow::Hann));
    }

    #[test]
    fn matrix_round_trips_and_refuses_huge_inputs() {
        let a = tones(5000, &[440.0, 3000.0]);
        let layout = StftLayout::for_resolution(9, 4, EditWindow::Hann);
        let m = SpectralMatrix::analyse(&[a.clone(), a.clone()], &layout)
            .unwrap()
            .unwrap();
        assert_eq!(
            (m.channels(), m.frames(), m.bins(), m.samples()),
            (2, layout.num_frames(5000), 257, 5000)
        );
        let out = m.synthesise().unwrap();
        let err = out[1]
            .iter()
            .zip(&a)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0, f32::max);
        assert!(err < 2e-5, "{err}");
        // 2 channels × 1 hour at 48 kHz, order 11: about 1.5 GB of bins.
        let big = default_stft_for(SR, 0);
        assert!(SpectralMatrix::estimate_bytes(&big, 2, 3600 * 48_000) > MAX_MATRIX_BYTES);
    }

    #[test]
    fn time_selection_gain_is_per_sample_with_feathered_edges() {
        let mut audio = vec![vec![1.0f32; 48_000]];
        let sel = Selection::time(0.25, 0.75);
        let region = Region {
            sample_rate: SR,
            start: 0,
            selection: &sel,
        };
        spectral_gain(&mut audio, &region, -6.0, &mut Job::new()).unwrap();
        let g = db_to_gain(-6.0);
        assert_eq!(audio[0][1000], 1.0);
        assert!((audio[0][24_000] - g).abs() < 1e-6);
        // 2 ms into the 4 ms feather: w = 0.5, and the legacy law weights twice:
        // (1 + w (g - 1)) w + (1 - w) = 0.75 + 0.25 g.
        let i = 12_000 + 96;
        assert!(
            (audio[0][i] - (0.75 + 0.25 * g)).abs() < 1e-3,
            "{}",
            audio[0][i]
        );
    }

    /// A burst that begins and ends as sharply as the selection goes down as a whole: nothing of
    /// it stays at the edges as a click, and the tone under it has no step.
    #[test]
    fn gain_takes_a_sharp_burst_down_to_its_edges() {
        let clean = tones(48_000, &[220.0, 660.0]);
        let place = 24_000..26_400;
        let mut x = clean.clone();
        for (i, v) in x[place.clone()].iter_mut().enumerate() {
            *v += if i.is_multiple_of(2) { 0.5 } else { -0.5 };
        }
        let sel = Selection::time(0.5, 0.55);
        let region = Region {
            sample_rate: SR,
            start: 0,
            selection: &sel,
        };
        let mut audio = vec![x];
        spectral_gain(&mut audio, &region, -40.0, &mut Job::new()).unwrap();
        let y = &audio[0];
        // The third difference is deaf to the tones and hears every step.
        let rough = |x: &[f32], i: usize| (x[i + 3] - 3.0 * x[i + 2] + 3.0 * x[i + 1] - x[i]).abs();
        for edge in [place.start, place.end] {
            let most = (edge - 400..edge + 400).fold(0.0f32, |m, i| m.max(rough(y, i)));
            assert!(most < 0.06, "{most} at {edge}");
        }
        assert_eq!(y[..place.start], clean[..place.start]);
        assert_eq!(y[place.end..], clean[place.end..]);
        let g = db_to_gain(-40.0);
        assert!((y[25_200] - g * (clean[25_200] + 0.5)).abs() < 1e-6);
    }

    #[test]
    fn band_selection_attenuates_only_its_band() {
        let len = 48_000;
        let mut audio = vec![tones(len, &[1000.0, 5000.0])];
        let original = audio.clone();
        let sel = Selection::rect(0.25, 0.75, 4000.0, 6000.0);
        let region = Region {
            sample_rate: SR,
            start: 0,
            selection: &sel,
        };
        spectral_gain(&mut audio, &region, -60.0, &mut Job::new()).unwrap();
        let (a, b) = (18_000, 30_000); // well inside the selection
        let drop5k = db(level(&original[0], a, b, 5000.0)) - db(level(&audio[0], a, b, 5000.0));
        let drop1k = db(level(&original[0], a, b, 1000.0)) - db(level(&audio[0], a, b, 1000.0));
        assert!(drop5k > 40.0, "5 kHz down {drop5k} dB");
        assert!(drop1k.abs() < 0.05, "1 kHz changed {drop1k} dB");
        // Outside the time range nothing changes.
        let outside =
            db(level(&original[0], 2000, 8000, 5000.0)) - db(level(&audio[0], 2000, 8000, 5000.0));
        assert!(outside.abs() < 0.05, "{outside}");
    }

    #[test]
    fn isolate_keeps_the_band_and_silences_the_rest_of_the_range() {
        let len = 48_000;
        let mut audio = vec![tones(len, &[1000.0, 5000.0])];
        let original = audio.clone();
        let sel = Selection::rect(0.25, 0.75, 4000.0, 6000.0);
        let region = Region {
            sample_rate: SR,
            start: 0,
            selection: &sel,
        };
        spectral_isolate(&mut audio, &region, -100.0, false, &mut Job::new()).unwrap();
        let (a, b) = (18_000, 30_000);
        let kept = db(level(&original[0], a, b, 5000.0)) - db(level(&audio[0], a, b, 5000.0));
        let gone = db(level(&original[0], a, b, 1000.0)) - db(level(&audio[0], a, b, 1000.0));
        assert!(kept.abs() < 0.05, "{kept}");
        assert!(gone > 40.0, "{gone}");
        let outside =
            db(level(&original[0], 2000, 8000, 1000.0)) - db(level(&audio[0], 2000, 8000, 1000.0));
        assert!(outside.abs() < 0.05, "{outside}");
    }

    #[test]
    fn blend_applies_the_difference_only_inside_the_mask() {
        let len = 48_000;
        let original = vec![tones(len, &[1000.0, 5000.0]), tones(len, &[1000.0])];
        // "Processing" removed everything; the blend may only remove the selected band.
        let mut processed = vec![vec![0.0f32; len]; 2];
        let mut sel = Selection::rect(0.25, 0.75, 4000.0, 6000.0);
        sel.channel_mask = 0b01;
        let region = Region {
            sample_rate: SR,
            start: 0,
            selection: &sel,
        };
        blend_with_selection(&original, &mut processed, &region, &mut Job::new()).unwrap();
        let (a, b) = (18_000, 30_000);
        let drop5k = db(level(&original[0], a, b, 5000.0)) - db(level(&processed[0], a, b, 5000.0));
        let drop1k = db(level(&original[0], a, b, 1000.0)) - db(level(&processed[0], a, b, 1000.0));
        assert!(drop5k > 40.0, "{drop5k}");
        assert!(drop1k.abs() < 0.05, "{drop1k}");
        // Channel 1 is not selected: it reverts exactly.
        let err = processed[1]
            .iter()
            .zip(&original[1])
            .map(|(p, o)| (p - o).abs())
            .fold(0.0, f32::max);
        assert!(err < 2e-5, "{err}");

        // Time selection: per-sample crossfade.
        let sel = Selection::time(0.25, 0.75);
        let region = Region {
            sample_rate: SR,
            start: 0,
            selection: &sel,
        };
        let mut p = vec![vec![0.0f32; len]];
        let o = vec![vec![1.0f32; len]];
        blend_with_selection(&o, &mut p, &region, &mut Job::new()).unwrap();
        assert_eq!(p[0][1000], 1.0);
        assert_eq!(p[0][24_000], 0.0);
    }

    #[test]
    fn delta_is_what_the_edit_removed() {
        let original = vec![vec![1.0, 2.0, 3.0, 4.0]];
        let replacement = vec![vec![0.5, 1.0], vec![2.0, 2.0]];
        let d = delta_of(&original, 1, 2, &replacement);
        assert_eq!(d, vec![vec![1.5, 2.0], vec![0.0, 1.0]]);
        assert_eq!(
            delta_of(&original, 1, 3, &replacement),
            vec![vec![0.0; 2]; 2]
        );
    }
}
