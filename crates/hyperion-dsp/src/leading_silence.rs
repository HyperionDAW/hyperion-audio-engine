//! Where the sound of a clip's file starts: the search behind "Cut Silence at Start" of the
//! arrangement's clip menu (the old `applyAutomaticOneShotTrim`).
//!
//! The search follows the clip's own loudness: anything 50 dB under the loudest sample of the
//! played part is quiet, the sound starts where 0.35 ms in a row are louder, and 1.5 ms before
//! that are kept so the attack is not cut.

/// The quiet level against the played part's peak: 50 dB under it.
const QUIET_RATIO: f32 = 0.003_162_3;
/// The quietest level that counts as sound at all.
const QUIET_FLOOR: f32 = 1.0e-5;
/// A peak at or below this is a silent clip: nothing to look for.
const SILENT_PEAK: f32 = 1.0e-6;
/// How long the level must stay up to count as the start of the sound, seconds.
const CONFIRM_SECONDS: f64 = 0.000_35;
/// The most frames that confirmation takes, whatever the rate.
const CONFIRM_MAX_FRAMES: usize = 64;
/// Kept before the sound so its attack stays whole, seconds.
const PREROLL_SECONDS: f64 = 0.0015;
/// The shortest part worth searching, frames.
const MIN_FRAMES: usize = 32;

/// The frame where the sound of `channels[..][from..to]` starts, 1.5 ms before its first
/// confirmed rise above the quiet level; `None` when it starts at `from` already, when the
/// part is silent or too short.
#[must_use]
pub fn sound_start(channels: &[Vec<f32>], from: usize, to: usize, rate: f64) -> Option<usize> {
    let to = channels.iter().map(Vec::len).min()?.min(to);
    if to <= from || to - from < MIN_FRAMES || rate.is_nan() || rate <= 0.0 {
        return None;
    }
    let level = |frame: usize| {
        channels
            .iter()
            .map(|c| c[frame].abs())
            .fold(0.0_f32, f32::max)
    };
    let peak = (from..to).map(level).fold(0.0_f32, f32::max);
    if peak <= SILENT_PEAK {
        return None;
    }
    let quiet = (peak * QUIET_RATIO).max(QUIET_FLOOR);
    let confirm = frames(CONFIRM_SECONDS, rate).clamp(1, CONFIRM_MAX_FRAMES);
    let mut loud = 0;
    let mut first = None;
    for frame in from..to {
        if level(frame) >= quiet {
            loud += 1;
            if loud >= confirm {
                first = Some(frame + 1 - confirm);
                break;
            }
        } else {
            loud = 0;
        }
    }
    let first = first.filter(|&f| f > from)?;
    let start = first - frames(PREROLL_SECONDS, rate).min(first - from);
    (start > from).then_some(start)
}

/// `seconds` at `rate`, rounded, in frames.
#[must_use]
pub fn frames(seconds: f64, rate: f64) -> usize {
    // A short time at an audio rate: far inside the usize range.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let n = (seconds * rate).round().max(0.0) as usize;
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sound_starts_a_little_before_its_first_loud_run() {
        let rate = 48_000.0;
        // 0.1 s of hiss 70 dB down, then a full-scale tone.
        let mut left = vec![0.000_3_f32; 4800];
        left.extend((0..4800).map(|i| if i % 2 == 0 { 1.0 } else { -1.0 }));
        let right = vec![0.0_f32; left.len()];
        let channels = vec![left, right];
        let start = sound_start(&channels, 0, 9600, rate).expect("a quiet start");
        // 1.5 ms (72 frames) before the tone.
        assert_eq!(start, 4800 - 72);
        // From inside the tone there is nothing to cut; a silent part has no sound at all.
        assert_eq!(sound_start(&channels, 4800, 9600, rate), None);
        assert_eq!(sound_start(&[vec![0.0; 9600]], 0, 9600, rate), None);
        // A single loud click shorter than the confirmation is not the start.
        let mut clicky = vec![0.0_f32; 9600];
        clicky[100] = 1.0;
        clicky[5000..].fill(0.5);
        assert_eq!(sound_start(&[clicky], 0, 9600, rate), Some(5000 - 72));
    }
}
