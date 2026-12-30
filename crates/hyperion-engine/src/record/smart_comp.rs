//! Smart Comp for audio take folders (matches HyperION 1.x
//! behaviour, Hyperion's own code): rates every take phrase by phrase and builds a comp
//! from the best one per phrase.
//!
//! * **Units.** Phrases are cut in the middle of gaps (at least 150 ms) where every take is
//!   quiet, then split at the bar lines so a long phrase can change take mid-way; a piece
//!   under one beat stays with its neighbour.
//! * **Three or more takes carry a unit (consensus).** Pitch against the takes' median pitch
//!   at the same moment (each take lined up by its delay), timing by the delay of its level
//!   envelope against the median envelope (or against the grid line the takes' median entry
//!   sits on, whichever is closer), noise by its high band floor against the median floor.
//! * **Fewer.** Cents from the takes' common tuning, onsets against the grid, the floor
//!   against the level. Clipping always counts.
//! * **Choice.** The take per unit is chosen together (Viterbi over score × length); a take
//!   change inside a phrase (no gap before the unit) costs [`SWITCH_COST`], so the comp
//!   changes take only where one is clearly better. Ties go to the newest take; a unit nobody
//!   sings in plays the newest take; neighbours on one take merge.
//!
//! MIDI folders are rated by the arrangement.
//! Pure, allocation-bounded and off the audio thread: run it on a worker with a cancel flag.
//! Decode each take, then [`take_samples`] gives its analysis signal over the folder.
//!
//! One deliberate difference: the legacy analysis inserted the lead of a take that starts after
//! the folder in front of samples that already began at the folder start (silence there), which
//! moved such a take late by its lead a second time. [`take_samples`] aligns every take to the
//! folder start once.

#![allow(
    clippy::cast_possible_truncation,
    reason = "frame and sample positions and scores converted like the legacy analysis; values \
              are bounded by the folder length"
)]

use std::sync::atomic::{AtomicBool, Ordering};

/// The rate [`take_samples`] decimates to (about; integer decimation), Hz.
pub const ANALYSIS_RATE: f64 = 16_000.0;
/// Level envelope frame, seconds.
const FRAME_SECONDS: f64 = 0.010;
/// Pitch tracker hop, seconds.
const PITCH_HOP_SECONDS: f64 = 0.032;
/// What a take change inside a phrase costs, in score × beats (legacy 0.2).
pub const SWITCH_COST: f64 = 0.2;

/// How the folder is measured.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    /// Project tempo.
    pub bpm: f64,
    /// Beats per bar (units split at bar lines).
    pub beats_per_bar: u32,
    /// The timing grid, beats (a sixteenth: 0.25).
    pub grid_beats: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            bpm: 120.0,
            beats_per_bar: 4,
            grid_beats: 0.25,
        }
    }
}

/// A decoded audio take, as its clip plays it.
#[derive(Debug, Clone, Copy)]
pub struct TakeAudio<'a> {
    /// The source's channels at `rate`.
    pub channels: &'a [&'a [f32]],
    /// The source's sample rate.
    pub rate: f64,
    /// Where in the source the take's clip starts, seconds.
    pub file_offset_seconds: f64,
    /// The beat the take's clip starts on.
    pub start_beat: f64,
    /// Source seconds per timeline beat (the clip's stretch at the project tempo; 60 / bpm
    /// for a clip that is not stretched).
    pub seconds_per_beat: f64,
}

/// The mono analysis signal of `take` over the folder `[from_beat, to_beat)`, decimated by an
/// integer factor (averaging) to about `target_rate`; before the take's clip and past its
/// source it is silence, so every take starts at the folder start. Returns the samples and
/// their rate.
#[must_use]
pub fn take_samples(
    take: &TakeAudio<'_>,
    from_beat: f64,
    to_beat: f64,
    target_rate: f64,
) -> (Vec<f32>, f64) {
    let rate = if take.rate > 0.0 { take.rate } else { 48_000.0 };
    let decimate = ((rate / target_rate.max(1.0)).floor() as usize).max(1);
    let out_rate = rate / decimate as f64;
    let length = take.channels.iter().map(|c| c.len()).min().unwrap_or(0);
    if length == 0 || to_beat <= from_beat || take.channels.is_empty() {
        return (Vec::new(), out_rate);
    }
    let start_seconds =
        take.file_offset_seconds + (from_beat - take.start_beat) * take.seconds_per_beat;
    let first = (start_seconds * rate).floor() as i64;
    // The source before the clip's own start (a trimmed head) does not play.
    let clip_first = (take.file_offset_seconds.max(0.0) * rate).floor() as i64;
    let count = ((to_beat - from_beat) * take.seconds_per_beat * rate).ceil() as i64;
    let channels = take.channels.len() as f32;
    let step = decimate as i64;
    let mut out = Vec::with_capacity(usize::try_from(count / step + 1).unwrap_or(0));
    let mut i = 0i64;
    while i + step <= count {
        let mut acc = 0.0f32;
        for k in 0..step {
            let source = first + i + k;
            if source < clip_first {
                continue;
            }
            let Ok(at) = usize::try_from(source) else {
                continue;
            };
            if at >= length {
                continue;
            }
            let v: f32 = take.channels.iter().map(|c| c[at]).sum();
            acc += v / channels;
        }
        out.push(acc / decimate as f32);
        i += step;
    }
    (out, out_rate)
}

/// One take as [`analyse`] reads it.
#[derive(Debug, Clone)]
pub struct AnalysedTake {
    /// The take's id.
    pub id: u64,
    /// Its analysis signal from the folder start ([`take_samples`]).
    pub samples: Vec<f32>,
    /// The signal's rate.
    pub rate: f64,
}

/// A take's rating over one phrase.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TakeScore {
    /// The take.
    pub take: u64,
    /// It sings in the phrase (its level is within 30 dB of the loudest take).
    pub material: bool,
    /// Pitch, timing and noise ratings, `0..=1` (0.5: not measured).
    pub pitch: f32,
    /// See [`TakeScore::pitch`].
    pub timing: f32,
    /// See [`TakeScore::pitch`].
    pub noise: f32,
    /// The weighted rating (0 without material).
    pub total: f32,
}

impl TakeScore {
    fn new(take: u64) -> Self {
        Self {
            take,
            material: false,
            pitch: 0.5,
            timing: 0.5,
            noise: 0.5,
            total: 0.0,
        }
    }
}

/// A phrase of the result and every take's rating over it.
#[derive(Debug, Clone, PartialEq)]
pub struct Phrase {
    /// Range, beats.
    pub start_beat: f64,
    /// See [`Phrase::start_beat`].
    pub end_beat: f64,
    /// The take the comp plays there.
    pub best: u64,
    /// One per take, in the order given.
    pub scores: Vec<TakeScore>,
}

/// A comp segment: `[start_beat, end_beat)` plays `take`, rated `score` (-1: nobody sings).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Segment {
    /// Range, beats.
    pub start_beat: f64,
    /// See [`Segment::start_beat`].
    pub end_beat: f64,
    /// The take.
    pub take: u64,
    /// Its rating there, or -1.
    pub score: f32,
}

/// What [`analyse`] makes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SmartComp {
    /// The phrases with their ratings (merged where the comp stays on one take).
    pub phrases: Vec<Phrase>,
    /// The comp.
    pub comp: Vec<Segment>,
    /// Every take's mean phrase rating `(take, rating)` (0 where it never sings).
    pub take_totals: Vec<(u64, f32)>,
}

/// Rates the audio `takes` of the folder `[start_beat, end_beat)` (oldest first, the takes
/// left out of Smart Comp already removed) and builds the comp; see the
/// [module docs](self). `None` when `cancel` was set while it ran; an empty result for no takes
/// or an empty folder.
#[must_use]
pub fn analyse(
    start_beat: f64,
    end_beat: f64,
    takes: &[AnalysedTake],
    settings: &Settings,
    cancel: Option<&AtomicBool>,
) -> Option<SmartComp> {
    let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    let length = end_beat - start_beat;
    if takes.is_empty() || length <= 0.0 {
        return Some(SmartComp::default());
    }
    let bpm = settings.bpm.max(1.0);
    let seconds_per_beat = 60.0 / bpm;
    let frames_per_beat = seconds_per_beat / FRAME_SECONDS;
    let count = takes.len();
    let grid = if settings.grid_beats > 0.0 {
        settings.grid_beats
    } else {
        0.25
    };

    // Envelopes, high bands and activity over the folder.
    let frames = (length * frames_per_beat).ceil() as usize + 1;
    let mut activity = vec![0.0f32; frames];
    let mut envelopes = Vec::with_capacity(count);
    let mut high_bands = Vec::with_capacity(count);
    for take in takes {
        if cancelled() {
            return None;
        }
        let envelope = rms_frames(&take.samples, take.rate);
        // High band (first difference): broadband noise shows over a voice here.
        let mut diff = vec![0.0f32; take.samples.len()];
        for (d, pair) in diff.iter_mut().skip(1).zip(take.samples.windows(2)) {
            *d = pair[1] - pair[0];
        }
        high_bands.push(rms_frames(&diff, take.rate));
        for (a, &e) in activity.iter_mut().zip(&envelope) {
            *a = a.max(e);
        }
        envelopes.push(envelope);
    }
    let activity_peak = activity.iter().copied().fold(0.0f32, f32::max);
    let units = units_from_activity(
        &activity,
        start_beat,
        frames_per_beat,
        end_beat,
        settings.beats_per_bar,
    );

    let mut scratch = Vec::new();
    let mut unit_scores: Vec<Phrase> = Vec::with_capacity(units.len());
    let mut cues: Vec<Vec<Cues>> = Vec::with_capacity(units.len());
    for unit in &units {
        if cancelled() {
            return None;
        }
        let (a, b) = (unit.start_beat, unit.end_beat);
        let fa = ((a - start_beat) * frames_per_beat).max(0.0) as usize;
        let fb = ((b - start_beat) * frames_per_beat).max(0.0) as usize;
        let mut scores = Vec::with_capacity(count);
        let mut unit_cues = vec![Cues::default(); count];
        for (i, take) in takes.iter().enumerate() {
            let mut score = TakeScore::new(take.id);
            let env = &envelopes[i];
            let unit_env = slice(env, fa, fb);
            let level = percentile(unit_env.to_vec(), 0.95);
            score.material = !unit_env.is_empty() && level > (activity_peak * 0.0316).max(1.0e-4);
            if score.material {
                let c = &mut unit_cues[i];
                // Noise: floor against level, then clipping.
                let floor = percentile(unit_env.to_vec(), 0.10).max(1.0e-6);
                let snr = 20.0 * f64::from(level / floor).log10();
                score.noise = ((snr - 12.0) / 36.0).clamp(0.0, 1.0) as f32;
                let rate = take.rate;
                let sa = ((a - start_beat) * seconds_per_beat * rate).max(0.0) as usize;
                let sb = (((b - start_beat) * seconds_per_beat * rate).max(0.0) as usize)
                    .min(take.samples.len());
                let clipped = slice(&take.samples, sa, sb)
                    .iter()
                    .filter(|v| v.abs() >= 0.999)
                    .count();
                score.noise *= (1.0 - clipped as f64 / 200.0).max(0.3) as f32;
                c.high_floor = percentile(slice(&high_bands[i], fa, fb).to_vec(), 0.10).max(1.0e-7);

                // Timing: onsets (a rise to twice the recent level) against the grid.
                let mut error = 0.0f64;
                let mut onsets = 0u32;
                let mut last = 0usize;
                for k in fa..fb.min(env.len()) {
                    let back = |d: usize| if k >= d { env[k - d] } else { 0.0 };
                    let recent = (back(1) + back(2) + back(3)) / 3.0;
                    if env[k] > level * 0.2
                        && env[k] > recent * 2.0
                        && (onsets == 0 || k - last >= 8)
                    {
                        let beat = start_beat + k as f64 / frames_per_beat;
                        error += grid_distance(beat, grid) * seconds_per_beat * 1000.0;
                        if onsets == 0 {
                            c.first_onset_ms = Some((k - fa) as f64 * FRAME_SECONDS * 1000.0);
                        }
                        onsets += 1;
                        last = k;
                    }
                }
                if onsets > 0 {
                    score.timing =
                        (1.0 - (error / f64::from(onsets)) / 50.0).clamp(0.0, 1.0) as f32;
                }

                // Pitch: voiced frames only, scored once every take is known.
                let n = ((0.064 * rate) as usize).min(1024);
                let hop = ((PITCH_HOP_SECONDS * rate).round() as usize).max(1);
                let (mut voiced, mut active) = (0u32, 0u32);
                let mut k = sa;
                while n > 0 && k + n < sb {
                    let frame = &take.samples[k..k + n];
                    let e = (frame
                        .iter()
                        .map(|&v| f64::from(v) * f64::from(v))
                        .sum::<f64>()
                        / n as f64)
                        .sqrt();
                    if e >= f64::from(level) * 0.25 {
                        active += 1;
                        let f0 = yin(frame, rate, &mut scratch);
                        if f0 > 0.0 {
                            voiced += 1;
                            let midi = 69.0 + 12.0 * (f64::from(f0) / 440.0).log2();
                            c.cents
                                .push((((midi - midi.round()) * 100.0) as f32, e as f32));
                            c.track.push(((k / hop) as i64, midi as f32));
                        }
                    }
                    k += hop;
                }
                c.pitched = active > 0 && voiced * 4 >= active;
            }
            scores.push(score);
        }
        unit_scores.push(Phrase {
            start_beat: a,
            end_beat: b,
            best: 0,
            scores,
        });
        cues.push(unit_cues);
    }

    let tuning = common_tuning(&cues, count);
    let max_lag = (0.200 / FRAME_SECONDS).round() as i64;
    let hop_ms = PITCH_HOP_SECONDS * 1000.0;
    for (phrase, unit_cues) in unit_scores.iter_mut().zip(&cues) {
        if cancelled() {
            return None;
        }
        let carriers: Vec<usize> = (0..count).filter(|&i| phrase.scores[i].material).collect();
        let consensus = carriers.len() >= 3;
        let mut lags = vec![0i64; count];
        let mut median_floor = 0.0f32;
        if consensus {
            // Delay of each take: its envelope against the median envelope.
            let fa = ((phrase.start_beat - start_beat) * frames_per_beat).max(0.0) as usize;
            let mut fb = ((phrase.end_beat - start_beat) * frames_per_beat).max(0.0) as usize;
            for &i in &carriers {
                fb = fb.min(envelopes[i].len());
            }
            if fb > fa {
                let reference: Vec<f32> = (fa..fb)
                    .map(|k| median(carriers.iter().map(|&c| envelopes[c][k]).collect()))
                    .collect();
                let n = (fb - fa) as i64;
                for &i in &carriers {
                    let e = &envelopes[i][fa..fb];
                    let mut best = -1.0f64;
                    for lag in -max_lag..=max_lag {
                        let sum: f64 = (lag.max(0)..n.min(n + lag))
                            .map(|k| {
                                f64::from(e[k as usize]) * f64::from(reference[(k - lag) as usize])
                            })
                            .sum();
                        if sum > best {
                            best = sum;
                            lags[i] = lag;
                        }
                    }
                }
            }
            median_floor =
                median(carriers.iter().map(|&i| unit_cues[i].high_floor).collect()).max(1.0e-7);
        }
        // Entries: a take that comes in late (or early) against the others.
        let mut entries: Vec<f64> = carriers
            .iter()
            .filter_map(|&i| unit_cues[i].first_onset_ms)
            .collect();
        let median_entry = (entries.len() >= 3).then(|| {
            let mid = entries.len() / 2;
            *entries.select_nth_unstable_by(mid, f64::total_cmp).1
        });
        // When the takes' median entry sits near a grid line the phrase is meant to start
        // there: a take on that line is in time even if most takes came in a little late.
        let anchor_ms = median_entry.and_then(|entry| {
            let entry_beat = phrase.start_beat + entry / 1000.0 / seconds_per_beat;
            let off_ms = grid_distance(entry_beat, grid) * seconds_per_beat * 1000.0;
            (off_ms <= 40.0).then(|| {
                let sign = if entry_beat % grid < 0.5 * grid {
                    1.0
                } else {
                    -1.0
                };
                entry - off_ms * sign
            })
        });
        // Pitch tracks lined up by each take's delay, for the consensus.
        let aligned: Vec<Vec<(i64, f32)>> = (0..count)
            .map(|i| {
                if !consensus || !phrase.scores[i].material {
                    return Vec::new();
                }
                let shift = (lags[i] as f64 * FRAME_SECONDS * 1000.0 / hop_ms).round() as i64;
                unit_cues[i]
                    .track
                    .iter()
                    .map(|&(index, midi)| (index - shift, midi))
                    .collect()
            })
            .collect();
        let pitch_at = |take: usize, index: i64| -> Option<f32> {
            let v = &aligned[take];
            v.binary_search_by_key(&index, |p| p.0)
                .ok()
                .map(|at| v[at].1)
        };
        for i in 0..count {
            if !phrase.scores[i].material {
                continue;
            }
            let c = &unit_cues[i];
            let score = &mut phrase.scores[i];
            let mut pitch_scored = false;
            if consensus {
                // Median distance from the takes' median pitch at the same moment.
                let mut deviations = Vec::new();
                for &(index, midi) in &aligned[i] {
                    let column: Vec<f32> = carriers
                        .iter()
                        .filter_map(|&j| pitch_at(j, index))
                        .collect();
                    if column.len() < 3 {
                        continue;
                    }
                    let d = fold_cents((f64::from(midi) - f64::from(median(column))) * 100.0);
                    deviations.push(d.abs().min(100.0) as f32);
                }
                if c.pitched && !deviations.is_empty() {
                    score.pitch =
                        (1.0 - f64::from(median(deviations)) / 50.0).clamp(0.0, 1.0) as f32;
                    pitch_scored = true;
                }
                let mut off_ms = (lags[i] as f64 * FRAME_SECONDS * 1000.0).abs();
                if let (Some(anchor), Some(first)) = (anchor_ms, c.first_onset_ms) {
                    off_ms = off_ms.min((first - anchor).abs());
                }
                score.timing =
                    0.2 * score.timing + 0.8 * (1.0 - off_ms / 80.0).clamp(0.0, 1.0) as f32;
                let above = (20.0 * f64::from(c.high_floor / median_floor).log10()).max(0.0);
                score.noise =
                    0.25 * score.noise + 0.75 * (1.0 - above / 12.0).clamp(0.0, 1.0) as f32;
            } else if let (Some(entry), Some(first)) = (median_entry, c.first_onset_ms) {
                score.timing = 0.5 * score.timing
                    + 0.5 * (1.0 - (first - entry).abs() / 80.0).clamp(0.0, 1.0) as f32;
            }
            if !pitch_scored {
                let (mut sum, mut weight) = (0.0f64, 0.0f64);
                for &(cents, w) in &c.cents {
                    let d = (f64::from(cents) - tuning + 150.0).rem_euclid(100.0) - 50.0;
                    sum += d.abs() * f64::from(w);
                    weight += f64::from(w);
                }
                score.pitch = if c.pitched && weight > 0.0 {
                    (1.0 - (sum / weight) / 50.0).clamp(0.0, 1.0) as f32
                } else {
                    0.5
                };
            }
            let pitch_weight = if c.pitched { 0.4 } else { 0.1 };
            score.total = (pitch_weight * score.pitch + 0.3 * score.timing + 0.3 * score.noise)
                / (pitch_weight + 0.6);
        }
    }

    let picks = choose(&unit_scores, &units, count);
    Some(assemble(unit_scores, &units, &picks, takes))
}

/// Audio cues that need every take before they can be scored.
#[derive(Debug, Clone, Default)]
struct Cues {
    /// Offset from equal temperament (cents) and level, per voiced pitch frame.
    cents: Vec<(f32, f32)>,
    /// Pitch hop index and MIDI pitch, per voiced frame (ascending index).
    track: Vec<(i64, f32)>,
    first_onset_ms: Option<f64>,
    high_floor: f32,
    pitched: bool,
}

/// A comp unit; `after_gap`: a take change before it costs nothing.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Unit {
    start_beat: f64,
    end_beat: f64,
    after_gap: bool,
}

/// `v[from..to]`, clipped to `v` (empty when `from` is past its end).
fn slice(v: &[f32], from: usize, to: usize) -> &[f32] {
    let to = to.min(v.len());
    if from >= to { &[] } else { &v[from..to] }
}

/// RMS per [`FRAME_SECONDS`] frame.
fn rms_frames(x: &[f32], rate: f64) -> Vec<f32> {
    let hop = ((FRAME_SECONDS * rate).round() as usize).max(1);
    x.chunks(hop)
        .map(|c| {
            (c.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>() / c.len() as f64).sqrt()
                as f32
        })
        .collect()
}

/// YIN fundamental (Hz) of one frame (threshold 0.15, 70 Hz..1 kHz), 0 when unvoiced.
fn yin(x: &[f32], rate: f64, d: &mut Vec<f32>) -> f32 {
    let n = x.len();
    let min_lag = ((rate / 1000.0) as usize).max(2);
    let max_lag = (n / 2).min((rate / 70.0) as usize);
    if max_lag <= min_lag + 2 {
        return 0.0;
    }
    d.clear();
    d.resize(max_lag + 1, 0.0);
    for tau in 1..=max_lag {
        let s: f64 = (0..n - max_lag)
            .map(|i| {
                let v = f64::from(x[i]) - f64::from(x[i + tau]);
                v * v
            })
            .sum();
        d[tau] = s as f32;
    }
    let mut running = 0.0f64;
    d[0] = 1.0;
    for (tau, value) in d.iter_mut().enumerate().take(max_lag + 1).skip(1) {
        running += f64::from(*value);
        *value = if running > 0.0 {
            (f64::from(*value) * tau as f64 / running) as f32
        } else {
            1.0
        };
    }
    let mut tau = min_lag;
    while tau < max_lag {
        if d[tau] < 0.15 {
            while tau + 1 < max_lag && d[tau + 1] < d[tau] {
                tau += 1;
            }
            let (a, b, c) = (d[tau - 1], d[tau], d[tau + 1]);
            let denom = a - 2.0 * b + c;
            let refined = tau as f64
                + if denom.abs() > 1.0e-9 {
                    0.5 * f64::from(a - c) / f64::from(denom)
                } else {
                    0.0
                };
            return if refined > 0.0 {
                (rate / refined) as f32
            } else {
                0.0
            };
        }
        tau += 1;
    }
    0.0
}

/// The `p` quantile (nearest rank below), 0 for none.
fn percentile(mut v: Vec<f32>, p: f64) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    let last = v.len() - 1;
    let k = ((p * last as f64).clamp(0.0, last as f64)) as usize;
    *v.select_nth_unstable_by(k, f32::total_cmp).1
}

fn median(v: Vec<f32>) -> f32 {
    percentile(v, 0.5)
}

/// Distance of `beat` from the nearest line of `grid`, beats.
fn grid_distance(beat: f64, grid: f64) -> f64 {
    let r = beat % grid;
    r.abs().min((grid - r.abs()).abs())
}

/// A pitch difference (cents) folded into ±600, so an octave slip of the tracker is not read
/// as a wrong note.
fn fold_cents(d: f64) -> f64 {
    (d + 600.0).rem_euclid(1200.0) - 600.0
}

/// Comp units from the takes' combined activity (see the [module docs](self)).
fn units_from_activity(
    activity: &[f32],
    start: f64,
    frames_per_beat: f64,
    end: f64,
    beats_per_bar: u32,
) -> Vec<Unit> {
    let peak = activity.iter().copied().fold(0.0f32, f32::max);
    let threshold = (peak * 0.01).max(1.0e-4); // -40 dB
    let min_gap = (0.150 / FRAME_SECONDS).ceil() as usize;
    let mut cuts = Vec::new();
    let mut run = 0usize;
    for i in 0..=activity.len() {
        let quiet = activity.get(i).is_some_and(|&a| a < threshold);
        if quiet {
            run += 1;
            continue;
        }
        if run >= min_gap && i > run && i < activity.len() {
            cuts.push(start + (i as f64 - run as f64 * 0.5) / frames_per_beat);
        }
        run = 0;
    }
    let mut phrases = Vec::new();
    let mut from = start;
    for cut in cuts {
        if cut - from >= 1.0 && end - cut >= 1.0 {
            phrases.push((from, cut));
            from = cut;
        }
    }
    phrases.push((from, end));
    let bar = f64::from(beats_per_bar.max(1));
    let mut out = Vec::new();
    for (mut a, b) in phrases {
        let mut after_gap = true;
        let mut cut = ((a / bar).floor() + 1.0) * bar;
        while cut < b - 1.0e-6 {
            if cut - a >= 1.0 && b - cut >= 1.0 {
                out.push(Unit {
                    start_beat: a,
                    end_beat: cut,
                    after_gap,
                });
                a = cut;
                after_gap = false;
            }
            cut += bar;
        }
        out.push(Unit {
            start_beat: a,
            end_beat: b,
            after_gap,
        });
    }
    out
}

/// The takes' common tuning (cents from A440): the most frequent offset from equal
/// temperament over every take (a ±10 cent circular window), weighted by level. Under three
/// pitched takes there is no majority: 0.
fn common_tuning(cues: &[Vec<Cues>], count: usize) -> f64 {
    let mut histogram = [0.0f64; 100];
    let mut pitched = vec![false; count];
    for unit in cues {
        for (i, c) in unit.iter().enumerate() {
            pitched[i] |= c.pitched;
            for &(cents, w) in &c.cents {
                let bin = (f64::from(cents) + 50.0).floor().clamp(0.0, 99.0) as usize;
                histogram[bin] += f64::from(w);
            }
        }
    }
    if pitched.iter().filter(|&&p| p).count() < 3 {
        return 0.0;
    }
    let (mut best, mut tuning) = (0.0f64, 0.0f64);
    for b in 0..100usize {
        let sum: f64 = (0..=20usize).map(|d| histogram[(b + 90 + d) % 100]).sum();
        if sum > best {
            best = sum;
            tuning = b as f64 - 50.0 + 0.5;
        }
    }
    tuning
}

/// The take per unit, chosen together (Viterbi over score × length, a take change inside a
/// phrase costs [`SWITCH_COST`]); ties go to the newest take.
fn choose(units: &[Phrase], shape: &[Unit], count: usize) -> Vec<usize> {
    let n = units.len();
    let gain = |u: usize, t: usize| {
        let s = &units[u].scores[t];
        if s.material {
            f64::from(s.total) * (units[u].end_beat - units[u].start_beat)
        } else {
            0.0
        }
    };
    let mut value = vec![vec![-1.0e18f64; count]; n];
    let mut from = vec![vec![0usize; count]; n];
    for u in 0..n {
        for t in 0..count {
            if u == 0 {
                value[u][t] = gain(u, t);
                continue;
            }
            let cost = if shape[u].after_gap { 0.0 } else { SWITCH_COST };
            for q in 0..count {
                let v = value[u - 1][q] - if q == t { 0.0 } else { cost };
                if v >= value[u][t] - 1.0e-9 {
                    value[u][t] = v;
                    from[u][t] = q;
                }
            }
            value[u][t] += gain(u, t);
        }
    }
    let mut pick = vec![count.saturating_sub(1); n];
    if n > 0 {
        let mut t = 0;
        for q in 0..count {
            if value[n - 1][q] >= value[n - 1][t] - 1.0e-9 {
                t = q;
            }
        }
        for u in (0..n).rev() {
            pick[u] = t;
            t = from[u][t];
        }
    }
    pick
}

/// The result from the chosen takes: a unit nobody sings in plays the newest take, neighbours
/// on one take inside a phrase merge (length-weighted scores), and every take's mean rating.
fn assemble(
    units: Vec<Phrase>,
    shape: &[Unit],
    picks: &[usize],
    takes: &[AnalysedTake],
) -> SmartComp {
    let newest = takes.last().map_or(0, |t| t.id);
    let mut result = SmartComp::default();
    for ((mut unit, shape), &pick) in units.into_iter().zip(shape).zip(picks) {
        let any = unit.scores.iter().any(|s| s.material);
        unit.best = if any { takes[pick].id } else { newest };
        let unit_score = if any && unit.scores[pick].material {
            unit.scores[pick].total
        } else {
            -1.0
        };
        if let (Some(merged), Some(segment)) = (result.phrases.last_mut(), result.comp.last_mut())
            && merged.best == unit.best
            && !shape.after_gap
        {
            let wa = merged.end_beat - merged.start_beat;
            let wb = unit.end_beat - unit.start_beat;
            let w = wa + wb;
            let mix = |l: f32, r: f32| ((f64::from(l) * wa + f64::from(r) * wb) / w) as f32;
            for (m, x) in merged.scores.iter_mut().zip(&unit.scores) {
                if !x.material {
                    continue;
                }
                if !m.material {
                    *m = *x;
                    continue;
                }
                m.pitch = mix(m.pitch, x.pitch);
                m.timing = mix(m.timing, x.timing);
                m.noise = mix(m.noise, x.noise);
                m.total = mix(m.total, x.total);
            }
            merged.end_beat = unit.end_beat;
            segment.end_beat = unit.end_beat;
            if unit_score >= 0.0 && segment.score >= 0.0 {
                segment.score = mix(segment.score, unit_score);
            }
            continue;
        }
        result.comp.push(Segment {
            start_beat: unit.start_beat,
            end_beat: unit.end_beat,
            take: unit.best,
            score: unit_score,
        });
        result.phrases.push(unit);
    }
    for take in takes {
        let rated: Vec<f32> = result
            .phrases
            .iter()
            .flat_map(|p| p.scores.iter())
            .filter(|s| s.take == take.id && s.material)
            .map(|s| s.total)
            .collect();
        let mean = if rated.is_empty() {
            0.0
        } else {
            rated.iter().sum::<f32>() / rated.len() as f32
        };
        result.take_totals.push((take.id, mean));
    }
    result
}

#[cfg(test)]
mod tests;
