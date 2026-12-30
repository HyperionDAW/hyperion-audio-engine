//! Declick of streaming underruns: a streamed clip whose audio is not loaded in time plays
//! silence for the missing frames; [`UnderrunDeclick`] keeps that gap from clicking.
//!
//! * Into the gap: the last real sample of each channel falls linearly to zero over
//!   [`UNDERRUN_FADE_FRAMES`] frames (the gap's own frames carry the decay, so no real audio
//!   is changed and nothing has to be known ahead).
//! * Out of the gap: the first real frames that arrive after it rise from zero over
//!   [`UNDERRUN_FADE_FRAMES`] frames.
//!
//! Frames behind the first missing one in a read count as the gap even when some of them were
//! loaded (the streamer only says where the final frames end), so audio never starts again
//! without its fade-in. The state follows source positions, so reads that overlap (the
//! interpolating renderer reads a few frames twice) or are split differently shape the same
//! frames the same way. A read far from the last one (a locate) starts no decay.

use hyperion_core::AudioViewMut;

use super::ReadStatus;

/// Length of each ramp around an underrun gap, in source frames (2 ms at 48 kHz, like the
/// engine's 96-frame recovery fade after a dropout).
pub const UNDERRUN_FADE_FRAMES: usize = 96;

/// Channels whose last sample decays into a gap; further channels are silent in it.
const MAX_CHANNELS: usize = 8;

/// A read at most this many frames away from the last real frame continues it (the
/// interpolating renderer reads one frame behind and two ahead of what it plays).
const CONTIGUOUS_SLACK: i64 = 4;

#[allow(clippy::cast_precision_loss, reason = "a small constant")]
const FADE: f32 = UNDERRUN_FADE_FRAMES as f32;

#[allow(clippy::cast_possible_wrap, reason = "a small constant")]
const FADE_I64: i64 = UNDERRUN_FADE_FRAMES as i64;

/// Underrun declick state of one streamed reader. Real-time safe: plain data, no allocation.
#[derive(Debug, Clone)]
pub struct UnderrunDeclick {
    /// Source position of the last real frame read, `None` before the first one.
    tail_position: Option<i64>,
    /// That frame's samples.
    tail: [f32; MAX_CHANNELS],
    /// The current gap's decay: its first position and the values it falls from.
    decay: Option<(i64, [f32; MAX_CHANNELS])>,
    /// Real frames from this position on fade in (they follow a gap).
    fade_in_from: Option<i64>,
    /// The last read ended in a gap.
    in_gap: bool,
}

impl Default for UnderrunDeclick {
    fn default() -> Self {
        Self::new()
    }
}

impl UnderrunDeclick {
    /// No gap seen yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            tail_position: None,
            tail: [0.0; MAX_CHANNELS],
            decay: None,
            fade_in_from: None,
            in_gap: false,
        }
    }

    /// Shapes `out`, just read from source frame `position` with `status`: fades the real
    /// frames that follow a gap in, and fills the gap (frames from `status.valid_frames` on,
    /// when `status.underrun`) with the decay of the last real sample. Real-time safe.
    pub fn process(&mut self, position: i64, out: &mut AudioViewMut<'_>, status: ReadStatus) {
        let frames = out.frames();
        if frames == 0 {
            return;
        }
        let valid = if status.underrun {
            status.valid_frames.min(frames)
        } else {
            frames
        };
        let end = position.saturating_add(to_i64(frames));

        // Real audio arrives after a gap: it fades in from where this read starts.
        if valid > 0 && self.in_gap {
            self.fade_in_from = Some(position);
            self.in_gap = false;
        }
        // A fade-in this read does not reach (finished, or a jump back) is over.
        if let Some(from) = self.fade_in_from
            && (position >= from.saturating_add(FADE_I64) || end <= from)
        {
            self.fade_in_from = None;
        }
        if let Some(from) = self.fade_in_from {
            for samples in out.channels_mut() {
                for (i, s) in samples.iter_mut().take(valid).enumerate() {
                    *s *= ramp_in(position.saturating_add(to_i64(i)), from);
                }
            }
        }
        if valid > 0 {
            let last = valid - 1;
            for (slot, samples) in self.tail.iter_mut().zip(out.channels_mut()) {
                *slot = samples.get(last).copied().unwrap_or(0.0);
            }
            for slot in self.tail.iter_mut().skip(out.num_channels()) {
                *slot = 0.0;
            }
            self.tail_position = Some(position.saturating_add(to_i64(last)));
        }

        if !status.underrun {
            self.decay = None;
            return;
        }
        // The gap: from the first missing frame to the end of the read.
        let gap_start = position.saturating_add(to_i64(valid));
        if valid > 0 {
            self.decay = Some((gap_start, self.tail));
        } else if !self.in_gap {
            // The gap starts this read: it decays from the last real frame when this read
            // continues it, and is plain silence after a jump.
            self.decay = self
                .tail_position
                .filter(|tail| (tail - position).abs() <= CONTIGUOUS_SLACK)
                .map(|_| (gap_start, self.tail));
        }
        let decay = self.decay;
        for (ch, samples) in out.channels_mut().enumerate() {
            let from = decay.and_then(|(start, values)| values.get(ch).map(|v| (start, *v)));
            for (i, s) in samples.iter_mut().enumerate().skip(valid) {
                *s = from.map_or(0.0, |(start, value)| {
                    value * ramp_out(position.saturating_add(to_i64(i)), start)
                });
            }
        }
        self.in_gap = true;
    }
}

fn to_i64(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// Fade-in gain at `position` of a fade starting at `from`.
fn ramp_in(position: i64, from: i64) -> f32 {
    #[allow(clippy::cast_precision_loss, reason = "clamped to the fade length")]
    let into = position.saturating_sub(from).clamp(0, FADE_I64) as f32;
    into / FADE
}

/// Decay gain at `position` of a decay starting at `from` (1 at `from`, 0 a fade later).
fn ramp_out(position: i64, from: i64) -> f32 {
    if position < from {
        return 0.0;
    }
    1.0 - ramp_in(position.saturating_add(1), from)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::float_cmp,
        clippy::cast_precision_loss,
        reason = "tests compare exact gains on small positions"
    )]

    use hyperion_core::AudioBuffer;

    use super::*;

    const LEVEL: f32 = 0.5;

    fn read(
        declick: &mut UnderrunDeclick,
        position: i64,
        frames: usize,
        valid: Option<usize>,
    ) -> Vec<f32> {
        let mut block = AudioBuffer::new(2, frames);
        for ch in 0..2 {
            let data = block.channel_mut(ch);
            let real = valid.unwrap_or(frames);
            data[..real].fill(LEVEL);
        }
        let status = ReadStatus {
            valid_frames: valid.unwrap_or(frames),
            underrun: valid.is_some(),
        };
        declick.process(position, &mut block.view_mut(), status);
        assert_eq!(block.channel(0), block.channel(1));
        block.channel(0).to_vec()
    }

    /// The largest step between neighbouring samples.
    fn largest_step(samples: &[f32]) -> f32 {
        samples
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max)
    }

    #[test]
    fn a_gap_decays_in_and_fades_out_without_a_step() {
        let mut declick = UnderrunDeclick::new();
        let mut heard = Vec::new();
        // Real audio, a gap in the middle of a read, a whole missing read, then audio again.
        heard.extend(read(&mut declick, 0, 256, None));
        heard.extend(read(&mut declick, 256, 256, Some(100)));
        heard.extend(read(&mut declick, 512, 256, Some(0)));
        heard.extend(read(&mut declick, 768, 256, None));
        heard.extend(read(&mut declick, 1_024, 256, None));
        let step = LEVEL / FADE;
        assert!(
            largest_step(&heard) <= step * 1.001,
            "{}",
            largest_step(&heard)
        );
        // Real audio untouched before the gap; decay inside it (one step down at its first
        // frame); silence; fade-in; full level.
        assert_eq!(heard[355], LEVEL);
        assert!((heard[356] - (LEVEL - step)).abs() < 1e-6);
        assert!(heard[356 + 48] > 0.0 && heard[356 + 48] < LEVEL);
        assert_eq!(heard[356 + UNDERRUN_FADE_FRAMES], 0.0);
        assert_eq!(heard[700], 0.0);
        assert_eq!(heard[768], 0.0);
        assert!(heard[768 + 48] > 0.0 && heard[768 + 48] < LEVEL);
        assert_eq!(heard[768 + UNDERRUN_FADE_FRAMES], LEVEL);
        assert_eq!(heard[1_100], LEVEL);
    }

    #[test]
    fn a_read_that_starts_in_a_gap_decays_from_the_frame_before_it() {
        let mut declick = UnderrunDeclick::new();
        let mut heard = read(&mut declick, 0, 64, None);
        heard.extend(read(&mut declick, 64, 64, Some(0)));
        heard.extend(read(&mut declick, 128, 64, Some(0)));
        assert!(largest_step(&heard) <= LEVEL / FADE * 1.001);
        assert_eq!(heard[63], LEVEL);
        assert!((heard[64] - (LEVEL - LEVEL / FADE)).abs() < 1e-6);
        assert_eq!(heard[64 + UNDERRUN_FADE_FRAMES], 0.0);
    }

    #[test]
    fn a_gap_after_a_jump_is_silent_and_overlapping_reads_agree() {
        let mut declick = UnderrunDeclick::new();
        let _ = read(&mut declick, 0, 64, None);
        // A locate far away onto audio that is not loaded: silence, no decay.
        assert!(
            read(&mut declick, 10_000, 64, Some(0))
                .iter()
                .all(|s| *s == 0.0)
        );
        // The audio arrives; the next read overlaps the last frames of this one.
        let first = read(&mut declick, 10_064, 64, None);
        let second = read(&mut declick, 10_125, 64, None);
        assert_eq!(first[0], 0.0);
        assert_eq!(first[61..], second[..3]);
        // No gap, no change: a fresh reader passes audio through.
        let mut fresh = UnderrunDeclick::new();
        assert!(read(&mut fresh, 0, 64, None).iter().all(|s| *s == LEVEL));
    }
}
