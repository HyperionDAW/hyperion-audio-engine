//! CLAP event lists and the conversions between core events and CLAP events.
//!
//! [`EventList`] is a fixed-capacity list implementing both `clap_input_events` and
//! `clap_output_events`; pushing never allocates (a full list rejects the event), so it can be
//! used on the audio thread. The conversions follow the legacy host:
//!
//! * notes go out as CLAP note events when the plugin's first note input supports the CLAP dialect
//!   and prefers it (or does not support MIDI), otherwise as MIDI 1.0; a note-on never has zero
//!   velocity;
//! * channel messages, raw MIDI and SysEx need the MIDI dialect, MIDI 2.0 packets the MIDI 2.0
//!   dialect;
//! * parameter values travel in the plugin's plain range (see [`super::params`]);
//! * the transport carries tempo, beat and seconds timelines, bar start and number, time
//!   signature, play/record/loop flags and the loop range in beats.

use core::ffi::c_void;
use core::mem::size_of;

use clap_sys::events::{
    CLAP_CORE_EVENT_SPACE_ID, CLAP_EVENT_MIDI, CLAP_EVENT_MIDI_SYSEX, CLAP_EVENT_MIDI2,
    CLAP_EVENT_NOTE_CHOKE, CLAP_EVENT_NOTE_EXPRESSION, CLAP_EVENT_NOTE_OFF, CLAP_EVENT_NOTE_ON,
    CLAP_EVENT_PARAM_GESTURE_BEGIN, CLAP_EVENT_PARAM_GESTURE_END, CLAP_EVENT_PARAM_VALUE,
    CLAP_EVENT_TRANSPORT, CLAP_NOTE_EXPRESSION_BRIGHTNESS, CLAP_NOTE_EXPRESSION_EXPRESSION,
    CLAP_NOTE_EXPRESSION_PAN, CLAP_NOTE_EXPRESSION_PRESSURE, CLAP_NOTE_EXPRESSION_TUNING,
    CLAP_NOTE_EXPRESSION_VIBRATO, CLAP_NOTE_EXPRESSION_VOLUME, CLAP_TRANSPORT_HAS_BEATS_TIMELINE,
    CLAP_TRANSPORT_HAS_SECONDS_TIMELINE, CLAP_TRANSPORT_HAS_TEMPO,
    CLAP_TRANSPORT_HAS_TIME_SIGNATURE, CLAP_TRANSPORT_IS_LOOP_ACTIVE, CLAP_TRANSPORT_IS_PLAYING,
    CLAP_TRANSPORT_IS_RECORDING, clap_event_header, clap_event_midi, clap_event_midi_sysex,
    clap_event_midi2, clap_event_note, clap_event_note_expression, clap_event_param_gesture,
    clap_event_param_value, clap_event_transport, clap_input_events, clap_note_expression,
    clap_output_events,
};
use clap_sys::ext::note_ports::{
    CLAP_NOTE_DIALECT_CLAP, CLAP_NOTE_DIALECT_MIDI, CLAP_NOTE_DIALECT_MIDI_MPE,
    CLAP_NOTE_DIALECT_MIDI2,
};
use clap_sys::fixedpoint::{CLAP_BEATTIME_FACTOR, CLAP_SECTIME_FACTOR};
use hyperion_core::event::scale;
use hyperion_core::{Event, EventBody, NoteExpression, ParamId, TransportInfo};

use super::params::ParamTable;

const fn max(a: usize, b: usize) -> usize {
    if a > b { a } else { b }
}

/// Bytes per slot: the largest standard CLAP event.
const SLOT_BYTES: usize = max(
    size_of::<clap_event_transport>(),
    max(
        size_of::<clap_event_note_expression>(),
        max(
            size_of::<clap_event_param_value>(),
            max(
                size_of::<clap_event_midi_sysex>(),
                max(size_of::<clap_event_midi2>(), size_of::<clap_event_note>()),
            ),
        ),
    ),
);

/// One event slot, aligned for the `f64` and pointer fields of CLAP events.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct Slot([u8; SLOT_BYTES]);

/// A fixed-capacity CLAP event list (input and output side).
pub(crate) struct EventList {
    slots: Box<[Slot]>,
    len: usize,
}

impl core::fmt::Debug for EventList {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EventList")
            .field("len", &self.len)
            .field("capacity", &self.slots.len())
            .finish()
    }
}

/// Header of a core event of type `T`.
fn header<T>(time: u32, kind: u16) -> clap_event_header {
    clap_event_header {
        size: u32::try_from(size_of::<T>()).unwrap_or(0),
        time,
        space_id: CLAP_CORE_EVENT_SPACE_ID,
        type_: kind,
        flags: 0,
    }
}

/// Raw CLAP event structs (`#[repr(C)]`, starting with a `clap_event_header`).
///
/// # Safety
///
/// Implementors must be `#[repr(C)]` structs whose first field is a `clap_event_header` with
/// `size == size_of::<Self>()`.
pub(crate) unsafe trait RawEvent: Copy {}

// SAFETY: all of these are `#[repr(C)]` clap-sys event structs starting with their header.
unsafe impl RawEvent for clap_event_note {}
// SAFETY: as above.
unsafe impl RawEvent for clap_event_note_expression {}
// SAFETY: as above.
unsafe impl RawEvent for clap_event_param_value {}
// SAFETY: as above.
unsafe impl RawEvent for clap_event_param_gesture {}
// SAFETY: as above.
unsafe impl RawEvent for clap_event_midi {}
// SAFETY: as above.
unsafe impl RawEvent for clap_event_midi2 {}
// SAFETY: as above.
unsafe impl RawEvent for clap_event_midi_sysex {}
// SAFETY: as above.
unsafe impl RawEvent for clap_event_transport {}

impl EventList {
    /// A list holding up to `capacity` events (at least one).
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            slots: vec![Slot([0; SLOT_BYTES]); capacity.max(1)].into_boxed_slice(),
            len: 0,
        }
    }

    /// Removes every event.
    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }

    /// Number of events.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Largest number of events the list holds.
    pub(crate) fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// `true` when no event is stored.
    #[cfg_attr(not(test), allow(dead_code, reason = "used by tests"))]
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Copies the event behind `header` (`header.size` bytes). `false` when the list is full or
    /// the event is malformed or larger than a slot.
    ///
    /// # Safety
    ///
    /// `header` must be null or point at a readable event of `header.size` bytes.
    pub(crate) unsafe fn push_raw(&mut self, header: *const clap_event_header) -> bool {
        if header.is_null() || self.len >= self.slots.len() {
            return false;
        }
        // SAFETY: non-null and readable per the contract.
        let size = usize::try_from(unsafe { (*header).size }).unwrap_or(usize::MAX);
        if size < size_of::<clap_event_header>() || size > SLOT_BYTES {
            return false;
        }
        let slot = &mut self.slots[self.len];
        // SAFETY: `size` bytes are readable at `header` and fit into the slot.
        unsafe {
            core::ptr::copy_nonoverlapping(header.cast::<u8>(), slot.0.as_mut_ptr(), size);
        }
        self.len += 1;
        true
    }

    /// Pushes a typed event; `false` when the list is full.
    pub(crate) fn push<T: RawEvent>(&mut self, event: &T) -> bool {
        // SAFETY: `RawEvent` guarantees a header-prefixed event of `size_of::<T>()` bytes.
        unsafe { self.push_raw(core::ptr::from_ref(event).cast::<clap_event_header>()) }
    }

    /// Header of event `index`.
    pub(crate) fn get(&self, index: usize) -> Option<&clap_event_header> {
        let slot = self.slots[..self.len].get(index)?;
        // SAFETY: every stored slot starts with a header copied from a valid event; the slot is
        // aligned for it.
        Some(unsafe { &*slot.0.as_ptr().cast::<clap_event_header>() })
    }

    /// Iterates over the stored events in order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &clap_event_header> {
        (0..self.len).filter_map(|i| self.get(i))
    }

    /// `clap_input_events` view of this list, valid while `self` is borrowed and not moved.
    pub(crate) fn input(&self) -> clap_input_events {
        clap_input_events {
            ctx: core::ptr::from_ref(self).cast_mut().cast::<c_void>(),
            size: Some(input_size),
            get: Some(input_get),
        }
    }

    /// `clap_output_events` view of this list, valid while `self` is mutably borrowed.
    pub(crate) fn output(&mut self) -> clap_output_events {
        clap_output_events {
            ctx: core::ptr::from_mut(self).cast::<c_void>(),
            try_push: Some(output_try_push),
        }
    }
}

unsafe extern "C" fn input_size(list: *const clap_input_events) -> u32 {
    if list.is_null() {
        return 0;
    }
    // SAFETY: `ctx` was set by `EventList::input` and the list outlives the plugin call.
    let events = unsafe { &*(*list).ctx.cast::<EventList>() };
    u32::try_from(events.len()).unwrap_or(u32::MAX)
}

unsafe extern "C" fn input_get(
    list: *const clap_input_events,
    index: u32,
) -> *const clap_event_header {
    if list.is_null() {
        return core::ptr::null();
    }
    // SAFETY: as in `input_size`.
    let events = unsafe { &*(*list).ctx.cast::<EventList>() };
    usize::try_from(index)
        .ok()
        .and_then(|i| events.get(i))
        .map_or(core::ptr::null(), core::ptr::from_ref)
}

unsafe extern "C" fn output_try_push(
    list: *const clap_output_events,
    event: *const clap_event_header,
) -> bool {
    if list.is_null() {
        return false;
    }
    // SAFETY: `ctx` was set by `EventList::output` from an exclusive borrow that lasts for the
    // plugin call; the plugin only calls back from that call.
    let events = unsafe { &mut *(*list).ctx.cast::<EventList>() };
    // SAFETY: the plugin hands a valid event (or null, which is rejected).
    unsafe { events.push_raw(event) }
}

/// Reads a typed event behind a header of the matching type.
///
/// # Safety
///
/// `header` must be the header of a stored event whose type is `T` (checked by the caller from
/// `space_id`/`type_`).
unsafe fn cast<T: RawEvent>(header: &clap_event_header) -> Option<T> {
    if usize::try_from(header.size).ok()? < size_of::<T>() {
        return None;
    }
    // SAFETY: the slot holds at least `size_of::<T>()` bytes of a `T` (checked above) and is
    // 8-aligned.
    Some(unsafe { core::ptr::from_ref(header).cast::<T>().read() })
}

/// What the plugin's first note input accepts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct NoteInput {
    /// Number of note input ports (0: notes are not sent).
    pub ports: u16,
    /// `CLAP_NOTE_DIALECT_*` bits of port 0.
    pub dialects: u32,
    /// Send notes as CLAP note events (legacy rule).
    pub clap_notes: bool,
}

impl NoteInput {
    /// Legacy dialect choice from the first input port's info.
    pub(crate) fn new(ports: u16, supported: u32, preferred: u32) -> Self {
        let clap = supported & CLAP_NOTE_DIALECT_CLAP != 0;
        let midi = supported & CLAP_NOTE_DIALECT_MIDI != 0;
        Self {
            ports,
            dialects: supported,
            clap_notes: clap && (preferred == CLAP_NOTE_DIALECT_CLAP || !midi),
        }
    }

    pub(crate) fn midi(&self) -> bool {
        self.dialects & (CLAP_NOTE_DIALECT_MIDI | CLAP_NOTE_DIALECT_MIDI_MPE) != 0
    }
}

fn clamp_i16(value: u8) -> i16 {
    i16::from(value)
}

fn velocity7(velocity: f32, note_on: bool) -> u8 {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the rounded value is clamped to 0..=127"
    )]
    let v = (f64::from(velocity).clamp(0.0, 1.0) * 127.0).round() as u8;
    if note_on { v.max(1) } else { v }
}

fn expression_id(kind: NoteExpression) -> Option<clap_note_expression> {
    Some(match kind {
        NoteExpression::Volume => CLAP_NOTE_EXPRESSION_VOLUME,
        NoteExpression::Pan => CLAP_NOTE_EXPRESSION_PAN,
        NoteExpression::Tuning => CLAP_NOTE_EXPRESSION_TUNING,
        NoteExpression::Vibrato => CLAP_NOTE_EXPRESSION_VIBRATO,
        NoteExpression::Expression => CLAP_NOTE_EXPRESSION_EXPRESSION,
        NoteExpression::Brightness => CLAP_NOTE_EXPRESSION_BRIGHTNESS,
        NoteExpression::Pressure => CLAP_NOTE_EXPRESSION_PRESSURE,
        _ => return None,
    })
}

fn expression_kind(id: clap_note_expression) -> Option<NoteExpression> {
    Some(match id {
        CLAP_NOTE_EXPRESSION_VOLUME => NoteExpression::Volume,
        CLAP_NOTE_EXPRESSION_PAN => NoteExpression::Pan,
        CLAP_NOTE_EXPRESSION_TUNING => NoteExpression::Tuning,
        CLAP_NOTE_EXPRESSION_VIBRATO => NoteExpression::Vibrato,
        CLAP_NOTE_EXPRESSION_EXPRESSION => NoteExpression::Expression,
        CLAP_NOTE_EXPRESSION_BRIGHTNESS => NoteExpression::Brightness,
        CLAP_NOTE_EXPRESSION_PRESSURE => NoteExpression::Pressure,
        _ => return None,
    })
}

/// CLAP volume expressions are linear gain up to 4 (+12 dB); core volume is that range
/// normalized.
const VOLUME_RANGE: f64 = 4.0;

fn note(
    time: u32,
    kind: u16,
    port: i16,
    channel: u8,
    key: u8,
    note_id: i32,
    velocity: f64,
) -> clap_event_note {
    clap_event_note {
        header: header::<clap_event_note>(time, kind),
        note_id,
        port_index: port,
        channel: clamp_i16(channel & 0x0f),
        key: clamp_i16(key & 0x7f),
        velocity,
    }
}

fn expression(
    time: u32,
    port: i16,
    channel: u8,
    key: u8,
    note_id: i32,
    id: clap_note_expression,
    value: f64,
) -> clap_event_note_expression {
    clap_event_note_expression {
        header: header::<clap_event_note_expression>(time, CLAP_EVENT_NOTE_EXPRESSION),
        expression_id: id,
        note_id,
        port_index: port,
        channel: clamp_i16(channel & 0x0f),
        key: clamp_i16(key & 0x7f),
        value,
    }
}

fn midi(time: u32, port: u16, data: [u8; 3]) -> clap_event_midi {
    clap_event_midi {
        header: header::<clap_event_midi>(time, CLAP_EVENT_MIDI),
        port_index: port,
        data,
    }
}

/// A parameter value event at `time` (plain value, cookie from the parameter table).
pub(crate) fn param_value(time: u32, id: u32, cookie: usize, plain: f64) -> clap_event_param_value {
    clap_event_param_value {
        header: header::<clap_event_param_value>(time, CLAP_EVENT_PARAM_VALUE),
        param_id: id,
        cookie: cookie as *mut c_void,
        note_id: -1,
        port_index: -1,
        channel: -1,
        key: -1,
        value: plain,
    }
}

/// Converts one core event into CLAP events pushed to `list` at `time`. `sysex` is the block's
/// SysEx arena (it must outlive the `process` call the list is handed to). Returns `false` when
/// the list overflowed.
pub(crate) fn push_input(
    list: &mut EventList,
    event: &Event,
    time: u32,
    sysex: &[u8],
    notes: NoteInput,
    params: &ParamTable,
) -> bool {
    if let EventBody::Param { id, value } = event.body {
        return match params.find(id.0) {
            Some(p) => list.push(&param_value(time, p.id, p.cookie, p.to_plain(value))),
            None => true,
        };
    }
    if event.port >= notes.ports {
        return true;
    }
    let port = event.port;
    let iport = i16::try_from(port).unwrap_or(i16::MAX);
    let body = match event.body {
        EventBody::Midi1 { bytes, len } if notes.clap_notes => match decode_note(bytes, len) {
            Some(body) => body,
            None if notes.midi() && len > 0 && bytes[0] >= 0x80 => {
                return list.push(&midi(time, port, bytes));
            }
            None => return true,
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
        } => {
            if notes.clap_notes {
                let v = f64::from(velocity).clamp(1.0 / 127.0, 1.0);
                let mut ok = list.push(&note(
                    time,
                    CLAP_EVENT_NOTE_ON,
                    iport,
                    channel,
                    key,
                    note_id,
                    v,
                ));
                if tuning != 0.0 {
                    ok &= list.push(&expression(
                        time,
                        iport,
                        channel,
                        key,
                        note_id,
                        CLAP_NOTE_EXPRESSION_TUNING,
                        f64::from(tuning) / 100.0,
                    ));
                }
                ok
            } else if notes.midi() {
                list.push(&midi(
                    time,
                    port,
                    [
                        0x90 | (channel & 0x0f),
                        key & 0x7f,
                        velocity7(velocity, true),
                    ],
                ))
            } else {
                true
            }
        }
        EventBody::NoteOff {
            channel,
            key,
            velocity,
            note_id,
        } => {
            if notes.clap_notes {
                let v = f64::from(velocity).clamp(0.0, 1.0);
                list.push(&note(
                    time,
                    CLAP_EVENT_NOTE_OFF,
                    iport,
                    channel,
                    key,
                    note_id,
                    v,
                ))
            } else if notes.midi() {
                list.push(&midi(
                    time,
                    port,
                    [
                        0x80 | (channel & 0x0f),
                        key & 0x7f,
                        velocity7(velocity, false),
                    ],
                ))
            } else {
                true
            }
        }
        EventBody::NoteChoke {
            channel,
            key,
            note_id,
        } => {
            if notes.clap_notes {
                list.push(&note(
                    time,
                    CLAP_EVENT_NOTE_CHOKE,
                    iport,
                    channel,
                    key,
                    note_id,
                    0.0,
                ))
            } else if notes.midi() {
                list.push(&midi(time, port, [0x80 | (channel & 0x0f), key & 0x7f, 0]))
            } else {
                true
            }
        }
        EventBody::NoteExpression {
            channel,
            key,
            note_id,
            kind,
            value,
        } => {
            if notes.clap_notes {
                let Some(id) = expression_id(kind) else {
                    return true;
                };
                let value = if kind == NoteExpression::Volume {
                    value.clamp(0.0, 1.0) * VOLUME_RANGE
                } else {
                    value
                };
                list.push(&expression(time, iport, channel, key, note_id, id, value))
            } else if notes.midi() && kind == NoteExpression::Pressure {
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "the rounded value is clamped to 0..=127"
                )]
                let v = (value.clamp(0.0, 1.0) * 127.0).round() as u8;
                list.push(&midi(time, port, [0xa0 | (channel & 0x0f), key & 0x7f, v]))
            } else {
                true
            }
        }
        EventBody::PolyPressure {
            channel,
            key,
            value,
        } => {
            if notes.midi() {
                list.push(&midi(
                    time,
                    port,
                    [0xa0 | (channel & 0x0f), key & 0x7f, scale::down7(value)],
                ))
            } else if notes.clap_notes {
                list.push(&expression(
                    time,
                    iport,
                    channel,
                    key,
                    -1,
                    CLAP_NOTE_EXPRESSION_PRESSURE,
                    f64::from(value) / f64::from(u32::MAX),
                ))
            } else {
                true
            }
        }
        _ if !notes.midi() => match body {
            EventBody::Ump { words, .. } if notes.dialects & CLAP_NOTE_DIALECT_MIDI2 != 0 => list
                .push(&clap_event_midi2 {
                    header: header::<clap_event_midi2>(time, CLAP_EVENT_MIDI2),
                    port_index: port,
                    data: words,
                }),
            _ => true,
        },
        EventBody::ControlChange {
            channel,
            controller,
            value,
        } => list.push(&midi(
            time,
            port,
            [
                0xb0 | (channel & 0x0f),
                controller & 0x7f,
                scale::down7(value),
            ],
        )),
        EventBody::ChannelPressure { channel, value } => list.push(&midi(
            time,
            port,
            [0xd0 | (channel & 0x0f), scale::down7(value), 0],
        )),
        EventBody::PitchBend { channel, value } => {
            let v = scale::down14(value);
            let lsb = u8::try_from(v & 0x7f).unwrap_or(0);
            let msb = u8::try_from((v >> 7) & 0x7f).unwrap_or(0);
            list.push(&midi(time, port, [0xe0 | (channel & 0x0f), lsb, msb]))
        }
        EventBody::ProgramChange {
            channel,
            program,
            bank,
        } => {
            let ch = channel & 0x0f;
            let mut ok = true;
            if let Some((msb, lsb)) = bank {
                ok &= list.push(&midi(time, port, [0xb0 | ch, 0, msb & 0x7f]));
                ok &= list.push(&midi(time, port, [0xb0 | ch, 32, lsb & 0x7f]));
            }
            ok & list.push(&midi(time, port, [0xc0 | ch, program & 0x7f, 0]))
        }
        EventBody::Midi1 { bytes, len } => {
            if len == 0 || bytes[0] < 0x80 {
                return true;
            }
            let mut data = bytes;
            for (i, b) in data.iter_mut().enumerate() {
                if i >= usize::from(len) {
                    *b = 0;
                }
            }
            list.push(&midi(time, port, data))
        }
        EventBody::Ump { words, .. } => {
            if notes.dialects & CLAP_NOTE_DIALECT_MIDI2 == 0 {
                return true;
            }
            list.push(&clap_event_midi2 {
                header: header::<clap_event_midi2>(time, CLAP_EVENT_MIDI2),
                port_index: port,
                data: words,
            })
        }
        EventBody::SysEx { start, len } => {
            let (Ok(start), Ok(end)) = (
                usize::try_from(start),
                usize::try_from(u64::from(start) + u64::from(len)),
            ) else {
                return true;
            };
            let Some(bytes) = sysex.get(start..end) else {
                return true;
            };
            list.push(&clap_event_midi_sysex {
                header: header::<clap_event_midi_sysex>(time, CLAP_EVENT_MIDI_SYSEX),
                port_index: port,
                buffer: bytes.as_ptr(),
                size: len,
            })
        }
        _ => true,
    }
}

/// Note on/off of a raw MIDI 1.0 message (velocity-0 note-on is a note-off).
fn decode_note(bytes: [u8; 3], len: u8) -> Option<EventBody> {
    if len < 3 {
        return None;
    }
    let channel = bytes[0] & 0x0f;
    let key = bytes[1] & 0x7f;
    let velocity = bytes[2] & 0x7f;
    match bytes[0] & 0xf0 {
        0x90 if velocity > 0 => Some(EventBody::NoteOn {
            channel,
            key,
            velocity: f32::from(velocity) / 127.0,
            note_id: -1,
            tuning: 0.0,
        }),
        0x80 | 0x90 => Some(EventBody::NoteOff {
            channel,
            key,
            velocity: f32::from(velocity) / 127.0,
            note_id: -1,
        }),
        _ => None,
    }
}

fn u8_of(value: i16, max: u8) -> u8 {
    u8::try_from(value.clamp(0, i16::from(max))).unwrap_or(0)
}

/// A velocity the plug-in reported (0 when it is no number).
fn f32_of(value: f64) -> f32 {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "velocities are clamped to 0..=1"
    )]
    let v = value as f32;
    crate::reported::velocity(v)
}

/// Length of a MIDI 1.0 channel message with this status byte.
fn midi1_len(status: u8) -> u8 {
    match status & 0xf0 {
        0xc0 | 0xd0 => 2,
        0x80..=0xe0 => 3,
        _ => match status {
            0xf1 | 0xf3 => 2,
            0xf2 => 3,
            _ => 1,
        },
    }
}

/// Number of 32-bit words of a UMP packet (from its message type).
fn ump_len(first: u32) -> u8 {
    match first >> 28 {
        0x0..=0x2 | 0x6 | 0x7 => 1,
        0x3 | 0x4 | 0x8..=0xa => 2,
        0xb | 0xc => 3,
        _ => 4,
    }
}

/// What a plugin output event means for the host.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Output {
    /// A core event for `events_out`.
    Event(Event),
    /// A parameter value (normalized) for `events_out` and the controller half.
    Param {
        frame: u32,
        id: u32,
        normalized: f64,
    },
    /// Parameter gesture begin (`true`) or end.
    Gesture { id: u32, begin: bool },
}

/// Maps one plugin output event. SysEx output is dropped (the core has no output arena yet).
pub(crate) fn map_output(
    header: &clap_event_header,
    frames: u32,
    params: &ParamTable,
) -> Option<Output> {
    if header.space_id != CLAP_CORE_EVENT_SPACE_ID {
        return None;
    }
    let frame = header.time.min(frames.saturating_sub(1));
    let event = |port: i16, body: EventBody| {
        Some(Output::Event(Event {
            frame,
            port: u16::try_from(port.max(0)).unwrap_or(0),
            body,
        }))
    };
    // SAFETY (all casts below): the type was checked against the core event space ids.
    match header.type_ {
        CLAP_EVENT_PARAM_VALUE => {
            // SAFETY: see above.
            let e = unsafe { cast::<clap_event_param_value>(header) }?;
            let p = params.find(e.param_id)?;
            // A value that is no number is not passed on.
            if !e.value.is_finite() {
                return None;
            }
            Some(Output::Param {
                frame,
                id: e.param_id,
                normalized: p.to_normalized(e.value),
            })
        }
        CLAP_EVENT_PARAM_GESTURE_BEGIN | CLAP_EVENT_PARAM_GESTURE_END => {
            // SAFETY: see above.
            let e = unsafe { cast::<clap_event_param_gesture>(header) }?;
            Some(Output::Gesture {
                id: e.param_id,
                begin: header.type_ == CLAP_EVENT_PARAM_GESTURE_BEGIN,
            })
        }
        CLAP_EVENT_NOTE_ON | CLAP_EVENT_NOTE_OFF | CLAP_EVENT_NOTE_CHOKE => {
            // SAFETY: see above.
            let e = unsafe { cast::<clap_event_note>(header) }?;
            let channel = u8_of(e.channel, 15);
            let key = u8_of(e.key, 127);
            let body = match header.type_ {
                CLAP_EVENT_NOTE_ON => EventBody::NoteOn {
                    channel,
                    key,
                    velocity: f32_of(e.velocity),
                    note_id: e.note_id,
                    tuning: 0.0,
                },
                CLAP_EVENT_NOTE_OFF => EventBody::NoteOff {
                    channel,
                    key,
                    velocity: f32_of(e.velocity),
                    note_id: e.note_id,
                },
                _ => EventBody::NoteChoke {
                    channel,
                    key,
                    note_id: e.note_id,
                },
            };
            event(e.port_index, body)
        }
        CLAP_EVENT_NOTE_EXPRESSION => {
            // SAFETY: see above.
            let e = unsafe { cast::<clap_event_note_expression>(header) }?;
            let kind = expression_kind(e.expression_id)?;
            if !e.value.is_finite() {
                return None;
            }
            let value = if kind == NoteExpression::Volume {
                (e.value / VOLUME_RANGE).clamp(0.0, 1.0)
            } else {
                e.value
            };
            event(
                e.port_index,
                EventBody::NoteExpression {
                    channel: u8_of(e.channel, 15),
                    key: u8_of(e.key, 127),
                    note_id: e.note_id,
                    kind,
                    value,
                },
            )
        }
        CLAP_EVENT_MIDI => {
            // SAFETY: see above.
            let e = unsafe { cast::<clap_event_midi>(header) }?;
            let port = i16::try_from(e.port_index).unwrap_or(0);
            event(
                port,
                EventBody::Midi1 {
                    bytes: e.data,
                    len: midi1_len(e.data[0]),
                },
            )
        }
        CLAP_EVENT_MIDI2 => {
            // SAFETY: see above.
            let e = unsafe { cast::<clap_event_midi2>(header) }?;
            let port = i16::try_from(e.port_index).unwrap_or(0);
            event(
                port,
                EventBody::Ump {
                    words: e.data,
                    len: ump_len(e.data[0]),
                },
            )
        }
        _ => None,
    }
}

/// `round(value * factor)` as a CLAP fixed-point time.
fn fixed(value: f64, factor: i64) -> i64 {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        reason = "fixed-point song positions; out-of-range values saturate"
    )]
    let v = (value * factor as f64).round() as i64;
    v
}

/// Fills the block's transport event (legacy field and flag rules).
pub(crate) fn fill_transport(
    t: &mut clap_event_transport,
    info: &TransportInfo,
    fallback_rate: f64,
) {
    let rate = if info.sample_rate > 0.0 {
        info.sample_rate
    } else {
        fallback_rate
    };
    let mut flags = CLAP_TRANSPORT_HAS_TEMPO
        | CLAP_TRANSPORT_HAS_BEATS_TIMELINE
        | CLAP_TRANSPORT_HAS_SECONDS_TIMELINE
        | CLAP_TRANSPORT_HAS_TIME_SIGNATURE;
    if info.playing {
        flags |= CLAP_TRANSPORT_IS_PLAYING;
    }
    if info.recording {
        flags |= CLAP_TRANSPORT_IS_RECORDING;
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "timeline positions far below 2^52 frames"
    )]
    let seconds = if rate > 0.0 {
        info.position.0 as f64 / rate
    } else {
        0.0
    };
    *t = clap_event_transport {
        header: header::<clap_event_transport>(0, CLAP_EVENT_TRANSPORT),
        flags,
        song_pos_beats: fixed(info.position_beats, CLAP_BEATTIME_FACTOR),
        song_pos_seconds: fixed(seconds, CLAP_SECTIME_FACTOR),
        tempo: info.tempo_bpm,
        tempo_inc: 0.0,
        loop_start_beats: 0,
        loop_end_beats: 0,
        loop_start_seconds: 0,
        loop_end_seconds: 0,
        bar_start: fixed(info.bar_start_beats, CLAP_BEATTIME_FACTOR),
        bar_number: info.bar_index,
        tsig_num: info.time_signature.numerator.max(1),
        tsig_denom: info.time_signature.denominator.max(1),
    };
    if info.looping {
        t.flags |= CLAP_TRANSPORT_IS_LOOP_ACTIVE;
        t.loop_start_beats = fixed(info.loop_start_beats, CLAP_BEATTIME_FACTOR);
        t.loop_end_beats = fixed(info.loop_end_beats, CLAP_BEATTIME_FACTOR);
    }
}

/// A gesture/value message from the audio half to the controller half.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum FromAudio {
    /// The plugin changed a parameter (normalized value).
    Value(ParamId, f64),
    /// Host automation reached the plugin (normalized value): the cache follows silently.
    Automated(ParamId, f64),
    /// The plugin reported a value of a parameter the host wrote in the same block (often its
    /// own quantised copy of the host's value): the cache follows; it is reported only inside a
    /// gesture the plugin opened on it.
    Echo(ParamId, f64),
    /// Gesture begin.
    GestureBegin(ParamId),
    /// Gesture end.
    GestureEnd(ParamId),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clap::params::ParamSlot;

    fn table() -> ParamTable {
        ParamTable::new(vec![
            ParamSlot {
                id: 3,
                min: -10.0,
                max: 10.0,
                stepped: false,
                cookie: 0,
            },
            ParamSlot {
                id: 9,
                min: 0.0,
                max: 4.0,
                stepped: true,
                cookie: 0x10,
            },
        ])
    }

    const CLAP_ONLY: NoteInput = NoteInput {
        ports: 1,
        dialects: CLAP_NOTE_DIALECT_CLAP,
        clap_notes: true,
    };
    const MIDI_ONLY: NoteInput = NoteInput {
        ports: 1,
        dialects: CLAP_NOTE_DIALECT_MIDI,
        clap_notes: false,
    };

    fn push(event: EventBody, notes: NoteInput) -> EventList {
        let mut list = EventList::with_capacity(8);
        assert!(push_input(
            &mut list,
            &Event::new(5, event),
            5,
            b"\xf0\x01\x02\xf7",
            notes,
            &table()
        ));
        list
    }

    #[test]
    fn dialect_choice_follows_the_legacy_rule() {
        let both = CLAP_NOTE_DIALECT_CLAP | CLAP_NOTE_DIALECT_MIDI;
        assert!(NoteInput::new(1, both, CLAP_NOTE_DIALECT_CLAP).clap_notes);
        assert!(!NoteInput::new(1, both, CLAP_NOTE_DIALECT_MIDI).clap_notes);
        assert!(NoteInput::new(1, CLAP_NOTE_DIALECT_CLAP, CLAP_NOTE_DIALECT_MIDI).clap_notes);
        assert!(!NoteInput::new(1, CLAP_NOTE_DIALECT_MIDI, CLAP_NOTE_DIALECT_MIDI).clap_notes);
    }

    #[test]
    fn notes_round_trip_in_both_dialects() {
        let on = EventBody::NoteOn {
            channel: 2,
            key: 60,
            velocity: 0.5,
            note_id: 7,
            tuning: 50.0,
        };
        let list = push(on, CLAP_ONLY);
        assert_eq!(list.len(), 2, "note-on plus tuning expression");
        let first = list.get(0).unwrap();
        assert_eq!((first.type_, first.time), (CLAP_EVENT_NOTE_ON, 5));
        // SAFETY: checked type.
        let e = unsafe { cast::<clap_event_note>(first) }.unwrap();
        assert_eq!((e.channel, e.key, e.note_id, e.port_index), (2, 60, 7, 0));
        assert!((e.velocity - 0.5).abs() < 1e-9);
        // SAFETY: checked type below.
        let t = unsafe { cast::<clap_event_note_expression>(list.get(1).unwrap()) }.unwrap();
        assert_eq!(t.expression_id, CLAP_NOTE_EXPRESSION_TUNING);
        assert!((t.value - 0.5).abs() < 1e-9, "50 cents = 0.5 semitones");

        let Some(Output::Event(back)) = map_output(first, 64, &table()) else {
            panic!("note-on lost");
        };
        assert!(matches!(
            back.body,
            EventBody::NoteOn {
                channel: 2,
                key: 60,
                note_id: 7,
                ..
            }
        ));

        let list = push(on, MIDI_ONLY);
        assert_eq!(list.len(), 1);
        // SAFETY: checked type.
        let m = unsafe { cast::<clap_event_midi>(list.get(0).unwrap()) }.unwrap();
        assert_eq!(m.data, [0x92, 60, 64]);
        let Some(Output::Event(back)) = map_output(list.get(0).unwrap(), 64, &table()) else {
            panic!("MIDI lost");
        };
        assert_eq!(
            back.body,
            EventBody::Midi1 {
                bytes: [0x92, 60, 64],
                len: 3
            }
        );
    }

    #[test]
    fn midi_only_messages_need_the_midi_dialect() {
        let cc = EventBody::ControlChange {
            channel: 1,
            controller: 7,
            value: scale::up7(100),
        };
        assert!(push(cc, CLAP_ONLY).is_empty());
        let list = push(cc, MIDI_ONLY);
        // SAFETY: checked type.
        let m = unsafe { cast::<clap_event_midi>(list.get(0).unwrap()) }.unwrap();
        assert_eq!(m.data, [0xb1, 7, 100]);

        let list = push(EventBody::SysEx { start: 0, len: 4 }, MIDI_ONLY);
        // SAFETY: checked type.
        let s = unsafe { cast::<clap_event_midi_sysex>(list.get(0).unwrap()) }.unwrap();
        assert_eq!(s.size, 4);
        assert!(push(EventBody::SysEx { start: 2, len: 9 }, MIDI_ONLY).is_empty());

        let raw = EventBody::Midi1 {
            bytes: [0x90, 64, 100],
            len: 3,
        };
        let list = push(raw, CLAP_ONLY);
        assert_eq!(
            list.get(0).unwrap().type_,
            CLAP_EVENT_NOTE_ON,
            "raw notes become CLAP notes"
        );
    }

    #[test]
    fn parameters_use_the_plain_range_and_cookie() {
        let list = push(
            EventBody::Param {
                id: ParamId(9),
                value: 0.6,
            },
            NoteInput::default(),
        );
        // SAFETY: checked type.
        let p = unsafe { cast::<clap_event_param_value>(list.get(0).unwrap()) }.unwrap();
        assert_eq!((p.param_id, p.cookie as usize), (9, 0x10));
        assert!((p.value - 2.0).abs() < 1e-9, "stepped values are rounded");
        assert!(
            push(
                EventBody::Param {
                    id: ParamId(4),
                    value: 0.5
                },
                NoteInput::default()
            )
            .is_empty(),
            "unknown ids are dropped"
        );
        let out = param_value(70, 3, 0, 5.0);
        assert_eq!(
            map_output(&out.header, 64, &table()),
            Some(Output::Param {
                frame: 63,
                id: 3,
                normalized: 0.75
            })
        );
    }

    /// A plug-in's value or velocity that is no number goes no further.
    #[test]
    fn output_values_that_are_no_numbers_stay_out() {
        let out = param_value(0, 3, 0, f64::NAN);
        assert_eq!(map_output(&out.header, 64, &table()), None);
        for (reported, taken) in [(f64::NAN, 0.0), (7.0, 1.0), (-7.0, 0.0)] {
            let n = note(0, CLAP_EVENT_NOTE_ON, 0, 0, 1, -1, reported);
            let Some(Output::Event(event)) = map_output(&n.header, 64, &table()) else {
                panic!("note-on lost");
            };
            let EventBody::NoteOn { velocity, .. } = event.body else {
                panic!("{:?} is no note-on", event.body);
            };
            assert!(
                (velocity - taken).abs() < 1e-6,
                "{reported} became {velocity}"
            );
        }
    }

    #[test]
    fn full_lists_reject_events() {
        let mut list = EventList::with_capacity(1);
        let n = note(0, CLAP_EVENT_NOTE_ON, 0, 0, 1, -1, 1.0);
        assert!(list.push(&n));
        assert!(!list.push(&n));
        let mut out = list.output();
        // SAFETY: valid list and event.
        let pushed = unsafe { (out.try_push.unwrap())(&raw mut out, &n.header) };
        assert!(!pushed);
        list.clear();
        let input = list.input();
        // SAFETY: valid list.
        assert_eq!(unsafe { (input.size.unwrap())(&input) }, 0);
    }

    #[test]
    fn transport_fields() {
        let info = TransportInfo {
            sample_rate: 48_000.0,
            playing: true,
            looping: true,
            position: hyperion_core::SampleTime(96_000),
            position_beats: 4.0,
            bar_start_beats: 4.0,
            bar_index: 1,
            tempo_bpm: 120.0,
            loop_start_beats: 2.0,
            loop_end_beats: 6.0,
            ..TransportInfo::default()
        };
        // SAFETY: plain data; zero is valid.
        let mut t: clap_event_transport = unsafe { core::mem::zeroed() };
        fill_transport(&mut t, &info, 44_100.0);
        assert_ne!(t.flags & CLAP_TRANSPORT_IS_PLAYING, 0);
        assert_ne!(t.flags & CLAP_TRANSPORT_IS_LOOP_ACTIVE, 0);
        assert_eq!(t.flags & CLAP_TRANSPORT_IS_RECORDING, 0);
        assert_eq!(t.song_pos_beats, 4 * CLAP_BEATTIME_FACTOR);
        assert_eq!(t.song_pos_seconds, 2 * CLAP_SECTIME_FACTOR);
        assert_eq!(t.loop_end_beats, 6 * CLAP_BEATTIME_FACTOR);
        assert_eq!((t.bar_number, t.tsig_num, t.tsig_denom), (1, 4, 4));
    }
}
