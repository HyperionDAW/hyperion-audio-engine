//! macOS CoreMIDI backend.
//!
//! * One CoreMIDI client per process (`MIDIClientCreateWithBlock`), created by the first
//!   [`CoreMidiBackend::new`] and never disposed: Apple advises against disposing an
//!   application's last client, because the MIDI server may then exit and later client
//!   creation fails.
//! * Sources are inputs, destinations are outputs. Port ids are the endpoint's
//!   `kMIDIPropertyUniqueID` in decimal (it can be negative); names are
//!   `kMIDIPropertyDisplayName`, falling back to `kMIDIPropertyName`. Offline and private
//!   endpoints are not listed.
//! * Input: `MIDIInputPortCreateWithProtocol` with the MIDI 1.0 protocol, so the event lists
//!   carry MIDI 1.0 UMPs (MT1, MT2, MT3). They are decoded to complete MIDI 1.0 messages (SysEx
//!   joined to `F0 .. F7`); other packet types are passed on as UMP words. Timestamps are
//!   `mach_absolute_time` ticks and become host-clock nanoseconds through
//!   `hyperion_rt::clock::HostTime`, which converts with `mach_timebase_info`; an unstamped
//!   packet (0) is stamped on arrival. The handler runs on CoreMIDI's high-priority receive
//!   thread behind a mutex that only this thread takes while the port is open, as in the
//!   Windows MIDI Services backend. The receive path does not allocate.
//! * Output: `MIDISendEventList`, one UMP per event packet. A host time schedules the message
//!   (CoreMIDI holds it until then); `None` sends it now. MIDI 2.0 channel voice packets are
//!   translated to MIDI 1.0 first.
//! * Hot-plug: the client's notify block runs on a thread CoreMIDI chooses. When an object is
//!   added or removed or the setup changes, the ports are listed again and the difference is
//!   reported.
//! * Virtual ports: [`CoreMidiBackend::create_virtual_port`] takes the same
//!   [`VirtualPortConfig`](crate::virtual_port_config::VirtualPortConfig) as the Windows MIDI
//!   Services backend and creates a virtual source (what HyperION sends) and/or a virtual
//!   destination (what other applications send to HyperION), both MIDI 1.0 protocol. Their
//!   unique ids derive from the product instance id, so other applications find them again
//!   after a restart.
//!
//! The calls into CoreMIDI (`sys`) only build for macOS. The decoding, timestamp and id logic in
//! this file does not depend on the platform and is tested everywhere.

use hyperion_midi::ump::{self, Sysex7Reassembler, Ump, UmpStream};

use crate::{MidiData, MidiIoError, MidiPortId};

#[cfg(target_os = "macos")]
mod sys;

#[cfg(target_os = "macos")]
pub use sys::{CoreMidiBackend, VirtualPort};

/// Longest SysEx message the input joins (bytes including `F0`/`F7`); a longer one is dropped
/// and reported through `MidiInputHandler::on_error`.
const MAX_SYSEX: usize = 256 * 1024;

/// `kMIDIUnknownEndpoint`.
const STATUS_UNKNOWN_ENDPOINT: i32 = -10834;
/// `kMIDIObjectNotFound`.
const STATUS_OBJECT_NOT_FOUND: i32 = -10842;
/// `kMIDINotPermitted` (for example a sandboxed process without MIDI access).
const STATUS_NOT_PERMITTED: i32 = -10844;

/// Maps a failed `OSStatus` to the crate's error; `port` is the port the call was about.
fn status_error(status: i32, what: &str, port: Option<&MidiPortId>) -> MidiIoError {
    match (status, port) {
        (STATUS_UNKNOWN_ENDPOINT | STATUS_OBJECT_NOT_FOUND, Some(port)) => {
            MidiIoError::PortNotFound(port.0.clone())
        }
        (STATUS_NOT_PERMITTED, _) => MidiIoError::Backend {
            code: i64::from(status),
            message: format!("CoreMIDI: {what}: not permitted"),
        },
        _ => MidiIoError::Backend {
            code: i64::from(status),
            message: format!("CoreMIDI: {what}"),
        },
    }
}

/// `Ok` for `noErr`, otherwise [`status_error`].
fn check(status: i32, what: &str, port: Option<&MidiPortId>) -> Result<(), MidiIoError> {
    if status == 0 {
        Ok(())
    } else {
        Err(status_error(status, what, port))
    }
}

/// The port id of the endpoint with this unique id.
fn port_id(unique_id: i32) -> MidiPortId {
    MidiPortId(unique_id.to_string())
}

/// The unique id a port id names, `None` when it is not a CoreMIDI id.
fn parse_port_id(id: &MidiPortId) -> Option<i32> {
    id.0.trim().parse().ok()
}

/// Which side of a virtual port an endpoint is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VirtualEndpoint {
    /// The virtual source (HyperION sends, other applications receive).
    Source,
    /// The virtual destination (other applications send, HyperION receives).
    Destination,
}

/// The unique id a virtual endpoint asks for: FNV-1a of the product instance id and the side,
/// never 0 (CoreMIDI's "no id"). Stable across runs and builds.
fn virtual_unique_id(product_instance_id: &str, side: VirtualEndpoint) -> i32 {
    let suffix: &[u8] = match side {
        VirtualEndpoint::Source => b":source",
        VirtualEndpoint::Destination => b":destination",
    };
    let mut hash: u32 = 0x811C_9DC5;
    for &byte in b"HyperION:"
        .iter()
        .chain(product_instance_id.as_bytes())
        .chain(suffix)
    {
        hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
    }
    match hash.cast_signed() {
        0 => 1,
        id => id,
    }
}

/// The `MIDITimeStamp` (mach ticks) of an output message; 0 means "now" to `MIDISendEventList`.
fn send_timestamp(at_host_time_ns: Option<u64>, ns_to_ticks: impl FnOnce(u64) -> u64) -> u64 {
    at_host_time_ns.map_or(0, ns_to_ticks)
}

/// The timestamp a virtual source puts on what it sends. `MIDIReceivedEventList` takes 0
/// literally, so "now" is the current tick count.
fn source_timestamp(
    at_host_time_ns: Option<u64>,
    now_ticks: impl FnOnce() -> u64,
    ns_to_ticks: impl FnOnce(u64) -> u64,
) -> u64 {
    at_host_time_ns.map_or_else(now_ticks, ns_to_ticks)
}

/// The host time of a received packet: its timestamp converted, or `now_ns` when it carries
/// none (0).
fn received_time_ns(ticks: u64, now_ns: u64, ticks_to_ns: impl FnOnce(u64) -> u64) -> u64 {
    if ticks == 0 {
        now_ns
    } else {
        ticks_to_ns(ticks)
    }
}

/// Number of 32-bit words a `MIDIEventList` takes, from its own header and packet headers;
/// `word(i)` reads word `i` of the list. The layout is `protocol, numPackets`, then for each
/// packet `timeStamp` (two words), `wordCount` and the words.
fn event_list_len(word: impl Fn(usize) -> u32) -> usize {
    let packets = word(1);
    let mut len = 2;
    for _ in 0..packets {
        len += 3 + word(len + 2) as usize;
    }
    len
}

/// The packets of a `MIDIEventList` given as its words, as `(timestamp, words)`. Stops at a
/// packet that does not fit in `list`.
fn event_packets(list: &[u32]) -> impl Iterator<Item = (u64, &[u32])> {
    let packets = list.get(1).copied().unwrap_or(0);
    let mut rest = list.get(2..).unwrap_or(&[]);
    (0..packets).map_while(move |_| {
        let [lo, hi, count, tail @ ..] = rest else {
            return None;
        };
        let count = *count as usize;
        let words = tail.get(..count)?;
        rest = &tail[count..];
        // The 64-bit timestamp is stored in native byte order across two words.
        let (lo, hi) = (lo.to_ne_bytes(), hi.to_ne_bytes());
        let stamp = u64::from_ne_bytes([lo[0], lo[1], lo[2], lo[3], hi[0], hi[1], hi[2], hi[3]]);
        Some((stamp, words))
    })
}

/// Turns the MIDI 1.0 protocol UMPs of an input port into MIDI 1.0 messages. Keeps the SysEx
/// state between packets; allocates only in [`new`](Self::new).
#[derive(Debug)]
struct Midi1Decoder {
    sysex: Sysex7Reassembler,
}

impl Midi1Decoder {
    fn new() -> Self {
        Self {
            sysex: Sysex7Reassembler::new(MAX_SYSEX),
        }
    }

    /// Decodes the UMPs in `words`: MT1/MT2 become MIDI 1.0 messages, MT3 packets are joined to
    /// `F0 .. F7`, utility packets (MT0: NOOP, jitter-reduction timestamps) are dropped and
    /// anything else is passed on as UMP words. Returns how many SysEx messages were dropped
    /// because they were too long to keep.
    fn decode(&mut self, words: &[u32], emit: &mut impl FnMut(MidiData<'_>)) -> u64 {
        let before = self.sysex.oversized();
        for packet in UmpStream::new(words) {
            match packet.message_type() {
                ump::mt::UTILITY => {}
                ump::mt::SYSTEM | ump::mt::MIDI1_CV => {
                    let mut bytes = [0u8; 3];
                    let n = ump::midi1_ump_to_bytes(&packet, &mut bytes);
                    if n > 0 && bytes[0] >= 0x80 {
                        emit(MidiData::Midi1(&bytes[..n]));
                    }
                }
                ump::mt::SYSEX7 => self
                    .sysex
                    .push(&packet, &mut |message| emit(MidiData::Midi1(message))),
                _ => emit(MidiData::Ump(packet.words())),
            }
        }
        self.sysex.oversized() - before
    }
}

/// Splits an outgoing message into the UMPs sent on a MIDI 1.0 protocol port and calls `send`
/// for each, in order. MIDI 1.0 bytes are wrapped losslessly (group 0); UMP words pass through,
/// except MIDI 2.0 channel voice packets, which are translated to MIDI 1.0. Stops at the first
/// error of `send`.
///
/// # Errors
/// [`MidiIoError::InvalidMessage`] for empty data, bytes not starting with a status byte or
/// words that are not whole UMPs; otherwise what `send` returns.
fn for_each_outgoing_ump(
    data: MidiData<'_>,
    send: &mut impl FnMut(&[u32]) -> Result<(), MidiIoError>,
) -> Result<(), MidiIoError> {
    let mut result = Ok(());
    let mut forward = |packet: Ump| {
        if result.is_ok() {
            result = send(packet.words());
        }
    };
    match data {
        MidiData::Midi1(bytes) => {
            if bytes.first().is_none_or(|status| *status < 0x80) {
                return Err(MidiIoError::InvalidMessage);
            }
            ump::midi1_bytes_to_ump(bytes, 0, &mut forward);
        }
        MidiData::Ump(words) => {
            let whole: usize = UmpStream::new(words).map(|p| p.words().len()).sum();
            if words.is_empty() || whole != words.len() {
                return Err(MidiIoError::InvalidMessage);
            }
            for packet in UmpStream::new(words) {
                if packet.message_type() == ump::mt::MIDI2_CV {
                    ump::midi2_to_midi1(&packet, &mut forward);
                } else {
                    forward(packet);
                }
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_ids_are_decimal_unique_ids() {
        assert_eq!(port_id(-12345), MidiPortId("-12345".into()));
        assert_eq!(parse_port_id(&port_id(-12345)), Some(-12345));
        assert_eq!(parse_port_id(&MidiPortId(" 42 ".into())), Some(42));
        assert_eq!(parse_port_id(&MidiPortId("wms:abc".into())), None);
        assert_eq!(parse_port_id(&MidiPortId(String::new())), None);
        assert_eq!(parse_port_id(&MidiPortId("4294967296".into())), None);
    }

    #[test]
    fn statuses_map_to_errors() {
        let port = MidiPortId("7".into());
        assert_eq!(check(0, "x", Some(&port)), Ok(()));
        assert_eq!(
            status_error(STATUS_OBJECT_NOT_FOUND, "connect", Some(&port)),
            MidiIoError::PortNotFound("7".into())
        );
        assert_eq!(
            check(STATUS_UNKNOWN_ENDPOINT, "send", Some(&port)),
            Err(MidiIoError::PortNotFound("7".into()))
        );
        assert!(matches!(
            status_error(STATUS_OBJECT_NOT_FOUND, "client", None),
            MidiIoError::Backend { code: -10842, .. }
        ));
        let MidiIoError::Backend { message, .. } =
            status_error(STATUS_NOT_PERMITTED, "client", None)
        else {
            panic!("backend error expected");
        };
        assert!(message.contains("not permitted"), "{message}");
    }

    #[test]
    fn virtual_unique_ids_are_stable_distinct_and_never_zero() {
        let source = virtual_unique_id("install-1", VirtualEndpoint::Source);
        assert_ne!(
            source,
            virtual_unique_id("install-1", VirtualEndpoint::Destination)
        );
        assert_ne!(
            source,
            virtual_unique_id("install-2", VirtualEndpoint::Source)
        );
        assert_ne!(source, 0);
        // Reference FNV-1a value: a change of the hash would break other applications' saved
        // routing, so it must show up here.
        let mut hash: u32 = 0x811C_9DC5;
        for b in b"HyperION:install-1:source" {
            hash = (hash ^ u32::from(*b)).wrapping_mul(0x0100_0193);
        }
        assert_eq!(source, hash.cast_signed());
    }

    #[test]
    fn timestamps_convert_and_zero_means_now() {
        // A 125/3 timebase (Apple silicon: 41.67 ns per tick).
        let to_ticks = |ns: u64| ns * 3 / 125;
        let to_ns = |ticks: u64| ticks * 125 / 3;
        assert_eq!(send_timestamp(None, to_ticks), 0);
        assert_eq!(send_timestamp(Some(1_000_000), to_ticks), 24_000);
        assert_eq!(source_timestamp(None, || 777, to_ticks), 777);
        assert_eq!(source_timestamp(Some(1_000_000), || 777, to_ticks), 24_000);
        assert_eq!(received_time_ns(24_000, 5, to_ns), 1_000_000);
        assert_eq!(received_time_ns(0, 5, to_ns), 5);
    }

    fn stamp_words(stamp: u64) -> [u32; 2] {
        let b = stamp.to_ne_bytes();
        [
            u32::from_ne_bytes([b[0], b[1], b[2], b[3]]),
            u32::from_ne_bytes([b[4], b[5], b[6], b[7]]),
        ]
    }

    /// An event list as CoreMIDI lays it out in memory.
    fn event_list(packets: &[(u64, &[u32])]) -> Vec<u32> {
        let mut list = vec![1, u32::try_from(packets.len()).unwrap()];
        for (stamp, words) in packets {
            list.extend(stamp_words(*stamp));
            list.push(u32::try_from(words.len()).unwrap());
            list.extend_from_slice(words);
        }
        list
    }

    #[test]
    fn event_lists_are_walked_packet_by_packet() {
        let note_on = Ump::midi1_cv(0, 0x9, 0, 60, 100);
        let clock = Ump::system(0, 0xF8, 0, 0).words()[0];
        let list = event_list(&[(0x1_0000_0002, note_on.words()), (7, &[clock, clock])]);
        assert_eq!(event_list_len(|i| list[i]), list.len());
        let got: Vec<(u64, Vec<u32>)> =
            event_packets(&list).map(|(t, w)| (t, w.to_vec())).collect();
        assert_eq!(
            got,
            vec![
                (0x1_0000_0002, note_on.words().to_vec()),
                (7, vec![clock; 2]),
            ]
        );
        // A packet longer than the list ends the walk instead of reading past it.
        assert_eq!(event_packets(&list[..list.len() - 1]).count(), 1);
        assert_eq!(event_packets(&[]).count(), 0);
        assert_eq!(event_list_len(|i| [1, 0][i]), 2);
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Got {
        Bytes(Vec<u8>),
        Words(Vec<u32>),
    }

    fn decode_all(decoder: &mut Midi1Decoder, words: &[u32]) -> (Vec<Got>, u64) {
        let mut got = Vec::new();
        let dropped = decoder.decode(words, &mut |data| {
            got.push(match data {
                MidiData::Midi1(b) => Got::Bytes(b.to_vec()),
                MidiData::Ump(w) => Got::Words(w.to_vec()),
            });
        });
        (got, dropped)
    }

    fn sysex(len: u8) -> Vec<u8> {
        [0xF0].into_iter().chain(0..len).chain([0xF7]).collect()
    }

    #[test]
    fn midi1_protocol_umps_decode_to_midi1_messages() {
        let mut words = Vec::new();
        let mut push = |ump: Ump| words.extend_from_slice(ump.words());
        push(Ump::midi1_cv(0, 0x9, 2, 60, 100));
        push(Ump::midi1_cv(0, 0xC, 1, 5, 0));
        push(Ump::system(0, 0xF8, 0, 0));
        push(Ump::system(0, 0xF2, 0x10, 0x20));
        ump::midi1_bytes_to_ump(&sysex(13), 0, &mut push);
        words.push(0); // utility NOOP
        let midi2 = Ump::midi2_cv(0, 0x9, 0, 60, 0, 0x8000_0000);
        words.extend_from_slice(midi2.words());
        let (got, dropped) = decode_all(&mut Midi1Decoder::new(), &words);
        assert_eq!(dropped, 0);
        assert_eq!(
            got,
            vec![
                Got::Bytes(vec![0x92, 60, 100]),
                Got::Bytes(vec![0xC1, 5]),
                Got::Bytes(vec![0xF8]),
                Got::Bytes(vec![0xF2, 0x10, 0x20]),
                Got::Bytes(sysex(13)),
                Got::Words(midi2.words().to_vec()),
            ]
        );
    }

    #[test]
    fn sysex_spans_event_packets_and_oversize_is_reported() {
        let mut umps = Vec::new();
        ump::midi1_bytes_to_ump(&sysex(20), 0, &mut |u: Ump| umps.push(u));
        let mut decoder = Midi1Decoder::new();
        assert!(decode_all(&mut decoder, umps[0].words()).0.is_empty());
        let rest: Vec<u32> = umps[1..].iter().flat_map(|u| u.words().to_vec()).collect();
        assert_eq!(
            decode_all(&mut decoder, &rest),
            (vec![Got::Bytes(sysex(20))], 0)
        );

        let mut small = Midi1Decoder {
            sysex: Sysex7Reassembler::new(8),
        };
        let all: Vec<u32> = umps.iter().flat_map(|u| u.words().to_vec()).collect();
        assert_eq!(decode_all(&mut small, &all), (Vec::new(), 1));
    }

    fn outgoing(data: MidiData<'_>) -> Result<Vec<Vec<u32>>, MidiIoError> {
        let mut sent = Vec::new();
        for_each_outgoing_ump(data, &mut |w| {
            sent.push(w.to_vec());
            Ok(())
        })?;
        Ok(sent)
    }

    #[test]
    fn outgoing_messages_become_midi1_protocol_umps() {
        assert_eq!(
            outgoing(MidiData::Midi1(&[0x90, 60, 100])),
            Ok(vec![Ump::midi1_cv(0, 0x9, 0, 60, 100).words().to_vec()])
        );
        assert_eq!(
            outgoing(MidiData::Midi1(&[0xFA])),
            Ok(vec![Ump::system(0, 0xFA, 0, 0).words().to_vec()])
        );
        assert_eq!(
            outgoing(MidiData::Midi1(&sysex(10))).map(|v| v.len()),
            Ok(2)
        );
        let midi2 = Ump::midi2_cv(0, 0x9, 0, 60, 0, 0x8000_0000);
        let sent = outgoing(MidiData::Ump(midi2.words())).unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0][0] >> 28, u32::from(ump::mt::MIDI1_CV));
        let two = [
            Ump::system(0, 0xF8, 0, 0).words()[0],
            Ump::system(0, 0xFC, 0, 0).words()[0],
        ];
        assert_eq!(outgoing(MidiData::Ump(&two)).map(|v| v.len()), Ok(2));
    }

    #[test]
    fn malformed_output_is_refused_and_send_errors_stop() {
        assert_eq!(
            outgoing(MidiData::Midi1(&[])),
            Err(MidiIoError::InvalidMessage)
        );
        assert_eq!(
            outgoing(MidiData::Midi1(&[0x40, 0x40])),
            Err(MidiIoError::InvalidMessage)
        );
        assert_eq!(
            outgoing(MidiData::Ump(&[])),
            Err(MidiIoError::InvalidMessage)
        );
        // An MT4 packet needs two words.
        assert_eq!(
            outgoing(MidiData::Ump(&[0x4090_3C00])),
            Err(MidiIoError::InvalidMessage)
        );
        let mut calls = 0;
        let result = for_each_outgoing_ump(MidiData::Midi1(&sysex(20)), &mut |_| {
            calls += 1;
            Err(MidiIoError::Unsupported)
        });
        assert_eq!(result, Err(MidiIoError::Unsupported));
        assert_eq!(calls, 1);
    }
}
