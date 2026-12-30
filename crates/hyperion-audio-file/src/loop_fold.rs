//! Seamless game loops: folding the tail past the loop end back onto the loop start.
//!
//! The legacy game-audio export rendered the loop plus a few seconds of release/reverb tail,
//! then summed every loop-length slice past the loop end onto the loop start (repeatedly for
//! tails longer than the loop, unity gain, no fade) and cut the file at the loop end. Played as a
//! loop, the ringing tail then continues across the seam.
//!
//! The plain unity-gain sum is correct, not a shortcut: the rendered tail is exactly the decay
//! that overlaps the next pass when the music loops, so the folded loop equals steady-state
//! looped playback sample for sample (no click, no level jump). A crossfade would change that
//! signal. The sum can exceed full scale; the writers' quantizer clips and counts. [`fold_loop_tail`] does the same on an
//! in-memory buffer; the result goes to a writer with `smpl` (WAV) or `LOOPSTART/LOOPLENGTH`
//! (Ogg/FLAC/Opus) loop metadata.

use hyperion_core::{AudioBuffer, AudioView};

use crate::AudioFileError;

/// Longest accepted loop end: 20 minutes at 192 kHz, the legacy export's bound.
pub const MAX_LOOP_END_FRAMES: u64 = 20 * 60 * 192_000;

/// Folds the tail of `input` past `loop_end` onto `loop_start` and returns `loop_end` frames.
///
/// `[loop_start, loop_end)` is the loop (end exclusive). Audio before the loop is copied
/// unchanged; frames past the end are added, slice by slice of the loop length, onto the loop
/// start at unity gain (no fade, so a loud seam can exceed full scale, as in the legacy export).
/// An input shorter than `loop_end` is padded with silence. Every channel of `input` is kept.
///
/// # Errors
/// `InvalidConfig` if the loop is empty (`loop_start >= loop_end`) or ends past
/// [`MAX_LOOP_END_FRAMES`].
pub fn fold_loop_tail(
    input: &AudioView<'_>,
    loop_start: u64,
    loop_end: u64,
) -> Result<AudioBuffer, AudioFileError> {
    if loop_start >= loop_end || loop_end > MAX_LOOP_END_FRAMES {
        return Err(AudioFileError::InvalidConfig(format!(
            "loop [{loop_start}, {loop_end}) is empty or too long"
        )));
    }
    // Both bounds are <= MAX_LOOP_END_FRAMES, which fits in usize on every supported target.
    let start = usize::try_from(loop_start)
        .map_err(|_| AudioFileError::InvalidConfig("loop start too large".to_owned()))?;
    let end = usize::try_from(loop_end)
        .map_err(|_| AudioFileError::InvalidConfig("loop end too large".to_owned()))?;
    let len = end - start;
    let frames = input.frames();
    let mut out = AudioBuffer::new(input.num_channels(), end);
    out.set_frames(end);
    for ch in 0..input.num_channels() {
        let src = input.channel(ch);
        let dst = out.channel_mut(ch);
        let head = frames.min(end);
        dst[..head].copy_from_slice(&src[..head]);
        dst[head..].fill(0.0);
        let mut at = end;
        while at < frames {
            let n = len.min(frames - at);
            for (d, s) in dst[start..start + n].iter_mut().zip(&src[at..at + n]) {
                *d += *s;
            }
            at += len;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::float_cmp,
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation
    )]

    use super::*;

    fn buffer(channels: usize, data: impl Fn(usize, usize) -> f32, frames: usize) -> AudioBuffer {
        let mut b = AudioBuffer::new(channels, frames);
        for ch in 0..channels {
            for (i, s) in b.channel_mut(ch).iter_mut().enumerate() {
                *s = data(ch, i);
            }
        }
        b
    }

    /// Straightforward re-statement of the legacy loop (sum every slice past the end).
    fn reference(src: &[f32], start: usize, end: usize) -> Vec<f32> {
        let total = src.len().max(end);
        let mut all = src.to_vec();
        all.resize(total, 0.0);
        let mut out = all[..end].to_vec();
        let mut at = end;
        while at < total {
            let n = (end - start).min(total - at);
            for i in 0..n {
                out[start + i] += all[at + i];
            }
            at += end - start;
        }
        out
    }

    #[test]
    fn tail_is_summed_onto_the_loop_start_and_cut_at_the_end() {
        // Loop [2, 6) of 10 frames: tail frames 6..10 land on 2..6.
        let b = buffer(1, |_, i| i as f32, 10);
        let out = fold_loop_tail(&b.view(), 2, 6).unwrap();
        assert_eq!(out.frames(), 6);
        assert_eq!(
            out.channel(0),
            &[0.0, 1.0, 2.0 + 6.0, 3.0 + 7.0, 4.0 + 8.0, 5.0 + 9.0]
        );
    }

    #[test]
    fn tails_longer_than_the_loop_fold_repeatedly() {
        let b = buffer(2, |ch, i| (i * (ch + 1)) as f32 * 0.01, 1000);
        for (start, end) in [(0, 7), (100, 103), (999, 1000), (10, 600)] {
            let out = fold_loop_tail(&b.view(), start, end).unwrap();
            for ch in 0..2 {
                let want = reference(b.channel(ch), start as usize, end as usize);
                assert_eq!(out.channel(ch), want.as_slice(), "[{start}, {end}) ch{ch}");
            }
        }
    }

    #[test]
    fn short_inputs_are_padded_and_nothing_is_folded() {
        let b = buffer(1, |_, _| 0.5, 4);
        let out = fold_loop_tail(&b.view(), 1, 8).unwrap();
        assert_eq!(out.channel(0), &[0.5, 0.5, 0.5, 0.5, 0.0, 0.0, 0.0, 0.0]);
        let empty = AudioBuffer::new(2, 0);
        let out = fold_loop_tail(&empty.view(), 0, 3).unwrap();
        assert_eq!(out.channel(1), &[0.0; 3]);
    }

    #[test]
    fn a_folded_loop_continues_the_tail_across_the_seam() {
        // A decaying tone that rings past the loop end: after folding, playing the loop twice
        // equals the original signal plus the tail (no discontinuity at the seam).
        let rate = 1000.0;
        let b = buffer(
            1,
            |_, i| {
                let t = i as f32 / rate;
                if i < 800 {
                    0.5
                } else {
                    0.5 * (-(t - 0.8) * 20.0).exp()
                }
            },
            1200,
        );
        let out = fold_loop_tail(&b.view(), 0, 800).unwrap();
        // Wrapping from frame 799 to frame 0 continues into the tail's first frame on top of the
        // loop's own start, exactly as the original continued from 799 into 800.
        assert_eq!(out.channel(0)[0], b.channel(0)[0] + b.channel(0)[800]);
        assert_eq!(out.channel(0)[399], b.channel(0)[399] + b.channel(0)[1199]);
        assert_eq!(out.channel(0)[400], b.channel(0)[400]);
    }

    #[test]
    fn invalid_loops_are_rejected() {
        let b = buffer(1, |_, _| 0.0, 10);
        for (s, e) in [
            (5, 5),
            (6, 5),
            (0, MAX_LOOP_END_FRAMES + 1),
            (u64::MAX - 1, u64::MAX),
        ] {
            assert!(matches!(
                fold_loop_tail(&b.view(), s, e),
                Err(AudioFileError::InvalidConfig(_))
            ));
        }
    }
}
