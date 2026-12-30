//! Finds the quietest noise-only stretch of a file, so a noise profile can be learned without
//! selecting anything: the pause between two phrases, the room before a take starts.
//!
//! The level of short frames (all channels linked, without their DC part) is measured once.
//! The stretch must be steady, clearly quieter than the programme, and the floor of the file:
//! a fade passes through every level, noise stays at its own. Digital silence holds no noise
//! and is left out, as are the frames that touch it.

use super::document::{DocumentSnapshot, copy_region, planar_len};
use super::module::{Learned, ModuleError, Params, SpectralModule};
use super::{Job, SpectralError};

/// Length of a level frame, seconds.
const FRAME_SECONDS: f64 = 0.02;
/// Shortest stretch worth learning from (0.3 s).
const MIN_FRAMES: usize = 15;
/// Longest stretch returned (1 s).
const MAX_FRAMES: usize = 50;
/// Frames over which a stretch's start and end are averaged to see it rise or fall.
const EDGE_FRAMES: usize = 5;
/// Frames at or below this level are digital silence (the dither of a 16-bit file is about
/// -96 dB).
const SILENCE_DB: f64 = -90.0;
/// How far below the programme the stretch must be.
const BELOW_PROGRAMME_DB: f64 = 10.0;
/// Largest difference between the loudest and the quietest frame of a steady stretch.
const MAX_SPREAD_DB: f64 = 8.0;
/// Largest difference between the start and the end of a stretch that neither rises nor falls.
const MAX_DRIFT_DB: f64 = 2.0;
/// What a dB of unsteadiness costs against a dB of level when two stretches compete.
const SPREAD_COST: f64 = 0.5;
/// A stretch grows over neighbours that keep within this of its level.
const KEEP_DB: f64 = 3.0;
/// Audible sound this far below the stretch, for [`LOWER_FRAMES`] in a row, means the stretch
/// is not the noise floor (a fade-out).
const LOWER_DB: f64 = 6.0;
/// See [`LOWER_DB`] (0.2 s).
const LOWER_FRAMES: usize = 10;

/// A stretch of a file that holds only its background noise.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuietPart {
    /// First frame of the stretch (samples per channel).
    pub start: usize,
    /// End of the stretch (exclusive).
    pub end: usize,
    /// Its mean level, dBFS.
    pub level_db: f64,
}

impl QuietPart {
    /// Start and end in seconds at `sample_rate`.
    pub fn seconds(&self, sample_rate: f64) -> (f64, f64) {
        let rate = sample_rate.max(1.0);
        (self.start as f64 / rate, self.end as f64 / rate)
    }
}

/// The level of `count` frames of `frame` samples in dBFS: the channels' mean power without
/// their DC part.
fn frame_levels(
    audio: &[Vec<f32>],
    frame: usize,
    count: usize,
    job: &mut Job<'_>,
) -> Result<Vec<f64>, SpectralError> {
    let mut levels = Vec::with_capacity(count);
    for k in 0..count {
        if k.is_multiple_of(256) {
            job.report(0.9 * k as f64 / count as f64)?;
        }
        let mut power = 0.0f64;
        for channel in audio {
            let Some(x) = channel.get(k * frame..(k + 1) * frame) else {
                continue;
            };
            let (mut sum, mut square) = (0.0f64, 0.0f64);
            for v in x {
                let v = f64::from(*v);
                sum += v;
                square += v * v;
            }
            let mean = sum / frame as f64;
            power += (square / frame as f64 - mean * mean).max(0.0);
        }
        power /= audio.len().max(1) as f64;
        levels.push(10.0 * power.max(1e-16).log10());
    }
    Ok(levels)
}

/// Mean of a slice of levels.
fn mean(levels: &[f64]) -> f64 {
    levels.iter().sum::<f64>() / levels.len().max(1) as f64
}

/// The best stretch of [`MIN_FRAMES`]: its first frame and mean level.
fn best_window(
    levels: &[f64],
    usable: &[bool],
    ceiling: f64,
    job: &mut Job<'_>,
) -> Result<Option<(usize, f64)>, SpectralError> {
    let mut best: Option<(f64, usize, f64)> = None;
    let mut run = 0;
    for (last, ok) in usable.iter().enumerate() {
        if last.is_multiple_of(4096) {
            job.report(0.9 + 0.1 * last as f64 / usable.len() as f64)?;
        }
        run = if *ok { run + 1 } else { 0 };
        if run < MIN_FRAMES {
            continue;
        }
        let start = last + 1 - MIN_FRAMES;
        let window = &levels[start..=last];
        let level = mean(window);
        if level > ceiling {
            continue;
        }
        let (low, high) = window
            .iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
                (lo.min(*v), hi.max(*v))
            });
        let drift = mean(&window[..EDGE_FRAMES]) - mean(&window[MIN_FRAMES - EDGE_FRAMES..]);
        if high - low > MAX_SPREAD_DB || drift.abs() > MAX_DRIFT_DB {
            continue;
        }
        let cost = level + SPREAD_COST * (high - low);
        if best.is_none_or(|(c, _, _)| cost < c) {
            best = Some((cost, start, level));
        }
    }
    Ok(best.map(|(_, start, level)| (start, level)))
}

/// The quietest steady stretch of `audio` that holds only background noise, 0.3 to 1 s long;
/// `None` when nothing in the file is clearly quieter than the programme (steady tones, dense
/// mixes, noise alone) or when the quiet parts are digital silence or fades. Linear in the
/// length of the file.
///
/// # Errors
/// [`SpectralError::Cancelled`].
pub fn find_quiet_part(
    audio: &[Vec<f32>],
    sample_rate: f64,
    job: &mut Job<'_>,
) -> Result<Option<QuietPart>, SpectralError> {
    job.report(0.0)?;
    let frame = ((FRAME_SECONDS * sample_rate).round() as usize).max(1);
    let len = audio.iter().map(Vec::len).min().unwrap_or(0);
    let count = len / frame;
    if count < MIN_FRAMES {
        return Ok(None);
    }
    let levels = frame_levels(audio, frame, count, job)?;
    let audible = |k: usize| levels.get(k).is_none_or(|l| *l > SILENCE_DB);
    // A frame next to digital silence may hold the edge of a cut or of a fade.
    let usable: Vec<bool> = (0..count)
        .map(|k| audible(k) && audible(k + 1) && (k == 0 || audible(k - 1)))
        .collect();
    // The programme: the loud frames, without the few loudest (a knock in a noise-only file
    // is not a programme).
    let mut sorted: Vec<f64> = levels.iter().copied().filter(|l| *l > SILENCE_DB).collect();
    sorted.sort_by(f64::total_cmp);
    let Some(programme) = sorted.get(sorted.len() * 97 / 100).copied() else {
        return Ok(None);
    };
    let ceiling = programme - BELOW_PROGRAMME_DB;
    let Some((start, level)) = best_window(&levels, &usable, ceiling, job)? else {
        return Ok(None);
    };
    let mut run = 0;
    for l in &levels {
        run = if *l > SILENCE_DB && *l < level - LOWER_DB {
            run + 1
        } else {
            0
        };
        if run >= LOWER_FRAMES {
            return Ok(None);
        }
    }
    // Longer is better for the profile: grow while the neighbours sound the same.
    let near = |k: usize| {
        usable.get(k).copied().unwrap_or(false)
            && levels.get(k).is_some_and(|l| (l - level).abs() <= KEEP_DB)
    };
    let (mut first, mut end) = (start, start + MIN_FRAMES);
    loop {
        let before = end - first;
        if end - first < MAX_FRAMES && near(end) {
            end += 1;
        }
        if end - first < MAX_FRAMES && first > 0 && near(first - 1) {
            first -= 1;
        }
        if end - first == before {
            break;
        }
    }
    job.report(1.0)?;
    Ok(Some(QuietPart {
        start: first * frame,
        end: end * frame,
        level_db: mean(&levels[first..end]),
    }))
}

/// Lets `module` learn from the stretch [`find_quiet_part`] finds; `None` when the file has
/// none (the module keeps what it had learned).
///
/// # Errors
/// Cancellation, [`ModuleError::EmptyAudio`] for an empty file, and whatever the tool's
/// [`SpectralModule::learn`] returns.
pub fn learn_from_quiet_part(
    snapshot: &DocumentSnapshot,
    module: &dyn SpectralModule,
    params: &Params,
    job: &mut Job<'_>,
) -> Result<Option<(QuietPart, Learned)>, ModuleError> {
    if planar_len(&snapshot.audio) == 0 {
        return Err(ModuleError::EmptyAudio);
    }
    let rate = snapshot.sample_rate;
    let found = job
        .scoped(0.0, 0.8, |job| find_quiet_part(&snapshot.audio, rate, job))
        .map_err(ModuleError::Spectral)?;
    let Some(part) = found else {
        return Ok(None);
    };
    let audio = copy_region(&snapshot.audio, part.start, part.end - part.start);
    let learned = job.scoped(0.8, 1.0, |job| module.learn(&audio, rate, params, job))?;
    Ok(Some((part, learned)))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]
    use core::sync::atomic::AtomicBool;
    use std::sync::Arc;

    use super::*;
    use crate::random::XorShift32;
    use crate::spectral_edit::ModuleRegistry;

    const SR: f64 = 48_000.0;

    /// Tone bursts of 0.6 s, one per second, over noise of `noise(seconds)`.
    fn bursts(seconds: f64, noise: impl Fn(f64) -> f32) -> Vec<f32> {
        let mut r = XorShift32::new(17);
        (0..(seconds * SR) as usize)
            .map(|i| {
                let t = i as f64 / SR;
                let tone = if t % 1.0 < 0.6 {
                    0.3 * (core::f64::consts::TAU * 440.0 * t).sin()
                } else {
                    0.0
                };
                tone as f32 + noise(t) * r.next_bipolar()
            })
            .collect()
    }

    fn find(channels: &[Vec<f32>]) -> Option<QuietPart> {
        find_quiet_part(channels, SR, &mut Job::new()).unwrap()
    }

    #[test]
    fn the_quietest_pause_between_phrases_is_found() {
        // The pause after the third phrase is the quietest.
        let x = bursts(6.0, |t| {
            if (2.6..3.0).contains(&t) {
                0.0015
            } else {
                0.003
            }
        });
        let part = find(&[x.clone(), x]).unwrap();
        let (a, b) = part.seconds(SR);
        assert!(a >= 2.6 - 1e-9 && b <= 3.0 + 1e-9, "{a} {b}");
        assert!(b - a >= 0.3 - 1e-9, "{a} {b}");
        assert!((-65.0..-58.0).contains(&part.level_db), "{part:?}");
    }

    #[test]
    fn the_stretch_grows_to_a_second_at_most() {
        let mut x = bursts(3.0, |_| 0.003);
        let mut r = XorShift32::new(3);
        x.extend((0..(3.0 * SR) as usize).map(|_| 0.003 * r.next_bipolar()));
        let (a, b) = find(&[x]).unwrap().seconds(SR);
        assert!(b - a <= 1.0 + 1e-9 && b - a > 0.3, "{a} {b}");
    }

    #[test]
    fn a_steady_tone_or_noise_alone_has_no_quiet_part() {
        let tone: Vec<f32> = (0..(4.0 * SR) as usize)
            .map(|i| (0.5 * (core::f64::consts::TAU * 440.0 * i as f64 / SR).sin()) as f32)
            .collect();
        assert_eq!(find(&[tone]), None);
        let mut r = XorShift32::new(5);
        let noise: Vec<f32> = (0..(4.0 * SR) as usize)
            .map(|_| 0.1 * r.next_bipolar())
            .collect();
        assert_eq!(find(&[noise]), None);
        assert_eq!(find(&[]), None);
        assert_eq!(find(&[vec![0.1; 4_800]]), None, "too short");
    }

    #[test]
    fn digital_silence_is_not_noise() {
        // Pauses of zeros only: nothing to learn from.
        assert_eq!(find(&[bursts(5.0, |_| 0.0)]), None);
        // One pause with room noise among pauses of zeros: that one.
        let x = bursts(5.0, |t| if (3.6..4.0).contains(&t) { 0.003 } else { 0.0 });
        let (a, b) = find(&[x]).unwrap().seconds(SR);
        assert!(a >= 3.6 - 1e-9 && b <= 4.0 + 1e-9, "{a} {b}");
    }

    #[test]
    fn a_fade_out_is_not_noise() {
        let x: Vec<f32> = (0..(6.0 * SR) as usize)
            .map(|i| {
                let t = i as f64 / SR;
                let level = ((5.0 - t) / 3.0).clamp(0.0, 1.0);
                (0.5 * level * (core::f64::consts::TAU * 440.0 * t).sin()) as f32
            })
            .collect();
        assert_eq!(find(&[x]), None);
    }

    #[test]
    fn the_noise_tool_learns_from_the_quiet_part_and_cancel_stops_the_search() {
        let snapshot = DocumentSnapshot {
            audio: Arc::new(vec![bursts(4.0, |_| 0.003)]),
            sample_rate: SR,
            revision: 1,
        };
        let registry = ModuleRegistry::with_builtin();
        let denoise = registry.get("spectral-denoise").unwrap();
        let p = Params::defaults(denoise.params());
        let flag = AtomicBool::new(true);
        let stopped = learn_from_quiet_part(
            &snapshot,
            denoise.as_ref(),
            &p,
            &mut Job::new().with_cancel(&flag),
        );
        assert!(matches!(
            stopped,
            Err(ModuleError::Spectral(SpectralError::Cancelled))
        ));
        assert!(denoise.needs_learning(&p));
        let found =
            learn_from_quiet_part(&snapshot, denoise.as_ref(), &p, &mut Job::new()).unwrap();
        assert!(found.is_some());
        assert!(!denoise.needs_learning(&p));
    }
}
