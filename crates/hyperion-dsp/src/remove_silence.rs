//! The sound finder of Remove Silence, which behaves as in HyperION 1.x: the sounding frame ranges of
//! decoded channels.

use std::sync::atomic::{AtomicBool, Ordering};

/// Number of analysis windows between cancel checks.
const CANCEL_STRIDE: usize = 4096;

/// The four Remove Silence settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SilenceSettings {
    /// RMS below this is silence, in dB.
    pub threshold_db: f32,
    /// Shorter gaps are kept, in ms.
    pub min_silence_ms: f64,
    /// Shorter sounds are dropped, in ms.
    pub min_keep_ms: f64,
    /// Kept around every sound, in ms.
    pub pad_ms: f64,
}

impl Default for SilenceSettings {
    fn default() -> Self {
        Self {
            threshold_db: -45.0,
            min_silence_ms: 250.0,
            min_keep_ms: 60.0,
            pad_ms: 15.0,
        }
    }
}

fn frames(sample_rate: f64, ms: f64) -> usize {
    // Non-negative and finite after the max; a frame count fits usize.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let n = (sample_rate * ms.max(0.0) / 1000.0).round() as usize;
    n
}

/// Frame ranges `[start, end)` of sound inside `[from, to)`: 5 ms RMS
/// windows over at most two channels, the loudest channel deciding; then gaps shorter than
/// the minimum silence are bridged, sounds shorter than the minimum dropped, the rest padded
/// and merged. Empty when all is silent or `cancel` was set.
pub fn find_sound(
    channels: &[&[f32]],
    from: usize,
    to: usize,
    sample_rate: f64,
    settings: &SilenceSettings,
    cancel: &AtomicBool,
) -> Vec<(usize, usize)> {
    let total = channels.iter().map(|c| c.len()).min().unwrap_or(0);
    let from = from.min(total);
    let to = to.clamp(from, total);
    if to - from < 2 || sample_rate <= 0.0 {
        return Vec::new();
    }
    let window = frames(sample_rate, 5.0).max(16);
    let threshold = 10f64.powf(f64::from(settings.threshold_db.clamp(-96.0, 0.0)) / 20.0);
    let threshold_sq = threshold * threshold;
    let used = &channels[..channels.len().min(2)];

    let mut runs = Vec::new();
    let mut run_start = None;
    for (index, w) in (from..to).step_by(window).enumerate() {
        if index % CANCEL_STRIDE == 0 && cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let end = (w + window).min(to);
        // A window has at most a few thousand samples.
        #[allow(clippy::cast_precision_loss)]
        let n = (end - w) as f64;
        let loudest = used
            .iter()
            .map(|c| {
                c[w..end]
                    .iter()
                    .map(|&s| f64::from(s) * f64::from(s))
                    .sum::<f64>()
                    / n
            })
            .fold(0.0, f64::max);
        let loud = loudest > threshold_sq;
        match (loud, run_start) {
            (true, None) => run_start = Some(w),
            (false, Some(start)) => {
                runs.push((start, w));
                run_start = None;
            }
            _ => {}
        }
    }
    if let Some(start) = run_start {
        runs.push((start, to));
    }

    let min_gap = frames(sample_rate, settings.min_silence_ms);
    let min_keep = frames(sample_rate, settings.min_keep_ms);
    let pad = frames(sample_rate, settings.pad_ms);

    let mut bridged: Vec<(usize, usize)> = Vec::new();
    for r in runs {
        match bridged.last_mut() {
            Some(last) if r.0 - last.1 < min_gap => last.1 = r.1,
            _ => bridged.push(r),
        }
    }
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (start, end) in bridged.into_iter().filter(|r| r.1 - r.0 >= min_keep) {
        let r = (start.saturating_sub(pad).max(from), (end + pad).min(to));
        match out.last_mut() {
            Some(last) if r.0 <= last.1 => last.1 = last.1.max(r.1),
            _ => out.push(r),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 1000.0;

    /// One channel: `pattern` lists (seconds, loud) runs at 1 kHz.
    fn signal(pattern: &[(f64, bool)]) -> Vec<f32> {
        let mut out = Vec::new();
        for &(seconds, loud) in pattern {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let n = (seconds * RATE) as usize;
            out.extend((0..n).map(|i| {
                if loud {
                    if i % 2 == 0 { 0.5 } else { -0.5 }
                } else {
                    0.0
                }
            }));
        }
        out
    }

    fn no_cancel() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn sound_runs_are_bridged_dropped_and_padded() {
        // 1 s sound, 0.1 s gap (bridged), 1 s sound, 1 s silence, 0.03 s blip (dropped), 1 s silence.
        let ch = signal(&[
            (1.0, true),
            (0.1, false),
            (1.0, true),
            (1.0, false),
            (0.03, true),
            (1.0, false),
        ]);
        let settings = SilenceSettings::default();
        let runs = find_sound(&[&ch], 0, ch.len(), RATE, &settings, &no_cancel());
        assert_eq!(runs.len(), 1, "{runs:?}");
        let (a, b) = runs[0];
        assert_eq!(a, 0);
        // End of the second sound (2100) plus 15 ms padding, on a 16-frame window grid.
        assert!((2100..=2130).contains(&b), "{b}");
    }

    #[test]
    fn silence_and_cancel_give_nothing() {
        let quiet = signal(&[(2.0, false)]);
        let s = SilenceSettings::default();
        assert!(find_sound(&[&quiet], 0, quiet.len(), RATE, &s, &no_cancel()).is_empty());
        let loud = signal(&[(2.0, true)]);
        assert!(find_sound(&[&loud], 0, loud.len(), RATE, &s, &AtomicBool::new(true)).is_empty());
    }
}
