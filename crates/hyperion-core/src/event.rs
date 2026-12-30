//! Sample-accurate events: notes, MIDI 1.0/2.0 messages, SysEx and parameter changes.
//!
//! Events inside one block are ordered by [`Event::frame`]. Channel-voice values use the MIDI 2.0
//! resolution (32-bit) so MIDI 1.0 data round-trips losslessly through [`scale`]. Parameter changes
//! travel in the same stream (CLAP-style); format adapters split them out where needed (VST3).

use core::fmt;

use crate::param::ParamId;

/// Identifies one note across note-on/off/expression (VST3 `noteId`, CLAP `note_id`).
/// `-1` means "unspecified".
pub type NoteId = i32;

/// A timestamped event inside one processing block.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Event {
    /// Frame offset inside the block (`0..frames`).
    pub frame: u32,
    /// Event port (0 = main note/MIDI port).
    pub port: u16,
    /// Payload.
    pub body: EventBody,
}

impl Event {
    /// Creates an event on port 0.
    pub const fn new(frame: u32, body: EventBody) -> Self {
        Self {
            frame,
            port: 0,
            body,
        }
    }
}

/// Event payload.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum EventBody {
    /// Note start. `velocity` is `0.0..=1.0`; `tuning` is in cents.
    NoteOn {
        /// MIDI channel 0..=15.
        channel: u8,
        /// Key 0..=127.
        key: u8,
        /// Normalized velocity.
        velocity: f32,
        /// Note identity.
        note_id: NoteId,
        /// Fine tuning in cents.
        tuning: f32,
    },
    /// Note end. `velocity` is the normalized release velocity.
    NoteOff {
        /// MIDI channel 0..=15.
        channel: u8,
        /// Key 0..=127.
        key: u8,
        /// Normalized release velocity.
        velocity: f32,
        /// Note identity.
        note_id: NoteId,
    },
    /// Immediate note termination without release (CLAP choke).
    NoteChoke {
        /// MIDI channel 0..=15.
        channel: u8,
        /// Key 0..=127.
        key: u8,
        /// Note identity.
        note_id: NoteId,
    },
    /// Per-note expression (MPE, VST3 note expression, CLAP note expression).
    NoteExpression {
        /// MIDI channel 0..=15.
        channel: u8,
        /// Key 0..=127.
        key: u8,
        /// Note identity.
        note_id: NoteId,
        /// Expression kind.
        kind: NoteExpression,
        /// Normalized value `0.0..=1.0` (tuning: semitones).
        value: f64,
    },
    /// Polyphonic key pressure (32-bit).
    PolyPressure {
        /// MIDI channel 0..=15.
        channel: u8,
        /// Key 0..=127.
        key: u8,
        /// 32-bit value.
        value: u32,
    },
    /// Control change (32-bit value; MIDI 1.0 values are up-scaled with [`scale::up7`]).
    ControlChange {
        /// MIDI channel 0..=15.
        channel: u8,
        /// Controller number 0..=127.
        controller: u8,
        /// 32-bit value.
        value: u32,
    },
    /// Channel pressure (32-bit).
    ChannelPressure {
        /// MIDI channel 0..=15.
        channel: u8,
        /// 32-bit value.
        value: u32,
    },
    /// Pitch bend (32-bit, `0x8000_0000` = centre).
    PitchBend {
        /// MIDI channel 0..=15.
        channel: u8,
        /// 32-bit value.
        value: u32,
    },
    /// Program change with optional bank select.
    ProgramChange {
        /// MIDI channel 0..=15.
        channel: u8,
        /// Program 0..=127.
        program: u8,
        /// Bank (MSB, LSB) if a bank select accompanies the program change.
        bank: Option<(u8, u8)>,
    },
    /// Raw MIDI 1.0 message (system common/real-time or pass-through), `len` bytes valid.
    Midi1 {
        /// Message bytes.
        bytes: [u8; 3],
        /// Valid byte count 1..=3.
        len: u8,
    },
    /// MIDI 2.0 Universal MIDI Packet, `len` words valid (1..=4).
    Ump {
        /// Packet words.
        words: [u32; 4],
        /// Valid word count.
        len: u8,
    },
    /// SysEx message stored in the block's SysEx arena (`start..start + len`, without F0/F7).
    SysEx {
        /// Byte offset into the arena.
        start: u32,
        /// Byte length.
        len: u32,
    },
    /// Sample-accurate parameter change (normalized `0.0..=1.0`).
    Param {
        /// Parameter.
        id: ParamId,
        /// Normalized value.
        value: f64,
    },
}

/// Kind of per-note expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum NoteExpression {
    /// Volume (linear gain, normalized).
    Volume,
    /// Pan (0 = left, 0.5 = centre, 1 = right).
    Pan,
    /// Tuning offset in semitones.
    Tuning,
    /// Vibrato depth.
    Vibrato,
    /// Generic expression.
    Expression,
    /// Brightness (MPE CC74 / timbre).
    Brightness,
    /// Pressure (MPE channel pressure).
    Pressure,
}

/// Error returned when a fixed-capacity [`EventBuffer`] is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventOverflow;

impl fmt::Display for EventOverflow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("event buffer is full")
    }
}

impl std::error::Error for EventOverflow {}

/// Fixed-capacity event list for one block. Only [`EventBuffer::with_capacity`] allocates;
/// all other methods are real-time safe.
#[derive(Debug, Clone, Default)]
pub struct EventBuffer {
    events: Vec<Event>,
}

impl EventBuffer {
    /// Allocates room for `capacity` events. Not real-time safe.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            events: Vec::with_capacity(capacity),
        }
    }

    /// Maximum number of events.
    pub fn capacity(&self) -> usize {
        self.events.capacity()
    }

    /// Number of events.
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// `true` if empty.
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Removes all events (keeps the allocation).
    pub fn clear(&mut self) {
        self.events.clear();
    }

    /// Appends an event without reordering.
    pub fn push(&mut self, event: Event) -> Result<(), EventOverflow> {
        if self.events.len() == self.events.capacity() {
            return Err(EventOverflow);
        }
        self.events.push(event);
        Ok(())
    }

    /// Inserts keeping frame order; equal frames keep insertion order.
    pub fn insert_sorted(&mut self, event: Event) -> Result<(), EventOverflow> {
        if self.events.len() == self.events.capacity() {
            return Err(EventOverflow);
        }
        let index = self.events.partition_point(|e| e.frame <= event.frame);
        self.events.insert(index, event);
        Ok(())
    }

    /// Stable in-place sort by frame (insertion sort; no allocation, fast for nearly sorted input).
    pub fn sort_by_frame(&mut self) {
        for i in 1..self.events.len() {
            let mut j = i;
            while j > 0 && self.events[j - 1].frame > self.events[j].frame {
                self.events.swap(j - 1, j);
                j -= 1;
            }
        }
    }

    /// `true` if events are ordered by frame.
    pub fn is_sorted_by_frame(&self) -> bool {
        self.events.windows(2).all(|w| w[0].frame <= w[1].frame)
    }

    /// The events as a slice.
    pub fn as_slice(&self) -> &[Event] {
        &self.events
    }
}

/// MIDI value resolution conversion (MIDI 2.0 "min-center-max" scaling).
pub mod scale {
    /// Up-scales `value` from `src_bits` to `dst_bits` (`src_bits < dst_bits <= 32`) so that the
    /// minimum, centre and maximum map exactly.
    pub const fn up(value: u32, src_bits: u32, dst_bits: u32) -> u32 {
        let scale_bits = dst_bits - src_bits;
        let shifted = value << scale_bits;
        let center = 1u32 << (src_bits - 1);
        if value <= center {
            return shifted;
        }
        let repeat_bits = src_bits - 1;
        let repeat_mask = (1u32 << repeat_bits) - 1;
        let mut repeat = value & repeat_mask;
        if scale_bits > repeat_bits {
            repeat <<= scale_bits - repeat_bits;
        } else {
            repeat >>= repeat_bits - scale_bits;
        }
        let mut out = shifted;
        while repeat != 0 {
            out |= repeat;
            repeat >>= repeat_bits;
        }
        out
    }

    /// Down-scales `value` from `src_bits` to `dst_bits` by truncation.
    pub const fn down(value: u32, src_bits: u32, dst_bits: u32) -> u32 {
        value >> (src_bits - dst_bits)
    }

    /// 7-bit MIDI 1.0 value to 32-bit.
    pub const fn up7(value: u8) -> u32 {
        up((value & 0x7f) as u32, 7, 32)
    }

    /// 14-bit MIDI 1.0 value (pitch bend, 14-bit CC) to 32-bit.
    pub const fn up14(value: u16) -> u32 {
        up((value & 0x3fff) as u32, 14, 32)
    }

    /// 32-bit value to 7-bit.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "value >> 25 is at most 0x7f and always fits in u8"
    )]
    pub const fn down7(value: u32) -> u8 {
        down(value, 32, 7) as u8
    }

    /// 32-bit value to 14-bit.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "value >> 18 is at most 0x3fff and always fits in u16"
    )]
    pub const fn down14(value: u32) -> u16 {
        down(value, 32, 14) as u16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midi_scaling_is_exact_at_min_centre_max() {
        assert_eq!(scale::up7(0), 0);
        assert_eq!(scale::up7(64), 0x8000_0000);
        assert_eq!(scale::up7(127), 0xFFFF_FFFF);
        assert_eq!(scale::up14(0x2000), 0x8000_0000);
        assert_eq!(scale::up14(0x3FFF), 0xFFFF_FFFF);
    }

    #[test]
    fn midi_scaling_round_trips() {
        for v in 0u8..=127 {
            assert_eq!(scale::down7(scale::up7(v)), v);
        }
        for v in (0u16..=0x3FFF).step_by(7) {
            assert_eq!(scale::down14(scale::up14(v)), v);
        }
    }

    #[test]
    fn event_buffer_respects_capacity_and_order() {
        let mut buf = EventBuffer::with_capacity(3);
        let cc = |frame| {
            Event::new(
                frame,
                EventBody::ControlChange {
                    channel: 0,
                    controller: 1,
                    value: 0,
                },
            )
        };
        buf.push(cc(10)).unwrap();
        buf.push(cc(2)).unwrap();
        buf.insert_sorted(cc(5)).unwrap();
        assert_eq!(buf.push(cc(1)), Err(EventOverflow));
        buf.sort_by_frame();
        assert!(buf.is_sorted_by_frame());
        let frames: Vec<u32> = buf.as_slice().iter().map(|e| e.frame).collect();
        assert_eq!(frames, [2, 5, 10]);
    }

    #[test]
    fn sort_is_stable_for_equal_frames() {
        let mut buf = EventBuffer::with_capacity(4);
        let note_off = Event::new(
            0,
            EventBody::NoteOff {
                channel: 0,
                key: 60,
                velocity: 0.0,
                note_id: 1,
            },
        );
        let note_on = Event::new(
            0,
            EventBody::NoteOn {
                channel: 0,
                key: 60,
                velocity: 1.0,
                note_id: 2,
                tuning: 0.0,
            },
        );
        buf.push(Event::new(
            4,
            EventBody::Param {
                id: ParamId(1),
                value: 0.5,
            },
        ))
        .unwrap();
        buf.push(note_off).unwrap();
        buf.push(note_on).unwrap();
        buf.sort_by_frame();
        assert_eq!(buf.as_slice()[0], note_off);
        assert_eq!(buf.as_slice()[1], note_on);
    }

    #[test]
    fn event_stays_small() {
        assert!(
            core::mem::size_of::<Event>() <= 32,
            "Event grew to {} bytes",
            core::mem::size_of::<Event>()
        );
    }
}
