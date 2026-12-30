//! Hit detection for audio quantize (new in 2.0): the frames where the hits of a clip
//! range start, for the arrangement's "Quantize audio to grid…", which
//! puts a warp marker on each hit and moves it to the grid.
//!
//! The coarse search is the public onset detector behind the Groove match
//! ([`hyperion_dsp::onset_detect::detect_onsets`], ~5.8 ms hops). Each coarse hit is then placed
//! on the sample where its attack starts: the loudest sample near it sets a level, and the hit
//! starts at the earliest sample from which the signal stays above a fifth of that level
//! without a gap longer than half a millisecond. On clicks and drum hits that is within a few
//! samples of the true start, where the hop grid alone is up to two hops off.
//!
//! Not real-time: call it on a worker thread (it allocates).

use core::ops::Range;

/// One hit found by [`clip_hits`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hit {
    /// Frame where the hit's attack starts, counted from the first frame of the channels
    /// passed in (source frames of the clip, not the range).
    pub frame: usize,
    /// Peak level of the hit in dBFS (the loudest sample of either channel near the start).
    pub peak_db: f32,
}

/// Fraction of the hit's peak the attack must reach to count as started.
const START_LEVEL: f32 = 0.2;
/// Longest quiet gap (seconds) inside an attack that still belongs to it.
const MAX_GAP_SECONDS: f64 = 0.0005;

/// The hits in `range` of `channels` (one slice per channel, the same length) at
/// `sample_rate`, in time order. Frames are counted from the first frame of `channels`; hits
/// whose start falls outside `range` are left out. A range shorter than about 25 ms, an empty
/// channel list or a rate of 0 give no hits.
#[must_use]
pub fn clip_hits(channels: &[&[f32]], sample_rate: f64, range: Range<usize>) -> Vec<Hit> {
    let frames = channels.iter().map(|c| c.len()).min().unwrap_or(0);
    let range = range.start.min(frames)..range.end.min(frames);
    if channels.is_empty() || sample_rate <= 0.0 || !sample_rate.is_finite() || range.is_empty() {
        return Vec::new();
    }
    let views: Vec<&[f32]> = channels.iter().map(|c| &c[range.clone()]).collect();
    let coarse = hyperion_dsp::onset_detect::detect_onsets(&views, sample_rate);
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a few hundred frames"
    )]
    let hop = ((sample_rate * 0.0058).round() as usize).max(64);
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a few dozen frames"
    )]
    let max_gap = ((sample_rate * MAX_GAP_SECONDS).round() as usize).max(1);
    let level = |frame: usize| views.iter().map(|c| c[frame].abs()).fold(0.0f32, f32::max);
    let len = range.len();
    let mut hits: Vec<Hit> = Vec::with_capacity(coarse.len());
    for seconds in coarse {
        if !(seconds.is_finite() && seconds >= 0.0) {
            continue;
        }
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a frame inside the range"
        )]
        let at = (seconds * sample_rate).round() as usize;
        // The search window: two hops either side, never back into the hit before.
        let floor = hits
            .last()
            .map_or(0, |h| h.frame - range.start + max_gap + 1);
        let first = at.saturating_sub(2 * hop).max(floor);
        let last = (at + 2 * hop).min(len);
        if first >= last {
            continue;
        }
        let (peak_at, peak) =
            (first..last)
                .map(|f| (f, level(f)))
                .fold(
                    (first, 0.0f32),
                    |best, cur| if cur.1 > best.1 { cur } else { best },
                );
        if peak <= 0.0 {
            continue;
        }
        let threshold = peak * START_LEVEL;
        let mut start = peak_at;
        let mut frame = peak_at;
        while frame > first {
            frame -= 1;
            if level(frame) >= threshold {
                start = frame;
            } else if start - frame > max_gap {
                break;
            }
        }
        hits.push(Hit {
            frame: range.start + start,
            peak_db: 20.0 * peak.log10(),
        });
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A click: 1 ms of a decaying 3 kHz burst at `gain`.
    fn click(signal: &mut [f32], at: usize, rate: f64, gain: f32) {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "test lengths"
        )]
        let len = (rate * 0.004) as usize;
        for i in 0..len.min(signal.len().saturating_sub(at)) {
            #[allow(clippy::cast_precision_loss, reason = "test frames")]
            let t = i as f64 / rate;
            #[allow(clippy::cast_possible_truncation, reason = "test signal")]
            let v = ((2.0 * core::f64::consts::PI * 3000.0 * t + 0.3).sin() * (-t / 0.001).exp())
                as f32;
            signal[at + i] += gain * v;
        }
    }

    /// Synthetic clicks (some 15 ms late against a 120 BPM grid, one quiet) are each
    /// found once, within 2 ms of where they start; the range limits what is returned and
    /// frames count from the clip's first frame.
    #[test]
    fn hits_found_within_2_ms_on_synthetic_clicks() {
        let rate = 44_100.0;
        let beat = 22_050usize;
        let late = 662usize; // 15 ms
        let mut left = vec![0.0f32; beat * 10];
        let mut right = vec![0.0f32; beat * 10];
        let starts: Vec<usize> = (1..9)
            .map(|b| b * beat + if b % 2 == 0 { late } else { 0 })
            .collect();
        for (i, &at) in starts.iter().enumerate() {
            let gain = if i == 3 { 0.1 } else { 0.8 };
            click(&mut left, at, rate, gain);
            click(&mut right, at, rate, gain * 0.5);
        }
        let channels: [&[f32]; 2] = [&left, &right];
        let tolerance = 88; // 2 ms at 44.1 kHz

        let hits = clip_hits(&channels, rate, 0..left.len());
        assert_eq!(hits.len(), starts.len(), "{hits:?}");
        for (hit, &at) in hits.iter().zip(&starts) {
            assert!(
                hit.frame.abs_diff(at) <= tolerance,
                "hit at {} for a click at {at}",
                hit.frame
            );
        }
        assert!(
            hits[3].peak_db < hits[2].peak_db - 10.0,
            "the quiet click reads quieter"
        );

        // A range over beats 3..6 returns those three hits, still in clip frames.
        let range = 3 * beat - 2000..6 * beat + late + 2000;
        let inside = clip_hits(&channels, rate, range.clone());
        let expected: Vec<usize> = starts
            .iter()
            .copied()
            .filter(|at| range.contains(at))
            .collect();
        assert_eq!(inside.len(), expected.len(), "{inside:?}");
        for (hit, at) in inside.iter().zip(&expected) {
            assert!(
                hit.frame.abs_diff(*at) <= tolerance,
                "{} vs {at}",
                hit.frame
            );
        }

        assert!(clip_hits(&channels, 0.0, 0..left.len()).is_empty());
        assert!(clip_hits(&[], rate, 0..10).is_empty());
        assert!(clip_hits(&channels, rate, 5..5).is_empty());
    }
}
