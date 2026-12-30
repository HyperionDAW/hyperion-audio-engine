//! FIFO combiner for a stream whose input and output are on two devices (no aggregate device is
//! created behind the user's back): the input device's IOProc writes each period into a
//! lock-free single-producer / single-consumer FIFO, the output device's IOProc reads it before
//! calling the stream callback. Platform independent and real-time safe after [`bridge`].
//!
//! * Samples travel frame by frame (all channels of a frame together); both sides move whole
//!   frames only, so the channels never slip against each other.
//! * The reader starts (and restarts after an xrun) once `prime` frames are queued and outputs
//!   silence meanwhile.
//! * Underrun: the reader takes what is queued, zero-fills the rest of the period and primes
//!   again. Overrun: the writer drops the period and flags it; the reader then empties the FIFO,
//!   zero-fills the period and primes again. Both count as one xrun on the reader's side.
//! * The two device clocks are not locked to each other: a drift between them ends in such an
//!   xrun sooner or later (an aggregate device with drift correction avoids that).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use hyperion_core::{AudioView, AudioViewMut};
use hyperion_rt::spsc::{self, Consumer, Producer};

/// Creates the two ends of a FIFO for `channels` channels holding `capacity_frames` frames,
/// read from once `prime_frames` are queued. Allocates; call off the audio thread.
pub(crate) fn bridge(
    channels: usize,
    capacity_frames: usize,
    prime_frames: usize,
) -> (BridgeWriter, BridgeReader) {
    let channels = channels.max(1);
    let prime = prime_frames.max(1);
    let capacity = capacity_frames.max(prime * 2);
    let (tx, rx) = spsc::channel(capacity * channels);
    let overrun = Arc::new(AtomicBool::new(false));
    (
        BridgeWriter {
            tx,
            channels,
            overrun: Arc::clone(&overrun),
        },
        BridgeReader {
            rx,
            channels,
            prime: prime * channels,
            primed: false,
            overrun,
        },
    )
}

/// The input device's end.
pub(crate) struct BridgeWriter {
    tx: Producer<f32>,
    channels: usize,
    /// Set by the writer when a period did not fit; cleared by the reader once it has reset.
    overrun: Arc<AtomicBool>,
}

impl BridgeWriter {
    /// Queues one period of planar input. A period that does not fit is dropped whole and the
    /// reader is asked to reset; until it has, further periods are dropped too. Returns whether
    /// the period was queued. Real-time safe.
    pub(crate) fn write(&mut self, input: &AudioView<'_>) -> bool {
        if self.overrun.load(Ordering::Acquire) {
            return false;
        }
        let frames = input.frames();
        let channels = self.channels;
        if self.tx.free_slots() < frames * channels {
            self.overrun.store(true, Ordering::Release);
            return false;
        }
        let samples = (0..frames).flat_map(|frame| {
            (0..channels).map(move |ch| {
                input
                    .get_channel(ch)
                    .and_then(|c| c.get(frame))
                    .copied()
                    .unwrap_or(0.0)
            })
        });
        // One commit for the whole period: the reader never sees part of a frame.
        let pushed = self.tx.push_iter(samples);
        debug_assert_eq!(pushed, frames * channels);
        true
    }
}

impl core::fmt::Debug for BridgeWriter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BridgeWriter")
            .field("channels", &self.channels)
            .field("free_slots", &self.tx.free_slots())
            .finish()
    }
}

/// What a [`BridgeReader::read`] delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BridgeRead {
    /// A full period of queued input.
    Filled,
    /// Silence: the FIFO is filling up to its prime level (start, or after an xrun).
    Priming,
    /// Underrun or overrun: the FIFO was reset and the missing input zero-filled.
    Xrun,
}

/// The output device's end.
pub(crate) struct BridgeReader {
    rx: Consumer<f32>,
    channels: usize,
    /// Samples (frames × channels) to queue before reading.
    prime: usize,
    primed: bool,
    overrun: Arc<AtomicBool>,
}

impl BridgeReader {
    /// Fills `out` (one period, planar) from the FIFO. Real-time safe.
    pub(crate) fn read(&mut self, out: &mut AudioViewMut<'_>) -> BridgeRead {
        if self.overrun.load(Ordering::Acquire) {
            self.rx.discard_oldest_keeping(0);
            self.primed = false;
            self.overrun.store(false, Ordering::Release);
            out.clear();
            return BridgeRead::Xrun;
        }
        if !self.primed {
            if self.rx.len() < self.prime {
                out.clear();
                return BridgeRead::Priming;
            }
            self.primed = true;
        }
        let frames = out.frames();
        let queued = self.rx.len() / self.channels;
        let take = queued.min(frames);
        self.pop_frames(out, take);
        if take == frames {
            return BridgeRead::Filled;
        }
        for ch in 0..out.num_channels() {
            if let Some(rest) = out.channel_mut(ch).get_mut(take..) {
                rest.fill(0.0);
            }
        }
        self.primed = false;
        BridgeRead::Xrun
    }

    /// Moves `frames` whole frames from the FIFO into the first frames of `out`.
    fn pop_frames(&mut self, out: &mut AudioViewMut<'_>, frames: usize) {
        let channels = self.channels;
        let mut samples = self.rx.drain(frames * channels);
        for frame in 0..frames {
            for ch in 0..channels {
                let sample = samples.next().unwrap_or(0.0);
                if let Some(slot) = out.get_channel_mut(ch).and_then(|c| c.get_mut(frame)) {
                    *slot = sample;
                }
            }
        }
        // Channels the FIFO does not carry stay silent.
        for ch in channels..out.num_channels() {
            if let Some(head) = out.channel_mut(ch).get_mut(..frames) {
                head.fill(0.0);
            }
        }
    }
}

impl core::fmt::Debug for BridgeReader {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BridgeReader")
            .field("channels", &self.channels)
            .field("queued", &self.rx.len())
            .field("primed", &self.primed)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperion_core::AudioBuffer;

    /// Two channels: channel 0 counts up from `first`, channel 1 is its negative.
    fn period(first: f32, frames: usize) -> AudioBuffer {
        let mut buffer = AudioBuffer::new(2, frames);
        for frame in 0..frames {
            #[allow(clippy::cast_precision_loss)]
            let value = first + frame as f32;
            buffer.channel_mut(0)[frame] = value;
            buffer.channel_mut(1)[frame] = -value;
        }
        buffer
    }

    fn bits(samples: &[f32]) -> Vec<u32> {
        samples.iter().map(|s| s.to_bits()).collect()
    }

    #[test]
    fn steady_state_passes_samples_in_order() {
        let (mut writer, mut reader) = bridge(2, 32, 4);
        let mut out = AudioBuffer::new(2, 4);
        assert_eq!(reader.read(&mut out.view_mut()), BridgeRead::Priming);
        assert!(writer.write(&period(1.0, 4).view()));
        let mut next = 1.0;
        for round in 0..20 {
            // Writer one period ahead of the reader, as after priming.
            #[allow(clippy::cast_precision_loss)]
            let first = 5.0 + 4.0 * round as f32;
            assert!(writer.write(&period(first, 4).view()));
            assert_eq!(reader.read(&mut out.view_mut()), BridgeRead::Filled);
            let expected: Vec<f32> = (0..4u8).map(|i| next + f32::from(i)).collect();
            assert_eq!(bits(out.channel(0)), bits(&expected));
            let negated: Vec<f32> = expected.iter().map(|v| -v).collect();
            assert_eq!(bits(out.channel(1)), bits(&negated));
            next += 4.0;
        }
    }

    #[test]
    fn underrun_zero_fills_and_primes_again() {
        let (mut writer, mut reader) = bridge(2, 32, 4);
        let mut out = AudioBuffer::new(2, 4);
        assert!(writer.write(&period(1.0, 6).view()));
        assert_eq!(reader.read(&mut out.view_mut()), BridgeRead::Filled);
        // Two frames left for a four-frame period.
        assert_eq!(reader.read(&mut out.view_mut()), BridgeRead::Xrun);
        assert_eq!(bits(out.channel(0)), bits(&[5.0, 6.0, 0.0, 0.0]));
        assert_eq!(bits(out.channel(1)), bits(&[-5.0, -6.0, 0.0, 0.0]));
        // Silence until the prime level is back, then the new input in order.
        assert!(writer.write(&period(7.0, 2).view()));
        assert_eq!(reader.read(&mut out.view_mut()), BridgeRead::Priming);
        assert_eq!(bits(out.channel(0)), bits(&[0.0; 4]));
        assert!(writer.write(&period(9.0, 2).view()));
        assert_eq!(reader.read(&mut out.view_mut()), BridgeRead::Filled);
        assert_eq!(bits(out.channel(0)), bits(&[7.0, 8.0, 9.0, 10.0]));
    }

    #[test]
    fn overrun_resets_the_fifo() {
        // Capacity 8 frames (twice the prime level).
        let (mut writer, mut reader) = bridge(2, 0, 4);
        let mut out = AudioBuffer::new(2, 4);
        assert!(writer.write(&period(1.0, 4).view()));
        assert!(writer.write(&period(5.0, 4).view()));
        // Full: this period and the next are dropped until the reader resets.
        assert!(!writer.write(&period(9.0, 4).view()));
        assert!(!writer.write(&period(13.0, 1).view()));
        assert_eq!(reader.read(&mut out.view_mut()), BridgeRead::Xrun);
        assert_eq!(bits(out.channel(0)), bits(&[0.0; 4]));
        assert_eq!(reader.rx.len(), 0);
        // After the reset only fresh input comes out.
        assert!(writer.write(&period(20.0, 4).view()));
        assert_eq!(reader.read(&mut out.view_mut()), BridgeRead::Filled);
        assert_eq!(bits(out.channel(0)), bits(&[20.0, 21.0, 22.0, 23.0]));
        assert_eq!(reader.read(&mut out.view_mut()), BridgeRead::Xrun);
    }
}
