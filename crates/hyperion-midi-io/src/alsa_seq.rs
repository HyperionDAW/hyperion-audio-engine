//! Linux ALSA sequencer backend.
//!
//! The system `libasound` is linked dynamically through the `alsa` crate (Linux only, never
//! static or vendored: libasound is LGPL). The backend
//! itself lives in the Linux-only submodule; this file holds the pure logic (event decoding and
//! encoding, port ids, queue time conversion), which builds and is unit-tested on every
//! platform.
//!
//! * `AlsaSeqBackend` opens a sequencer client named "HyperION" for the port list. Readable
//!   ports are inputs, writable ports are outputs. Our own client, the System client (0) and
//!   ports marked no-export are skipped. Port ids are `client:port` followed by a space and the
//!   client name (`"24:0 Launchkey MK3"`, see [`format_port_id`]); when the client number has
//!   moved (device replugged, other boot order) a saved id still finds the port by client name
//!   and port number ([`match_port_id`]).
//! * Each input connection is its own client with one private port, subscribed from the source
//!   with real-time queue timestamps (`SND_SEQ_TIME_STAMP_REAL`). A reader thread polls the
//!   client's descriptors, decodes each event to MIDI 1.0 bytes ([`SeqMessage`],
//!   [`SysexAssembler`]) and converts the queue stamp to the host clock ([`QueueClock`]); events
//!   without a stamp get the host clock at the time they were read. Dropping the connection
//!   stops and joins the thread, and closing the client removes the port and subscription.
//! * Each output connection is its own client with one private port subscribed to the
//!   destination. A message with no time, or a time already past, is sent direct; a future
//!   time is scheduled on the client's real-time queue, so the kernel sends it on time.
//!   SysEx goes out in pieces of [`SYSEX_CHUNK`] bytes. UMP is converted to MIDI 1.0.
//! * Hot-plug: a client subscribed to the System announce port (0:1). On port or client
//!   start, exit or change events its reader thread lists the ports again and reports the
//!   difference.
//! * Virtual ports (`AlsaSeqBackend::create_virtual_port`, the same shape as the Windows
//!   `WmsBackend::create_virtual_port`): a client named after the port with one exported port
//!   that other applications subscribe to: readable (`SUBS_READ`) when HyperION sends,
//!   writable (`SUBS_WRITE`) when it receives.
//! * Not done yet: UMP (MIDI 2.0) ports of ALSA 1.2.10+ kernels. Ports report MIDI 1.0 only.
//!
//! Status: compiled and unit-tested on Linux; not yet run against a real sequencer (the
//! Linux tests skip when `/dev/snd/seq` is missing).

#![allow(
    clippy::cast_possible_truncation,
    reason = "MIDI data bytes: every narrowing cast is preceded by a mask or a clamp"
)]

use std::time::Duration;

use hyperion_midi::parser::data_len;
use hyperion_midi::ump::{self, Sysex7Reassembler, Ump, UmpStream};

use crate::MidiIoError;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{AlsaSeqBackend, VirtualPort, VirtualPortConfig, is_available};

/// Client name of the sequencer clients the backend opens (virtual ports are named after the
/// port instead).
pub const CLIENT_NAME: &str = "HyperION";

/// The System client (timer and announce ports); never listed.
pub const SYSTEM_CLIENT: i32 = 0;

/// Largest SysEx piece sent in one sequencer event.
pub const SYSEX_CHUNK: usize = 256;

/// Largest SysEx message the input side reassembles; longer ones are dropped and reported.
pub const MAX_SYSEX: usize = 256 * 1024;

/// Longest ALSA client or port name in bytes (64 with the terminating NUL).
pub const MAX_NAME_BYTES: usize = 63;

// ---------------------------------------------------------------------------------------------
// Port ids and capabilities
// ---------------------------------------------------------------------------------------------

/// `SND_SEQ_PORT_CAP_READ`.
pub const CAP_READ: u32 = 1 << 0;
/// `SND_SEQ_PORT_CAP_WRITE`.
pub const CAP_WRITE: u32 = 1 << 1;
/// `SND_SEQ_PORT_CAP_SUBS_READ`.
pub const CAP_SUBS_READ: u32 = 1 << 5;
/// `SND_SEQ_PORT_CAP_SUBS_WRITE`.
pub const CAP_SUBS_WRITE: u32 = 1 << 6;
/// `SND_SEQ_PORT_CAP_NO_EXPORT`.
pub const CAP_NO_EXPORT: u32 = 1 << 7;

/// Which directions a port with capability bits `caps` of client `client` is listed in, as
/// `(input, output)`. Our own client (`own_client`), the System client and no-export ports are
/// not listed at all. A port is an input when others may read from it and subscribe to it, an
/// output when others may write to it and subscribe to it.
#[must_use]
pub fn listed_directions(client: i32, own_client: i32, caps: u32) -> (bool, bool) {
    if client == own_client || client == SYSTEM_CLIENT || caps & CAP_NO_EXPORT != 0 {
        return (false, false);
    }
    let both = |a: u32, b: u32| caps & a != 0 && caps & b != 0;
    (
        both(CAP_READ, CAP_SUBS_READ),
        both(CAP_WRITE, CAP_SUBS_WRITE),
    )
}

/// The port id `client:port`, followed by a space and the client name when it has one.
#[must_use]
pub fn format_port_id(client: i32, port: i32, client_name: &str) -> String {
    let name = client_name.trim();
    if name.is_empty() {
        format!("{client}:{port}")
    } else {
        format!("{client}:{port} {name}")
    }
}

/// A port id split into its parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedPortId<'a> {
    /// Client number.
    pub client: i32,
    /// Port number.
    pub port: i32,
    /// Client name, `None` when the id has none.
    pub client_name: Option<&'a str>,
}

/// Parses an id made by [`format_port_id`]. `None` when it does not start with
/// `client:port` (both 0..=255).
#[must_use]
pub fn parse_port_id(id: &str) -> Option<ParsedPortId<'_>> {
    let id = id.trim();
    let (address, name) = match id.split_once(' ') {
        Some((address, name)) => (address, Some(name.trim()).filter(|n| !n.is_empty())),
        None => (id, None),
    };
    let (client, port) = address.split_once(':')?;
    let number = |s: &str| s.parse::<u8>().ok().map(i32::from);
    Some(ParsedPortId {
        client: number(client)?,
        port: number(port)?,
        client_name: name,
    })
}

/// Finds the port a (possibly saved) id refers to among `candidates` (ids of one direction).
/// In order: the same id; the same `client:port` when `wanted` carries no client name; the
/// only candidate with the same client name and port number (the client number changed).
/// Returns the candidate's index.
#[must_use]
pub fn match_port_id(wanted: &str, candidates: &[&str]) -> Option<usize> {
    let wanted_trimmed = wanted.trim();
    if let Some(i) = candidates.iter().position(|c| c.trim() == wanted_trimmed) {
        return Some(i);
    }
    let parsed = parse_port_id(wanted)?;
    let parsed_candidates: Vec<Option<ParsedPortId<'_>>> =
        candidates.iter().map(|c| parse_port_id(c)).collect();
    let Some(name) = parsed.client_name else {
        return parsed_candidates
            .iter()
            .position(|c| c.is_some_and(|c| c.client == parsed.client && c.port == parsed.port));
    };
    let mut same_name = parsed_candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.is_some_and(|c| c.client_name == Some(name) && c.port == parsed.port));
    let (first, _) = same_name.next()?;
    same_name.next().is_none().then_some(first)
}

/// Cuts `name` (trimmed) to at most [`MAX_NAME_BYTES`] bytes on a character boundary;
/// `fallback` when it is empty.
#[must_use]
pub fn seq_name(name: &str, fallback: &str) -> String {
    let trimmed = name.trim();
    let source = if trimmed.is_empty() {
        fallback
    } else {
        trimmed
    };
    let mut out = String::new();
    for c in source.chars() {
        if out.len() + c.len_utf8() > MAX_NAME_BYTES {
            break;
        }
        out.push(c);
    }
    out.trim_end().to_owned()
}

/// Maps a positive errno from a sequencer call to an error. `port` names the port the call was
/// about, if any.
#[must_use]
pub fn errno_error(errno: i32, what: &str, port: Option<&str>) -> MidiIoError {
    const EPERM: i32 = 1;
    const ENOENT: i32 = 2;
    const ENXIO: i32 = 6;
    const EBUSY: i32 = 16;
    const EINVAL: i32 = 22;
    match (errno, port) {
        (EBUSY | EPERM, Some(p)) => MidiIoError::PortBusy(p.to_owned()),
        (ENOENT | ENXIO | EINVAL, Some(p)) => MidiIoError::PortNotFound(p.to_owned()),
        _ => MidiIoError::Backend {
            code: -i64::from(errno),
            message: what.to_owned(),
        },
    }
}

// ---------------------------------------------------------------------------------------------
// Events <-> MIDI 1.0 bytes
// ---------------------------------------------------------------------------------------------

/// A fixed-size sequencer event in MIDI 1.0 terms: the event types the backend reads and
/// writes, with their data fields. SysEx (variable length) is handled by [`SysexAssembler`]
/// and [`SYSEX_CHUNK`]. Values are as ALSA stores them (pitch bend -8192..=8191, 14-bit
/// controller and parameter values).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeqMessage {
    /// `SND_SEQ_EVENT_NOTEON` (also `NOTE`).
    NoteOn {
        /// Channel 0..=15.
        channel: u8,
        /// Key.
        note: u8,
        /// Velocity (0 means note-off in MIDI 1.0 and is kept as it is).
        velocity: u8,
    },
    /// `SND_SEQ_EVENT_NOTEOFF`.
    NoteOff {
        /// Channel 0..=15.
        channel: u8,
        /// Key.
        note: u8,
        /// Release velocity.
        velocity: u8,
    },
    /// `SND_SEQ_EVENT_KEYPRESS`.
    KeyPressure {
        /// Channel 0..=15.
        channel: u8,
        /// Key.
        note: u8,
        /// Pressure.
        pressure: u8,
    },
    /// `SND_SEQ_EVENT_CONTROLLER`.
    Controller {
        /// Channel 0..=15.
        channel: u8,
        /// Controller number.
        param: u32,
        /// Value.
        value: i32,
    },
    /// `SND_SEQ_EVENT_CONTROL14`: a 14-bit controller (MSB on `param`, LSB on `param + 32`
    /// when `param < 32`).
    Control14 {
        /// Channel 0..=15.
        channel: u8,
        /// Controller number.
        param: u32,
        /// 14-bit value.
        value: i32,
    },
    /// `SND_SEQ_EVENT_REGPARAM`: a registered parameter (CC 101/100, data entry 6/38).
    Rpn {
        /// Channel 0..=15.
        channel: u8,
        /// 14-bit parameter number.
        param: u32,
        /// 14-bit value.
        value: i32,
    },
    /// `SND_SEQ_EVENT_NONREGPARAM`: a non-registered parameter (CC 99/98, data entry 6/38).
    Nrpn {
        /// Channel 0..=15.
        channel: u8,
        /// 14-bit parameter number.
        param: u32,
        /// 14-bit value.
        value: i32,
    },
    /// `SND_SEQ_EVENT_PGMCHANGE`.
    ProgramChange {
        /// Channel 0..=15.
        channel: u8,
        /// Program.
        program: i32,
    },
    /// `SND_SEQ_EVENT_CHANPRESS`.
    ChannelPressure {
        /// Channel 0..=15.
        channel: u8,
        /// Pressure.
        value: i32,
    },
    /// `SND_SEQ_EVENT_PITCHBEND`.
    PitchBend {
        /// Channel 0..=15.
        channel: u8,
        /// -8192..=8191 (0 is the centre).
        value: i32,
    },
    /// `SND_SEQ_EVENT_SONGPOS` (14-bit MIDI beats).
    SongPosition(i32),
    /// `SND_SEQ_EVENT_SONGSEL`.
    SongSelect(i32),
    /// `SND_SEQ_EVENT_QFRAME` (the data byte of an MTC quarter frame).
    QuarterFrame(i32),
    /// `SND_SEQ_EVENT_TUNE_REQUEST`.
    TuneRequest,
    /// `SND_SEQ_EVENT_CLOCK`.
    Clock,
    /// `SND_SEQ_EVENT_START`.
    Start,
    /// `SND_SEQ_EVENT_CONTINUE`.
    Continue,
    /// `SND_SEQ_EVENT_STOP`.
    Stop,
    /// `SND_SEQ_EVENT_SENSING`.
    ActiveSensing,
    /// `SND_SEQ_EVENT_RESET`.
    Reset,
}

fn seven(v: i32) -> u8 {
    (v & 0x7F) as u8
}

/// `(msb, lsb)` of a 14-bit value (clamped to 0..=0x3FFF).
fn fourteen(v: i32) -> (u8, u8) {
    let v = v.clamp(0, 0x3FFF);
    (seven(v >> 7), seven(v))
}

impl SeqMessage {
    /// Calls `out` with each complete MIDI 1.0 message the event stands for: one message, or
    /// two to four controller messages for 14-bit controllers and (N)RPNs.
    pub fn to_midi1(&self, out: &mut impl FnMut(&[u8])) {
        let cv = |kind: u8, channel: u8| kind | (channel & 0x0F);
        match *self {
            Self::NoteOn {
                channel,
                note,
                velocity,
            } => out(&[cv(0x90, channel), note & 0x7F, velocity & 0x7F]),
            Self::NoteOff {
                channel,
                note,
                velocity,
            } => out(&[cv(0x80, channel), note & 0x7F, velocity & 0x7F]),
            Self::KeyPressure {
                channel,
                note,
                pressure,
            } => out(&[cv(0xA0, channel), note & 0x7F, pressure & 0x7F]),
            Self::Controller {
                channel,
                param,
                value,
            } => out(&[cv(0xB0, channel), (param & 0x7F) as u8, seven(value)]),
            Self::Control14 {
                channel,
                param,
                value,
            } => {
                let status = cv(0xB0, channel);
                if param < 32 {
                    let (msb, lsb) = fourteen(value);
                    out(&[status, param as u8, msb]);
                    out(&[status, param as u8 + 32, lsb]);
                } else {
                    out(&[status, (param & 0x7F) as u8, seven(value)]);
                }
            }
            Self::Rpn {
                channel,
                param,
                value,
            }
            | Self::Nrpn {
                channel,
                param,
                value,
            } => {
                let status = cv(0xB0, channel);
                let (msb_cc, lsb_cc) = if matches!(self, Self::Rpn { .. }) {
                    (101, 100)
                } else {
                    (99, 98)
                };
                let (pm, pl) = fourteen(param.min(0x3FFF) as i32);
                let (vm, vl) = fourteen(value);
                out(&[status, msb_cc, pm]);
                out(&[status, lsb_cc, pl]);
                out(&[status, 6, vm]);
                out(&[status, 38, vl]);
            }
            Self::ProgramChange { channel, program } => {
                out(&[cv(0xC0, channel), seven(program)]);
            }
            Self::ChannelPressure { channel, value } => out(&[cv(0xD0, channel), seven(value)]),
            Self::PitchBend { channel, value } => {
                let (msb, lsb) = fourteen(value.saturating_add(8192));
                out(&[cv(0xE0, channel), lsb, msb]);
            }
            Self::SongPosition(value) => {
                let (msb, lsb) = fourteen(value);
                out(&[0xF2, lsb, msb]);
            }
            Self::SongSelect(value) => out(&[0xF3, seven(value)]),
            Self::QuarterFrame(value) => out(&[0xF1, seven(value)]),
            Self::TuneRequest => out(&[0xF6]),
            Self::Clock => out(&[0xF8]),
            Self::Start => out(&[0xFA]),
            Self::Continue => out(&[0xFB]),
            Self::Stop => out(&[0xFC]),
            Self::ActiveSensing => out(&[0xFE]),
            Self::Reset => out(&[0xFF]),
        }
    }

    /// The event for one complete MIDI 1.0 message other than SysEx. `None` for SysEx, empty
    /// or truncated messages and statuses that have no event (undefined system messages).
    #[must_use]
    pub fn from_midi1(bytes: &[u8]) -> Option<Self> {
        let status = *bytes.first()?;
        let need = data_len(status).filter(|_| status >= 0x80)?;
        if bytes.len() < need + 1 {
            return None;
        }
        let d1 = bytes.get(1).map_or(0, |b| b & 0x7F);
        let d2 = bytes.get(2).map_or(0, |b| b & 0x7F);
        let channel = status & 0x0F;
        let combined = i32::from(d1) | (i32::from(d2) << 7);
        Some(match status & 0xF0 {
            0x80 => Self::NoteOff {
                channel,
                note: d1,
                velocity: d2,
            },
            0x90 => Self::NoteOn {
                channel,
                note: d1,
                velocity: d2,
            },
            0xA0 => Self::KeyPressure {
                channel,
                note: d1,
                pressure: d2,
            },
            0xB0 => Self::Controller {
                channel,
                param: u32::from(d1),
                value: i32::from(d2),
            },
            0xC0 => Self::ProgramChange {
                channel,
                program: i32::from(d1),
            },
            0xD0 => Self::ChannelPressure {
                channel,
                value: i32::from(d1),
            },
            0xE0 => Self::PitchBend {
                channel,
                value: combined - 8192,
            },
            _ => match status {
                0xF1 => Self::QuarterFrame(i32::from(d1)),
                0xF2 => Self::SongPosition(combined),
                0xF3 => Self::SongSelect(i32::from(d1)),
                0xF6 => Self::TuneRequest,
                0xF8 => Self::Clock,
                0xFA => Self::Start,
                0xFB => Self::Continue,
                0xFC => Self::Stop,
                0xFE => Self::ActiveSensing,
                0xFF => Self::Reset,
                _ => return None,
            },
        })
    }
}

/// What [`SysexAssembler::push`] made of a piece.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SysexPush<'a> {
    /// More pieces are needed.
    Pending,
    /// A complete `F0 .. F7` message.
    Complete(&'a [u8]),
    /// The piece did not continue a message, or the message grew past the limit; what was
    /// collected is dropped.
    Invalid,
}

/// Joins the pieces ALSA splits a long SysEx into (the first starts with `F0`, the last ends
/// with `F7`) into one message.
#[derive(Debug, Clone)]
pub struct SysexAssembler {
    buf: Vec<u8>,
    active: bool,
    limit: usize,
}

impl Default for SysexAssembler {
    fn default() -> Self {
        Self::new(MAX_SYSEX)
    }
}

impl SysexAssembler {
    /// Messages up to `limit` bytes (at least 2).
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            buf: Vec::with_capacity(1024),
            active: false,
            limit: limit.max(2),
        }
    }

    /// Adds one piece.
    pub fn push(&mut self, piece: &[u8]) -> SysexPush<'_> {
        let Some(&first) = piece.first() else {
            return SysexPush::Pending;
        };
        if first == 0xF0 {
            // A new start drops an unfinished message.
            self.buf.clear();
            self.active = true;
        } else if !self.active {
            return SysexPush::Invalid;
        }
        if self.buf.len() + piece.len() > self.limit {
            self.buf.clear();
            self.active = false;
            return SysexPush::Invalid;
        }
        self.buf.extend_from_slice(piece);
        if piece.last() == Some(&0xF7) {
            self.active = false;
            SysexPush::Complete(&self.buf)
        } else {
            SysexPush::Pending
        }
    }
}

/// Converts a UMP word stream to complete MIDI 1.0 messages for a MIDI 1.0 port: MIDI 2.0
/// channel voice is downgraded and SysEx7 packets are joined (in `sysex`) into `F0 .. F7`
/// messages; packets with no MIDI 1.0 form are dropped.
pub fn ump_to_midi1(words: &[u32], sysex: &mut Sysex7Reassembler, out: &mut impl FnMut(&[u8])) {
    for packet in UmpStream::new(words) {
        if packet.message_type() == ump::mt::SYSEX7 {
            sysex.push(&packet, &mut |m| out(m));
            continue;
        }
        let mut emit = |p: Ump| {
            let mut b = [0u8; 3];
            let n = ump::midi1_ump_to_bytes(&p, &mut b);
            if n > 0 {
                out(&b[..n]);
            }
        };
        ump::midi2_to_midi1(&packet, &mut emit);
    }
}

// ---------------------------------------------------------------------------------------------
// Queue time <-> host time
// ---------------------------------------------------------------------------------------------

/// How often the queue-to-host mapping is measured again (the queue timer and the host clock
/// may drift apart slowly).
pub const REANCHOR_INTERVAL_NS: u64 = 2_000_000_000;

/// Maps the real time of a running sequencer queue (time since the queue started) to the host
/// clock and back, from one pair of readings taken together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueClock {
    host_ns: u64,
    queue_ns: u64,
}

impl QueueClock {
    /// The mapping from the queue time `queue_ns`, read between the host clock readings
    /// `host_before_ns` and `host_after_ns` (the midpoint is taken).
    #[must_use]
    pub fn from_readings(host_before_ns: u64, queue_ns: u64, host_after_ns: u64) -> Self {
        let after = host_after_ns.max(host_before_ns);
        Self {
            host_ns: host_before_ns + (after - host_before_ns) / 2,
            queue_ns,
        }
    }

    /// Host time of the readings.
    #[must_use]
    pub fn anchored_at_ns(&self) -> u64 {
        self.host_ns
    }

    /// Whether the mapping is older than [`REANCHOR_INTERVAL_NS`] at host time `now_ns`.
    #[must_use]
    pub fn is_stale(&self, now_ns: u64) -> bool {
        now_ns.saturating_sub(self.host_ns) >= REANCHOR_INTERVAL_NS
    }

    /// Host time of queue time `queue_ns` (0 when it would be before the host clock's zero).
    #[must_use]
    pub fn queue_to_host(&self, queue_ns: u64) -> u64 {
        let host = i128::from(self.host_ns) + i128::from(queue_ns) - i128::from(self.queue_ns);
        host.clamp(0, i128::from(u64::MAX)) as u64
    }

    /// Queue time of host time `host_ns` (0 when it would be before the queue started).
    #[must_use]
    pub fn host_to_queue(&self, host_ns: u64) -> u64 {
        let queue = i128::from(self.queue_ns) + i128::from(host_ns) - i128::from(self.host_ns);
        queue.clamp(0, i128::from(u64::MAX)) as u64
    }

    /// Host timestamp of an input event stamped with queue time `queue_ns` and read at host
    /// time `now_ns`: never later than `now_ns` (an event cannot arrive before it was sent).
    #[must_use]
    pub fn input_time(&self, queue_ns: u64, now_ns: u64) -> u64 {
        self.queue_to_host(queue_ns).min(now_ns)
    }

    /// When to send a message meant for host time `at_host_ns`, sent at host time `now_ns`:
    /// `None` to send it direct (no time, or the time is not in the future), otherwise the
    /// queue time to schedule it at.
    #[must_use]
    pub fn schedule(&self, at_host_ns: Option<u64>, now_ns: u64) -> Option<u64> {
        at_host_ns
            .filter(|&at| at > now_ns)
            .map(|at| self.host_to_queue(at))
    }
}

/// A duration in whole nanoseconds, saturating at `u64::MAX`.
#[must_use]
pub fn duration_ns(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn midi1(m: SeqMessage) -> Vec<Vec<u8>> {
        let mut v = Vec::new();
        m.to_midi1(&mut |b| v.push(b.to_vec()));
        v
    }

    #[test]
    fn port_ids_round_trip() {
        assert_eq!(format_port_id(24, 0, "Launchkey MK3"), "24:0 Launchkey MK3");
        assert_eq!(format_port_id(14, 1, "  "), "14:1");
        assert_eq!(
            parse_port_id("24:0 Launchkey MK3"),
            Some(ParsedPortId {
                client: 24,
                port: 0,
                client_name: Some("Launchkey MK3")
            })
        );
        assert_eq!(
            parse_port_id("130:2"),
            Some(ParsedPortId {
                client: 130,
                port: 2,
                client_name: None
            })
        );
        for bad in ["", "24", "x:0", "24:y name", "256:0", "-1:0", "Launchkey"] {
            assert_eq!(parse_port_id(bad), None, "{bad}");
        }
    }

    #[test]
    fn saved_ids_match_exactly_then_by_client_name() {
        let ports = [
            "20:0 Keystation",
            "24:0 Launchkey",
            "24:1 Launchkey",
            "14:0 Midi Through",
        ];
        assert_eq!(match_port_id("24:1 Launchkey", &ports), Some(2));
        // Without a name, the address alone.
        assert_eq!(match_port_id("20:0", &ports), Some(0));
        // The device came back as client 28: same name and port number.
        assert_eq!(match_port_id("28:1 Launchkey", &ports), Some(2));
        // Address taken by another device: the name decides.
        assert_eq!(match_port_id("20:0 Launchkey", &ports), Some(1));
        // Ambiguous names do not guess; unknown ids do not match.
        let twins = ["20:0 Twin", "21:0 Twin"];
        assert_eq!(match_port_id("30:0 Twin", &twins), None);
        assert_eq!(match_port_id("30:0 Gone", &ports), None);
        assert_eq!(match_port_id("nonsense", &ports), None);
    }

    #[test]
    fn listing_skips_own_system_and_private_ports() {
        let rw = CAP_READ | CAP_SUBS_READ | CAP_WRITE | CAP_SUBS_WRITE;
        assert_eq!(listed_directions(20, 128, rw), (true, true));
        assert_eq!(
            listed_directions(20, 128, CAP_READ | CAP_SUBS_READ),
            (true, false)
        );
        assert_eq!(
            listed_directions(20, 128, CAP_WRITE | CAP_SUBS_WRITE),
            (false, true)
        );
        // Readable but nobody may subscribe: not listed.
        assert_eq!(
            listed_directions(20, 128, CAP_READ | CAP_WRITE),
            (false, false)
        );
        assert_eq!(listed_directions(128, 128, rw), (false, false));
        assert_eq!(listed_directions(SYSTEM_CLIENT, 128, rw), (false, false));
        assert_eq!(
            listed_directions(20, 128, rw | CAP_NO_EXPORT),
            (false, false)
        );
    }

    #[test]
    fn names_fit_the_alsa_limit() {
        assert_eq!(seq_name("  Sync  ", "HyperION"), "Sync");
        assert_eq!(seq_name("", "HyperION"), "HyperION");
        let long = seq_name(&"x".repeat(80), "HyperION");
        assert_eq!(long.len(), MAX_NAME_BYTES);
        // Two-byte characters are not split.
        let turkish = seq_name(&"ş".repeat(40), "HyperION");
        assert_eq!(turkish, "ş".repeat(31));
    }

    #[test]
    fn errno_maps_to_port_errors() {
        assert_eq!(
            errno_error(16, "subscribe", Some("24:0")),
            MidiIoError::PortBusy("24:0".into())
        );
        assert_eq!(
            errno_error(2, "subscribe", Some("24:0")),
            MidiIoError::PortNotFound("24:0".into())
        );
        assert_eq!(
            errno_error(2, "open", None),
            MidiIoError::Backend {
                code: -2,
                message: "open".into()
            }
        );
    }

    #[test]
    fn channel_events_decode_to_bytes() {
        assert_eq!(
            midi1(SeqMessage::NoteOn {
                channel: 3,
                note: 60,
                velocity: 100
            }),
            [vec![0x93, 60, 100]]
        );
        assert_eq!(
            midi1(SeqMessage::NoteOff {
                channel: 0,
                note: 60,
                velocity: 0
            }),
            [vec![0x80, 60, 0]]
        );
        assert_eq!(
            midi1(SeqMessage::KeyPressure {
                channel: 15,
                note: 1,
                pressure: 2
            }),
            [vec![0xAF, 1, 2]]
        );
        assert_eq!(
            midi1(SeqMessage::Controller {
                channel: 1,
                param: 7,
                value: 127
            }),
            [vec![0xB1, 7, 127]]
        );
        assert_eq!(
            midi1(SeqMessage::ProgramChange {
                channel: 2,
                program: 5
            }),
            [vec![0xC2, 5]]
        );
        assert_eq!(
            midi1(SeqMessage::ChannelPressure {
                channel: 2,
                value: 64
            }),
            [vec![0xD2, 64]]
        );
        assert_eq!(
            midi1(SeqMessage::PitchBend {
                channel: 0,
                value: 0
            }),
            [vec![0xE0, 0x00, 0x40]]
        );
        assert_eq!(
            midi1(SeqMessage::PitchBend {
                channel: 0,
                value: -8192
            }),
            [vec![0xE0, 0, 0]]
        );
        assert_eq!(
            midi1(SeqMessage::PitchBend {
                channel: 0,
                value: 8191
            }),
            [vec![0xE0, 0x7F, 0x7F]]
        );
    }

    #[test]
    fn wide_controllers_become_controller_messages() {
        assert_eq!(
            midi1(SeqMessage::Control14 {
                channel: 0,
                param: 1,
                value: 0x2001
            }),
            [vec![0xB0, 1, 0x40], vec![0xB0, 33, 0x01]]
        );
        assert_eq!(
            midi1(SeqMessage::Control14 {
                channel: 0,
                param: 64,
                value: 127
            }),
            [vec![0xB0, 64, 127]]
        );
        assert_eq!(
            midi1(SeqMessage::Rpn {
                channel: 1,
                param: 0,
                value: 2 << 7
            }),
            [
                vec![0xB1, 101, 0],
                vec![0xB1, 100, 0],
                vec![0xB1, 6, 2],
                vec![0xB1, 38, 0]
            ]
        );
        assert_eq!(
            midi1(SeqMessage::Nrpn {
                channel: 0,
                param: 0x81,
                value: 5
            })[..2],
            [vec![0xB0, 99, 1], vec![0xB0, 98, 1]]
        );
    }

    #[test]
    fn system_events_decode_to_bytes() {
        assert_eq!(midi1(SeqMessage::SongPosition(0x81)), [vec![0xF2, 1, 1]]);
        assert_eq!(midi1(SeqMessage::SongSelect(3)), [vec![0xF3, 3]]);
        assert_eq!(midi1(SeqMessage::QuarterFrame(0x35)), [vec![0xF1, 0x35]]);
        for (m, b) in [
            (SeqMessage::TuneRequest, 0xF6),
            (SeqMessage::Clock, 0xF8),
            (SeqMessage::Start, 0xFA),
            (SeqMessage::Continue, 0xFB),
            (SeqMessage::Stop, 0xFC),
            (SeqMessage::ActiveSensing, 0xFE),
            (SeqMessage::Reset, 0xFF),
        ] {
            assert_eq!(midi1(m), [vec![b]]);
        }
    }

    #[test]
    fn bytes_encode_to_events_and_back() {
        let messages: [&[u8]; 14] = [
            &[0x93, 60, 100],
            &[0x80, 60, 0],
            &[0xAF, 1, 2],
            &[0xB1, 7, 127],
            &[0xC2, 5],
            &[0xD2, 64],
            &[0xE0, 0x00, 0x40],
            &[0xE5, 0x7F, 0x7F],
            &[0xF2, 1, 1],
            &[0xF3, 3],
            &[0xF1, 0x35],
            &[0xF8],
            &[0xFA],
            &[0xFC],
        ];
        for m in messages {
            let event = SeqMessage::from_midi1(m);
            assert!(event.is_some(), "{m:02X?}");
            if let Some(event) = event {
                assert_eq!(midi1(event), [m.to_vec()], "{m:02X?}");
            }
        }
        assert_eq!(
            SeqMessage::from_midi1(&[0xE0, 0, 0]),
            Some(SeqMessage::PitchBend {
                channel: 0,
                value: -8192
            })
        );
        let bad: [&[u8]; 6] = [
            &[],
            &[0x90, 60],
            &[0x3C],
            &[0xF0, 1, 0xF7],
            &[0xF4],
            &[0xF7],
        ];
        for b in bad {
            assert_eq!(SeqMessage::from_midi1(b), None, "{b:02X?}");
        }
    }

    #[test]
    fn sysex_pieces_are_joined() {
        let mut a = SysexAssembler::new(8);
        assert_eq!(a.push(&[0xF0, 0x7D, 1]), SysexPush::Pending);
        assert_eq!(
            a.push(&[2, 0xF7]),
            SysexPush::Complete(&[0xF0, 0x7D, 1, 2, 0xF7])
        );
        // One piece.
        assert_eq!(a.push(&[0xF0, 0xF7]), SysexPush::Complete(&[0xF0, 0xF7]));
        // A continuation without a start.
        assert_eq!(a.push(&[1, 0xF7]), SysexPush::Invalid);
        // A new start drops the unfinished one.
        assert_eq!(a.push(&[0xF0, 1]), SysexPush::Pending);
        assert_eq!(
            a.push(&[0xF0, 2, 0xF7]),
            SysexPush::Complete(&[0xF0, 2, 0xF7])
        );
        // Too long.
        assert_eq!(a.push(&[0xF0, 1, 2, 3, 4]), SysexPush::Pending);
        assert_eq!(a.push(&[5, 6, 7, 0xF7]), SysexPush::Invalid);
        assert_eq!(a.push(&[0xF7]), SysexPush::Invalid);
    }

    #[test]
    fn ump_becomes_midi1_messages() {
        let mut sysex = Sysex7Reassembler::new(64);
        let mut got = Vec::new();
        // MIDI 1.0 note on (MT2), a MIDI 2.0 note on (MT4) and a complete SysEx7 (MT3).
        let words = [
            0x2093_3C64,
            0x4090_3C00,
            0x8000_0000,
            0x3003_7D01,
            0x0200_0000,
        ];
        ump_to_midi1(&words, &mut sysex, &mut |m| got.push(m.to_vec()));
        assert_eq!(
            got,
            [
                vec![0x93, 0x3C, 0x64],
                vec![0x90, 0x3C, 0x40],
                vec![0xF0, 0x7D, 0x01, 0x02, 0xF7]
            ]
        );
    }

    #[test]
    fn queue_time_maps_to_host_time_and_back() {
        // Queue at 2.0 s when the host clock read 10.000 s and 10.002 s.
        let c = QueueClock::from_readings(10_000_000_000, 2_000_000_000, 10_002_000_000);
        assert_eq!(c.anchored_at_ns(), 10_001_000_000);
        assert_eq!(c.queue_to_host(2_500_000_000), 10_501_000_000);
        assert_eq!(c.host_to_queue(10_501_000_000), 2_500_000_000);
        // Before the queue started and before the clock's zero.
        assert_eq!(c.host_to_queue(1), 0);
        let early = QueueClock::from_readings(5, 1_000, 5);
        assert_eq!(early.queue_to_host(0), 0);
        // Input stamps are never in the future.
        assert_eq!(c.input_time(2_500_000_000, 10_400_000_000), 10_400_000_000);
        assert_eq!(c.input_time(2_100_000_000, 10_400_000_000), 10_101_000_000);
        // Readings in the wrong order do not underflow.
        assert_eq!(QueueClock::from_readings(10, 0, 4).anchored_at_ns(), 10);
        assert!(!c.is_stale(10_001_000_000 + REANCHOR_INTERVAL_NS - 1));
        assert!(c.is_stale(10_001_000_000 + REANCHOR_INTERVAL_NS));
    }

    #[test]
    fn only_future_times_are_scheduled() {
        let c = QueueClock::from_readings(1_000, 0, 1_000);
        assert_eq!(c.schedule(None, 5_000), None);
        assert_eq!(c.schedule(Some(4_000), 5_000), None);
        assert_eq!(c.schedule(Some(5_000), 5_000), None);
        assert_eq!(c.schedule(Some(9_000), 5_000), Some(8_000));
        assert_eq!(duration_ns(Duration::new(2, 5)), 2_000_000_005);
        assert_eq!(duration_ns(Duration::MAX), u64::MAX);
    }
}
