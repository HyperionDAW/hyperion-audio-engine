//! The song loop output bridge: a short decaying correction on the master output where the
//! transport wraps from the loop end to the loop start.
//!
//! At a wrap the output jumps from the last sample before the loop end to the first sample
//! at the loop start. The bridge adds the size of that step to the first frame after the
//! wrap and lets it fall to zero over a millisecond. The audio itself is not faded: a drum
//! hit on the loop start and the tails that ring across the wrap keep their level.
//!
//! Behaviour reference: 1.x, run
//! on the master behind the master gain. The legacy engine learned of a wrap at the next
//! device block and started the correction at that block's first frame; here it starts at the
//! frame of the wrap.

/// Length of the correction in frames: a millisecond, at least 16 and at most 192 frames.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to 16..=192"
)]
pub(crate) fn ramp_frames(sample_rate: f64) -> u32 {
    (sample_rate * 0.001).round_ties_even().clamp(16.0, 192.0) as u32
}

/// State of the bridge on a stereo output. Real-time safe.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct LoopBridge {
    /// The last output frame that went through.
    previous: [f32; 2],
    /// `previous` holds a frame.
    valid: bool,
    /// The step of the last wrap.
    correction: [f32; 2],
    /// Frames of the running correction still to come.
    remaining: u32,
    /// Length of the running correction.
    length: u32,
}

impl LoopBridge {
    /// Forgets the output so far and drops a running correction: after a stop or a locate
    /// the next frames do not continue what was played.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Passes a run of output frames through. With `wrap` the first of them is the first
    /// frame after a loop wrap: a correction of `ramp` frames starts there. A correction runs
    /// on through the following calls.
    #[allow(
        clippy::cast_precision_loss,
        reason = "ramp lengths are at most 192 frames"
    )]
    pub(crate) fn process(&mut self, left: &mut [f32], right: &mut [f32], wrap: bool, ramp: u32) {
        let frames = left.len().min(right.len());
        let (Some(&first_left), Some(&first_right)) = (left.first(), right.first()) else {
            return;
        };
        if wrap && self.valid {
            self.length = ramp.max(1);
            self.remaining = self.length;
            self.correction = [
                self.previous[0] - first_left,
                self.previous[1] - first_right,
            ];
        }
        let corrected = (self.remaining as usize).min(frames);
        for (l, r) in left.iter_mut().zip(right.iter_mut()).take(corrected) {
            let amount = self.remaining as f32 / self.length as f32;
            *l += self.correction[0] * amount;
            *r += self.correction[1] * amount;
            self.remaining -= 1;
        }
        if let (Some(&l), Some(&r)) = (left[..frames].last(), right[..frames].last()) {
            self.previous = [l, r];
            self.valid = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: &[f32], b: &[f32]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-6)
    }

    #[test]
    fn the_ramp_is_a_millisecond_within_limits() {
        assert_eq!(ramp_frames(48_000.0), 48);
        assert_eq!(ramp_frames(44_100.0), 44);
        assert_eq!(ramp_frames(96_000.0), 96);
        assert_eq!(ramp_frames(8_000.0), 16);
        assert_eq!(ramp_frames(384_000.0), 192);
    }

    #[test]
    fn a_wrap_starts_at_the_previous_frame_and_decays_onto_the_signal() {
        let mut bridge = LoopBridge::default();
        let (mut l, mut r) = ([1.0f32; 8], [-0.5f32; 8]);
        bridge.process(&mut l, &mut r, false, 4);
        assert!(close(&l, &[1.0; 8]) && close(&r, &[-0.5; 8]));

        // The loop start plays 0.5 / 0.25: the step is 0.5 / -0.75.
        let (mut l, mut r) = ([0.5f32; 6], [0.25f32; 6]);
        bridge.process(&mut l, &mut r, true, 4);
        assert!(close(&l, &[1.0, 0.875, 0.75, 0.625, 0.5, 0.5]), "{l:?}");
        assert!(
            close(&r, &[-0.5, -0.3125, -0.125, 0.0625, 0.25, 0.25]),
            "{r:?}"
        );
    }

    #[test]
    fn the_signal_is_added_to_not_faded() {
        let mut bridge = LoopBridge::default();
        let (mut l, mut r) = ([0.0f32; 4], [0.0f32; 4]);
        bridge.process(&mut l, &mut r, false, 4);
        // A hit on the loop start after silence: nothing to correct, the hit is untouched.
        let hit = [0.0f32, 0.9, -0.7, 0.4];
        let (mut l, mut r) = (hit, hit);
        bridge.process(&mut l, &mut r, true, 4);
        assert!(close(&l, &hit) && close(&r, &hit));
        // A step under a moving signal: the signal's own movement stays.
        let (mut l, mut r) = ([0.5f32, 0.75, 0.5, 0.25, 0.0], [0.4f32; 5]);
        bridge.process(&mut l, &mut r, true, 4);
        // Step: 0.4 - 0.5 = -0.1.
        assert!(close(&l, &[0.4, 0.675, 0.45, 0.225, 0.0]), "{l:?}");
        assert!(close(&r, &[0.4; 5]), "{r:?}");
    }

    #[test]
    fn a_correction_runs_on_through_the_next_call_and_ends_with_a_reset() {
        let mut bridge = LoopBridge::default();
        let (mut l, mut r) = ([1.0f32; 2], [1.0f32; 2]);
        bridge.process(&mut l, &mut r, false, 4);
        let (mut l, mut r) = ([0.0f32; 2], [0.0f32; 2]);
        bridge.process(&mut l, &mut r, true, 4);
        assert!(close(&l, &[1.0, 0.75]));
        let (mut l, mut r) = ([0.0f32; 4], [0.0f32; 4]);
        bridge.process(&mut l, &mut r, false, 4);
        assert!(close(&l, &[0.5, 0.25, 0.0, 0.0]), "{l:?}");
        assert!(close(&r, &[0.5, 0.25, 0.0, 0.0]), "{r:?}");

        // A reset inside a correction drops the rest of it, and the next wrap has nothing
        // to start from.
        let (mut l, mut r) = ([1.0f32; 2], [1.0f32; 2]);
        bridge.process(&mut l, &mut r, false, 4);
        let (mut l, mut r) = ([0.0f32; 1], [0.0f32; 1]);
        bridge.process(&mut l, &mut r, true, 4);
        bridge.reset();
        let (mut l, mut r) = ([0.0f32; 3], [0.0f32; 3]);
        bridge.process(&mut l, &mut r, true, 4);
        assert!(close(&l, &[0.0; 3]) && close(&r, &[0.0; 3]));
    }

    #[test]
    fn an_empty_run_changes_nothing() {
        let mut bridge = LoopBridge::default();
        let (mut l, mut r) = ([1.0f32; 2], [1.0f32; 2]);
        bridge.process(&mut l, &mut r, false, 4);
        let before = bridge;
        bridge.process(&mut [], &mut [], true, 4);
        assert_eq!(bridge, before);
    }
}
