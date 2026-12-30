//! SmartWarp rendering: plays a clip through a [`MatchPlan`] and checks the result.
//!
//! - **Material**: the clip is brought to its new pitch once and split into the band below
//!   150 Hz, which stays one signal, and above it the harmonic and the percussive part of a
//!   median-filter HPSS ([`separate`]).
//! - **Layers**: each of them is played along the plan's time map with its attacks untouched
//!   (`zones`), and the pieces of an arrangement are laid side by side, every layer with its
//!   own cross-fade (`material`).
//! - **Self-check**: up to four renders; each one is re-analysed, rendered hits within 12 ms
//!   of a reference hit are measured and every onset anchor moves by the median error of the
//!   on-grid hits within half a beat around it. The best render is the result.
//!
//! Offline only; call from a worker thread. The `_with` entry points take [`Hooks`]: the
//! stages as they run and a cancel flag (the Smart Match studio shows every step and can
//! stop); without hooks they give the same result bit for bit.

use super::analysis::{Analysis, beat_at_time, filter_zero_phase, frame_size_for, time_at_beat};
use super::attacks;
use super::level::level_result;
use super::material::Material;
use super::plan::{MatchOptions, MatchPlan, Piece, Placement, PlanError, plan_match};
use super::timemap::Anchor;
use super::zones::load;
use crate::spectral::{Complex32, RealFft, periodic_hann};
use core::sync::atomic::{AtomicBool, Ordering};

/// A step of a match job, for [`Hooks::on_stage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Splitting the clip into its harmonic and percussive layers.
    Separate,
    /// The bar features of both songs (arrangement mode).
    Features,
    /// Planning the match.
    Plan,
    /// A render: `pass` 0 is the first, later ones are timing self-check passes.
    Render {
        /// The pass, from 0.
        pass: usize,
    },
    /// A render of the level self-check (arrangement mode).
    LevelCheck {
        /// The pass, from 0.
        pass: usize,
    },
    /// Moving the result to the reference's loudness (or keeping an edit's loudness).
    Level,
}

/// What a match job tells and obeys while it runs; the default has neither hook.
#[derive(Clone, Copy, Default)]
pub struct Hooks<'a> {
    /// Called on the job's thread when a stage starts (0), as a render goes (the share of its
    /// pieces done) and when a stage ends (1).
    pub on_stage: Option<&'a dyn Fn(Stage, f32)>,
    /// Set from another thread to stop the job: checked before every stage, between the
    /// pieces of a render and every 64 phase-vocoder frames; the job then returns
    /// [`MatchError::Cancelled`].
    pub cancel: Option<&'a AtomicBool>,
}

impl core::fmt::Debug for Hooks<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Hooks")
            .field("on_stage", &self.on_stage.is_some())
            .field("cancel", &self.cancel)
            .finish()
    }
}

impl Hooks<'_> {
    pub(crate) fn report(&self, stage: Stage, done: f32) {
        if let Some(on_stage) = self.on_stage {
            on_stage(stage, done);
        }
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancel.is_some_and(|c| c.load(Ordering::Relaxed))
    }

    /// Starts `stage`, unless the job was cancelled.
    pub(crate) fn begin(&self, stage: Stage) -> Result<(), MatchError> {
        if self.cancelled() {
            return Err(MatchError::Cancelled);
        }
        self.report(stage, 0.0);
        Ok(())
    }
}

/// Why a match job with [`Hooks`] gave no result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchError {
    /// No plan could be made.
    Plan(PlanError),
    /// [`Hooks::cancel`] was set.
    Cancelled,
}

impl From<PlanError> for MatchError {
    fn from(error: PlanError) -> Self {
        Self::Plan(error)
    }
}

impl core::fmt::Display for MatchError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Plan(error) => error.fmt(f),
            Self::Cancelled => f.write_str("Stopped."),
        }
    }
}

impl std::error::Error for MatchError {}

/// The result of a job run without a cancel flag, which cannot be cancelled.
pub(crate) fn uncancelled<T>(result: Result<T, MatchError>) -> Result<T, PlanError> {
    result.map_err(|error| match error {
        MatchError::Plan(error) => error,
        MatchError::Cancelled => unreachable!("cancelled without a cancel flag"),
    })
}

/// Harmonic and percussive layers of a clip, one `Vec` per channel each.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Layers {
    /// Harmonic part per channel.
    pub harmonic: Vec<Vec<f32>>,
    /// Percussive part per channel.
    pub percussive: Vec<Vec<f32>>,
}

/// The clip of a job, played again and again: first, in the timing and level passes, after an
/// edit.
pub(crate) struct Player<'a> {
    pub target: &'a [&'a [f32]],
    pub rate: f64,
    pub analysis: &'a Analysis,
    pub layers: Option<&'a Layers>,
    material: Option<Material>,
}

impl<'a> Player<'a> {
    /// The play region `target` (one slice per channel) with its analysis; pass its
    /// pre-separated `layers` to avoid separating it again.
    pub(crate) fn new(
        target: &'a [&'a [f32]],
        rate: f64,
        analysis: &'a Analysis,
        layers: Option<&'a Layers>,
    ) -> Self {
        Self {
            target,
            rate,
            analysis,
            layers,
            material: None,
        }
    }

    /// Plays `plan`, telling `stage` the share done.
    pub(crate) fn play(
        &mut self,
        plan: &MatchPlan,
        hooks: &Hooks<'_>,
        stage: Stage,
    ) -> Result<Vec<Vec<f32>>, MatchError> {
        let kept = self.material.take().filter(|m| m.fits(plan));
        let material = kept.unwrap_or_else(|| {
            Material::new(self.target, self.rate, self.analysis, plan, self.layers)
        });
        let audio = material.play(plan, hooks, stage);
        self.material = Some(material);
        audio
    }
}

/// Plan plus rendered audio of [`match_and_render`].
#[derive(Debug, Clone, PartialEq)]
pub struct MatchResult {
    /// The plan as corrected by the self-check.
    pub plan: MatchPlan,
    /// Rendered audio per channel; it starts at `plan.new_start_seconds` on the timeline.
    pub audio: Vec<Vec<f32>>,
}

/// The whole job: separate, plan, render and self-check the clip `target` (its play region,
/// one slice per channel) against the reference analysis.
///
/// # Errors
/// The [`PlanError`] of [`plan_match`].
pub fn match_and_render(
    reference: &Analysis,
    ref_place: &Placement,
    target: &[&[f32]],
    rate: f64,
    target_analysis: &Analysis,
    options: &MatchOptions,
    target_place: &Placement,
) -> Result<MatchResult, PlanError> {
    uncancelled(match_and_render_with(
        reference,
        ref_place,
        target,
        rate,
        target_analysis,
        options,
        target_place,
        &Hooks::default(),
    ))
}

/// [`match_and_render`] telling its stages and stopping on a cancel ([`Hooks`]).
///
/// # Errors
/// [`MatchError::Plan`] with the error of [`plan_match`]; [`MatchError::Cancelled`].
#[allow(clippy::too_many_arguments)]
pub fn match_and_render_with(
    reference: &Analysis,
    ref_place: &Placement,
    target: &[&[f32]],
    rate: f64,
    target_analysis: &Analysis,
    options: &MatchOptions,
    target_place: &Placement,
    hooks: &Hooks<'_>,
) -> Result<MatchResult, MatchError> {
    hooks.begin(Stage::Separate)?;
    let layers = separate(target, rate);
    hooks.report(Stage::Separate, 1.0);
    hooks.begin(Stage::Plan)?;
    let mut plan = plan_match(reference, ref_place, target_analysis, target_place, options)?;
    hooks.report(Stage::Plan, 1.0);
    let mut audio = render_with_timing_check_with(
        &mut Player::new(target, rate, target_analysis, Some(&layers)),
        &mut plan,
        reference,
        ref_place,
        options.refine,
        hooks,
    )?;
    hooks.begin(Stage::Level)?;
    level_result(
        &mut audio,
        rate,
        &mut plan,
        reference,
        ref_place,
        target_analysis,
        options,
    );
    hooks.report(Stage::Level, 1.0);
    Ok(MatchResult { plan, audio })
}

/// Renders `plan`, then (when `refine` and rhythm was matched) listens to the result and
/// corrects the onset anchors until the hits sit on the reference hits: at most four renders,
/// stopping below 0.6 ms mean error, when a pass gains less than 10 % or nothing moved.
#[allow(clippy::too_many_arguments)]
pub fn render_with_timing_check(
    target: &[&[f32]],
    rate: f64,
    target_analysis: &Analysis,
    plan: &mut MatchPlan,
    reference: &Analysis,
    ref_place: &Placement,
    refine: bool,
    layers: Option<&Layers>,
) -> Vec<Vec<f32>> {
    let rendered = render_with_timing_check_with(
        &mut Player::new(target, rate, target_analysis, layers),
        plan,
        reference,
        ref_place,
        refine,
        &Hooks::default(),
    );
    uncancelled(rendered).unwrap_or_default()
}

/// A render of the timing self-check that may be the one to keep.
struct TimingPass {
    /// Timing error and lost hits, seconds per hit of the first pass.
    cost: f64,
    audio: Vec<Vec<f32>>,
    anchors: Vec<Anchor>,
    pieces: Vec<Piece>,
    after_ms: f64,
    hits: usize,
    passes: usize,
}

/// [`render_with_timing_check`] telling each pass ([`Stage::Render`]) and stopping on a cancel.
pub(crate) fn render_with_timing_check_with(
    player: &mut Player<'_>,
    plan: &mut MatchPlan,
    reference: &Analysis,
    ref_place: &Placement,
    refine: bool,
    hooks: &Hooks<'_>,
) -> Result<Vec<Vec<f32>>, MatchError> {
    let rate = player.rate;
    let mut best_pass: Option<TimingPass> = None;
    let mut first_hits = 0usize;
    let scale = if ref_place.heard_per_source > 0.0 {
        ref_place.heard_per_source
    } else {
        1.0
    };
    let passes = if refine && plan.rhythm_applied { 4 } else { 1 };
    let mut audio = Vec::new();
    for pass in 0..passes {
        let stage = Stage::Render { pass };
        hooks.begin(stage)?;
        audio = player.play(plan, hooks, stage)?;
        if passes == 1 {
            break;
        }
        // Reference hits and beats on the result's own timeline.
        let ref_hits: Vec<f64> = reference
            .onsets
            .iter()
            .map(|o| ref_place.start_seconds + o * scale - plan.new_start_seconds)
            .collect();
        let grid_beats: Vec<f64> = reference
            .beats
            .iter()
            .map(|b| ref_place.start_seconds + b * scale - plan.new_start_seconds)
            .collect();
        let mut mono = mix_down(&audio);
        let peak = mono.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        if peak < 1.0e-6 {
            break;
        }
        for v in &mut mono {
            *v /= peak;
        }
        let (onsets, clarities) = attacks::find(&mono, rate);
        let mut residuals: Vec<(f64, f64)> = Vec::new();
        for (&t, &clarity) in onsets.iter().zip(&clarities) {
            if clarity < 0.12 {
                continue;
            }
            let first = ref_hits.partition_point(|&h| h < t - 0.012);
            let mut best = 1.0e9f64;
            for (k, &h) in ref_hits.iter().enumerate().skip(first) {
                if h > t + 0.012 {
                    break;
                }
                if reference.onset_clarity[k] >= 0.12 && (h - t).abs() < best.abs() {
                    best = t - h;
                }
            }
            if best > 1.0e8 {
                continue;
            }
            residuals.push((t, best));
        }
        if residuals.is_empty() {
            break;
        }
        let mean = residuals.iter().map(|r| r.1.abs()).sum::<f64>() / residuals.len() as f64;
        if pass == 0 {
            plan.residual_before_ms = mean * 1000.0;
        }
        plan.residual_after_ms = mean * 1000.0;
        plan.residual_hits = residuals.len();
        plan.refine_passes = pass + 1;
        // A hit of the first pass that no longer meets the reference counts as a miss at the edge
        // of the window, so losing the late hits is no improvement.
        if pass == 0 {
            first_hits = residuals.len();
        }
        let missing = first_hits.saturating_sub(residuals.len()) as f64;
        let cost = (mean * residuals.len() as f64 + 0.012 * missing) / first_hits as f64;
        let before = best_pass.as_ref().map_or(1.0e9, |b| b.cost);
        if cost < before {
            best_pass = Some(TimingPass {
                cost,
                audio: std::mem::take(&mut audio),
                anchors: plan.anchors.clone(),
                pieces: plan.pieces.clone(),
                after_ms: mean * 1000.0,
                hits: residuals.len(),
                passes: pass + 1,
            });
        }
        // Done when on target, or when another pass would no longer help.
        if mean < 0.0006 || pass + 1 == passes || cost > 0.9 * before {
            break;
        }
        // Each hit's anchor moves by the median error of the on-grid hits around it (within
        // half a beat): a shared offset is corrected, but no hit is pulled onto a nearby
        // instrumental note, and rolls between 16ths keep their spacing.
        let on_grid: Vec<(f64, f64)> = residuals
            .into_iter()
            .filter(|r| {
                if grid_beats.len() < 2 {
                    return true;
                }
                let u = beat_at_time(&grid_beats, r.0);
                (u - (u * 4.0).round() / 4.0).abs() <= 0.04
            })
            .collect();
        let mut corrected = 0usize;
        let mut correct = |anchors: &mut [Anchor], heard_from: f64, heard_to: f64| {
            for k in 0..anchors.len() {
                if !anchors[k].onset
                    || anchors[k].heard < heard_from
                    || anchors[k].heard >= heard_to
                {
                    continue;
                }
                let at = anchors[k].heard;
                let half = if grid_beats.len() >= 2 {
                    let u = beat_at_time(&grid_beats, at);
                    0.5 * (time_at_beat(&grid_beats, u + 0.5) - time_at_beat(&grid_beats, u - 0.5))
                } else {
                    0.4
                };
                let mut errors: Vec<f64> = on_grid
                    .iter()
                    .filter(|r| (r.0 - at).abs() <= half)
                    .map(|r| r.1)
                    .collect();
                if errors.len() < 2 {
                    continue;
                }
                let mid = errors.len() / 2;
                let e = *errors.select_nth_unstable_by(mid, f64::total_cmp).1;
                if e.abs() < 0.0004 {
                    continue;
                }
                let lo = if k > 0 {
                    anchors[k - 1].heard + 0.002
                } else {
                    -1.0e9
                };
                let hi = if k + 1 < anchors.len() {
                    anchors[k + 1].heard - 0.002
                } else {
                    1.0e9
                };
                let moved = (anchors[k].heard - e).min(hi).max(lo);
                if (moved - anchors[k].heard).abs() > 1.0e-5 {
                    anchors[k].heard = moved;
                    corrected += 1;
                }
            }
        };
        if plan.pieces.is_empty() {
            correct(&mut plan.anchors, -1.0e9, 1.0e9);
        } else {
            let count = plan.pieces.len();
            let starts: Vec<f64> = plan.pieces.iter().map(|p| p.heard_from).collect();
            for (k, piece) in plan.pieces.iter_mut().enumerate() {
                let from = if k == 0 { -1.0e9 } else { starts[k] };
                let to = if k + 1 == count { 1.0e9 } else { starts[k + 1] };
                correct(&mut piece.anchors, from, to);
            }
        }
        if corrected == 0 {
            break;
        }
    }
    // The best pass is the result, with the anchors it was played with.
    if let Some(best) = best_pass {
        audio = best.audio;
        plan.anchors = best.anchors;
        plan.pieces = best.pieces;
        plan.residual_after_ms = best.after_ms;
        plan.residual_hits = best.hits;
        plan.refine_passes = best.passes;
    }
    Ok(audio)
}

/// Renders the clip's play region (one slice per channel) through `plan`. The result starts
/// at `plan.new_start_seconds` on the timeline. Pass pre-separated `layers` of the same
/// region to avoid separating twice.
pub fn render_matched(
    target: &[&[f32]],
    rate: f64,
    analysis: &Analysis,
    plan: &MatchPlan,
    layers: Option<&Layers>,
) -> Vec<Vec<f32>> {
    let rendered = Player::new(target, rate, analysis, layers).play(
        plan,
        &Hooks::default(),
        Stage::Render { pass: 0 },
    );
    uncancelled(rendered).unwrap_or_default()
}

/// Mean of the channels.
pub(crate) fn mix_down(audio: &[Vec<f32>]) -> Vec<f32> {
    let len = audio.iter().map(Vec::len).min().unwrap_or(0);
    let scale = 1.0 / audio.len().max(1) as f32;
    (0..len)
        .map(|i| audio.iter().map(|c| c[i]).sum::<f32>() * scale)
        .collect()
}

/// Complementary zero-phase three-band split (low < 150 Hz, high > 4 kHz) that sums back to
/// the input exactly.
pub(crate) fn band_split(x: &[f32], rate: f64) -> [Vec<f32>; 3] {
    let mut low = x.to_vec();
    filter_zero_phase(&mut low, 150.0, rate, false);
    let rest: Vec<f32> = x.iter().zip(&low).map(|(a, b)| a - b).collect();
    let mut mid = rest.clone();
    filter_zero_phase(&mut mid, 4000.0, rate, false);
    let high = rest.iter().zip(&mid).map(|(a, b)| a - b).collect();
    [low, mid, high]
}

/// RMS level of `x` over `[from, to)` seconds, dB (-120 when empty).
pub(crate) fn rms_db(x: &[f32], rate: f64, from: f64, to: f64) -> f32 {
    let len = x.len() as f64;
    let a = (from * rate).clamp(0.0, len) as usize;
    let b = ((to * rate).clamp(a as f64, len)) as usize;
    if b <= a {
        return -120.0;
    }
    let sum: f64 = x[a..b].iter().map(|&v| f64::from(v) * f64::from(v)).sum();
    (10.0 * (sum / (b - a) as f64 + 1.0e-12).log10()) as f32
}

/// Median-filter HPSS (17 frames × 17 bins, soft masks from the channel average) applied to
/// every channel; harmonic + percussive reconstructs the input.
pub fn separate(channels: &[&[f32]], rate: f64) -> Layers {
    let num_channels = channels.len();
    let length = channels.iter().map(|c| c.len()).min().unwrap_or(0);
    let mut out = Layers {
        harmonic: vec![vec![0.0; length]; num_channels],
        percussive: vec![vec![0.0; length]; num_channels],
    };
    if num_channels == 0 || length == 0 {
        return out;
    }
    let n = frame_size_for(0.046 * rate);
    let Ok(fft) = RealFft::new(n) else {
        return out;
    };
    let mut h = Hpss::new(n, fft, num_channels, length);
    let first_frame = h.first_frame;
    let last_frame = h.last_frame;
    let frame_count = last_frame - first_frame + 1;
    for index in 0..frame_count {
        let f = first_frame + index;
        h.analyse(channels, f);
        if f - HPSS_RADIUS >= first_frame {
            h.finalise(f - HPSS_RADIUS, f, &mut out);
        }
    }
    for f in first_frame.max(last_frame - HPSS_RADIUS + 1)..=last_frame {
        h.finalise(f, last_frame, &mut out);
    }
    if frame_count <= HPSS_RADIUS {
        // Too short for the delayed pass above.
        for f in first_frame..first_frame.max(last_frame - HPSS_RADIUS + 1) {
            h.finalise(f, last_frame, &mut out);
        }
    }
    for layer in [&mut out.harmonic, &mut out.percussive] {
        for ch in layer.iter_mut() {
            for (v, &w) in ch.iter_mut().zip(&h.norm) {
                *v *= if w > 1.0e-3 { 1.0 / w } else { 0.0 };
            }
        }
    }
    out
}

const HPSS_RADIUS: i64 = 8;
const HPSS_RING: usize = 17;

/// Ring of the last 17 analysed frames for the streaming HPSS.
struct Hpss {
    n: usize,
    hop: usize,
    bins: usize,
    first_frame: i64,
    last_frame: i64,
    length: usize,
    fft: RealFft,
    window: Vec<f32>,
    mags: Vec<Vec<f32>>,
    spectra: Vec<Vec<Vec<Complex32>>>,
    frame: Vec<f32>,
    masked: Vec<Complex32>,
    time: Vec<f32>,
    mask_h: Vec<f32>,
    norm: Vec<f32>,
}

impl Hpss {
    fn new(n: usize, fft: RealFft, channels: usize, length: usize) -> Self {
        let hop = n / 4;
        let bins = n / 2 + 1;
        let mut window = vec![0.0f32; n];
        periodic_hann(&mut window);
        Self {
            n,
            hop,
            bins,
            first_frame: -((n / 2 / hop) as i64),
            last_frame: ((length + n / 2) / hop) as i64,
            length,
            fft,
            window,
            mags: vec![vec![0.0; bins]; HPSS_RING],
            spectra: vec![vec![vec![Complex32::new(0.0, 0.0); bins]; channels]; HPSS_RING],
            frame: vec![0.0; n],
            masked: vec![Complex32::new(0.0, 0.0); bins],
            time: vec![0.0; n],
            mask_h: vec![0.0; bins],
            norm: vec![0.0; length],
        }
    }

    fn slot(f: i64) -> usize {
        f.rem_euclid(HPSS_RING as i64) as usize
    }

    fn analyse(&mut self, channels: &[&[f32]], f: i64) {
        let slot = Self::slot(f);
        self.mags[slot].fill(0.0);
        let scale = 1.0 / channels.len() as f32;
        for (c, ch) in channels.iter().enumerate() {
            load(ch, f * self.hop as i64, &self.window, &mut self.frame);
            let spectrum = &mut self.spectra[slot][c];
            self.fft.forward(&self.frame, spectrum);
            for (m, v) in self.mags[slot].iter_mut().zip(spectrum.iter()) {
                *m += v.norm() * scale;
            }
        }
    }

    fn finalise(&mut self, f: i64, available_last: i64, out: &mut Layers) {
        let slot = Self::slot(f);
        let r = HPSS_RADIUS;
        let mut scratch = [0.0f32; HPSS_RING];
        for k in 0..self.bins {
            for (i, s) in scratch.iter_mut().enumerate() {
                let g = (f + i as i64 - r).clamp(self.first_frame, available_last);
                *s = self.mags[Self::slot(g)][k];
            }
            let hv = *scratch.select_nth_unstable_by(r as usize, f32::total_cmp).1;
            for (i, s) in scratch.iter_mut().enumerate() {
                let kk = (k as i64 + i as i64 - r).clamp(0, self.bins as i64 - 1) as usize;
                *s = self.mags[slot][kk];
            }
            let pv = *scratch.select_nth_unstable_by(r as usize, f32::total_cmp).1;
            let (hh, pp) = (hv * hv, pv * pv);
            self.mask_h[k] = if hh + pp > 1.0e-20 {
                hh / (hh + pp)
            } else {
                0.5
            };
        }
        let start = f * self.hop as i64 - (self.n / 2) as i64;
        for c in 0..out.harmonic.len() {
            for pass in 0..2 {
                for ((o, &v), &mh) in self
                    .masked
                    .iter_mut()
                    .zip(&self.spectra[slot][c])
                    .zip(&self.mask_h)
                {
                    *o = v * if pass == 0 { mh } else { 1.0 - mh };
                }
                self.fft.inverse(&self.masked, &mut self.time);
                let target = if pass == 0 {
                    &mut out.harmonic[c]
                } else {
                    &mut out.percussive[c]
                };
                for i in 0..self.n {
                    let s = start + i as i64;
                    if s < 0 || s >= self.length as i64 {
                        continue;
                    }
                    let s = s as usize;
                    target[s] += self.time[i] * self.window[i];
                    if c == 0 && pass == 0 {
                        self.norm[s] += self.window[i] * self.window[i];
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::analysis::analyse_mono;
    use super::super::analysis::tests::{A_MINOR, C_MINOR, RATE, test_loop};
    use super::*;

    #[test]
    fn hpss_and_band_split_reconstruct() {
        let (x, _) = test_loop(110.0, &C_MINOR, 0.0, 0.0);
        let x = &x[..48_000];
        let layers = separate(&[x], RATE);
        let (mut diff, mut energy) = (0.0f64, 0.0f64);
        // Away from the edges the layers sum back to the input.
        for i in 4096..x.len() - 4096 {
            let s = layers.harmonic[0][i] + layers.percussive[0][i];
            diff += f64::from(s - x[i]).powi(2);
            energy += f64::from(x[i]).powi(2);
        }
        assert!(diff < energy * 1.0e-6, "hpss residual {}", diff / energy);
        let bands = band_split(x, RATE);
        let worst = (0..x.len())
            .map(|i| (bands[0][i] + bands[1][i] + bands[2][i] - x[i]).abs())
            .fold(0.0f32, f32::max);
        assert!(worst < 1.0e-5, "band split residual {worst}");
        assert!(rms_db(&[], RATE, 0.0, 1.0) < -119.0);
    }

    #[test]
    fn a_clip_that_stays_where_it_is_comes_back_as_it_was() {
        let (x, _) = test_loop(110.0, &C_MINOR, -10.0, 0.0);
        let analysis = analyse_mono(&x, RATE, 0.0);
        let plan = MatchPlan {
            anchors: vec![
                Anchor::new(0.0, 0.0, false),
                Anchor::new(analysis.length_seconds, analysis.length_seconds, false),
            ],
            ..MatchPlan::default()
        };
        let same = render_matched(&[&x], RATE, &analysis, &plan, None);
        let (mut diff, mut energy) = (0.0f64, 0.0f64);
        for (a, b) in same[0].iter().zip(&x) {
            diff += f64::from(a - b).powi(2);
            energy += f64::from(*b).powi(2);
        }
        assert!(diff < energy * 1.0e-4, "residual {}", diff / energy);
    }

    /// Frequency of `x` over `[from, to)` seconds, from its rising zero crossings.
    fn frequency_of(x: &[f32], from: f64, to: f64) -> f64 {
        let (a, b) = ((from * RATE) as usize, (to * RATE) as usize);
        let crossings = (a + 1..b)
            .filter(|&i| x[i - 1] < 0.0 && x[i] >= 0.0)
            .count();
        crossings as f64 / (to - from)
    }

    #[test]
    fn the_planned_shift_is_what_the_render_applies() {
        // The Pitch card reads its semitones and cents from the plan's total: the render must
        // play exactly that.
        let tone: Vec<f32> = (0..(RATE * 3.0) as usize)
            .map(|i| 0.5 * (core::f64::consts::TAU * 440.0 * i as f64 / RATE).sin() as f32)
            .collect();
        let analysis = analyse_mono(&tone, RATE, 0.0);
        for total in [-200.0, 300.0, 0.0] {
            let plan = MatchPlan {
                anchors: vec![
                    Anchor::new(0.0, 0.0, false),
                    Anchor::new(analysis.length_seconds, analysis.length_seconds, false),
                ],
                total_cents: total,
                semitones: (total / 100.0).round() as i32,
                ..MatchPlan::default()
            };
            let out = render_matched(&[&tone], RATE, &analysis, &plan, None);
            let want = 440.0 * 2f64.powf(total / 1200.0);
            let got = frequency_of(&out[0], 0.8, 2.2);
            assert!(
                (got / want - 1.0).abs() < 0.01,
                "{total} cents: wanted {want:.1} Hz, got {got:.1} Hz"
            );
        }
    }

    #[test]
    fn legacy_render_regression() {
        let (ref_audio, ref_hits) = test_loop(96.0, &A_MINOR, 20.0, 0.08);
        let (tgt_audio, tgt_hits) = test_loop(110.0, &C_MINOR, -10.0, 0.0);
        let reference = analyse_mono(&ref_audio, RATE, 0.0);
        let target = analyse_mono(&tgt_audio, RATE, 0.0);
        let ref_place = Placement::at(1.0);
        let plan = plan_match(
            &reference,
            &ref_place,
            &target,
            &Placement::at(1.07),
            &MatchOptions::default(),
        )
        .expect("plan");
        let rendered = render_matched(&[&tgt_audio], RATE, &target, &plan, None);
        let after = analyse_mono(&rendered[0], RATE, 0.0);
        assert!(
            (after.tempo_bpm - 96.0).abs() < 1.0,
            "tempo {}",
            after.tempo_bpm
        );
        assert!(
            (after.tuning_cents - 20.0).abs() < 3.0,
            "tuning {}",
            after.tuning_cents
        );
        assert_eq!(after.key_root, 9, "key {}", after.key_name());
        let (mut error, mut matched) = (0.0, 0usize);
        for &hit in ref_hits.iter().step_by(2) {
            let want = ref_place.start_seconds + hit;
            let best = after
                .onsets
                .iter()
                .map(|o| (plan.new_start_seconds + o - want).abs())
                .fold(1.0f64, f64::min);
            if best < 0.05 {
                error += best;
                matched += 1;
            }
        }
        let expected = tgt_hits.len().div_ceil(2);
        let mean = error / matched.max(1) as f64;
        assert!(
            matched + 2 >= expected && mean < 0.006,
            "{matched}/{expected} beats, mean {} ms",
            mean * 1000.0
        );

        // The whole job with the self-check keeps the hits on the reference.
        let result = match_and_render(
            &reference,
            &ref_place,
            &[&tgt_audio, &tgt_audio],
            RATE,
            &target,
            &MatchOptions::default(),
            &Placement::at(1.07),
        )
        .expect("match");
        assert_eq!(result.audio.len(), 2);
        assert!(result.plan.refine_passes >= 1);
        assert!(
            result.plan.residual_after_ms <= result.plan.residual_before_ms + 1e-9
                && result.plan.residual_after_ms < 3.0,
            "residual {} -> {} ms",
            result.plan.residual_before_ms,
            result.plan.residual_after_ms
        );
    }
}
