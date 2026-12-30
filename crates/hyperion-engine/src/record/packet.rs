//! Messages between the real-time capture side and the writer thread.

use hyperion_core::AudioBuffer;

use crate::session::TrackId;

/// Preallocated block of captured audio. Owned by exactly one side at a time: the RT side fills
/// it, the writer writes and returns it through the free queue.
#[derive(Debug)]
pub(crate) struct Chunk {
    /// Take serial (unique per recorder).
    pub serial: u32,
    /// Recorded track.
    pub track: TrackId,
    /// Channels of the take (1 or 2).
    pub channels: u16,
    /// Run index inside the take (a run is a contiguous stretch of timeline).
    pub run: u32,
    /// Loop pass of the run.
    pub pass: u32,
    /// Timeline sample of the first frame.
    pub timeline_start: i64,
    /// Valid frames.
    pub frames: u32,
    /// Planar storage, 2 channels x capacity.
    pub audio: AudioBuffer,
}

impl Chunk {
    /// Allocates and pre-faults a chunk of `capacity` frames. Not real-time safe.
    pub fn new(capacity: usize) -> Box<Self> {
        let mut audio = AudioBuffer::new(2, capacity.max(1));
        for ch in 0..2 {
            hyperion_rt::prefault::prefault(audio.channel_mut(ch));
        }
        Box::new(Self {
            serial: 0,
            track: TrackId(0),
            channels: 1,
            run: 0,
            pass: 0,
            timeline_start: 0,
            frames: 0,
            audio,
        })
    }

    /// Frame capacity.
    pub fn capacity(&self) -> u32 {
        u32::try_from(self.audio.capacity()).unwrap_or(u32::MAX)
    }
}

/// End of an audio take (sent after its last chunk).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AudioEnd {
    /// Take serial.
    pub serial: u32,
    /// Recorded track.
    pub track: TrackId,
    /// Frames lost on the RT side (pool exhausted).
    pub dropped_frames: u64,
    /// Something went wrong while capturing (overflow, xrun, unknown history).
    pub damaged: bool,
}

/// RT -> writer audio traffic.
#[derive(Debug)]
pub(crate) enum AudioPacket {
    /// Captured frames (or, with `frames == 0`, a chunk handed back for recycling).
    Data(Box<Chunk>),
    /// The take is complete.
    End(AudioEnd),
}

/// RT -> writer MIDI traffic. Per take: `RunStart`, `Note`s, `RunEnd`, ..., `End`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MidiPacket {
    /// A contiguous recorded stretch starts at `timeline`.
    RunStart {
        /// Take serial.
        serial: u32,
        /// Recorded track.
        track: TrackId,
        /// Loop pass.
        pass: u32,
        /// Timeline sample of the run start.
        timeline: i64,
    },
    /// A note-on (`velocity > 0`) or note-off (`velocity == 0`).
    Note {
        /// Take serial.
        serial: u32,
        /// Compensated timeline sample.
        timeline: i64,
        /// MIDI channel 0..=15.
        channel: u8,
        /// Key 0..=127.
        key: u8,
        /// 1..=127 for note-on, 0 for note-off.
        velocity: u8,
    },
    /// A note expression message (pitch bend, channel pressure or CC 74).
    Expression {
        /// Take serial.
        serial: u32,
        /// Compensated timeline sample.
        timeline: i64,
        /// MIDI channel 0..=15.
        channel: u8,
        /// Curve target: 0 pitch, 1 pressure, 2 timbre.
        target: u8,
        /// Bits of the curve value (`f32::to_bits`): bipolar, pitch in units of 4 semitones
        /// without a limit.
        value_bits: u32,
        /// The 1.x recorder would have kept this message (a move of 1/128 inside ±1).
        coarse: bool,
        /// The controller announced the bend range of the channel.
        announced: bool,
    },
    /// The open run ends at `timeline` (exclusive).
    RunEnd {
        /// Take serial.
        serial: u32,
        /// Timeline sample one past the run.
        timeline: i64,
    },
    /// The take is complete.
    End {
        /// Take serial.
        serial: u32,
        /// Recorded track.
        track: TrackId,
        /// Events lost on the RT side (queue full).
        dropped_events: u64,
        /// Something went wrong while capturing.
        damaged: bool,
    },
}

/// Fixed-capacity FIFO for marker packets that did not fit into a full queue. Allocates only in
/// [`Outbox::new`].
#[derive(Debug)]
pub(crate) struct Outbox<T: Copy> {
    items: Box<[Option<T>]>,
    head: usize,
    len: usize,
}

impl<T: Copy> Outbox<T> {
    /// Outbox for `capacity` items.
    pub fn new(capacity: usize) -> Self {
        Self {
            items: vec![None; capacity.max(1)].into_boxed_slice(),
            head: 0,
            len: 0,
        }
    }

    /// Free slots.
    pub fn free(&self) -> usize {
        self.items.len() - self.len
    }

    /// `true` when nothing is waiting.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Appends `item`. Returns `false` (item not stored) when full.
    pub fn push(&mut self, item: T) -> bool {
        if self.len == self.items.len() {
            return false;
        }
        let at = (self.head + self.len) % self.items.len();
        self.items[at] = Some(item);
        self.len += 1;
        true
    }

    /// Sends waiting items in order through `send` until it refuses one. Returns `true` when the
    /// outbox is empty afterwards.
    pub fn flush(&mut self, mut send: impl FnMut(T) -> bool) -> bool {
        while self.len > 0 {
            let Some(item) = self.items[self.head] else {
                // Unreachable: occupied slots always hold an item.
                self.head = (self.head + 1) % self.items.len();
                self.len -= 1;
                continue;
            };
            if !send(item) {
                return false;
            }
            self.items[self.head] = None;
            self.head = (self.head + 1) % self.items.len();
            self.len -= 1;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outbox_is_fifo_and_bounded() {
        let mut o = Outbox::new(3);
        assert!(o.push(1));
        assert!(o.push(2));
        assert!(o.push(3));
        assert!(!o.push(4));
        assert_eq!(o.free(), 0);
        let mut got = Vec::new();
        let mut budget = 2;
        assert!(!o.flush(|v| {
            if budget == 0 {
                return false;
            }
            budget -= 1;
            got.push(v);
            true
        }));
        assert_eq!(got, vec![1, 2]);
        assert!(o.push(5));
        assert!(o.flush(|v| {
            got.push(v);
            true
        }));
        assert_eq!(got, vec![1, 2, 3, 5]);
        assert!(o.is_empty());
    }

    #[test]
    fn chunk_has_two_channels() {
        let c = Chunk::new(16);
        assert_eq!(c.capacity(), 16);
        assert_eq!(c.audio.num_channels(), 2);
    }
}
