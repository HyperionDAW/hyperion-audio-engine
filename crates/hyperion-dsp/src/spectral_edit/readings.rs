//! What Enhance reads from a recording before it decides on a step: a steady offset, clipped
//! tops, rumble under the lowest note, the noise under a voice, how far the highs of music stand
//! over hiss, how far the phrases of a voice lie apart, and how much sound there is under a cut.
//!
//! Each reading looks for what only the fault does, so that sound without it gives a clear no: a
//! step that runs without need can only do harm.

use super::document::planar_len;
use super::level::loudness_of;
use super::noise::{analyse_frames, analyse_whole_frames, percentile};
use super::noise_level::{LevelTimes, NoiseLevel};
use super::ops::default_stft_for;
use super::stft::{EditWindow, StftLayout};
use super::utility::sample_peak;
use super::{Job, SpectralError, power_to_db};
use crate::biquad::Biquad;
use crate::meter::LoudnessMeter;
use crate::spectral::{Complex32, RealFft, symmetric_hann};

/// Shortest and longest window in which the offset is looked for, in seconds.
const OFFSET_WINDOW_S: (f64, f64) = (0.1, 0.25);
/// Fewer windows say nothing.
const OFFSET_WINDOWS: usize = 4;
/// Smaller offsets do nothing.
const LEAST_OFFSET: f64 = 5e-4;
/// A sound shorter than this has few quiet windows: they must be nearly silent then.
const SHORT_S: f64 = 3.0;
/// How many times the offset the sound in the quiet windows of a short one may be.
const SHORT_LOUDEST: f64 = 3.0;

/// The steady offset of `x`, if it has one: the same mean in nearly all of its quiet windows.
///
/// The mean of the whole is not an offset. A voice pushes the air further to one side than to
/// the other, and taking its mean off moves the pauses away from zero.
pub(super) fn steady_offset(x: &[f32], sr: f64) -> Option<f32> {
    let size = x.len() as f64 / 16.0;
    let size = size.clamp(OFFSET_WINDOW_S.0 * sr, OFFSET_WINDOW_S.1 * sr) as usize;
    if size == 0 || x.len() / size < OFFSET_WINDOWS {
        return None;
    }
    let turn = core::f64::consts::TAU / size as f64;
    let window: Vec<f64> = (0..size)
        .map(|i| 0.5 - 0.5 * (turn * (i as f64 + 0.5)).cos())
        .collect();
    let weight: f64 = window.iter().sum();
    // How loud the sound in each window is, and its mean.
    let mut windows: Vec<(f64, f64)> = x
        .chunks_exact(size)
        .map(|part| {
            let sum: f64 = part
                .iter()
                .zip(&window)
                .map(|(v, w)| f64::from(*v) * w)
                .sum();
            let mean = sum / weight;
            let power: f64 = part.iter().map(|v| (f64::from(*v) - mean).powi(2)).sum();
            ((power / size as f64).sqrt(), mean)
        })
        .collect();
    windows.sort_by(|a, b| a.0.total_cmp(&b.0));
    windows.truncate(windows.len().div_ceil(4).max(OFFSET_WINDOWS));
    let loudest = windows.last()?.0;
    let mut means: Vec<f64> = windows.iter().map(|w| w.1).collect();
    means.sort_by(f64::total_cmp);
    let offset = 0.5 * (means[(means.len() - 1) / 2] + means[means.len() / 2]);
    let same = means
        .iter()
        .filter(|m| (*m - offset).abs() <= 0.5 * offset.abs())
        .count();
    let quiet = x.len() as f64 >= SHORT_S * sr || loudest <= SHORT_LOUDEST * offset.abs();
    (offset.abs() >= LEAST_OFFSET && 5 * same >= 4 * means.len() && quiet).then_some(offset as f32)
}

/// Clipped tops, over all channels: runs of three or more samples at 99.9 % of the peak that end
/// in a corner (0 when the peak is under 0.05). Low notes, limited masters and soft clippers have
/// flat tops too, but theirs are round.
pub(super) fn clipped_runs(audio: &[Vec<f32>]) -> usize {
    let peak = sample_peak(audio);
    if peak <= 0.05 {
        return 0;
    }
    let level = 0.999 * peak;
    let mut runs = 0;
    for x in audio {
        let mut start = 0;
        while let Some(to) = x[start..].iter().position(|v| v.abs() >= level) {
            start += to;
            let len = x[start..].iter().take_while(|v| v.abs() >= level).count();
            let end = start + len;
            if len >= 3 && start > 0 && end < x.len() && has_corner(&x[start - 1..=end], peak) {
                runs += 1;
            }
            start = end;
        }
    }
    runs
}

/// Whether a run at the peak ends in a corner. `around` is the run with its neighbours.
fn has_corner(around: &[f32], peak: f32) -> bool {
    let sign = around[1].signum();
    let [before, first] = [0, 1].map(|i| sign * around[i]);
    let [last, after] = [2, 1].map(|i| sign * around[around.len() - i]);
    let run = &around[1..around.len() - 1];
    let (low, high) = run
        .iter()
        .map(|v| sign * v)
        .fold((f32::MAX, f32::MIN), |(l, h), v| (l.min(v), h.max(v)));
    // From the edge of a round top as wide as the run to the next sample it falls by this much.
    let half = 0.5 * run.len() as f32;
    let least = 1e-5 * peak;
    let round = (high - low).max(least) * (((half + 1.0) / half).powi(2) - 1.0) + least;
    (first - before).max(last - after) > 4.0 * round
}

/// Repaired places per minute and channel in the busiest half minute. Changes less than 2 ms
/// apart are one place. A place that changes too little to be heard next to the sound around it
/// does not count: clicks nobody hears are no reason for a repair. A sound shorter than 10 s counts
/// as one of 10 s, so that one hard attack in a clean loop of a bar is no reason either.
pub(super) fn busiest_rate(before: &[Vec<f32>], after: &[Vec<f32>], sr: f64) -> f64 {
    /// Smallest change that is heard, over the level of the sound 20 ms around it.
    const HEARD: f32 = 0.018;
    let (apart, around) = ((0.002 * sr) as usize, (0.02 * sr) as usize);
    let mut places = Vec::new();
    for (x, y) in before.iter().zip(after) {
        // First and last sample of each place and its largest change.
        let mut changed: Vec<(usize, usize, f32)> = Vec::new();
        for (i, (a, b)) in x.iter().zip(y).enumerate().filter(|(_, (a, b))| a != b) {
            let by = (a - b).abs();
            match changed.last_mut() {
                Some((_, to, most)) if i <= *to + apart => (*to, *most) = (i, most.max(by)),
                _ => changed.push((i, i, by)),
            }
        }
        places.extend(changed.iter().filter_map(|&(from, to, most)| {
            let near = &x[from.saturating_sub(around)..(to + around).min(x.len())];
            let power = near.iter().map(|v| v * v).sum::<f32>() / near.len().max(1) as f32;
            (most >= HEARD * power.sqrt()).then_some(from)
        }));
    }
    places.sort_unstable();
    let span = (30.0 * sr) as usize;
    let (mut from, mut most) = (0, 0);
    for (k, at) in places.iter().enumerate() {
        while places[from] + span < *at {
            from += 1;
        }
        most = most.max(k + 1 - from);
    }
    let seconds = (planar_len(before) as f64 / sr).clamp(10.0, 30.0);
    60.0 * most as f64 / seconds / before.len().max(1) as f64
}

/// How loud the steady sound in `band` (Hz) is against the whole recording, in dB: the level the
/// band keeps for four fifths of the first 30 s of `mono`. Notes and drums leave the band empty
/// between them, rumble does not. -200 for silence.
pub(super) fn steady_low(mono: &[f32], sr: f64, band: (f64, f64)) -> Result<f32, SpectralError> {
    let size = ((0.5 * sr) as usize).next_multiple_of(2).max(2);
    let mut fft = RealFft::new(size)?;
    let mut window = vec![0.0; size];
    symmetric_hann(&mut window);
    let energy: f32 = window.iter().map(|w| w * w).sum();
    let mut bins = vec![Complex32::default(); fft.bins()];
    let bin_of = |hz: f64| ((hz * size as f64 / sr).ceil() as usize).min(bins.len());
    let band = bin_of(band.0)..bin_of(band.1);
    let x = &mono[..mono.len().min((30.0 * sr) as usize)];
    let (mut low, mut whole) = (Vec::new(), 0.0f64);
    for start in (0..x.len()).step_by(size / 2) {
        if start > 0 && start + size > x.len() {
            break;
        }
        let part = &x[start..x.len().min(start + size)];
        let power = part.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / size as f64;
        // Digital silence says nothing.
        if power <= 1e-9 {
            continue;
        }
        let cut: Vec<f32> = part.iter().zip(&window).map(|(v, w)| v * w).collect();
        fft.forward(&cut, &mut bins);
        let sum: f32 = bins[band.clone()].iter().map(Complex32::norm_sqr).sum();
        low.push(2.0 * sum / (energy * size as f32));
        whole += power;
    }
    let mean = (whole / low.len().max(1) as f64) as f32;
    Ok(if low.is_empty() {
        -200.0
    } else {
        power_to_db(percentile(&mut low, 20) / mean, -200.0)
    })
}

/// The first two minutes of the first two channels.
fn beginning(audio: &[Vec<f32>], sr: f64) -> Vec<Vec<f32>> {
    let n = planar_len(audio).min((120.0 * sr) as usize);
    audio.iter().take(2).map(|c| c[..n].to_vec()).collect()
}

/// The usual spectrum of the noise under `audio`, as the de-noisers read it.
fn noise_under(
    audio: &[Vec<f32>],
    sr: f64,
    layout: &StftLayout,
    job: &Job<'_>,
) -> Result<Vec<f32>, SpectralError> {
    let times = LevelTimes::new(1.5, 0.85);
    let level = NoiseLevel::read(audio, sr, layout, times, &mut job.silent())?;
    Ok(level.mean())
}

/// How far a voice stands over the noise under it, in dB of loudness (noise under 100 Hz is not
/// counted). `None` when nothing can be heard.
pub(super) fn voice_over_noise(
    audio: &[Vec<f32>],
    sr: f64,
    job: &Job<'_>,
) -> Result<Option<f32>, SpectralError> {
    let audio = beginning(audio, sr);
    let Some((loudness, _)) = loudness_of(&audio, sr) else {
        return Ok(None);
    };
    let layout = default_stft_for(sr, 0);
    let (shelf, high_pass) = LoudnessMeter::k_weighting(sr);
    let heard: f64 = noise_under(&audio, sr, &layout, job)?
        .iter()
        .enumerate()
        .map(|(b, power)| (layout.bin_hz(b, sr), f64::from(*power)))
        .filter(|(hz, _)| *hz >= 100.0)
        .map(|(hz, power)| {
            let gain = shelf.magnitude_at(sr, hz) * high_pass.magnitude_at(sr, hz);
            power * gain * gain
        })
        .sum();
    // Both halves of the spectrum of Hann frames, all channels together.
    let size = layout.size() as f64;
    let power = heard * 2.0 * audio.len() as f64 / (0.375 * size * size);
    let noise = -0.691 + 10.0 * power.max(1e-20).log10();
    Ok(Some(loudness - noise as f32))
}

/// How far music stands over the hiss under it at 4 to 8 kHz, in dB: high where the hiss lies
/// under loud highs, low where the highs themselves would go with it.
pub(super) fn highs_over_hiss(
    audio: &[Vec<f32>],
    sr: f64,
    job: &Job<'_>,
) -> Result<f32, SpectralError> {
    let audio = beginning(audio, sr);
    let layout = default_stft_for(sr, 1);
    let bin_of = |hz: f64| ((hz / layout.bin_hz(1, sr)).ceil() as usize).min(layout.bins());
    let band = bin_of(4000.0)..bin_of(8000.0);
    let hiss = noise_under(&audio, sr, &layout, job)?;
    let hiss: f64 = hiss[band.clone()].iter().map(|p| f64::from(*p)).sum();
    let (mut sum, mut frames) = (0.0f64, 0usize);
    analyse_frames(&audio, usize::MAX, &layout, job, |_, x| {
        let power = x[band.clone()].iter().map(|v| f64::from(v.norm_sqr()));
        sum += power.sum::<f64>();
        frames += 1;
    })?;
    let over = sum / frames.max(1) as f64 / hiss.max(1e-20) - 1.0;
    Ok(10.0 * over.max(1e-3).log10() as f32)
}

/// How loud the phrases of a voice are.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Phrases {
    /// The level of the talk without its pauses, dBFS RMS.
    pub(super) level: f32,
    /// How far the loud phrases lie over the quiet ones, dB.
    pub(super) spread: f32,
}

/// Reads the phrases of a voice; `None` when there are too few.
pub(super) fn phrases(audio: &[Vec<f32>], sr: f64) -> Option<Phrases> {
    // Powers of pieces of 0.05 s: as they are (mean of the channels) and as they are heard (sum).
    let piece = ((0.05 * sr) as usize).max(1);
    let pieces = planar_len(audio) / piece;
    let (mut plain, mut heard) = (vec![0.0f64; pieces], vec![0.0f64; pieces]);
    let (shelf, high_pass) = LoudnessMeter::k_weighting(sr);
    for channel in audio {
        let (mut shelf, mut high_pass) = (Biquad::new(shelf), Biquad::new(high_pass));
        for ((x, p), h) in channel.chunks_exact(piece).zip(&mut plain).zip(&mut heard) {
            for v in x {
                let v = f64::from(*v);
                *p += v * v / (piece * audio.len()) as f64;
                *h += high_pass.process_f64(shelf.process_f64(v)).powi(2) / piece as f64;
            }
        }
    }
    let at = |v: &[f64], part: f64| v[(part * (v.len() - 1) as f64) as usize];
    let db = |power: f64| 10.0 * power.max(1e-20).log10();

    // The level: blocks of 0.4 s within 20 dB of the loud ones.
    let blocks: Vec<f64> = plain
        .windows(8)
        .step_by(2)
        .map(|b| b.iter().sum::<f64>() / 8.0)
        .collect();
    let mut sorted = blocks.clone();
    sorted.sort_by(f64::total_cmp);
    if sorted.is_empty() {
        return None;
    }
    let least = 0.01 * at(&sorted, 0.9);
    let (sum, count) = mean_over(&blocks, least);
    let level = db(sum / count.max(1) as f64) as f32;

    // The phrases: 1.5 s each, by the blocks of 0.1 s with a voice in them.
    let blocks: Vec<f64> = heard.windows(2).map(|b| 0.5 * (b[0] + b[1])).collect();
    let mut sorted = blocks.clone();
    sorted.sort_by(f64::total_cmp);
    let least = (at(&sorted, 0.95) * 10f64.powf(-2.5)).max(10f64.powf(-6.9309));
    let size = blocks.len().min(30);
    let mut loudness: Vec<f64> = blocks
        .windows(size)
        .filter_map(|b| {
            let (sum, count) = mean_over(b, least);
            (5 * count >= 2 * size).then(|| db(sum / count as f64))
        })
        .collect();
    loudness.sort_by(f64::total_cmp);
    (loudness.len() >= 3).then(|| Phrases {
        level,
        spread: (at(&loudness, 0.9) - at(&loudness, 0.1)) as f32,
    })
}

/// Sum and number of the powers above `least`.
fn mean_over(powers: &[f64], least: f64) -> (f64, usize) {
    powers
        .iter()
        .filter(|p| **p > least)
        .fold((0.0, 0), |(sum, count), p| (sum + p, count + 1))
}

/// How much sound there is just under a cut at `cut` Hz in the first 30 s: the power per Hz of
/// its last third octave against that of 1 to 3 kHz, in dB. Little: the sound ends there by
/// itself, or what the cut took cannot be told from what is left.
pub(super) fn level_under(
    audio: &[Vec<f32>],
    sr: f64,
    cut: f64,
    job: &Job<'_>,
) -> Result<f32, SpectralError> {
    let layout = StftLayout::for_resolution(12, 4, EditWindow::Hann);
    let bin_of = |hz: f64| ((hz / layout.bin_hz(1, sr)).ceil() as usize).min(layout.bins() - 1);
    let bands = [(0.77 * cut, 0.97 * cut), (1000.0, 3000.0)]
        .map(|(from, to)| bin_of(from)..bin_of(to).max(bin_of(from) + 1));
    let mut sums = [0.0f64; 2];
    analyse_whole_frames(audio, (30.0 * sr) as usize, &layout, job, |_, x| {
        for (sum, band) in sums.iter_mut().zip(&bands) {
            let power = x[band.clone()].iter().map(|v| f64::from(v.norm_sqr()));
            *sum += power.sum::<f64>() / band.len() as f64;
        }
    })?;
    Ok((10.0 * (sums[0].max(1e-20) / sums[1].max(1e-20)).log10()) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::random::XorShift32;

    const SR: f64 = 48_000.0;

    /// `seconds` of the sound `at` a time.
    fn sound(seconds: f64, mut at: impl FnMut(f64) -> f64) -> Vec<f32> {
        (0..(seconds * SR) as usize)
            .map(|i| at(i as f64 / SR) as f32)
            .collect()
    }

    fn sine(hz: f64, t: f64) -> f64 {
        (core::f64::consts::TAU * hz * t).sin()
    }

    /// A voice-like sound: pulses that push further up than down, their pitch gliding between
    /// 121 and 159 Hz, in phrases of 1.4 s with a pause of 0.6 s. Its mean is not zero.
    fn lopsided_talk(seconds: f64) -> Vec<f32> {
        sound(seconds, |t| {
            let syllable = (core::f64::consts::PI * (4.0 * t).fract()).sin();
            let phrase = if t % 2.0 < 1.4 { syllable } else { 0.0 };
            let turns = 140.0 * t - 10.0 * (core::f64::consts::TAU * 0.3 * t).cos();
            0.4 * phrase * (sine(1.0, turns).max(0.0).powi(4) - 0.1)
        })
    }

    fn noise(x: &mut [f32], level: f32, seed: u32) {
        let mut r = XorShift32::new(seed);
        x.iter_mut().for_each(|v| *v += level * r.next_bipolar());
    }

    #[test]
    fn an_offset_is_told_from_a_lopsided_voice() {
        for seconds in [2.0, 8.0] {
            let mut x = lopsided_talk(seconds);
            let mean = x.iter().sum::<f32>() / x.len() as f32;
            assert!(mean > 0.01, "{mean}");
            assert_eq!(steady_offset(&x, SR), None, "{seconds} s of talk");
            x.iter_mut().for_each(|v| *v -= 0.05);
            let offset = steady_offset(&x, SR).unwrap();
            assert!((offset + 0.05).abs() < 0.002, "{seconds} s: {offset}");
        }
        assert_eq!(steady_offset(&vec![0.3; 48_000], SR), Some(0.3));
        assert_eq!(steady_offset(&vec![0.0; 48_000], SR), None);
        assert_eq!(steady_offset(&vec![0.3; 9_000], SR), None, "too short");
        assert_eq!(steady_offset(&[], SR), None);
    }

    #[test]
    fn clipped_tops_have_corners_and_round_tops_have_none() {
        let tone = sound(1.0, |t| 0.9 * sine(380.0, t));
        assert_eq!(clipped_runs(std::slice::from_ref(&tone)), 0);
        let clipped = tone.iter().map(|v| v.clamp(-0.5, 0.5)).collect();
        assert!(clipped_runs(&[clipped]) > 700);
        // Many samples of a low note lie at its peak.
        let bass = sound(1.0, |t| 0.8 * sine(30.0, t));
        assert_eq!(clipped_runs(&[bass]), 0);
        let soft = sound(1.0, |t| 0.8 * (4.0 * sine(55.0, t)).tanh());
        assert_eq!(clipped_runs(&[soft]), 0);
        assert_eq!(
            clipped_runs(&[vec![0.01; 100]]),
            0,
            "too quiet to be clipped"
        );
        assert_eq!(clipped_runs(&[vec![0.5; 100]]), 0, "nothing but a constant");
        assert_eq!(clipped_runs(&[]), 0);
    }

    #[test]
    fn the_busiest_half_minute_counts() {
        let before = vec![vec![0.0f32; 60 * 1000]; 2];
        let mut after = before.clone();
        // Ten places of two changes in the second half of the first channel.
        for k in 0..10 {
            after[0][40_000 + 500 * k] = 1.0;
            after[0][40_001 + 500 * k] = -1.0;
        }
        assert_eq!(busiest_rate(&before, &after, 1000.0), 10.0);
        assert_eq!(busiest_rate(&before, &before, 1000.0), 0.0);
        assert_eq!(busiest_rate(&[], &[], 1000.0), 0.0);
        // Next to a loud sound a small change is not heard.
        let loud = vec![vec![1.0f32; 60 * 1000]];
        let mut after = loud.clone();
        after[0][20_000] = 0.99;
        assert_eq!(busiest_rate(&loud, &after, 1000.0), 0.0);
        after[0][30_000] = 0.9;
        assert_eq!(busiest_rate(&loud, &after, 1000.0), 2.0);
        // Three places in a loop of 2 s are 18 a minute, not 90.
        let short = vec![vec![0.0f32; 2 * 1000]];
        let mut after = short.clone();
        for at in [100, 700, 1_300] {
            after[0][at] = 1.0;
        }
        assert_eq!(busiest_rate(&short, &after, 1000.0), 18.0);
    }

    #[test]
    fn rumble_lasts_and_drums_do_not() {
        let drums =
            |t: f64| (-9.0 * (t % 0.5)).exp() * sine(24.0 + 30.0 * (-20.0 * (t % 0.5)).exp(), t);
        let clean = steady_low(&sound(6.0, |t| 0.5 * drums(t)), SR, (5.0, 28.0)).unwrap();
        let rumble = |t: f64| 0.05 * (sine(17.0, t) + sine(22.3, t) + sine(26.1, t));
        let with = steady_low(&sound(6.0, |t| 0.5 * drums(t) + rumble(t)), SR, (5.0, 28.0));
        assert!(with.unwrap() > -17.0 && clean < -20.0, "{with:?} {clean}");
        assert_eq!(steady_low(&vec![0.0; 48_000], SR, (5.0, 28.0)), Ok(-200.0));
        assert_eq!(steady_low(&[], SR, (5.0, 28.0)), Ok(-200.0));
    }

    #[test]
    fn the_noise_under_a_voice_is_read_in_loudness() {
        let read = |x: Vec<f32>| voice_over_noise(&[x], SR, &Job::new()).unwrap();
        let mut talk = lopsided_talk(8.0);
        assert!(read(talk.clone()).unwrap() > 60.0);
        let loud = loudness_of(std::slice::from_ref(&talk), SR).unwrap().0;
        let mut hiss = vec![0.0; talk.len()];
        noise(&mut hiss, 0.01, 5);
        let quiet = loudness_of(std::slice::from_ref(&hiss), SR).unwrap().0;
        noise(&mut talk, 0.01, 5);
        let over = read(talk).unwrap();
        assert!((over - (loud - quiet)).abs() < 2.0, "{over} {loud} {quiet}");
        assert_eq!(read(vec![0.0; 96_000]), None);
    }

    #[test]
    fn highs_stand_over_hiss_as_far_as_they_are_louder() {
        let mut r = XorShift32::new(4);
        // A short hit of bright noise every second.
        let hits = sound(8.0, |t| {
            0.3 * (-40.0 * (t % 1.0)).exp() * f64::from(r.next_bipolar())
        });
        let over = |level: f32| {
            let mut x = hits.clone();
            noise(&mut x, level, 6);
            highs_over_hiss(&[x], SR, &Job::new()).unwrap()
        };
        let (little, much) = (over(0.003), over(0.03));
        // Ten times the hiss is 20 dB.
        assert!((little - much - 20.0).abs() < 3.0, "{little} {much}");
    }

    #[test]
    fn phrases_of_uneven_loudness_lie_apart() {
        let talk = lopsided_talk(16.0);
        let even = phrases(std::slice::from_ref(&talk), SR).unwrap();
        assert!(even.spread < 3.0, "{even:?}");
        let steps = [1.0f32, 0.35, 1.4, 0.5];
        let uneven = talk.iter().enumerate();
        let uneven = uneven.map(|(i, v)| v * steps[i / 96_000 % 4]).collect();
        let uneven = phrases(&[uneven], SR).unwrap();
        assert!(uneven.spread > 7.0, "{uneven:?}");
        assert_eq!(phrases(&[vec![0.0; 96_000]], SR), None);
        assert_eq!(phrases(&[], SR), None);
    }

    #[test]
    fn little_sound_under_a_cut_is_seen() {
        let mut x = vec![0.0; 96_000];
        noise(&mut x, 0.1, 8);
        let white = level_under(&[x], SR, 8000.0, &Job::new()).unwrap();
        assert!(white.abs() < 1.0, "{white}");
        let dull = sound(2.0, |t| 0.3 * sine(1500.0, t) + 0.001 * sine(7000.0, t));
        let dull = level_under(&[dull], SR, 8000.0, &Job::new()).unwrap();
        assert!(dull < -40.0, "{dull}");
    }
}
