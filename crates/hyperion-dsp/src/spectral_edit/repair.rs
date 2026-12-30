//! Spectral Repair (Attenuate, Replace, Pattern, Partials + Noise, Remove), Remove Selection and
//! Interpolate.
//!
//! Everything runs on the full in-memory [`SpectralMatrix`] of the region (context around the
//! selection included): reference statistics come from the frames just before / after the
//! selection (horizontal) or from the bins just below / above the masked run (vertical).
//!
//! A selection without a frequency limit is a place in time: every sample of it is repaired and
//! none outside it. A frame only touches what lies in its window, so such a frame is repaired
//! whole, its part outside the place is dropped, and the sound around is carried on into the
//! place to join the two.
//!
//! The random source is `XorShift32` with a Box-Muller transform and a fixed seed, so Replace
//! gives the same samples on every run. They are not the samples of HyperION 1.x, which used
//! another generator.

use core::f64::consts::PI;
use core::ops::Range;

use crate::random::XorShift32;
use crate::spectral::Complex32;

use super::lpc::fill::{Noise, fill_gap, join_inside, widened};
use super::ops::{Region, SpectralMatrix, default_stft_for};
use super::selection::Selection;
use super::stft::{EditWindow, OfflineStft, StftLayout};
use super::{Job, SpectralError, db_to_gain};

const K_EPS: f32 = 1.0e-12;
/// Longest selection [`interpolate`] accepts (seconds).
pub const MAX_INTERPOLATE_SECONDS: f64 = 4.0;
/// Longest gap 1.x's waveform (AR) method filled (samples); [`interpolate`] has no such limit.
pub const MAX_WAVEFORM_GAP: usize = 4096;
/// At most this many partials are rebuilt by Partials + Noise.
pub const MAX_PARTIALS: usize = 96;
const RNG_SEED: u32 = 0x5eed_1234;

/// Why a repair could not run.
#[derive(Debug)]
pub enum RepairError {
    /// Cancelled or an STFT error.
    Spectral(SpectralError),
    /// The region's spectrum would exceed the matrix memory limit.
    TooLong,
    /// Horizontal interpolation without clean audio on either side.
    NoReference,
    /// Pattern found no matching material within the search range.
    NoPattern,
    /// Interpolate: selection longer than [`MAX_INTERPOLATE_SECONDS`].
    SelectionTooLong,
    /// Interpolate (waveform): gap longer than [`MAX_WAVEFORM_GAP`] (1.x only).
    GapTooLong,
    /// Interpolate (waveform): not enough audio around the gap.
    NotEnoughContext,
}

impl core::fmt::Display for RepairError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Spectral(e) => e.fmt(f),
            Self::TooLong => f.write_str(
                "the selection is too long for Spectral Repair; split it into shorter pieces",
            ),
            Self::NoReference => f.write_str(
                "there is no clean audio around the selection to learn from; use vertical \
                 interpolation or select a shorter area",
            ),
            Self::NoPattern => f.write_str(
                "no matching pattern was found near the selection; increase the search range or \
                 use Replace",
            ),
            Self::SelectionTooLong => f.write_str("Interpolate works on gaps up to 4 seconds"),
            Self::GapTooLong => f.write_str("the waveform method supports gaps up to ~85 ms"),
            Self::NotEnoughContext => f.write_str("not enough audio around the gap"),
        }
    }
}

impl std::error::Error for RepairError {}

impl From<SpectralError> for RepairError {
    fn from(e: SpectralError) -> Self {
        Self::Spectral(e)
    }
}

/// What Spectral Repair does inside the selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepairMode {
    /// Pull bins louder than the reference (plus tolerance) down to it.
    #[default]
    Attenuate,
    /// Resynthesise the reference magnitude with natural variation, keeping the phase.
    Replace,
    /// Copy the best matching neighbouring material.
    Pattern,
    /// Rebuild tonal partials across the gap on top of the noise floor.
    PartialsNoise,
    /// Silence the selection.
    Remove,
}

/// Where the reference comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepairDirection {
    /// Before / after the selection, interpolated in time.
    #[default]
    Horizontal,
    /// Below / above the masked bins, interpolated in log frequency. A selection without a
    /// frequency limit has none, and is repaired from before and after it.
    Vertical,
    /// Geometric mean of both (as [`Self::Vertical`], only before and after without a frequency
    /// limit).
    Both,
}

/// STFT resolution choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepairResolution {
    /// One order finer in time under 30 ms, one finer in frequency for long band selections.
    #[default]
    Auto,
    /// 1024 at 48 kHz.
    FineTime,
    /// 2048 at 48 kHz.
    Balanced,
    /// 4096 at 48 kHz.
    FineFrequency,
    /// 8192 at 48 kHz.
    VeryFineFrequency,
}

/// Spectral Repair parameters (legacy defaults).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RepairOptions {
    /// Mode.
    pub mode: RepairMode,
    /// Reference direction.
    pub direction: RepairDirection,
    /// `0..=1` (legacy 0..100 %).
    pub strength: f32,
    /// Reference length on each side (seconds, 0.05..4).
    pub surround: f64,
    /// Attenuate: how far above the reference a bin may stay (dB, 0..18).
    pub tolerance_db: f32,
    /// Pattern: search range (seconds, 0.25..15).
    pub search: f64,
    /// STFT resolution.
    pub resolution: RepairResolution,
}

impl Default for RepairOptions {
    fn default() -> Self {
        Self {
            mode: RepairMode::Attenuate,
            direction: RepairDirection::Horizontal,
            strength: 1.0,
            surround: 0.5,
            tolerance_db: 1.5,
            search: 3.0,
            resolution: RepairResolution::Auto,
        }
    }
}

impl RepairOptions {
    /// Audio the caller should include around the selection (seconds).
    pub fn context_seconds(&self) -> f64 {
        self.surround
            + 0.2
            + if self.mode == RepairMode::Pattern {
                self.search
            } else {
                0.0
            }
    }

    /// The STFT layout for `selection` at `sample_rate`: order clamped to 9..=14, overlap 8
    /// for Partials + Noise, else 4, Hann.
    pub fn layout_for(&self, sample_rate: f64, selection: &Selection) -> StftLayout {
        let base = default_stft_for(sample_rate, 0).order() as i32;
        let order = match self.resolution {
            RepairResolution::Auto => {
                let len = selection.length_seconds();
                if len < 0.03 {
                    base - 1
                } else if len > 0.6 && selection.has_frequency_limit() {
                    base + 1
                } else {
                    base
                }
            }
            RepairResolution::FineTime => base - 1,
            RepairResolution::Balanced => base,
            RepairResolution::FineFrequency => base + 1,
            RepairResolution::VeryFineFrequency => base + 2,
        };
        let overlap = if self.mode == RepairMode::PartialsNoise {
            8
        } else {
            4
        };
        StftLayout::for_resolution(order.clamp(9, 14) as u32, overlap, EditWindow::Hann)
    }
}

/// `XorShift32` uniform and Box–Muller normal draws.
struct Rng(XorShift32);

impl Rng {
    fn unit(&mut self) -> f64 {
        (f64::from(self.0.next_u32()) + 1.0) / 4_294_967_297.0
    }

    fn phase(&mut self) -> f32 {
        ((self.unit() * 2.0 - 1.0) * PI) as f32
    }

    fn gauss(&mut self) -> f32 {
        let (u1, u2) = (self.unit(), self.unit());
        ((-2.0 * u1.ln()).sqrt() * (2.0 * PI * u2).cos()) as f32
    }
}

/// Mean and standard deviation of the log magnitude per bin over `frames`.
fn ref_stats(m: &SpectralMatrix, ch: usize, frames: &[usize]) -> (Vec<f32>, Vec<f32>) {
    let bins = m.bins();
    let mut mean = vec![0.0f32; bins];
    let mut sd = vec![0.0f32; bins];
    if frames.is_empty() {
        return (mean, sd);
    }
    for &f in frames {
        for (acc, x) in mean.iter_mut().zip(m.frame(ch, f)) {
            *acc += (x.norm() + K_EPS).ln();
        }
    }
    let count = frames.len() as f32;
    mean.iter_mut().for_each(|v| *v /= count);
    for &f in frames {
        for ((acc, x), mu) in sd.iter_mut().zip(m.frame(ch, f)).zip(&mean) {
            let d = (x.norm() + K_EPS).ln() - mu;
            *acc += d * d;
        }
    }
    sd.iter_mut().for_each(|v| *v = (*v / count).sqrt());
    (mean, sd)
}

/// Noise envelope of a reference spectrum: `min(r[b], (min + mean) / 2)` over `b ± 4`.
fn noise_floor_at(r: &[f32], b: usize) -> f32 {
    let lo = b.saturating_sub(4);
    let hi = (b + 4).min(r.len() - 1);
    let window = &r[lo..=hi];
    let mn = window.iter().fold(r[b], |m, &v| m.min(v));
    let mean = window.iter().sum::<f32>() / window.len() as f32;
    r[b].min(0.5 * (mn + mean))
}

/// Vertical reference: inside every masked run (`w > 0.001`) the log magnitude is interpolated
/// in log-bin space between the mean of `max(2, run / 4)` bins below and above it.
fn vertical_reference(mag: &[f32], w: &[f32], out: &mut [f32]) {
    let n = mag.len();
    out.copy_from_slice(mag);
    let log_eps = f64::from(K_EPS).ln();
    let mut b = 0;
    while b < n {
        if w[b] <= 0.001 {
            b += 1;
            continue;
        }
        let start = b;
        while b < n && w[b] > 0.001 {
            b += 1;
        }
        let end = b - 1;
        let k = ((end - start + 1) / 4).max(2);
        let log_of = |i: usize| f64::from((mag[i] + K_EPS).ln());
        let below: Vec<f64> = (start.saturating_sub(k)..start).map(log_of).collect();
        let above: Vec<f64> = (end + 1..=(end + k).min(n - 1)).map(log_of).collect();
        let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
        let lb = if !below.is_empty() {
            mean(&below)
        } else if !above.is_empty() {
            mean(&above)
        } else {
            log_eps
        };
        let la = if above.is_empty() { lb } else { mean(&above) };
        let lf_start = ((start as f64 - (k / 2) as f64).max(1.0)).ln();
        let lf_end = ((end + k / 2 + 1).max(2) as f64).ln();
        for (i, o) in out.iter_mut().enumerate().take(end + 1).skip(start) {
            let a = (((i.max(1) as f64).ln() - lf_start) / (lf_end - lf_start).max(1.0e-9))
                .clamp(0.0, 1.0);
            *o = ((1.0 - a) * lb + a * la).exp() as f32;
        }
    }
}

/// Frame offset of the material whose 3 edge frames on each side best match the selection's
/// surroundings (mean squared log-magnitude distance over the selected band, closer offsets
/// preferred by up to 2 %), never overlapping the selection. 0 when nothing fits.
fn find_pattern_offset(
    m: &SpectralMatrix,
    ch: usize,
    inside: &[usize],
    sel: &Selection,
    hz: &[f64],
    search_seconds: f64,
    sample_rate: f64,
) -> i64 {
    const EDGE: i64 = 3;
    let (Some(&first), Some(&last)) = (inside.first(), inside.last()) else {
        return 0;
    };
    let (f0, f1) = (first as i64, last as i64);
    let len = f1 - f0 + 1;
    let frames = m.frames() as i64;
    let search_frames = (search_seconds * sample_rate / m.layout().hop() as f64).ceil() as i64;
    let mid = 0.5 * (sel.t0 + sel.t1);
    let mut band: Vec<usize> = (0..m.bins())
        .filter(|&b| sel.frequency_weight_at(mid, hz[b]) > 0.0)
        .collect();
    if band.is_empty() {
        band = (0..m.bins()).collect();
    }
    let dist = |a: i64, b: i64| {
        let xa = m.frame(ch, a as usize);
        let xb = m.frame(ch, b as usize);
        band.iter()
            .map(|&k| {
                let d = (f64::from(xa[k].norm()) + 1.0e-9).ln()
                    - (f64::from(xb[k].norm()) + 1.0e-9).ln();
                d * d
            })
            .sum::<f64>()
            / band.len() as f64
    };
    let mut best = f64::INFINITY;
    let mut best_offset = 0;
    for off in -search_frames..=search_frames {
        let c0 = f0 + off;
        let c1 = c0 + len - 1;
        if c0 - EDGE < 0 || c1 + EDGE >= frames {
            continue;
        }
        if !(c1 + EDGE < f0 - EDGE || c0 - EDGE > f1 + EDGE) {
            continue;
        }
        let mut cost = 0.0;
        let mut count = 0;
        for e in 1..=EDGE {
            if f0 - e >= 0 {
                cost += dist(c0 - e, f0 - e);
                count += 1;
            }
            if f1 + e < frames {
                cost += dist(c1 + e, f1 + e);
                count += 1;
            }
        }
        if count == 0 {
            continue;
        }
        let cost =
            cost / f64::from(count) * (1.0 + 0.02 * off.abs() as f64 / search_frames.max(1) as f64);
        if cost < best {
            best = cost;
            best_offset = off;
        }
    }
    best_offset
}

/// The shift within half a `hop` of `shift` at which the 20 ms (at 48 kHz) on both sides of
/// `place` in `x` match best sample for sample: a copy that is off by a part of a wave does not
/// fit the sound around. `None` when no shift fits into `x`.
fn fine_shift(x: &[f32], place: &Range<usize>, shift: i64, hop: usize) -> Option<i64> {
    const BESIDE: usize = 960;
    let from = place.start.saturating_sub(BESIDE);
    let to = (place.end + BESIDE).min(x.len());
    let half = hop as i64 / 2;
    let mut best: Option<(f64, i64)> = None;
    for shift in shift - half..=shift + half {
        let (Ok(a), Ok(b)) = (
            usize::try_from(from as i64 + shift),
            usize::try_from(to as i64 + shift),
        ) else {
            continue;
        };
        if b > x.len() || (a < place.end && b > place.start) {
            continue;
        }
        let (mut both, mut here, mut there) = (0.0f64, 0.0f64, 0.0f64);
        let other = &x[a..b];
        for i in (from..place.start).chain(place.end..to) {
            let (v, w) = (f64::from(x[i]), f64::from(other[i - from]));
            both += v * w;
            here += v * v;
            there += w * w;
        }
        let likeness = both / (here * there + 1.0e-20).sqrt();
        if best.is_none_or(|(most, _)| likeness > most) {
            best = Some((likeness, shift));
        }
    }
    best.map(|(_, shift)| shift)
}

/// The frames whose window reaches into `place`.
fn frames_on(layout: &StftLayout, frames: usize, place: &Range<usize>) -> Vec<usize> {
    let (from, to) = (place.start as i64, place.end as i64);
    (0..frames)
        .filter(|&f| {
            let start = layout.frame_start(f);
            start < to && start + layout.size() as i64 > from
        })
        .collect()
}

/// Longest place (seconds) whose missing phases come from a fill of it. Beyond, a fill knows
/// nothing of the middle.
const LONGEST_FILL_SECONDS: f64 = 0.5;

/// `x` with `place` filled from both sides, when it is short enough and there is sound around.
fn with_place_filled(
    x: &[f32],
    place: &Range<usize>,
    sample_rate: f64,
    job: &Job<'_>,
) -> Result<Option<Vec<f32>>, SpectralError> {
    if place.len() as f64 > LONGEST_FILL_SECONDS * sample_rate {
        return Ok(None);
    }
    let mut filled = x.to_vec();
    let done = fill_gap(&mut filled, place, sample_rate, Noise::ByLength, job)?;
    Ok(done.then_some(filled))
}

/// Silences the place of a time selection, `strength` of the way.
fn silence_place(
    audio: &mut [Vec<f32>],
    region: &Region<'_>,
    strength: f32,
    job: &mut Job<'_>,
) -> Result<(), SpectralError> {
    let channels = audio.len();
    for (ch, data) in audio.iter_mut().enumerate() {
        if !region.selection.includes_channel(ch) {
            continue;
        }
        let place = widened(data, &region.place(data.len()), region.sample_rate);
        let nothing = vec![0.0; place.len()];
        join_inside(data, &place, &nothing, region.ramp(), strength);
        job.report((ch + 1) as f64 / channels as f64)?;
    }
    Ok(())
}

/// Where a repair of a time selection goes in one channel.
struct Place {
    samples: Range<usize>,
    /// Pattern: first sample of what is copied there. Otherwise the repaired spectrum goes there.
    copied_from: Option<usize>,
}

/// Spectrum of the periodic Hann window of length `n` at fractional bin offset `d`
/// (Dirichlet kernels with the window's linear phase).
fn hann_kernel(d: f64, n: usize) -> Complex32 {
    let nf = n as f64;
    let dirichlet = |x: f64| {
        let s = (PI * x / nf).sin();
        let mag = if s.abs() < 1.0e-12 {
            nf
        } else {
            (PI * x).sin() / s
        };
        realfft::num_complex::Complex64::from_polar(mag, -PI * x * (nf - 1.0) / nf)
    };
    let v = dirichlet(d) * 0.5 - dirichlet(d - 1.0) * 0.25 - dirichlet(d + 1.0) * 0.25;
    Complex32::new(v.re as f32, v.im as f32)
}

/// Prefix-sum box average over `±radius` bins (shrinking at the ends).
pub(crate) fn smooth_bins(v: &mut [f32], radius: usize) {
    if radius == 0 || v.is_empty() {
        return;
    }
    let n = v.len();
    let mut prefix = vec![0.0f64; n + 1];
    for i in 0..n {
        prefix[i + 1] = prefix[i] + f64::from(v[i]);
    }
    for (i, out) in v.iter_mut().enumerate() {
        let lo = i.saturating_sub(radius);
        let hi = (i + radius).min(n - 1);
        *out = ((prefix[hi + 1] - prefix[lo]) / (hi - lo + 1) as f64) as f32;
    }
}

#[derive(Debug, Clone, Copy)]
struct Peak {
    hz: f32,
    amp: f32,
    phase: f64,
}

#[derive(Debug, Clone, Copy)]
struct Partial {
    hz_start: f32,
    hz_end: f32,
    amp_start: f32,
    amp_end: f32,
    /// Phase at the start of `ref_frame`.
    ref_phase: f64,
    ref_frame: usize,
}

/// Peaks at least 3× (about 10 dB) above the 25-bin envelope, refined by parabolic
/// interpolation of the log magnitude; amplitude `4 |X| / N`, phase at the frame start.
fn find_peaks(x: &[Complex32], sample_rate: f64, n: usize) -> Vec<Peak> {
    let bins = x.len();
    let mag: Vec<f32> = x.iter().map(|c| c.norm()).collect();
    let mut env = mag.clone();
    smooth_bins(&mut env, 12);
    let mut peaks = Vec::new();
    for b in 2..bins.saturating_sub(2) {
        let v = mag[b];
        if v <= mag[b - 1] || v < mag[b + 1] || v < env[b] * 3.0 {
            continue;
        }
        let a = (f64::from(mag[b - 1]) + 1.0e-12).ln();
        let c = (f64::from(v) + 1.0e-12).ln();
        let d = (f64::from(mag[b + 1]) + 1.0e-12).ln();
        let denom = a - 2.0 * c + d;
        let delta = if denom.abs() > 1.0e-12 {
            (0.5 * (a - d) / denom).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        let peak_log = c - 0.25 * (a - d) * delta;
        peaks.push(Peak {
            hz: ((b as f64 + delta) * sample_rate / n as f64) as f32,
            amp: (4.0 * peak_log.exp() / n as f64) as f32,
            phase: f64::from(x[b].arg()) - f64::from(hann_kernel(-delta, n).arg()),
        });
    }
    peaks
}

/// Pairs the peaks of the last left and first right reference frames (within 0.04 octave);
/// unpaired peaks fade to silence across the gap. The loudest [`MAX_PARTIALS`] are kept.
fn match_partials(
    m: &SpectralMatrix,
    ch: usize,
    left_ref: &[usize],
    right_ref: &[usize],
    sample_rate: f64,
) -> Vec<Partial> {
    let n = m.layout().size();
    let f_l = left_ref.last().copied().unwrap_or(0);
    let f_r = right_ref.first().copied().unwrap_or(0);
    let left = if left_ref.is_empty() {
        Vec::new()
    } else {
        find_peaks(m.frame(ch, f_l), sample_rate, n)
    };
    let right = if right_ref.is_empty() {
        Vec::new()
    } else {
        find_peaks(m.frame(ch, f_r), sample_rate, n)
    };
    let mut used = vec![false; right.len()];
    let mut result = Vec::with_capacity(left.len() + right.len());
    for l in &left {
        let mut best = None;
        let mut best_d = 1.0e9f32;
        for (i, r) in right.iter().enumerate() {
            if used[i] {
                continue;
            }
            let d = (r.hz / l.hz).log2().abs();
            if d < 0.04 && d < best_d {
                best_d = d;
                best = Some(i);
            }
        }
        let (hz_end, amp_end) = match best {
            Some(i) => {
                used[i] = true;
                (right[i].hz, right[i].amp)
            }
            None => (l.hz, 0.0),
        };
        result.push(Partial {
            hz_start: l.hz,
            hz_end,
            amp_start: l.amp,
            amp_end,
            ref_phase: l.phase,
            ref_frame: f_l,
        });
    }
    for (r, _) in right.iter().zip(&used).filter(|(_, u)| !**u) {
        result.push(Partial {
            hz_start: r.hz,
            hz_end: r.hz,
            amp_start: 0.0,
            amp_end: r.amp,
            ref_phase: r.phase,
            ref_frame: f_r,
        });
    }
    result.sort_by(|a, b| {
        b.amp_start
            .max(b.amp_end)
            .total_cmp(&a.amp_start.max(a.amp_end))
    });
    result.truncate(MAX_PARTIALS);
    result
}

/// Adds every partial to frame `f` (frequency and amplitude glide linearly from the first to
/// the last selected frame; phase integrated from the reference frame), as the Hann kernel
/// over `k0 ± 3` bins weighted by the mask.
#[allow(clippy::too_many_arguments)]
fn add_partials(
    x: &mut [Complex32],
    w: &[f32],
    partials: &[Partial],
    f: usize,
    f_first: usize,
    f_last: usize,
    layout: &StftLayout,
    sample_rate: f64,
) {
    let n = layout.size();
    let span = f_last as f64 - f_first as f64;
    let a = if f_last > f_first {
        (f as f64 - f_first as f64) / span
    } else {
        0.5
    };
    for p in partials {
        let (hz0, hz1) = (f64::from(p.hz_start), f64::from(p.hz_end));
        let freq = hz0 + a * (hz1 - hz0);
        let amp = f64::from(p.amp_start) + a * f64::from(p.amp_end - p.amp_start);
        if amp <= 0.0 || freq <= 0.0 || freq >= sample_rate * 0.5 {
            continue;
        }
        let ref_a = if f_last > f_first {
            (p.ref_frame as f64 - f_first as f64) / span
        } else {
            0.0
        };
        let ref_freq = hz0 + ref_a.clamp(-2.0, 3.0) * (hz1 - hz0);
        let phase = p.ref_phase
            + 2.0 * PI / sample_rate
                * layout.hop() as f64
                * (f as f64 - p.ref_frame as f64)
                * 0.5
                * (ref_freq + freq);
        let rot = Complex32::from_polar(1.0, (phase % (2.0 * PI)) as f32);
        let k0 = freq * n as f64 / sample_rate;
        let kc = k0.round() as i64;
        for k in kc - 3..=kc + 3 {
            let Ok(k) = usize::try_from(k) else { continue };
            if k >= x.len() || w[k] <= 0.0 {
                continue;
            }
            let kern = hann_kernel(k as f64 - k0, n);
            x[k] += rot * kern * (w[k] * (amp * 0.5) as f32);
        }
    }
}

/// Spectral Repair of the selection in `audio` (the region with its context, see
/// [`RepairOptions::context_seconds`]). Only the selected channels are rewritten, and with a
/// time selection only the selected samples.
///
/// # Errors
/// [`RepairError::TooLong`], [`RepairError::NoReference`] (horizontal without surroundings,
/// except Remove), [`RepairError::NoPattern`], cancellation and STFT errors.
pub fn spectral_repair(
    audio: &mut [Vec<f32>],
    region: &Region<'_>,
    o: &RepairOptions,
    job: &mut Job<'_>,
) -> Result<(), RepairError> {
    let sel = region.selection;
    let sr = region.sample_rate;
    let strength = o.strength.clamp(0.0, 1.0);
    let whole = !sel.has_frequency_limit();
    if whole && o.mode == RepairMode::Remove {
        if !sel.is_empty() {
            silence_place(audio, region, strength, job)?;
        }
        return Ok(());
    }
    let layout = o.layout_for(sr, sel);
    let Some(mut m) = SpectralMatrix::analyse(audio, &layout)? else {
        return Err(RepairError::TooLong);
    };
    let original = m.clone();
    let size = layout.size() as f64;
    let half_win = size * 0.5 / sr;
    let frame_t: Vec<f64> = (0..m.frames())
        .map(|f| (region.start as f64 + layout.frame_start(f) as f64 + size * 0.5) / sr)
        .collect();
    let hz: Vec<f64> = (0..m.bins()).map(|b| layout.bin_hz(b, sr)).collect();

    let mut left_ref = Vec::new();
    let mut right_ref = Vec::new();
    let mut inside = Vec::new();
    for (f, &t) in frame_t.iter().enumerate() {
        if t + half_win < sel.t0 && t >= sel.t0 - o.surround - half_win {
            left_ref.push(f);
        } else if t - half_win > sel.t1 && t <= sel.t1 + o.surround + half_win {
            right_ref.push(f);
        }
        if sel.frame_time_weight(t, half_win, true) > 0.0 {
            inside.push(f);
        }
    }
    if inside.is_empty() {
        return Ok(());
    }
    let has_l = !left_ref.is_empty();
    let has_r = !right_ref.is_empty();
    if !has_l
        && !has_r
        && o.direction == RepairDirection::Horizontal
        && o.mode != RepairMode::Remove
    {
        return Err(RepairError::NoReference);
    }
    // Nothing lies above or below a place that holds every frequency.
    let direction = if whole && (has_l || has_r) {
        RepairDirection::Horizontal
    } else {
        o.direction
    };

    let mut rng = Rng(XorShift32::new(RNG_SEED));
    let tolerance = db_to_gain(o.tolerance_db);
    let bins = m.bins();
    let channels = m.channels();
    let mut mag = vec![0.0f32; bins];
    let mut w = vec![0.0f32; bins];
    let mut ref_h = vec![0.0f32; bins];
    let mut ref_v = vec![0.0f32; bins];
    let mut stft = OfflineStft::new(layout)?;
    let mut phases = vec![Complex32::new(0.0, 0.0); bins];
    let mut places: Vec<Option<Place>> = Vec::with_capacity(channels);
    for (ch, sound) in audio.iter().enumerate() {
        places.push(None);
        if !sel.includes_channel(ch) {
            continue;
        }
        let place = whole.then(|| widened(sound, &region.place(sound.len()), sr));
        if let Some(place) = &place {
            inside = frames_on(&layout, m.frames(), place);
        }
        let (Some(&f_first), Some(&f_last)) = (inside.first(), inside.last()) else {
            continue;
        };
        let (log_l, sd_l) = ref_stats(&original, ch, &left_ref);
        let (log_r, sd_r) = ref_stats(&original, ch, &right_ref);
        let pattern_offset = if o.mode == RepairMode::Pattern {
            let off = find_pattern_offset(&original, ch, &inside, sel, &hz, o.search, sr);
            if off == 0 {
                return Err(RepairError::NoPattern);
            }
            off
        } else {
            0
        };
        let mut filled = None;
        if let Some(place) = &place {
            let mut copied_from = None;
            if o.mode == RepairMode::Pattern {
                let hop = layout.hop();
                let shift = fine_shift(sound, place, pattern_offset * hop as i64, hop)
                    .ok_or(RepairError::NoPattern)?;
                copied_from = usize::try_from(place.start as i64 + shift).ok();
            } else if o.mode != RepairMode::Attenuate && (has_l || has_r) {
                filled = with_place_filled(sound, place, sr, job)?;
            }
            let copied = copied_from.is_some();
            places[ch] = Some(Place {
                samples: place.clone(),
                copied_from,
            });
            if copied {
                continue;
            }
        }
        let partials = if o.mode == RepairMode::PartialsNoise {
            match_partials(&original, ch, &left_ref, &right_ref, sr)
        } else {
            Vec::new()
        };

        for &f in &inside {
            job.check()?;
            let t = frame_t[f];
            // A place is repaired whole; its strength counts where it joins the sound around.
            let (tw, depth) = if whole {
                (1.0, 1.0)
            } else {
                (sel.frame_time_weight(t, half_win, true), strength)
            };
            let xo = original.frame(ch, f);
            // The phases of the damage would pull the repair towards it.
            let xp = if let Some(filled) = &filled {
                stft.forward(filled, layout.frame_start(f), &mut phases);
                &phases[..]
            } else {
                xo
            };
            let mut any = false;
            for b in 0..bins {
                mag[b] = xo[b].norm();
                w[b] = tw * sel.frequency_weight_at(t, hz[b]) * depth;
                any |= w[b] > 0.0;
            }
            if !any {
                continue;
            }
            let x = m.frame_mut(ch, f);
            if o.mode == RepairMode::Remove {
                for ((x, &xo), &wb) in x.iter_mut().zip(xo).zip(&w) {
                    *x = xo * (1.0 - wb);
                }
                continue;
            }
            let alpha = ((t - sel.t0) / sel.length_seconds().max(1.0e-6)).clamp(0.0, 1.0);
            for b in 0..bins {
                let lg = match (has_l, has_r) {
                    (true, true) => {
                        ((1.0 - alpha) * f64::from(log_l[b]) + alpha * f64::from(log_r[b])) as f32
                    }
                    (true, false) => log_l[b],
                    (false, true) => log_r[b],
                    (false, false) => (mag[b] + K_EPS).ln(),
                };
                ref_h[b] = lg.exp();
            }
            if direction != RepairDirection::Horizontal {
                vertical_reference(&mag, &w, &mut ref_v);
            }
            for b in 0..bins {
                let wb = w[b];
                if wb <= 0.0 {
                    continue;
                }
                let reference = match direction {
                    RepairDirection::Horizontal => ref_h[b],
                    RepairDirection::Vertical => ref_v[b],
                    RepairDirection::Both => (ref_h[b] * ref_v[b]).sqrt(),
                };
                match o.mode {
                    RepairMode::Attenuate => {
                        let limit = reference * tolerance;
                        let g = if mag[b] > limit {
                            limit / mag[b].max(K_EPS)
                        } else {
                            1.0
                        };
                        x[b] = xo[b] * (1.0 - wb * (1.0 - g));
                    }
                    RepairMode::Replace | RepairMode::PartialsNoise => {
                        let target = if o.mode == RepairMode::Replace {
                            // Keep the natural texture of noisy material.
                            let sd = 0.5
                                * (if has_l { sd_l[b] } else { 0.0 }
                                    + if has_r { sd_r[b] } else { 0.0 })
                                * if has_l && has_r { 1.0 } else { 2.0 };
                            reference * (rng.gauss() * sd.min(0.8) * 0.6).clamp(-2.0, 2.0).exp()
                        } else if direction == RepairDirection::Vertical {
                            noise_floor_at(&ref_v, b)
                        } else {
                            noise_floor_at(&ref_h, b)
                        };
                        let ph = if xp[b].norm() > 1.0e-7 {
                            xp[b].arg()
                        } else {
                            rng.phase()
                        };
                        x[b] = xo[b] + (Complex32::from_polar(target, ph) - xo[b]) * wb;
                    }
                    RepairMode::Pattern => {
                        let src = f as i64 + pattern_offset;
                        if let Ok(src) = usize::try_from(src)
                            && src < original.frames()
                        {
                            let s = original.frame(ch, src)[b];
                            x[b] = xo[b] + (s - xo[b]) * wb;
                        }
                    }
                    RepairMode::Remove => {}
                }
            }
            if o.mode == RepairMode::PartialsNoise {
                add_partials(x, &w, &partials, f, f_first, f_last, &layout, sr);
            }
        }
        job.report(0.8 * (ch + 1) as f64 / channels as f64)?;
    }
    let out = m.synthesise()?;
    for (ch, ((dst, src), place)) in audio.iter_mut().zip(out).zip(places).enumerate() {
        if let Some(Place {
            samples,
            copied_from,
        }) = place
        {
            let repaired = match copied_from {
                Some(from) => dst[from..from + samples.len()].to_vec(),
                None => src[samples.clone()].to_vec(),
            };
            join_inside(dst, &samples, &repaired, region.ramp(), strength);
        } else if !whole && sel.includes_channel(ch) {
            *dst = src;
        }
    }
    job.report(1.0)?;
    Ok(())
}

/// Remove Selection: rebuild the background from `surround` seconds around the selection
/// (Replace; vertical when the selection is within 50 ms of both region edges) or, with
/// `fill_background == false`, silence it.
///
/// # Errors
/// As [`spectral_repair`].
pub fn spectral_remove(
    audio: &mut [Vec<f32>],
    region: &Region<'_>,
    fill_background: bool,
    surround: f64,
    job: &mut Job<'_>,
) -> Result<(), RepairError> {
    let sel = region.selection;
    let sr = region.sample_rate;
    let mut o = RepairOptions {
        mode: if fill_background {
            RepairMode::Replace
        } else {
            RepairMode::Remove
        },
        surround,
        ..RepairOptions::default()
    };
    if fill_background {
        let len = audio.first().map_or(0, Vec::len);
        let no_left = sel.t0 - region.start as f64 / sr < 0.05;
        let no_right = (region.start + len) as f64 / sr - sel.t1 < 0.05;
        if no_left && no_right {
            o.direction = RepairDirection::Vertical;
        }
    }
    spectral_repair(audio, region, &o, job)
}

/// Interpolate method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InterpolateMethod {
    /// Waveform for time selections under 40 ms, spectral otherwise.
    #[default]
    Auto,
    /// The samples that fit best between both sides (least squares with models of high order up
    /// to 160 ms, a continuation from both sides beyond). What cannot be foretold, breath and
    /// hiss, stays out of short gaps unless the sound is mostly that.
    Waveform,
    /// Partials and noise: as Waveform, with all of the noise at any length, so the sound in the
    /// gap is as bright as around it. With a frequency range (or audio on one side only) it is
    /// Spectral Repair, Partials + Noise, horizontal.
    Spectral,
}

impl InterpolateMethod {
    /// The method that actually runs on `selection` (Auto resolved).
    #[must_use]
    pub fn resolved(self, selection: &Selection) -> Self {
        match self {
            Self::Auto if selection.length_seconds() < 0.04 && !selection.has_frequency_limit() => {
                Self::Waveform
            }
            Self::Auto => Self::Spectral,
            other => other,
        }
    }
}

/// Interpolate: rebuilds a damaged or missing section (up to 4 s) from both sides. Include
/// 0.6 s of context around the selection.
///
/// # Errors
/// [`RepairError::SelectionTooLong`], [`RepairError::NotEnoughContext`] and the
/// [`spectral_repair`] errors.
pub fn interpolate(
    audio: &mut [Vec<f32>],
    region: &Region<'_>,
    method: InterpolateMethod,
    job: &mut Job<'_>,
) -> Result<(), RepairError> {
    let sel = region.selection;
    if sel.length_seconds() > MAX_INTERPOLATE_SECONDS {
        return Err(RepairError::SelectionTooLong);
    }
    let waveform = method.resolved(sel) == InterpolateMethod::Waveform;
    if waveform || !sel.has_frequency_limit() {
        let noise = if waveform {
            Noise::ByLength
        } else {
            Noise::Full
        };
        let filled = fill_in_time(audio, region, noise, job)?;
        if filled {
            return Ok(());
        }
        if waveform {
            return Err(RepairError::NotEnoughContext);
        }
    }
    let o = RepairOptions {
        mode: RepairMode::PartialsNoise,
        ..RepairOptions::default()
    };
    spectral_repair(audio, region, &o, job)
}

/// Audio each side (samples) without which the Spectral method stays with Spectral Repair.
const LEAST_SPECTRAL_CONTEXT: usize = 2048;

/// Fills the time selection from both sides, sample by sample ([`fill_gap`]). `false` when there
/// is too little audio around the gap.
fn fill_in_time(
    audio: &mut [Vec<f32>],
    region: &Region<'_>,
    noise: Noise,
    job: &mut Job<'_>,
) -> Result<bool, RepairError> {
    // Spectral Repair copes better with a gap that has (almost) nothing on one side.
    let thin = |x: &Vec<f32>| {
        let gap = region.place(x.len());
        gap.start.min(x.len() - gap.end) < LEAST_SPECTRAL_CONTEXT
    };
    if noise == Noise::Full && audio.iter().any(thin) {
        return Ok(false);
    }
    let channels = audio.len();
    for (ch, data) in audio.iter_mut().enumerate() {
        job.check()?;
        if !region.selection.includes_channel(ch) {
            continue;
        }
        let gap = region.place(data.len());
        if !fill_gap(data, &gap, region.sample_rate, noise, job)? {
            return Ok(false);
        }
        job.report((ch + 1) as f64 / channels as f64)?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 48_000.0;

    fn sine(n: usize, hz: f64, amp: f32) -> Vec<f32> {
        (0..n)
            .map(|i| amp * (2.0 * PI * hz * i as f64 / SR).sin() as f32)
            .collect()
    }

    fn noise(n: usize, amp: f32, seed: u32) -> Vec<f32> {
        let mut r = XorShift32::new(seed);
        (0..n).map(|_| amp * r.next_bipolar()).collect()
    }

    fn add(a: &[f32], b: &[f32]) -> Vec<f32> {
        a.iter().zip(b).map(|(x, y)| x + y).collect()
    }

    fn rms(a: &[f32]) -> f64 {
        (a.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>() / a.len() as f64).sqrt()
    }

    /// Amplitude of the `hz` component in `x[a..b]` (quadrature correlation).
    fn tone(x: &[f32], a: usize, b: usize, hz: f64) -> f64 {
        let (mut s, mut c) = (0.0, 0.0);
        for (i, &v) in x.iter().enumerate().take(b).skip(a) {
            let ph = 2.0 * PI * hz * i as f64 / SR;
            s += f64::from(v) * ph.sin();
            c += f64::from(v) * ph.cos();
        }
        2.0 * (s * s + c * c).sqrt() / (b - a) as f64
    }

    fn at(t: f64) -> usize {
        (t * SR) as usize
    }

    fn region(sel: &Selection) -> Region<'_> {
        Region {
            sample_rate: SR,
            start: 0,
            selection: sel,
        }
    }

    #[test]
    fn kernel_floor_and_vertical_reference_follow_the_legacy_formulas() {
        let k0 = hann_kernel(0.0, 2048);
        assert!((k0.norm() - 1024.0).abs() < 1.0e-2, "{k0}");
        assert!((hann_kernel(1.0, 2048).norm() - 512.0).abs() < 1.0e-2);
        assert!(hann_kernel(2.0, 2048).norm() < 1.0e-2);

        let r = [1.0, 1.0, 1.0, 1.0, 10.0, 1.0, 1.0, 1.0, 1.0];
        assert!((noise_floor_at(&r, 4) - 1.5).abs() < 1.0e-6);
        assert_eq!(noise_floor_at(&r, 0), 1.0);

        // Bins 4..=7 masked; log magnitude 0 below, 2 above; k = 2, log-bin span ln 3 .. ln 9.
        let e2 = 2.0f32.exp();
        let mag = [1.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0, e2, e2, e2, e2];
        let w = [0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0];
        let mut out = [0.0f32; 12];
        vertical_reference(&mag, &w, &mut out);
        assert!((out[4] - 1.688_34).abs() < 1.0e-3, "{out:?}");
        assert!((out[7] - 4.676_27).abs() < 1.0e-3, "{out:?}");
        assert_eq!(out[..4], mag[..4]);
        assert_eq!(out[8..], mag[8..]);

        let mut v = [0.0, 0.0, 9.0, 0.0, 0.0];
        smooth_bins(&mut v, 1);
        assert_eq!(v, [0.0, 3.0, 3.0, 3.0, 0.0]);
    }

    #[test]
    fn layout_follows_the_resolution_rules() {
        let o = RepairOptions::default();
        assert_eq!(o.layout_for(SR, &Selection::time(0.0, 0.02)).order(), 10);
        assert_eq!(o.layout_for(SR, &Selection::time(0.0, 0.2)).order(), 11);
        assert_eq!(o.layout_for(SR, &Selection::time(0.0, 1.0)).order(), 11);
        let long_band = Selection::rect(0.0, 1.0, 100.0, 200.0);
        assert_eq!(o.layout_for(SR, &long_band).order(), 12);
        let fine = RepairOptions {
            resolution: RepairResolution::VeryFineFrequency,
            mode: RepairMode::PartialsNoise,
            ..o
        };
        let l = fine.layout_for(SR, &long_band);
        assert_eq!((l.order(), l.overlap()), (13, 8));
        assert_eq!(o.context_seconds(), 0.7);
    }

    #[test]
    fn remove_silences_only_the_selected_band() {
        let n = at(1.0);
        let x = add(&sine(n, 1000.0, 0.3), &sine(n, 5000.0, 0.3));
        let sel = Selection::rect(0.4, 0.6, 4000.0, 6000.0);
        let mut audio = vec![x.clone()];
        spectral_remove(&mut audio, &region(&sel), false, 0.5, &mut Job::new()).unwrap();
        let y = &audio[0];
        let (a, b) = (at(0.45), at(0.55));
        assert!(tone(y, a, b, 5000.0) < 0.01, "{}", tone(y, a, b, 5000.0));
        assert!((tone(y, a, b, 1000.0) - 0.3).abs() < 0.01);
        for i in at(0.1)..at(0.3) {
            assert!((y[i] - x[i]).abs() < 1.0e-4, "sample {i}");
        }
    }

    #[test]
    fn attenuate_and_replace_bring_a_burst_down_to_the_surroundings() {
        let n = at(1.0);
        let bed = noise(n, 0.1, 5);
        let mut burst = vec![0.0f32; n];
        burst[at(0.48)..at(0.52)].copy_from_slice(&sine(n, 3000.0, 0.8)[at(0.48)..at(0.52)]);
        let x = add(&bed, &burst);
        let sel = Selection::time(0.47, 0.53);
        let (a, b) = (at(0.485), at(0.515));
        let bed_rms = rms(&bed[a..b]);
        for mode in [RepairMode::Attenuate, RepairMode::Replace] {
            let o = RepairOptions {
                mode,
                ..RepairOptions::default()
            };
            let mut audio = vec![x.clone()];
            spectral_repair(&mut audio, &region(&sel), &o, &mut Job::new()).unwrap();
            let y = &audio[0];
            assert!(
                tone(y, a, b, 3000.0) < 0.05,
                "{mode:?}: {}",
                tone(y, a, b, 3000.0)
            );
            let db = 20.0 * (rms(&y[a..b]) / bed_rms).log10();
            // Attenuate limits bins to the geometric-mean reference (+1.5 dB), which sits about
            // 2.5 dB under the RMS of noise, so the result may land a few dB under the bed.
            assert!((-6.0..3.0).contains(&db), "{mode:?}: {db} dB");
            if mode == RepairMode::Replace {
                let mut again = vec![x.clone()];
                spectral_repair(&mut again, &region(&sel), &o, &mut Job::new()).unwrap();
                assert_eq!(again[0], *y, "deterministic");
            }
        }
        // Vertical fallback when the selection covers both region edges.
        let all = Selection::time(0.0, 1.0);
        let mut audio = vec![x.clone()];
        spectral_remove(&mut audio, &region(&all), true, 0.5, &mut Job::new()).unwrap();
        let mut audio = vec![x.clone()];
        let err = spectral_repair(
            &mut audio,
            &region(&all),
            &RepairOptions::default(),
            &mut Job::new(),
        );
        assert!(matches!(err, Err(RepairError::NoReference)));
    }

    /// A burst exactly as long as the selection, over tones in hiss: no mode leaves its sharp
    /// start or end as a click, and none touches a sample outside.
    #[test]
    fn a_time_selection_is_repaired_to_its_edges_and_not_beyond() {
        let n = at(1.0);
        let tones = add(&sine(n, 220.0, 0.2), &sine(n, 660.0, 0.2));
        let clean = add(&tones, &noise(n, 0.02, 5));
        let (a, b) = (24_000, 26_400);
        let mut x = clean.clone();
        for (v, burst) in x[a..b].iter_mut().zip(&noise(n, 0.8, 11)[a..b]) {
            *v += burst;
        }
        // The third difference is deaf to the tones and hears every step.
        let rough = |x: &[f32]| {
            x.windows(4)
                .map(|w| (w[3] - 3.0 * w[2] + 3.0 * w[1] - w[0]).abs())
                .fold(0.0f32, f32::max)
        };
        let usual = rough(&clean);
        let sel = Selection::time(0.5, 0.55);
        for (mode, direction) in [
            (RepairMode::Attenuate, RepairDirection::Horizontal),
            (RepairMode::Attenuate, RepairDirection::Both),
            (RepairMode::Replace, RepairDirection::Horizontal),
            (RepairMode::Replace, RepairDirection::Vertical),
            (RepairMode::PartialsNoise, RepairDirection::Horizontal),
            (RepairMode::Pattern, RepairDirection::Horizontal),
            (RepairMode::Remove, RepairDirection::Horizontal),
        ] {
            let o = RepairOptions {
                mode,
                direction,
                ..RepairOptions::default()
            };
            let mut audio = vec![x.clone()];
            spectral_repair(&mut audio, &region(&sel), &o, &mut Job::new()).unwrap();
            let y = &audio[0];
            assert_eq!(y[..a], clean[..a], "{mode:?} {direction:?}: before");
            assert_eq!(y[b..], clean[b..], "{mode:?} {direction:?}: after");
            for edge in [a, b] {
                let got = rough(&y[edge - 48..edge + 48]) / usual;
                assert!(got < 1.5, "{mode:?} {direction:?}: {got:.1} at {edge}");
            }
            let level = 20.0 * (rms(&y[a + 480..b - 480]) / rms(&clean[a + 480..b - 480])).log10();
            if mode == RepairMode::Remove {
                assert!(level < -100.0, "{level:.1} dB left");
            } else {
                assert!(level.abs() < 3.0, "{mode:?} {direction:?}: {level:.1} dB");
            }
        }
    }

    /// Half the strength goes half the way, also outside the ramps at the edges.
    #[test]
    fn the_strength_of_a_time_selection_mixes_with_the_original() {
        let n = at(1.0);
        let x = add(&sine(n, 220.0, 0.2), &noise(n, 0.02, 5));
        let sel = Selection::time(0.5, 0.55);
        let o = RepairOptions {
            mode: RepairMode::Remove,
            strength: 0.5,
            ..RepairOptions::default()
        };
        let mut audio = vec![x.clone()];
        spectral_repair(&mut audio, &region(&sel), &o, &mut Job::new()).unwrap();
        for i in 24_200..26_200 {
            assert!((audio[0][i] - 0.5 * x[i]).abs() < 1.0e-6, "sample {i}");
        }
    }

    #[test]
    fn pattern_copies_the_matching_period() {
        // Noise repeating every 20 hops (10240 samples), with a dropout.
        let period = 10_240;
        let cell = noise(period, 0.3, 11);
        let clean: Vec<f32> = (0..at(2.0)).map(|i| cell[i % period]).collect();
        let mut x = clean.clone();
        x[at(0.5)..at(0.56)].fill(0.0);
        let sel = Selection::time(0.5, 0.56);
        let o = RepairOptions {
            mode: RepairMode::Pattern,
            ..RepairOptions::default()
        };
        let layout = o.layout_for(SR, &sel);
        let m = SpectralMatrix::analyse(&[x.clone()], &layout)
            .unwrap()
            .unwrap();
        let half = layout.size() as f64 * 0.5 / SR;
        let inside: Vec<usize> = (0..m.frames())
            .filter(|&f| {
                sel.frame_time_weight(layout.frame_centre_seconds(f, SR), half, true) > 0.0
            })
            .collect();
        let hz: Vec<f64> = (0..m.bins()).map(|b| layout.bin_hz(b, SR)).collect();
        let off = find_pattern_offset(&m, 0, &inside, &sel, &hz, 3.0, SR);
        assert!(off != 0 && off % 20 == 0, "offset {off}");

        let mut audio = vec![x];
        spectral_repair(&mut audio, &region(&sel), &o, &mut Job::new()).unwrap();
        let (a, b) = (at(0.52), at(0.54));
        let err: Vec<f32> = audio[0][a..b]
            .iter()
            .zip(&clean[a..b])
            .map(|(p, q)| p - q)
            .collect();
        assert!(
            rms(&err) < 0.1 * rms(&clean[a..b]),
            "{} vs {}",
            rms(&err),
            rms(&clean[a..b])
        );
    }

    /// Waveform (AR) on a 200 ms and a 1 s gap: 1.x refused anything over ~85 ms (the method
    /// choice did nothing there); the two-sided continuation carries the tones across.
    #[test]
    fn interpolate_waveform_fills_long_gaps() {
        let n = at(3.0);
        let clean = add(
            &add(&sine(n, 440.0, 0.4), &sine(n, 1250.0, 0.2)),
            &noise(n, 0.005, 7),
        );
        for (gap, min_level) in [(0.2, 0.8), (1.0, 0.5)] {
            let (t0, t1) = (1.5 - gap / 2.0, 1.5 + gap / 2.0);
            let mut x = clean.clone();
            x[at(t0)..at(t1)].fill(0.0);
            let sel = Selection::time(t0, t1);
            let mut audio = vec![x];
            interpolate(
                &mut audio,
                &region(&sel),
                InterpolateMethod::Waveform,
                &mut Job::new(),
            )
            .unwrap_or_else(|e| panic!("{gap} s gap: {e}"));
            let y = &audio[0];
            assert!(y.iter().all(|v| v.is_finite() && v.abs() <= 1.0));
            // Each tone is there in the middle of the gap at a usable level.
            let (a, b) = (at(1.5 - 0.05), at(1.5 + 0.05));
            for (hz, amp) in [(440.0, 0.4), (1250.0, 0.2)] {
                let got = tone(y, a, b, hz) / amp;
                assert!(
                    got > min_level && got < 1.3,
                    "{gap} s gap, {hz} Hz at {got:.2}"
                );
            }
            // The edges join without a step.
            let step = (y[at(t0)] - y[at(t0) - 1]).abs();
            assert!(step < 0.2, "{gap} s gap, step {step}");
        }
    }

    #[test]
    fn interpolate_rebuilds_tones_across_a_gap() {
        let n = at(1.0);
        let clean = add(&sine(n, 440.0, 0.4), &sine(n, 1250.0, 0.2));
        // 100 ms: spectral partials + noise.
        let mut x = clean.clone();
        x[at(0.5)..at(0.6)].fill(0.0);
        let sel = Selection::time(0.5, 0.6);
        let mut audio = vec![x];
        interpolate(
            &mut audio,
            &region(&sel),
            InterpolateMethod::Auto,
            &mut Job::new(),
        )
        .unwrap();
        let (a, b) = (at(0.52), at(0.58));
        let y = &audio[0][a..b];
        let c = &clean[a..b];
        let dot: f64 = y
            .iter()
            .zip(c)
            .map(|(p, q)| f64::from(*p) * f64::from(*q))
            .sum();
        let corr = dot / (rms(y) * rms(c) * (b - a) as f64);
        assert!(corr > 0.9, "correlation {corr}");
        let db = 20.0 * (rms(y) / rms(c)).log10();
        assert!(db.abs() < 3.0, "{db} dB");

        // 10 ms time selection: waveform (AR).
        let mut x = clean.clone();
        x[at(0.5)..at(0.51)].fill(0.0);
        let sel = Selection::time(0.5, 0.51);
        let mut audio = vec![x];
        interpolate(
            &mut audio,
            &region(&sel),
            InterpolateMethod::Auto,
            &mut Job::new(),
        )
        .unwrap();
        let err: Vec<f32> = audio[0][at(0.5)..at(0.51)]
            .iter()
            .zip(&clean[at(0.5)..at(0.51)])
            .map(|(p, q)| p - q)
            .collect();
        assert!(rms(&err) < 0.01, "{}", rms(&err));

        assert_eq!(
            InterpolateMethod::Auto.resolved(&Selection::time(0.2, 0.3)),
            InterpolateMethod::Spectral
        );
        assert_eq!(
            InterpolateMethod::Auto.resolved(&Selection::time(0.2, 0.21)),
            InterpolateMethod::Waveform
        );
        let r = interpolate(
            &mut audio,
            &region(&Selection::time(0.0, 5.0)),
            InterpolateMethod::Auto,
            &mut Job::new(),
        );
        assert!(matches!(r, Err(RepairError::SelectionTooLong)));
    }

    /// Dropouts of 5 to 200 ms in a low note with fifteen partials, 82 Hz apart: too close for
    /// the bins of a short frame or a model of order 64. The prototype comes within 41 dB (5
    /// and 20 ms) and 24 dB (80 and 200 ms) of the note.
    #[test]
    fn interpolate_rebuilds_a_low_note() {
        let n = at(1.0);
        let mut r = XorShift32::new(17);
        let clean: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f64 / SR;
                let note: f64 = (1..=15u32)
                    .map(|h| {
                        let h = f64::from(h);
                        0.3 / h * (-t * (1.0 + 0.5 * h)).exp() * (2.0 * PI * 82.4 * h * t).sin()
                    })
                    .sum();
                (note + 0.0005 * f64::from(r.next_bipolar())) as f32
            })
            .collect();
        for (len, least) in [(0.005, 25.0), (0.02, 25.0), (0.08, 12.0), (0.2, 12.0)] {
            let sel = Selection::time(0.5, 0.5 + len);
            let (a, b) = (24_000, 24_000 + (len * SR).round() as usize);
            let mut x = clean.clone();
            x[a..b].fill(0.0);
            let mut audio = vec![x];
            interpolate(
                &mut audio,
                &region(&sel),
                InterpolateMethod::Auto,
                &mut Job::new(),
            )
            .unwrap();
            let y = &audio[0];
            let error: Vec<f32> = y[a..b]
                .iter()
                .zip(&clean[a..b])
                .map(|(p, q)| p - q)
                .collect();
            let snr = 20.0 * (rms(&clean[a..b]) / rms(&error)).log10();
            let level = 20.0 * (rms(&y[a..b]) / rms(&clean[a..b])).log10();
            assert!(snr > least, "{len} s gap: {snr:.1} dB");
            assert!(level.abs() < 1.0, "{len} s gap: level {level:.2} dB");
            // Nothing outside the gap changes.
            assert_eq!(y[..a], clean[..a]);
            assert_eq!(y[b..], clean[b..]);
        }
    }

    /// Damage that reaches some samples beyond the selection is taken into the fill: no click
    /// stays beside it, and the models do not learn from it.
    #[test]
    fn interpolate_takes_in_what_the_selection_misses() {
        let n = at(1.0);
        let clean = add(
            &add(&sine(n, 82.4, 0.3), &sine(n, 247.2, 0.1)),
            &noise(n, 0.0005, 17),
        );
        for missed in [1, 6] {
            let (a, b) = (24_000 - missed, 24_960 + missed);
            let mut x = clean.clone();
            x[a..b].fill(0.0);
            let mut audio = vec![x];
            interpolate(
                &mut audio,
                &region(&Selection::time(0.5, 0.52)),
                InterpolateMethod::Auto,
                &mut Job::new(),
            )
            .unwrap();
            let y = &audio[0];
            let error: Vec<f32> = y[a..b]
                .iter()
                .zip(&clean[a..b])
                .map(|(p, q)| p - q)
                .collect();
            let snr = 20.0 * (rms(&clean[a..b]) / rms(&error)).log10();
            assert!(snr > 30.0, "{missed} samples missed: {snr:.1} dB");
            assert_eq!(y[..a], clean[..a]);
            assert_eq!(y[b..], clean[b..]);
        }
    }

    /// Hiss cannot be foretold, so least squares alone would leave a hole in it.
    #[test]
    fn interpolate_fills_a_short_gap_in_hiss_at_its_level() {
        let n = at(1.0);
        let clean = noise(n, 0.1, 5);
        let (a, b) = (24_000, 24_480);
        let mut x = clean.clone();
        x[a..b].fill(0.0);
        let mut audio = vec![x];
        interpolate(
            &mut audio,
            &region(&Selection::time(0.5, 0.51)),
            InterpolateMethod::Auto,
            &mut Job::new(),
        )
        .unwrap();
        let level = 20.0 * (rms(&audio[0][a..b]) / rms(&clean[a..b])).log10();
        assert!(level.abs() < 3.0, "{level:.1} dB");
    }

    /// A selection whose edges fall between samples covers every sample it touches, and damage
    /// left just beside it does not make the fill burst.
    #[test]
    fn interpolate_stays_calm_when_the_selection_misses_the_edge() {
        let n = at(1.0);
        let clean: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f64 / SR;
                (1..=20u32)
                    .map(|h| {
                        let h = f64::from(h);
                        0.2 / h * (2.0 * PI * (120.0 + 15.0 * t) * h * t).sin()
                    })
                    .sum::<f64>() as f32
            })
            .collect();
        let level =
            |x: &[f32]| 20.0 * (rms(&x[24_000..24_960]) / rms(&clean[24_000..24_960])).log10();
        // Half a sample late at the start, and two samples late.
        for (late, most) in [(0.5, 1.0), (2.0, 6.0)] {
            let mut x = clean.clone();
            x[24_000..24_960].fill(0.0);
            let sel = Selection::time((24_000.0 + late) / SR, 24_960.0 / SR);
            let mut audio = vec![x];
            interpolate(
                &mut audio,
                &region(&sel),
                InterpolateMethod::Auto,
                &mut Job::new(),
            )
            .unwrap();
            let db = level(&audio[0]);
            assert!(db < most, "{late} samples late: {db:.1} dB");
        }
    }

    /// A selection with a frequency range still goes through Spectral Repair: only the band is
    /// rebuilt.
    #[test]
    fn interpolate_of_a_band_leaves_the_rest_of_the_spectrum() {
        let n = at(1.0);
        let x = add(&sine(n, 1000.0, 0.3), &noise(n, 0.01, 9));
        let sel = Selection::rect(0.45, 0.55, 4000.0, 8000.0);
        let mut audio = vec![x.clone()];
        interpolate(
            &mut audio,
            &region(&sel),
            InterpolateMethod::Auto,
            &mut Job::new(),
        )
        .unwrap();
        let (a, b) = (at(0.46), at(0.54));
        assert!((tone(&audio[0], a, b, 1000.0) - 0.3).abs() < 0.01);
        assert_ne!(audio[0][a..b], x[a..b]);
    }
}
