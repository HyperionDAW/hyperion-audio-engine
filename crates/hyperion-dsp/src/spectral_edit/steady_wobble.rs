//! Steady speed wobble in music. A machine that turns unevenly moves every note by the same
//! sine from the start to the end of the recording, while played notes move each in their own
//! way. So the sine that all tones share shows the machine even where every note is short and
//! has a pitch of its own.

use core::f64::consts::{PI, TAU};
use std::collections::HashMap;

use super::timefix::weighted_median;
use super::{Job, SpectralError};

/// The pitch of one tone at one moment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Moment {
    /// Time (s).
    pub(super) time: f64,
    /// Number of the tone.
    pub(super) track: usize,
    /// Pitch (cents above any zero).
    pub(super) cents: f64,
    /// Say of the moment.
    pub(super) weight: f64,
}

/// How the pitches were measured.
#[derive(Debug, Clone, Copy)]
pub(super) struct Timing {
    /// Distance between two measurements (s).
    pub(super) frame: f64,
    /// Length of the Hann window of one measurement (s).
    pub(super) window: f64,
}

/// Length of the stretches a long sound is taken in, and the longest way from the start of one
/// to the next (s). In each the wobble has its own size and phase; the rate is the same.
const STRETCH: (f64, f64) = (12.0, 6.0);
/// Measurements in a row of one tone that are taken together.
const GROUP: usize = 4;
/// Lowest rate looked for (Hz), the rate from which the tones are taken as one (each lasts for
/// several turns then, so its own pitch does not matter) and the highest rate.
const RATES: (f64, f64, f64) = (0.4, 4.0, 20.0);
/// Fewest turns that must fit into a stretch.
const LEAST_TURNS: f64 = 2.0;
/// Sines looked for at most: a machine has several turning parts.
const MOST_SINES: usize = 4;
/// Smallest and largest wobble (cents up and down).
const SIZES: (f64, f64) = (2.0, 80.0);
/// Fewest moments and shortest time (s) that say something about a stretch.
const LEAST: (usize, f64) = (40, 2.0);
/// A stretch whose quarters are further apart than this (share of the wobble) is left alone.
const LOOSE: f64 = 0.6;

/// A movement of the pitch (cents) at one rate.
#[derive(Debug, Clone, Copy)]
struct Sine {
    hz: f64,
    cos: f64,
    sin: f64,
}

impl Sine {
    fn at(&self, time: f64) -> f64 {
        let (s, c) = (TAU * self.hz * time).sin_cos();
        self.cos * c + self.sin * s
    }

    fn size(&self) -> f64 {
        self.cos.hypot(self.sin)
    }
}

/// Weighted sums of a least-squares fit: cosine and sine against each other and the pitch.
#[derive(Debug, Clone, Copy, Default)]
struct Sums {
    cc: f64,
    ss: f64,
    cs: f64,
    cy: f64,
    sy: f64,
}

impl Sums {
    fn add(&mut self, weight: f64, (c, s): (f64, f64), y: f64) {
        self.cc += weight * c * c;
        self.ss += weight * s * s;
        self.cs += weight * c * s;
        self.cy += weight * c * y;
        self.sy += weight * s * y;
    }

    /// Takes out what the mean of one tone explains, from its summed weight, cosine, sine and
    /// pitch.
    fn without_mean(&mut self, [weight, c, s, y]: [f64; 4]) {
        if weight > 0.0 {
            self.cc -= c * c / weight;
            self.ss -= s * s / weight;
            self.cs -= c * s / weight;
            self.cy -= c * y / weight;
            self.sy -= s * y / weight;
        }
    }

    /// The energy the best sine takes, its cosine and its sine part; 0 without an answer.
    fn solve(&self) -> (f64, f64, f64) {
        let det = self.cc * self.ss - self.cs * self.cs;
        if det <= 1.0e-9 * (self.cc + self.ss).powi(2) {
            return (0.0, 0.0, 0.0);
        }
        let cos = (self.cy * self.ss - self.sy * self.cs) / det;
        let sin = (self.sy * self.cc - self.cy * self.cs) / det;
        (cos * self.cy + sin * self.sy, cos, sin)
    }
}

/// One stretch of the sound.
struct Stretch {
    from: f64,
    /// Times from the start of the stretch, tones numbered from 0, every pitch against the mean
    /// of its tone. Empty when there is too little to say something.
    moments: Vec<Moment>,
    tracks: usize,
    /// The wobble found.
    sines: Vec<Sine>,
}

impl Stretch {
    /// The part of `all` (in order of time) in `from..from + span`.
    fn new(all: &[Moment], from: f64, span: f64) -> Self {
        let first = all.partition_point(|m| m.time < from);
        let end = all.partition_point(|m| m.time < from + span);
        let mut numbers: HashMap<usize, usize> = HashMap::new();
        let mut moments: Vec<Moment> = all[first..end]
            .iter()
            .map(|m| {
                let next = numbers.len();
                Moment {
                    time: m.time - from,
                    track: *numbers.entry(m.track).or_insert(next),
                    ..*m
                }
            })
            .collect();
        let long = moments
            .first()
            .zip(moments.last())
            .is_some_and(|(a, b)| b.time - a.time >= LEAST.1);
        if moments.len() < LEAST.0 || !long {
            moments.clear();
        }
        let mut stretch = Self {
            from,
            moments,
            tracks: numbers.len(),
            sines: Vec::new(),
        };
        stretch.balance();
        stretch
    }

    /// Sets every pitch against the mean of its tone and turns down the tones that move much
    /// (vibrato, slides), so that a restless voice does not hide the machine.
    fn balance(&mut self) {
        let mut sums = vec![(0.0f64, 0.0f64); self.tracks];
        for m in &self.moments {
            let (weight, cents) = &mut sums[m.track];
            *weight += m.weight;
            *cents += m.weight * m.cents;
        }
        let mut moves = vec![(0.0f64, 0.0f64); self.tracks];
        for m in &mut self.moments {
            let (weight, cents) = sums[m.track];
            m.cents -= cents / weight;
            moves[m.track].0 += m.weight * m.cents * m.cents / weight;
            moves[m.track].1 = weight;
        }
        let middle = weighted_median(&mut moves.clone()).max(1.0e-9);
        for m in &mut self.moments {
            m.weight /= 1.0 + moves[m.track].0 / middle;
        }
    }

    /// Adds to `power` the energy of the best shared sine at each rate `low + k * step`.
    fn add_power(&self, power: &mut [f64], low: f64, step: f64, frame: f64) {
        let slow = (((RATES.1 - low) / step).max(0.0) as usize).min(power.len());
        let (slowly, quickly) = power.split_at_mut(slow);
        // Pairs of moments of one tone below, all tones as one above.
        let pairs = thinned(&self.moments, 1.5 * GROUP as f64 * frame, self.tracks);
        sweep(&pairs, self.tracks, slowly, low, step);
        let one = thinned(&self.moments, 1.5 * frame, 1);
        sweep(&one, 1, quickly, low + slow as f64 * step, step);
    }

    /// The largest of three quarters' distances to `sine` (share of its size): small when the
    /// wobble holds its size and phase.
    fn unsteady(&self, sine: &Sine) -> f64 {
        let n = self.moments.len();
        let mut apart = [0.0f64; 4];
        for (q, d) in apart.iter_mut().enumerate() {
            let part = &self.moments[q * n / 4..(q + 1) * n / 4];
            let (_, cos, sin) = fit(part, self.tracks, sine.hz);
            *d = (cos - sine.cos).hypot(sin - sine.sin) / sine.size().max(1.0e-9);
        }
        apart.sort_unstable_by(f64::total_cmp);
        apart[2]
    }

    /// Takes `sine` out of the pitches. Returns the energy that went, and the energy of the
    /// sine in the tones that got steadier and in all tones.
    fn take_out(&mut self, sine: &Sine) -> (f64, f64, f64) {
        // Per tone: weight and mean of the sine; its pitch energy before and after; the sine's.
        let mut means = vec![(0.0f64, 0.0f64); self.tracks];
        for m in &self.moments {
            means[m.track].0 += m.weight;
            means[m.track].1 += m.weight * sine.at(m.time);
        }
        let mut energy = vec![(0.0f64, 0.0f64, 0.0f64); self.tracks];
        for m in &mut self.moments {
            let (weight, sum) = means[m.track];
            let shared = sine.at(m.time) - sum / weight;
            let e = &mut energy[m.track];
            e.0 += m.weight * m.cents * m.cents;
            m.cents -= shared;
            e.1 += m.weight * m.cents * m.cents;
            e.2 += m.weight * shared * shared;
        }
        let mut sums = (0.0, 0.0, 0.0);
        for (before, after, shared) in energy {
            sums.0 += before - after;
            if after < before {
                sums.1 += shared;
            }
            sums.2 += shared;
        }
        sums
    }
}

/// Means of [`GROUP`] measurements in a row of one tone, in order of time; every moment of the
/// sound has the same say, however many tones it has.
fn grouped(points: &[Moment], tracks: usize, frame: f64) -> Vec<Moment> {
    let mut open: Vec<(usize, Moment)> = vec![
        (
            0,
            Moment {
                time: f64::NEG_INFINITY,
                track: 0,
                cents: 0.0,
                weight: 0.0,
            },
        );
        tracks
    ];
    let mut last = vec![f64::NEG_INFINITY; tracks];
    let mut out = Vec::with_capacity(points.len() / GROUP);
    for p in points {
        let (count, sum) = &mut open[p.track];
        if *count == 0 || p.time - last[p.track] > 1.5 * frame {
            *count = 1;
            *sum = *p;
        } else {
            *count += 1;
            sum.time += p.time;
            sum.cents += p.cents;
            sum.weight += p.weight;
        }
        last[p.track] = p.time;
        if *count == GROUP {
            out.push(Moment {
                time: sum.time / GROUP as f64,
                track: p.track,
                cents: sum.cents / GROUP as f64,
                weight: sum.weight / GROUP as f64,
            });
            *count = 0;
        }
    }
    let slot = |m: &Moment| (m.time / (GROUP as f64 * frame)).max(0.0) as usize;
    let mut say = vec![0.0f64; out.last().map_or(0, slot) + 1];
    for m in &out {
        say[slot(m)] += m.weight;
    }
    for m in &mut out {
        m.weight /= say[slot(m)];
    }
    out
}

/// Joins the moments of a tone (or of all tones, when `tracks` is 1) that lie less than
/// `within` seconds after the first of them.
fn thinned(moments: &[Moment], within: f64, tracks: usize) -> Vec<Moment> {
    let mut open: Vec<Option<(usize, f64)>> = vec![None; tracks];
    let mut out: Vec<Moment> = Vec::with_capacity(moments.len());
    for m in moments {
        let track = if tracks > 1 { m.track } else { 0 };
        match open[track] {
            Some((at, start)) if m.time - start < within => {
                let o = &mut out[at];
                let share = m.weight / (o.weight + m.weight);
                o.time += share * (m.time - o.time);
                o.cents += share * (m.cents - o.cents);
                o.weight += m.weight;
            }
            _ => {
                open[track] = Some((out.len(), m.time));
                out.push(Moment { track, ..*m });
            }
        }
    }
    out
}

/// The sine at `hz` that `moments` share best, each tone with a mean of its own: its energy,
/// cosine and sine part.
fn fit(moments: &[Moment], tracks: usize, hz: f64) -> (f64, f64, f64) {
    let mut sums = Sums::default();
    let mut means = vec![[0.0f64; 4]; tracks];
    for m in moments {
        let (s, c) = (TAU * hz * m.time).sin_cos();
        sums.add(m.weight, (c, s), m.cents);
        let mean = &mut means[m.track];
        mean[0] += m.weight;
        mean[1] += m.weight * c;
        mean[2] += m.weight * s;
        mean[3] += m.weight * m.cents;
    }
    for mean in means {
        sums.without_mean(mean);
    }
    sums.solve()
}

/// Adds to `power` the energy [`fit`] finds at each rate `low + k * step`. The pitches must be
/// against the mean of their tone.
fn sweep(moments: &[Moment], tracks: usize, power: &mut [f64], low: f64, step: f64) {
    // Angle of every moment as (cos, sin), and its turn from one rate to the next.
    let angle = |hz: f64, m: &Moment| {
        let (s, c) = (TAU * hz * m.time).sin_cos();
        (c, s)
    };
    let mut angles: Vec<(f64, f64)> = moments.iter().map(|m| angle(low, m)).collect();
    let turns: Vec<(f64, f64)> = moments.iter().map(|m| angle(step, m)).collect();
    let mut means = vec![[0.0f64; 4]; tracks];
    for m in moments {
        means[m.track][0] += m.weight;
    }
    for p in power {
        for mean in &mut means {
            (mean[1], mean[2]) = (0.0, 0.0);
        }
        let mut sums = Sums::default();
        for ((m, a), turn) in moments.iter().zip(&mut angles).zip(&turns) {
            sums.add(m.weight, *a, m.cents);
            let mean = &mut means[m.track];
            mean[1] += m.weight * a.0;
            mean[2] += m.weight * a.1;
            *a = (a.0 * turn.0 - a.1 * turn.1, a.1 * turn.0 + a.0 * turn.1);
        }
        for mean in &means {
            sums.without_mean(*mean);
        }
        *p += sums.solve().0;
    }
}

/// Share of a wobble at `hz` that the grouped pitches show: each is a mean over the analysis
/// window and over the group.
fn shown(hz: f64, timing: Timing) -> f64 {
    let sinc = |x: f64| {
        if x.abs() < 1.0e-9 {
            1.0
        } else {
            (PI * x).sin() / (PI * x)
        }
    };
    let x = hz * timing.window;
    let window = if (x - 1.0).abs() < 1.0e-6 {
        0.5
    } else {
        sinc(x) / (1.0 - x * x)
    };
    window * sinc(hz * GROUP as f64 * timing.frame)
}

/// Middle value of `v` (sorts it); 0 when it is empty.
fn middle(v: &mut [f64]) -> f64 {
    v.sort_unstable_by(f64::total_cmp);
    v.get(v.len() / 2).copied().unwrap_or(0.0)
}

/// The steady wobble (cents) that the tones of `points` share, one value per measurement for
/// `frames` of them; `None` when they share none. `points` are in order of time, their tones
/// numbered below `tracks`.
///
/// It counts as a wobble of the machine when it is clearly the strongest movement the tones
/// have in common, holds its size and phase over the time, moves nearly all tones and is no
/// larger than a machine can do it. A voice alone (speech, a chant) moves too much for that
/// and is left as it is.
pub(super) fn steady_wobble(
    points: &[Moment],
    tracks: usize,
    frames: usize,
    timing: Timing,
    job: &Job<'_>,
) -> Result<Option<Vec<f64>>, SpectralError> {
    let moments = grouped(points, tracks, timing.frame);
    let whole = frames as f64 * timing.frame;
    let (span, count) = if whole <= 1.5 * STRETCH.0 {
        (whole, 1)
    } else {
        let steps = ((whole - STRETCH.0) / STRETCH.1).ceil();
        (STRETCH.0, steps as usize + 1)
    };
    let gap = (whole - span) / (count.max(2) - 1) as f64;
    let mut stretches: Vec<Stretch> = (0..count)
        .map(|k| Stretch::new(&moments, k as f64 * gap, span))
        .collect();
    if stretches.iter().all(|s| s.moments.is_empty()) {
        return Ok(None);
    }

    let low = RATES.0.max(LEAST_TURNS / span);
    let step = 0.25 / span;
    let rates = ((RATES.2 - low) / step).max(0.0) as usize;
    let search = |stretches: &[Stretch]| -> Result<Vec<f64>, SpectralError> {
        let mut power = vec![0.0f64; rates];
        for s in stretches.iter().filter(|s| !s.moments.is_empty()) {
            job.check()?;
            s.add_power(&mut power, low, step, timing.frame);
        }
        Ok(power)
    };
    let mut power = search(&stretches)?;
    let mut found = false;
    for _ in 0..MOST_SINES {
        let Some(top) = (0..rates).max_by(|&a, &b| power[a].total_cmp(&power[b])) else {
            break;
        };
        // The exact rate, between the neighbours of the best one.
        let mut hz = low + top as f64 * step;
        let mut most = 0.0;
        for i in 0..11 {
            let near = low + (top as f64 + f64::from(i) / 5.0 - 1.0) * step;
            let energy: f64 = stretches
                .iter()
                .map(|s| fit(&s.moments, s.tracks, near).0)
                .sum();
            if energy > most {
                (most, hz) = (energy, near);
            }
        }
        let share = shown(hz, timing);
        let (mut sizes, mut loose) = (Vec::new(), Vec::new());
        let (mut energy, mut with, mut all) = (0.0, 0.0, 0.0);
        let mut fitted: Vec<Option<Sine>> = Vec::with_capacity(count);
        for s in &mut stretches {
            if s.moments.is_empty() {
                fitted.push(None);
                continue;
            }
            let (_, cos, sin) = fit(&s.moments, s.tracks, hz);
            let sine = Sine { hz, cos, sin };
            let unsteady = s.unsteady(&sine);
            let sums = s.take_out(&sine);
            energy += sums.0;
            with += sums.1;
            all += sums.2;
            let size = sine.size() / share;
            sizes.push(size);
            loose.push(unsteady);
            let good = (count == 1 || unsteady <= LOOSE) && size <= SIZES.1;
            fitted.push(good.then_some(Sine {
                hz,
                cos: cos / share,
                sin: sin / share,
            }));
        }
        let rest = search(&stretches)?;
        let next = (0..rates)
            .filter(|&k| (low + k as f64 * step - hz).abs() > 1.5 / span)
            .fold(0.0f64, |m, k| m.max(rest[k]));
        let ratio = energy / next.max(1.0e-12);
        let unsteady = middle(&mut loose);
        let clear = (SIZES.0..=SIZES.1).contains(&middle(&mut sizes))
            && with >= 0.75 * all
            && ((ratio >= 3.0 && unsteady <= 0.5) || (ratio >= 1.7 && unsteady <= 0.3));
        if !clear {
            break;
        }
        for (s, sine) in stretches.iter_mut().zip(fitted) {
            s.sines.extend(sine);
        }
        power = rest;
        found = true;
    }
    if !found {
        return Ok(None);
    }

    // The stretches fade into each other.
    let mut cents = vec![(0.0f64, 0.0f64); frames];
    for s in &stretches {
        let first = (s.from / timing.frame).ceil() as usize;
        for (f, (sum, weight)) in cents.iter_mut().enumerate().skip(first) {
            let time = f as f64 * timing.frame - s.from;
            if time > span {
                break;
            }
            let w = (PI * time / span).sin().powi(2) + 1.0e-6;
            *weight += w;
            *sum += w * s.sines.iter().map(|sine| sine.at(time)).sum::<f64>();
        }
    }
    let mean = |(sum, weight): (f64, f64)| if weight > 0.0 { sum / weight } else { 0.0 };
    Ok(Some(cents.into_iter().map(mean).collect()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use super::*;
    use crate::random::XorShift32;

    const TIMING: Timing = Timing {
        frame: 256.0 / 48_000.0,
        window: 2048.0 / 48_000.0,
    };

    /// Notes of three tones each, 0.6 s long, with a bend and a small random movement of their
    /// own, read through `speed` (cents at a time).
    fn notes(seconds: f64, speed: impl Fn(f64) -> f64) -> (Vec<Moment>, usize, usize) {
        let frames = (seconds / TIMING.frame) as usize;
        let length = 112;
        let mut noise = XorShift32::new(5);
        let mut notes: Vec<(f64, f64)> = Vec::new();
        for _ in 0..3 * (frames / length + 1) {
            let own = (
                f64::from(noise.next_bipolar()),
                f64::from(noise.next_bipolar()),
            );
            notes.push((700.0 * own.0, 8.0 * own.1));
        }
        let mut points = Vec::new();
        for f in 0..frames {
            for tone in 0..3 {
                let track = 3 * (f / length) + tone;
                let (pitch, bend) = notes[track];
                let age = (f % length) as f64 / length as f64;
                let time = f as f64 * TIMING.frame;
                points.push(Moment {
                    time,
                    track,
                    cents: pitch
                        + bend * (-4.0 * age).exp()
                        + 1.5 * f64::from(noise.next_bipolar())
                        + speed(time),
                    weight: 1.0 + tone as f64,
                });
            }
        }
        let tracks = notes.len();
        (points, tracks, frames)
    }

    fn found(points: &(Vec<Moment>, usize, usize)) -> Option<Vec<f64>> {
        steady_wobble(&points.0, points.1, points.2, TIMING, &Job::new()).unwrap()
    }

    /// Largest distance (cents) of `cents` to `speed`, away from the ends.
    fn furthest(cents: &[f64], speed: impl Fn(f64) -> f64) -> f64 {
        (40..cents.len() - 40)
            .map(|f| (cents[f] - speed(f as f64 * TIMING.frame)).abs())
            .fold(0.0, f64::max)
    }

    #[test]
    fn the_wobble_of_short_notes_is_found() {
        for (size, hz) in [(20.0, 0.75), (8.0, 7.0)] {
            // The pitches show as much of it as the window and the grouping let through.
            let all = |t: f64| size * (TAU * hz * t + 1.0).sin();
            let seen = shown(hz, TIMING) / shown_by_group(hz);
            let cents = found(&notes(9.0, |t| seen * all(t))).unwrap();
            let off = furthest(&cents, all);
            assert!(off < 0.15 * size, "{size} cents at {hz} Hz: {off:.2} off");
        }
    }

    /// The part of [`shown`] that comes from the grouping, which the test pitches go through.
    fn shown_by_group(hz: f64) -> f64 {
        let instant = Timing {
            window: 0.0,
            ..TIMING
        };
        shown(hz, instant)
    }

    #[test]
    fn a_long_sound_may_change_its_wobble_slowly() {
        let size = |t: f64| 10.0 + 6.0 * (TAU * t / 60.0).sin();
        let speed = |t: f64| size(t) * (TAU * 0.6 * t).sin();
        let cents = found(&notes(40.0, speed)).unwrap();
        let off = furthest(&cents, speed);
        assert!(off < 4.0, "{off:.2} cents off");
    }

    #[test]
    fn notes_without_a_shared_wobble_give_nothing() {
        assert!(found(&notes(9.0, |_| 0.0)).is_none());
        assert!(found(&notes(40.0, |_| 0.0)).is_none());
        // Every note has a vibrato of its own that starts with it.
        let mut own = notes(9.0, |_| 0.0);
        for m in &mut own.0 {
            let (note, tone) = (m.track / 3, m.track % 3);
            let hz = 5.0 + 0.4 * (note * 7 % 5) as f64 + 0.3 * tone as f64;
            m.cents += 20.0 * (TAU * hz * m.time + (note * note) as f64).sin();
        }
        assert!(found(&own).is_none());
        // Only one of three tones moves.
        let mut one = notes(9.0, |_| 0.0);
        for m in one.0.iter_mut().filter(|m| m.track % 3 == 0) {
            m.cents += 15.0 * (TAU * 6.0 * m.time).sin();
        }
        assert!(found(&one).is_none());
        // Nothing at all, and far too little.
        assert!(found(&(Vec::new(), 0, 1000)).is_none());
        assert!(found(&notes(0.5, |t| 20.0 * (TAU * 4.0 * t).sin())).is_none());
    }
}
