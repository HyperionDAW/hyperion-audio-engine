//! Streaming MIDI 1.0 byte-stream parser.
//!
//! Handles running status, system real-time bytes interleaved inside any other message
//! (including SysEx), SysEx split over several `push_slice` calls, and orphaned data bytes.
//! After construction the parser never allocates: the SysEx buffer is reserved up front and
//! over-long SysEx messages are dropped (and counted) instead of growing it.

/// A complete message produced by [`Midi1Parser`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Midi1Item<'a> {
    /// A channel-voice, system-common or system-real-time message (1..=3 bytes).
    Message(&'a [u8]),
    /// A complete SysEx message including the leading `F0` and trailing `F7`.
    SysEx(&'a [u8]),
}

/// Number of data bytes that follow `status`, or `None` for statuses that never carry data
/// bytes in a stream (`F0`, `F7`, undefined statuses).
pub const fn data_len(status: u8) -> Option<usize> {
    match status {
        0x80..=0xBF | 0xE0..=0xEF => Some(2),
        0xC0..=0xDF => Some(1),
        0xF1 | 0xF3 => Some(1),
        0xF2 => Some(2),
        0xF6 | 0xF8..=0xFF => Some(0),
        _ => None,
    }
}

/// Counters for data the parser had to discard.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParserStats {
    /// Data bytes with no status to attach to.
    pub orphan_bytes: u64,
    /// SysEx messages that were cut off by a new status byte before `F7`.
    pub truncated_sysex: u64,
    /// SysEx messages dropped because they exceeded the configured maximum size.
    pub oversized_sysex: u64,
}

/// MIDI 1.0 byte-stream parser.
#[derive(Debug, Clone)]
pub struct Midi1Parser {
    running: u8,
    data: [u8; 2],
    have: usize,
    in_sysex: bool,
    overflow: bool,
    sysex: Vec<u8>,
    max_sysex: usize,
    stats: ParserStats,
}

impl Midi1Parser {
    /// Default maximum SysEx size (bytes, including `F0`/`F7`).
    pub const DEFAULT_MAX_SYSEX: usize = 64 * 1024;

    /// Creates a parser that accepts SysEx messages up to `max_sysex` bytes. Allocates once.
    pub fn new(max_sysex: usize) -> Self {
        Self {
            running: 0,
            data: [0; 2],
            have: 0,
            in_sysex: false,
            overflow: false,
            sysex: Vec::with_capacity(max_sysex.max(2)),
            max_sysex: max_sysex.max(2),
            stats: ParserStats::default(),
        }
    }

    /// Discard counters.
    pub fn stats(&self) -> ParserStats {
        self.stats
    }

    /// Forgets running status and any partial message (use after a port reset).
    pub fn reset(&mut self) {
        self.running = 0;
        self.have = 0;
        self.in_sysex = false;
        self.overflow = false;
        self.sysex.clear();
    }

    fn abort_sysex(&mut self) {
        if self.in_sysex {
            if self.overflow {
                self.stats.oversized_sysex += 1;
            } else {
                self.stats.truncated_sysex += 1;
            }
            self.in_sysex = false;
            self.overflow = false;
            self.sysex.clear();
        }
    }

    /// Feeds a slice of bytes; `out` is called for every completed message.
    pub fn push_slice(&mut self, bytes: &[u8], out: &mut impl FnMut(Midi1Item<'_>)) {
        for &b in bytes {
            self.push(b, out);
        }
    }

    /// Feeds one byte.
    pub fn push(&mut self, byte: u8, out: &mut impl FnMut(Midi1Item<'_>)) {
        if byte >= 0xF8 {
            // Real-time bytes may appear anywhere and do not disturb running status or SysEx.
            out(Midi1Item::Message(&[byte]));
            return;
        }
        if byte < 0x80 {
            self.push_data(byte, out);
            return;
        }
        match byte {
            0xF0 => {
                self.abort_sysex();
                self.running = 0;
                self.have = 0;
                self.in_sysex = true;
                self.sysex.push(0xF0);
            }
            0xF7 => {
                if self.in_sysex {
                    self.in_sysex = false;
                    if self.overflow {
                        self.overflow = false;
                        self.stats.oversized_sysex += 1;
                    } else {
                        self.sysex.push(0xF7);
                        out(Midi1Item::SysEx(&self.sysex));
                    }
                    self.sysex.clear();
                }
            }
            _ => {
                self.abort_sysex();
                self.have = 0;
                match data_len(byte) {
                    Some(0) => {
                        // F6 tune request: complete immediately, cancels running status.
                        self.running = 0;
                        out(Midi1Item::Message(&[byte]));
                    }
                    Some(_) => self.running = byte,
                    None => self.running = 0, // F4/F5 undefined
                }
            }
        }
    }

    fn push_data(&mut self, byte: u8, out: &mut impl FnMut(Midi1Item<'_>)) {
        if self.in_sysex {
            if self.overflow || self.sysex.len() + 1 >= self.max_sysex {
                self.overflow = true;
            } else {
                self.sysex.push(byte);
            }
            return;
        }
        let Some(need) = data_len(self.running).filter(|n| *n > 0) else {
            self.stats.orphan_bytes += 1;
            return;
        };
        self.data[self.have] = byte;
        self.have += 1;
        if self.have == need {
            self.have = 0;
            let status = self.running;
            if status >= 0xF0 {
                // System common messages do not keep running status.
                self.running = 0;
            }
            let msg = [status, self.data[0], self.data[1]];
            out(Midi1Item::Message(&msg[..=need]));
        }
    }
}

impl Default for Midi1Parser {
    fn default() -> Self {
        Self::new(Self::DEFAULT_MAX_SYSEX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(parser: &mut Midi1Parser, bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        parser.push_slice(bytes, &mut |item| match item {
            Midi1Item::Message(m) | Midi1Item::SysEx(m) => out.push(m.to_vec()),
        });
        out
    }

    #[test]
    fn running_status_repeats_last_status() {
        let mut p = Midi1Parser::default();
        let got = parse(&mut p, &[0x90, 60, 100, 62, 90, 0x80, 60, 0]);
        assert_eq!(
            got,
            [vec![0x90, 60, 100], vec![0x90, 62, 90], vec![0x80, 60, 0]]
        );
    }

    #[test]
    fn realtime_interleaves_without_breaking_messages() {
        let mut p = Midi1Parser::default();
        let got = parse(&mut p, &[0x90, 0xF8, 60, 0xFE, 100, 0xF8, 62, 90]);
        assert_eq!(
            got,
            [
                vec![0xF8],
                vec![0xFE],
                vec![0x90, 60, 100],
                vec![0xF8],
                vec![0x90, 62, 90]
            ]
        );
    }

    #[test]
    fn sysex_split_across_calls_with_interleaved_realtime() {
        let mut p = Midi1Parser::default();
        let mut got = parse(&mut p, &[0xF0, 0x7E, 0x7F]);
        assert!(got.is_empty());
        got.extend(parse(&mut p, &[0xF8, 0x06, 0x01]));
        got.extend(parse(&mut p, &[0xF7]));
        assert_eq!(got, [vec![0xF8], vec![0xF0, 0x7E, 0x7F, 0x06, 0x01, 0xF7]]);
    }

    #[test]
    fn sysex_cancels_running_status_and_system_common_has_none() {
        let mut p = Midi1Parser::default();
        let got = parse(&mut p, &[0x90, 60, 100, 0xF0, 1, 0xF7, 61, 100]);
        assert_eq!(got, [vec![0x90, 60, 100], vec![0xF0, 1, 0xF7]]);
        assert_eq!(p.stats().orphan_bytes, 2);
        let got = parse(&mut p, &[0xF2, 1, 2, 3, 4]);
        assert_eq!(got, [vec![0xF2, 1, 2]]);
    }

    #[test]
    fn truncated_sysex_is_dropped_by_next_status() {
        let mut p = Midi1Parser::default();
        let got = parse(&mut p, &[0xF0, 1, 2, 0x90, 60, 100]);
        assert_eq!(got, [vec![0x90, 60, 100]]);
        assert_eq!(p.stats().truncated_sysex, 1);
    }

    #[test]
    fn oversized_sysex_is_dropped_without_growing() {
        let mut p = Midi1Parser::new(8);
        let cap = p.sysex.capacity();
        let mut bytes = vec![0xF0];
        bytes.extend(std::iter::repeat_n(5u8, 100));
        bytes.push(0xF7);
        bytes.extend([0x90, 60, 1]);
        let got = parse(&mut p, &bytes);
        assert_eq!(got, [vec![0x90, 60, 1]]);
        assert_eq!(p.stats().oversized_sysex, 1);
        assert_eq!(p.sysex.capacity(), cap);
    }

    #[test]
    fn tune_request_and_two_byte_messages() {
        let mut p = Midi1Parser::default();
        let got = parse(&mut p, &[0xF6, 0xC3, 9, 0xD1, 40, 0xE2, 1, 2, 3, 4]);
        assert_eq!(
            got,
            [
                vec![0xF6],
                vec![0xC3, 9],
                vec![0xD1, 40],
                vec![0xE2, 1, 2],
                vec![0xE2, 3, 4]
            ]
        );
    }
}
