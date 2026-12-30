//! Tempo, beat grid and bar start of a recording, read together from its onset curves and its
//! chroma.
//!
//! 1. **Tempo**: how alike the onset curves are to themselves 1, 2, 4 and 8 beats later, and how
//!    strongly they pulse 0.5, 1, 2 and 4 times per beat, for every tempo from 55 to 215 BPM, with
//!    a weak preference for tempos near 100. That leaves half and double tempos open. All three
//!    are read, and what happens in their bars decides (`Slots::octave`), or a tempo hint does.
//!    A sound that is played over and over holds at least a bar, so its beat is no slower.
//!    A song in 12/8 has three eighths to the beat, and its hits make beats of two eighths as
//!    well: a beat that is one and a half times as long is taken when the music pulses with it
//!    (`Curves::beat_of_three`).
//! 2. **Beat length**: from the longest repeats that agree, then from the phase of every beat of
//!    the recording. A loop is a whole number of bars long, and that says it better than its hits.
//! 3. **Grid**: even where the music keeps an even beat, else along the slow path its phase takes.
//!    No beat is moved onto a single hit, so a passing hit does not bend the grid, and a path that
//!    chance could draw as well is none.
//! 4. **Bar start**: the hits gather at one to four places in the beat, and each place has four
//!    beats that could be the first of the bar. The hits and chord changes on the sixteenths of
//!    the bar go through a table fitted on 3,000 pieces ([`super::bar_table`]), which gives every
//!    choice its chance.
//!
//! Bars have four beats here. A waltz is read with its own beat, and [`Meter::threes`] says that it
//! counts in three.
//!
//! Speech and noise get beats as well. [`Meter::clear`] says whether they mean anything.

use core::f64::consts::{PI, TAU};
use core::ops::Range;

use realfft::num_complex::Complex;

use super::analysis::{smoothed, tempo_fold_factor, window_max};
use super::bar_table::{CHANNELS, PATTERNS, SLOTS};
use super::grid::Steady;
use super::pitch::Chroma;
use crate::spectral::{Complex32, RealFft};

/// The slowest tempo that is tried, BPM.
const SLOWEST: f64 = 55.0;
/// Tempos that are tried, each 1 % above the one before (up to 215 BPM).
const TEMPOS: usize = 138;
/// Repeats that speak for a beat, in beats.
const REPEATS: [f64; 4] = [1.0, 2.0, 4.0, 8.0];
/// Pulses per beat that speak for it.
const PULSES: [f64; 4] = [0.5, 1.0, 2.0, 4.0];
/// Weight of the pulses against the repeats.
const PULSE_WEIGHT: f64 = 4.0;
/// Tempos near this one are preferred, BPM.
const USUAL: f64 = 100.0;
/// How much, per squared octave.
const USUAL_WEIGHT: f64 = 1.0;
/// Softening of the onset curves, seconds (sigma).
pub(super) const SOFT: f64 = 0.012;
/// Length of the pulse spectrum's windows, seconds.
const PULSE_WINDOW: f64 = 12.0;
/// Repeats with fewer frames than this to compare count less.
const FULL_OVERLAP: f64 = 200.0;
/// How far the first reading of the beat length may be off.
const LENGTH_REACH: f64 = 0.012;

/// Beats that fall into three are tried between these tempos, BPM.
const SLOWEST_OF_THREE: f64 = 48.0;
const FASTEST_OF_THREE: f64 = 140.0;
/// How much more the music has to pulse with such a beat and with every second one of them than with
/// beats of two thirds of the length, all bands and both paces together ...
const THREE_LEAD: f64 = 0.3;
/// ... how much more all bands together have to pulse with the beat itself: this tells 2 x 3 eighths
/// from 3 x 2 ...
const THREE_BEAT: f64 = 0.02;
/// ... and how much less alike the music may be to itself after such a beat than after a shorter one.
const THREE_ALIKE: f64 = -0.2;
/// The low band may pulse this much less with every second beat than with every beat. Bars of a
/// waltz with one bass note each would pass for beats: they pulse with every beat alone.
const THREE_BASS: f64 = -0.05;
/// What the strongest pulse near a tempo is looked for at.
const NEAR: [f64; 5] = [0.99, 0.995, 1.0, 1.005, 1.01];

/// A recording whose length is this near a whole number of bars may be a loop ...
const LOOP_LENGTH: f64 = 0.015;
/// ... and is one when its beats agree at the tempo of that length as well as at their own, up to
/// this loss (see [`alike`]).
const LOOP_LOSS: f64 = 3.0;
/// A loop starts on a beat: what speaks for one there, a natural logarithm ...
const LOOP_START: f64 = 1.5;
/// ... and how far the hits of that beat may lie before the start, beats, and behind it, seconds.
const BEFORE_START: f64 = 0.06;
const BEHIND_START: f64 = 0.12;

/// Beats that agree this well (see [`alike`]) are beats ...
pub(super) const CLEAR: f64 = 9.0;
/// ... and so are those of a recording this near a whole number of bars, bars.
const CLEAR_LENGTH: f64 = 0.03;

/// Multiples of the beat frequency that carry its phase.
pub(super) const HARMONICS: usize = 4;
/// Places in a beat.
const PLACES: usize = 96;
/// Fewer beats than this are not read.
const FEWEST_BEATS: usize = 3;
/// The first beat may lie this long before the start. What lies as near before the end is the first
/// beat of a loop's next playing. Seconds.
pub(super) const EARLY: f64 = 0.02;
/// Beats per window of the phase path, and beats from one window to the next.
const PATH_WINDOW: usize = 8;
const PATH_HOP: usize = 2;
/// Beats that the first and the last window hang over the ends of the recording.
const PATH_OVERHANG: usize = 2;
/// Beyond them the path goes on with its slope over this many windows.
const PATH_SLOPE: usize = 4;
/// Largest step of the path from window to window in places, and what a step costs per squared
/// place.
const PATH_STEP: usize = 12;
const PATH_COST: f64 = 0.001;
/// Music whose phase stays this near an even grid 90 % of the time is even, seconds.
const EVEN: f64 = 0.009;
/// What a path has to gather of the pulse that an even grid leaves out, times the number of beats,
/// before it counts as a drift: a line that is sung or played loosely strays without one.
const DRIFT: f64 = 7.0;
/// Orders of the bars in none of which a drift is as sure as in their own.
const ORDERS: usize = 40;

/// A place in the beat needs this share of the strongest place's hits ...
const LEAST_PLACE: f64 = 0.25;
/// ... and this distance to a stronger one, beats.
const PLACE_GAP: f64 = 0.17;
/// Places that are tried.
const MOST_PLACES: usize = 4;
/// Where the off-beat of a beat may sit.
const OFF_BEAT: core::ops::RangeInclusive<f64> = 0.44..=0.70;

/// Half and double beats are tried within these tempos, BPM.
const OCTAVES: core::ops::RangeInclusive<f64> = 55.0..=216.0;
/// Head start of the first reading before its half and its double (see `Slots::octave`).
const FIRST_READING: f64 = 1.2;
/// A loop holds at least a bar, three beats of a waltz: a tempo that leaves it fewer beats than
/// this is too slow.
const SHORTEST_LOOP: f64 = 2.5;

type Turn = Complex<f64>;

/// The onsets of a recording.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Hits<'a> {
    /// Frames per second of the four curves.
    pub fps: f64,
    /// All bands together, weighted for the beat (kick and snare over hats).
    pub pulse: &'a [f32],
    /// Onset strength below 150 Hz.
    pub low: &'a [f32],
    /// Onset strength from 150 Hz to 3 kHz.
    pub mid: &'a [f32],
    /// Onset strength above 3 kHz.
    pub high: &'a [f32],
    /// Attack starts, seconds, ascending.
    pub onsets: &'a [f64],
    /// How clearly each of them stands out.
    pub clarity: &'a [f32],
}

/// The chroma of a recording, frame by frame.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Harmony<'a> {
    /// Time of every frame, seconds, ascending.
    pub times: &'a [f64],
    /// Chroma of every frame.
    pub frames: &'a [Chroma],
    /// Chroma of the bass of every frame.
    pub bass: &'a [Chroma],
}

/// The beat of a recording.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Meter {
    /// Beat times inside the recording, seconds; a first one up to 20 ms before the start counts.
    pub beats: Vec<f64>,
    /// Seconds per beat.
    pub period: f64,
    /// All beats are equally long.
    pub even: bool,
    /// Natural logarithm of the chance that a bar starts on `beats[i]` with `i % 4` = 0, 1, 2, 3.
    pub scores: [f64; 4],
    /// Chance that the beats sit on the music's beats and not beside them.
    pub place: f64,
    /// The recording is a loop: a whole number of bars long.
    pub whole: bool,
    /// How many beats agree on their place ([`alike`]): about 1 by chance, all of them when every
    /// beat is hit alike.
    pub agree: f64,
    /// How alike the hits in the two halves of its bar are: 1 when they are the same, near 0 when
    /// they have nothing in common. The bar may then be two bars with beats twice as fast.
    pub halves: f64,
    /// How much more alike the music is to itself three or six beats later than four or eight, all
    /// bands together (-3..=3): clearly above 0 for music that counts in three, below 0 for music
    /// that counts in four, near 0 when all its beats are alike. `None` when that cannot be told:
    /// the music is too short, or one bar that comes over and over.
    pub threes: Option<f64>,
    /// The hits keep a beat, or the length does. The beats of speech, noise and free notes, which
    /// have none, are a guess.
    pub clear: bool,
}

/// Reads tempo, beats and bar start of a recording of `seconds`, which holds a clip `playings`
/// times in a row. `hint` > 0 is a tempo whose octave the beat should have. `None` for less than
/// three beats of music.
pub(crate) fn read(
    hits: &Hits<'_>,
    harmony: &Harmony<'_>,
    seconds: f64,
    playings: usize,
    hint: f64,
) -> Option<Meter> {
    Some(from_curves(hits, harmony, seconds, playings, hint)?.on_the_hits(hits, seconds))
}

/// [`read`] from the curves alone. They rise a few milliseconds beside the attacks, so the beats
/// lie as much beside the hits.
fn from_curves(
    hits: &Hits<'_>,
    harmony: &Harmony<'_>,
    seconds: f64,
    playings: usize,
    hint: f64,
) -> Option<Meter> {
    let curves = Curves::new(hits)?;
    let period = curves.beat_length(hint)?;
    let pulse = above_mean(&curves.soft[0]);
    let chords = Chords::new(harmony);
    let at = |period: f64| at_length(hits, &pulse, &chords, seconds, period);
    // Frames of one playing of a clip that is played over and over.
    let playing = (playings > 1).then(|| seconds * hits.fps / playings as f64);
    let too_slow = |period: f64| playing.is_some_and(|frames| frames < SHORTEST_LOOP * period);
    let mut best = at(period)?;
    if hint <= 0.0 {
        // Half and double beats repeat just as well: what happens in their bars tells them apart.
        best.octave += FIRST_READING;
        for m in [0.5, 2.0] {
            if OCTAVES.contains(&(60.0 * hits.fps / (period * m)))
                && !too_slow(period * m)
                && let Some(other) = at(period * m)
                && (other.octave > best.octave || too_slow(period))
            {
                best = other;
            }
        }
    }
    // Three eighths to the beat: the reading took two of them for one.
    if let Some(mut slow) = curves.beat_of_three(best.meter.period * hits.fps) {
        if hint > 0.0 {
            slow /= tempo_fold_factor(60.0 * hits.fps / slow, hint);
        }
        if !too_slow(slow)
            && let Some(other) = at(slow)
        {
            best = other;
        }
    }
    let mut meter = best.meter;
    meter.threes = curves.threes(meter.period * hits.fps, playing);
    Some(meter)
}

/// The music read with one beat length.
struct Reading {
    meter: Meter,
    /// How much speaks for this beat length against its half and its double.
    octave: f64,
}

/// Reads grid and bar start with about `period` frames per beat. `None` for less than three beats.
fn at_length(
    hits: &Hits<'_>,
    pulse: &[f64],
    chords: &Chords<'_>,
    seconds: f64,
    period: f64,
) -> Option<Reading> {
    let grid = Grid::read(pulse, hits.fps, period, seconds)?;
    let line = grid.line(seconds);
    let period = grid.period;
    let folded = fold(pulse, hits.fps, &line);
    let mut places = places(&folded);
    // A loop starts on a beat, also when its strongest hits lie between the beats.
    let is_loop = grid.whole && grid.even;
    let behind = BEFORE_START.max(BEHIND_START / period);
    let at_start = |place: &Place| {
        is_loop && (-BEFORE_START..=behind).contains(&((place.at + 0.5).rem_euclid(1.0) - 0.5))
    };
    if is_loop && !places.iter().any(at_start) {
        places.truncate(MOST_PLACES - 1);
        places.push(first_place(&folded));
    }

    // The bar cue of a cut loop: it is a whole number of bars long and starts with one.
    let bar = 4.0 * period;
    let bars = (seconds / bar).round_ties_even();
    let whole = bars >= 1.0 && (seconds - bars * bar).abs() < 0.025;

    let mut choices = Vec::with_capacity(places.len());
    for place in &places {
        let mut beats: Vec<f64> = line
            .windows(2)
            .map(|b| b[0] + (b[1] - b[0]) * place.at)
            .skip_while(|&t| t < -EARLY)
            .collect();
        beats.push(beats.last()? + period);
        let swing = swing_after(place, &places);
        let slots = Slots::new(hits, chords, &beats, period, swing, seconds);
        beats.retain(|&t| t < seconds - EARLY);
        let on_start = core::array::from_fn(|first| {
            whole
                && beats
                    .get(first)
                    .is_some_and(|t| (t - (t / bar).round_ties_even() * bar).abs() < 0.05)
        });
        let mut scores = slots.scores(place, &places, on_start);
        if at_start(place) {
            scores = scores.map(|s| s + LOOP_START);
        }
        choices.push((log_sum(&scores), beats, scores, slots));
    }
    let of_places: Vec<f64> = choices.iter().map(|c| c.0).collect();
    let (of_place, beats, scores, slots) =
        choices.into_iter().max_by(|a, b| a.0.total_cmp(&b.0))?;
    Some(Reading {
        meter: Meter {
            beats,
            period,
            even: grid.even,
            scores: scores.map(|s| s - of_place),
            place: (of_place - log_sum(&of_places)).exp(),
            whole: grid.whole,
            agree: grid.agree,
            halves: slots.halves(),
            threes: None,
            clear: grid.clear,
        },
        octave: slots.octave(largest(&scores), 60.0 / period),
    })
}

/// What of `curve` lies above its mean.
pub(super) fn above_mean(curve: &[f32]) -> Vec<f64> {
    let mean = mean(curve.iter().map(|&v| f64::from(v)));
    curve
        .iter()
        .map(|&v| (f64::from(v) - mean).max(0.0))
        .collect()
}

/// Mean of `values` (0 when there are none).
fn mean(values: impl Iterator<Item = f64>) -> f64 {
    let (sum, count) = values.fold((0.0, 0u32), |(s, n), v| (s + v, n + 1));
    sum / f64::from(count.max(1))
}

/// `ln(sum(exp(values)))`.
fn log_sum(values: &[f64]) -> f64 {
    let top = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    top + values.iter().map(|v| (v - top).exp()).sum::<f64>().ln()
}

/// Index of the first largest value (0 when there are none).
pub(super) fn largest(values: &[f64]) -> usize {
    let mut best = 0;
    for (i, &v) in values.iter().enumerate() {
        if v > values[best] {
            best = i;
        }
    }
    best
}

/// Where the peak through three neighbouring values lies, from the middle one (-0.5..=0.5).
fn peak_offset(before: f64, top: f64, after: f64) -> f64 {
    let bend = before - 2.0 * top + after;
    if bend < -1.0e-12 {
        (0.5 * (before - after) / bend).clamp(-0.5, 0.5)
    } else {
        0.0
    }
}

/// `y` at `x` on the line through (`xs`, `ys`), level beyond its ends.
fn interpolate(x: f64, xs: &[f64], ys: &[f64]) -> f64 {
    let i = xs.partition_point(|&v| v <= x);
    if i == 0 {
        ys[0]
    } else if i == xs.len() {
        ys[i - 1]
    } else {
        ys[i - 1] + (ys[i] - ys[i - 1]) * (x - xs[i - 1]) / (xs[i] - xs[i - 1])
    }
}

// ------------------------------------------------------------------------------- tempo

/// Tempo number `i`, BPM.
fn tempo(i: usize) -> f64 {
    SLOWEST * 1.01f64.powi(i as i32)
}

/// The softened onset curves of a recording: all bands together, low and mid.
struct Curves {
    fps: f64,
    soft: [Vec<f32>; 3],
    /// How alike each of them is to itself 0, 1, 2 ... frames later.
    alike: [Vec<f64>; 3],
}

impl Curves {
    fn new(hits: &Hits<'_>) -> Option<Self> {
        let soft = [hits.pulse, hits.low, hits.mid].map(|c| smoothed(c, SOFT * hits.fps));
        let longest = (8.0 * 60.0 / SLOWEST_OF_THREE * 1.02 * hits.fps).ceil() as usize + 2;
        let alike = [
            likeness(&soft[0], longest)?,
            likeness(&soft[1], longest)?,
            likeness(&soft[2], longest)?,
        ];
        Some(Self {
            fps: hits.fps,
            soft,
            alike,
        })
    }

    /// How alike curve `band` is to itself `lag` frames later, give or take 1 %; 0 when the
    /// recording is shorter.
    fn after(&self, band: usize, lag: f64) -> f64 {
        let alike = &self.alike[band];
        let from = (lag * 0.99).floor() as usize;
        let to = ((lag * 1.01).ceil() as usize).min(alike.len() - 1);
        if from < self.soft[band].len() && from <= to {
            alike[from..=to].iter().copied().fold(-1.0, f64::max)
        } else {
            0.0
        }
    }

    /// Frames per beat; the octave is open, or near `hint` when that is above 0.
    fn beat_length(&self, hint: f64) -> Option<f64> {
        let frequencies: Vec<f64> = PULSES
            .iter()
            .flat_map(|m| (0..TEMPOS).map(move |i| m * tempo(i) / 60.0))
            .collect();
        let mut together = vec![0.0f64; self.alike[0].len()];
        let mut scores: Vec<f64> = (0..TEMPOS)
            .map(|i| -USUAL_WEIGHT * (tempo(i) / USUAL).log2().powi(2))
            .collect();
        for (band, curve) in self.soft.iter().enumerate() {
            for (i, score) in scores.iter_mut().enumerate() {
                for m in REPEATS {
                    *score += self.after(band, 60.0 / tempo(i) * m * self.fps);
                }
            }
            let pulses = pulse_strength(curve, self.fps, &frequencies)?;
            for (i, v) in pulses.iter().enumerate() {
                scores[i % TEMPOS] += PULSE_WEIGHT * v;
            }
            for (sum, v) in together.iter_mut().zip(&self.alike[band]) {
                *sum += v;
            }
        }
        let mut bpm = tempo(largest(&scores));
        if hint > 0.0 {
            bpm *= tempo_fold_factor(bpm, hint);
        }

        // The longest repeats that agree with the shorter ones give the exact length.
        let mut period = 60.0 * self.fps / bpm;
        let mut reach = LENGTH_REACH;
        for m in REPEATS {
            let lag = period * m;
            let from = (lag * (1.0 - reach)).floor() as usize;
            let to = (lag * (1.0 + reach)).ceil() as usize;
            if to + 1 >= together.len() {
                break;
            }
            let best = from + largest(&together[from..=to]);
            if together[best] <= 0.0 || best == from || best == to {
                continue;
            }
            let offset = peak_offset(together[best - 1], together[best], together[best + 1]);
            period = (best as f64 + offset) / m;
            reach = (1.2 / (2.0 * period * m)).max(0.006);
        }
        Some(period)
    }

    /// Frames per beat of a song in 12/8 whose beat was read as `period`, two eighths instead of
    /// three (or as half or double of that). `None` for all other music.
    ///
    /// Fitted on 12 songs in 12/8 that were read 3/2 too fast and 608 other pieces, and on 2,400
    /// drawn songs: of 892 waltzes 5 are taken for a slow 12/8.
    fn beat_of_three(&self, period: f64) -> Option<f64> {
        let bpm = 60.0 * self.fps / (1.5 * period);
        let slowest = bpm / (bpm / SLOWEST_OF_THREE).log2().floor().exp2();
        [slowest, 2.0 * slowest]
            .into_iter()
            .filter(|&bpm| bpm <= FASTEST_OF_THREE)
            .filter_map(|bpm| Some((self.lead_of_three(bpm)?, bpm)))
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, bpm)| 60.0 * self.fps / bpm)
    }

    /// How much more the music pulses with beats at `bpm` than with beats of two thirds of their
    /// length. `None` when the shorter ones are its beats.
    fn lead_of_three(&self, bpm: f64) -> Option<f64> {
        let beat = 60.0 * self.fps / bpm;
        // The beat and every second one of them, then the same for the shorter beats.
        let rates: Vec<f64> = [1.0, 0.5, 1.5, 0.75]
            .iter()
            .flat_map(|m| NEAR.map(|near| m * near * bpm / 60.0))
            .collect();
        let mut pulses = [[0.0f64; 4]; 3];
        let mut alike = 0.0;
        for (band, pulses) in pulses.iter_mut().enumerate() {
            let strength = pulse_strength(&self.soft[band], self.fps, &rates)?;
            for (pulse, near) in pulses.iter_mut().zip(strength.chunks(NEAR.len())) {
                *pulse = near.iter().copied().fold(0.0, f64::max);
            }
            alike += self.after(band, beat) - self.after(band, beat / 1.5);
        }
        let [all, low, mid] = &pulses;
        let lead: f64 = pulses.iter().map(|p| p[0] - p[2] + p[1] - p[3]).sum();
        (lead >= THREE_LEAD
            && all[0] - all[2] >= THREE_BEAT
            && mid[0] >= mid[2]
            && low[1] - low[0] >= THREE_BASS
            && alike >= THREE_ALIKE)
            .then_some(lead)
    }

    /// See [`Meter::threes`], for beats of `period` frames. A clip that is played over and over
    /// lasts `playing` frames: that it comes again after three or six beats says nothing.
    fn threes(&self, period: f64, playing: Option<f64>) -> Option<f64> {
        let room = self.soft[0].len() as f64 - FULL_OVERLAP;
        let again = |beats: f64| {
            playing.is_some_and(|frames| {
                let times = beats * period / frames;
                times > 0.5 && (times - times.round_ties_even()).abs() < 0.02
            })
        };
        let best = |band: usize, all: [f64; 2], new: bool| {
            all.into_iter()
                .filter(|&beats| beats * period <= room && !(new && again(beats)))
                .map(|beats| self.after(band, beats * period))
                .reduce(f64::max)
        };
        (0..self.soft.len())
            .filter_map(|band| Some(best(band, [3.0, 6.0], true)? - best(band, [4.0, 8.0], false)?))
            .reduce(|sum, band| sum + band)
    }
}

/// Correlation (-1..=1) of `curve` with itself `lag` frames later, for every lag up to `longest`.
fn likeness(curve: &[f32], longest: usize) -> Option<Vec<f64>> {
    let n = curve.len();
    let mean = mean(curve.iter().map(|&v| f64::from(v)));
    let mut fft = RealFft::new((n + longest + 1).next_power_of_two()).ok()?;
    let mut work = vec![0.0f32; fft.len()];
    // Energy of the first 0, 1, 2 ... frames.
    let mut energy = Vec::with_capacity(n + 1);
    let mut sum = 0.0f64;
    energy.push(sum);
    for (w, &v) in work.iter_mut().zip(curve) {
        let v = f64::from(v) - mean;
        *w = v as f32;
        sum += v * v;
        energy.push(sum);
    }
    let mut spectrum = vec![Complex32::default(); fft.bins()];
    fft.forward(&work, &mut spectrum);
    for c in &mut spectrum {
        *c = Complex32::new(c.norm_sqr(), 0.0);
    }
    fft.inverse(&spectrum, &mut work);
    let least = 1.0e-9 * sum.max(1.0e-30);
    Some(
        (0..=longest)
            .map(|lag| {
                let kept = n.saturating_sub(lag);
                let both = (energy[kept] * (sum - energy[n - kept])).max(0.0).sqrt();
                if both > least {
                    f64::from(work[lag]) / both * (kept as f64 / FULL_OVERLAP).min(1.0)
                } else {
                    0.0
                }
            })
            .collect(),
    )
}

/// How strongly `curve` pulses at each of `frequencies` (Hz): its spectrum there against its
/// whole mass (0..=1), over windows of [`PULSE_WINDOW`] seconds that overlap by half.
fn pulse_strength(curve: &[f32], fps: f64, frequencies: &[f64]) -> Option<Vec<f64>> {
    let window = ((PULSE_WINDOW * fps) as usize).max(2);
    let count = curve.len().saturating_sub(window) / (window / 2) + 1;
    let len = if count == 1 { curve.len() } else { window };
    let hann: Vec<f64> = (0..len)
        .map(|i| 0.5 - 0.5 * (TAU * (i + 1) as f64 / (len + 1) as f64).cos())
        .collect();
    let mut fft = RealFft::new((len * 4).next_power_of_two()).ok()?;
    let mut frame = vec![0.0f32; fft.len()];
    let mut magnitudes = vec![0.0f32; fft.bins()];
    let mut strength = vec![0.0f64; frequencies.len()];
    let mut mass = 0.0;
    for part in 0..count {
        let part = &curve[part * (window / 2)..][..len];
        let mut own = 0.0;
        for ((f, &v), h) in frame.iter_mut().zip(part).zip(&hann) {
            let v = f64::from(v) * h;
            *f = v as f32;
            own += v;
        }
        if own <= 0.0 {
            continue;
        }
        mass += own;
        fft.magnitudes(&frame, &mut magnitudes);
        for (sum, frequency) in strength.iter_mut().zip(frequencies) {
            let at = frequency / fps * fft.len() as f64;
            let bin = (at as usize).min(magnitudes.len() - 2);
            let (a, b) = (f64::from(magnitudes[bin]), f64::from(magnitudes[bin + 1]));
            *sum += a + (b - a) * (at - bin as f64);
        }
    }
    for v in &mut strength {
        *v /= mass.max(1.0e-30);
    }
    Some(strength)
}

// -------------------------------------------------------------------------------- grid

/// The beat lines of a recording: beat `k` is at `(k + phase(k)) * period`.
#[derive(Debug, Clone)]
struct Grid {
    /// Seconds per beat.
    period: f64,
    /// Beat number in the middle of every window of the phase path (none below eight beats).
    middle: Vec<f64>,
    /// Phase of every window, beats.
    phase: Vec<f64>,
    /// Whether the beats stay on an even grid; the phase counts for nothing then.
    even: bool,
    /// See [`Meter::whole`], [`Meter::agree`] and [`Meter::clear`].
    whole: bool,
    agree: f64,
    clear: bool,
}

impl Grid {
    /// From the `pulse` of a recording of `seconds` and about `period` frames per beat.
    fn read(pulse: &[f64], fps: f64, period: f64, seconds: f64) -> Option<Self> {
        let beats = (pulse.len() as f64 / period) as usize;
        if beats < FEWEST_BEATS {
            return None;
        }
        // The pulse of every beat, turned back by 1 to 4 turns per beat: its size says how
        // clearly the beat pulses, its angle where.
        let mut turns = vec![[Turn::default(); HARMONICS]; beats];
        for (t, &v) in pulse.iter().enumerate() {
            let at = t as f64 / period;
            let Some(sums) = turns.get_mut(at as usize) else {
                break;
            };
            let turn = Turn::cis(-TAU * at);
            let mut w = Turn::new(v, 0.0);
            for sum in sums {
                w *= turn;
                *sum += w;
            }
        }

        // The beat length at which the beats of the whole recording agree.
        let unit = 1.0 / (8.0 * beats as f64);
        let steps = (LENGTH_REACH / unit).ceil() as i32;
        let agreement: Vec<f64> = (-steps..=steps)
            .map(|i| {
                let sums = together(&turns, f64::from(i) * unit);
                sums.iter().map(Turn::norm_sqr).sum()
            })
            .collect();
        let best = largest(&agreement);
        let mut off = if best > 0 && best + 1 < agreement.len() {
            let part = peak_offset(agreement[best - 1], agreement[best], agreement[best + 1]);
            (best as f64 - f64::from(steps) + part) * unit
        } else {
            0.0
        };

        // The length of a loop settles it better than its hits.
        let own = alike(&turns, off);
        let length = seconds * fps / period;
        let bars = length * (1.0 + off) / 4.0;
        let nearest = bars.round_ties_even();
        let mut whole = false;
        if nearest >= 1.0 && (nearest / bars - 1.0).abs() < LOOP_LENGTH {
            let by_length = 4.0 * nearest / length - 1.0;
            let there = alike(&turns, by_length);
            if own.iter().sum::<f64>() - there.iter().sum::<f64>() < LOOP_LOSS {
                (off, whole) = (by_length, true);
            }
        }
        let agree = own.iter().copied().fold(0.0, f64::max);
        let clear = agree >= CLEAR || nearest >= 1.0 && (bars - nearest).abs() < CLEAR_LENGTH;

        for (k, beat) in turns.iter_mut().enumerate() {
            let turn = Turn::cis(-TAU * off * (k as f64 + 0.5));
            let mut w = turn;
            for z in beat {
                *z *= w;
                w *= turn;
            }
        }
        let period = period / (1.0 + off) / fps;
        if beats < PATH_WINDOW {
            // Too short to drift.
            return Some(Self {
                period,
                middle: Vec::new(),
                phase: Vec::new(),
                even: true,
                whole,
                agree,
                clear,
            });
        }

        let windows = Windows::over(beats);
        let phase = windows.path(&turns);
        let mut sizes: Vec<f64> = phase
            .iter()
            .zip(&windows.spans)
            .filter(|(_, span)| span.len() == PATH_WINDOW)
            .map(|(p, _)| p.abs() * period)
            .collect();
        sizes.sort_by(f64::total_cmp);
        let at = 0.9 * (sizes.len() - 1) as f64;
        let i = at as usize;
        let next = sizes[(i + 1).min(sizes.len() - 1)];
        let stray = sizes[i] + (next - sizes[i]) * (at - i as f64);
        let even = stray <= EVEN || {
            let sure = drift(&turns, &windows.middle, &phase);
            sure <= DRIFT || by_chance(&turns, &windows, sure)
        };
        Some(Self {
            period,
            middle: windows.middle,
            phase,
            even,
            whole,
            agree,
            clear,
        })
    }

    /// Times of the beats from two before the start to beyond `seconds`.
    fn line(&self, seconds: f64) -> Vec<f64> {
        let last = (seconds / self.period) as i32 + 3;
        (-2..=last)
            .map(|k| {
                let k = f64::from(k);
                let phase = if self.even { 0.0 } else { self.phase_at(k) };
                (k + phase) * self.period
            })
            .collect()
    }

    /// Phase at beat number `k`; before the first and behind the last window it goes on as it
    /// moved over the windows next to them.
    fn phase_at(&self, k: f64) -> f64 {
        let (at, phase) = (&self.middle, &self.phase);
        let last = at.len() - 1;
        let beyond = |end: usize, inside: usize| {
            phase[end] + (k - at[end]) * (phase[inside] - phase[end]) / (at[inside] - at[end])
        };
        if last >= PATH_SLOPE && k < at[0] {
            beyond(0, PATH_SLOPE)
        } else if last >= PATH_SLOPE && k > at[last] {
            beyond(last, last - PATH_SLOPE)
        } else {
            interpolate(k, at, phase)
        }
    }
}

/// The pulses of all beats together, every harmonic for itself, when the beat length is off by the
/// share `off`.
fn together(beats: &[[Turn; HARMONICS]], off: f64) -> [Turn; HARMONICS] {
    let mut turn = Turn::cis(-PI * off);
    let step = Turn::cis(-TAU * off);
    let mut sums = [Turn::default(); HARMONICS];
    for beat in beats {
        let mut w = turn;
        for (sum, z) in sums.iter_mut().zip(beat) {
            *sum += w * z;
            w *= turn;
        }
        turn *= step;
    }
    sums
}

/// How well the beats agree on their place when the beat length is off by the share `off`, for
/// every harmonic: about 1 by chance, the number of beats when they all do.
fn alike(beats: &[[Turn; HARMONICS]], off: f64) -> [f64; HARMONICS] {
    let sums = together(beats, off);
    core::array::from_fn(|m| {
        let alone: f64 = beats.iter().map(|beat| beat[m].norm_sqr()).sum();
        sums[m].norm_sqr() / (alone + 1.0e-30)
    })
}

/// The windows of the phase path over the beats of a recording.
struct Windows {
    /// The beats of every window.
    spans: Vec<Range<usize>>,
    /// Beat number in the middle of every window.
    middle: Vec<f64>,
}

impl Windows {
    fn over(beats: usize) -> Self {
        let last = beats + PATH_OVERHANG;
        let mut ends: Vec<usize> = (PATH_WINDOW - PATH_OVERHANG..=last)
            .step_by(PATH_HOP)
            .collect();
        if ends.last() != Some(&last) {
            ends.push(last);
        }
        let spans: Vec<Range<usize>> = ends
            .iter()
            .map(|&end| end.saturating_sub(PATH_WINDOW)..end.min(beats))
            .collect();
        let middle = spans
            .iter()
            .map(|span| (span.start + span.end - 1) as f64 / 2.0)
            .collect();
        Self { spans, middle }
    }

    /// The phase path over `beats`.
    fn path(&self, beats: &[[Turn; HARMONICS]]) -> Vec<f64> {
        let windows: Vec<[Turn; HARMONICS]> = self
            .spans
            .iter()
            .map(|span| {
                let mut sums = [Turn::default(); HARMONICS];
                for beat in &beats[span.clone()] {
                    for (sum, z) in sums.iter_mut().zip(beat) {
                        *sum += z;
                    }
                }
                sums
            })
            .collect();
        phase_path(&windows)
    }
}

/// Whether a drift as `sure` as the one found is there by chance: loose playing strays as far with
/// its bars in another order, music that slows down and speeds up does not.
fn by_chance(beats: &[[Turn; HARMONICS]], windows: &Windows, sure: f64) -> bool {
    let bars = beats.len() / 4;
    let (whole, rest) = beats.split_at(4 * bars);
    let mut order: Vec<usize> = (0..bars).collect();
    let mut seed = 1u32;
    (0..ORDERS).any(|_| {
        for i in (1..bars).rev() {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            order.swap(i, (seed >> 16) as usize % (i + 1));
        }
        let mixed: Vec<[Turn; HARMONICS]> = order
            .iter()
            .flat_map(|bar| &whole[4 * bar..4 * bar + 4])
            .chain(rest)
            .copied()
            .collect();
        drift(&mixed, &windows.middle, &windows.path(&mixed)) >= sure
    })
}

/// How sure it is that the beat drifts along `phase` (at the beats `middle`): the share it gathers
/// of the pulse that an even grid leaves out, times the number of beats.
fn drift(beats: &[[Turn; HARMONICS]], middle: &[f64], phase: &[f64]) -> f64 {
    let mut whole = 0.0;
    let mut even = [Turn::default(); HARMONICS];
    let mut bent = even;
    for (k, beat) in beats.iter().enumerate() {
        let turn = Turn::cis(TAU * interpolate(k as f64, middle, phase));
        let mut w = turn;
        for ((z, even), bent) in beat.iter().zip(&mut even).zip(&mut bent) {
            whole += z.norm();
            *even += z;
            *bent += w * z;
            w *= turn;
        }
    }
    let size = |sums: [Turn; HARMONICS]| sums.iter().map(|z| z.norm()).sum::<f64>();
    let (even, bent) = (size(even), size(bent));
    beats.len() as f64 * (bent - even) / (whole - even).max(1.0e-9 * whole + f64::MIN_POSITIVE)
}

/// Phase of every window in beats against the mean of all: the path on which the windows look
/// most alike without jumping. The likeness is that of the four harmonics to their sum over the
/// recording, taken anew along the path found before.
fn phase_path(windows: &[[Turn; HARMONICS]]) -> Vec<f64> {
    let half = PLACES as f64 / 2.0;
    let turns: Vec<[Turn; HARMONICS]> = (0..PLACES)
        .map(|place| {
            core::array::from_fn(|m| {
                Turn::cis(TAU * (place as f64 - half) / PLACES as f64 * (m + 1) as f64)
            })
        })
        .collect();
    let mass: Vec<f64> = windows
        .iter()
        .map(|w| w.iter().map(|z| z.norm()).sum::<f64>() + 1.0e-30)
        .collect();
    let heaviest = mass.iter().copied().fold(0.0, f64::max);
    let total: f64 = mass.iter().sum();
    let middle = |phase: &[f64]| phase.iter().zip(&mass).map(|(p, m)| p * m).sum::<f64>() / total;
    let summed = |phase: &[f64]| {
        let mut sums = [Turn::default(); HARMONICS];
        for (window, p) in windows.iter().zip(phase) {
            let turn = Turn::cis(TAU * p);
            let mut w = turn;
            for (sum, z) in sums.iter_mut().zip(window) {
                *sum += z * w;
                w *= turn;
            }
        }
        sums
    };
    let mut phase = vec![0.0; windows.len()];
    let mut whole = summed(&phase);
    for round in 0..4 {
        let size = (whole.iter().map(|z| z.norm()).sum::<f64>() * heaviest).max(1.0e-30);
        let alike: Vec<[f64; PLACES]> = windows
            .iter()
            .map(|window| {
                let parts: [Turn; HARMONICS] =
                    core::array::from_fn(|m| whole[m].conj() * window[m]);
                core::array::from_fn(|place| {
                    turns[place]
                        .iter()
                        .zip(&parts)
                        .map(|(turn, part)| turn.re * part.re - turn.im * part.im)
                        .sum::<f64>()
                        * HARMONICS as f64
                        / size
                })
            })
            .collect();
        let mut next: Vec<f64> = ring_path(&alike)
            .into_iter()
            .map(|place| (place as f64 - half) / PLACES as f64)
            .collect();
        let turns = middle(&next).round_ties_even();
        next.iter_mut().for_each(|p| *p -= turns);
        let same = next.iter().zip(&phase).all(|(a, b)| (a - b).abs() < 1.0e-6);
        if round > 0 && same {
            break;
        }
        whole = summed(&next);
        phase = next;
    }
    let offset = middle(&phase);
    phase.iter_mut().for_each(|p| *p -= offset);
    phase
}

/// The path through `alike[window][place]` with the largest sum less [`PATH_COST`] per squared
/// step. The places form a ring; the result counts on beyond its ends.
fn ring_path(alike: &[[f64; PLACES]]) -> Vec<i64> {
    let Some((first, later)) = alike.split_first() else {
        return Vec::new();
    };
    let ring = PLACES as i64;
    let mut best = *first;
    // The step back from every place of every later window.
    let mut steps: Vec<[i8; PLACES]> = Vec::with_capacity(later.len());
    for window in later {
        // The ring opened, with the places of the largest step once more at both ends.
        let mut around = [0.0; PLACES + 2 * PATH_STEP];
        around[..PATH_STEP].copy_from_slice(&best[PLACES - PATH_STEP..]);
        around[PATH_STEP..PATH_STEP + PLACES].copy_from_slice(&best);
        around[PATH_STEP + PLACES..].copy_from_slice(&best[..PATH_STEP]);
        let mut top = [f64::NEG_INFINITY; PLACES];
        let mut step = [0.0f64; PLACES];
        for (i, from) in around.windows(PLACES).enumerate() {
            let d = i as f64 - PATH_STEP as f64;
            let cost = PATH_COST * (d * d);
            for ((top, step), from) in top.iter_mut().zip(&mut step).zip(from) {
                let v = from - cost;
                let better = v > *top;
                *top = if better { v } else { *top };
                *step = if better { d } else { *step };
            }
        }
        for ((best, top), v) in best.iter_mut().zip(top).zip(window) {
            *best = top + v;
        }
        steps.push(step.map(|d| d as i8));
    }
    let mut place = largest(&best) as i64;
    let mut path = vec![place; alike.len()];
    for (at, step) in path.iter_mut().zip(&steps).rev() {
        place += i64::from(step[place.rem_euclid(ring) as usize]);
        *at = place;
    }
    path
}

// --------------------------------------------------------------------------- bar start

/// A place in the beat where hits gather.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Place {
    /// Beats after the beat line (0..1).
    at: f64,
    /// Height against the strongest place (0..=1).
    height: f64,
}

/// The mean pulse at every place of the beat, over the whole recording.
fn fold(pulse: &[f64], fps: f64, line: &[f64]) -> [f64; PLACES] {
    let mut sums = [(0.0f64, 0u32); PLACES];
    let last = (pulse.len() - 1) as f64;
    for beat in line.windows(2) {
        for (place, sum) in sums.iter_mut().enumerate() {
            let at = (beat[0] + (beat[1] - beat[0]) * place as f64 / PLACES as f64) * fps;
            if (0.0..=last).contains(&at) {
                let i = (at as usize).min(pulse.len() - 2);
                sum.0 += pulse[i] + (pulse[i + 1] - pulse[i]) * (at - i as f64);
                sum.1 += 1;
            }
        }
    }
    sums.map(|(sum, count)| sum / f64::from(count.max(1)))
}

/// Up to [`MOST_PLACES`] peaks of `folded`, strongest first.
fn places(folded: &[f64; PLACES]) -> Vec<Place> {
    let floor = folded.iter().copied().fold(f64::INFINITY, f64::min);
    let v = folded.map(|v| v - floor);
    let around = |i: usize| (v[(i + PLACES - 1) % PLACES], v[(i + 1) % PLACES]);
    let mut peaks: Vec<usize> = (0..PLACES)
        .filter(|&i| {
            let (before, after) = around(i);
            v[i] >= before && v[i] > after
        })
        .collect();
    peaks.sort_by(|&a, &b| v[b].total_cmp(&v[a]));
    let mut places: Vec<Place> = Vec::with_capacity(MOST_PLACES);
    let top = peaks.first().map_or(1.0, |&i| v[i]);
    for i in peaks {
        if v[i] < LEAST_PLACE * top || places.len() == MOST_PLACES {
            break;
        }
        let (before, after) = around(i);
        let at = ((i as f64 + peak_offset(before, v[i], after)) / PLACES as f64).rem_euclid(1.0);
        let apart = |p: &Place| ((at - p.at + 0.5).rem_euclid(1.0) - 0.5).abs() >= PLACE_GAP;
        if places.iter().all(apart) {
            places.push(Place {
                at,
                height: v[i] / top,
            });
        }
    }
    places
}

/// The place at the start of the recording, as high as `folded` is around it.
fn first_place(folded: &[f64; PLACES]) -> Place {
    let floor = folded.iter().copied().fold(f64::INFINITY, f64::min);
    let top = folded.iter().copied().fold(floor, f64::max);
    let there = folded[0].max(folded[1]).max(folded[PLACES - 1]);
    Place {
        at: 0.0,
        height: (there - floor) / (top - floor).max(1.0e-30),
    }
}

/// Where the off-beats sit after `place`: at the strongest other place between them, else in the
/// middle.
fn swing_after(place: &Place, places: &[Place]) -> f64 {
    places
        .iter()
        .map(|p| (p.height, (p.at - place.at).rem_euclid(1.0)))
        .filter(|p| OFF_BEAT.contains(&p.1))
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map_or(0.5, |p| p.1)
}

/// Chroma summed up to every frame, so any stretch is one subtraction.
#[derive(Debug)]
struct Chords<'a> {
    times: &'a [f64],
    /// All notes and the bass alone.
    sums: [Vec<[f64; 12]>; 2],
}

impl<'a> Chords<'a> {
    fn new(harmony: &Harmony<'a>) -> Self {
        let summed = |frames: &[Chroma]| {
            let mut sum = [0.0f64; 12];
            let mut sums = Vec::with_capacity(frames.len() + 1);
            sums.push(sum);
            for frame in frames {
                for (s, &v) in sum.iter_mut().zip(frame) {
                    *s += f64::from(v);
                }
                sums.push(sum);
            }
            sums
        };
        Self {
            times: harmony.times,
            sums: [summed(harmony.frames), summed(harmony.bass)],
        }
    }

    /// Whether there are notes at all.
    fn sound(&self) -> bool {
        self.times.len() > 4
            && self.sums[0]
                .last()
                .is_some_and(|all| all.iter().sum::<f64>() > 0.0)
    }

    /// How much the notes (`part` 0) or the bass (1) of the `reach` seconds from `t` on differ
    /// from those of the `reach` seconds before (0: the same notes, 1: no common one).
    fn change(&self, part: usize, t: f64, reach: f64) -> f64 {
        let sums = &self.sums[part];
        let at = |t: f64| self.times.partition_point(|&f| f < t);
        let (from, middle, to) = (at(t - reach), at(t), at(t + reach));
        let (mut ab, mut aa, mut bb) = (0.0, 0.0, 0.0);
        for ((&a, &b), &c) in sums[from].iter().zip(&sums[middle]).zip(&sums[to]) {
            let (before, after) = (b - a, c - b);
            ab += before * after;
            aa += before * before;
            bb += after * after;
        }
        if aa > 1.0e-18 && bb > 1.0e-18 {
            1.0 - ab / (aa * bb).sqrt()
        } else {
            0.0
        }
    }
}

/// What the music does on the sixteenths of the bar, counted from the first of the beats: the
/// hits of the three bands, the chord change against four and two beats before, the bass change
/// and the change in how much is played.
#[derive(Debug)]
struct Slots {
    channels: [[f64; SLOTS]; CHANNELS],
    /// All hits together.
    pulse: [f64; SLOTS],
}

impl Slots {
    /// `beats` holds one beat more than is read.
    fn new(
        hits: &Hits<'_>,
        chords: &Chords<'_>,
        beats: &[f64],
        period: f64,
        swing: f64,
        seconds: f64,
    ) -> Self {
        let parts = [0.0, swing / 2.0, swing, (1.0 + swing) / 2.0];
        let times: Vec<f64> = beats
            .windows(2)
            .flat_map(|b| parts.map(|part| b[0] + (b[1] - b[0]) * part))
            .take_while(|&t| t < seconds)
            .collect();
        let slotted = |values: &[f64]| {
            let mut sums = [(0.0f64, 0u32); SLOTS];
            for (i, v) in values.iter().enumerate() {
                let sum = &mut sums[i % SLOTS];
                sum.0 += v;
                sum.1 += 1;
            }
            sums.map(|(sum, count)| sum / f64::from(count.max(1)))
        };
        let reach = ((period / 8.0 * hits.fps) as i64).max(1);
        let [low, mid, high, pulse] = [hits.low, hits.mid, hits.high, hits.pulse].map(|band| {
            times
                .iter()
                .map(|t| {
                    let frame = (t * hits.fps + 0.5).floor() as i64;
                    if (0..band.len() as i64).contains(&frame) {
                        f64::from(window_max(band, frame, reach))
                    } else {
                        0.0
                    }
                })
                .collect::<Vec<f64>>()
        });
        let change = |part: usize, reach_beats: f64| {
            let mut sums = [(0.0f64, 0u32); SLOTS];
            if chords.sound() {
                for (i, &t) in times.iter().enumerate() {
                    if t - period > 0.0 && t + period < seconds {
                        let sum = &mut sums[i % SLOTS];
                        sum.0 += chords.change(part, t, reach_beats * period);
                        sum.1 += 1;
                    }
                }
            }
            sums.map(|(sum, count)| sum / f64::from(count.max(1)))
        };
        let mut density = vec![0.0f64; times.len()];
        for band in [&low, &mid, &high] {
            add_density(&mut density, band);
        }
        Self {
            pulse: slotted(&pulse),
            channels: [
                slotted(&low),
                slotted(&mid),
                slotted(&high),
                change(0, 4.0),
                change(0, 2.0),
                change(1, 4.0),
                slotted(&density),
            ],
        }
    }

    /// Score of every beat of the bar as its first one, from the table. `on_start`: the bar
    /// lines then fall on the start of a loop of whole bars.
    fn scores(&self, place: &Place, places: &[Place], on_start: [bool; 4]) -> [f64; 4] {
        let mut channels = self.channels;
        for (c, slots) in channels.iter_mut().enumerate() {
            let mean = mean(slots.iter().copied());
            let hits = !(3..=5).contains(&c);
            for v in slots {
                *v = match hits {
                    true if mean > 1.0e-9 => *v / mean - 1.0,
                    true => 0.0,
                    false => (*v - mean) * 5.0,
                };
            }
        }
        // A strong place behind or before the middle of the beat: swung hits, or the place is
        // itself an off-beat.
        let others = || {
            places
                .iter()
                .filter(|p| *p != place)
                .map(|p| ((p.at - place.at).rem_euclid(1.0), p.height))
        };
        let late: f64 = others()
            .filter(|p| p.0 <= 0.75)
            .map(|p| p.1 * (p.0 - 0.5).max(0.0))
            .sum();
        let early: f64 = others()
            .filter(|p| p.0 >= 0.25)
            .map(|p| p.1 * (0.5 - p.0).max(0.0))
            .sum();
        core::array::from_fn(|first| {
            log_sum(&PATTERNS.each_ref().map(|pattern| {
                let mut sum = f64::from(pattern.bias)
                    + f64::from(pattern.height) * place.height
                    + f64::from(pattern.late) * 10.0 * late
                    + f64::from(pattern.early) * 10.0 * early;
                if on_start[first] {
                    sum += f64::from(pattern.start);
                }
                for (weights, channel) in pattern.slots.iter().zip(&channels) {
                    for (slot, &w) in weights.iter().enumerate() {
                        sum += f64::from(w) * channel[(slot + 4 * first) % SLOTS];
                    }
                }
                sum
            }))
        })
    }
}

impl Slots {
    /// How much speaks for beats of this length, at `bpm`, against half and double ones: hits
    /// between the beats, but few between those, a kick on one and three with the snare on two
    /// and four, and chords that change with the bar and not in its middle. `first` is the beat
    /// that starts the bar. Fitted on 338 pieces with known beats; differences are natural
    /// logarithms of chances.
    fn octave(&self, first: usize, bpm: f64) -> f64 {
        let bar = |slots: &[f64; SLOTS]| {
            let mut bar = *slots;
            bar.rotate_left(4 * first);
            bar
        };
        let shares = |slots: &[f64; SLOTS]| {
            let top = slots.iter().copied().fold(1.0e-9, f64::max);
            bar(slots).map(|v| v / top)
        };
        let back_beat = |slots: &[f64; SLOTS]| {
            let v = shares(slots);
            (v[4] + v[12] - v[0] - v[8]) / 2.0
        };
        let [low, mid, high, chords, ..] = &self.channels;
        let (all, chords) = (shares(&self.pulse), bar(chords));
        let halves = mean(all.iter().skip(2).step_by(4).copied());
        let quarters = mean(all.iter().skip(1).step_by(2).copied());
        4.0 * halves.min(0.3) - 3.0 * quarters - 1.6 * back_beat(low)
            + 1.4 * back_beat(mid)
            + 0.9 * back_beat(high)
            + 8.5 * (chords[0] - chords[8])
            - 1.3 * (bpm / 115.0).log2().powi(2)
    }

    /// How alike the hits in the two halves of the bar are, mean of the three bands: see
    /// [`Meter::halves`]. Where the bar starts does not matter.
    fn halves(&self) -> f64 {
        let [low, mid, high, ..] = &self.channels;
        mean([low, mid, high].into_iter().map(|slots| {
            let level = mean(slots.iter().copied());
            let hits = slots.map(|v| v - level);
            let mut later = hits;
            later.rotate_left(SLOTS / 2);
            let power: f64 = hits.iter().map(|v| v * v).sum();
            let common: f64 = hits.iter().zip(&later).map(|(a, b)| a * b).sum();
            if power > 1.0e-18 { common / power } else { 0.0 }
        }))
    }
}

/// Adds to `density` how much the strength of `band` over the bar from a sixteenth on differs
/// from that over the bar before (natural logarithm); 0 within half a bar of the ends.
fn add_density(density: &mut [f64], band: &[f64]) {
    let n = band.len();
    let level = mean(band.iter().copied());
    if level <= 0.0 {
        return;
    }
    let mut sums = Vec::with_capacity(n + 1);
    let mut sum = 0.0;
    sums.push(sum);
    for v in band {
        sum += v;
        sums.push(sum);
    }
    for (i, d) in density.iter_mut().enumerate() {
        if i < 8 || n - i < 8 {
            continue;
        }
        let (from, to) = (i.saturating_sub(SLOTS), (i + SLOTS).min(n));
        let before = (sums[i] - sums[from]) / (i - from) as f64;
        let after = (sums[to] - sums[i]) / (to - i) as f64;
        *d += ((after + 0.1 * level) / (before + 0.1 * level)).ln().abs();
    }
}

// ---------------------------------------------------------------------------- on the hits

/// Reach around a beat for the hits that belong to it, seconds: first to find the line, then to
/// settle it.
const LINE_REACH: [f64; 2] = [0.015, 0.010];
/// The same where the beat drifts, and how many beats on each side settle a beat together.
const DRIFT_REACH: [(f64, usize); 2] = [(0.035, 16), (0.020, 6)];

impl Meter {
    /// Puts the beats onto the attacks: an even line through the hits near its beats, a drifting
    /// one by what the hits near the neighbouring beats say.
    fn on_the_hits(mut self, hits: &Hits<'_>, seconds: f64) -> Self {
        let near: Vec<(f64, f64)> = hits
            .onsets
            .iter()
            .zip(hits.clarity)
            .map(|(&t, &w)| (t, f64::from(w)))
            .collect();
        if self.even {
            let Some(&start) = self.beats.first() else {
                return self;
            };
            let mut line = Steady {
                start,
                period: self.period,
            };
            for reach in LINE_REACH {
                let better = if self.whole {
                    line.settle(&near, reach)
                } else {
                    line.refit(&near, reach)
                };
                match better {
                    Some(better) => line = better,
                    None => break,
                }
            }
            self.period = line.period;
            self.beats = line.beats(seconds);
            // The first beat inside the recording can be another one now.
            self.scores.rotate_left(line.first().rem_euclid(4) as usize);
        } else {
            for (reach, neighbours) in DRIFT_REACH {
                lean(&mut self.beats, &near, reach, neighbours);
            }
        }
        self
    }
}

/// Moves every beat onto the straight line through what the `hits` within `reach` of it and of the
/// `neighbours` beats on each side say; not at all with fewer than three of them.
fn lean(beats: &mut [f64], hits: &[(f64, f64)], reach: f64, neighbours: usize) {
    // The hits near a beat: its number, how far behind it they lie, and their weight.
    let mut near: Vec<(usize, f64, f64)> = Vec::with_capacity(hits.len());
    for &(t, w) in hits {
        let next = beats.partition_point(|&b| b < t);
        let nearest = [next.checked_sub(1), Some(next)]
            .into_iter()
            .flatten()
            .filter_map(|i| Some((i, t - beats.get(i)?)))
            .min_by(|a, b| a.1.abs().total_cmp(&b.1.abs()));
        if let Some((i, distance)) = nearest
            && distance.abs() <= reach
        {
            near.push((i, distance, w));
        }
    }
    for (i, beat) in beats.iter_mut().enumerate() {
        let from = near.partition_point(|h| h.0 + neighbours < i);
        let to = near.partition_point(|h| h.0 <= i + neighbours);
        let around = &near[from..to];
        let weight: f64 = around.iter().map(|h| h.2).sum();
        if around.len() < 3 || weight <= 0.0 {
            continue;
        }
        let beats_on = |h: &(usize, f64, f64)| h.0 as f64 - i as f64;
        let middle = around.iter().map(|h| h.2 * beats_on(h)).sum::<f64>() / weight;
        let distance = around.iter().map(|h| h.2 * h.1).sum::<f64>() / weight;
        // One squared beat of spread on top keeps the slope of a few hits down.
        let (mut together, mut spread) = (0.0, weight);
        for h in around {
            let x = beats_on(h) - middle;
            together += h.2 * x * (h.1 - distance);
            spread += h.2 * x * x;
        }
        *beat += distance - together / spread * middle;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames per second of the onset curves at 44.1 kHz.
    const FPS: f64 = 44_100.0 / 256.0;
    /// Seconds from one chroma frame to the next.
    const CHROMA_STEP: f64 = 0.046;

    /// The hits of kick, snare and hat in a bar, on places that divide it evenly.
    type Pattern = [&'static str; 3];
    const HOUSE: Pattern = ["x...x...x...x...", "....x.......x...", "..x...x...x...x."];
    const ROCK: Pattern = ["x.......x.x.....", "....x.......x...", "x.x.x.x.x.x.x.x."];
    const HATS: Pattern = ["x.......x.......", "", "..x.x.x...x.x.x."];
    const VOICE: Pattern = ["", "x..x..x.x...x.x.", ""];
    const HALF_TIME: Pattern = ["x.........x.....", "........x.......", "x...x...x...x..."];
    /// Four beats of three eighths.
    const BLUES: Pattern = ["x....x......", "...x.....x..", "xxxxxxxxxxxx"];
    /// Three beats of four sixteenths.
    const WALTZ: Pattern = ["x...........", "....x...x...", "x.x.x.x.x.x."];

    /// The curves of music made of known hits and chords.
    struct Music {
        seconds: f64,
        /// All together, low, mid and high.
        curves: [Vec<f32>; 4],
        onsets: Vec<f64>,
        clarity: Vec<f32>,
        times: Vec<f64>,
        frames: Vec<Chroma>,
        playings: usize,
    }

    impl Music {
        /// `bars` bars of four beats with beat `k` at `beat(k)`, every bar with the next of four
        /// chords.
        fn new(bars: usize, pattern: Pattern, beat: impl Fn(f64) -> f64) -> Self {
            Self::counted(4, bars, pattern, beat)
        }

        /// [`Self::new`] with `count` beats in every bar.
        fn counted(count: usize, bars: usize, pattern: Pattern, beat: impl Fn(f64) -> f64) -> Self {
            let places = pattern.iter().map(|hits| hits.len()).max().unwrap();
            // Share of kick, snare and hat in the low, mid and high band.
            let bands = [[1.0, 0.5, 0.1], [0.1, 1.0, 0.7], [0.0, 0.1, 0.8]];
            let chords = [[9, 0, 4], [5, 9, 0], [7, 11, 2], [4, 7, 11]];
            let seconds = beat((count * bars) as f64);
            let mut curves: [Vec<f32>; 4] =
                core::array::from_fn(|_| vec![0.0; (seconds * FPS) as usize + 1]);
            let mut onsets = Vec::new();
            let mut seed = 7u32;
            for i in 0..bars * places {
                let t = beat((i * count) as f64 / places as f64);
                for (shares, hits) in bands.iter().zip(pattern) {
                    if hits.as_bytes().get(i % places) != Some(&b'x') {
                        continue;
                    }
                    if onsets.last() != Some(&t) {
                        onsets.push(t);
                    }
                    // No two hits are equally strong.
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let size = 0.8 + 0.4 * f64::from(seed >> 16) / 65_536.0;
                    let at = t * FPS;
                    for (curve, share) in curves[1..].iter_mut().zip(shares) {
                        let from = (at - 4.0).max(0.0) as usize;
                        for (f, v) in curve.iter_mut().enumerate().skip(from).take(9) {
                            let x = ((f as f64 - at) / 4.0).clamp(-1.0, 1.0);
                            *v += (share * size * (0.5 + 0.5 * (PI * x).cos())) as f32;
                        }
                    }
                }
            }
            let [pulse, bands @ ..] = &mut curves;
            for (band, weight) in bands.iter().zip([1.0, 1.0, 0.5]) {
                let peak = band.iter().copied().fold(1.0e-9, f32::max);
                for (sum, v) in pulse.iter_mut().zip(band) {
                    *sum += weight * v / peak;
                }
            }
            let times: Vec<f64> = (0..(seconds / CHROMA_STEP) as usize)
                .map(|i| i as f64 * CHROMA_STEP)
                .collect();
            let frames = times
                .iter()
                .map(|&t| {
                    let bar = (0..bars).rev().find(|&b| beat((count * b) as f64) <= t);
                    let mut chroma = [0.0; 12];
                    if let Some(bar) = bar {
                        chroma = [0.1; 12];
                        for note in chords[bar % 4] {
                            chroma[note] = 1.0;
                        }
                    }
                    chroma
                })
                .collect();
            Self {
                seconds,
                curves,
                clarity: vec![1.0; onsets.len()],
                onsets,
                times,
                frames,
                playings: 1,
            }
        }

        /// One bar of `count` beats at `bpm`, played `times` times: its chord stays.
        fn looped(count: usize, times: usize, pattern: Pattern, bpm: f64) -> Self {
            let mut music = Self::counted(count, times, pattern, even(0.0, bpm));
            let chord = music.frames[0];
            music.frames.fill(chord);
            music.playings = times;
            music
        }

        fn read(&self, hint: f64) -> Option<Meter> {
            let [pulse, low, mid, high] = &self.curves;
            let hits = Hits {
                fps: FPS,
                pulse,
                low,
                mid,
                high,
                onsets: &self.onsets,
                clarity: &self.clarity,
            };
            let harmony = Harmony {
                times: &self.times,
                frames: &self.frames,
                bass: &self.frames,
            };
            read(&hits, &harmony, self.seconds, self.playings, hint)
        }
    }

    /// Beats at `bpm`, the first of them at `at`.
    fn even(at: f64, bpm: f64) -> impl Fn(f64) -> f64 {
        move |k| at + k * 60.0 / bpm
    }

    /// Every beat of `meter` lies within `reach` seconds of a beat of the music, none is left
    /// out, and the bar starts are those of the music.
    fn assert_beats(name: &str, meter: &Meter, beat: impl Fn(f64) -> f64, reach: f64) {
        let numbers: Vec<i32> = meter
            .beats
            .iter()
            .map(|&t| {
                let off = |k: i32| beat(f64::from(k)) - t;
                let nearest = (-16..400)
                    .min_by(|&a, &b| off(a).abs().total_cmp(&off(b).abs()))
                    .unwrap();
                assert!(
                    off(nearest).abs() <= reach,
                    "{name}: beat {nearest} is {:.1} ms off",
                    off(nearest) * 1000.0
                );
                nearest
            })
            .collect();
        assert!(
            numbers.windows(2).all(|k| k[1] == k[0] + 1),
            "{name}: {numbers:?}"
        );
        let first = numbers[largest(&meter.scores)];
        assert_eq!(
            first.rem_euclid(4),
            0,
            "{name}: a bar starts on beat {first}, {:?}",
            meter.scores
        );
    }

    #[test]
    fn an_even_beat_and_its_bars_are_found() {
        for (name, bars, pattern, at, bpm) in [
            ("house", 16, HOUSE, 0.9, 124.0),
            ("rock", 12, ROCK, 1.7, 96.0),
            ("fast", 24, ROCK, 0.4, 172.0),
        ] {
            let beat = even(at, bpm);
            let meter = Music::new(bars, pattern, &beat).read(0.0).unwrap();
            assert!(meter.even, "{name}");
            assert!(
                (meter.period * bpm / 60.0 - 1.0).abs() < 1.0e-5,
                "{name}: {} BPM",
                60.0 / meter.period
            );
            assert_beats(name, &meter, beat, 0.000_5);
        }
    }

    #[test]
    fn hats_between_the_beats_do_not_double_the_tempo() {
        for bpm in [70.0, 84.0, 96.0] {
            let beat = even(0.02, bpm);
            let meter = Music::new(8, HATS, &beat).read(0.0).unwrap();
            assert_beats(&format!("{bpm} BPM"), &meter, beat, 0.000_5);
        }
    }

    #[test]
    fn a_drifting_beat_is_followed() {
        let beat = |k: f64| 1.0 + 0.6 * k + 0.06 * (TAU * k / 48.0).sin();
        let meter = Music::new(24, ROCK, beat).read(0.0).unwrap();
        assert!(!meter.even);
        assert_beats("drift", &meter, beat, 0.006);
    }

    #[test]
    fn a_loosely_sung_line_keeps_the_even_grid() {
        // The notes come up to 50 ms early or late, most of them less.
        let steady = even(0.5, 100.0);
        let sung = |k: f64| {
            let part = |a: f64| {
                let x = ((k * 4.0).round() * a).sin() * 43_758.545_3;
                x - x.floor()
            };
            steady(k) + 0.05 * (part(12.989_8) + part(78.233) - 1.0)
        };
        let meter = Music::new(12, VOICE, sung).read(0.0).unwrap();
        assert!(meter.even);
        assert_beats("voice", &meter, &steady, 0.020);
    }

    #[test]
    fn swung_hits_do_not_move_the_beat() {
        let beat = |k: f64| {
            let part = k - k.floor();
            let swung = if part < 0.5 {
                part * 4.0 / 3.0
            } else {
                2.0 / 3.0 + (part - 0.5) * 2.0 / 3.0
            };
            0.5 + 0.6 * (k.floor() + swung)
        };
        let meter = Music::new(12, ROCK, beat).read(0.0).unwrap();
        assert!(meter.even);
        assert_beats("shuffle", &meter, beat, 0.000_5);
    }

    #[test]
    fn a_tempo_hint_only_picks_the_octave() {
        let music = Music::new(16, HOUSE, even(0.9, 124.0));
        for (hint, bpm) in [(62.0, 62.0), (70.0, 62.0), (100.0, 124.0), (240.0, 248.0)] {
            let meter = music.read(hint).unwrap();
            assert!(
                (meter.period * bpm / 60.0 - 1.0).abs() < 1.0e-4,
                "hint {hint}: {} BPM",
                60.0 / meter.period
            );
        }
    }

    #[test]
    fn a_slow_beat_of_three_eighths_is_not_read_as_beats_of_two() {
        for bpm in [56.0, 64.0, 72.0, 80.0, 88.0] {
            let music = Music::new(10, BLUES, even(0.4, bpm));
            for (hint, expected) in [(0.0, bpm), (0.9 * bpm, bpm), (2.1 * bpm, 2.0 * bpm)] {
                let meter = music.read(hint).unwrap();
                assert!(
                    (meter.period * expected / 60.0 - 1.0).abs() < 1.0e-3,
                    "{bpm} with the hint {hint}: {} BPM",
                    60.0 / meter.period
                );
            }
        }
        // Three beats in the bar are no beat of three.
        for bpm in [110.0, 130.0, 150.0, 180.0] {
            let meter = Music::counted(3, 12, WALTZ, even(0.4, bpm))
                .read(0.0)
                .unwrap();
            assert!(
                (meter.period * bpm / 60.0 - 1.0).abs() < 1.0e-3,
                "{bpm}: {} BPM",
                60.0 / meter.period
            );
        }
    }

    #[test]
    fn music_that_counts_in_three_is_told_from_music_that_counts_in_four() {
        for bpm in [110.0, 130.0, 150.0, 180.0] {
            let threes = |count, pattern| {
                let music = Music::counted(count, 12, pattern, even(0.4, bpm));
                music.read(0.0).unwrap().threes.unwrap()
            };
            assert!(threes(3, WALTZ) > 0.5, "{bpm}: {}", threes(3, WALTZ));
            for pattern in [HOUSE, ROCK, HATS, HALF_TIME] {
                let got = threes(4, pattern);
                assert!(got < 0.05, "{pattern:?} at {bpm}: {got}");
            }
        }
        let blues = Music::new(10, BLUES, even(0.4, 72.0)).read(0.0).unwrap();
        assert!(blues.threes.unwrap() < 0.05, "{:?}", blues.threes);
        // One bar that is played over and over does not say how it counts.
        let bar = Music::looped(3, 12, WALTZ, 150.0).read(0.0).unwrap();
        assert_eq!(bar.threes, None);
    }

    #[test]
    fn a_loop_holds_at_least_a_bar() {
        // One snare in the bar, on three: half the tempo would have it on two, but only two beats.
        for bpm in [150.0, 160.0, 172.0, 180.0] {
            let mut music = Music::looped(4, 8, HALF_TIME, bpm);
            let meter = music.read(0.0).unwrap();
            assert!(
                (meter.period * bpm / 60.0 - 1.0).abs() < 1.0e-3,
                "{bpm}: {} BPM",
                60.0 / meter.period
            );
            music.playings = 1;
            assert!(music.read(0.0).unwrap().period > 1.9 * 60.0 / bpm, "{bpm}");
        }
    }

    #[test]
    fn the_halves_of_a_bar_are_alike_or_not() {
        let halves = |pattern| {
            Music::looped(4, 8, pattern, 160.0)
                .read(0.0)
                .unwrap()
                .halves
        };
        assert!(halves(HOUSE) > 0.9, "{}", halves(HOUSE));
        assert!(halves(HALF_TIME) < 0.7, "{}", halves(HALF_TIME));
    }

    #[test]
    fn one_bar_is_read_and_silence_is_not() {
        let bar = Music::new(1, ROCK, even(0.0, 120.0)).read(0.0).unwrap();
        assert_eq!(bar.beats.len(), 4, "{:?}", bar.beats);
        assert_eq!(Music::new(0, ROCK, even(0.0, 120.0)).read(0.0), None);
    }
}
