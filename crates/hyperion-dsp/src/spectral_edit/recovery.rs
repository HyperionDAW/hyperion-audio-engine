//! Spectral Recovery (rebuilds the highs a codec or a low sample rate cut off: their texture
//! from the octave below the cut, their level from the last third octave) and Ambience Match
//! (fills gaps or underlays the selection with a learned room tone).

use core::ops::Range;
use std::sync::{Arc, RwLock};

use super::document::{Planar, planar_len};
use super::lpc::fill::{Carried, solve_toeplitz};
use super::module::{
    Learned, ModuleCategory, ModuleError, ParamSpec, ParamUnit, Params, SpectralModule,
};
use super::noise::{NoiseProfile, analyse_whole_frames, percentile};
use super::ops::{Region, blend_with_selection, default_stft_for};
use super::repair::smooth_bins;
use super::stft::{EditWindow, OfflineStft, StftLayout, overlap_add, process_frames};
use super::utility::Summary;
use super::{Job, SpectralError, db_to_gain, power_to_db, smooth_step};
use crate::random::XorShift32;
use crate::spectral::Complex32;

/// Seconds from the start that [`detect_bandwidth_cutoff`] looks at.
pub const CUTOFF_SCAN_SECONDS: f64 = 30.0;

/// The lowest cut [`detect_bandwidth_cutoff`] looks for, in Hz.
const LOWEST_CUT_HZ: f64 = 2000.0;
/// Width of the bands compared on both sides of a possible cut, in Hz.
const CUT_BAND_HZ: f64 = 1200.0;
/// Distance from the lower band to the upper one, in Hz: how wide the cut itself may be.
const CUT_EDGE_HZ: f64 = 250.0;
/// Smallest drop from the lower band to everything above the cut, in dB.
const CUT_DROP_DB: f32 = 20.0;
/// How far the quiet part of the band below a cut may lie under its loud part, in dB: more
/// and it is a few single tones, whose last one ends no band.
const CUT_BAND_SPREAD_DB: f32 = 40.0;

/// Frequency above which `audio` has (almost) nothing, when that edge is a cut rather than
/// a natural roll-off: the place where the mean spectrum falls furthest within 250 Hz, if it
/// falls by more than 20 dB and stays down up to the top. The bands beside the edge are
/// compared with each other, not with the loudest bin, so highs far below the bass count.
/// `None` for full-band audio or a gentle roll-off.
///
/// # Errors
/// Cancellation and STFT errors.
pub fn detect_bandwidth_cutoff(
    audio: &[Vec<f32>],
    sample_rate: f64,
    job: &Job<'_>,
) -> Result<Option<f64>, SpectralError> {
    let n = planar_len(audio).min((CUTOFF_SCAN_SECONDS * sample_rate) as usize);
    let layout = StftLayout::for_resolution(12, 4, EditWindow::Hann);
    if n < layout.size() {
        return Ok(None);
    }
    let bins = layout.bins();
    let mut sum = vec![0.0f64; bins];
    let mut frames = 0usize;
    analyse_whole_frames(audio, n, &layout, job, |_, x| {
        for (s, b) in sum.iter_mut().zip(x) {
            *s += f64::from(b.norm());
        }
        frames += 1;
    })?;
    let k = frames.max(1) as f64;
    let mut level: Vec<f32> = sum.iter().map(|&s| (s / k) as f32).collect();
    smooth_bins(&mut level, 3);
    for v in &mut level {
        *v = 20.0 * (*v + 1.0e-7).log10();
    }
    let bins_of = |hz: f64| (hz * layout.size() as f64 / sample_rate).round() as usize;
    let band = bins_of(CUT_BAND_HZ).max(8);
    let edge = bins_of(CUT_EDGE_HZ).max(3);
    let at = |from: usize, to: usize, percent: usize| {
        percentile(&mut level[from..to.min(bins)].to_vec(), percent)
    };
    let mut best = (CUT_DROP_DB, None);
    // The last bins are left out: every converter rolls off there.
    for b in bins_of(LOWEST_CUT_HZ).max(band)..bins.saturating_sub(edge + 8) {
        // Low percentile below, high ones above: gaps between partials are not a cut, and a
        // lone pilot tone above one does not hide it.
        let below = at(b - band, b, 30);
        let above = at(b + edge, b + edge + band, 90).max(at(b + edge, bins, 98));
        let filled = below > at(b - band, b, 90) - CUT_BAND_SPREAD_DB;
        if filled && below - above > best.0 {
            best = (below - above, Some(b));
        }
    }
    Ok(best.1.map(|b| {
        let usual = at(b - band, b, 50);
        let mut cut = b + edge;
        while cut > b - band && level[cut] < usual - 10.0 {
            cut -= 1;
        }
        layout.bin_hz(cut, sample_rate)
    }))
}

/// Spectral Recovery settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RecoveryOptions {
    /// Where the audio stops (Hz).
    pub cutoff_hz: f64,
    /// Highest rebuilt frequency (Hz).
    pub max_hz: f64,
    /// Level of the rebuilt band (linear).
    pub gain: f32,
    /// Roll-off added to the expected one (dB per octave).
    pub extra_slope_db: f32,
}

/// The band whose level the rebuilt highs start from, as parts of the cut: its last third
/// octave without the edge itself.
const LAST_THIRD: (f64, f64) = (0.77, 0.97);
/// Centre of that band, as a part of the cut: the fall of the highs counts from here.
const LAST_THIRD_CENTRE: f64 = 0.87;
/// How far the level falls per octave above the cut (dB) when the last octave below it is
/// flat. This and [`SLOPE_SHARE`] are the usual course of drums, mixes, single instruments
/// and voices.
const HIGHS_FALL_DB: f32 = 5.5;
/// The part of the last octave's own slope that goes on above the cut. The whole slope would
/// make a formant or a dip below the cut far too much or too little sound above it.
const SLOPE_SHARE: f32 = 0.5;
/// Steeper slopes of the last octave count as these (dB per octave).
const SLOPE_RANGE_DB: (f32, f32) = (-20.0, 6.0);
/// The spectrum is flattened, and compared with what is there, over this part of the cut to
/// both sides.
const ENVELOPE_PART: usize = 16;

/// Moving mean over neighbouring bins. Keeps its memory from frame to frame.
#[derive(Debug, Default)]
struct MovingMean {
    /// Sum of all values before each position.
    sums: Vec<f64>,
}

impl MovingMean {
    fn load(&mut self, values: impl Iterator<Item = f32>) {
        self.sums.clear();
        let mut sum = 0.0f64;
        self.sums.push(sum);
        for v in values {
            sum += f64::from(v);
            self.sums.push(sum);
        }
    }

    /// Mean of the values up to `radius` places from the loaded value `i` (fewer at the ends).
    fn at(&self, i: usize, radius: usize) -> f32 {
        let from = i.saturating_sub(radius);
        let to = (i + radius + 1).min(self.sums.len().saturating_sub(1));
        ((self.sums[to] - self.sums[from]) / (to - from).max(1) as f64) as f32
    }
}

/// One rebuilt bin: what stays the same in every frame.
struct RebuiltBin {
    /// The bin below the cut it is copied from.
    source: usize,
    /// Distance from the centre of the last third octave.
    octaves: f32,
    /// 0 at the cut, 1 from 3 % above it.
    fade_in: f32,
}

/// Rebuilds `cutoff_hz..max_hz` of every frame.
///
/// The level starts at that of the last third octave below the cut and falls from there by a
/// fixed step per octave, half the slope of the last octave and `extra_slope_db`. The mean
/// magnitude measures it (not the mean power), so that a few loud tones under the cut lift
/// the highs less. The texture comes from the octave below the cut: bins are folded down by
/// half the cut until they land there, take the flattened spectrum (with half its contrast in
/// dB, as highs are more even than what lies under them) and advance their phase as a partial
/// shifted by the fold would. The new band fades in over 3 % of the cut. Only the power that
/// is missing is added: highs that are there stay as they are.
///
/// # Errors
/// Cancellation and STFT errors.
pub fn recover_highs(
    audio: &[Vec<f32>],
    sample_rate: f64,
    o: &RecoveryOptions,
    job: &mut Job<'_>,
) -> Result<Planar, SpectralError> {
    let layout = default_stft_for(sample_rate, 0);
    let size = layout.size() as f64;
    let bins = layout.bins();
    let cb = ((o.cutoff_hz * size / sample_rate) as usize).clamp(2, bins - 1);
    let mb = ((o.max_hz * size / sample_rate).ceil() as usize).min(bins - 1);
    let src_lo = cb / 2;
    let shift = cb - src_lo;
    let hop_phase = core::f64::consts::TAU * layout.hop() as f64 / size;
    let fade = (0.03 * cb as f64).max(1.0);
    let radius = (cb / ENVELOPE_PART).max(1);
    let part = |p: f64| (p * cb as f64) as usize;
    let last = part(LAST_THIRD.0)..part(LAST_THIRD.1).max(part(LAST_THIRD.0) + 1);
    let octave_lower = last.start / 2..(last.end / 2).max(last.start / 2 + 1);
    let rebuilt: Vec<RebuiltBin> = (cb..=mb)
        .map(|b| {
            let mut source = b;
            while source >= cb {
                source -= shift;
            }
            RebuiltBin {
                source: source.clamp(src_lo, cb - 1),
                octaves: (b as f64 / (LAST_THIRD_CENTRE * cb as f64)).log2() as f32,
                fade_in: smooth_step(((b - cb) as f64 / fade) as f32),
            }
        })
        .collect();
    let (mut below, mut contrast, mut above) = (
        MovingMean::default(),
        MovingMean::default(),
        MovingMean::default(),
    );
    // Magnitudes of the octave below the cut without their envelope.
    let mut flat = vec![0.0f32; cb - src_lo];
    let input: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
    process_frames(&input, &layout, job, |_, frame, x| {
        let level = |band: &Range<usize>| {
            let sum: f32 = x[band.clone()].iter().map(|v| v.norm()).sum();
            (sum / band.len().max(1) as f32).powi(2)
        };
        let start = level(&last);
        if start <= 0.0 {
            return;
        }
        let slope = (power_to_db(start, -160.0) - power_to_db(level(&octave_lower), -160.0))
            .clamp(SLOPE_RANGE_DB.0, SLOPE_RANGE_DB.1);
        let per_octave = SLOPE_SHARE * slope - HIGHS_FALL_DB - o.extra_slope_db;

        below.load(x[src_lo..cb].iter().map(|v| v.norm_sqr()));
        for (i, f) in flat.iter_mut().enumerate() {
            let mean = below.at(i, radius);
            *f = if mean > 0.0 {
                (x[src_lo + i].norm_sqr() / mean).sqrt()
            } else {
                0.0
            };
        }
        contrast.load(flat.iter().copied());
        above.load(x[cb..].iter().map(|v| v.norm_sqr()));

        for (i, r) in rebuilt.iter().enumerate() {
            let b = cb + i;
            let gain = db_to_gain(per_octave * r.octaves) * o.gain;
            let missing = start * gain * gain - above.at(i, radius);
            let mean = contrast.at(r.source - src_lo, radius);
            if missing <= 0.0 || mean <= 0.0 {
                continue;
            }
            let mag = (missing * flat[r.source - src_lo] / mean).sqrt() * r.fade_in;
            let phase =
                f64::from(x[r.source].arg()) + hop_phase * (b - r.source) as f64 * frame as f64;
            let phase = phase.rem_euclid(core::f64::consts::TAU) as f32;
            x[b] += Complex32::from_polar(mag, phase);
        }
    })
}

/// Spectral Recovery: rebuilds the high band lost to a codec, a low sample rate or a
/// band-limited transfer.
#[derive(Debug, Default)]
pub struct SpectralRecoveryTool {
    summary: Summary,
}

const RECOVERY_PARAMS: &[ParamSpec] = &[
    ParamSpec::toggle("auto", "Auto detect cutoff", true),
    ParamSpec::range(
        "cutoff",
        "Cutoff",
        ParamUnit::Hz,
        2000.0,
        20_000.0,
        11_000.0,
    )
    .with_step(10.0),
    ParamSpec::range(
        "maxFreq",
        "Rebuild up to",
        ParamUnit::Hz,
        4000.0,
        24_000.0,
        20_000.0,
    )
    .with_step(10.0),
    ParamSpec::range("gain", "Gain", ParamUnit::Db, -24.0, 12.0, 0.0).with_step(0.1),
    ParamSpec::range(
        "slope",
        "Extra roll-off",
        ParamUnit::DbPerOctave,
        0.0,
        12.0,
        3.0,
    )
    .with_step(0.1),
];

impl SpectralModule for SpectralRecoveryTool {
    fn id(&self) -> &'static str {
        "spectral-recovery"
    }
    fn name(&self) -> &'static str {
        "Spectral Recovery"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Repair
    }
    fn params(&self) -> &'static [ParamSpec] {
        RECOVERY_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.2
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
        let sr = region.sample_rate;
        let cutoff = if params.toggle("auto") {
            match detect_bandwidth_cutoff(audio, sr, job)? {
                Some(c) => c,
                None => {
                    self.summary.set(
                        "No band limit found; the audio is unchanged. To rebuild highs above a \
                         gentle roll-off, turn off auto detect and set the cutoff."
                            .to_owned(),
                    );
                    return Ok(());
                }
            }
        } else {
            params.get("cutoff")
        };
        let max_hz = params.get("maxFreq").min(0.49 * sr);
        if max_hz <= 1.02 * cutoff {
            self.summary
                .set("Nothing to rebuild above the cutoff.".to_owned());
            return Ok(());
        }
        let o = RecoveryOptions {
            cutoff_hz: cutoff,
            max_hz,
            gain: db_to_gain(params.get("gain") as f32),
            extra_slope_db: params.get("slope") as f32,
        };
        *audio = recover_highs(audio, sr, &o, job)?;
        self.summary.set(format!(
            "Rebuilt {:.1} - {:.1} kHz",
            cutoff / 1000.0,
            max_hz / 1000.0
        ));
        Ok(())
    }
}

// --------------------------------------------------------------------- ambience match

/// Ambience Match: adds a learned room tone, either only where the audio is clearly quieter than
/// it (gaps, edits), joined to the sound beside them, or under the whole selection.
#[derive(Debug, Default)]
pub struct AmbienceMatchTool {
    profile: RwLock<Option<Arc<NoiseProfile>>>,
}

const AMBIENCE_PARAMS: &[ParamSpec] = &[
    ParamSpec::choice(
        "mode",
        "Mode",
        &[
            "Fill gaps quieter than ambience",
            "Add under whole selection",
        ],
        0,
    ),
    ParamSpec::range("level", "Level", ParamUnit::Db, -24.0, 12.0, 0.0).with_step(0.1),
    ParamSpec::range(
        "variation",
        "Natural variation",
        ParamUnit::Percent,
        0.0,
        100.0,
        50.0,
    )
    .with_step(1.0),
];

/// The ambience is missing in a window of this many seconds with less than this share of its
/// power. A short window must be nearly silent; in a long one it is enough that the ambience is
/// turned down. An untouched room tone stays above all three.
const MISSING: [(f64, f64); 3] = [(0.01, 0.02), (0.04, 0.16), (0.2, 0.4)];
/// A place with this share of the ambience's power is complete.
const COMPLETE: f64 = 0.9;
/// Order of the filter that turns the ambience into white noise.
const WHITE_ORDER: usize = 32;
/// An end of a place may be this much less likely than the best one (natural logarithm): a few
/// samples too many are harmless, one too few leaves a step.
const END_SLACK: f64 = 8.0;
/// Odds (natural logarithm) from which it is certain that a place has ended.
const CERTAIN: f64 = 120.0;
/// What one sample adds to these odds at most: a drop of rain is no end.
const ONE_SAMPLE: f64 = 10.0;
/// Sound this many times over the ambience that begins at the end of a place is an onset.
const ONSET: f64 = 4.0;
/// Seconds within which an onset fades in from the place before it: too short to be heard.
const ONSET_SECONDS: f64 = 0.0005;
/// Samples between two looks at the cancel flag.
const CHECK_EVERY: usize = 1 << 16;

/// The learned room tone as a sound in time.
struct Ambience {
    /// Mean power of a sample.
    power: f64,
    /// Filter that turns it into white noise of power 1, for the newest sample first.
    white: Vec<f64>,
}

impl Ambience {
    /// `profile` is the power per bin of `layout`. `None` when it is silent.
    fn new(profile: &[f32], layout: &StftLayout) -> Option<Self> {
        let size = layout.size();
        let window = layout.window().table(size);
        let energy: f64 = window.iter().map(|&w| f64::from(w * w)).sum();
        let last = profile.len().saturating_sub(1);
        // The autocorrelation is the inverse transform of the power spectrum.
        let lag = |k: usize| {
            let sum: f64 = profile
                .iter()
                .enumerate()
                .map(|(b, &p)| {
                    let both = if b == 0 || b == last { 1.0 } else { 2.0 };
                    let angle = core::f64::consts::TAU * (b * k % size) as f64 / size as f64;
                    both * f64::from(p) * angle.cos()
                })
                .sum();
            sum / (size as f64 * energy)
        };
        let mut lags: Vec<f64> = (0..=WHITE_ORDER).map(lag).collect();
        let power = lags[0];
        if power <= 0.0 || !power.is_finite() {
            return None;
        }
        let peak = profile.iter().copied().fold(0.0f32, f32::max);
        lags[0] += 1e-9 * f64::from(peak) / energy;
        let mut first = vec![0.0f64; lags.len()];
        first[0] = 1.0;
        let white: Vec<f64> = match solve_toeplitz(&lags, &first) {
            Some((y, _)) if y[0] > 0.0 => y.iter().map(|v| v / y[0].sqrt()).collect(),
            _ => vec![1.0 / power.sqrt()],
        };
        Some(Self { power, white })
    }

    /// Power of `x[at]` after whitening with the samples before it: 1 on average where `x` is
    /// the ambience.
    fn error(&self, x: &[f32], at: usize) -> f64 {
        let known = x[..=at].iter().rev();
        let e: f64 = self
            .white
            .iter()
            .zip(known)
            .map(|(w, &v)| w * f64::from(v))
            .sum();
        e * e
    }

    /// As [`Self::error`], with the samples after it.
    fn error_backwards(&self, x: &[f32], at: usize) -> f64 {
        let known = x[at..].iter();
        let e: f64 = self
            .white
            .iter()
            .zip(known)
            .map(|(w, &v)| w * f64::from(v))
            .sum();
        e * e
    }

    /// The places of `x` where the ambience is missing, each with the share of its power that is
    /// left there.
    fn holes(
        &self,
        x: &[f32],
        sample_rate: f64,
        job: &Job<'_>,
    ) -> Result<Vec<(Range<usize>, f64)>, SpectralError> {
        let mut found: Vec<(Range<usize>, f64)> = Vec::new();
        if x.is_empty() {
            return Ok(found);
        }
        let mut errors = vec![0.0f32; x.len()];
        for (at, e) in errors.iter_mut().enumerate() {
            if at.is_multiple_of(CHECK_EVERY) {
                job.check()?;
            }
            *e = self.error(x, at) as f32;
        }
        for (seconds, share) in MISSING {
            job.check()?;
            let window = ((seconds * sample_rate).round() as usize).clamp(1, x.len());
            let places: Vec<Range<usize>> = self
                .quiet_runs(x, &errors, window, share)
                .iter()
                .filter_map(|run| self.place_in(x, &errors, run, window))
                .collect();
            for place in &places {
                for part in free_parts(place, &found) {
                    let left = self.left_in(x, &errors, &part);
                    if left < COMPLETE {
                        // From here on the place counts as filled.
                        errors[part.clone()].fill(1.0);
                        found.push((part, left));
                    }
                }
            }
        }
        Ok(found)
    }

    /// Share of the ambience's power in the middle of `x[part]`, before or after whitening,
    /// whichever is more.
    fn left_in(&self, x: &[f32], errors: &[f32], part: &Range<usize>) -> f64 {
        let middle = middle_of(part);
        let energy: f64 = x[middle.clone()]
            .iter()
            .map(|&v| f64::from(v).powi(2))
            .sum();
        let power = energy / (middle.len().max(1) as f64 * self.power);
        mean(&errors[middle]).max(power)
    }

    /// The stretches of `x` that windows of `window` samples cover in which less than `share` of
    /// the ambience is left, before and after whitening.
    fn quiet_runs(
        &self,
        x: &[f32],
        errors: &[f32],
        window: usize,
        share: f64,
    ) -> Vec<Range<usize>> {
        let limit = share * window as f64;
        let own = |at: usize| (f64::from(errors[at]), f64::from(x[at]).powi(2) / self.power);
        let (mut error, mut power) = (0.0f64, 0.0f64);
        let mut runs: Vec<Range<usize>> = Vec::new();
        for at in 0..x.len() {
            let new = own(at);
            error += new.0;
            power += new.1;
            if at >= window {
                let old = own(at - window);
                error -= old.0;
                power -= old.1;
            }
            if at + 1 < window || error >= limit || power >= limit {
                continue;
            }
            let start = at + 1 - window;
            match runs.last_mut() {
                Some(run) if run.end >= start => run.end = at + 1,
                _ => runs.push(start..at + 1),
            }
        }
        runs
    }

    /// The place itself in a `run` of quiet windows, which reach over its ends or stop short of
    /// them.
    fn place_in(
        &self,
        x: &[f32],
        errors: &[f32],
        run: &Range<usize>,
        window: usize,
    ) -> Option<Range<usize>> {
        let left = mean(&errors[middle_of(run)]).clamp(1e-6, COMPLETE);
        let (first, last) = (run.start + window / 2, run.end - window / 2);
        let from = run.start.saturating_sub(window);
        let to = (run.end + window).min(x.len());
        let before = (from..first).rev().map(|at| self.error_backwards(x, at));
        let after = errors[last..to].iter().map(|&e| f64::from(e));
        let start = first - reach_of(before, left);
        let end = last + reach_of(after, left);
        (start < end).then_some(start..end)
    }

    /// Adds `tone` to `x[hole]`. The sound on either side runs on into the hole and gives way to
    /// the tone at equal power: within `ramp` samples, before an onset within `short`.
    fn fill(
        &self,
        x: &mut [f32],
        hole: &Range<usize>,
        tone: &mut [f32],
        ramp: usize,
        short: usize,
    ) {
        let ramp = ramp.min(hole.len() / 2);
        let carried = Carried::new(x, hole, ramp);
        let (first, last) = (hole.start == 0, hole.end == x.len());
        let loud = carried.after.iter().map(|v| v * v).sum::<f64>()
            > ONSET * ONSET * self.power * ramp as f64;
        let place = &mut x[hole.clone()];
        if !first {
            let sides = place.iter_mut().zip(tone.iter_mut());
            hand_over(sides, &carried.before, ramp);
        }
        if !last {
            let sides = place.iter_mut().zip(tone.iter_mut()).rev();
            let ramp = if loud { ramp.min(short) } else { ramp };
            hand_over(sides, &carried.after, ramp);
        }
        for (v, t) in place.iter_mut().zip(tone.iter()) {
            *v += t;
        }
    }
}

/// Lets the sound `carried` into a place give way to what is there and to the new tone, `sides`,
/// within `ramp` samples from the edge inwards.
fn hand_over<'a>(
    sides: impl Iterator<Item = (&'a mut f32, &'a mut f32)>,
    carried: &[f64],
    ramp: usize,
) {
    for (i, (v, t)) in sides.take(ramp).enumerate() {
        let angle = core::f64::consts::FRAC_PI_2 * (i + 1) as f64 / (ramp + 1) as f64;
        let around = carried.get(i).map_or(*v, |&c| c as f32);
        *v += angle.cos() as f32 * (around - *v);
        *t *= angle.sin() as f32;
    }
}

/// How many of `errors`, read from the inside of a place outwards, still belong to it. `left` is
/// the share of the ambience's power in the place: every sample speaks for the place or for the
/// ambience, and the place ends at the last sample about as likely as the best one.
fn reach_of(errors: impl Iterator<Item = f64>, left: f64) -> usize {
    let (slope, offset) = (0.5 * (1.0 / left - 1.0), 0.5 * left.ln());
    let (mut odds, mut best, mut reach) = (0.0f64, 0.0f64, 0);
    for (i, e) in errors.enumerate() {
        odds += (slope * e + offset).min(ONE_SAMPLE);
        best = best.min(odds);
        if odds <= best + END_SLACK {
            reach = i + 1;
        }
        if odds > best + CERTAIN {
            break;
        }
    }
    reach
}

/// The parts of `place` that none of the `taken` places covers.
fn free_parts(place: &Range<usize>, taken: &[(Range<usize>, f64)]) -> Vec<Range<usize>> {
    let mut parts = vec![place.clone()];
    for (t, _) in taken {
        if t.start < place.end && t.end > place.start {
            parts = parts
                .iter()
                .flat_map(|p| [p.start..p.end.min(t.start), p.start.max(t.end)..p.end])
                .filter(|p| !p.is_empty())
                .collect();
        }
    }
    parts
}

/// `range` without its first and last quarter.
fn middle_of(range: &Range<usize>) -> Range<usize> {
    let quarter = range.len() / 4;
    range.start + quarter..range.end - quarter
}

fn mean(x: &[f32]) -> f64 {
    x.iter().map(|&v| f64::from(v)).sum::<f64>() / x.len().max(1) as f64
}

/// Makes room tone of the learned power per bin.
struct ToneMaker {
    power: Vec<f32>,
    /// How far each bin drifts (`0..=1`).
    variation: f64,
    rng: XorShift32,
    slow: Vec<f64>,
}

impl ToneMaker {
    /// Adds a frame of room tone, `scale` times the learned level, to the bins `x`.
    fn add_frame(&mut self, x: &mut [Complex32], scale: f32) {
        let Self {
            power,
            variation,
            rng,
            slow,
        } = self;
        for (b, v) in x.iter_mut().enumerate().skip(1) {
            // Box-Muller normal for the slow level drift of each bin.
            let gauss = (-2.0 * unit(rng).ln()).sqrt() * (core::f64::consts::TAU * unit(rng)).cos();
            slow[b] = 0.95 * slow[b] + 0.05 * (gauss * 0.35 * *variation).exp();
            // Rayleigh magnitude around the learned power, random phase.
            let mag = (f64::from(power[b]) * -unit(rng).max(1e-7).ln()).sqrt() * slow[b];
            let phase = (core::f64::consts::TAU * (unit(rng) - 0.5)) as f32;
            *v += Complex32::from_polar(mag as f32 * scale, phase);
        }
    }

    /// `len` samples of room tone from frames `scale` times the learned level.
    fn tone(
        &mut self,
        len: usize,
        scale: f32,
        stft: &mut OfflineStft,
        job: &Job<'_>,
    ) -> Result<Vec<f32>, SpectralError> {
        let layout = *stft.layout();
        let energy = stft.window().iter().map(|w| w * w).sum::<f32>() / layout.hop() as f32;
        let mut bins = vec![Complex32::new(0.0, 0.0); layout.bins()];
        let mut frame = vec![0.0f32; layout.size()];
        let mut out = vec![0.0f32; len];
        for f in 0..layout.num_frames(len) {
            job.check()?;
            bins.fill(Complex32::new(0.0, 0.0));
            self.add_frame(&mut bins, scale);
            stft.inverse(&bins, &mut frame);
            overlap_add(&mut out, &frame, layout.frame_start(f));
        }
        for v in &mut out {
            *v /= energy;
        }
        Ok(out)
    }
}

/// Fills every place of the selection where the ambience is missing. What is as loud as the
/// ambience or louder stays as it is, sample for sample.
fn fill_holes(
    audio: &mut Planar,
    region: &Region<'_>,
    layout: &StftLayout,
    maker: &mut ToneMaker,
    scale: f32,
    job: &mut Job<'_>,
) -> Result<(), SpectralError> {
    let Some(ambience) = Ambience::new(&maker.power, layout) else {
        return Ok(());
    };
    let mut stft = OfflineStft::new(*layout)?;
    let sel = region.selection;
    let short = (ONSET_SECONDS * region.sample_rate).round() as usize;
    let channels = audio.len();
    for (ch, x) in audio.iter_mut().enumerate() {
        if !sel.includes_channel(ch) {
            continue;
        }
        let within = if sel.is_empty() {
            0..x.len()
        } else {
            region.place(x.len())
        };
        for (hole, left) in ambience.holes(x, region.sample_rate, job)? {
            let hole = hole.start.max(within.start)..hole.end.min(within.end);
            if hole.is_empty() {
                continue;
            }
            let missing = (1.0 - left).max(0.0).sqrt() as f32;
            let mut tone = maker.tone(hole.len(), scale * missing, &mut stft, job)?;
            ambience.fill(x, &hole, &mut tone, region.ramp(), short);
        }
        job.report((ch + 1) as f64 / channels as f64)?;
    }
    Ok(())
}

/// Uniform value in `(0, 1)`.
fn unit(r: &mut XorShift32) -> f64 {
    (f64::from(r.next_u32()) + 0.5) / 4_294_967_296.0
}

impl AmbienceMatchTool {
    /// The learned room tone, if any.
    pub fn profile(&self) -> Option<Arc<NoiseProfile>> {
        self.profile.read().ok().and_then(|p| p.clone())
    }

    fn set_profile(&self, p: Option<NoiseProfile>) {
        if let Ok(mut slot) = self.profile.write() {
            *slot = p.map(Arc::new);
        }
    }
}

impl SpectralModule for AmbienceMatchTool {
    fn id(&self) -> &'static str {
        "ambience-match"
    }
    fn name(&self) -> &'static str {
        "Ambience Match"
    }
    fn category(&self) -> ModuleCategory {
        ModuleCategory::Utility
    }
    fn params(&self) -> &'static [ParamSpec] {
        AMBIENCE_PARAMS
    }
    fn context_seconds(&self, _: &Params) -> f64 {
        0.1
    }
    fn applies_mask(&self) -> bool {
        true
    }
    fn learn_label(&self) -> Option<&'static str> {
        Some("Learn Ambience")
    }
    fn needs_learning(&self, _: &Params) -> bool {
        self.profile().is_none()
    }
    fn learn(
        &self,
        audio: &Planar,
        sample_rate: f64,
        _: &Params,
        job: &mut Job<'_>,
    ) -> Result<Learned, ModuleError> {
        if (planar_len(audio) as f64) < 0.25 * sample_rate {
            return Err(ModuleError::Refused("select at least 0.25 s of room tone"));
        }
        let layout = default_stft_for(sample_rate, 1);
        let p = NoiseProfile::learn(audio, sample_rate, &layout, job)?;
        self.set_profile(Some(p));
        Ok(Learned {
            summary: "Ambience learned.".to_owned(),
            suggested: Vec::new(),
        })
    }
    fn learned_summary(&self) -> Option<String> {
        self.profile()
            .map(|p| format!("Ambience: {:.2} s learned", p.seconds))
    }
    fn forget(&self) {
        self.set_profile(None);
    }
    fn learned_state(&self) -> Option<Vec<u8>> {
        self.profile().map(|p| p.to_bytes())
    }
    fn restore_learned_state(&self, bytes: &[u8]) -> bool {
        match NoiseProfile::from_bytes(bytes).filter(NoiseProfile::is_valid) {
            Some(p) => {
                self.set_profile(Some(p));
                true
            }
            None => false,
        }
    }
    fn process(
        &self,
        audio: &mut Planar,
        region: &Region<'_>,
        params: &Params,
        job: &mut Job<'_>,
    ) -> Result<(), ModuleError> {
        let Some(profile) = self.profile() else {
            return Err(ModuleError::Refused(
                "learn the ambience first (select pure room tone, press Learn Ambience)",
            ));
        };
        let sr = region.sample_rate;
        let layout = default_stft_for(sr, 1);
        let power = profile.resampled(&layout, sr);
        if power.len() != layout.bins() {
            return Err(ModuleError::NeedsLearning);
        }
        // Overlapping frames of independent noise add up in power, not amplitude.
        let incoherent = (layout.size() as f32 / layout.hop() as f32).sqrt();
        let scale = db_to_gain(params.get("level") as f32) * incoherent;
        let mut maker = ToneMaker {
            slow: vec![1.0; power.len()],
            power,
            variation: params.get("variation") * 0.01,
            rng: XorShift32::new(0xa5b1),
        };
        let fill = params.choice("mode") == 0;
        if fill && !region.selection.has_frequency_limit() {
            fill_holes(audio, region, &layout, &mut maker, scale, job)?;
            return Ok(());
        }
        let mut out = if fill {
            let mut out = audio.clone();
            fill_holes(&mut out, region, &layout, &mut maker, scale, job)?;
            out
        } else {
            let input: Vec<&[f32]> = audio.iter().map(Vec::as_slice).collect();
            process_frames(&input, &layout, job, |_, _, x| maker.add_frame(x, scale))?
        };
        blend_with_selection(audio, &mut out, region, job)?;
        *audio = out;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use super::*;
    use crate::spectral_edit::level::{BandShape, Section};
    use crate::spectral_edit::selection::Selection;
    use crate::spectral_edit::utility::rms;
    use crate::spectral_edit::utility::tests::{SR, run, run_on};

    fn band_limited_noise(cut: f64, seconds: f64, seed: u32) -> Vec<f32> {
        let mut r = XorShift32::new(seed);
        // A brick-wall cut like a codec's: many partials below `cut`, nothing above.
        let partials: Vec<(f64, f64)> = (0..300)
            .map(|_| {
                let u = 0.5 + 0.5 * f64::from(r.next_bipolar());
                let f = 40.0 + u * (cut - 40.0);
                (f, core::f64::consts::PI * f64::from(r.next_bipolar()))
            })
            .collect();
        (0..(seconds * SR) as usize)
            .map(|i| {
                let t = core::f64::consts::TAU * i as f64 / SR;
                let v: f64 = partials.iter().map(|&(f, p)| (f * t + p).sin()).sum();
                (0.01 * v) as f32
            })
            .collect()
    }

    fn band_rms(x: &[f32], lo: f64) -> f32 {
        let mut y = x.to_vec();
        for _ in 0..4 {
            Section::new(BandShape::LowCut, SR, lo, 0.0, 0.71).run(&mut y);
        }
        rms(&[y])
    }

    #[test]
    fn a_codec_cut_is_found_and_full_band_audio_is_not() {
        let cut = band_limited_noise(8000.0, 3.0, 1);
        let c = detect_bandwidth_cutoff(&[cut], SR, &Job::new())
            .unwrap()
            .unwrap();
        assert!((6000.0..11_000.0).contains(&c), "{c}");
        let mut r = XorShift32::new(2);
        let full: Vec<f32> = (0..(3.0 * SR) as usize)
            .map(|_| 0.2 * r.next_bipolar())
            .collect();
        // Full band: no cut, or one at the very top that no tool acts on.
        let top = detect_bandwidth_cutoff(&[full], SR, &Job::new()).unwrap();
        assert!(top.is_none_or(|c| c > 0.45 * SR), "{top:?}");
    }

    #[test]
    fn recovery_puts_energy_back_above_the_cut() {
        let x = band_limited_noise(6000.0, 2.0, 3);
        let before = band_rms(&x, 12_000.0);
        let mut a = vec![x];
        let tool = SpectralRecoveryTool::default();
        run(&tool, &mut a, &[("auto", 0.0), ("cutoff", 6000.0)]).unwrap();
        let after = band_rms(&a[0], 12_000.0);
        assert!(after > 4.0 * before, "{before} -> {after}");
        assert!(tool.result_summary().unwrap().starts_with("Rebuilt 6.0"));
        // Nothing above the cut to rebuild: unchanged.
        let mut b = vec![band_limited_noise(6000.0, 1.0, 4)];
        let orig = b.clone();
        run(
            &tool,
            &mut b,
            &[("auto", 0.0), ("cutoff", 20_000.0), ("maxFreq", 20_000.0)],
        )
        .unwrap();
        assert_eq!(b, orig);
    }

    /// Partials every 40 Hz with random phases, `slope` dB per octave above 100 Hz, up to
    /// `cut`: a full mix has highs far below its bass.
    fn mix_like(cut: f64, slope: f64, seed: u32) -> Vec<f32> {
        let mut r = XorShift32::new(seed);
        let partials: Vec<(f64, f64, f64)> = (1..)
            .map(|k| 40.0 * f64::from(k))
            .take_while(|f| *f < cut)
            .map(|f| {
                let level = slope * (f / 100.0).max(1.0).log2();
                let phase = core::f64::consts::PI * f64::from(r.next_bipolar());
                (f, phase, 0.1 * 10.0f64.powf(level / 20.0))
            })
            .collect();
        (0..SR as usize)
            .map(|i| {
                let seconds = i as f64 / SR;
                let t = core::f64::consts::TAU * seconds;
                let v: f64 = partials
                    .iter()
                    .map(|&(f, p, g)| g * (f * t + p).sin())
                    .sum();
                // Faded at both ends: a jump there would put energy above the cut.
                (v * (seconds.min(1.0 - seconds) / 0.1).min(1.0)) as f32
            })
            .collect()
    }

    #[test]
    fn a_cut_far_below_the_level_of_the_bass_is_found_and_rebuilt() {
        // At 10 dB per octave the band under the cut is over 60 dB below the bass.
        for cut in [8000.0, 11_000.0] {
            let x = mix_like(cut, -10.0, 7);
            let full = mix_like(23_900.0, -10.0, 7);
            let found = detect_bandwidth_cutoff(core::slice::from_ref(&x), SR, &Job::new())
                .unwrap()
                .unwrap();
            assert!((found / cut - 1.0).abs() < 0.04, "{found} for {cut}");
            let tool = SpectralRecoveryTool::default();
            let mut a = vec![x.clone()];
            run(&tool, &mut a, &[]).unwrap();
            assert!(tool.result_summary().unwrap().starts_with("Rebuilt"));
            let before = band_rms(&x, 1.3 * cut);
            let after = band_rms(&a[0], 1.3 * cut);
            let wanted = band_rms(&full, 1.3 * cut);
            assert!(after > 4.0 * before, "{before} -> {after}");
            // A sensible level: within 10 dB of the highs that were there.
            assert!((after / wanted).log10().abs() < 0.5, "{after} for {wanted}");
        }
    }

    #[test]
    fn full_band_audio_is_left_unchanged_and_the_summary_says_so() {
        let mut r = XorShift32::new(8);
        let mut lp = 0.0f32;
        // Full-band sounds: a steep but even mix, white noise, and noise with a gentle fall.
        let falling: Vec<f32> = (0..SR as usize)
            .map(|_| {
                lp += 0.4 * (r.next_bipolar() - lp);
                0.2 * lp
            })
            .collect();
        let white: Vec<f32> = (0..SR as usize).map(|_| 0.2 * r.next_bipolar()).collect();
        // Single tones end no band either.
        let tones: Vec<f32> = (0..SR as usize)
            .map(|i| {
                let t = core::f64::consts::TAU * i as f64 / SR;
                (1..=12)
                    .map(|h| 0.05 * (440.0 * f64::from(h) * t).sin() as f32)
                    .sum::<f32>()
            })
            .collect();
        for x in [mix_like(23_900.0, -10.0, 9), white, falling, tones] {
            let tool = SpectralRecoveryTool::default();
            let mut a = vec![x.clone()];
            run(&tool, &mut a, &[]).unwrap();
            assert_eq!(a[0], x);
            let summary = tool.result_summary().unwrap();
            assert!(summary.starts_with("No band limit found"), "{summary}");
        }
    }

    /// `x` after Spectral Recovery with the cutoff set by hand.
    fn recovered(x: &[f32], cutoff: f64, set: &[(&str, f64)]) -> Vec<f32> {
        let mut a = vec![x.to_vec()];
        let mut all = vec![("auto", 0.0), ("cutoff", cutoff)];
        all.extend_from_slice(set);
        run(&SpectralRecoveryTool::default(), &mut a, &all).unwrap();
        a.swap_remove(0)
    }

    /// How much louder `x` is than `y` above `lo` Hz, in dB.
    fn louder_db(x: &[f32], y: &[f32], lo: f64) -> f32 {
        20.0 * (band_rms(x, lo) / band_rms(y, lo)).log10()
    }

    #[test]
    fn rebuilt_highs_are_as_loud_as_the_lost_ones_or_quieter() {
        for slope in [-4.0, -12.0] {
            let lost = mix_like(20_000.0, slope, 7);
            let out = recovered(&mix_like(8000.0, slope, 7), 8000.0, &[]);
            let db = louder_db(&out, &lost, 10_400.0);
            assert!(
                (-9.0..0.0).contains(&db),
                "{db} dB at {slope} dB per octave"
            );
        }
    }

    #[test]
    fn a_loud_tone_below_the_cut_hardly_lifts_the_highs() {
        let x = mix_like(8000.0, -10.0, 7);
        // 15 dB over everything else above 5.6 kHz.
        let tone = crate::spectral_edit::utility::tests::sine(7300.0, 0.005, 1.0);
        let with_tone: Vec<f32> = x.iter().zip(&tone).map(|(a, b)| a + b).collect();
        let quiet = recovered(&x, 8000.0, &[]);
        let out = recovered(&with_tone, 8000.0, &[]);
        // Measured away from both ends, where the tone starts and stops.
        let inside = 9600..38_400;
        let db = louder_db(&out[inside.clone()], &quiet[inside], 10_400.0);
        assert!(db < 8.0, "{db}");
    }

    #[test]
    fn highs_that_are_there_are_left_alone() {
        let x = mix_like(20_000.0, -4.0, 7);
        let out = recovered(&x, 8000.0, &[]);
        let added: Vec<f32> = out.iter().zip(&x).map(|(a, b)| a - b).collect();
        let db = 20.0 * (rms(&[added]) / band_rms(&x, 10_400.0)).log10();
        assert!(db < -60.0, "{db}");
    }

    #[test]
    fn rebuilt_highs_follow_the_hits_and_gaps_stay_silent() {
        // Hits of 75 ms every quarter of a second, every second one 20 dB quieter.
        const BEAT: usize = 12_000;
        let hits: Vec<f32> = band_limited_noise(8000.0, 1.0, 5)
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let place = (i % BEAT) as f32 / 3600.0;
                if place >= 1.0 {
                    return 0.0;
                }
                let level = if (i / BEAT).is_multiple_of(2) {
                    1.0
                } else {
                    0.1
                };
                v * level * (core::f32::consts::PI * place).sin().powi(2)
            })
            .collect();
        let out = recovered(&hits, 8000.0, &[]);
        for beat in 0..4 {
            let hit = beat * BEAT..beat * BEAT + BEAT / 2;
            let highs = band_rms(&out[hit.clone()], 10_400.0);
            let db = 20.0 * (highs / band_rms(&hits[hit], 4000.0)).log10();
            assert!((-12.0..-3.0).contains(&db), "hit {beat}: {db}");
            // The gap without the frames that reach into a hit.
            let gap = &out[beat * BEAT + 5800..beat * BEAT + 9900];
            assert!(gap.iter().all(|v| v.abs() < 1.0e-6), "gap {beat}");
        }
        let silence = vec![0.0f32; BEAT];
        assert_eq!(recovered(&silence, 8000.0, &[]), silence);
    }

    #[test]
    fn gain_and_extra_roll_off_lower_the_rebuilt_highs() {
        let x = mix_like(8000.0, -10.0, 7);
        let usual = recovered(&x, 8000.0, &[]);
        let quieter = recovered(&x, 8000.0, &[("gain", -6.0)]);
        let steeper = recovered(&x, 8000.0, &[("slope", 9.0)]);
        let db = louder_db(&quieter, &usual, 10_400.0);
        assert!((db + 6.0).abs() < 0.5, "{db}");
        let db = louder_db(&steeper, &usual, 10_400.0);
        assert!((-7.5..-4.5).contains(&db), "{db}");
    }

    #[test]
    fn a_cancelled_recovery_stops() {
        let flag = core::sync::atomic::AtomicBool::new(true);
        let o = RecoveryOptions {
            cutoff_hz: 8000.0,
            max_hz: 20_000.0,
            gain: 1.0,
            extra_slope_db: 3.0,
        };
        let out = recover_highs(
            &[vec![0.1; 48_000]],
            SR,
            &o,
            &mut Job::new().with_cancel(&flag),
        );
        assert_eq!(out, Err(SpectralError::Cancelled));
    }

    /// Room tone with a low rumble, and the tool that has learned it.
    fn rumble(seconds: f64, seed: u32) -> (Vec<f32>, AmbienceMatchTool) {
        let mut r = XorShift32::new(seed);
        let mut low = 0.0f32;
        let mut next = || {
            low = 0.998 * low + 0.001 * r.next_bipolar();
            low + 0.0005 * r.next_bipolar()
        };
        let x: Vec<f32> = (0..(seconds * SR) as usize).map(|_| next()).collect();
        let tool = AmbienceMatchTool::default();
        let p = Params::defaults(tool.params());
        tool.learn(&vec![x.clone()], SR, &p, &mut Job::new())
            .unwrap();
        (x, tool)
    }

    fn largest_step(x: &[f32]) -> f32 {
        x.windows(2).fold(0.0, |m, w| m.max((w[1] - w[0]).abs()))
    }

    #[test]
    fn ambience_fills_a_gap_without_a_click_and_touches_nothing_else() {
        let (room, tool) = rumble(3.0, 3);
        let gap = 60_000..79_200;
        let usual = largest_step(&room);
        let level = rms(&[room[gap.clone()].to_vec()]);
        let selections = [
            Selection::default(),
            Selection::time(1.25, 1.65),
            Selection::time(1.2, 1.7),
        ];
        for sel in &selections {
            let mut cut = room.clone();
            cut[gap.clone()].fill(0.0);
            let mut audio = vec![cut];
            run_on(&tool, &mut audio, sel, &[]).unwrap();
            let y = &audio[0];
            assert_eq!(y[..gap.start], room[..gap.start]);
            assert_eq!(y[gap.end..], room[gap.end..]);
            for edge in [gap.start, gap.end] {
                let step = largest_step(&y[edge - 20..edge + 20]);
                assert!(step < 1.3 * usual, "{step} at {edge}, usually {usual}");
            }
            let got = rms(&[y[gap.clone()].to_vec()]);
            assert!((0.6..1.6).contains(&(got / level)), "{got} vs {level}");
        }
        assert!(tool.applies_mask());
    }

    #[test]
    fn ambience_brings_back_a_stretch_that_was_turned_down() {
        let (room, tool) = rumble(3.0, 4);
        let place = 48_000..72_000;
        let mut audio = vec![room.clone()];
        for v in &mut audio[0][place.clone()] {
            *v *= 0.3;
        }
        run(&tool, &mut audio, &[]).unwrap();
        let y = &audio[0];
        let level = |x: &[f32]| rms(&[x[50_000..70_000].to_vec()]);
        let ratio = level(y) / level(&room);
        assert!((0.7..1.4).contains(&ratio), "{ratio}");
        // The ends are known to within a few samples here.
        assert_eq!(y[..place.start - 200], room[..place.start - 200]);
        assert_eq!(y[place.end + 200..], room[place.end + 200..]);
        let steps = largest_step(&y[place.start - 200..place.end + 200]);
        assert!(steps < 2.0 * largest_step(&room), "{steps}");
    }

    #[test]
    fn ambience_joins_a_word_cut_off_at_a_gap() {
        let (room, tool) = rumble(2.0, 6);
        let mut x = room;
        for (i, v) in x.iter_mut().enumerate() {
            *v += 0.3 * (core::f64::consts::TAU * 200.0 * i as f64 / SR).sin() as f32;
        }
        let gap = 48_050..60_070;
        x[gap.clone()].fill(0.0);
        let mut audio = vec![x.clone()];
        run(&tool, &mut audio, &[]).unwrap();
        let y = &audio[0];
        // The cut wave is a step of 0.29 at both ends.
        assert!(largest_step(&x) > 0.25);
        assert!(largest_step(y) < 0.03, "{}", largest_step(y));
        assert_eq!(y[..gap.start], x[..gap.start]);
        assert_eq!(y[gap.end..], x[gap.end..]);
    }

    #[test]
    fn ambience_fills_a_gap_at_the_learned_level() {
        let mut r = XorShift32::new(5);
        let room: Vec<f32> = (0..(SR * 1.0) as usize)
            .map(|_| 0.01 * r.next_bipolar())
            .collect();
        let tool = AmbienceMatchTool::default();
        assert!(run(&tool, &mut vec![vec![0.0; 48_000]], &[]).is_err());
        tool.learn(
            &vec![room.clone()],
            SR,
            &Params::defaults(tool.params()),
            &mut Job::new(),
        )
        .unwrap();
        assert!(
            tool.learned_summary()
                .unwrap()
                .starts_with("Ambience: 1.00")
        );
        let mut gap = vec![vec![0.0f32; 96_000]];
        run(&tool, &mut gap, &[]).unwrap();
        let got = rms(&[gap[0][10_000..86_000].to_vec()]);
        let want = rms(&[room]);
        assert!((got / want - 1.0).abs() < 0.35, "{got} vs {want}");
        // Loud audio gets nothing added in fill mode.
        let mut loud = vec![
            (0..48_000)
                .map(|_| 0.3 * r.next_bipolar())
                .collect::<Vec<f32>>(),
        ];
        let orig = loud.clone();
        run(&tool, &mut loud, &[]).unwrap();
        let diff: f32 = loud[0]
            .iter()
            .zip(&orig[0])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f32::max);
        assert!(diff < 1e-3, "{diff}");
        let bytes = tool.learned_state().unwrap();
        let other = AmbienceMatchTool::default();
        assert!(other.restore_learned_state(&bytes));
    }
}
