//! `hyperion_core::EventBody` <-> MIDI 1.0 bytes.
//!
//! Decoding is stateless (one message in, one event out). A note-on with velocity 0 decodes as a
//! note-off (MIDI 1.0 rule, same as the legacy app), so `0x90 k 0` re-encodes as `0x80 k 0`.
//! Encoding a note-on never produces velocity 0 (it is raised to 1). Encoding can yield several
//! messages (program change with bank select, RPN/NRPN from a UMP), see [`Midi1Out`].

#![allow(
    clippy::cast_possible_truncation,
    reason = "values are masked or clamped to 7/14 bits before every narrowing cast"
)]

use hyperion_core::event::{EventBody, scale};

use crate::ump::{self, Ump, UmpStream};

/// Up to four encoded MIDI 1.0 messages (3 bytes each) produced from one event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Midi1Out {
    msgs: [[u8; 3]; 4],
    lens: [u8; 4],
    count: usize,
}

impl Midi1Out {
    fn push(&mut self, bytes: &[u8]) {
        if self.count < 4 && !bytes.is_empty() && bytes.len() <= 3 {
            self.msgs[self.count][..bytes.len()].copy_from_slice(bytes);
            self.lens[self.count] = bytes.len() as u8;
            self.count += 1;
        }
    }

    /// Number of messages.
    pub fn len(&self) -> usize {
        self.count
    }

    /// `true` if the event has no MIDI 1.0 representation.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Iterates the encoded messages.
    pub fn iter(&self) -> impl Iterator<Item = &[u8]> {
        (0..self.count).map(|i| &self.msgs[i][..usize::from(self.lens[i])])
    }
}

/// Strips `F0`/`F7` from a complete SysEx message. A message without the closing `F7` is
/// accepted (the payload is everything after `F0`).
pub fn sysex_payload(bytes: &[u8]) -> Option<&[u8]> {
    let rest = bytes.strip_prefix(&[0xF0])?;
    Some(rest.strip_suffix(&[0xF7]).unwrap_or(rest))
}

fn norm_velocity(v: u8) -> f32 {
    f32::from(v & 0x7F) / 127.0
}

fn velocity_to_7bit(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 127.0).round() as u8
}

/// Decodes one complete non-SysEx MIDI 1.0 message into an event. Returns `None` for SysEx,
/// incomplete or undefined messages.
pub fn decode_event(bytes: &[u8]) -> Option<EventBody> {
    let status = *bytes.first()?;
    let d1 = bytes.get(1).copied().unwrap_or(0) & 0x7F;
    let d2 = bytes.get(2).copied().unwrap_or(0) & 0x7F;
    let channel = status & 0x0F;
    let need = |n: usize| (bytes.len() > n).then_some(());
    Some(match status {
        0x80..=0x8F => {
            need(2)?;
            EventBody::NoteOff {
                channel,
                key: d1,
                velocity: norm_velocity(d2),
                note_id: -1,
            }
        }
        0x90..=0x9F => {
            need(2)?;
            if d2 == 0 {
                EventBody::NoteOff {
                    channel,
                    key: d1,
                    velocity: 0.0,
                    note_id: -1,
                }
            } else {
                EventBody::NoteOn {
                    channel,
                    key: d1,
                    velocity: norm_velocity(d2),
                    note_id: -1,
                    tuning: 0.0,
                }
            }
        }
        0xA0..=0xAF => {
            need(2)?;
            EventBody::PolyPressure {
                channel,
                key: d1,
                value: scale::up7(d2),
            }
        }
        0xB0..=0xBF => {
            need(2)?;
            EventBody::ControlChange {
                channel,
                controller: d1,
                value: scale::up7(d2),
            }
        }
        0xC0..=0xCF => {
            need(1)?;
            EventBody::ProgramChange {
                channel,
                program: d1,
                bank: None,
            }
        }
        0xD0..=0xDF => {
            need(1)?;
            EventBody::ChannelPressure {
                channel,
                value: scale::up7(d1),
            }
        }
        0xE0..=0xEF => {
            need(2)?;
            EventBody::PitchBend {
                channel,
                value: scale::up14((u16::from(d2) << 7) | u16::from(d1)),
            }
        }
        0xF1 | 0xF3 => {
            need(1)?;
            EventBody::Midi1 {
                bytes: [status, d1, 0],
                len: 2,
            }
        }
        0xF2 => {
            need(2)?;
            EventBody::Midi1 {
                bytes: [status, d1, d2],
                len: 3,
            }
        }
        0xF6 | 0xF8..=0xFF => EventBody::Midi1 {
            bytes: [status, 0, 0],
            len: 1,
        },
        _ => return None,
    })
}

fn push_channel_voice(out: &mut Midi1Out, body: &EventBody) {
    match *body {
        EventBody::NoteOn {
            channel,
            key,
            velocity,
            ..
        } => out.push(&[
            0x90 | (channel & 0xF),
            key & 0x7F,
            velocity_to_7bit(velocity).max(1),
        ]),
        EventBody::NoteOff {
            channel,
            key,
            velocity,
            ..
        } => out.push(&[
            0x80 | (channel & 0xF),
            key & 0x7F,
            velocity_to_7bit(velocity),
        ]),
        EventBody::NoteChoke { channel, key, .. } => {
            out.push(&[0x80 | (channel & 0xF), key & 0x7F, 0]);
        }
        EventBody::PolyPressure {
            channel,
            key,
            value,
        } => out.push(&[0xA0 | (channel & 0xF), key & 0x7F, scale::down7(value)]),
        EventBody::ControlChange {
            channel,
            controller,
            value,
        } => out.push(&[
            0xB0 | (channel & 0xF),
            controller & 0x7F,
            scale::down7(value),
        ]),
        EventBody::ChannelPressure { channel, value } => {
            out.push(&[0xD0 | (channel & 0xF), scale::down7(value)]);
        }
        EventBody::PitchBend { channel, value } => {
            let v = scale::down14(value);
            out.push(&[
                0xE0 | (channel & 0xF),
                (v & 0x7F) as u8,
                (v >> 7) as u8 & 0x7F,
            ]);
        }
        EventBody::ProgramChange {
            channel,
            program,
            bank,
        } => {
            let c = channel & 0xF;
            if let Some((msb, lsb)) = bank {
                out.push(&[0xB0 | c, crate::cc::BANK_SELECT_MSB, msb & 0x7F]);
                out.push(&[0xB0 | c, crate::cc::BANK_SELECT_LSB, lsb & 0x7F]);
            }
            out.push(&[0xC0 | c, program & 0x7F]);
        }
        _ => {}
    }
}

/// Encodes an event as MIDI 1.0 messages. Events with no MIDI 1.0 form (`NoteExpression`,
/// `Param`, `SysEx` arena references, MIDI 2.0-only UMP) produce an empty result.
pub fn encode_event(body: &EventBody) -> Midi1Out {
    let mut out = Midi1Out::default();
    match *body {
        EventBody::Midi1 { bytes, len } => out.push(&bytes[..usize::from(len).min(3)]),
        EventBody::Ump { words, len } => {
            for packet in UmpStream::new(&words[..usize::from(len).min(4)]) {
                ump::midi2_to_midi1(&packet, &mut |p: Ump| {
                    let mut b = [0u8; 3];
                    let n = ump::midi1_ump_to_bytes(&p, &mut b);
                    out.push(&b[..n]);
                });
            }
        }
        _ => push_channel_voice(&mut out, body),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{Midi1Item, Midi1Parser};

    #[test]
    fn every_channel_message_round_trips_through_bytes() {
        let mut parser = Midi1Parser::default();
        for status in 0x80u8..=0xEF {
            let n = crate::parser::data_len(status).unwrap();
            for d1 in [0u8, 1, 63, 64, 100, 127] {
                for d2 in [0u8, 1, 64, 127] {
                    let mut bytes = vec![status, d1];
                    if n == 2 {
                        bytes.push(d2);
                    }
                    // Note-on velocity 0 is intentionally re-encoded as note-off.
                    if status & 0xF0 == 0x90 && d2 == 0 {
                        continue;
                    }
                    let mut parsed = Vec::new();
                    parser.push_slice(&bytes, &mut |i| {
                        if let Midi1Item::Message(m) = i {
                            parsed.push(m.to_vec());
                        }
                    });
                    assert_eq!(parsed, [bytes.clone()]);
                    let body = decode_event(&bytes).unwrap();
                    let enc = encode_event(&body);
                    let got: Vec<&[u8]> = enc.iter().collect();
                    assert_eq!(
                        got,
                        [bytes.as_slice()],
                        "status {status:#x} d1 {d1} d2 {d2}"
                    );
                }
            }
        }
    }

    #[test]
    fn system_messages_round_trip() {
        for bytes in [
            vec![0xF1, 0x23],
            vec![0xF2, 0x10, 0x20],
            vec![0xF3, 5],
            vec![0xF6],
            vec![0xF8],
            vec![0xFA],
            vec![0xFB],
            vec![0xFC],
            vec![0xFE],
            vec![0xFF],
        ] {
            let body = decode_event(&bytes).unwrap();
            let enc = encode_event(&body);
            assert_eq!(enc.iter().collect::<Vec<_>>(), [bytes.as_slice()]);
        }
    }

    #[test]
    fn note_on_velocity_zero_is_note_off() {
        let body = decode_event(&[0x93, 60, 0]).unwrap();
        assert!(matches!(
            body,
            EventBody::NoteOff {
                channel: 3,
                key: 60,
                ..
            }
        ));
        let enc = encode_event(&body);
        assert_eq!(enc.iter().next().unwrap(), [0x83, 60, 0]);
    }

    #[test]
    fn note_on_never_encodes_velocity_zero() {
        let body = EventBody::NoteOn {
            channel: 0,
            key: 60,
            velocity: 0.0,
            note_id: -1,
            tuning: 0.0,
        };
        assert_eq!(encode_event(&body).iter().next().unwrap(), [0x90, 60, 1]);
    }

    #[test]
    fn program_change_with_bank_emits_three_messages() {
        let body = EventBody::ProgramChange {
            channel: 2,
            program: 9,
            bank: Some((1, 2)),
        };
        let enc = encode_event(&body);
        assert_eq!(
            enc.iter().collect::<Vec<_>>(),
            [&[0xB2, 0, 1][..], &[0xB2, 32, 2][..], &[0xC2, 9][..]]
        );
    }

    #[test]
    fn pitch_bend_extremes() {
        let min = decode_event(&[0xE0, 0, 0]).unwrap();
        let centre = decode_event(&[0xE0, 0, 0x40]).unwrap();
        let max = decode_event(&[0xE0, 0x7F, 0x7F]).unwrap();
        let v = |b| match b {
            EventBody::PitchBend { value, .. } => value,
            _ => panic!(),
        };
        assert_eq!((v(min), v(centre), v(max)), (0, 0x8000_0000, 0xFFFF_FFFF));
    }

    #[test]
    fn sysex_payload_strips_framing() {
        assert_eq!(sysex_payload(&[0xF0, 1, 2, 0xF7]), Some(&[1u8, 2][..]));
        assert_eq!(sysex_payload(&[0xF0, 1, 2]), Some(&[1u8, 2][..]));
        assert_eq!(sysex_payload(&[0x90, 1, 2]), None);
        assert!(decode_event(&[0xF0, 1, 0xF7]).is_none());
        assert!(decode_event(&[0x90, 60]).is_none());
    }

    #[test]
    fn ump_event_downgrades_to_bytes() {
        let body = EventBody::ControlChange {
            channel: 1,
            controller: 7,
            value: 0xFFFF_FFFF,
        };
        let u = ump::event_to_ump(&body, 0).unwrap();
        let wrapped = EventBody::Ump {
            words: [u.words()[0], u.words()[1], 0, 0],
            len: 2,
        };
        assert_eq!(
            encode_event(&wrapped).iter().next().unwrap(),
            [0xB1, 7, 127]
        );
    }
}
