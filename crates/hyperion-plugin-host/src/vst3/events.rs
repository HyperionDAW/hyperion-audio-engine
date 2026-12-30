//! Conversion between core events and VST3 events. Real-time safe (pure functions on `Copy` data).

use hyperion_core::event::scale;
use hyperion_core::{Event, EventBody, NoteExpression};
use vst3::Steinberg::Vst::{
    DataEvent, Event as VstEvent, Event__type0, LegacyMIDICCOutEvent, NoteExpressionTypeIDs_,
    NoteExpressionValueEvent, NoteOffEvent, NoteOnEvent, PolyPressureEvent,
};

use crate::reported;

/// Number of MIDI controller slots mapped through `IMidiMapping` per channel: CC 0..=127,
/// `kAfterTouch` (128), `kPitchBend` (129) and `kCtrlProgramChange` (130).
pub(crate) const CONTROLLER_SLOTS: usize = 131;

/// Tuning note expressions span +/-120 semitones around 0.5 (VST3 `kTuningTypeID`).
const TUNING_RANGE_SEMITONES: f64 = 240.0;

/// VST3 enum constants as the field types they are compared with (the bindings use `int` on
/// Windows and `unsigned` elsewhere).
#[allow(
    clippy::cast_possible_truncation,
    reason = "VST3 event type and controller constants are small"
)]
mod kinds {
    use vst3::Steinberg::Vst::{ControllerNumbers_, DataEvent_::DataTypes_, Event_::EventTypes_};

    pub const NOTE_ON: u16 = EventTypes_::kNoteOnEvent as u16;
    pub const NOTE_OFF: u16 = EventTypes_::kNoteOffEvent as u16;
    pub const DATA: u16 = EventTypes_::kDataEvent as u16;
    pub const POLY_PRESSURE: u16 = EventTypes_::kPolyPressureEvent as u16;
    pub const NOTE_EXPRESSION: u16 = EventTypes_::kNoteExpressionValueEvent as u16;
    pub const LEGACY_CC_OUT: u16 = EventTypes_::kLegacyMIDICCOutEvent as u16;
    #[allow(
        clippy::unnecessary_cast,
        reason = "the SDK enum is i32 on Windows and u32 elsewhere"
    )]
    pub const SYSEX: u32 = DataTypes_::kMidiSysEx as u32;
    pub const AFTERTOUCH: u8 = ControllerNumbers_::kAfterTouch as u8;
    pub const PITCH_BEND: u8 = ControllerNumbers_::kPitchBend as u8;
    pub const PROGRAM_CHANGE: u8 = ControllerNumbers_::kCtrlProgramChange as u8;
}

/// A zeroed VST3 event.
pub(crate) fn zero_event() -> VstEvent {
    // SAFETY: `Event` is plain data (integers, floats, raw pointers); all-zero is valid.
    unsafe { core::mem::zeroed() }
}

/// What a core event turns into on the VST3 side (parameter changes are handled by the caller).
#[derive(Clone, Copy)]
pub(crate) enum Mapped {
    /// A VST3 event for the input event list.
    Event(VstEvent),
    /// A MIDI controller to route through `IMidiMapping` (`number < CONTROLLER_SLOTS`).
    Controller {
        /// MIDI channel 0..=15.
        channel: u8,
        /// Controller slot.
        number: usize,
        /// Normalized value.
        value: f64,
    },
    /// Not representable in VST3 (dropped).
    Nothing,
}

fn make(bus: i32, offset: i32, ppq: f64, kind: u16, payload: Event__type0) -> Mapped {
    Mapped::Event(VstEvent {
        busIndex: bus,
        sampleOffset: offset,
        ppqPosition: ppq,
        flags: 0,
        r#type: kind,
        __field0: payload,
    })
}

fn unit(value: u32) -> f32 {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "normalized value in 0..=1 is representable in f32"
    )]
    let v = (f64::from(value) / f64::from(u32::MAX)) as f32;
    v
}

fn expression_type(kind: NoteExpression) -> Option<u32> {
    Some(match kind {
        NoteExpression::Volume => NoteExpressionTypeIDs_::kVolumeTypeID,
        NoteExpression::Pan => NoteExpressionTypeIDs_::kPanTypeID,
        NoteExpression::Tuning => NoteExpressionTypeIDs_::kTuningTypeID,
        NoteExpression::Vibrato => NoteExpressionTypeIDs_::kVibratoTypeID,
        NoteExpression::Expression => NoteExpressionTypeIDs_::kExpressionTypeID,
        NoteExpression::Brightness => NoteExpressionTypeIDs_::kBrightnessTypeID,
        _ => return None,
    })
}

/// Decodes a raw MIDI 1.0 channel-voice message into a core event body.
pub(crate) fn decode_midi1(bytes: [u8; 3], len: u8) -> Option<EventBody> {
    if len == 0 {
        return None;
    }
    let status = bytes[0] & 0xf0;
    let channel = bytes[0] & 0x0f;
    let d1 = bytes[1] & 0x7f;
    let d2 = bytes[2] & 0x7f;
    let need = match status {
        0xc0 | 0xd0 => 2,
        0x80..=0xe0 => 3,
        _ => return None,
    };
    if len < need {
        return None;
    }
    Some(match status {
        0x80 => EventBody::NoteOff {
            channel,
            key: d1,
            velocity: f32::from(d2) / 127.0,
            note_id: -1,
        },
        0x90 if d2 == 0 => EventBody::NoteOff {
            channel,
            key: d1,
            velocity: 0.0,
            note_id: -1,
        },
        0x90 => EventBody::NoteOn {
            channel,
            key: d1,
            velocity: f32::from(d2) / 127.0,
            note_id: -1,
            tuning: 0.0,
        },
        0xa0 => EventBody::PolyPressure {
            channel,
            key: d1,
            value: scale::up7(d2),
        },
        0xb0 => EventBody::ControlChange {
            channel,
            controller: d1,
            value: scale::up7(d2),
        },
        0xc0 => EventBody::ProgramChange {
            channel,
            program: d1,
            bank: None,
        },
        0xd0 => EventBody::ChannelPressure {
            channel,
            value: scale::up7(d1),
        },
        _ => EventBody::PitchBend {
            channel,
            value: scale::up14(u16::from(d1) | (u16::from(d2) << 7)),
        },
    })
}

/// Maps one core event. `sysex` is the block's SysEx arena (its memory must outlive the
/// `process` call the event is handed to).
pub(crate) fn map_input(event: &Event, offset: i32, ppq: f64, sysex: &[u8]) -> Mapped {
    let bus = i32::from(event.port);
    let body = match event.body {
        EventBody::Midi1 { bytes, len } => match decode_midi1(bytes, len) {
            Some(body) => body,
            None => return Mapped::Nothing,
        },
        other => other,
    };
    match body {
        EventBody::NoteOn {
            channel,
            key,
            velocity,
            note_id,
            tuning,
        } => make(
            bus,
            offset,
            ppq,
            kinds::NOTE_ON,
            Event__type0 {
                noteOn: NoteOnEvent {
                    channel: i16::from(channel),
                    pitch: i16::from(key),
                    tuning,
                    velocity,
                    length: 0,
                    noteId: note_id,
                },
            },
        ),
        EventBody::NoteOff {
            channel,
            key,
            velocity,
            note_id,
        } => make(
            bus,
            offset,
            ppq,
            kinds::NOTE_OFF,
            Event__type0 {
                noteOff: NoteOffEvent {
                    channel: i16::from(channel),
                    pitch: i16::from(key),
                    velocity,
                    noteId: note_id,
                    tuning: 0.0,
                },
            },
        ),
        // VST3 has no choke: a zero-velocity note-off is the closest equivalent.
        EventBody::NoteChoke {
            channel,
            key,
            note_id,
        } => make(
            bus,
            offset,
            ppq,
            kinds::NOTE_OFF,
            Event__type0 {
                noteOff: NoteOffEvent {
                    channel: i16::from(channel),
                    pitch: i16::from(key),
                    velocity: 0.0,
                    noteId: note_id,
                    tuning: 0.0,
                },
            },
        ),
        EventBody::PolyPressure {
            channel,
            key,
            value,
        } => make(
            bus,
            offset,
            ppq,
            kinds::POLY_PRESSURE,
            Event__type0 {
                polyPressure: PolyPressureEvent {
                    channel: i16::from(channel),
                    pitch: i16::from(key),
                    pressure: unit(value),
                    noteId: -1,
                },
            },
        ),
        EventBody::NoteExpression {
            channel,
            key,
            note_id,
            kind,
            value,
        } => {
            if kind == NoteExpression::Pressure {
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "normalized pressure is representable in f32"
                )]
                let pressure = value.clamp(0.0, 1.0) as f32;
                return make(
                    bus,
                    offset,
                    ppq,
                    kinds::POLY_PRESSURE,
                    Event__type0 {
                        polyPressure: PolyPressureEvent {
                            channel: i16::from(channel),
                            pitch: i16::from(key),
                            pressure,
                            noteId: note_id,
                        },
                    },
                );
            }
            let Some(type_id) = expression_type(kind) else {
                return Mapped::Nothing;
            };
            let value = if kind == NoteExpression::Tuning {
                (0.5 + value / TUNING_RANGE_SEMITONES).clamp(0.0, 1.0)
            } else {
                value
            };
            make(
                bus,
                offset,
                ppq,
                kinds::NOTE_EXPRESSION,
                Event__type0 {
                    noteExpressionValue: NoteExpressionValueEvent {
                        typeId: type_id,
                        noteId: note_id,
                        value,
                    },
                },
            )
        }
        EventBody::SysEx { start, len } => {
            let (Ok(start), Ok(end)) = (usize::try_from(start), usize::try_from(start + len))
            else {
                return Mapped::Nothing;
            };
            let Some(bytes) = sysex.get(start..end) else {
                return Mapped::Nothing;
            };
            make(
                bus,
                offset,
                ppq,
                kinds::DATA,
                Event__type0 {
                    data: DataEvent {
                        size: len,
                        r#type: kinds::SYSEX,
                        bytes: bytes.as_ptr(),
                    },
                },
            )
        }
        EventBody::ControlChange {
            channel,
            controller,
            value,
        } => Mapped::Controller {
            channel,
            number: usize::from(controller & 0x7f),
            value: f64::from(scale::down7(value)) / 127.0,
        },
        EventBody::ChannelPressure { channel, value } => Mapped::Controller {
            channel,
            number: usize::from(kinds::AFTERTOUCH),
            value: f64::from(scale::down7(value)) / 127.0,
        },
        EventBody::PitchBend { channel, value } => Mapped::Controller {
            channel,
            number: usize::from(kinds::PITCH_BEND),
            value: f64::from(scale::down14(value)) / 16383.0,
        },
        EventBody::ProgramChange {
            channel, program, ..
        } => Mapped::Controller {
            channel,
            number: usize::from(kinds::PROGRAM_CHANGE),
            value: f64::from(program & 0x7f) / 127.0,
        },
        _ => Mapped::Nothing,
    }
}

fn clamp_u8(value: i16, max: u8) -> u8 {
    u8::try_from(value.clamp(0, i16::from(max))).unwrap_or(0)
}

/// The SDK's `int8` is a C `char`, which has no sign on 64-bit ARM Linux.
fn seven_bit(value: core::ffi::c_char) -> u8 {
    value.to_ne_bytes()[0] & 0x7f
}

/// Maps one event a plugin emitted. SysEx output is dropped (the core has no output arena yet).
pub(crate) fn map_output(event: &VstEvent, frames: u32) -> Option<Event> {
    let frame = u32::try_from(event.sampleOffset)
        .unwrap_or(0)
        .min(frames.saturating_sub(1));
    let port = u16::try_from(event.busIndex).unwrap_or(0);
    // SAFETY: the union member read matches `r#type`, which the plugin set.
    let body = unsafe {
        match event.r#type {
            kinds::NOTE_ON => {
                let e = event.__field0.noteOn;
                EventBody::NoteOn {
                    channel: clamp_u8(e.channel, 15),
                    key: clamp_u8(e.pitch, 127),
                    velocity: reported::velocity(e.velocity),
                    note_id: e.noteId,
                    tuning: if e.tuning.is_finite() { e.tuning } else { 0.0 },
                }
            }
            kinds::NOTE_OFF => {
                let e = event.__field0.noteOff;
                EventBody::NoteOff {
                    channel: clamp_u8(e.channel, 15),
                    key: clamp_u8(e.pitch, 127),
                    velocity: reported::velocity(e.velocity),
                    note_id: e.noteId,
                }
            }
            kinds::POLY_PRESSURE => {
                let e = event.__field0.polyPressure;
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "clamped to 0..=u32::MAX before the cast"
                )]
                let value =
                    (f64::from(e.pressure).clamp(0.0, 1.0) * f64::from(u32::MAX)).round() as u32;
                EventBody::PolyPressure {
                    channel: clamp_u8(e.channel, 15),
                    key: clamp_u8(e.pitch, 127),
                    value,
                }
            }
            kinds::NOTE_EXPRESSION => {
                let e = event.__field0.noteExpressionValue;
                let kind = match e.typeId {
                    NoteExpressionTypeIDs_::kVolumeTypeID => NoteExpression::Volume,
                    NoteExpressionTypeIDs_::kPanTypeID => NoteExpression::Pan,
                    NoteExpressionTypeIDs_::kTuningTypeID => NoteExpression::Tuning,
                    NoteExpressionTypeIDs_::kVibratoTypeID => NoteExpression::Vibrato,
                    NoteExpressionTypeIDs_::kExpressionTypeID => NoteExpression::Expression,
                    NoteExpressionTypeIDs_::kBrightnessTypeID => NoteExpression::Brightness,
                    _ => return None,
                };
                let value = reported::normalized(e.value)?;
                let value = if kind == NoteExpression::Tuning {
                    (value - 0.5) * TUNING_RANGE_SEMITONES
                } else {
                    value
                };
                EventBody::NoteExpression {
                    channel: 0,
                    key: 0,
                    note_id: e.noteId,
                    kind,
                    value,
                }
            }
            kinds::LEGACY_CC_OUT => {
                let LegacyMIDICCOutEvent {
                    controlNumber,
                    channel,
                    value,
                    value2,
                } = event.__field0.midiCCOut;
                let channel = seven_bit(channel) & 0x0f;
                match controlNumber {
                    n @ 0..=127 => EventBody::ControlChange {
                        channel,
                        controller: n,
                        value: scale::up7(seven_bit(value)),
                    },
                    kinds::AFTERTOUCH => EventBody::ChannelPressure {
                        channel,
                        value: scale::up7(seven_bit(value)),
                    },
                    kinds::PITCH_BEND => EventBody::PitchBend {
                        channel,
                        value: scale::up14(
                            u16::from(seven_bit(value)) | (u16::from(seven_bit(value2)) << 7),
                        ),
                    },
                    kinds::PROGRAM_CHANGE => EventBody::ProgramChange {
                        channel,
                        program: seven_bit(value),
                        bank: None,
                    },
                    _ => return None,
                }
            }
            _ => return None,
        }
    };
    Some(Event { frame, port, body })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(body: EventBody) -> Mapped {
        map_input(&Event::new(3, body), 3, 1.5, &[0xF0, 1, 2, 3])
    }

    #[test]
    fn notes_round_trip() {
        let on = EventBody::NoteOn {
            channel: 2,
            key: 60,
            velocity: 0.5,
            note_id: 7,
            tuning: 12.0,
        };
        let Mapped::Event(vst) = input(on) else {
            panic!("note-on not mapped")
        };
        assert_eq!(vst.sampleOffset, 3);
        assert_eq!(vst.ppqPosition.to_bits(), 1.5f64.to_bits());
        assert_eq!(map_output(&vst, 16).map(|e| e.body), Some(on));

        let off = EventBody::NoteOff {
            channel: 2,
            key: 60,
            velocity: 0.25,
            note_id: 7,
        };
        let Mapped::Event(vst) = input(off) else {
            panic!("note-off not mapped")
        };
        assert_eq!(map_output(&vst, 16).map(|e| e.body), Some(off));
    }

    /// A plug-in's velocity or expression that is no number goes no further.
    #[test]
    fn output_values_that_are_no_numbers_stay_out() {
        for body in [
            EventBody::NoteOn {
                channel: 0,
                key: 60,
                velocity: 0.5,
                note_id: 7,
                tuning: 0.0,
            },
            EventBody::NoteOff {
                channel: 0,
                key: 60,
                velocity: 0.5,
                note_id: 7,
            },
        ] {
            let Mapped::Event(mut vst) = input(body) else {
                panic!("note not mapped")
            };
            for (reported, taken) in [(f32::NAN, 0.0), (7.0, 1.0), (-7.0, 0.0)] {
                if vst.r#type == kinds::NOTE_ON {
                    vst.__field0.noteOn.velocity = reported;
                } else {
                    vst.__field0.noteOff.velocity = reported;
                }
                let velocity = match map_output(&vst, 16).map(|e| e.body) {
                    Some(
                        EventBody::NoteOn { velocity, .. } | EventBody::NoteOff { velocity, .. },
                    ) => velocity,
                    other => panic!("{other:?} is no note"),
                };
                assert!(
                    (velocity - taken).abs() < 1e-6,
                    "{reported} became {velocity}"
                );
            }
        }
        let Mapped::Event(mut vst) = input(EventBody::NoteExpression {
            channel: 0,
            key: 60,
            note_id: 1,
            kind: NoteExpression::Volume,
            value: 0.5,
        }) else {
            panic!("expression not mapped")
        };
        vst.__field0.noteExpressionValue.value = f64::NAN;
        assert!(map_output(&vst, 16).is_none());
    }

    /// One multi-timbral instance fed on MIDI channels 1..16 hears each note on its own
    /// channel, from a core note and from a raw MIDI 1.0 note alike.
    #[test]
    fn every_midi_channel_reaches_the_plugin() {
        for channel in 0..16_u8 {
            let on = EventBody::NoteOn {
                channel,
                key: 60,
                velocity: 0.5,
                note_id: -1,
                tuning: 0.0,
            };
            let Mapped::Event(vst) = input(on) else {
                panic!("note-on not mapped")
            };
            assert_eq!(map_output(&vst, 16).map(|e| e.body), Some(on));
            let raw = EventBody::Midi1 {
                bytes: [0x90 | channel, 60, 127],
                len: 3,
            };
            let Mapped::Event(vst) = input(raw) else {
                panic!("raw note-on not mapped")
            };
            let Some(EventBody::NoteOn { channel: got, .. }) = map_output(&vst, 16).map(|e| e.body)
            else {
                panic!("raw note-on is a note-on")
            };
            assert_eq!(got, channel);
        }
    }

    #[test]
    fn tuning_expression_uses_vst3_scale() {
        let Mapped::Event(vst) = input(EventBody::NoteExpression {
            channel: 0,
            key: 60,
            note_id: 1,
            kind: NoteExpression::Tuning,
            value: 12.0,
        }) else {
            panic!("expression not mapped")
        };
        // SAFETY: the type says note expression.
        let value = unsafe { vst.__field0.noteExpressionValue.value };
        assert!((value - 0.55).abs() < 1e-12);
        let back = map_output(&vst, 16).unwrap();
        let EventBody::NoteExpression { value, .. } = back.body else {
            panic!("wrong kind")
        };
        assert!((value - 12.0).abs() < 1e-9);
    }

    #[test]
    fn controllers_route_through_midi_mapping() {
        let Mapped::Controller { number, value, .. } = input(EventBody::PitchBend {
            channel: 0,
            value: scale::up14(16383),
        }) else {
            panic!("pitch bend not a controller")
        };
        assert_eq!(number, 129);
        assert!((value - 1.0).abs() < 1e-12);
        let Mapped::Controller { number, value, .. } = input(EventBody::Midi1 {
            bytes: [0xB1, 7, 127],
            len: 3,
        }) else {
            panic!("raw CC not a controller")
        };
        assert_eq!((number, value), (7, 1.0));
    }

    #[test]
    fn sysex_points_into_the_arena() {
        let Mapped::Event(vst) = input(EventBody::SysEx { start: 1, len: 3 }) else {
            panic!("sysex not mapped")
        };
        // SAFETY: the type says data event.
        let data = unsafe { vst.__field0.data };
        assert_eq!(data.size, 3);
        assert!(matches!(
            input(EventBody::SysEx { start: 2, len: 9 }),
            Mapped::Nothing
        ));
    }

    #[test]
    fn raw_midi_decoding() {
        assert_eq!(
            decode_midi1([0x90, 60, 0], 3),
            Some(EventBody::NoteOff {
                channel: 0,
                key: 60,
                velocity: 0.0,
                note_id: -1
            })
        );
        assert_eq!(decode_midi1([0xC3, 5, 0], 1), None);
        assert_eq!(decode_midi1([0xF8, 0, 0], 1), None);
    }

    #[test]
    fn legacy_cc_out() {
        let mut vst = zero_event();
        vst.r#type = kinds::LEGACY_CC_OUT;
        vst.sampleOffset = 40;
        vst.__field0.midiCCOut = LegacyMIDICCOutEvent {
            controlNumber: 74,
            channel: 3,
            value: 64,
            value2: 0,
        };
        let out = map_output(&vst, 32).unwrap();
        assert_eq!(out.frame, 31, "offset clamped into the block");
        assert_eq!(
            out.body,
            EventBody::ControlChange {
                channel: 3,
                controller: 74,
                value: scale::up7(64)
            }
        );
    }
}
