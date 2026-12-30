//! The clip as the SmartWarp render plays it: at its new pitch and split into what is
//! stretched and what is cut ([`Material`]), and the pieces of a plan laid side by side.
//!
//! The pitch is changed once, before anything is split or cut. So the low band ends at the
//! same frequency in every layer (split first and shifted afterwards, the layers overlap or
//! leave a hole around 150 Hz), every drum hit is a plain copy of the shifted sound, and the
//! passes of the timing and level checks do not repeat that work.

use super::analysis::{Analysis, filter_zero_phase};
use super::partials::Partials;
use super::plan::{LAYERS, MatchPlan, Piece};
use super::render::{Hooks, Layers, MatchError, Stage, separate};
use super::timemap::TimeMap;
use super::zones::{self, Passage};
use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// Upper edge of the low band, Hz: kick, 808 and bass are one signal below it.
const LOW_HZ: f64 = 150.0;
/// Between the mid and the high band of the layer levels, Hz.
const HIGH_HZ: f64 = 4000.0;
/// Fade at the clip's last sample, seconds.
const CLIP_END: f64 = 0.005;
/// Time in which every layer comes from zero to what it is, seconds. The separation leaves the
/// layers steps at the clip's first sample that cancel only where all of them play alike.
const CLIP_START: f64 = 0.003;
/// Frame lengths, seconds: long ones to tell held notes apart, short ones for the low band and
/// for what sounds between the hits.
const LONG: f64 = 0.1;
const SHORT: f64 = 0.05;

/// Runs `work` for `0..count` on a few threads and hands every result to `take` in order, on
/// this thread.
pub(crate) fn in_order<T: Send>(
    count: usize,
    work: impl Fn(usize) -> T + Sync,
    mut take: impl FnMut(usize, T),
) {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get() / 2)
        .clamp(1, 8)
        .min(count);
    if threads <= 1 {
        for i in 0..count {
            take(i, work(i));
        }
        return;
    }
    let next = AtomicUsize::new(0);
    let (send, done) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            let send = send.clone();
            let (next, work) = (&next, &work);
            scope.spawn(move || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= count || send.send((i, work(i))).is_err() {
                        break;
                    }
                }
            });
        }
        drop(send);
        let mut waiting: Vec<Option<T>> = (0..count).map(|_| None).collect();
        let mut turn = 0;
        for (i, part) in done {
            waiting[i] = Some(part);
            while let Some(part) = waiting.get_mut(turn).and_then(Option::take) {
                take(turn, part);
                turn += 1;
            }
        }
    });
}

/// `input` read `ratio` times as fast (`out[n] = input(n * ratio)`): higher and shorter for a
/// ratio above 1. A Kaiser-windowed sinc of 16 zero crossings (β 8.6), band-limited to 0.97 of
/// the lower of both Nyquist frequencies, as a bank of 512 filters with the ones between them
/// interpolated.
pub(crate) fn repitch(input: &[f32], ratio: f64) -> Vec<f32> {
    const PHASES: usize = 512;
    const BETA: f64 = 8.6;
    const BLOCK: usize = 1 << 16;
    if (ratio - 1.0).abs() < 1.0e-9 {
        return input.to_vec();
    }
    let cutoff = if ratio > 1.0 { 0.97 / ratio } else { 0.97 };
    let width = 16.0 / cutoff;
    let reach = width.ceil() as usize;
    let taps = 2 * reach;
    let i0_beta = crate::spectral::bessel_i0(BETA);
    // Filter `f` reads at `f / PHASES` after sample `reach - 1` of its taps.
    let mut bank = vec![0.0f32; (PHASES + 1) * taps];
    for (f, filter) in bank.chunks_exact_mut(taps).enumerate() {
        for (j, tap) in filter.iter_mut().enumerate() {
            let t = (f as f64 / PHASES as f64 + (reach - 1) as f64 - j as f64).abs();
            let r = t / width;
            if r >= 1.0 {
                continue;
            }
            let x = core::f64::consts::PI * t * cutoff;
            let sinc = if x < 1.0e-9 { 1.0 } else { x.sin() / x };
            let shape = crate::spectral::bessel_i0(BETA * (1.0 - r * r).sqrt()) / i0_beta;
            *tap = (cutoff * sinc * shape) as f32;
        }
    }
    let count = (input.len() as f64 / ratio).ceil() as usize;
    let mut out = Vec::with_capacity(count);
    let block = |b: usize| -> Vec<f32> {
        let mut edge = vec![0.0f32; taps];
        (b * BLOCK..((b + 1) * BLOCK).min(count))
            .map(|n| {
                let position = n as f64 * ratio;
                let centre = position.floor();
                let phase = (position - centre) * PHASES as f64;
                let f = (phase as usize).min(PHASES - 1);
                let part = (phase - f as f64) as f32;
                let first = centre as i64 + 1 - reach as i64;
                let x = match usize::try_from(first)
                    .ok()
                    .and_then(|first| input.get(first..first + taps))
                {
                    Some(x) => x,
                    None => {
                        for (j, e) in edge.iter_mut().enumerate() {
                            *e = usize::try_from(first + j as i64)
                                .ok()
                                .and_then(|i| input.get(i))
                                .copied()
                                .unwrap_or(0.0);
                        }
                        &edge
                    }
                };
                let near = &bank[f * taps..(f + 1) * taps];
                let far = &bank[(f + 1) * taps..(f + 2) * taps];
                let mut sums = [0.0f32; 8];
                for ((x, a), b) in x.chunks(8).zip(near.chunks(8)).zip(far.chunks(8)) {
                    for (((s, x), a), b) in sums.iter_mut().zip(x).zip(a).zip(b) {
                        *s += x * (a + (b - a) * part);
                    }
                }
                sums.iter().sum()
            })
            .collect()
    };
    in_order(count.div_ceil(BLOCK), block, |_, part| out.extend(part));
    out
}

/// A layer of the render.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    /// Sustained sound: stretched.
    Music,
    /// Hits: copied to their places, the sound between them stretched.
    Drums,
    /// The band below [`LOW_HZ`] of both.
    Low,
}

/// Where a layer changes from one piece to the next, samples of the result.
type Seam = (i64, i64);

/// What the piece before still plays across the coming seam.
type Tail = Option<Vec<Vec<f32>>>;

/// Lays the next piece of one layer into `out`: `part` (from sample `from` on; `None` is a
/// dropped piece) takes over from `tail` across `enter`, plays alone up to `leave` and leaves
/// what it plays from there in `tail`. `power` keeps the level across the seam for sustained
/// sound, whatever the two sides have in common: equal power for strangers, equal gain for the
/// same sound.
fn lay(
    out: &mut [Vec<f32>],
    tail: &mut Tail,
    part: Option<&[Vec<f32>]>,
    from: i64,
    enter: Seam,
    leave: Seam,
    power: bool,
) {
    let old = tail.take();
    let width = (enter.1 - enter.0).max(0) as usize;
    if width > 0 && (old.is_some() || part.is_some()) {
        let start = (enter.0 - from) as usize;
        let new = |c: usize| part.map(|p| &p[c][start..start + width]);
        let (mut before, mut after, mut both) = (0.0f64, 0.0f64, 0.0f64);
        if power && let Some(old) = &old {
            for (c, a) in old.iter().enumerate() {
                let Some(b) = new(c) else { continue };
                for (&a, &b) in a.iter().zip(b) {
                    before += f64::from(a) * f64::from(a);
                    after += f64::from(b) * f64::from(b);
                    both += f64::from(a) * f64::from(b);
                }
            }
        }
        for i in 0..width {
            let t = (i as f64 + 0.5) / width as f64;
            let (mut fall, mut rise) = (1.0 - t, t);
            if power {
                (rise, fall) = (t * core::f64::consts::FRAC_PI_2).sin_cos();
                let wanted = fall * fall * before + rise * rise * after;
                let found = wanted + 2.0 * fall * rise * both;
                if wanted > 0.0 && found > 0.0 {
                    let gain = (wanted / found).sqrt().clamp(0.7, 1.4);
                    fall *= gain;
                    rise *= gain;
                }
            }
            let s = enter.0 as usize + i;
            for (c, out) in out.iter_mut().enumerate() {
                if let Some(old) = &old {
                    out[s] += fall as f32 * old[c][i];
                }
                if let Some(part) = part {
                    out[s] += rise as f32 * part[c][start + i];
                }
            }
        }
    }
    let Some(part) = part else {
        return;
    };
    let (a, b) = (enter.1.max(from), leave.0);
    if b > a {
        for (out, part) in out.iter_mut().zip(part) {
            let own = &part[(a - from) as usize..(b - from) as usize];
            for (o, v) in out[a as usize..b as usize].iter_mut().zip(own) {
                *o += v;
            }
        }
    }
    if leave.1 > leave.0 {
        *tail = Some(
            part.iter()
                .map(|p| p[(leave.0 - from) as usize..(leave.1 - from) as usize].to_vec())
                .collect(),
        );
    }
}

/// Length of the music cross-fade at a cut: a third of a beat, kept between 80 and 250 ms so a
/// fast piece is not smeared over two beats and a slow one still hides the seam.
fn music_fade_seconds(tempo_bpm: f64) -> f64 {
    let beat = if tempo_bpm.is_finite() && tempo_bpm > 20.0 {
        60.0 / tempo_bpm
    } else {
        0.6
    };
    (0.3 * beat).clamp(0.08, 0.25)
}

/// Per-sample gain of layer `c`: a held-back layer fades out over 180 ms (low harmonic 250 ms)
/// into its bar; a returning one comes back in 60 ms ending on the bar. S-curves.
fn layer_gain(plan: &MatchPlan, c: usize, rate: f64, out_len: usize) -> Vec<f32> {
    let early = (0.005 * rate).round() as i64;
    let at = |i: usize| match plan.layers.get(i) {
        _ if i == 0 => 0,
        Some(l) => {
            ((l.heard_start * rate).round() as i64 - early).clamp(0, out_len as i64) as usize
        }
        None => out_len,
    };
    let mut g = vec![1.0f32; out_len];
    for (i, l) in plan.layers.iter().enumerate() {
        let from = at(i);
        let to = at(i + 1).max(from);
        g[from..to].fill(l.gain[c]);
    }
    for i in 1..plan.layers.len() {
        let previous = plan.layers[i - 1].gain[c];
        let next = plan.layers[i].gain[c];
        if (next - previous).abs() < 1.0e-4 {
            continue;
        }
        let seconds = match next < previous {
            true if c == 0 => 0.25,
            true => 0.18,
            false => 0.06,
        };
        let end = at(i);
        let start = at(i - 1).max(end.saturating_sub((seconds * rate).round() as usize));
        let span = end.saturating_sub(start).max(1) as f32;
        for s in start..end {
            let t = (s - start) as f32 / span;
            g[s] = previous + (next - previous) * t * t * (3.0 - 2.0 * t);
        }
    }
    g
}

/// The clip at its new pitch, ready to be played through a plan any number of times.
pub(crate) struct Material {
    rate: f64,
    ratio: f64,
    channels: usize,
    /// The harmonic layer above the low band.
    music: Vec<Vec<f32>>,
    /// The percussive layer above the low band.
    drums: Vec<Vec<f32>>,
    /// The low band of the clip, and the harmonic layer's share of it.
    low: Vec<Vec<f32>>,
    low_music: Vec<Vec<f32>>,
    /// Attacks, samples of the material.
    onsets: Vec<f64>,
}

impl Material {
    /// The material `plan` needs. Pass the pre-separated `layers` of the same region to avoid
    /// separating again.
    pub(crate) fn new(
        target: &[&[f32]],
        rate: f64,
        analysis: &Analysis,
        plan: &MatchPlan,
        layers: Option<&Layers>,
    ) -> Self {
        const SILENT: &[&[f32]] = &[&[]];
        let target = if target.is_empty() { SILENT } else { target };
        let ratio = 2f64.powf(plan.total_cents / 1200.0);
        let mut m = Self {
            rate,
            ratio,
            channels: target.len(),
            music: Vec::new(),
            drums: Vec::new(),
            low: Vec::new(),
            low_music: Vec::new(),
            onsets: analysis.onsets.iter().map(|o| o * rate / ratio).collect(),
        };
        let own;
        let layers = match layers {
            Some(l) if l.harmonic.len() == target.len() && l.percussive.len() == target.len() => l,
            _ => {
                own = separate(target, rate);
                &own
            }
        };
        // Below 150 Hz the 808, bass and kick are one signal: rendering their harmonic and
        // percussive parts two different ways would make them cancel.
        let split = |i: usize| {
            let layer = if i.is_multiple_of(2) {
                &layers.harmonic[i / 2]
            } else {
                &layers.percussive[i / 2]
            };
            let mut above = repitch(layer, ratio);
            let mut low = above.clone();
            filter_zero_phase(&mut low, LOW_HZ, rate, false);
            for (a, l) in above.iter_mut().zip(&low) {
                *a -= l;
            }
            (above, low)
        };
        in_order(2 * target.len(), split, |i, (above, low)| {
            if i.is_multiple_of(2) {
                m.music.push(above);
                m.low.push(low.clone());
                m.low_music.push(low);
            } else {
                m.drums.push(above);
                for (sum, l) in m.low[i / 2].iter_mut().zip(&low) {
                    *sum += l;
                }
            }
        });
        // Every layer starts at zero, and a clip cut off in the middle of a sound ends in a
        // short fade.
        let (rise, fade) = ((CLIP_START * rate) as usize, (CLIP_END * rate) as usize);
        for layer in [&mut m.music, &mut m.drums, &mut m.low, &mut m.low_music] {
            for x in layer {
                let step = x.first().copied().unwrap_or(0.0);
                for (i, v) in x.iter_mut().take(rise).enumerate() {
                    let t = i as f32 / rise as f32;
                    *v -= step * (0.5 + 0.5 * (core::f32::consts::PI * t).cos());
                }
                for (i, v) in x.iter_mut().rev().take(fade).enumerate() {
                    *v *= i as f32 / (fade - 1).max(1) as f32;
                }
            }
        }
        m
    }

    /// Whether this material is the one `plan` needs.
    pub(crate) fn fits(&self, plan: &MatchPlan) -> bool {
        (self.ratio - 2f64.powf(plan.total_cents / 1200.0)).abs() < 1.0e-12
    }

    /// Samples of the material.
    fn len(&self) -> usize {
        [&self.music, &self.drums]
            .into_iter()
            .flatten()
            .map(Vec::len)
            .min()
            .unwrap_or(0)
    }

    /// Plays `plan`. The result starts at `plan.new_start_seconds` on the timeline.
    ///
    /// # Errors
    /// [`MatchError::Cancelled`].
    pub(crate) fn play(
        &self,
        plan: &MatchPlan,
        hooks: &Hooks<'_>,
        stage: Stage,
    ) -> Result<Vec<Vec<f32>>, MatchError> {
        let rate = self.rate;
        let whole = [Piece {
            anchors: plan.anchors.clone(),
            heard_from: 0.0,
            heard_to: 1.0e9,
            ..Piece::default()
        }];
        let pieces: &[Piece] = if plan.pieces.is_empty() {
            &whole
        } else {
            &plan.pieces
        };
        let out_seconds = if plan.output_seconds > 0.0 {
            plan.output_seconds
        } else {
            plan.time_map().heard(self.len() as f64 * self.ratio / rate)
        };
        let out_len = ((out_seconds * rate).ceil() as usize).max(1);
        let layered = plan.layers.iter().any(|l| l.changed());
        let maps: Vec<TimeMap> = pieces
            .iter()
            .map(|p| TimeMap::new(p.anchors.clone()))
            .collect();
        let parts = [Part::Low, Part::Music, Part::Drums];
        let seams = parts.map(|part| self.seams(part, pieces, &maps, plan, out_len as i64));
        let low_gain = layered.then(|| {
            [
                layer_gain(plan, 0, rate, out_len),
                layer_gain(plan, 3, rate, out_len),
            ]
        });

        // One sum for everything, or music and drums apart while their levels still change.
        let mut out = vec![vec![0.0f32; out_len]; self.channels];
        let mut apart = if layered {
            [out.clone(), out.clone()]
        } else {
            [Vec::new(), Vec::new()]
        };
        let mut tails: Vec<Tail> = vec![None; parts.len()];
        let jobs = pieces.len() * parts.len();
        let cancel = hooks.cancel;
        // The held notes of every piece: found by whichever of the two layers comes first, and
        // dropped once both are played.
        let held: Vec<Mutex<Option<Arc<Partials>>>> =
            pieces.iter().map(|_| Mutex::default()).collect();
        let notes = |k: usize| held[k].lock().unwrap_or_else(PoisonError::into_inner);
        let render = |job: usize| {
            let (k, layer) = (job / parts.len(), job % parts.len());
            if pieces[k].silent || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return None;
            }
            let map = &maps[k];
            let span = |layer: usize| (seams[layer][k].0, seams[layer][k + 1].1);
            let (from, to) = span(layer);
            if to <= from {
                return None;
            }
            let held = || {
                let mut found = notes(k);
                let found = found.get_or_insert_with(|| {
                    let (music, drums) = (span(1), span(2));
                    let both = (music.0.min(drums.0), music.1.max(drums.1));
                    let music = self.passage(&self.music, map, both);
                    Arc::new(Partials::find(&music, &self.drums, LONG, cancel))
                });
                Arc::clone(found)
            };
            Some(match parts[layer] {
                Part::Low => {
                    let gain = low_gain.as_ref();
                    let weighted = gain.map(|gain| self.weighted_low(map, from, to, gain));
                    let low = weighted.as_ref().unwrap_or(&self.low);
                    zones::play(&self.passage(low, map, (from, to)), SHORT, cancel)
                }
                Part::Music => {
                    let music = self.passage(&self.music, map, (from, to));
                    held().play(&music, LONG, cancel)
                }
                Part::Drums => {
                    let drums = self.passage(&self.drums, map, (from, to));
                    held().play(&drums, SHORT, cancel)
                }
            })
        };
        in_order(jobs, render, |job, part| {
            let (k, layer) = (job / parts.len(), job % parts.len());
            if layer + 1 == parts.len() {
                *notes(k) = None;
            }
            let (enter, leave) = (seams[layer][k], seams[layer][k + 1]);
            let sum = match parts[layer] {
                Part::Music if layered => &mut apart[0],
                Part::Drums if layered => &mut apart[1],
                _ => &mut out,
            };
            lay(
                sum,
                &mut tails[layer],
                part.as_deref(),
                enter.0,
                enter,
                leave,
                parts[layer] != Part::Drums,
            );
            hooks.report(stage, (job + 1) as f32 / jobs as f32);
        });
        // A phase vocoder stopped early leaves a partial render: it is not handed out.
        if hooks.cancelled() {
            return Err(MatchError::Cancelled);
        }
        for (layer, mix) in apart.iter_mut().enumerate() {
            if mix.is_empty() {
                continue;
            }
            // Mid and high band of the layer, each at its own level.
            let gains = [
                layer_gain(plan, layer * 3 + 1, rate, out_len),
                layer_gain(plan, layer * 3 + 2, rate, out_len),
            ];
            debug_assert!(layer * 3 + 2 < LAYERS);
            for (out, mix) in out.iter_mut().zip(mix) {
                let mut mid = mix.clone();
                filter_zero_phase(&mut mid, HIGH_HZ, rate, false);
                for (s, o) in out.iter_mut().enumerate() {
                    *o += mid[s] * gains[0][s] + (mix[s] - mid[s]) * gains[1][s];
                }
            }
        }
        Ok(out)
    }

    /// The seams of a layer: one before every piece and one after the last, in order and not
    /// overlapping. The first attack heard at a cut comes whole from one side of its seam.
    fn seams(
        &self,
        part: Part,
        pieces: &[Piece],
        maps: &[TimeMap],
        plan: &MatchPlan,
        out_len: i64,
    ) -> Vec<Seam> {
        let samples = |seconds: f64| (seconds * self.rate).round() as i64;
        // A piece starts 10 ms before its beat. The beat must come whole from the new piece, so
        // every layer has changed over before it.
        let (fade, late) = match part {
            Part::Drums => (0.010, 0.005),
            Part::Music => (music_fade_seconds(plan.reference_bpm), 0.006),
            Part::Low => (0.030, 0.006),
        };
        let mut seams = vec![(0, 0)];
        for k in 1..pieces.len() {
            let cut = pieces[k].heard_from;
            let first_attack = (k - 1..=k)
                .filter(|&k| !pieces[k].silent)
                .flat_map(|k| {
                    let map = &maps[k];
                    let heard = move |o: &f64| map.heard(o * self.ratio / self.rate);
                    self.onsets.iter().map(heard)
                })
                .filter(|heard| (cut - 0.012..=cut + 0.030).contains(heard))
                .fold(f64::INFINITY, f64::min);
            let mut end = samples((cut + late).min(first_attack - 0.0015));
            let mut start = end - samples(fade);
            // A new piece has no sound before the clip's first sample.
            let first = (maps[k].heard(0.0) * self.rate).ceil() as i64;
            if !pieces[k].silent && first > start {
                start = first;
                end = end.max(start + samples(0.001));
            }
            let end = end.clamp(0, out_len);
            let before = seams[k - 1].1;
            seams.push((start.clamp(0, end).max(before), end.max(before)));
        }
        seams.push((out_len, out_len));
        seams
    }

    /// Samples `[from, to)` of a layer, or of all of its sound, along the map of a piece.
    fn passage<'a>(
        &'a self,
        channels: &'a [Vec<f32>],
        map: &'a TimeMap,
        (from, to): (i64, i64),
    ) -> Passage<'a> {
        Passage {
            channels,
            rate: self.rate,
            ratio: self.ratio,
            map,
            onsets: &self.onsets,
            from,
            to,
        }
    }

    /// The low band around what `[from, to)` plays, with both layers at their levels there.
    fn weighted_low(
        &self,
        map: &TimeMap,
        from: i64,
        to: i64,
        gain: &[Vec<f32>; 2],
    ) -> Vec<Vec<f32>> {
        let (rate, ratio) = (self.rate, self.ratio);
        let source = |s: i64| map.source(s as f64 / rate) / ratio;
        self.low
            .iter()
            .zip(&self.low_music)
            .map(|(low, music)| {
                let len = low.len() as i64;
                let a = (((source(from) - 0.25) * rate).floor() as i64).clamp(0, len) as usize;
                let b = (((source(to) + 0.25) * rate).ceil() as i64).clamp(a as i64, len) as usize;
                let mut out = vec![0.0f32; low.len()];
                for block in (a..b).step_by(32) {
                    let heard = (map.heard(block as f64 * ratio / rate) * rate).round() as i64;
                    let at = heard.clamp(0, gain[0].len() as i64 - 1) as usize;
                    let (h, p) = (gain[0][at], gain[1][at]);
                    for i in block..(block + 32).min(b) {
                        out[i] = h * music[i] + p * (low[i] - music[i]);
                    }
                }
                out
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::plan::BarLayer;
    use super::super::timemap::Anchor;
    use super::*;

    #[test]
    fn the_music_cross_fade_follows_the_tempo_within_its_limits() {
        assert!((music_fade_seconds(120.0) - 0.15).abs() < 1.0e-9);
        assert!((music_fade_seconds(90.0) - 0.2).abs() < 1.0e-9);
        // slow: capped; fast: floored; unknown: a fixed middle value
        assert!((music_fade_seconds(40.0) - 0.25).abs() < 1.0e-9);
        assert!((music_fade_seconds(300.0) - 0.08).abs() < 1.0e-9);
        assert!((music_fade_seconds(f64::NAN) - 0.18).abs() < 1.0e-9);
        let faster = music_fade_seconds(160.0);
        assert!(faster < music_fade_seconds(100.0));
    }

    #[test]
    fn a_clip_whose_layers_begin_with_a_step_starts_without_a_click() {
        // The steps of the two layers cancel: the clip itself starts at zero.
        const RATE: f64 = 48_000.0;
        let count = (2.0 * RATE) as usize;
        let step: Vec<f32> = (0..count)
            .map(|i| 0.15 * (-(i as f32) / 960.0).exp())
            .collect();
        let tone: Vec<f32> = (0..count)
            .map(|i| 0.2 * (core::f32::consts::TAU * 220.0 * i as f32 / 48_000.0).sin())
            .collect();
        let layers = Layers {
            harmonic: vec![tone.iter().zip(&step).map(|(t, s)| t + s).collect()],
            percussive: vec![step.iter().map(|s| -s).collect()],
        };
        let clip: &[&[f32]] = &[&tone];
        // Played twice in a row; the harmonic layer is held back at first, and the clip starts
        // between two samples of the result.
        let piece = |heard_from: f64, at: f64| Piece {
            anchors: vec![
                Anchor::new(0.0, at, false),
                Anchor::new(1.0, at + 1.0, false),
            ],
            heard_from,
            heard_to: at + 1.0,
            ..Piece::default()
        };
        let mut plan = MatchPlan {
            pieces: vec![piece(0.0, 0.0), piece(0.99, 1.00001)],
            output_seconds: 2.0,
            ..MatchPlan::default()
        };
        plan.layers = vec![
            BarLayer {
                gain: [1.0, 0.2, 0.2, 1.0, 1.0, 1.0],
                ..BarLayer::default()
            },
            BarLayer {
                heard_start: 1.5,
                ..BarLayer::default()
            },
        ];
        let analysis = Analysis {
            onsets: vec![0.0],
            ..Analysis::default()
        };
        let material = Material::new(clip, RATE, &analysis, &plan, Some(&layers));
        let stage = Stage::Render { pass: 0 };
        let Ok(y) = material.play(&plan, &Hooks::default(), stage) else {
            panic!("nobody cancelled it");
        };
        let y = &y[0];
        // The tone moves by less than 0.006 a sample.
        let mut last = 0.0;
        for (i, &v) in y[..(1.2 * RATE) as usize].iter().enumerate() {
            assert!((v - last).abs() < 0.012, "a step of {} at {i}", v - last);
            last = v;
        }
    }

    #[test]
    fn a_new_pitch_keeps_the_sound() {
        let tone: Vec<f32> = (0..4800)
            .map(|i| (core::f64::consts::TAU * 440.0 * f64::from(i) / 48_000.0).sin() as f32)
            .collect();
        assert_eq!(repitch(&tone, 1.0), tone);
        let up = repitch(&tone, 2.0);
        assert_eq!(up.len(), 2400);
        let worst = (100..2300)
            .map(|i| (up[i] - tone[2 * i]).abs())
            .fold(0.0f32, f32::max);
        assert!(worst < 0.05, "an octave up is {worst} off");
    }
}
