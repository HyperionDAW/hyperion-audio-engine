//! The utility tools of the spectral editor as [`SpectralModule`]s: gain, fade, normalize,
//! phase rotation, channel alignment (azimuth), dither, a signal generator and the channel
//! operations; [`all`] also lists the tools of `level`, `timefix`, `recovery` and `enhance`.
//! Parameter ranges and defaults are the legacy editor's.

use std::sync::{Arc, RwLock};

use super::document::{Planar, planar_len};
use super::module::{ModuleCategory, ModuleError, ParamSpec, ParamUnit, Params, SpectralModule};
use super::ops::{Region, default_stft_for};
use super::stft::process_frames;
use super::{Job, SpectralError, db_to_gain, gain_to_db, smooth_step};
use crate::random::XorShift32;
use crate::resample::{SincKernel, SincQuality};
use crate::spectral::{Complex32, RealFft, periodic_hann};

/// The tools of this module and of `level`, `timefix`, `recovery`, `enhance`, `separation` and
/// `dialogue`, in listing order.
pub fn all() -> Vec<Arc<dyn SpectralModule>> {
    vec![
        Arc::new(super::enhance::EnhanceTool::default()),
        Arc::new(super::recovery::SpectralRecoveryTool::default()),
        Arc::new(super::timefix::WowFlutterTool),
        Arc::new(super::separation::MusicRebalanceTool),
        Arc::new(super::dialogue::DialogueIsolateTool),
        Arc::new(super::separation::CenterExtractTool),
        Arc::new(super::separation::DeconstructTool),
        Arc::new(super::separation::DebleedTool::default()),
        Arc::new(GainTool),
        Arc::new(NormalizeTool),
        Arc::new(super::level::LoudnessTool::default()),
        Arc::new(super::level::EqTool),
        Arc::new(super::level::EqMatchTool::default()),
        Arc::new(FadeTool),
        Arc::new(PhaseTool::default()),
        Arc::new(AzimuthTool::default()),
        Arc::new(super::timefix::TimePitchTool),
        Arc::new(super::timefix::ResampleTool),
        Arc::new(DitherTool),
        Arc::new(super::level::LevelerTool),
        Arc::new(super::recovery::AmbienceMatchTool::default()),
        Arc::new(GeneratorTool),
        Arc::new(ChannelOpsTool),
        Arc::new(ChannelLayoutTool),
    ]
}

/// The last run's one-line report of a tool ([`SpectralModule::result_summary`]).
#[derive(Debug, Default)]
pub(crate) struct Summary(RwLock<Option<String>>);

impl Summary {
    pub(crate) fn set(&self, text: String) {
        if let Ok(mut s) = self.0.write() {
            *s = Some(text);
        }
    }

    pub(crate) fn clear(&self) {
        if let Ok(mut s) = self.0.write() {
            *s = None;
        }
    }

    pub(crate) fn get(&self) -> Option<String> {
        self.0.read().ok().and_then(|s| s.clone())
    }
}

pub(crate) const fn db(
    id: &'static str,
    name: &'static str,
    min: f64,
    max: f64,
    default: f64,
) -> ParamSpec {
    ParamSpec::range(id, name, ParamUnit::Db, min, max, default).with_step(0.1)
}

/// Largest absolute sample over all channels.
pub fn sample_peak(audio: &[Vec<f32>]) -> f32 {
    audio
        .iter()
        .flat_map(|c| c.iter())
        .fold(0.0f32, |m, &v| m.max(v.abs()))
}

/// RMS over every sample of every channel together.
pub fn rms(audio: &[Vec<f32>]) -> f32 {
    let mut sum = 0.0f64;
    let mut n = 0usize;
    for c in audio {
        sum += c.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>();
        n += c.len();
    }
    if n == 0 {
        0.0
    } else {
        (sum / n as f64).sqrt() as f32
    }
}

/// Interpolation kernel of the true-peak checks.
pub(crate) fn peak_kernel() -> SincKernel {
    SincKernel::new(SincQuality {
        half_taps: 12,
        beta: 9.0,
        cutoff: 1.0,
        table_resolution: 64,
    })
}

/// Peak between samples: the sample peak, raised by the band-limited value a quarter, half
/// and three quarters of a sample on each side of every local maximum that reaches half the
/// sample peak.
pub fn true_peak(audio: &[Vec<f32>]) -> f32 {
    let peak = sample_peak(audio);
    if peak <= 0.0 {
        return 0.0;
    }
    let kernel = peak_kernel();
    let mut best = peak;
    for c in audio {
        for i in 1..c.len().saturating_sub(1) {
            let a = c[i].abs();
            if a < 0.5 * peak || a < c[i - 1].abs() || a < c[i + 1].abs() {
                continue;
            }
            for k in [-0.75, -0.5, -0.25, 0.25, 0.5, 0.75] {
                best = best.max(kernel.read(c, i as f64 + k, 1.0).abs());
            }
        }
    }
    best
}

// ----------------------------------------------------------------------------- gain

/// Gain: one gain for the whole range.
#[derive(Debug, Default)]
pub struct GainTool;

const GAIN_PARAMS: &[ParamSpec] = &[db("gain", "Gain", -60.0, 24.0, 0.0)];

impl SpectralModule for GainTool {
    fn id(&self) -> &'static str {
        "gain"
    }
    fn name(&self) -> &'static str {
        "Gain"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Utility
    }
    fn params(&self) -> &'static [ParamSpec] {
        GAIN_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.0
    }
    fn response_curve_db(
        &self,
        params: &Params,
        _: f64,
        freqs_hz: &[f64],
        out_db: &mut [f32],
    ) -> bool {
        if freqs_hz.len() != out_db.len() {
            return false;
        }
        #[allow(clippy::cast_possible_truncation, reason = "a curve value in dB")]
        let gain = params.get("gain") as f32;
        out_db.fill(gain);
        true
    }
    fn process(
        &self,
        audio: &mut Planar,
        _: &Region<'_>,
        params: &Params,
        _: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let g = db_to_gain(params.get("gain") as f32);
        for v in audio.iter_mut().flat_map(|c| c.iter_mut()) {
            *v *= g;
        }
        Ok(())
    }
}

// ----------------------------------------------------------------------------- fade

/// Fade curve shapes, in the order of the Curve choice.
const FADE_SHAPES: &[&str] = &[
    "Linear",
    "Exponential",
    "Logarithmic",
    "S-curve",
    "Equal power",
];

/// Gain of fade curve `shape` (index into the Curve choice) at `x` in `0..=1`.
pub fn fade_curve(shape: usize, x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    match shape {
        1 => x * x,
        2 => x.sqrt(),
        3 => smooth_step(x),
        4 => (x * core::f32::consts::FRAC_PI_2).sin(),
        _ => x,
    }
}

/// Fade: a fade in or out over the selection (the whole range without one), down to a
/// floor level. Audio outside the selection keeps its level.
#[derive(Debug, Default)]
pub struct FadeTool;

const FADE_PARAMS: &[ParamSpec] = &[
    ParamSpec::choice("direction", "Direction", &["Fade in", "Fade out"], 0),
    ParamSpec::choice("shape", "Curve", FADE_SHAPES, 3),
    ParamSpec::range(
        "floor",
        "Start/end level",
        ParamUnit::Db,
        -100.0,
        0.0,
        -100.0,
    )
    .with_step(0.5),
];

impl SpectralModule for FadeTool {
    fn id(&self) -> &'static str {
        "fade"
    }
    fn name(&self) -> &'static str {
        "Fade"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Utility
    }
    fn params(&self) -> &'static [ParamSpec] {
        FADE_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.0
    }
    fn applies_mask(&self) -> bool {
        true
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        _: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let floor_db = params.get("floor") as f32;
        let floor = if floor_db <= -99.0 {
            0.0
        } else {
            db_to_gain(floor_db)
        };
        let sr = region.sample_rate;
        let n = planar_len(audio);
        let sel = region.selection;
        let (t0, t1) = if sel.is_empty() {
            (region.start as f64 / sr, (region.start + n) as f64 / sr)
        } else {
            (sel.t0, sel.t1)
        };
        let fade_out = params.choice("direction") == 1;
        let shape = params.choice("shape");
        let span = (t1 - t0).max(1e-9);
        for (ch, c) in audio.iter_mut().enumerate() {
            if !sel.includes_channel(ch) {
                continue;
            }
            for (i, v) in c.iter_mut().enumerate() {
                let t = (region.start + i) as f64 / sr;
                if t < t0 || t > t1 {
                    continue;
                }
                let mut x = ((t - t0) / span) as f32;
                if fade_out {
                    x = 1.0 - x;
                }
                *v *= floor + (1.0 - floor) * fade_curve(shape, x);
            }
        }
        Ok(())
    }
}

// ------------------------------------------------------------------------ normalize

/// Normalize: scales to a peak, true-peak or RMS target, all channels together or each on
/// its own.
#[derive(Debug, Default)]
pub struct NormalizeTool;

const NORMALIZE_PARAMS: &[ParamSpec] = &[
    ParamSpec::choice("mode", "Mode", &["Peak", "True peak", "RMS"], 0),
    ParamSpec::range("target", "Target", ParamUnit::Dbfs, -60.0, 0.0, -1.0).with_step(0.1),
    ParamSpec::toggle("perChannel", "Channels independently", false),
];

fn level_of(audio: &[Vec<f32>], mode: usize) -> f32 {
    match mode {
        1 => true_peak(audio),
        2 => rms(audio),
        _ => sample_peak(audio),
    }
}

impl SpectralModule for NormalizeTool {
    fn id(&self) -> &'static str {
        "normalize"
    }
    fn name(&self) -> &'static str {
        "Normalize"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Utility
    }
    fn params(&self) -> &'static [ParamSpec] {
        NORMALIZE_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.0
    }
    fn process(
        &self,
        audio: &mut Planar,
        _: &Region<'_>,
        params: &Params,
        _: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let target = db_to_gain(params.get("target") as f32);
        let mode = params.choice("mode");
        if params.toggle("perChannel") {
            for c in audio.iter_mut() {
                let level = level_of(core::slice::from_ref(c), mode);
                if level > 1e-9 {
                    let g = target / level;
                    c.iter_mut().for_each(|v| *v *= g);
                }
            }
            return Ok(());
        }
        let level = level_of(audio, mode);
        if level <= 1e-9 {
            return Err(ModuleError::Refused("the selection is silent"));
        }
        let g = target / level;
        for v in audio.iter_mut().flat_map(|c| c.iter_mut()) {
            *v *= g;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------- phase

/// The 90° shifted copy of every channel (each bin times `-j`, DC and Nyquist dropped),
/// through the default STFT of `sample_rate`.
///
/// # Errors
/// Cancellation and STFT errors.
pub fn quadrature(
    audio: &[Vec<f32>],
    sample_rate: f64,
    job: &mut Job<'_>,
) -> Result<Planar, SpectralError> {
    let layout = default_stft_for(sample_rate, 0);
    let input: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
    process_frames(&input, &layout, job, |_, _, bins| {
        let last = bins.len() - 1;
        for (b, x) in bins.iter_mut().enumerate() {
            *x = if b == 0 || b == last {
                Complex32::new(0.0, 0.0)
            } else {
                Complex32::new(x.im, -x.re)
            };
        }
    })
}

fn rotated_peak(audio: &[Vec<f32>], quad: &[Vec<f32>], degrees: f64) -> f32 {
    let (s, c) = degrees.to_radians().sin_cos();
    let (s, c) = (s as f32, c as f32);
    audio
        .iter()
        .zip(quad)
        .flat_map(|(a, q)| a.iter().zip(q).map(move |(&x, &h)| (x * c + h * s).abs()))
        .fold(0.0, f32::max)
}

/// The rotation in `-90..=90` degrees that gives the lowest peak: 10° steps, then 1° steps
/// around the best.
pub fn best_rotation(audio: &[Vec<f32>], quad: &[Vec<f32>]) -> f64 {
    let mut best = 0.0;
    let mut best_peak = rotated_peak(audio, quad, 0.0);
    for k in -9..=9 {
        let a = f64::from(k) * 10.0;
        let p = rotated_peak(audio, quad, a);
        if p < best_peak - 1e-7 {
            best = a;
            best_peak = p;
        }
    }
    let centre = best;
    for k in -10..=10 {
        let a = centre + f64::from(k);
        let p = rotated_peak(audio, quad, a);
        if p < best_peak - 1e-7 {
            best = a;
            best_peak = p;
        }
    }
    best
}

/// Phase: rotates the phase of every channel by one angle (found automatically to lower the
/// peak, or set by hand) and inverts channels on request.
#[derive(Debug, Default)]
pub struct PhaseTool {
    summary: Summary,
}

const PHASE_PARAMS: &[ParamSpec] = &[
    ParamSpec::toggle("auto", "Auto: minimise peak level", true),
    ParamSpec::range("angle", "Rotation", ParamUnit::Degrees, -180.0, 180.0, 0.0).with_step(1.0),
    ParamSpec::toggle("invertL", "Invert channel 1", false),
    ParamSpec::toggle("invertR", "Invert channel 2", false),
];

impl SpectralModule for PhaseTool {
    fn id(&self) -> &'static str {
        "phase"
    }
    fn name(&self) -> &'static str {
        "Phase"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Utility
    }
    fn params(&self) -> &'static [ParamSpec] {
        PHASE_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.3
    }
    fn result_summary(&self) -> Option<String> {
        self.summary.get()
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let quad = quadrature(audio, region.sample_rate, job)?;
        let angle = if params.toggle("auto") {
            let before = sample_peak(audio);
            let a = best_rotation(audio, &quad);
            let after = rotated_peak(audio, &quad, a);
            self.summary.set(format!(
                "Phase rotated by {a:.1} deg ({:.2} dB headroom gained).",
                gain_to_db(before, -160.0) - gain_to_db(after, -160.0)
            ));
            a
        } else {
            let a = params.get("angle");
            self.summary.set(format!("Phase rotated by {a:.1} deg."));
            a
        };
        if angle.abs() > 0.01 {
            let (s, c) = angle.to_radians().sin_cos();
            let (s, c) = (s as f32, c as f32);
            for (a, q) in audio.iter_mut().zip(&quad) {
                for (x, &h) in a.iter_mut().zip(q) {
                    *x = *x * c + h * s;
                }
            }
        }
        if params.toggle("invertL")
            && let Some(c) = audio.first_mut()
        {
            c.iter_mut().for_each(|v| *v = -*v);
        }
        if params.toggle("invertR")
            && let Some(c) = audio.get_mut(1)
        {
            c.iter_mut().for_each(|v| *v = -*v);
        }
        Ok(())
    }
}

// -------------------------------------------------------------------------- azimuth

/// Frames that are read to measure a delay, spread over the whole sound.
const DELAY_FRAMES: usize = 400;
/// How far below the loudest a frame, or a bin of a frame, may be and still count (power).
const DELAY_FLOOR: f64 = 1e-6;
/// Smallest share of the bins that has to have the delay in common.
const SHARED_DELAY: f64 = 0.05;
/// Share of the bins from which the channels hold the same sound, not only a shared part.
const SAME_SOUND: f64 = 0.5;
/// Normalised correlation below which an inverted channel is taken for one.
const TURNED_OVER: f64 = -0.25;

/// Delay of the second channel against the first, in samples (positive: it lags), and
/// whether it is inverted.
///
/// Every bin of a frame has one vote, however loud it is: the phase step from the first to the
/// second channel. A real delay is the one lag within `max_ms` at which the votes of all
/// frequencies and of all the time agree, so it stands far above every other lag. A wide
/// stereo sound has different delays in its parts, and a loud note alone fits many lags; both
/// give no such peak. A delay too small to tell from none comes back as 0.
///
/// `None` for mono, too little audio, and channels without one shared delay.
pub fn channel_delay(audio: &[Vec<f32>], sample_rate: f64, max_ms: f64) -> Option<(f64, bool)> {
    let (l, r) = (audio.first()?, audio.get(1)?);
    let n = l.len().min(r.len());
    let max_lag = ((max_ms * 0.001 * sample_rate) as usize).clamp(1, 4096);
    if n <= 2 * max_lag + 2 {
        return None;
    }
    let (l, r) = (&l[..n], &r[..n]);
    let size = (16 * max_lag).next_power_of_two();
    let mut fft = RealFft::new(size).ok()?;
    let mut window = vec![0.0_f32; size];
    periodic_hann(&mut window);
    let bins = size / 2 + 1;

    let frames = n.saturating_sub(size) / (size / 2) + 1;
    let power = |start: usize| -> f64 {
        let end = (start + size).min(n);
        let sum = |x: &[f32]| x.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>();
        sum(&l[start..end]) + sum(&r[start..end])
    };
    let powers: Vec<(usize, f64)> = (0..frames)
        .step_by(frames.div_ceil(DELAY_FRAMES))
        .map(|f| (f * (size / 2), power(f * (size / 2))))
        .collect();
    let loudest = powers.iter().fold(0.0_f64, |m, p| m.max(p.1));
    let starts: Vec<usize> = powers
        .iter()
        .filter(|p| p.1 > DELAY_FLOOR * loudest)
        .map(|p| p.0)
        .collect();
    if starts.is_empty() {
        return None;
    }

    // The votes, summed per bin and quarter of the time.
    let quarters = starts.len().min(4);
    let zero = Complex32::new(0.0, 0.0);
    let mut votes = vec![zero; quarters * bins];
    let mut counts = vec![0_usize; bins];
    let (mut a, mut b) = (vec![zero; bins], vec![zero; bins]);
    let mut frame = vec![0.0_f32; size];
    for (i, &start) in starts.iter().enumerate() {
        for (x, spectrum) in [(l, &mut a), (r, &mut b)] {
            frame.fill(0.0);
            for ((f, v), w) in frame.iter_mut().zip(&x[start..]).zip(&window) {
                *f = v * w;
            }
            fft.forward(&frame, spectrum);
        }
        let floor = |x: &[Complex32]| {
            x.iter().map(|v| v.norm_sqr()).fold(0.0_f32, f32::max) * DELAY_FLOOR as f32
        };
        let (floor_a, floor_b) = (floor(&a), floor(&b));
        let sums = &mut votes[i * quarters / starts.len() * bins..][..bins];
        for k in 1..bins - 1 {
            let (pa, pb) = (a[k].norm_sqr(), b[k].norm_sqr());
            if pa > floor_a && pb > floor_b {
                sums[k] += a[k].conj() * b[k] / (pa.sqrt() * pb.sqrt());
                counts[k] += 1;
            }
        }
    }
    let count: usize = counts.iter().sum();
    if count == 0 {
        return None;
    }
    let mut all = vec![zero; bins];
    for sums in votes.chunks_exact(bins) {
        all.iter_mut().zip(sums).for_each(|(a, v)| *a += v);
    }

    // The agreement at every lag from `-max_lag`, and the lag with the most.
    let mut lags_of = |sums: &[Complex32]| -> Vec<f64> {
        fft.inverse(sums, &mut frame);
        (0..=2 * max_lag)
            .map(|i| f64::from(frame[(size + i - max_lag) % size]) * size as f64 * 0.5)
            .collect()
    };
    let strongest = |curve: &[f64]| -> usize {
        (0..curve.len())
            .max_by(|&i, &j| curve[i].abs().total_cmp(&curve[j].abs()))
            .unwrap_or(max_lag)
    };
    let curve = lags_of(&all);
    let best = strongest(&curve);
    let shared = curve[best] / count as f64;
    let next = curve
        .iter()
        .enumerate()
        .filter(|(i, _)| i.abs_diff(best) > 8)
        .fold(0.0_f64, |m, (_, v)| m.max(v.abs()))
        / count as f64;
    if shared.abs() < SHARED_DELAY.max(2.0 * next) {
        return None;
    }
    let steady = votes
        .chunks_exact(bins)
        .filter(|sums| strongest(&lags_of(sums)).abs_diff(best) <= 1)
        .count();
    if 4 * steady < 3 * quarters {
        return None;
    }

    // Between the samples.
    let vote = |k: usize, lag: f64| -> f64 {
        let (sin, cos) = (core::f64::consts::TAU * k as f64 / size as f64 * lag).sin_cos();
        f64::from(all[k].re) * cos - f64::from(all[k].im) * sin
    };
    let near: Vec<f64> = (0..=32)
        .map(|i| best as f64 - max_lag as f64 + (f64::from(i) - 16.0) / 16.0)
        .collect();
    let fits: Vec<f64> = near
        .iter()
        .map(|&lag| (0..bins).map(|k| vote(k, lag)).sum::<f64>().abs())
        .collect();
    let top = strongest(&fits);
    let mut lag = near[top];
    if top > 0 && top + 1 < fits.len() {
        let bend = fits[top - 1] - 2.0 * fits[top] + fits[top + 1];
        if bend.abs() >= 1e-20 {
            lag += (0.5 * (fits[top - 1] - fits[top + 1]) / bend).clamp(-0.5, 0.5) / 16.0;
        }
    }
    // Whole samples need no interpolation.
    if (lag - lag.round()).abs() < 0.01 {
        lag = lag.round();
    }

    // The low, the middle and the high third of the votes all have to agree on it.
    let (mut thirds, mut sizes, mut seen) = ([0.0_f64; 3], [0_usize; 3], 0);
    for (k, &c) in counts.iter().enumerate() {
        seen += c;
        let third = (seen.saturating_sub(1) * 3 / count).min(2);
        thirds[third] += vote(k, lag);
        sizes[third] += c;
    }
    if thirds
        .iter()
        .zip(sizes)
        .any(|(t, c)| t / shared < 0.35 * c as f64)
    {
        return None;
    }
    // Only the sides of a widened sound can be inverted too, and they are meant to be.
    let inverted = shared < 0.0;
    if inverted && likeness(l, r, lag) > TURNED_OVER {
        return None;
    }
    let least = if shared.abs() >= SAME_SOUND { 0.1 } else { 0.5 };
    Some((if lag.abs() < least { 0.0 } else { lag }, inverted))
}

/// Normalised correlation of two channels, the second read `lag` samples later (rounded).
fn likeness(l: &[f32], r: &[f32], lag: f64) -> f64 {
    let skip = lag.abs().round() as usize;
    let (skip_l, skip_r) = if lag < 0.0 { (skip, 0) } else { (0, skip) };
    let (mut both, mut left, mut right) = (0.0_f64, 0.0_f64, 0.0_f64);
    for (&a, &b) in l.iter().skip(skip_l).zip(r.iter().skip(skip_r)) {
        let (a, b) = (f64::from(a), f64::from(b));
        both += a * b;
        left += a * a;
        right += b * b;
    }
    both / (left * right).sqrt().max(1e-30)
}

/// Azimuth: lines the second channel up with the first (a tape head out of alignment, two
/// microphones), measured or by a set offset, and fixes its polarity. A stereo sound whose
/// parts have no delay in common stays as it is.
#[derive(Debug, Default)]
pub struct AzimuthTool {
    summary: Summary,
}

const AZIMUTH_PARAMS: &[ParamSpec] = &[
    ParamSpec::toggle("auto", "Auto detect", true),
    ParamSpec::range(
        "offset",
        "Manual offset (ch 2)",
        ParamUnit::Milliseconds,
        -5.0,
        5.0,
        0.0,
    )
    .with_step(0.001),
    ParamSpec::toggle("polarity", "Fix polarity", true),
];

impl SpectralModule for AzimuthTool {
    fn id(&self) -> &'static str {
        "azimuth"
    }
    fn name(&self) -> &'static str {
        "Azimuth"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Utility
    }
    fn params(&self) -> &'static [ParamSpec] {
        AZIMUTH_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.1
    }
    fn requires_stereo(&self) -> bool {
        true
    }
    fn result_summary(&self) -> Option<String> {
        self.summary.get()
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        _: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        if audio.len() < 2 {
            return Err(ModuleError::Refused("this tool needs a stereo file"));
        }
        let sr = region.sample_rate;
        let auto = params.toggle("auto");
        let offset = params.get("offset") * 0.001 * sr;
        // Steady tones fit many delays, but an inverted copy is still seen where it stands.
        let measured = channel_delay(audio, sr, 5.0).or_else(|| {
            let lag = if auto { 0.0 } else { offset };
            (likeness(&audio[0], &audio[1], lag) <= -0.9).then_some((0.0, true))
        });
        if auto && measured.is_none() {
            self.summary.set(
                "Not enough common sound in the channels to measure a delay; nothing changed."
                    .to_owned(),
            );
            return Ok(());
        }
        let (lag, inverted) = if auto {
            measured.unwrap_or((0.0, false))
        } else {
            // A set offset still gets "Fix polarity": the polarity is measured either way.
            (offset, measured.is_some_and(|(_, inv)| inv))
        };
        if lag.abs() > 0.01 {
            let kernel = SincKernel::new(SincQuality {
                half_taps: 32,
                beta: 9.0,
                cutoff: 1.0,
                table_resolution: 512,
            });
            let src = audio[1].clone();
            for (i, v) in audio[1].iter_mut().enumerate() {
                *v = kernel.read(&src, i as f64 + lag, 1.0);
            }
        }
        let flip = params.toggle("polarity") && inverted;
        if flip {
            audio[1].iter_mut().for_each(|v| *v = -*v);
        }
        if auto && !flip && lag == 0.0 {
            self.summary
                .set("The channels are in line already; nothing changed.".to_owned());
            return Ok(());
        }
        self.summary.set(format!(
            "Channel 2 aligned by {:.3} ms{}",
            lag / sr * 1000.0,
            if flip { ", polarity corrected." } else { "." }
        ));
        Ok(())
    }
}

// --------------------------------------------------------------------------- dither

/// Bit depths of the Dither tool.
const DITHER_BITS: &[(&str, u32)] = &[
    ("8 bit", 8),
    ("12 bit", 12),
    ("16 bit", 16),
    ("20 bit", 20),
    ("24 bit", 24),
];

/// Kinds of dither, in the order of the Dither choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DitherKind {
    /// Plain rounding.
    None,
    /// Triangular noise of ±1 step.
    Tpdf,
    /// Triangular noise with second-order error feedback (the error pushed up in frequency).
    Shaped,
}

/// Quantises `audio` to `bits` with `kind` dither; values stay on the grid in
/// `-1..=1 - step`. One noise stream runs through the channels in order; the error
/// feedback starts fresh on each channel.
///
/// The error of the shaped kind reaches the output through `1 - 1.537 z^-1 + 0.8367 z^-2`. At
/// 44.1 kHz that filter is lowest near 4 kHz, where the ear is most sensitive, and it raises the
/// noise at the top of the spectrum by about 10 dB.
pub fn dither(audio: &mut [Vec<f32>], bits: u32, kind: DitherKind) {
    if bits == 0 || bits >= 32 {
        return;
    }
    let q = 1.0 / f64::from(1u32 << (bits - 1));
    let mut rng = XorShift32::new(0x0123_4567);
    for c in audio.iter_mut() {
        let (mut e1, mut e2) = (0.0f64, 0.0f64);
        for v in c.iter_mut() {
            let mut x = f64::from(*v);
            if kind == DitherKind::Shaped {
                x -= 1.537 * e1 - 0.8367 * e2;
            }
            let noise = if kind == DitherKind::None {
                0.0
            } else {
                // Two uniform values in ±0.5 steps: a triangle over ±1 step.
                0.5 * (f64::from(rng.next_bipolar()) + f64::from(rng.next_bipolar())) * q
            };
            let y = ((x + noise) / q).round() * q;
            e2 = e1;
            e1 = y - x;
            if !e1.is_finite() {
                // A sample that is not finite would stay in the feedback for good.
                (e1, e2) = (0.0, 0.0);
            }
            *v = y.clamp(-1.0, 1.0 - q) as f32;
        }
    }
}

/// Dither: reduces the word length with plain rounding, TPDF or noise-shaped dither.
#[derive(Debug, Default)]
pub struct DitherTool;

const DITHER_PARAMS: &[ParamSpec] = &[
    ParamSpec::choice(
        "bits",
        "Bit depth",
        &["8 bit", "12 bit", "16 bit", "20 bit", "24 bit"],
        2,
    ),
    ParamSpec::choice(
        "shaping",
        "Dither",
        &["None (truncate)", "TPDF", "Noise shaped"],
        2,
    ),
];

impl SpectralModule for DitherTool {
    fn id(&self) -> &'static str {
        "dither"
    }
    fn name(&self) -> &'static str {
        "Dither"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Utility
    }
    fn params(&self) -> &'static [ParamSpec] {
        DITHER_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.0
    }
    fn process(
        &self,
        audio: &mut Planar,
        _: &Region<'_>,
        params: &Params,
        _: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let bits = DITHER_BITS[params.choice("bits").min(DITHER_BITS.len() - 1)].1;
        let kind = match params.choice("shaping") {
            0 => DitherKind::None,
            1 => DitherKind::Tpdf,
            _ => DitherKind::Shaped,
        };
        dither(audio, bits, kind);
        Ok(())
    }
}

// ------------------------------------------------------------------------ generator

/// Signals of the generator, in the order of the Signal choice.
const SIGNALS: &[&str] = &[
    "Sine",
    "Square",
    "Sawtooth",
    "Triangle",
    "White noise",
    "Pink noise",
    "Brown noise",
    "Log sweep",
    "Silence",
];

/// `len` samples of generator signal `wave` (index into the Signal choice) at full scale:
/// periodic waves at `freq`, a logarithmic sweep from `freq` to `freq_end`, or noise.
pub fn generate(wave: usize, freq: f64, freq_end: f64, sample_rate: f64, len: usize) -> Vec<f32> {
    let mut rng = XorShift32::new(42);
    let mut phase = 0.0f64;
    let mut pink = [0.0f32; 7];
    let mut brown = 0.0f32;
    let f0 = freq.max(1.0);
    let f1 = freq_end.max(1.0);
    (0..len)
        .map(|i| {
            let v = match wave {
                0..=3 | 7 => {
                    let f = if wave == 7 {
                        let t = if len > 1 {
                            i as f64 / (len - 1) as f64
                        } else {
                            0.0
                        };
                        f0 * (f1 / f0).powf(t)
                    } else {
                        f0
                    };
                    let p = phase;
                    phase = (phase + f / sample_rate).fract();
                    match wave {
                        1 => {
                            if p < 0.5 {
                                1.0
                            } else {
                                -1.0
                            }
                        }
                        2 => 2.0 * p - 1.0,
                        3 => {
                            if p < 0.5 {
                                4.0 * p - 1.0
                            } else {
                                3.0 - 4.0 * p
                            }
                        }
                        _ => (core::f64::consts::TAU * p).sin(),
                    }
                }
                4 => f64::from(rng.next_bipolar()),
                5 => {
                    // Six one-pole sections whose sum falls at about 3 dB per octave: Paul
                    // Kellet's published pink-noise filter.
                    let w = rng.next_bipolar();
                    pink[0] = 0.998_86 * pink[0] + 0.055_517_9 * w;
                    pink[1] = 0.993_32 * pink[1] + 0.075_075_9 * w;
                    pink[2] = 0.969 * pink[2] + 0.153_852 * w;
                    pink[3] = 0.866_5 * pink[3] + 0.310_485_6 * w;
                    pink[4] = 0.55 * pink[4] + 0.532_952_2 * w;
                    pink[5] = -0.761_6 * pink[5] - 0.016_898 * w;
                    let out = (pink.iter().sum::<f32>() + 0.536_2 * w) * 0.11;
                    pink[6] = 0.115_926 * w;
                    f64::from(out)
                }
                6 => {
                    brown = (brown + rng.next_bipolar() * 0.02).clamp(-1.0, 1.0) * 0.999;
                    f64::from(brown * 3.0)
                }
                _ => 0.0,
            };
            v.clamp(-1.0, 1.0) as f32
        })
        .collect()
}

/// Signal Generator: replaces the range with, or mixes into it, a test signal.
#[derive(Debug, Default)]
pub struct GeneratorTool;

const GENERATOR_PARAMS: &[ParamSpec] = &[
    ParamSpec::choice("wave", "Signal", SIGNALS, 0),
    ParamSpec::range("freq", "Frequency", ParamUnit::Hz, 10.0, 22_000.0, 1000.0).with_step(0.1),
    ParamSpec::range(
        "freqEnd",
        "Sweep end",
        ParamUnit::Hz,
        10.0,
        22_000.0,
        20_000.0,
    )
    .with_step(0.1),
    ParamSpec::range("level", "Level", ParamUnit::Dbfs, -80.0, 0.0, -18.0).with_step(0.1),
    ParamSpec::choice("mode", "Mode", &["Replace", "Mix"], 0),
];

impl SpectralModule for GeneratorTool {
    fn id(&self) -> &'static str {
        "signal-generator"
    }
    fn name(&self) -> &'static str {
        "Signal Generator"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Utility
    }
    fn params(&self) -> &'static [ParamSpec] {
        GENERATOR_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.0
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        _: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let n = planar_len(audio);
        let signal = generate(
            params.choice("wave"),
            params.get("freq"),
            params.get("freqEnd"),
            region.sample_rate,
            n,
        );
        let g = db_to_gain(params.get("level") as f32);
        let replace = params.choice("mode") == 0;
        for c in audio.iter_mut() {
            for (v, &s) in c.iter_mut().zip(&signal) {
                *v = if replace { s * g } else { *v + s * g };
            }
        }
        Ok(())
    }
}

// ----------------------------------------------------------------- channel operations

/// Operations of the Channel Operations tool, in the order of its choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelOp {
    /// Subtracts each channel's mean.
    RemoveDc,
    /// Swaps the first two channels.
    Swap,
    /// Inverts every channel.
    Invert,
    /// Every channel becomes the mean of all, the channel count stays.
    MonoSum,
    /// Left/right to mid/side (`(L+R)/2`, `(L-R)/2`).
    ToMidSide,
    /// Mid/side to left/right (`M+S`, `M-S`).
    FromMidSide,
    /// Plays backwards.
    Reverse,
    /// One channel, the mean of all.
    Downmix,
    /// Two channels: the first, and the second (the first again for mono).
    ToStereo,
}

const CHANNEL_OPS: &[&str] = &[
    "Remove DC offset",
    "Swap channels",
    "Invert polarity (all)",
    "Mono sum (keep channels)",
    "Stereo -> Mid/Side",
    "Mid/Side -> Stereo",
    "Reverse",
];

/// Applies `op` to `audio`.
///
/// # Errors
/// [`ModuleError::Refused`] when a two-channel operation gets one channel.
pub fn channel_op(audio: &mut Planar, op: ChannelOp) -> Result<(), ModuleError> {
    let two = audio.len() >= 2;
    match op {
        ChannelOp::RemoveDc => {
            for c in audio.iter_mut() {
                if c.is_empty() {
                    continue;
                }
                let mean = (c.iter().map(|&v| f64::from(v)).sum::<f64>() / c.len() as f64) as f32;
                c.iter_mut().for_each(|v| *v -= mean);
            }
        }
        ChannelOp::Swap => {
            if !two {
                return Err(ModuleError::Refused("swap needs two channels"));
            }
            audio.swap(0, 1);
        }
        ChannelOp::Invert => audio
            .iter_mut()
            .flat_map(|c| c.iter_mut())
            .for_each(|v| *v = -*v),
        ChannelOp::MonoSum | ChannelOp::Downmix => {
            let mono = mono_mix(audio);
            if op == ChannelOp::Downmix {
                *audio = vec![mono];
            } else {
                for c in audio.iter_mut() {
                    c.copy_from_slice(&mono);
                }
            }
        }
        ChannelOp::ToMidSide | ChannelOp::FromMidSide => {
            if !two {
                return Err(ModuleError::Refused("mid/side needs two channels"));
            }
            let scale = if op == ChannelOp::ToMidSide { 0.5 } else { 1.0 };
            let (a, b) = audio.split_at_mut(1);
            for (l, r) in a[0].iter_mut().zip(b[0].iter_mut()) {
                let (x, y) = (*l, *r);
                *l = (x + y) * scale;
                *r = (x - y) * scale;
            }
        }
        ChannelOp::Reverse => audio.iter_mut().for_each(|c| c.reverse()),
        ChannelOp::ToStereo => {
            let first = audio.first().cloned().unwrap_or_default();
            let second = audio.get(1).cloned().unwrap_or_else(|| first.clone());
            *audio = vec![first, second];
        }
    }
    Ok(())
}

/// Mean of all channels.
pub fn mono_mix(audio: &[Vec<f32>]) -> Vec<f32> {
    let n = planar_len(audio);
    let k = audio.len().max(1) as f32;
    (0..n)
        .map(|i| audio.iter().map(|c| c[i]).sum::<f32>() / k)
        .collect()
}

/// Channel Operations: DC removal, swap, polarity, mono sum, mid/side and reverse.
#[derive(Debug, Default)]
pub struct ChannelOpsTool;

const CHANNEL_OPS_PARAMS: &[ParamSpec] = &[ParamSpec::choice("op", "Operation", CHANNEL_OPS, 0)];

impl SpectralModule for ChannelOpsTool {
    fn id(&self) -> &'static str {
        "channel-ops"
    }
    fn name(&self) -> &'static str {
        "Channel Operations"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Utility
    }
    fn params(&self) -> &'static [ParamSpec] {
        CHANNEL_OPS_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.0
    }
    fn process(
        &self,
        audio: &mut Planar,
        _: &Region<'_>,
        params: &Params,
        _: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let op = match params.choice("op") {
            0 => ChannelOp::RemoveDc,
            1 => ChannelOp::Swap,
            2 => ChannelOp::Invert,
            3 => ChannelOp::MonoSum,
            4 => ChannelOp::ToMidSide,
            5 => ChannelOp::FromMidSide,
            _ => ChannelOp::Reverse,
        };
        channel_op(audio, op)
    }
}

/// Mono / Stereo Convert: the whole file to one channel (mean) or two.
#[derive(Debug, Default)]
pub struct ChannelLayoutTool;

const CHANNEL_LAYOUT_PARAMS: &[ParamSpec] = &[ParamSpec::choice(
    "to",
    "Convert to",
    &["Mono", "Stereo"],
    0,
)];

impl SpectralModule for ChannelLayoutTool {
    fn id(&self) -> &'static str {
        "channel-layout"
    }
    fn name(&self) -> &'static str {
        "Mono / Stereo Convert"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Utility
    }
    fn params(&self) -> &'static [ParamSpec] {
        CHANNEL_LAYOUT_PARAMS
    }
    fn whole_file_only(&self) -> bool {
        true
    }
    fn process(
        &self,
        audio: &mut Planar,
        _: &Region<'_>,
        params: &Params,
        _: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let op = if params.choice("to") == 0 {
            ChannelOp::Downmix
        } else {
            ChannelOp::ToStereo
        };
        channel_op(audio, op)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use super::*;
    use crate::spectral_edit::selection::Selection;

    pub(crate) const SR: f64 = 48_000.0;

    pub(crate) fn sine(hz: f64, amp: f32, seconds: f64) -> Vec<f32> {
        (0..(seconds * SR) as usize)
            .map(|i| amp * (core::f64::consts::TAU * hz * i as f64 / SR).sin() as f32)
            .collect()
    }

    pub(crate) fn run(
        tool: &dyn SpectralModule,
        audio: &mut Planar,
        set: &[(&str, f64)],
    ) -> Result<(), ModuleError> {
        let sel = Selection::default();
        run_on(tool, audio, &sel, set)
    }

    pub(crate) fn run_on(
        tool: &dyn SpectralModule,
        audio: &mut Planar,
        sel: &Selection,
        set: &[(&str, f64)],
    ) -> Result<(), ModuleError> {
        let mut p = Params::defaults(tool.params());
        for &(id, v) in set {
            assert!(p.set(tool.params(), id, v), "{id}");
        }
        let region = Region {
            sample_rate: SR,
            start: 0,
            selection: sel,
        };
        tool.process(audio, &region, &p, &mut Job::new())
    }

    #[test]
    fn gain_and_normalize_reach_their_levels() {
        let mut a = vec![sine(440.0, 0.25, 0.5)];
        run(&GainTool, &mut a, &[("gain", 6.0)]).unwrap();
        assert!((sample_peak(&a) - 0.25 * db_to_gain(6.0)).abs() < 1e-3);
        run(&NormalizeTool, &mut a, &[("target", -3.0)]).unwrap();
        assert!((sample_peak(&a) - db_to_gain(-3.0)).abs() < 1e-4);
        run(&NormalizeTool, &mut a, &[("mode", 2.0), ("target", -20.0)]).unwrap();
        assert!((gain_to_db(rms(&a), -160.0) + 20.0).abs() < 0.01);
        let mut silent = vec![vec![0.0; 100]];
        assert!(matches!(
            run(&NormalizeTool, &mut silent, &[]),
            Err(ModuleError::Refused(_))
        ));
        // Per channel: a silent channel is left alone.
        let mut two = vec![sine(440.0, 0.1, 0.1), vec![0.0; 4800]];
        run(&NormalizeTool, &mut two, &[("perChannel", 1.0)]).unwrap();
        assert!((sample_peak(&two[..1]) - db_to_gain(-1.0)).abs() < 1e-4);
        assert_eq!(sample_peak(&two[1..]), 0.0);
    }

    #[test]
    fn the_true_peak_of_a_quarter_rate_sine_is_above_its_samples() {
        // A sine at fs/4 sampled at 45°: samples at 0.707, true peak 1.
        let x: Vec<f32> = (0..4800)
            .map(|i| {
                (core::f64::consts::FRAC_PI_2 * i as f64 + core::f64::consts::FRAC_PI_4).sin()
                    as f32
            })
            .collect();
        let a = vec![x];
        assert!((sample_peak(&a) - core::f32::consts::FRAC_1_SQRT_2).abs() < 1e-3);
        assert!(true_peak(&a) > 0.97, "{}", true_peak(&a));
    }

    #[test]
    fn a_fade_in_follows_its_curve_and_leaves_the_rest() {
        let mut a = vec![vec![1.0f32; 48_000]];
        let sel = Selection::time(0.25, 0.75);
        run_on(&FadeTool, &mut a, &sel, &[("shape", 0.0)]).unwrap();
        assert_eq!(a[0][0], 1.0);
        assert!(a[0][12_001] < 0.01);
        assert!((a[0][24_000] - 0.5).abs() < 0.01);
        assert_eq!(a[0][47_000], 1.0);
        let mut b = vec![vec![1.0f32; 4800]];
        run(&FadeTool, &mut b, &[("direction", 1.0), ("floor", -6.0)]).unwrap();
        assert!((b[0][4799] - db_to_gain(-6.0)).abs() < 0.01);
        assert!((b[0][0] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn auto_phase_lowers_the_peak_of_an_asymmetric_wave() {
        // Fundamental plus a second harmonic in phase: peaky; a rotation evens it out.
        let x: Vec<f32> = (0..48_000)
            .map(|i| {
                let t = core::f64::consts::TAU * 200.0 * i as f64 / SR;
                // Tapered ends: a hard start or stop rings in the 90° copy.
                let edge = (i.min(47_999 - i) as f32 / 4800.0).min(1.0);
                smooth_step(edge) * (0.5 * t.cos() + 0.5 * (2.0 * t).cos()) as f32
            })
            .collect();
        let mut a = vec![x];
        let before = sample_peak(&a);
        let tool = PhaseTool::default();
        run(&tool, &mut a, &[]).unwrap();
        let after = sample_peak(
            &a[..1]
                .iter()
                .map(|c| c[4800..43_200].to_vec())
                .collect::<Vec<_>>(),
        );
        assert!(after < before - 0.05, "{before} -> {after}");
        assert!(
            tool.result_summary()
                .unwrap()
                .starts_with("Phase rotated by")
        );
    }

    #[test]
    fn azimuth_lines_up_a_delayed_inverted_channel() {
        let mut r = XorShift32::new(9);
        let l: Vec<f32> = (0..48_000).map(|_| 0.3 * r.next_bipolar()).collect();
        let delayed: Vec<f32> = (0..48_000)
            .map(|i| if i >= 7 { -l[i - 7] } else { 0.0 })
            .collect();
        let (lag, inv) = channel_delay(&[l.clone(), delayed.clone()], SR, 5.0).unwrap();
        assert!((lag - 7.0).abs() < 0.1 && inv, "{lag} {inv}");
        let mut a = vec![l.clone(), delayed];
        let tool = AzimuthTool::default();
        run(&tool, &mut a, &[]).unwrap();
        let err: f32 = (100..47_000)
            .map(|i| (a[1][i] - l[i]).abs())
            .fold(0.0, f32::max);
        assert!(err < 0.02, "{err}");
        assert!(
            tool.result_summary()
                .unwrap()
                .contains("polarity corrected")
        );
        let mut mono = vec![l];
        assert!(run(&tool, &mut mono, &[]).is_err());
    }

    /// Two different sounds left and right have no delay between them: Auto leaves them as they
    /// are, where the best chance match used to shift (and sometimes invert) the second one.
    #[test]
    fn azimuth_leaves_unrelated_channels_alone() {
        let noise = |seed: u32| -> Vec<f32> {
            let mut r = XorShift32::new(seed);
            (0..48_000).map(|_| 0.3 * r.next_bipolar()).collect()
        };
        let (l, r) = (noise(21), noise(22));
        assert!(channel_delay(&[l.clone(), r.clone()], SR, 5.0).is_none());
        let mut a = vec![l.clone(), r.clone()];
        let tool = AzimuthTool::default();
        run(&tool, &mut a, &[]).unwrap();
        assert!(a[0] == l && a[1] == r);
        assert!(tool.result_summary().unwrap().contains("nothing changed"));
        // A shared middle under different sides still counts.
        let mixed: Vec<f32> = (0..48_000)
            .map(|i| 0.5 * r[i] + if i >= 5 { 0.5 * l[i - 5] } else { 0.0 })
            .collect();
        let (lag, inverted) = channel_delay(&[l, mixed], SR, 5.0).unwrap();
        assert!((lag - 5.0).abs() < 0.2 && !inverted, "{lag}");
    }

    /// A wide stereo sound (every note with its own delay between the channels, as two
    /// microphones pick up an ensemble) is not touched; the same sound with a late second
    /// channel is, when the notes have a middle in common.
    #[test]
    fn azimuth_leaves_a_wide_stereo_sound_alone() {
        let tau = core::f64::consts::TAU;
        let notes = |middle: f32| -> Planar {
            let mut noise = XorShift32::new(5);
            let mut out = vec![vec![0.0_f32; 96_000]; 2];
            for (i, hz) in [196.0, 294.0, 370.0, 523.0, 220.0, 330.0, 440.0, 587.0]
                .into_iter()
                .enumerate()
            {
                // A plucked note with noise in it, 40 to -40 samples apart.
                let gap = [40, -25, 12, -40, 31, -9, 22, -33][i];
                let start = 12_000 * i as isize;
                let body: Vec<f32> = (0..24_000)
                    .map(|k| {
                        let t = f64::from(k) / SR;
                        let tone: f64 = (1..=5)
                            .map(|h| (tau * hz * f64::from(h) * t).sin() / f64::from(h))
                            .sum();
                        let hiss = 0.2 * noise.next_bipolar();
                        0.2 * (-6.0 * t).exp() as f32 * (tone as f32 + hiss)
                    })
                    .collect();
                for (c, late) in [(0, 0), (1, gap)] {
                    for (k, v) in body.iter().enumerate() {
                        let side = usize::try_from(start + late + k as isize);
                        if let Some(o) = side.ok().and_then(|at| out[c].get_mut(at)) {
                            *o += v;
                        }
                        if let Some(o) = out[c].get_mut(start as usize + k) {
                            *o += middle * v;
                        }
                    }
                }
            }
            out
        };
        let tool = AzimuthTool::default();
        for middle in [0.0, 1.0] {
            let wide = notes(middle);
            let mut a = wide.clone();
            run(&tool, &mut a, &[]).unwrap();
            assert!(a == wide, "middle {middle}: {:?}", tool.result_summary());
            assert!(tool.result_summary().unwrap().contains("nothing changed"));
        }
        let wide = notes(1.0);
        let late: Vec<f32> = (0..96_000)
            .map(|i| if i >= 17 { wide[1][i - 17] } else { 0.0 })
            .collect();
        let mut a = vec![wide[0].clone(), late];
        run(&tool, &mut a, &[]).unwrap();
        let err = (0..95_900)
            .map(|i| (a[1][i] - wide[1][i]).abs())
            .fold(0.0, f32::max);
        assert!(a[0] == wide[0] && err < 0.01, "{err}");
    }

    /// Manual offset with "Fix polarity": the inverted channel is corrected too (the toggle
    /// did nothing outside Auto); with the toggle off it stays inverted.
    #[test]
    fn azimuth_fixes_polarity_with_a_manual_offset() {
        let mut r = XorShift32::new(11);
        let l: Vec<f32> = (0..48_000).map(|_| 0.3 * r.next_bipolar()).collect();
        let inverted: Vec<f32> = l.iter().map(|v| -v).collect();
        let tool = AzimuthTool::default();
        for (fix, sign) in [(1.0, 1.0_f32), (0.0, -1.0)] {
            let mut a = vec![l.clone(), inverted.clone()];
            run(
                &tool,
                &mut a,
                &[("auto", 0.0), ("offset", 0.0), ("polarity", fix)],
            )
            .unwrap();
            let err: f32 = (100..47_000)
                .map(|i| (a[1][i] - sign * l[i]).abs())
                .fold(0.0, f32::max);
            assert!(err < 1e-6, "polarity {fix}: {err}");
        }
    }

    #[test]
    fn dither_lands_on_the_grid() {
        let mut a = vec![sine(440.0, 0.5, 0.1)];
        let orig = a.clone();
        run(&DitherTool, &mut a, &[("bits", 0.0)]).unwrap();
        let q = 1.0 / 128.0;
        for (&y, &x) in a[0].iter().zip(&orig[0]) {
            assert!(((y / q) - (y / q).round()).abs() < 1e-3);
            assert!((y - x).abs() < 4.0 * q);
        }
        let mut b = orig.clone();
        dither(&mut b, 16, DitherKind::None);
        let q16 = 1.0 / 32_768.0;
        assert!(
            b[0].iter()
                .zip(&orig[0])
                .all(|(y, x)| (y - x).abs() <= 0.5 * q16 + 1e-9)
        );
    }

    #[test]
    fn the_generator_makes_its_signals() {
        let s = generate(0, 1000.0, 0.0, SR, 4800);
        assert!((sample_peak(core::slice::from_ref(&s)) - 1.0).abs() < 1e-3);
        assert!((rms(&[s]) - core::f32::consts::FRAC_1_SQRT_2).abs() < 1e-3);
        let sq = generate(1, 100.0, 0.0, SR, 4800);
        assert!(sq.iter().all(|v| v.abs() == 1.0));
        let pink = generate(5, 0.0, 0.0, SR, 48_000);
        assert!(rms(&[pink]) > 0.01);
        assert!(generate(8, 0.0, 0.0, SR, 10).iter().all(|&v| v == 0.0));
        let mut a = vec![vec![0.5; 480], vec![0.5; 480]];
        run(&GeneratorTool, &mut a, &[("wave", 8.0)]).unwrap();
        assert!(a.iter().flatten().all(|&v| v == 0.0));
        let mut b = vec![vec![0.5; 480]];
        run(&GeneratorTool, &mut b, &[("wave", 8.0), ("mode", 1.0)]).unwrap();
        assert!(b[0].iter().all(|&v| v == 0.5));
    }

    #[test]
    fn channel_operations_do_what_they_say() {
        let mut a = vec![vec![1.0, 2.0, 3.0], vec![0.0, 0.0, 1.0]];
        run(&ChannelOpsTool, &mut a, &[("op", 4.0)]).unwrap();
        assert_eq!(a, vec![vec![0.5, 1.0, 2.0], vec![0.5, 1.0, 1.0]]);
        run(&ChannelOpsTool, &mut a, &[("op", 5.0)]).unwrap();
        assert_eq!(a, vec![vec![1.0, 2.0, 3.0], vec![0.0, 0.0, 1.0]]);
        run(&ChannelOpsTool, &mut a, &[("op", 6.0)]).unwrap();
        assert_eq!(a[0], vec![3.0, 2.0, 1.0]);
        run(&ChannelOpsTool, &mut a, &[("op", 0.0)]).unwrap();
        assert!(a[0].iter().sum::<f32>().abs() < 1e-6);
        let mut mono = vec![vec![1.0, 2.0]];
        assert!(run(&ChannelOpsTool, &mut mono, &[("op", 1.0)]).is_err());
        run(&ChannelLayoutTool, &mut mono, &[("to", 1.0)]).unwrap();
        assert_eq!(mono, vec![vec![1.0, 2.0], vec![1.0, 2.0]]);
        let mut st = vec![vec![1.0, 0.0], vec![0.0, 1.0]];
        run(&ChannelLayoutTool, &mut st, &[]).unwrap();
        assert_eq!(st, vec![vec![0.5, 0.5]]);
    }

    #[test]
    fn the_registry_holds_every_s4_tool_with_working_defaults() {
        let tools = all();
        let ids: Vec<&str> = tools.iter().map(|t| t.id()).collect();
        for id in [
            "enhance",
            "spectral-recovery",
            "wow-flutter",
            "music-rebalance",
            "dialogue-isolate",
            "center-extract",
            "deconstruct",
            "debleed",
            "gain",
            "normalize",
            "loudness",
            "eq",
            "eq-match",
            "fade",
            "phase",
            "azimuth",
            "time-pitch",
            "resample",
            "dither",
            "leveler",
            "ambience-match",
            "signal-generator",
            "channel-ops",
            "channel-layout",
        ] {
            assert!(ids.contains(&id), "{id}");
        }
        assert_eq!(ids.len(), 24);
    }

    #[test]
    fn one_broken_sample_does_not_spoil_the_shaped_dither_after_it() {
        for bad in [f32::NAN, f32::INFINITY] {
            let clean = sine(440.0, 0.5, 0.1);
            let mut x = vec![clean.clone()];
            x[0][100] = bad;
            dither(&mut x, 16, DitherKind::Shaped);
            for (i, (y, c)) in x[0].iter().zip(&clean).enumerate() {
                if i != 100 {
                    assert!((y - c).abs() < 8.0 / 32_768.0, "{bad}, sample {i}: {y} {c}");
                }
            }
        }
    }
}
