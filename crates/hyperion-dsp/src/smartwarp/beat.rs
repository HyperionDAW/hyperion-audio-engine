//! The beat of a clip, and whether it has one.
//!
//! A clip is read as it is. A short loop does not hold enough beats for that (two bars are eight),
//! but it is made to be played over and over. So a clip whose own beats do not agree is read once
//! more, played over and over until it is long enough. So is a short clip with fast beats: they may
//! agree and still be twice too fast, because two slow bars hold no repeat of eight slow beats. A
//! cut out of a longer piece reads wrong that way, because its seam gives it a tempo it never had:
//! what was read counts only when a single playing pulses at that tempo as well as at any tempo
//! near it. And fast beats stay when the slow bar would hold the same thing twice.
//!
//! Speech, noise and single sounds get beats as well, which mean nothing: see [`is_missing`].

use core::f64::consts::TAU;

use realfft::num_complex::Complex;

use super::analysis::smoothed;
use super::attacks;
use super::flux::Flux;
use super::meter::{self, HARMONICS, Harmony, Hits, Meter};
use super::pitch::{PitchData, analyse_pitch};

/// Beats that agree this well ([`Meter::agree`]) leave no question open.
const SETTLED: f64 = 6.0;
/// A clip that is longer is not read again, seconds.
const LONGEST_LOOP: f64 = 16.0;
/// A clip is played over and over until it lasts this long, seconds.
const LONG_ENOUGH: f64 = 8.0;
/// Beats as fast as this in a shorter clip may be twice too fast, BPM: just below the double of 75.
const FAST: f64 = 148.0;
/// They are not when the halves of the slow bar are this much alike ([`Meter::halves`]): each half
/// is then a bar of its own.
const ALIKE: f64 = 0.4;
/// How strongly a single playing pulses at the tempo of a loop, against the best tempo up to half a
/// beat per playing beside it.
const HELD: f64 = 0.8;
/// A clip with this many beats of its own is a loop only when it holds whole bars ...
const MANY_BEATS: f64 = 8.0;
/// ... and this is how far it may be off, bars.
const WHOLE_BARS: f64 = 0.01;

/// A clip with fewer hits ...
const SINGLE_HITS: usize = 3;
/// ... whose last quarter has less than this share of its loudest [`LEVEL_SECONDS`], power, is a
/// single sound that dies away.
const DIED_AWAY: f64 = 0.15 * 0.15;
/// Length of one reading of the level, seconds.
const LEVEL_SECONDS: f64 = 0.05;
/// Speech and noise have less tonal strength than this ...
const TONELESS: f32 = 0.1;
/// ... a smaller share of drum hits ...
const DRUMLESS: f32 = 0.5;
/// ... and pulse less than this at their tempo (see [`pulsing`]).
const PULSELESS: f64 = 0.8;

/// What the beat of a sound is read from.
pub(super) struct Heard {
    pub flux: Flux,
    /// Start of every attack, seconds, and how clearly it stands out.
    pub onsets: Vec<f64>,
    pub clarity: Vec<f32>,
    pub pitch: PitchData,
    /// All bands together. Kick and snare carry the beat, so a busy hat does not pull it onto
    /// (swung) off-beats.
    pub pulse: Vec<f32>,
    seconds: f64,
}

impl Heard {
    /// Hits and chroma of the peak-normalised mono sound `x`.
    pub(super) fn new(x: &[f32], sample_rate: f64) -> Self {
        let flux = Flux::of(x, sample_rate);
        let (onsets, clarity) = attacks::find(x, sample_rate);
        Self {
            pulse: flux.pulse(),
            flux,
            onsets,
            clarity,
            pitch: analyse_pitch(x, sample_rate),
            seconds: x.len() as f64 / sample_rate,
        }
    }

    /// The beat of the sound, which holds a clip `playings` times in a row.
    fn meter(&self, playings: usize, hint: f64) -> Option<Meter> {
        let hits = Hits {
            fps: self.flux.fps,
            pulse: &self.pulse,
            low: &self.flux.low,
            mid: &self.flux.mid,
            high: &self.flux.high,
            onsets: &self.onsets,
            clarity: &self.clarity,
        };
        let harmony = Harmony {
            times: &self.pitch.frame_times,
            frames: &self.pitch.frames,
            bass: &self.pitch.bass_frames,
        };
        meter::read(&hits, &harmony, self.seconds, playings, hint)
    }

    /// How strongly the sound pulses at each of `tempos`, beats in its whole length: see
    /// [`pulsing`].
    fn pulsing_at(&self, tempos: impl Iterator<Item = f64>) -> Vec<f64> {
        let fps = self.flux.fps;
        let pulse = meter::above_mean(&smoothed(&self.pulse, meter::SOFT * fps));
        tempos
            .map(|beats| pulsing(&pulse, beats / (self.seconds * fps)))
            .collect()
    }
}

/// How strongly `pulse` beats `rate` times per frame: 2 when all of it lies on the beats, near 0
/// when it lies anywhere.
fn pulsing(pulse: &[f64], rate: f64) -> f64 {
    let mut sums = [Complex::<f64>::default(); HARMONICS];
    for (t, &v) in pulse.iter().enumerate() {
        let turn = Complex::cis(-TAU * rate * t as f64);
        let mut w = Complex::new(v, 0.0);
        for sum in &mut sums {
            w *= turn;
            *sum += w;
        }
    }
    let power: f64 = sums.iter().map(Complex::norm_sqr).sum();
    power.sqrt() / (pulse.iter().sum::<f64>() + 1.0e-30)
}

/// Whether beats of `period` seconds in a clip of `seconds` may be twice too fast.
fn may_be_doubled(seconds: f64, period: f64) -> bool {
    seconds < LONG_ENOUGH && 60.0 / period >= FAST
}

/// Whether the bar of `slow` holds the same thing twice, so that the beats of `own`, which agree
/// and are twice as fast, are right.
fn holds_it_twice(slow: &Meter, own: &Meter) -> bool {
    own.agree >= SETTLED && (slow.period / own.period - 2.0).abs() < 0.1 && slow.halves >= ALIKE
}

/// Reads tempo, beats and bar start of the peak-normalised mono clip `x`, which was `heard`.
/// `hint` > 0 is a tempo whose octave the beat should have.
pub(super) fn read(x: &[f32], sample_rate: f64, heard: &Heard, hint: f64) -> Option<Meter> {
    let own = heard.meter(1, hint);
    // A hint has said which octave it is.
    let settled = own.as_ref().is_some_and(|meter| {
        meter.agree >= SETTLED && (hint > 0.0 || !may_be_doubled(heard.seconds, meter.period))
    });
    if settled || heard.seconds > LONGEST_LOOP {
        return own;
    }
    let mut times = 2;
    while times as f64 * heard.seconds < LONG_ENOUGH {
        times *= 2;
    }
    let played = Heard::new(&x.repeat(times), sample_rate);
    let Some(mut loop_of_it) = played.meter(times, hint) else {
        return own;
    };
    if let Some(own) = own {
        let bars = heard.seconds / loop_of_it.period / 4.0;
        let nearest = bars.round_ties_even();
        let whole = nearest >= 1.0 && (bars - nearest).abs() < WHOLE_BARS;
        if holds_it_twice(&loop_of_it, &own)
            || !(whole || heard.seconds / own.period < MANY_BEATS)
            || !is_held(heard, 4.0 * bars)
        {
            return Some(own);
        }
    }
    loop_of_it
        .beats
        .retain(|&t| t < heard.seconds - meter::EARLY);
    // Whatever is played over and over is a whole number of bars long: only its hits count.
    loop_of_it.clear = loop_of_it.agree >= meter::CLEAR;
    Some(loop_of_it)
}

/// Whether a single playing pulses at `beats` per playing as well as at any tempo near it.
fn is_held(heard: &Heard, beats: f64) -> bool {
    let near = heard.pulsing_at((-25..=25).map(|i| beats + 0.02 * f64::from(i)));
    near[25] >= HELD * near.iter().copied().fold(0.0, f64::max)
}

/// Whether the clip `x` keeps no beat, so that the beats of `meter` are a guess: a single sound that
/// dies away, speech or noise. Notes that are held or run on without clear attacks belong to music
/// with a beat more often than not.
pub(super) fn is_missing(
    x: &[f32],
    sample_rate: f64,
    heard: &Heard,
    meter: &Meter,
    tonal_strength: f32,
    percussive_ratio: f32,
) -> bool {
    meter.beats.len() < 2
        || heard.onsets.len() < SINGLE_HITS && dies_away(x, sample_rate)
        || !meter.clear
            && tonal_strength < TONELESS
            && percussive_ratio < DRUMLESS
            && heard.pulsing_at([heard.seconds / meter.period].into_iter())[0] < PULSELESS
}

/// Whether the last quarter of `x` is nearly silent against its loudest moment.
fn dies_away(x: &[f32], sample_rate: f64) -> bool {
    let block = ((LEVEL_SECONDS * sample_rate) as usize).max(1);
    let power: Vec<f64> = x
        .chunks_exact(block)
        .map(|part| part.iter().map(|&v| f64::from(v).powi(2)).sum())
        .collect();
    let end = &power[power.len() * 3 / 4..];
    let loudest = power.iter().copied().fold(0.0, f64::max);
    end.iter().sum::<f64>() < DIED_AWAY * loudest * end.len() as f64
}

#[cfg(test)]
mod tests {
    use super::super::analysis::tests::{RATE, add_hit, add_tone, hz};
    use super::*;

    fn heard(x: &[f32]) -> Heard {
        Heard::new(x, RATE)
    }

    /// A sound that rises over `rise` seconds and dies away with the time constant `fall`.
    fn single(seconds: f64, rise: f64, fall: f64) -> Vec<f32> {
        (0..(seconds * RATE) as usize)
            .map(|i| {
                let t = i as f64 / RATE;
                let level = (t / rise).min(1.0) * (-t / fall).exp();
                (level * (TAU * 110.0 * t).sin()) as f32
            })
            .collect()
    }

    #[test]
    fn a_pulse_is_as_strong_as_its_share_on_the_beats() {
        let mut pulse = vec![0.0; 1000];
        for k in 0..10 {
            pulse[k * 100] = 1.0;
        }
        assert!((pulsing(&pulse, 0.01) - 2.0).abs() < 1.0e-9);
        assert!(pulsing(&pulse, 0.0137) < 0.5);
        assert!(pulsing(&vec![1.0; 1000], 0.01) < 1.0e-9);
        assert!(pulsing(&[], 0.01) < 1.0e-9);
    }

    #[test]
    fn a_sound_dies_away_when_its_last_quarter_is_silent() {
        assert!(dies_away(&single(1.0, 0.002, 0.2), RATE));
        assert!(!dies_away(&single(1.0, 0.002, 5.0), RATE));
        assert!(!dies_away(&[], RATE));
    }

    /// One bar of kicks and snares with a hat on every eighth and a chord.
    fn bar(bpm: f64, bars: usize) -> Vec<f32> {
        let beat = 60.0 / bpm;
        let mut x = vec![0.0f32; (4.0 * bars as f64 * beat * RATE).round() as usize];
        let mut rng = 7;
        for eighth in 0..8 * bars {
            let at = eighth as f64 * beat / 2.0;
            if eighth % 4 == 0 {
                add_hit(&mut x, at, true, &mut rng);
            }
            if eighth % 4 == 2 {
                add_hit(&mut x, at, false, &mut rng);
                add_hit(&mut x, at, false, &mut rng);
            }
            add_hit(&mut x, at, false, &mut rng);
        }
        for bar in 0..bars {
            for note in [57, 60, 64] {
                let shift = if bar % 2 == 0 { 0 } else { 5 };
                let at = 4.0 * bar as f64 * beat;
                add_tone(&mut x, at, 3.8 * beat, hz(note + shift, 0.0), 0.06);
            }
        }
        x
    }

    #[test]
    fn a_loop_of_one_bar_is_read_over_and_over() {
        for bpm in [100.0, 126.0, 140.0] {
            let x = bar(bpm, 1);
            let heard = heard(&x);
            let meter = read(&x, RATE, &heard, 0.0).unwrap();
            assert!(
                (60.0 / meter.period / bpm - 1.0).abs() < 1.0e-3,
                "{bpm}: read {}",
                60.0 / meter.period
            );
            assert_eq!(meter.beats.len(), 4, "{bpm}: {:?}", meter.beats);
            for (k, beat) in meter.beats.iter().enumerate() {
                let off = beat - k as f64 * 60.0 / bpm;
                assert!(off.abs() < 0.008, "{bpm}: beat {k} is {off} s off");
            }
            assert!(!is_missing(&x, RATE, &heard, &meter, 0.5, 0.5));
        }
    }

    #[test]
    fn only_fast_beats_of_a_short_clip_may_be_doubled() {
        // Two bars at 90 BPM read at 180, four bars at 140 and eight at 180.
        assert!(may_be_doubled(5.33, 60.0 / 180.0));
        assert!(!may_be_doubled(6.86, 60.0 / 140.0));
        assert!(!may_be_doubled(10.67, 60.0 / 180.0));
    }

    #[test]
    fn fast_beats_stay_when_the_slow_bar_holds_the_same_thing_twice() {
        let x = bar(126.0, 1);
        let mut own = read(&x, RATE, &heard(&x), 0.0).unwrap();
        own.agree = 8.0;
        let mut slow = own.clone();
        slow.period = 2.0 * own.period;
        slow.halves = 0.5;
        assert!(holds_it_twice(&slow, &own));
        slow.halves = 0.3;
        assert!(!holds_it_twice(&slow, &own));
        slow.halves = 0.5;
        own.agree = 3.0;
        assert!(!holds_it_twice(&slow, &own));
        own.agree = 8.0;
        slow.period = 1.5 * own.period;
        assert!(!holds_it_twice(&slow, &own));
    }

    #[test]
    fn two_slow_bars_are_not_read_twice_too_fast() {
        for bpm in [78.0, 84.0, 92.0] {
            let x = bar(bpm, 2);
            let meter = read(&x, RATE, &heard(&x), 0.0).unwrap();
            assert!(
                (60.0 / meter.period / bpm - 1.0).abs() < 1.0e-3,
                "{bpm}: read {}",
                60.0 / meter.period
            );
        }
    }

    #[test]
    fn a_single_sound_has_no_beat() {
        let x = single(1.2, 0.002, 0.15);
        let heard = heard(&x);
        let meter = read(&x, RATE, &heard, 0.0).unwrap();
        assert!(is_missing(&x, RATE, &heard, &meter, 0.8, 0.0));
    }
}
