//! Speech or music: what Enhance picks its steps by.
//!
//! The level alone does not tell them apart: a drum loop pauses and moves at the rate of
//! syllables as well. The pitch does. Inside a syllable the pitch of a voice glides nearly all
//! the time, sometimes up and sometimes down, and the next syllable lies higher or lower. An
//! instrument keeps its notes, a drum has none, a sliding bass only falls, and a sung vibrato
//! turns back before a syllable has ended.
//!
//! Each limit alone lets many sounds through, all together few: of 1,819 drum and melody
//! loops, effects and single notes 3 pass, of 66 clean readings of texts all, and of 663 with
//! noise, hum, music or a room 531.

use super::level::{BandShape, Section};

/// Longest stretch looked at, s.
const LOOK_S: f64 = 60.0;
/// Shortest sound that can be told, s: a single hit falls in pitch as a syllable does.
const SHORTEST_S: f64 = 1.0;
/// Band the pitch is read in, Hz: rumble and hum lie under it, hiss over it.
const BAND_HZ: (f64, f64) = (150.0, 1800.0);
/// The band is thinned by a whole number to about this rate, Hz.
const RATE: f64 = 8000.0;
/// Time from one reading to the next, s.
const FRAME_S: f64 = 0.01;
/// Stretch that is laid over the sound one period later, s.
const WINDOW_S: f64 = 0.03;
/// Pitches of a voice, Hz.
const PITCH_HZ: (f64, f64) = (70.0, 440.0);
/// Frames more than this under the loud ones are pauses, dB.
const PAUSE_DB: f64 = 25.0;
/// Likeness of a stretch and its copy one period later that makes a pitch.
const LIKE: f64 = 0.7;
/// Step of the pitch from one frame to the next that is a new note, cents.
const NEW_NOTE: f64 = 80.0;
/// Shortest stretch with a pitch that counts, frames.
const SHORTEST_RUN: usize = 6;
/// Way of the pitch in 100 ms from which on it moves, read over about 60 ms, cents.
const GLIDE: f64 = 30.0;
/// Longer looks at a pitch that moves, frames. It glides when it goes on the same way over
/// both: a vibrato of 4.5 to 7.5 Hz has turned back after one of them.
const LONGER: [usize; 2] = [14, 20];
/// Way of the pitch in 100 ms over each longer look from which on it goes on, cents.
const GOES_ON: f64 = 25.0;
/// Speech glides in this share of its loud frames or more (noise hides the pitch of the rest).
const OF_LOUD: f64 = 0.08;
/// Speech glides in this share of the frames with a pitch or more; most notes stand still.
const OF_PITCHED: f64 = 0.36;
/// Speech rises in this share of the gliding frames or more, and falls in it or more: kicks
/// and bass slides only fall, risers only rise.
const EACH_WAY: f64 = 0.1;
/// The stretches of speech lie this far apart or more, cents: a wobble stays on its note.
const SPREAD: f64 = 100.0;

/// Whether the first minute of `mono` is speech. What is too short or too quiet to tell is
/// not: the steps for music change a sound less.
pub(super) fn detect_speech(mono: &[f32], sr: f64) -> bool {
    let x = &mono[..mono.len().min((LOOK_S * sr) as usize)];
    (x.len() as f64) >= SHORTEST_S * sr && PitchWays::of(x, sr).are_speech()
}

/// What the pitch of a sound does.
#[derive(Debug, Clone, Copy, Default)]
struct PitchWays {
    /// Share of the loud frames that glide.
    of_loud: f64,
    /// Share of the frames with a pitch that glide.
    of_pitched: f64,
    /// Share of the gliding frames that rise.
    rising: f64,
    /// How far the stretches lie apart, cents (standard deviation; a long one counts more).
    spread: f64,
}

impl PitchWays {
    fn are_speech(&self) -> bool {
        self.of_loud >= OF_LOUD
            && self.of_pitched >= OF_PITCHED
            && (EACH_WAY..=1.0 - EACH_WAY).contains(&self.rising)
            && self.spread >= SPREAD
    }

    fn of(x: &[f32], sr: f64) -> Self {
        let mut band = x.to_vec();
        for (shape, hz, times) in [
            (BandShape::LowCut, BAND_HZ.0, 3),
            (BandShape::HighCut, BAND_HZ.1, 2),
        ] {
            let cut = Section::new(shape, sr, hz, 0.0, core::f64::consts::FRAC_1_SQRT_2);
            for _ in 0..times {
                cut.run(&mut band);
            }
        }
        let thin = ((sr / RATE).round() as usize).max(1);
        let reader = PitchReader::new(band.into_iter().step_by(thin).collect(), sr / thin as f64);
        let power = reader.frame_powers();
        if power.is_empty() {
            return Self::default();
        }
        let mut order = power.clone();
        let at = (order.len() - 1) * 19 / 20;
        let top = *order.select_nth_unstable_by(at, f64::total_cmp).1;
        if top < 1e-9 {
            return Self::default();
        }
        let pause = top * 10f64.powf(-PAUSE_DB / 10.0);
        let mut like = Vec::new();
        let pitch: Vec<Option<f64>> = power
            .iter()
            .enumerate()
            .map(|(f, &p)| (p > pause).then(|| reader.cents(f, &mut like)).flatten())
            .collect();
        let loud = power.iter().filter(|&&p| p > pause).count();
        Self::over(&stretches(&pitch), loud)
    }

    /// Of a sound with `loud` loud frames.
    fn over(stretches: &[Stretch], loud: usize) -> Self {
        if stretches.is_empty() {
            return Self::default();
        }
        let sum = |of: &dyn Fn(&Stretch) -> f64| stretches.iter().map(of).sum::<f64>();
        let pitched = sum(&|s| s.frames as f64);
        let rising = sum(&|s| s.rising as f64);
        let gliding = rising + sum(&|s| s.falling as f64);
        let mean = sum(&|s| s.frames as f64 * s.cents) / pitched;
        let apart = sum(&|s| s.frames as f64 * (s.cents - mean).powi(2)) / pitched;
        Self {
            of_loud: gliding / loud as f64,
            of_pitched: gliding / pitched,
            rising: rising / gliding.max(1.0),
            spread: apart.sqrt(),
        }
    }
}

/// Reads the pitch of a band, frame by frame.
struct PitchReader {
    x: Vec<f32>,
    /// Energy of `x` up to each sample.
    energy: Vec<f64>,
    rate: f64,
    frame: usize,
    window: usize,
    /// Shortest and longest period, samples.
    period: (usize, usize),
}

impl PitchReader {
    fn new(x: Vec<f32>, rate: f64) -> Self {
        let mut sum = 0.0;
        let energy = core::iter::once(0.0)
            .chain(x.iter().map(|&v| {
                sum += f64::from(v) * f64::from(v);
                sum
            }))
            .collect();
        Self {
            x,
            energy,
            rate,
            frame: (FRAME_S * rate) as usize,
            window: (WINDOW_S * rate) as usize,
            period: ((rate / PITCH_HZ.1) as usize, (rate / PITCH_HZ.0) as usize),
        }
    }

    /// Power of each frame that has room for the longest period behind it.
    fn frame_powers(&self) -> Vec<f64> {
        let reach = self.window + self.period.1 + 2;
        (0..)
            .map(|f| f * self.frame)
            .take_while(|at| at + reach <= self.x.len())
            .map(|at| (self.energy[at + self.frame] - self.energy[at]) / self.frame as f64)
            .collect()
    }

    /// Pitch at frame `f` in cents over 100 Hz. The first period at which the sound is nearly
    /// as much like itself as it gets counts: the double and the triple are as good.
    fn cents(&self, f: usize, like: &mut Vec<f64>) -> Option<f64> {
        let at = f * self.frame;
        let own = self.energy[at + self.window] - self.energy[at];
        let head = &self.x[at..at + self.window];
        // One more lag on both sides, for the shape of a peak on the edge.
        let first = self.period.0 - 1;
        like.clear();
        like.extend((first..=self.period.1 + 1).map(|lag| {
            let from = at + lag;
            let there = self.energy[from + self.window] - self.energy[from];
            dot(head, &self.x[from..from + self.window]) / (own * there).max(0.0).sqrt().max(1e-12)
        }));
        let best = like[1..like.len() - 1]
            .iter()
            .fold(0.0, |a: f64, &b| a.max(b));
        let k = (1..like.len() - 1).find(|&k| {
            like[k] >= 0.92 * best && like[k] >= like[k - 1] && like[k] >= like[k + 1]
        })?;
        if like[k] <= LIKE {
            return None;
        }
        let bend = like[k - 1] - 2.0 * like[k] + like[k + 1];
        let off = if bend < -1e-9 {
            0.5 * (like[k - 1] - like[k + 1]) / bend
        } else {
            0.0
        };
        let period = (first + k) as f64 + off;
        Some(1200.0 * (self.rate / period / 100.0).log2())
    }
}

/// Sum of the products, eight lanes at a time.
fn dot(a: &[f32], b: &[f32]) -> f64 {
    let (a8, b8) = (a.chunks_exact(8), b.chunks_exact(8));
    let rest: f32 = a8
        .remainder()
        .iter()
        .zip(b8.remainder())
        .map(|(x, y)| x * y)
        .sum();
    let mut lanes = [0.0f32; 8];
    for (x, y) in a8.zip(b8) {
        for ((l, x), y) in lanes.iter_mut().zip(x).zip(y) {
            *l += x * y;
        }
    }
    f64::from(lanes.iter().sum::<f32>() + rest)
}

/// A stretch with a pitch and without a jump.
#[derive(Debug, Clone, Copy)]
struct Stretch {
    frames: usize,
    /// Frames in which the pitch glides up, and down.
    rising: usize,
    falling: usize,
    /// Mean pitch, cents over 100 Hz.
    cents: f64,
}

impl Stretch {
    /// Of the pitch in each of its frames.
    fn of(cents: &[f64]) -> Self {
        let last = cents.len() - 1;
        let smooth: Vec<f64> = (0..=last)
            .map(|i| (cents[i.saturating_sub(1)] + cents[i] + cents[(i + 1).min(last)]) / 3.0)
            .collect();
        // Cents per 100 ms over the frames from `a` on.
        let way = |a: usize, frames: usize| {
            (smooth[a + frames] - smooth[a]) / frames as f64 * (0.1 / FRAME_S)
        };
        let (mut rising, mut falling) = (0, 0);
        for i in 0..=last {
            let a = i.saturating_sub(3);
            let near = way(a, (i + 3).min(last) - a);
            // A look that is longer than the stretch, or reaches over an end, moves inside.
            let goes_on = LONGER
                .iter()
                .map(|&n| n.min(last))
                .all(|n| way(i.saturating_sub(n / 2).min(last - n), n) * near.signum() >= GOES_ON);
            rising += usize::from(goes_on && near >= GLIDE);
            falling += usize::from(goes_on && near <= -GLIDE);
        }
        Self {
            frames: cents.len(),
            rising,
            falling,
            cents: smooth.iter().sum::<f64>() / cents.len() as f64,
        }
    }
}

/// The stretches of a line of pitches that are long enough to count.
fn stretches(pitch: &[Option<f64>]) -> Vec<Stretch> {
    pitch
        .chunk_by(|a, b| matches!((a, b), (Some(a), Some(b)) if (b - a).abs() < NEW_NOTE))
        .filter(|run| run.len() >= SHORTEST_RUN)
        .map(|run| Stretch::of(&run.iter().flatten().copied().collect::<Vec<_>>()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::random::XorShift32;

    const SR: f64 = 48_000.0;
    const TAU: f64 = core::f64::consts::TAU;

    /// Six seconds of eight partials of `hz` (time in s), four syllables or notes a second,
    /// each 0.15 s long.
    fn sung(hz: impl Fn(f64) -> f64) -> Vec<f32> {
        let mut turn = 0.0;
        (0..(6.0 * SR) as usize)
            .map(|i| {
                let t = i as f64 / SR;
                turn += hz(t) / SR;
                let at = (t * 4.0) % 1.0;
                let open = if at < 0.6 {
                    (core::f64::consts::PI * at / 0.6).sin().powi(2)
                } else {
                    0.0
                };
                let tone: f64 = (1..9)
                    .map(f64::from)
                    .map(|h| 0.2 / h * (TAU * h * turn).sin())
                    .sum();
                (open * tone) as f32
            })
            .collect()
    }

    fn voice() -> Vec<f32> {
        sung(|t| 160.0 * (1.0 + 0.2 * (TAU * 0.6 * t).sin()))
    }

    fn with_noise(mut x: Vec<f32>, amp: f32) -> Vec<f32> {
        let mut r = XorShift32::new(3);
        for v in &mut x {
            *v += amp * r.next_bipolar();
        }
        x
    }

    #[test]
    fn a_pitch_that_glides_is_speech() {
        assert!(detect_speech(&voice(), SR));
        assert!(detect_speech(&voice(), 44_100.0));
        assert!(detect_speech(&with_noise(voice(), 0.08), SR));
    }

    #[test]
    fn notes_at_the_rate_of_syllables_are_music() {
        let tune = [220.0, 262.0, 330.0, 294.0, 247.0];
        let x = sung(|t| tune[(t * 4.0) as usize % tune.len()]);
        assert!(!detect_speech(&x, SR));
        assert!(!detect_speech(&with_noise(x, 0.08), SR));
    }

    /// Notes of a second with a vibrato of a quarter tone to each side: the pitch moves nearly
    /// all the time, but it does not go on the same way.
    #[test]
    fn a_sung_tune_with_vibrato_is_music() {
        let tune = [220.0, 262.0, 330.0, 294.0, 247.0];
        for rate in [4.5, 5.5, 6.5, 7.5] {
            let mut turn = 0.0;
            let x: Vec<f32> = (0..(8.0 * SR) as usize)
                .map(|i| {
                    let t = i as f64 / SR;
                    let bend = 2f64.powf(0.5 / 12.0 * (TAU * rate * t).sin());
                    turn += tune[t as usize % tune.len()] * bend / SR;
                    let open = ((t % 1.0) / 0.04).min((1.0 - t % 1.0) / 0.08).min(1.0);
                    let tone: f64 = (1..9)
                        .map(f64::from)
                        .map(|h| 0.2 / h * (TAU * h * turn).sin())
                        .sum();
                    (open * tone) as f32
                })
                .collect();
            let ways = PitchWays::of(&x, SR);
            assert!(ways.of_pitched < 0.5 * OF_PITCHED, "{rate} Hz: {ways:?}");
            assert!(!detect_speech(&x, SR));
        }
    }

    /// Kicks that fall in pitch and snares of noise, with pauses between them.
    #[test]
    fn a_drum_loop_with_pauses_is_music() {
        let mut r = XorShift32::new(5);
        let x: Vec<f32> = (0..(6.0 * SR) as usize)
            .map(|i| {
                let beat = i as f64 / SR * 4.0;
                let t = (beat % 1.0) / 4.0;
                if (beat as usize).is_multiple_of(2) {
                    let turn = 50.0 * t + 4.0 * (1.0 - (-t / 0.03).exp());
                    (0.8 * (TAU * turn).sin() * (-t / 0.08).exp()) as f32
                } else {
                    0.5 * r.next_bipolar() * (-t / 0.05).exp() as f32
                }
            })
            .collect();
        assert!(!detect_speech(&x, SR));
    }

    /// Each of these glides as much as speech and fails by one of the other signs.
    #[test]
    fn slides_risers_and_a_wobble_are_music() {
        let bass_slides = sung(|t| 160.0 * 2f64.powf(-((t * 4.0) % 1.0)));
        let ways = PitchWays::of(&bass_slides, SR);
        assert!(
            ways.of_pitched >= OF_PITCHED && ways.rising < EACH_WAY,
            "{ways:?}"
        );
        assert!(!detect_speech(&bass_slides, SR));

        let riser = sung(|t| 105.0 * 2f64.powf(t / 3.0));
        let ways = PitchWays::of(&riser, SR);
        assert!(
            ways.of_pitched >= OF_PITCHED && ways.rising > 1.0 - EACH_WAY,
            "{ways:?}"
        );
        assert!(!detect_speech(&riser, SR));

        let wobble = sung(|t| 220.0 * (1.0 + 0.03 * (TAU * 5.0 * t).sin()));
        let ways = PitchWays::of(&wobble, SR);
        assert!(
            ways.of_pitched >= OF_PITCHED && ways.spread < SPREAD,
            "{ways:?}"
        );
        assert!(!detect_speech(&wobble, SR));
    }

    #[test]
    fn what_is_too_short_or_silent_to_tell_is_not_speech() {
        assert!(!detect_speech(&voice()[..(0.5 * SR) as usize], SR));
        assert!(!detect_speech(&vec![0.0; (2.0 * SR) as usize], SR));
        assert!(!detect_speech(&[], SR));
    }

    #[test]
    fn a_stretch_ends_where_the_pitch_jumps_or_stops() {
        let step = |n: usize, c: f64| vec![Some(c); n];
        let line = [step(8, 0.0), step(3, 200.0), vec![None; 7], step(7, 400.0)].concat();
        let found: Vec<(usize, f64)> = stretches(&line)
            .iter()
            .map(|s| (s.frames, s.cents))
            .collect();
        assert_eq!(found, [(8, 0.0), (7, 400.0)]);
    }

    #[test]
    fn a_stretch_counts_the_frames_that_rise_and_fall() {
        let up: Vec<f64> = (0..10).map(|i| f64::from(i) * 5.0).collect();
        let down: Vec<f64> = up.iter().rev().copied().collect();
        let of = |c: &[f64]| (Stretch::of(c).rising, Stretch::of(c).falling);
        assert_eq!(of(&up), (10, 0));
        assert_eq!(of(&down), (0, 10));
        assert_eq!(of(&[100.0; 10]), (0, 0));
        // A wave of 180 ms moves in most frames and glides in none.
        let wave: Vec<f64> = (0..54)
            .map(|i| 50.0 * (TAU * f64::from(i) / 18.0).sin())
            .collect();
        assert_eq!(of(&wave), (0, 0));
    }

    /// Two stretches of 10 and 30 frames an octave apart, among 80 loud frames.
    #[test]
    fn the_shares_count_long_stretches_more() {
        let stretch = |frames, rising, falling, cents| Stretch {
            frames,
            rising,
            falling,
            cents,
        };
        let ways = PitchWays::over(&[stretch(10, 4, 4, 0.0), stretch(30, 0, 8, 1200.0)], 80);
        assert!((ways.of_loud - 0.2).abs() < 1e-12, "{ways:?}");
        assert!((ways.of_pitched - 0.4).abs() < 1e-12, "{ways:?}");
        assert!((ways.rising - 0.25).abs() < 1e-12, "{ways:?}");
        // Mean 900 cents: a quarter lies 900 away, three quarters 300.
        assert!((ways.spread - 270_000f64.sqrt()).abs() < 1e-9, "{ways:?}");
    }
}
