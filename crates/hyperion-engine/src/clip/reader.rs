//! Real-time source access for clip playback.
//!
//! [`ClipReader`] is what a clip plays from. Sources in memory implement it here
//! ([`MemoryClipReader`]); a file streamed from disk plays through an adapter around the reader of
//! `hyperion-audio-file`, which takes `u64` positions: the adapter zero-fills the part of a request
//! that lies before frame 0 and forwards the rest.

use std::sync::Arc;
use std::time::Duration;

use hyperion_core::{AudioBuffer, AudioViewMut};

use super::num::{i64_to_usize, usize_to_i64};

/// Source description returned by [`ClipReader::info`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SourceInfo {
    /// Source sample rate in Hz.
    pub sample_rate: f64,
    /// Channel count.
    pub channels: usize,
    /// Total length in frames.
    pub frames: u64,
}

/// Outcome of one [`ClipReader::read`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReadStatus {
    /// Frames of the request that hold source data. The others were zero-filled: they lie before
    /// frame 0, at or past the end of the source, or were not buffered yet.
    pub valid_frames: usize,
    /// `true` when in-range frames were not buffered yet (streaming underrun) and were
    /// zero-filled instead of waited for.
    pub underrun: bool,
}

/// Real-time reader of one clip source by integer source frame.
///
/// Contract for every method: never blocks, never allocates or frees, never takes a lock, never
/// does I/O, never panics.
pub trait ClipReader: Send {
    /// Sample rate, channel count and length of the source.
    fn info(&self) -> SourceInfo;

    /// Reads `out.frames()` frames starting at source frame `position` into `out`.
    ///
    /// Frames before 0, at or past the end, or not yet buffered read as `0.0`. Copies
    /// `min(out channels, source channels)` channels and zeroes the extra output channels; every
    /// sample of `out` is written.
    fn read(&mut self, position: i64, out: &mut AudioViewMut<'_>) -> ReadStatus;

    /// Prefetch hint: playback will continue around source frame `position`, advancing `rate`
    /// source frames per output frame (negative when playing in reverse); `looping` when the
    /// reader should keep a loop region resident. Real-time safe; the default does nothing.
    fn hint(&mut self, position: i64, rate: f64, looping: bool) {
        let _ = (position, rate, looping);
    }

    /// Under a tempo map, before the reads of a segment: the tempo at the segment start and
    /// the clip's musical shift there (clip frames to add to the read position so that it
    /// stays on the clip's beat). A stretched clip that follows the
    /// tempo re-times itself
    /// ([`StretchedSource`](crate::clip_stretch::StretchedSource)); real-time safe; the
    /// default ignores it.
    fn follow_tempo(&mut self, bpm: f64, shift: i64) {
        let _ = (bpm, shift);
    }

    /// `true` when source frames `[position, position + frames)` are buffered: a following
    /// [`read`](Self::read) of that range would not underrun. A reader that is not ready
    /// takes the call as a hint to load the range. Real-time safe; always `true` for
    /// in-memory sources (the default). The engine asks before it starts the transport, so
    /// that Play does not begin on a block of silence ([`crate::engine::PLAY_SOURCE_WAIT_SECONDS`]).
    fn ready(&mut self, position: i64, frames: usize) -> bool {
        let _ = (position, frames);
        true
    }

    /// Blocks until source frames `[position, position + frames)` are buffered, so that a
    /// following [`read`](Self::read) of that range does not underrun, or until `timeout`
    /// passes. Returns `true` when the range is ready (always for in-memory sources, the
    /// default).
    ///
    /// **Not real-time safe**: the one exception to the contract above. Offline render calls it
    /// before every block; the audio thread never does.
    fn wait_ready(&mut self, position: i64, frames: usize, timeout: Duration) -> bool {
        let _ = (position, frames, timeout);
        true
    }

    /// The slot of a reader that applies the clip's pitch envelope itself (a stretched clip:
    /// the envelope bends the read speed of a resampled clip and the pitch of a pitch-locked
    /// one, legacy `TrackProcessor` clip loop); `None` (the default) when the engine bends
    /// this reader's read position instead. The engine fills the slot when it compiles the
    /// plan, and swaps slots (pointers only, real-time safe) when a running reader moves to
    /// the next plan.
    fn pitch_envelope_slot(&mut self) -> Option<&mut Option<Box<super::ClipPitchWarp>>> {
        None
    }
}

/// [`ClipReader`] over fully decoded audio shared through an [`Arc`] (legacy in-memory clips).
///
/// Creating or cloning the reader (an `Arc` clone) happens off the audio thread. Dropping the last
/// reference frees the audio, so the engine must retire readers off the audio thread.
#[derive(Debug, Clone)]
pub struct MemoryClipReader {
    buffer: Arc<AudioBuffer>,
    sample_rate: f64,
}

impl MemoryClipReader {
    /// Reader over `buffer` (its current `frames()` are the source) at `sample_rate` Hz.
    pub fn new(buffer: Arc<AudioBuffer>, sample_rate: f64) -> Self {
        Self {
            buffer,
            sample_rate,
        }
    }

    /// The shared source audio.
    pub fn buffer(&self) -> &Arc<AudioBuffer> {
        &self.buffer
    }
}

impl ClipReader for MemoryClipReader {
    fn info(&self) -> SourceInfo {
        SourceInfo {
            sample_rate: self.sample_rate,
            channels: self.buffer.num_channels(),
            frames: u64::try_from(self.buffer.frames()).unwrap_or(u64::MAX),
        }
    }

    fn read(&mut self, position: i64, out: &mut AudioViewMut<'_>) -> ReadStatus {
        let requested = out.frames();
        let total = usize_to_i64(self.buffer.frames());
        // Source frames [lo, hi) overlap the request [position, position + requested).
        let lo = position.clamp(0, total);
        let hi = position
            .saturating_add(usize_to_i64(requested))
            .clamp(lo, total);
        let valid = i64_to_usize(hi - lo);
        let dst_lo = i64_to_usize(lo.saturating_sub(position));
        let src_lo = i64_to_usize(lo);
        let source = self.buffer.view();
        let mut copied = false;
        for (ch, dst) in out.channels_mut().enumerate() {
            let src = source
                .get_channel(ch)
                .and_then(|s| s.get(src_lo..src_lo.saturating_add(valid)));
            let Some(src) = src.filter(|_| valid > 0) else {
                dst.fill(0.0);
                continue;
            };
            let (head, rest) = dst.split_at_mut(dst_lo.min(requested));
            head.fill(0.0);
            let (body, tail) = rest.split_at_mut(valid.min(rest.len()));
            if body.len() == src.len() {
                body.copy_from_slice(src);
                copied = true;
            } else {
                body.fill(0.0);
            }
            tail.fill(0.0);
        }
        ReadStatus {
            valid_frames: if copied { valid } else { 0 },
            underrun: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> Arc<AudioBuffer> {
        let mut buf = AudioBuffer::new(2, 10);
        for ch in 0..2 {
            for (i, s) in buf.channel_mut(ch).iter_mut().enumerate() {
                *s = (ch * 100 + i + 1) as f32;
            }
        }
        Arc::new(buf)
    }

    fn read(
        reader: &mut MemoryClipReader,
        position: i64,
        channels: usize,
        frames: usize,
    ) -> (Vec<Vec<f32>>, ReadStatus) {
        let mut out = AudioBuffer::new(channels, frames);
        out.view_mut().fill(9.0);
        let status = reader.read(position, &mut out.view_mut());
        let data = (0..channels).map(|c| out.channel(c).to_vec()).collect();
        (data, status)
    }

    #[test]
    fn info_reports_the_buffer() {
        let reader = MemoryClipReader::new(source(), 44_100.0);
        let info = reader.info();
        assert_eq!(info.channels, 2);
        assert_eq!(info.frames, 10);
        assert!((info.sample_rate - 44_100.0).abs() < 1e-9);
        assert_eq!(reader.buffer().frames(), 10);
    }

    #[test]
    fn reads_before_zero_and_past_end_are_silent() {
        let mut reader = MemoryClipReader::new(source(), 48_000.0);
        let (data, status) = read(&mut reader, -3, 2, 8);
        assert_eq!(
            status,
            ReadStatus {
                valid_frames: 5,
                underrun: false
            }
        );
        assert_eq!(data[0], [0.0, 0.0, 0.0, 1.0, 2.0, 3.0, 4.0, 5.0]);
        assert_eq!(data[1], [0.0, 0.0, 0.0, 101.0, 102.0, 103.0, 104.0, 105.0]);

        let (data, status) = read(&mut reader, 8, 2, 5);
        assert_eq!(status.valid_frames, 2);
        assert_eq!(data[0], [9.0, 10.0, 0.0, 0.0, 0.0]);

        let (data, status) = read(&mut reader, 20, 2, 4);
        assert_eq!(status.valid_frames, 0);
        assert!(data.iter().flatten().all(|s| s.to_bits() == 0));

        let (data, status) = read(&mut reader, -50, 2, 4);
        assert_eq!(status.valid_frames, 0);
        assert!(data.iter().flatten().all(|s| s.to_bits() == 0));

        // Request larger than the whole source, starting before it.
        let (data, status) = read(&mut reader, -2, 1, 14);
        assert_eq!(status.valid_frames, 10);
        assert_eq!(
            data[0],
            [
                0.0, 0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 0.0, 0.0
            ]
        );
    }

    #[test]
    fn extra_output_channels_are_zeroed() {
        let mut reader = MemoryClipReader::new(source(), 48_000.0);
        let (data, status) = read(&mut reader, 2, 4, 3);
        assert_eq!(status.valid_frames, 3);
        assert_eq!(data[0], [3.0, 4.0, 5.0]);
        assert_eq!(data[1], [103.0, 104.0, 105.0]);
        assert_eq!(data[2], [0.0, 0.0, 0.0]);
        assert_eq!(data[3], [0.0, 0.0, 0.0]);

        // Fewer output channels than the source: only those are copied.
        let (data, _) = read(&mut reader, 0, 1, 2);
        assert_eq!(data[0], [1.0, 2.0]);
    }

    #[test]
    fn empty_requests_are_harmless() {
        let mut reader = MemoryClipReader::new(source(), 48_000.0);
        let (_, status) = read(&mut reader, 3, 2, 0);
        assert_eq!(status.valid_frames, 0);
        let mut empty = MemoryClipReader::new(Arc::new(AudioBuffer::new(0, 0)), 48_000.0);
        let (data, status) = read(&mut empty, 0, 2, 3);
        assert_eq!(status.valid_frames, 0);
        assert!(data.iter().flatten().all(|s| s.to_bits() == 0));
        empty.hint(0, 1.0, false);
    }
}
