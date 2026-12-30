//! MIDI Machine Control: universal real-time SysEx `F0 7F <device> 06 <command> ... F7`.
//!
//! Parsing is what the old follower understood (stop, play/deferred play as "continue", locate
//! with the frame rate taken from the hour byte) plus the other transport commands; the encoder
//! is new (the old app never sent MMC). The device id is *not* filtered when parsing (legacy
//! behaviour); [`MmcMessage::addressed_to`] lets callers filter when they want to.

use crate::timecode::{FrameRate, Timecode};

/// Device id meaning "all devices".
pub const ALL_DEVICES: u8 = 0x7F;

/// An MMC command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmcCommand {
    /// `01` stop.
    Stop,
    /// `02` play.
    Play,
    /// `03` deferred play (play after the current locate completes).
    DeferredPlay,
    /// `04` fast forward.
    FastForward,
    /// `05` rewind.
    Rewind,
    /// `06` record strobe (punch in).
    RecordStrobe,
    /// `07` record exit (punch out).
    RecordExit,
    /// `09` pause.
    Pause,
    /// `44 06 01 hr mn sc fr ff` locate to a time code.
    Locate {
        /// Target time code.
        timecode: Timecode,
        /// Sub-frames (0..=99).
        subframes: u8,
    },
}

/// A parsed MMC message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MmcMessage {
    /// Addressed device (`0x7F` = all).
    pub device_id: u8,
    /// Command.
    pub command: MmcCommand,
}

impl MmcMessage {
    /// `true` if a receiver with id `own` should act on this message.
    pub fn addressed_to(&self, own: u8) -> bool {
        self.device_id == ALL_DEVICES || self.device_id == own
    }
}

/// Parses an MMC command message (`F7` terminator optional). Returns `None` for anything else.
pub fn parse(bytes: &[u8]) -> Option<MmcMessage> {
    if bytes.len() < 6 || bytes[0] != 0xF0 || bytes[1] != 0x7F || bytes[3] != 0x06 {
        return None;
    }
    let command = match bytes[4] {
        0x01 => MmcCommand::Stop,
        0x02 => MmcCommand::Play,
        0x03 => MmcCommand::DeferredPlay,
        0x04 => MmcCommand::FastForward,
        0x05 => MmcCommand::Rewind,
        0x06 => MmcCommand::RecordStrobe,
        0x07 => MmcCommand::RecordExit,
        0x09 => MmcCommand::Pause,
        0x44 => {
            // 44 06 01 hr mn sc fr ff
            if bytes.len() < 13 || bytes[5] != 0x06 || bytes[6] != 0x01 {
                return None;
            }
            let hr = bytes[7];
            MmcCommand::Locate {
                timecode: Timecode {
                    hours: hr & 0x1F,
                    minutes: bytes[8] & 0x3F,
                    seconds: bytes[9] & 0x3F,
                    frames: bytes[10] & 0x1F,
                    rate: FrameRate::from_code(hr >> 5),
                },
                subframes: bytes[11] & 0x7F,
            }
        }
        _ => return None,
    };
    Some(MmcMessage {
        device_id: bytes[2],
        command,
    })
}

/// Seconds a locate command points at, using the legacy arithmetic (frame rate 24/25/29.97/30
/// from the hour byte, no drop-frame correction).
pub fn locate_seconds(timecode: &Timecode, subframes: u8) -> f64 {
    let fps = match timecode.rate {
        FrameRate::Fps24 => 24.0,
        FrameRate::Fps25 => 25.0,
        FrameRate::Fps2997Drop => 29.97,
        FrameRate::Fps30 => 30.0,
    };
    f64::from(timecode.hours) * 3600.0
        + f64::from(timecode.minutes) * 60.0
        + f64::from(timecode.seconds)
        + (f64::from(timecode.frames) + f64::from(subframes) / 100.0) / fps
}

/// Encodes a message into `out` (cleared first): `F0 7F <id> 06 <cmd> .. F7`.
pub fn encode(message: &MmcMessage, out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(&[0xF0, 0x7F, message.device_id & 0x7F, 0x06]);
    match message.command {
        MmcCommand::Stop => out.push(0x01),
        MmcCommand::Play => out.push(0x02),
        MmcCommand::DeferredPlay => out.push(0x03),
        MmcCommand::FastForward => out.push(0x04),
        MmcCommand::Rewind => out.push(0x05),
        MmcCommand::RecordStrobe => out.push(0x06),
        MmcCommand::RecordExit => out.push(0x07),
        MmcCommand::Pause => out.push(0x09),
        MmcCommand::Locate {
            timecode,
            subframes,
        } => out.extend_from_slice(&[
            0x44,
            0x06,
            0x01,
            (timecode.rate.code() << 5) | (timecode.hours & 0x1F),
            timecode.minutes & 0x3F,
            timecode.seconds & 0x3F,
            timecode.frames & 0x1F,
            subframes.min(99),
        ]),
    }
    out.push(0xF7);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_commands_round_trip() {
        let mut buf = Vec::new();
        for command in [
            MmcCommand::Stop,
            MmcCommand::Play,
            MmcCommand::DeferredPlay,
            MmcCommand::FastForward,
            MmcCommand::Rewind,
            MmcCommand::RecordStrobe,
            MmcCommand::RecordExit,
            MmcCommand::Pause,
        ] {
            let m = MmcMessage {
                device_id: 0x10,
                command,
            };
            encode(&m, &mut buf);
            assert_eq!(parse(&buf), Some(m));
        }
        encode(
            &MmcMessage {
                device_id: ALL_DEVICES,
                command: MmcCommand::Stop,
            },
            &mut buf,
        );
        assert_eq!(buf, [0xF0, 0x7F, 0x7F, 0x06, 0x01, 0xF7]);
    }

    #[test]
    fn locate_decodes_all_four_frame_rates() {
        for (code, fps) in [(0u8, 24.0), (1, 25.0), (2, 29.97), (3, 30.0)] {
            let raw = [
                0xF0,
                0x7F,
                0x7F,
                0x06,
                0x44,
                0x06,
                0x01,
                (code << 5) | 1,
                2,
                3,
                12,
                50,
                0xF7,
            ];
            let m = parse(&raw).unwrap();
            let MmcCommand::Locate {
                timecode,
                subframes,
            } = m.command
            else {
                panic!("not a locate")
            };
            assert_eq!(timecode.rate.code(), code);
            let expect = 3600.0 + 120.0 + 3.0 + (12.0 + 0.5) / fps;
            assert!((locate_seconds(&timecode, subframes) - expect).abs() < 1e-9);
        }
    }

    #[test]
    fn locate_round_trips_and_rejects_garbage() {
        let tc = Timecode {
            hours: 23,
            minutes: 59,
            seconds: 58,
            frames: 17,
            rate: FrameRate::Fps25,
        };
        let m = MmcMessage {
            device_id: 3,
            command: MmcCommand::Locate {
                timecode: tc,
                subframes: 99,
            },
        };
        let mut buf = Vec::new();
        encode(&m, &mut buf);
        assert_eq!(parse(&buf), Some(m));
        assert_eq!(parse(&[0xF0, 0x7F, 0x7F, 0x06, 0x01]), None); // too short
        assert_eq!(parse(&[0xF0, 0x7F, 0x7F, 0x01, 0x01, 0xF7]), None); // not MMC (MTC family)
        assert_eq!(parse(&[0xF0, 0x7F, 0x7F, 0x06, 0x7E, 0xF7]), None);
        assert!(m.addressed_to(3) && !m.addressed_to(4));
        assert!(
            MmcMessage {
                device_id: ALL_DEVICES,
                command: MmcCommand::Stop
            }
            .addressed_to(9)
        );
    }
}
