//! LV2 atom sequence buffers for event ports (MIDI in and out).
//!
//! An [`AtomSequence`] is one port buffer, allocated once with a fixed capacity and 8-byte
//! aligned as the atom format requires. Per block the host either fills an input sequence
//! ([`AtomSequence::clear_input`], then [`AtomSequence::push_event`]) or hands the plug-in an
//! empty output chunk ([`AtomSequence::prepare_output`]) and reads what it wrote
//! ([`AtomSequence::events`]). None of these allocate, so they may run on the audio thread.
//!
//! Layout (LV2 atom specification): a sequence is an atom header (`size`, `type`), a body
//! header (`unit`, `pad`), then events, each a 64-bit frame time, an atom header and its bytes
//! padded to 8. The atom `size` counts the bytes after the atom header.

use std::ffi::c_void;

/// URI of `atom:Sequence`.
pub const ATOM_SEQUENCE: &str = "http://lv2plug.in/ns/ext/atom#Sequence";
/// URI of `atom:Chunk` (an output port's empty buffer).
pub const ATOM_CHUNK: &str = "http://lv2plug.in/ns/ext/atom#Chunk";
/// URI of `midi:MidiEvent`.
pub const MIDI_EVENT: &str = "http://lv2plug.in/ns/ext/midi#MidiEvent";

/// Atom header plus sequence body header.
const SEQUENCE_HEADER: usize = 16;
/// Atom header only.
const ATOM_HEADER: usize = 8;
/// Event time plus the event's atom header.
const EVENT_HEADER: usize = 16;

const fn pad8(n: usize) -> usize {
    (n + 7) & !7
}

/// One event port buffer.
#[derive(Debug, Clone)]
pub struct AtomSequence {
    words: Box<[u64]>,
    /// The chunk type an output was offered with: still there after the block, the plug-in
    /// wrote nothing.
    offered: Option<u32>,
}

impl AtomSequence {
    /// A buffer of at least `capacity` bytes (rounded up to 8, never below the headers).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let bytes = pad8(capacity.max(SEQUENCE_HEADER));
        Self {
            words: vec![0; bytes / 8].into_boxed_slice(),
            offered: None,
        }
    }

    /// Capacity in bytes.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.words.len() * 8
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: a `u64` slice is valid as bytes for 8 times its length; `u8` has no
        // alignment needs and every bit pattern is a valid `u8`.
        unsafe { core::slice::from_raw_parts(self.words.as_ptr().cast::<u8>(), self.capacity()) }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        let len = self.capacity();
        // SAFETY: as in `bytes`; the borrow of `self` keeps the view unique.
        unsafe { core::slice::from_raw_parts_mut(self.words.as_mut_ptr().cast::<u8>(), len) }
    }

    fn read_u32(&self, at: usize) -> Option<u32> {
        let b = self.bytes().get(at..at + 4)?;
        Some(u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn write_u32(&mut self, at: usize, value: u32) {
        if let Some(b) = self.bytes_mut().get_mut(at..at + 4) {
            b.copy_from_slice(&value.to_ne_bytes());
        }
    }

    /// Bytes in use: headers plus events.
    fn used(&self) -> usize {
        self.read_u32(0)
            .map_or(SEQUENCE_HEADER, |size| ATOM_HEADER + size as usize)
            .min(self.capacity())
    }

    /// Starts an empty input sequence with frame time stamps.
    pub fn clear_input(&mut self, sequence_type: u32) {
        self.write_u32(0, 8);
        self.write_u32(4, sequence_type);
        self.offered = None;
        self.write_u32(8, 0);
        self.write_u32(12, 0);
    }

    /// Appends an event at `frame` (events must come in time order). `false` when it does not
    /// fit; the sequence is unchanged then.
    pub fn push_event(&mut self, frame: i64, event_type: u32, data: &[u8]) -> bool {
        let at = self.used();
        let Ok(size) = u32::try_from(data.len()) else {
            return false;
        };
        let end = at + EVENT_HEADER + pad8(data.len());
        if end > self.capacity() {
            return false;
        }
        let bytes = self.bytes_mut();
        bytes[at..at + 8].copy_from_slice(&frame.to_ne_bytes());
        bytes[at + 8..at + 12].copy_from_slice(&size.to_ne_bytes());
        bytes[at + 12..at + 16].copy_from_slice(&event_type.to_ne_bytes());
        bytes[at + 16..at + 16 + data.len()].copy_from_slice(data);
        bytes[at + 16 + data.len()..end].fill(0);
        // `end` fits the capacity, which fits a `u32` atom size for any real buffer.
        self.write_u32(0, u32::try_from(end - ATOM_HEADER).unwrap_or(u32::MAX));
        true
    }

    /// Prepares the buffer for an output port: an empty chunk whose size is the space the
    /// plug-in may write into.
    pub fn prepare_output(&mut self, chunk_type: u32) {
        let space = u32::try_from(self.capacity() - ATOM_HEADER).unwrap_or(u32::MAX);
        self.write_u32(0, space);
        self.write_u32(4, chunk_type);
        self.offered = Some(chunk_type);
    }

    /// The events of the sequence as `(frame, type, bytes)`, in buffer order. Reading stops at
    /// the first event that does not fit the buffer, so a plug-in that wrote garbage cannot
    /// make this read out of bounds.
    pub fn events(&self) -> impl Iterator<Item = (i64, u32, &[u8])> {
        let bytes = self.bytes();
        let untouched = self.offered.is_some() && self.read_u32(4) == self.offered;
        let end = if untouched { 0 } else { self.used() };
        let mut at = SEQUENCE_HEADER;
        core::iter::from_fn(move || {
            let header = bytes
                .get(at..at + EVENT_HEADER)
                .filter(|_| at + EVENT_HEADER <= end)?;
            let frame = i64::from_ne_bytes(header[0..8].try_into().ok()?);
            let size = u32::from_ne_bytes(header[8..12].try_into().ok()?) as usize;
            let kind = u32::from_ne_bytes(header[12..16].try_into().ok()?);
            let data_at = at + EVENT_HEADER;
            let data = bytes.get(data_at..data_at.checked_add(size)?)?;
            if data_at + size > end {
                return None;
            }
            at = data_at + pad8(size);
            Some((frame, kind, data))
        })
    }

    /// The buffer for `connect_port`.
    pub fn as_mut_ptr(&mut self) -> *mut c_void {
        self.words.as_mut_ptr().cast()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEQUENCE: u32 = 7;
    const CHUNK: u32 = 8;
    const MIDI: u32 = 9;

    #[test]
    fn input_events_round_trip_in_order_and_padded() {
        let mut buffer = AtomSequence::with_capacity(64);
        buffer.clear_input(SEQUENCE);
        assert_eq!(buffer.events().count(), 0);
        assert!(buffer.push_event(0, MIDI, &[0x90, 60, 100]));
        assert!(buffer.push_event(32, MIDI, &[0x80, 60, 0]));
        // 16 + 2 * (16 + 8) = 64: full.
        assert!(!buffer.push_event(40, MIDI, &[0xB0, 1, 2]));
        let events: Vec<_> = buffer.events().collect();
        assert_eq!(
            events,
            vec![
                (0, MIDI, &[0x90, 60, 100][..]),
                (32, MIDI, &[0x80, 60, 0][..])
            ]
        );
        assert_eq!(buffer.read_u32(0), Some(56));
        assert_eq!(buffer.read_u32(4), Some(SEQUENCE));
        buffer.clear_input(SEQUENCE);
        assert_eq!(buffer.events().count(), 0);
    }

    /// A plug-in that writes nothing in a block leaves the empty chunk as it was: the events of
    /// the block before are still behind it and must not play again.
    #[test]
    fn an_output_the_plug_in_left_alone_has_no_events() {
        let mut buffer = AtomSequence::with_capacity(64);
        buffer.prepare_output(CHUNK);
        // The plug-in writes a sequence over the chunk.
        buffer.write_u32(0, 8);
        buffer.write_u32(4, SEQUENCE);
        assert!(buffer.push_event(3, MIDI, &[0x90, 60, 100]));
        assert_eq!(buffer.events().count(), 1);
        buffer.prepare_output(CHUNK);
        assert_eq!(buffer.events().count(), 0);
    }

    #[test]
    fn output_buffers_offer_their_space_and_reads_stay_in_bounds() {
        let mut buffer = AtomSequence::with_capacity(48);
        buffer.prepare_output(CHUNK);
        assert_eq!(buffer.read_u32(0), Some(40));
        assert_eq!(buffer.read_u32(4), Some(CHUNK));
        // The plug-in writes a sequence with one event whose size overruns the buffer.
        buffer.clear_input(SEQUENCE);
        assert!(buffer.push_event(5, MIDI, &[1, 2, 3, 4]));
        buffer.write_u32(SEQUENCE_HEADER + 8, 4096);
        assert_eq!(buffer.events().count(), 0);
        // A size field past the capacity is clamped as well.
        buffer.write_u32(0, u32::MAX);
        assert_eq!(buffer.events().count(), 0);
        assert_eq!(AtomSequence::with_capacity(1).capacity(), 16);
    }
}
