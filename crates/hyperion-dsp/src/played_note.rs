//! What a played note tells about a sound.
//!
//! The name of a preset is what its maker called it, and most names say little about how it plays.
//! Here a sound has been asked for a few notes, and the answer is measured: whether it is heard at
//! all, how fast it speaks, whether it holds, sways or has a rhythm of its own, whether it plays the
//! pitch of its key, and where its power lies. No name is read. The stock sounds and those of
//! installed plug-ins go through this one meter, so their numbers can be compared; what they mean
//! for a part of a song is for the generators to say.
//!
//! Offline only (a worker thread or process, never the audio thread).

// Frame, bin and time arithmetic: every cast is of a value range bounded where it is made.
#![allow(clippy::cast_precision_loss, clippy::cast_sign_loss)]

use crate::spectral::{RealFft, periodic_hann};

/// Goes up when a number changes its meaning: what another version measured is measured again.
pub const VERSION: u32 = 1;
/// Parts of [`Note::octaves`].
pub const OCTAVES: usize = 9;

/// One step of the loudness curve, seconds.
const STEP: f64 = 0.01;
/// Steps of one reading, so that the lowest key has a whole period in it.
const WIDE: usize = 3;
/// Steps of a short note.
const SHORT: usize = 15;
/// A note that never gets over this is not there, dB.
const SILENT: f64 = -66.0;
/// A struck or bowed note has found its pitch after so long, seconds.
const SETTLED: f64 = 0.1;
/// A spectrum with less than this share of the strongest one's power says nothing.
const QUIET: f64 = 0.003;
/// The band that is measured, Hz.
const LOW: f64 = 25.0;
const HIGH: f64 = 16_000.0;
/// Half the width of one partial, cents.
const LINE: f64 = 30.0;
/// The partials that lie apart. Over them a hiss would fall on a partial as well, so what is up
/// there says little about the key: it counts by [`UNTOLD`].
const TOLD: u32 = 14;
const UNTOLD: f64 = 0.1;

/// What one held note is like.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Note {
    /// The loudest 150 ms, dB (RMS over both channels).
    pub loud: f32,
    /// The first 150 ms against what the held note mostly is, dB; 0 when it speaks at once.
    pub early: f32,
    /// When it is there (within 3 dB), seconds after the key.
    pub rise: f32,
    /// How far its level goes up and down while it is held, dB.
    pub sway: f32,
    /// What it loses in 0.75 s from its loudest moment on, dB.
    pub fall: f32,
    /// How long it is heard after the key went up (30 dB under its loudest moment), seconds.
    pub ring: f32,
    /// New strokes it makes by itself while the key is held.
    pub strokes: u8,
    /// The centre of its power, octaves over the key.
    pub bright: f32,
    /// The share of its power that is not on the partials of the key, 0..1.
    pub noise: f32,
    /// The pitch it settles on, cents beside the key.
    pub off: f32,
    /// Where the pitch starts, cents beside where it settles.
    pub glide: f32,
    /// The share of its power under 200 Hz, 0..1.
    pub low: f32,
    /// The power of its sides against its middle, dB.
    pub width: f32,
    /// Its power by octaves: under the key, the first one over it, the second one ..., the rest.
    pub octaves: [f32; OCTAVES],
}

impl Note {
    /// The note as a line of text: its numbers in the order of the fields, the shares of the
    /// octaves in percent.
    #[must_use]
    pub fn numbers(&self) -> String {
        let mut words = vec![
            short(self.loud, 1),
            short(self.early, 1),
            short(self.rise, 2),
            short(self.sway, 1),
            short(self.fall, 1),
            short(self.ring, 2),
            self.strokes.to_string(),
            short(self.bright, 2),
            short(self.noise, 2),
            short(self.off, 0),
            short(self.glide, 0),
            short(self.low, 2),
            short(self.width, 0),
        ];
        words.extend(self.octaves.iter().map(|share| short(100.0 * share, 0)));
        words.join(" ")
    }

    /// The note of such a line ([`Self::numbers`]); `None` when it is none.
    #[must_use]
    pub fn read(line: &str) -> Option<Self> {
        let mut words = line.split(' ');
        let mut number =
            || -> Option<f32> { words.next()?.parse().ok().filter(|v: &f32| v.is_finite()) };
        let mut note = Self {
            loud: number()?,
            early: number()?,
            rise: number()?,
            sway: number()?,
            fall: number()?,
            ring: number()?,
            strokes: number()? as u8,
            bright: number()?,
            noise: number()?,
            off: number()?,
            glide: number()?,
            low: number()?,
            width: number()?,
            octaves: [0.0; OCTAVES],
        };
        for share in &mut note.octaves {
            *share = number()? / 100.0;
        }
        words.next().is_none().then_some(note)
    }
}

/// `v` with so many digits after the point, without the ones that say nothing.
fn short(v: f32, digits: usize) -> String {
    let text = format!("{v:.digits$}");
    let text = if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.')
    } else {
        &text
    };
    if text == "-0" { "0" } else { text }.to_owned()
}

/// Measures notes that were recorded at one sample rate.
#[derive(Debug)]
pub struct Meter {
    rate: f64,
    fft: RealFft,
    window: Vec<f32>,
    frame: Vec<f32>,
    magnitudes: Vec<f32>,
}

impl Meter {
    /// `None` for a sample rate no audio has.
    #[must_use]
    pub fn new(rate: f64) -> Option<Self> {
        if !(8_000.0..=400_000.0).contains(&rate) {
            return None;
        }
        let frame = if rate < 60_000.0 { 8_192 } else { 16_384 };
        let fft = RealFft::new(frame).ok()?;
        let mut window = vec![0.0; frame];
        periodic_hann(&mut window);
        Some(Self {
            rate,
            window,
            frame: vec![0.0; frame],
            magnitudes: vec![0.0; fft.bins()],
            fft,
        })
    }

    /// The note of `key` whose audio starts with the key and that was held for `held` seconds;
    /// `None` when it is silent.
    #[must_use]
    pub fn note(&mut self, left: &[f32], right: &[f32], key: u8, held: f64) -> Option<Note> {
        let along = self.power(left, right)?;
        let (on, after) = along.split_at(steps(held).min(along.len()));
        if on.len() < SHORT {
            return None;
        }
        let level = decibels(&running(on, WIDE));
        let top = level.iter().copied().fold(f64::MIN, f64::max);
        if top < SILENT {
            return None;
        }
        let short = decibels(&running(on, SHORT));
        let (best, loud) = first_largest(&short);
        // Two voices that beat have moments far over what the note mostly is, so a start is
        // compared with the middle of its levels.
        let usual = part_of(&short, 1, 2);
        let there = level
            .iter()
            .position(|v| *v >= usual.min(top) - 3.0)
            .unwrap_or(0);
        let later = (best + 75).min(short.len() - 1);
        let fall = if later >= best + 20 {
            (loud - short[later]) * 75.0 / (later - best) as f64
        } else {
            0.0
        };
        let after = decibels(&running(after, WIDE));
        let ring = after
            .iter()
            .position(|v| *v < top - 30.0)
            .unwrap_or(after.len());
        let rise = there as f64 * STEP;
        let tone = self.tone(left, right, key, held, rise)?;
        Some(Note {
            loud: loud as f32,
            early: (short[0] - usual).min(0.0) as f32,
            rise: rise as f32,
            sway: sway(level.get(there + 10..).unwrap_or_default()) as f32,
            fall: fall as f32,
            ring: (ring as f64 * STEP) as f32,
            strokes: strokes(&decibels(on), there + 5, top),
            width: self.width(left, right, held) as f32,
            bright: tone.bright as f32,
            noise: tone.noise as f32,
            off: tone.off as f32,
            glide: tone.glide as f32,
            low: tone.low as f32,
            octaves: tone.octaves.map(|v| v as f32),
        })
    }

    /// How strong the weakest key of a chord is against its strongest, dB: a sound that plays one
    /// key at a time leaves the others out. `None` when the chord is silent.
    #[must_use]
    pub fn chord(&mut self, left: &[f32], right: &[f32], keys: &[u8], held: f64) -> Option<f32> {
        let along = self.power(left, right)?;
        let level = decibels(&running(&along[..steps(held).min(along.len())], WIDE));
        let top = level.iter().copied().fold(f64::MIN, f64::max);
        if top < SILENT || keys.len() < 2 {
            return None;
        }
        let there = level.iter().position(|v| *v >= top - 6.0).unwrap_or(0);
        let at = (there as f64 * STEP + 0.03).min(self.last(held));
        let power = self.spectrum(left, right, at);
        let bin = self.bin();
        let mine = |key: u8| -> f64 {
            (1..=6_u8)
                .filter(|n| {
                    let place = f64::from(key) + over(f64::from(*n));
                    keys.iter().filter(|other| **other != key).all(|other| {
                        (1..=12_u8)
                            .all(|m| (place - f64::from(*other) - over(f64::from(m))).abs() > 0.7)
                    })
                })
                .map(|n| {
                    let (from, to) = line(hertz(key) * f64::from(n), bin, LINE + 5.0);
                    power.get(from..=to).map_or(0.0, |part| part.iter().sum())
                })
                .sum()
        };
        let (weak, strong) = keys
            .iter()
            .map(|key| mine(*key))
            .fold((f64::MAX, 0.0_f64), |(weak, strong), v| {
                (weak.min(v), strong.max(v))
            });
        Some((10.0 * (weak.max(1e-15) / strong.max(1e-15)).log10()) as f32)
    }

    /// The power along the time, one value per step; `None` for audio with broken numbers in it.
    fn power(&self, left: &[f32], right: &[f32]) -> Option<Vec<f64>> {
        let step = ((self.rate * STEP) as usize).max(1);
        let along: Vec<f64> = left
            .chunks_exact(step)
            .zip(right.chunks_exact(step))
            .map(|(l, r)| {
                let sum: f64 = l.iter().chain(r).map(|v| f64::from(*v).powi(2)).sum();
                sum / (2 * step) as f64
            })
            .collect();
        along.iter().all(|v| v.is_finite()).then_some(along)
    }

    /// Hz of one bin.
    fn bin(&self) -> f64 {
        self.rate / self.frame.len() as f64
    }

    /// The bins that are measured.
    fn band(&self) -> (usize, usize) {
        let bin = self.bin();
        let high = HIGH.min(0.45 * self.rate);
        ((LOW / bin) as usize + 1, (high / bin) as usize)
    }

    /// The last second at which a whole spectrum lies in a note that was held for `held` seconds.
    fn last(&self, held: f64) -> f64 {
        (held - self.frame.len() as f64 / self.rate).max(0.0)
    }

    /// The power by bin of the frame that starts at second `at`, both channels.
    fn spectrum(&mut self, left: &[f32], right: &[f32], at: f64) -> Vec<f64> {
        let start = (at * self.rate) as usize;
        let mut power = vec![0.0; self.magnitudes.len()];
        for channel in [left, right] {
            let part = channel.get(start..).unwrap_or_default();
            for (i, (out, w)) in self.frame.iter_mut().zip(&self.window).enumerate() {
                *out = w * part.get(i).copied().unwrap_or(0.0);
            }
            self.fft.magnitudes(&self.frame, &mut self.magnitudes);
            for (sum, m) in power.iter_mut().zip(&self.magnitudes) {
                *sum += f64::from(*m).powi(2) / 2.0;
            }
        }
        power
    }

    /// The tone at the start, when the note has settled, in its middle and at its end.
    fn tone(&mut self, left: &[f32], right: &[f32], key: u8, held: f64, rise: f64) -> Option<Tone> {
        let hz = hertz(key);
        let bin = self.bin();
        let (low, high) = self.band();
        let last = self.last(held);
        let settled = (rise + SETTLED).min(last);
        let mut times = vec![rise.min(last)];
        for time in [settled, f64::midpoint(settled, last), last] {
            if times.last().is_some_and(|t| time > t + 0.05) {
                times.push(time);
            }
        }
        let frames: Vec<Frame> = times
            .iter()
            .map(|time| {
                let power = self.spectrum(left, right, *time);
                let off = tuning(&power, bin, hz);
                Frame {
                    sum: power[low..high].iter().sum(),
                    tuned: tuned(&power, (low, high), bin, hz * cents(off)),
                    off,
                    power,
                }
            })
            .collect();
        let most = frames.iter().fold(0.0_f64, |m, f| m.max(f.sum));
        if most <= 0.0 {
            return None;
        }
        let kept: Vec<(usize, &Frame)> = frames
            .iter()
            .enumerate()
            .filter(|(_, f)| f.sum >= most * QUIET)
            .collect();
        let calm = kept
            .iter()
            .find(|(i, _)| *i > 0)
            .or(kept.first())
            .map_or(0.0, |(_, f)| f.off);
        let glide = match kept.first() {
            Some((0, f)) => f.off - calm,
            _ => 0.0,
        };
        let sum: f64 = kept.iter().map(|(_, f)| f.sum).sum();
        let on_key: f64 = kept.iter().map(|(_, f)| f.tuned * f.sum).sum();
        let mut tone = Tone {
            noise: 1.0 - on_key / sum,
            off: calm,
            glide,
            bright: 0.0,
            low: 0.0,
            octaves: [0.0; OCTAVES],
        };
        for i in low..high {
            let at = i as f64 * bin;
            let share = kept.iter().map(|(_, f)| f.power[i]).sum::<f64>() / sum;
            let octave = (at / hz).log2();
            tone.bright += share * octave;
            if at < 200.0 {
                tone.low += share;
            }
            // A line a little flat of the octave still belongs to it.
            let place = (octave + 1.04).floor().clamp(0.0, (OCTAVES - 1) as f64) as usize;
            tone.octaves[place] += share;
        }
        Some(tone)
    }

    /// The sides against the middle of the held note, dB.
    fn width(&self, left: &[f32], right: &[f32], held: f64) -> f64 {
        let (mut middle, mut sides, mut count) = (0.0, 0.0, 0.0);
        let held = (held * self.rate) as usize;
        for (l, r) in left.iter().zip(right).take(held) {
            let (l, r) = (f64::from(*l), f64::from(*r));
            middle += ((l + r) / 2.0).powi(2);
            sides += ((l - r) / 2.0).powi(2);
            count += 1.0;
        }
        10.0 * ((sides / count).max(1e-12) / (middle / count).max(1e-12)).log10()
    }
}

/// The tone of a note (see [`Note`]).
struct Tone {
    bright: f64,
    noise: f64,
    off: f64,
    glide: f64,
    low: f64,
    octaves: [f64; OCTAVES],
}

/// One spectrum of a note.
struct Frame {
    power: Vec<f64>,
    /// Its power in the measured band.
    sum: f64,
    /// Cents beside the key.
    off: f64,
    /// The share of its power on the partials of the key.
    tuned: f64,
}

/// Steps of `held` seconds.
fn steps(held: f64) -> usize {
    (held / STEP).round().max(0.0) as usize
}

/// The frequency of a key, Hz.
fn hertz(key: u8) -> f64 {
    440.0 * ((f64::from(key) - 69.0) / 12.0).exp2()
}

/// The factor of so many cents.
fn cents(cents: f64) -> f64 {
    (cents / 1_200.0).exp2()
}

/// Keys from a partial's root up to it.
fn over(partial: f64) -> f64 {
    12.0 * partial.log2()
}

fn decibels(power: &[f64]) -> Vec<f64> {
    power.iter().map(|p| 10.0 * p.max(1e-12).log10()).collect()
}

/// The mean over `wide` steps from each step on, whole ones only; of a shorter curve its mean.
fn running(power: &[f64], wide: usize) -> Vec<f64> {
    if power.is_empty() {
        return Vec::new();
    }
    let wide = wide.min(power.len());
    power
        .windows(wide)
        .map(|part| part.iter().sum::<f64>() / wide as f64)
        .collect()
}

/// The first of the largest values and its place.
fn first_largest(values: &[f64]) -> (usize, f64) {
    values.iter().enumerate().fold(
        (0, f64::MIN),
        |best, (i, v)| {
            if *v > best.1 { (i, *v) } else { best }
        },
    )
}

/// The value `part` of `whole` of the way through the sorted values (0 of none).
fn part_of(values: &[f64], part: usize, whole: usize) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let place = sorted.len() * part / whole;
    sorted.get(place).copied().unwrap_or(0.0)
}

/// From the tenth lowest to the tenth highest part of a level that is held, the fall taken out.
fn sway(level: &[f64]) -> f64 {
    if level.len() < 30 {
        return 0.0;
    }
    let middle = (level.len() - 1) as f64 / 2.0;
    let time = |i: usize| i as f64 - middle;
    let (mut along, mut square) = (0.0, 0.0);
    for (i, v) in level.iter().enumerate() {
        along += time(i) * v;
        square += time(i).powi(2);
    }
    let slope = along / square;
    let flat: Vec<f64> = level
        .iter()
        .enumerate()
        .map(|(i, v)| v - slope * time(i))
        .collect();
    part_of(&flat, 9, 10) - part_of(&flat, 1, 10)
}

/// Jumps of 12 dB within 20 ms that come near the loudest moment and over what sounded the 30 ms
/// before them. Two voices that beat come out of their notch as fast, but had fallen into it just
/// as fast. A note cut off right before the next stroke falls as fast too: that one starts at once
/// (20 dB in 10 ms) and after more than a wave of a low note.
fn strokes(level: &[f64], from: usize, top: f64) -> u8 {
    let mut count = 0_u8;
    let mut i = from.max(3);
    while i + 2 < level.len() {
        let to = level[i + 2];
        if to - level[i] >= 12.0 && to > top - 15.0 {
            let before = level[i - 3..=i].iter().copied().fold(f64::MIN, f64::max);
            let at_once = (level[i + 1] - level[i]).max(to - level[i + 1]);
            if to - before >= 8.0 || at_once >= 20.0 && to - level[i - 1] >= 12.0 {
                count = count.saturating_add(1);
                i += 5;
            }
        }
        i += 1;
    }
    count
}

/// The bins of a line at `hz`, `cents` to both sides and at least one bin to each.
fn line(hz: f64, bin: f64, wide: f64) -> (usize, usize) {
    let own = (hz / bin + 0.5) as usize;
    let from = ((hz * cents(-wide) / bin) as usize).min(own.saturating_sub(1));
    let to = ((hz * cents(wide) / bin).ceil() as usize).max(own + 1);
    (from, to)
}

/// Cents by which the partials of a note lie beside `hz`: each of the first eight that stands out,
/// by its power.
fn tuning(power: &[f64], bin: f64, hz: f64) -> f64 {
    let top = power.iter().copied().fold(0.0, f64::max);
    let end = power.len().saturating_sub(2);
    let (mut off, mut weight) = (0.0, 0.0);
    for partial in 1..=8_u8 {
        let at = f64::from(partial) * hz;
        let low = ((at * cents(-70.0) / bin) as usize).max(1);
        let high = ((at * cents(70.0) / bin).ceil() as usize).max(low + 2);
        if at > 12_000.0 || high > end {
            break;
        }
        let i = low + first_largest(&power[low..=high]).0;
        let (x, y, z) = (power[i - 1], power[i], power[i + 1]);
        if y < x || y < z || y < top * 1e-3 || y <= 0.0 {
            continue;
        }
        let [x, y_log, z] = [x, y, z].map(|v| v.max(1e-30).ln());
        let bend = x - 2.0 * y_log + z;
        let shift = if bend < 0.0 {
            0.5 * (x - z) / bend
        } else {
            0.0
        };
        off += y * 1_200.0 * ((i as f64 + shift) * bin / at).log2();
        weight += y;
    }
    if weight > 0.0 { off / weight } else { 0.0 }
}

/// The bins from `low` to under `high` that lie on a line at so many halves of `hz`.
fn marked(
    halves: impl Iterator<Item = u32>,
    (low, high): (usize, usize),
    bin: f64,
    hz: f64,
) -> Vec<bool> {
    let mut lines = vec![false; high];
    for half in halves {
        let (from, to) = line(f64::from(half) * hz / 2.0, bin, LINE);
        if let Some(part) = lines.get_mut(from.max(low)..(to + 1).min(high)) {
            part.fill(true);
        }
    }
    lines
}

/// The share of the power on the partials of `hz`. Those of the octave under it (a second
/// oscillator, the low pipe of an organ) count beside the first four, and higher up when that
/// octave is really there.
fn tuned(power: &[f64], (low, high): (usize, usize), bin: f64, hz: f64) -> f64 {
    let told = (((f64::from(TOLD) + 0.5) * hz / bin) as usize).clamp(low + 1, high);
    let whole = marked((1..=TOLD).map(|n| 2 * n), (low, told), bin, hz);
    let beside = |partials: u32| -> f64 {
        let lines = marked((1..=partials).map(|n| 2 * n - 1), (low, told), bin, hz);
        (low..told)
            .filter(|i| lines[*i] && !whole[*i])
            .map(|i| power[i])
            .sum()
    };
    let over: f64 = power[told..high].iter().sum();
    let all = power[low..told].iter().sum::<f64>() + UNTOLD * over;
    let on_key: f64 = (low..told).filter(|i| whole[*i]).map(|i| power[i]).sum();
    let mut under = beside(4);
    if under >= 0.05 * all {
        under = beside(TOLD);
    }
    (on_key + under) / all.max(1e-30)
}

#[cfg(test)]
mod tests;
