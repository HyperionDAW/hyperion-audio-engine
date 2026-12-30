//! Standard MIDI File (SMF) reader and writer, formats 0, 1 and 2.
//!
//! Events carry absolute tick positions. The reader accepts running status, sysex escapes,
//! unknown chunks and truncated files (it keeps what it could parse). The writer reproduces the
//! legacy app's byte layout (running status for repeated channel statuses, no running status
//! across meta/SysEx, an end-of-track meta with delta 0 appended when the track has none), so
//! files written by the old application are reproduced byte for byte.

#![allow(
    clippy::cast_possible_truncation,
    reason = "VLQ and header fields are masked or range-checked before every narrowing cast"
)]

use core::fmt;

/// SMF file format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Format 0: a single multi-channel track.
    SingleTrack,
    /// Format 1: simultaneous tracks sharing one tempo map (track 0 usually carries it).
    MultiTrack,
    /// Format 2: independent single-track songs.
    MultiSong,
}

impl Format {
    fn from_u16(v: u16) -> Option<Self> {
        match v {
            0 => Some(Self::SingleTrack),
            1 => Some(Self::MultiTrack),
            2 => Some(Self::MultiSong),
            _ => None,
        }
    }

    const fn to_u16(self) -> u16 {
        match self {
            Self::SingleTrack => 0,
            Self::MultiTrack => 1,
            Self::MultiSong => 2,
        }
    }
}

/// Time division of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Division {
    /// Ticks per quarter note.
    Ppq(u16),
    /// SMPTE: frames per second (24, 25, 29 for 29.97 drop, 30) and ticks per frame.
    Smpte {
        /// Frames per second.
        fps: u8,
        /// Ticks per frame.
        ticks_per_frame: u8,
    },
}

impl Division {
    fn from_u16(v: u16) -> Self {
        if v & 0x8000 == 0 {
            Self::Ppq(v)
        } else {
            Self::Smpte {
                fps: (!(v >> 8) as u8).wrapping_add(1),
                ticks_per_frame: v as u8,
            }
        }
    }

    fn to_u16(self) -> u16 {
        match self {
            Self::Ppq(p) => p & 0x7FFF,
            Self::Smpte {
                fps,
                ticks_per_frame,
            } => (u16::from(fps.wrapping_neg()) << 8) | u16::from(ticks_per_frame),
        }
    }
}

/// Payload of a track event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackEventKind {
    /// Channel voice message: `status` (0x80..=0xEF) and its data bytes.
    Midi {
        /// Status byte.
        status: u8,
        /// First data byte.
        data1: u8,
        /// Second data byte (0 for program change / channel pressure).
        data2: u8,
    },
    /// SysEx: `status` is `0xF0` or the continuation/escape `0xF7`; `data` is everything after
    /// the length field (for `F0` including the trailing `F7`).
    SysEx {
        /// `0xF0` or `0xF7`.
        status: u8,
        /// Payload bytes.
        data: Vec<u8>,
    },
    /// Meta event.
    Meta {
        /// Meta type byte.
        kind: u8,
        /// Payload.
        data: Vec<u8>,
    },
}

/// Meta event types.
pub mod meta {
    /// Sequence number.
    pub const SEQUENCE_NUMBER: u8 = 0x00;
    /// Generic text.
    pub const TEXT: u8 = 0x01;
    /// Copyright notice.
    pub const COPYRIGHT: u8 = 0x02;
    /// Sequence/track name.
    pub const TRACK_NAME: u8 = 0x03;
    /// Instrument name.
    pub const INSTRUMENT_NAME: u8 = 0x04;
    /// Lyric.
    pub const LYRIC: u8 = 0x05;
    /// Marker.
    pub const MARKER: u8 = 0x06;
    /// Cue point.
    pub const CUE_POINT: u8 = 0x07;
    /// MIDI channel prefix.
    pub const CHANNEL_PREFIX: u8 = 0x20;
    /// MIDI port.
    pub const PORT: u8 = 0x21;
    /// End of track.
    pub const END_OF_TRACK: u8 = 0x2F;
    /// Tempo, microseconds per quarter note (3 bytes).
    pub const TEMPO: u8 = 0x51;
    /// SMPTE offset.
    pub const SMPTE_OFFSET: u8 = 0x54;
    /// Time signature.
    pub const TIME_SIGNATURE: u8 = 0x58;
    /// Key signature.
    pub const KEY_SIGNATURE: u8 = 0x59;
}

impl TrackEventKind {
    /// Channel voice event from raw bytes (`bytes[0]` is the status).
    pub fn midi(bytes: &[u8]) -> Option<Self> {
        let status = *bytes.first()?;
        if !(0x80..0xF0).contains(&status) {
            return None;
        }
        Some(Self::Midi {
            status,
            data1: bytes.get(1).copied().unwrap_or(0) & 0x7F,
            data2: bytes.get(2).copied().unwrap_or(0) & 0x7F,
        })
    }

    /// Tempo meta. `us_per_quarter` above the 24-bit field (16 777 215 µs, ~3.58 BPM) is clamped
    /// to it, never truncated to its low bytes.
    pub fn tempo(us_per_quarter: u32) -> Self {
        let v = us_per_quarter.min(0x00FF_FFFF).to_be_bytes();
        Self::Meta {
            kind: meta::TEMPO,
            data: v[1..].to_vec(),
        }
    }

    /// Time signature meta with the conventional clocks-per-click 24 and 8 thirty-seconds per
    /// quarter. `denominator` is the real denominator (power of two, 1..=128).
    pub fn time_signature(numerator: u8, denominator: u16) -> Self {
        Self::time_signature_with(numerator, denominator, 24, 8)
    }

    /// Time signature meta with the bytes the legacy app wrote (`01 60` instead of `18 08`);
    /// used by the project exporter so its files stay byte-identical.
    pub fn time_signature_legacy(numerator: u8, denominator: u16) -> Self {
        Self::time_signature_with(numerator, denominator, 1, 96)
    }

    /// Time signature meta with explicit clocks-per-click and 32nds-per-quarter fields.
    pub fn time_signature_with(
        numerator: u8,
        denominator: u16,
        clocks_per_click: u8,
        thirty_seconds_per_quarter: u8,
    ) -> Self {
        let pow = denominator.max(1).next_power_of_two().trailing_zeros() as u8;
        Self::Meta {
            kind: meta::TIME_SIGNATURE,
            data: vec![numerator, pow, clocks_per_click, thirty_seconds_per_quarter],
        }
    }

    /// Track name meta.
    pub fn track_name(name: &str) -> Self {
        Self::Meta {
            kind: meta::TRACK_NAME,
            data: name.as_bytes().to_vec(),
        }
    }

    /// MIDI port meta (`FF 21 01 <port>`).
    pub fn port(port: u8) -> Self {
        Self::Meta {
            kind: meta::PORT,
            data: vec![port],
        }
    }

    /// End of track meta.
    pub fn end_of_track() -> Self {
        Self::Meta {
            kind: meta::END_OF_TRACK,
            data: Vec::new(),
        }
    }

    /// `true` for the end-of-track meta.
    pub fn is_end_of_track(&self) -> bool {
        matches!(self, Self::Meta { kind, .. } if *kind == meta::END_OF_TRACK)
    }

    /// Microseconds per quarter note if this is a tempo meta.
    pub fn as_tempo(&self) -> Option<u32> {
        match self {
            Self::Meta { kind, data } if *kind == meta::TEMPO && data.len() == 3 => {
                Some(u32::from_be_bytes([0, data[0], data[1], data[2]]))
            }
            _ => None,
        }
    }

    /// `(numerator, denominator)` if this is a time signature meta.
    pub fn as_time_signature(&self) -> Option<(u8, u16)> {
        match self {
            Self::Meta { kind, data } if *kind == meta::TIME_SIGNATURE && data.len() >= 2 => {
                Some((data[0], 1u16.checked_shl(u32::from(data[1]))?))
            }
            _ => None,
        }
    }

    /// Text of a text-like meta (types 1..=7) as lossy UTF-8.
    pub fn as_text(&self, kind: u8) -> Option<String> {
        match self {
            Self::Meta { kind: k, data } if *k == kind => {
                Some(String::from_utf8_lossy(data).into_owned())
            }
            _ => None,
        }
    }

    /// Raw MIDI 1.0 bytes of a channel voice event.
    pub fn midi_bytes(&self) -> Option<([u8; 3], usize)> {
        match *self {
            Self::Midi {
                status,
                data1,
                data2,
            } => Some((
                [status, data1, data2],
                if matches!(status & 0xF0, 0xC0 | 0xD0) {
                    2
                } else {
                    3
                },
            )),
            _ => None,
        }
    }
}

/// An event at an absolute tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackEvent {
    /// Absolute position in ticks.
    pub tick: u64,
    /// Payload.
    pub kind: TrackEventKind,
}

/// One MTrk chunk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Track {
    /// Events in file order.
    pub events: Vec<TrackEvent>,
}

impl Track {
    /// Appends an event.
    pub fn push(&mut self, tick: u64, kind: TrackEventKind) {
        self.events.push(TrackEvent { tick, kind });
    }

    /// Stable sort by tick (equal ticks keep their order).
    pub fn sort_by_tick(&mut self) {
        self.events.sort_by_key(|e| e.tick);
    }

    /// Track name (the last name meta wins, like the legacy importer).
    pub fn name(&self) -> Option<String> {
        self.events
            .iter()
            .rev()
            .find_map(|e| e.kind.as_text(meta::TRACK_NAME))
    }
}

/// Errors from reading a Standard MIDI File.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SmfError {
    /// The data does not start with an `MThd` chunk.
    NotMidiFile,
    /// The header chunk is shorter than 6 bytes or truncated.
    BadHeader,
    /// Unknown format number.
    UnknownFormat(u16),
    /// Writing: a SysEx or meta payload length does not fit the 28-bit variable-length quantity
    /// of the format ([`MAX_VLQ`]).
    ValueTooLarge(u64),
}

impl fmt::Display for SmfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotMidiFile => f.write_str("not a Standard MIDI File"),
            Self::BadHeader => f.write_str("malformed MIDI file header"),
            Self::UnknownFormat(v) => write!(f, "unknown MIDI file format {v}"),
            Self::ValueTooLarge(v) => {
                write!(f, "{v} does not fit a MIDI file variable-length quantity")
            }
        }
    }
}

/// Largest value a Standard MIDI File variable-length quantity holds (four bytes, 28 bits).
/// Deltas and payload lengths above it cannot be written.
pub const MAX_VLQ: u32 = 0x0FFF_FFFF;

/// Latest event tick the writer accepts (64 variable-length quantities, about 17.9 million
/// beats at 960 PPQ). Keeps the gap fillers of a track to at most 64; an event beyond it (a
/// saturated or corrupt position) is left out by [`MidiFile::write`] and refused by
/// [`MidiFile::try_write`].
pub const MAX_EVENT_TICK: u64 = 64 * MAX_VLQ as u64;

impl TrackEventKind {
    /// The event the writer puts between two events further apart than [`MAX_VLQ`] ticks: an
    /// empty text meta (`FF 01 00`), which carries nothing. Readers may skip it.
    pub fn gap_filler() -> Self {
        Self::Meta {
            kind: meta::TEXT,
            data: Vec::new(),
        }
    }

    /// Whether this is the event [`gap_filler`](Self::gap_filler) makes.
    pub fn is_gap_filler(&self) -> bool {
        matches!(self, Self::Meta { kind: meta::TEXT, data } if data.is_empty())
    }
}

impl std::error::Error for SmfError {}

/// A whole Standard MIDI File.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MidiFile {
    /// File format.
    pub format: Format,
    /// Time division.
    pub division: Division,
    /// Tracks in file order.
    pub tracks: Vec<Track>,
}

fn read_vlq(data: &[u8], pos: &mut usize) -> Option<u32> {
    let mut v = 0u32;
    for _ in 0..4 {
        let b = *data.get(*pos)?;
        *pos += 1;
        v = (v << 7) | u32::from(b & 0x7F);
        if b & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

/// Writes `v` in at most four bytes; values above [`MAX_VLQ`] are refused (SMF limits a
/// variable-length quantity to 28 bits and `read_vlq` stops after four bytes).
fn write_vlq(out: &mut Vec<u8>, v: u64) -> Result<(), SmfError> {
    let Ok(mut v) = u32::try_from(v) else {
        return Err(SmfError::ValueTooLarge(v));
    };
    if v > MAX_VLQ {
        return Err(SmfError::ValueTooLarge(u64::from(v)));
    }
    let mut buf = [0u8; 4];
    let mut n = 0;
    loop {
        buf[n] = (v & 0x7F) as u8;
        v >>= 7;
        n += 1;
        if v == 0 {
            break;
        }
    }
    for i in (0..n).rev() {
        out.push(buf[i] | if i > 0 { 0x80 } else { 0 });
    }
    Ok(())
}

fn parse_track(data: &[u8]) -> Track {
    let mut track = Track::default();
    let mut pos = 0usize;
    let mut tick = 0u64;
    let mut running = 0u8;
    while pos < data.len() {
        let Some(delta) = read_vlq(data, &mut pos) else {
            break;
        };
        tick += u64::from(delta);
        let Some(&first) = data.get(pos) else {
            break;
        };
        let status = if first & 0x80 != 0 {
            pos += 1;
            first
        } else if running != 0 {
            running
        } else {
            break;
        };
        match status {
            0xFF => {
                let Some(&kind) = data.get(pos) else { break };
                pos += 1;
                let Some(len) = read_vlq(data, &mut pos) else {
                    break;
                };
                let len = len as usize;
                let end = (pos + len).min(data.len());
                let truncated = pos + len > data.len();
                track.push(
                    tick,
                    TrackEventKind::Meta {
                        kind,
                        data: data[pos..end].to_vec(),
                    },
                );
                // The running status stays: writers that leave the status byte out after a meta or
                // SysEx event mean the one before it.
                pos = end;
                if truncated {
                    break;
                }
            }
            0xF0 | 0xF7 => {
                let Some(len) = read_vlq(data, &mut pos) else {
                    break;
                };
                let len = len as usize;
                let end = (pos + len).min(data.len());
                track.push(
                    tick,
                    TrackEventKind::SysEx {
                        status,
                        data: data[pos..end].to_vec(),
                    },
                );
                pos = end;
            }
            0x80..=0xEF => {
                running = status;
                let need = if matches!(status & 0xF0, 0xC0 | 0xD0) {
                    1
                } else {
                    2
                };
                let d1 = data.get(pos).copied();
                let d2 = if need == 2 {
                    data.get(pos + 1).copied()
                } else {
                    Some(0)
                };
                let (Some(d1), Some(d2)) = (d1, d2) else {
                    // Truncated message: like the legacy reader, keep what is there.
                    if let Some(d1) = d1 {
                        track.push(
                            tick,
                            TrackEventKind::Midi {
                                status,
                                data1: d1 & 0x7F,
                                data2: 0,
                            },
                        );
                    }
                    break;
                };
                pos += need;
                track.push(
                    tick,
                    TrackEventKind::Midi {
                        status,
                        data1: d1 & 0x7F,
                        data2: d2 & 0x7F,
                    },
                );
            }
            _ => break, // F1..F6, F8..FE are not valid in a file
        }
    }
    track
}

impl MidiFile {
    /// Creates an empty file.
    pub fn new(format: Format, division: Division) -> Self {
        Self {
            format,
            division,
            tracks: Vec::new(),
        }
    }

    /// Parses a Standard MIDI File.
    pub fn read(data: &[u8]) -> Result<Self, SmfError> {
        if data.len() < 8 || &data[..4] != b"MThd" {
            return Err(SmfError::NotMidiFile);
        }
        let hlen = u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as usize;
        if hlen < 6 || data.len() < 8 + 6 {
            return Err(SmfError::BadHeader);
        }
        let be16 = |o: usize| u16::from_be_bytes([data[o], data[o + 1]]);
        let format_raw = be16(8);
        let format = Format::from_u16(format_raw).ok_or(SmfError::UnknownFormat(format_raw))?;
        let division = Division::from_u16(be16(12));
        let mut pos = 8 + hlen;
        let mut tracks = Vec::new();
        while pos + 8 <= data.len() {
            let id = &data[pos..pos + 4];
            let len =
                u32::from_be_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                    as usize;
            let start = pos + 8;
            let end = start.saturating_add(len).min(data.len());
            if id == b"MTrk" {
                tracks.push(parse_track(&data[start..end]));
            }
            pos = end;
        }
        Ok(Self {
            format,
            division,
            tracks,
        })
    }

    /// `strict`: a payload too long for the format is an error; otherwise that event is left out
    /// (the rest of the file stays valid).
    fn write_track(out: &mut Vec<u8>, track: &Track, strict: bool) -> Result<(), SmfError> {
        let mut body = Vec::new();
        let mut prev_tick = 0u64;
        let mut running_status = 0u8;
        let mut end_written = false;
        for e in &track.events {
            if let TrackEventKind::SysEx { data, .. } | TrackEventKind::Meta { data, .. } = &e.kind
                && data.len() as u64 > u64::from(MAX_VLQ)
            {
                if strict {
                    return Err(SmfError::ValueTooLarge(data.len() as u64));
                }
                continue;
            }
            if e.tick > MAX_EVENT_TICK {
                // Bounds the gap fillers below: a tick near u64::MAX would need ~7e10 of them.
                if strict {
                    return Err(SmfError::ValueTooLarge(e.tick));
                }
                continue;
            }
            if e.kind.is_end_of_track() {
                end_written = true;
            }
            let mut delta = e.tick.saturating_sub(prev_tick);
            // A gap longer than one variable-length quantity is split with empty text metas
            // (about 279,620 beats at 960 PPQ per filler), so far events keep their time.
            while delta > u64::from(MAX_VLQ) {
                write_vlq(&mut body, u64::from(MAX_VLQ))?;
                body.extend_from_slice(&[0xFF, meta::TEXT, 0x00]);
                running_status = 0xFF;
                delta -= u64::from(MAX_VLQ);
            }
            write_vlq(&mut body, delta)?;
            prev_tick = prev_tick.max(e.tick);
            match &e.kind {
                TrackEventKind::Midi {
                    status,
                    data1,
                    data2,
                } => {
                    // Running status: a channel message repeats no status byte. `running_status`
                    // starts at 0, which no channel message has, so the first one always writes it.
                    if *status != running_status {
                        body.push(*status);
                    }
                    body.push(*data1);
                    if !matches!(status & 0xF0, 0xC0 | 0xD0) {
                        body.push(*data2);
                    }
                    running_status = *status;
                }
                TrackEventKind::SysEx { status, data } => {
                    body.push(*status);
                    write_vlq(&mut body, data.len() as u64)?;
                    body.extend_from_slice(data);
                    running_status = *status;
                }
                TrackEventKind::Meta { kind, data } => {
                    body.extend_from_slice(&[0xFF, *kind]);
                    write_vlq(&mut body, data.len() as u64)?;
                    body.extend_from_slice(data);
                    running_status = 0xFF;
                }
            }
        }
        if !end_written {
            body.extend_from_slice(&[0x00, 0xFF, 0x2F, 0x00]);
        }
        out.extend_from_slice(b"MTrk");
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(&body);
        Ok(())
    }

    fn write_impl(&self, strict: bool) -> Result<Vec<u8>, SmfError> {
        let mut out = Vec::new();
        out.extend_from_slice(b"MThd");
        out.extend_from_slice(&6u32.to_be_bytes());
        out.extend_from_slice(&self.format.to_u16().to_be_bytes());
        out.extend_from_slice(&(self.tracks.len().min(0xFFFF) as u16).to_be_bytes());
        out.extend_from_slice(&self.division.to_u16().to_be_bytes());
        for t in &self.tracks {
            Self::write_track(&mut out, t, strict)?;
        }
        Ok(out)
    }

    /// Serialises the file. Always a valid Standard MIDI File: gaps longer than [`MAX_VLQ`]
    /// ticks are split with [`TrackEventKind::gap_filler`] events, and a SysEx or meta event
    /// whose payload is longer than [`MAX_VLQ`] bytes (which the format cannot hold) is left
    /// out, as is an event later than [`MAX_EVENT_TICK`]. Use [`try_write`](Self::try_write) to
    /// be told about such an event instead.
    pub fn write(&self) -> Vec<u8> {
        // Lenient mode skips every value write_vlq would refuse, so it cannot fail.
        self.write_impl(false).unwrap_or_default()
    }

    /// Like [`write`](Self::write), but a payload too long for the format or an event later
    /// than [`MAX_EVENT_TICK`] is [`SmfError::ValueTooLarge`] rather than left out.
    pub fn try_write(&self) -> Result<Vec<u8>, SmfError> {
        self.write_impl(true)
    }

    /// Ticks per quarter note, or `None` for SMPTE files.
    pub fn ppq(&self) -> Option<u16> {
        match self.division {
            Division::Ppq(p) if p > 0 => Some(p),
            _ => None,
        }
    }

    /// Rescales all tick positions to `new_ppq` (rounded to the nearest tick). Returns `false`
    /// (and changes nothing) for SMPTE files or a zero resolution.
    pub fn convert_ppq(&mut self, new_ppq: u16) -> bool {
        let Some(old) = self.ppq() else {
            return false;
        };
        if new_ppq == 0 || new_ppq > 0x7FFF {
            return false;
        }
        for t in &mut self.tracks {
            for e in &mut t.events {
                let scaled = (u128::from(e.tick) * u128::from(new_ppq) * 2 + u128::from(old))
                    / (u128::from(old) * 2);
                e.tick = scaled as u64;
            }
        }
        self.division = Division::Ppq(new_ppq);
        true
    }

    /// Tempo changes `(tick, microseconds per quarter)` across all tracks, ordered by tick.
    pub fn tempo_map(&self) -> Vec<(u64, u32)> {
        let mut v: Vec<_> = self
            .tracks
            .iter()
            .flat_map(|t| &t.events)
            .filter_map(|e| e.kind.as_tempo().map(|us| (e.tick, us)))
            .collect();
        v.sort_by_key(|(t, _)| *t);
        v
    }

    /// Time signature changes `(tick, numerator, denominator)` ordered by tick.
    pub fn time_signature_map(&self) -> Vec<(u64, u8, u16)> {
        let mut v: Vec<_> = self
            .tracks
            .iter()
            .flat_map(|t| &t.events)
            .filter_map(|e| e.kind.as_time_signature().map(|(n, d)| (e.tick, n, d)))
            .collect();
        v.sort_by_key(|(t, _, _)| *t);
        v
    }

    /// Converts an absolute tick to seconds using the tempo map (default 120 BPM before the
    /// first tempo event). Returns `None` for SMPTE files (use the frame rate directly).
    pub fn ticks_to_seconds(&self, tick: u64) -> Option<f64> {
        let ppq = f64::from(self.ppq()?);
        let mut seconds = 0.0;
        let mut last_tick = 0u64;
        let mut us = 500_000.0;
        for (t, new_us) in self.tempo_map() {
            if t >= tick {
                break;
            }
            seconds += (t - last_tick) as f64 * us / 1e6 / ppq;
            last_tick = t;
            us = f64::from(new_us);
        }
        Some(seconds + (tick - last_tick) as f64 * us / 1e6 / ppq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(on: bool, key: u8, vel: u8) -> TrackEventKind {
        TrackEventKind::Midi {
            status: if on { 0x90 } else { 0x80 },
            data1: key,
            data2: vel,
        }
    }

    fn sample() -> MidiFile {
        let mut conductor = Track::default();
        conductor.push(0, TrackEventKind::track_name("HyperION - Tempo & Meter"));
        conductor.push(0, TrackEventKind::tempo(500_000));
        conductor.push(0, TrackEventKind::time_signature(4, 4));
        let mut t = Track::default();
        t.push(0, TrackEventKind::track_name("Lead"));
        t.push(0, TrackEventKind::port(1));
        t.push(0, note(true, 60, 100));
        t.push(0, note(true, 64, 100));
        t.push(480, note(false, 60, 0));
        t.push(480, note(false, 64, 0));
        t.push(
            960,
            TrackEventKind::Midi {
                status: 0xC0,
                data1: 5,
                data2: 0,
            },
        );
        let mut f = MidiFile::new(Format::MultiTrack, Division::Ppq(960));
        f.tracks = vec![conductor, t];
        f
    }

    #[test]
    fn write_read_round_trip() {
        let f = sample();
        let bytes = f.write();
        let back = MidiFile::read(&bytes).unwrap();
        // The writer appended an end-of-track meta to each track.
        let mut expected = f.clone();
        for t in &mut expected.tracks {
            t.push(0, TrackEventKind::end_of_track());
            // EOT is written with delta 0 relative to the previous event.
            let last = t.events.iter().rev().nth(1).map_or(0, |e| e.tick);
            t.events.last_mut().unwrap().tick = last;
        }
        assert_eq!(back, expected);
        assert_eq!(back.write(), bytes, "write is stable");
    }

    #[test]
    fn writer_bytes_match_legacy_layout() {
        let mut t = Track::default();
        t.push(0, note(true, 60, 100));
        t.push(0, note(true, 64, 100)); // running status
        t.push(480, note(false, 60, 0)); // new status
        t.push(
            480,
            TrackEventKind::Meta {
                kind: meta::TEXT,
                data: b"x".to_vec(),
            },
        );
        t.push(960, note(false, 64, 0)); // status again after a meta
        let mut f = MidiFile::new(Format::SingleTrack, Division::Ppq(480));
        f.tracks.push(t);
        let bytes = f.write();
        let expect: Vec<u8> = [
            b"MThd".as_slice(),
            &[0, 0, 0, 6, 0, 0, 0, 1, 0x01, 0xE0],
            b"MTrk",
            &[0, 0, 0, 26],
            &[0x00, 0x90, 60, 100],
            &[0x00, 64, 100],
            &[0x83, 0x60, 0x80, 60, 0],
            &[0x00, 0xFF, 0x01, 1, b'x'],
            &[0x83, 0x60, 0x80, 64, 0],
            &[0x00, 0xFF, 0x2F, 0x00],
        ]
        .concat();
        assert_eq!(bytes, expect);
    }

    #[test]
    fn reads_running_status_sysex_and_unknown_chunks() {
        let mut data = Vec::new();
        data.extend_from_slice(b"MThd\0\0\0\x06\0\x00\0\x01\x01\xE0");
        data.extend_from_slice(b"XXXX\0\0\0\x02ab"); // unknown chunk
        let body: Vec<u8> = vec![
            100, 0x90, 0x40, 0x40, // note on
            100, 0x40, 0x40, // running status
            0, 0xF0, 3, 0x7E, 0x7F, 0xF7, // sysex
            0, 0x41, 0x40, // running status again: the one before the sysex
        ];
        data.extend_from_slice(b"MTrk");
        data.extend_from_slice(&(body.len() as u32).to_be_bytes());
        data.extend_from_slice(&body);
        let f = MidiFile::read(&data).unwrap();
        assert_eq!(f.tracks.len(), 1);
        let e = &f.tracks[0].events;
        assert_eq!(e.len(), 4);
        assert_eq!(e[0].tick, 100);
        assert_eq!(e[1].tick, 200);
        assert!(matches!(
            e[2].kind,
            TrackEventKind::SysEx { status: 0xF0, .. }
        ));
        assert_eq!((e[3].tick, &e[3].kind), (200, &note(true, 0x41, 0x40)));
    }

    #[test]
    fn truncated_files_keep_parsed_events() {
        let bytes = sample().write();
        for cut in [bytes.len() - 1, bytes.len() - 5, bytes.len() - 9] {
            let f = MidiFile::read(&bytes[..cut]).unwrap();
            assert_eq!(f.tracks.len(), 2);
        }
        assert_eq!(
            MidiFile::read(b"RIFF....").unwrap_err(),
            SmfError::NotMidiFile
        );
        assert_eq!(
            MidiFile::read(&bytes[..10]).unwrap_err(),
            SmfError::BadHeader
        );
    }

    #[test]
    fn vlq_boundaries() {
        for v in [
            0u32,
            0x7F,
            0x80,
            0x3FFF,
            0x4000,
            0x1F_FFFF,
            0x20_0000,
            0x0FFF_FFFF,
        ] {
            let mut b = Vec::new();
            write_vlq(&mut b, u64::from(v)).unwrap();
            let mut pos = 0;
            assert_eq!(read_vlq(&b, &mut pos), Some(v));
            assert_eq!(pos, b.len());
        }
        // One above the 28-bit limit is refused, never written as five bytes.
        let mut b = Vec::new();
        for v in [u64::from(MAX_VLQ) + 1, u64::from(u32::MAX), u64::MAX] {
            assert_eq!(write_vlq(&mut b, v), Err(SmfError::ValueTooLarge(v)));
        }
        assert!(b.is_empty());
    }

    fn far_note_file(tick: u64) -> MidiFile {
        let mut t = Track::default();
        t.push(0, note(true, 60, 100));
        t.push(tick, note(true, 62, 100));
        t.push(tick + 10, note(false, 62, 0));
        let mut f = MidiFile::new(Format::SingleTrack, Division::Ppq(960));
        f.tracks.push(t);
        f
    }

    fn musical_events(f: &MidiFile) -> Vec<TrackEvent> {
        f.tracks[0]
            .events
            .iter()
            .filter(|e| !e.kind.is_gap_filler() && !e.kind.is_end_of_track())
            .cloned()
            .collect()
    }

    #[test]
    fn delta_at_the_vlq_limit_is_one_event_and_one_tick_above_is_split() {
        let at = far_note_file(u64::from(MAX_VLQ));
        let back = MidiFile::read(&at.write()).unwrap();
        assert_eq!(musical_events(&back), musical_events(&at));
        assert!(!back.tracks[0].events.iter().any(|e| e.kind.is_gap_filler()));

        let above = far_note_file(u64::from(MAX_VLQ) + 1);
        let bytes = above.write();
        let back = MidiFile::read(&bytes).unwrap();
        assert_eq!(musical_events(&back), musical_events(&above));
        let fillers: Vec<u64> = back.tracks[0]
            .events
            .iter()
            .filter(|e| e.kind.is_gap_filler())
            .map(|e| e.tick)
            .collect();
        assert_eq!(fillers, vec![u64::from(MAX_VLQ)]);
        // Running status restarts after the filler: the far note carries its status byte.
        assert_eq!(MidiFile::read(&bytes).unwrap().write(), bytes, "stable");
    }

    #[test]
    fn a_note_a_million_beats_away_keeps_its_time() {
        let far = 1_000_000 * 960;
        let f = far_note_file(far);
        let back = MidiFile::read(&f.write()).unwrap();
        assert_eq!(musical_events(&back), musical_events(&f));
        let fillers = back.tracks[0]
            .events
            .iter()
            .filter(|e| e.kind.is_gap_filler())
            .count() as u64;
        assert_eq!(fillers, far / u64::from(MAX_VLQ));
    }

    #[test]
    fn an_event_past_the_tick_limit_is_left_out_not_filled() {
        // u64::MAX once needed ~7e10 fillers (a 32 GiB body); now the event is dropped.
        let file = |on: u64, off: u64| {
            let mut t = Track::default();
            t.push(0, note(true, 60, 100));
            t.push(on, note(true, 62, 100));
            t.push(off, note(false, 62, 0));
            let mut f = MidiFile::new(Format::SingleTrack, Division::Ppq(960));
            f.tracks.push(t);
            f
        };
        for far in [MAX_EVENT_TICK + 1, u64::MAX] {
            let f = file(far, far);
            let bytes = f.write();
            assert!(bytes.len() < 1024, "{} bytes", bytes.len());
            let back = MidiFile::read(&bytes).unwrap();
            assert!(back.tracks[0].events.iter().all(|e| e.tick == 0));
            assert_eq!(f.try_write(), Err(SmfError::ValueTooLarge(far)));
        }
        let at_limit = file(MAX_EVENT_TICK - 10, MAX_EVENT_TICK);
        let back = MidiFile::read(&at_limit.try_write().unwrap()).unwrap();
        assert_eq!(musical_events(&back), musical_events(&at_limit));
    }

    #[test]
    fn smpte_division_round_trips() {
        for fps in [24u8, 25, 29, 30] {
            let d = Division::Smpte {
                fps,
                ticks_per_frame: 40,
            };
            assert_eq!(Division::from_u16(d.to_u16()), d);
        }
        assert_eq!(
            Division::from_u16(0xE728),
            Division::Smpte {
                fps: 25,
                ticks_per_frame: 40
            }
        );
    }

    #[test]
    fn tempo_map_and_conversions() {
        let mut f = MidiFile::new(Format::MultiTrack, Division::Ppq(480));
        let mut t = Track::default();
        t.push(0, TrackEventKind::tempo(500_000)); // 120 BPM
        t.push(480, TrackEventKind::tempo(250_000)); // 240 BPM
        f.tracks.push(t);
        assert_eq!(f.tempo_map(), [(0, 500_000), (480, 250_000)]);
        let s = f.ticks_to_seconds(960).unwrap();
        assert!((s - 0.75).abs() < 1e-12, "{s}");
        assert!(f.convert_ppq(960));
        assert_eq!(f.tempo_map()[1].0, 960);
        assert_eq!(f.ppq(), Some(960));
        let ts = TrackEventKind::time_signature(6, 8);
        assert_eq!(ts.as_time_signature(), Some((6, 8)));
    }

    #[test]
    fn convert_ppq_rounds_to_nearest() {
        let mut f = MidiFile::new(Format::SingleTrack, Division::Ppq(480));
        let mut t = Track::default();
        t.push(1, note(true, 60, 1)); // 1 * 96/480 = 0.2 -> 0
        t.push(3, note(false, 60, 0)); // 0.6 -> 1
        f.tracks.push(t);
        assert!(f.convert_ppq(96));
        let ticks: Vec<u64> = f.tracks[0].events.iter().map(|e| e.tick).collect();
        assert_eq!(ticks, [0, 1]);
    }

    #[test]
    fn track_name_last_wins() {
        let mut t = Track::default();
        t.push(0, TrackEventKind::track_name("a"));
        t.push(10, TrackEventKind::track_name("b"));
        assert_eq!(t.name().as_deref(), Some("b"));
    }

    #[test]
    fn running_status_goes_on_after_a_meta_or_sysex_event() {
        let track = [
            0x00, 0x90, 60, 100, // note on
            0x10, 0xFF, 0x01, 0x02, b'h', b'i', // text
            0x10, 60, 0, // running status: note off
            0x00, 0xF0, 0x02, 0x01, 0xF7, // SysEx
            0x00, 64, 90, // running status: note on
            0x00, 0xFF, 0x2F, 0x00,
        ];
        let t = parse_track(&track);
        let midi: Vec<_> = t
            .events
            .iter()
            .filter(|e| matches!(e.kind, TrackEventKind::Midi { .. }))
            .map(|e| (e.tick, e.kind.clone()))
            .collect();
        assert_eq!(
            midi,
            [
                (0, note(true, 60, 100)),
                (32, note(true, 60, 0)),
                (32, note(true, 64, 90)),
            ]
        );
        assert_eq!(t.events.len(), 6);
    }
}
