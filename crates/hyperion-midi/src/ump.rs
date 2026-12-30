//! Universal MIDI Packets (UMP) and the MIDI 1.0 <-> MIDI 2.0 translation.
//!
//! Layouts follow the *UMP and MIDI 2.0 Protocol* specification (M2-104-UM):
//!
//! * MT1 system messages, MT2 MIDI 1.0 channel voice: one word,
//!   `mt group status channel data1 data2`.
//! * MT3 7-bit SysEx: two words, up to six data bytes per packet.
//! * MT4 MIDI 2.0 channel voice: two words (`mt group opcode channel byte3 byte4` + 32-bit payload).
//!
//! Value scaling is the spec's min-center-max algorithm (`hyperion_core::event::scale`).
//! Translation rules implemented (spec Appendix D):
//!
//! | MIDI 1.0 | MIDI 2.0 |
//! | --- | --- |
//! | Note On velocity 0 | Note Off, velocity `0x8000` |
//! | Note On/Off, 7-bit velocity | 16-bit velocity (min-center-max up-scaling) |
//! | CC, poly/channel pressure (7 bit) | 32 bit |
//! | Pitch bend (14 bit) | 32 bit |
//! | CC 101/100 + 6/38 (RPN), 99/98 + 6/38 (NRPN) | RPN / NRPN message |
//! | CC 0/32 followed by Program Change | Program Change with "bank valid" |
//!
//! and in the other direction a MIDI 2.0 Note On whose 7-bit velocity would be 0 becomes 1.
//! MIDI 2.0 only messages (per-note controllers, per-note pitch bend, per-note management,
//! relative RPN/NRPN) have no MIDI 1.0 equivalent and are dropped.

#![allow(
    clippy::cast_possible_truncation,
    reason = "bit-field packing: every narrowing cast is preceded by an explicit mask or shift"
)]

use hyperion_core::event::{EventBody, NoteExpression, scale};

/// UMP message type nibbles.
pub mod mt {
    /// Utility messages (NOOP, JR timestamps).
    pub const UTILITY: u8 = 0x0;
    /// System real-time and system common.
    pub const SYSTEM: u8 = 0x1;
    /// MIDI 1.0 channel voice.
    pub const MIDI1_CV: u8 = 0x2;
    /// 7-bit SysEx.
    pub const SYSEX7: u8 = 0x3;
    /// MIDI 2.0 channel voice.
    pub const MIDI2_CV: u8 = 0x4;
    /// 8-bit SysEx and mixed data set.
    pub const DATA128: u8 = 0x5;
}

/// MIDI 2.0 channel voice opcodes.
pub mod op {
    /// Registered per-note controller.
    pub const REGISTERED_PER_NOTE: u8 = 0x0;
    /// Assignable per-note controller.
    pub const ASSIGNABLE_PER_NOTE: u8 = 0x1;
    /// Registered parameter number.
    pub const RPN: u8 = 0x2;
    /// Assignable (non-registered) parameter number.
    pub const NRPN: u8 = 0x3;
    /// Relative registered parameter number.
    pub const RELATIVE_RPN: u8 = 0x4;
    /// Relative assignable parameter number.
    pub const RELATIVE_NRPN: u8 = 0x5;
    /// Per-note pitch bend.
    pub const PER_NOTE_BEND: u8 = 0x6;
    /// Note off.
    pub const NOTE_OFF: u8 = 0x8;
    /// Note on.
    pub const NOTE_ON: u8 = 0x9;
    /// Polyphonic key pressure.
    pub const POLY_PRESSURE: u8 = 0xA;
    /// Control change.
    pub const CONTROL_CHANGE: u8 = 0xB;
    /// Program change.
    pub const PROGRAM_CHANGE: u8 = 0xC;
    /// Channel pressure.
    pub const CHANNEL_PRESSURE: u8 = 0xD;
    /// Pitch bend.
    pub const PITCH_BEND: u8 = 0xE;
    /// Per-note management.
    pub const PER_NOTE_MANAGEMENT: u8 = 0xF;
}

/// Full-scale range of `NoteExpression::Tuning` when carried as a MIDI 2.0 per-note pitch bend.
pub const PER_NOTE_BEND_RANGE_SEMITONES: f64 = 48.0;

/// Registered per-note controller index used for each [`NoteExpression`] kind.
const fn per_note_index(kind: NoteExpression) -> Option<u8> {
    match kind {
        NoteExpression::Volume => Some(7),
        NoteExpression::Pan => Some(10),
        NoteExpression::Expression => Some(11),
        NoteExpression::Brightness => Some(74),
        NoteExpression::Vibrato => Some(1),
        _ => None,
    }
}

fn kind_for_index(index: u8) -> Option<NoteExpression> {
    match index {
        7 => Some(NoteExpression::Volume),
        10 => Some(NoteExpression::Pan),
        11 => Some(NoteExpression::Expression),
        74 => Some(NoteExpression::Brightness),
        1 => Some(NoteExpression::Vibrato),
        _ => None,
    }
}

/// Number of 32-bit words in a packet of message type `mt`.
pub const fn packet_words(mt: u8) -> usize {
    match mt {
        0x0..=0x2 | 0x6 | 0x7 => 1,
        0x3 | 0x4 | 0x8..=0xA => 2,
        0xB | 0xC => 3,
        _ => 4,
    }
}

/// One Universal MIDI Packet (1..=4 words).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Ump {
    words: [u32; 4],
    len: u8,
}

impl Ump {
    /// Builds a packet from `words`; fails if the slice length does not match the packet's
    /// message type.
    pub fn from_words(words: &[u32]) -> Option<Self> {
        let first = *words.first()?;
        let n = packet_words((first >> 28) as u8);
        if words.len() != n {
            return None;
        }
        let mut w = [0u32; 4];
        w[..n].copy_from_slice(words);
        Some(Self {
            words: w,
            len: n as u8,
        })
    }

    /// Words of the packet.
    pub fn words(&self) -> &[u32] {
        &self.words[..usize::from(self.len)]
    }

    /// Message type nibble.
    pub const fn message_type(&self) -> u8 {
        (self.words[0] >> 28) as u8
    }

    /// Group (0..=15).
    pub const fn group(&self) -> u8 {
        ((self.words[0] >> 24) & 0xF) as u8
    }

    /// Status nibble (opcode) for channel voice messages.
    pub const fn opcode(&self) -> u8 {
        ((self.words[0] >> 20) & 0xF) as u8
    }

    /// Channel nibble for channel voice messages.
    pub const fn channel(&self) -> u8 {
        ((self.words[0] >> 16) & 0xF) as u8
    }

    /// Byte 3 of word 0 (note number / controller index / RPN bank).
    pub const fn byte3(&self) -> u8 {
        (self.words[0] >> 8) as u8
    }

    /// Byte 4 of word 0.
    pub const fn byte4(&self) -> u8 {
        self.words[0] as u8
    }

    /// MT1 system message.
    pub const fn system(group: u8, status: u8, d1: u8, d2: u8) -> Self {
        Self {
            words: [
                (1 << 28)
                    | ((group as u32 & 0xF) << 24)
                    | ((status as u32) << 16)
                    | ((d1 as u32) << 8)
                    | d2 as u32,
                0,
                0,
                0,
            ],
            len: 1,
        }
    }

    /// MT2 MIDI 1.0 channel voice message (`opcode` is the status high nibble).
    pub const fn midi1_cv(group: u8, opcode: u8, channel: u8, d1: u8, d2: u8) -> Self {
        Self {
            words: [
                (2 << 28)
                    | ((group as u32 & 0xF) << 24)
                    | ((opcode as u32 & 0xF) << 20)
                    | ((channel as u32 & 0xF) << 16)
                    | ((d1 as u32) << 8)
                    | d2 as u32,
                0,
                0,
                0,
            ],
            len: 1,
        }
    }

    /// MT3 SysEx packet carrying up to six data bytes. `status`: 0 complete, 1 start,
    /// 2 continue, 3 end.
    pub fn sysex7(group: u8, status: u8, data: &[u8]) -> Self {
        let n = data.len().min(6);
        let mut b = [0u8; 6];
        b[..n].copy_from_slice(&data[..n]);
        let w0 = (3 << 28)
            | ((u32::from(group) & 0xF) << 24)
            | ((u32::from(status) & 0xF) << 20)
            | ((n as u32) << 16)
            | (u32::from(b[0]) << 8)
            | u32::from(b[1]);
        let w1 = u32::from_be_bytes([b[2], b[3], b[4], b[5]]);
        Self {
            words: [w0, w1, 0, 0],
            len: 2,
        }
    }

    /// MT4 MIDI 2.0 channel voice message.
    pub const fn midi2_cv(
        group: u8,
        opcode: u8,
        channel: u8,
        byte3: u8,
        byte4: u8,
        word1: u32,
    ) -> Self {
        Self {
            words: [
                (4 << 28)
                    | ((group as u32 & 0xF) << 24)
                    | ((opcode as u32 & 0xF) << 20)
                    | ((channel as u32 & 0xF) << 16)
                    | ((byte3 as u32) << 8)
                    | byte4 as u32,
                word1,
                0,
                0,
            ],
            len: 2,
        }
    }

    /// MIDI 2.0 note on with 16-bit velocity and an attribute.
    pub const fn note_on(
        group: u8,
        channel: u8,
        note: u8,
        velocity: u16,
        attr_type: u8,
        attr_data: u16,
    ) -> Self {
        Self::midi2_cv(
            group,
            op::NOTE_ON,
            channel,
            note,
            attr_type,
            ((velocity as u32) << 16) | attr_data as u32,
        )
    }

    /// MIDI 2.0 note off with 16-bit velocity and an attribute.
    pub const fn note_off(
        group: u8,
        channel: u8,
        note: u8,
        velocity: u16,
        attr_type: u8,
        attr_data: u16,
    ) -> Self {
        Self::midi2_cv(
            group,
            op::NOTE_OFF,
            channel,
            note,
            attr_type,
            ((velocity as u32) << 16) | attr_data as u32,
        )
    }
}

/// Iterates the packets of a word stream. Stops at a truncated trailing packet.
#[derive(Debug, Clone)]
pub struct UmpStream<'a> {
    words: &'a [u32],
}

impl<'a> UmpStream<'a> {
    /// Creates an iterator over `words`.
    pub fn new(words: &'a [u32]) -> Self {
        Self { words }
    }
}

impl Iterator for UmpStream<'_> {
    type Item = Ump;
    fn next(&mut self) -> Option<Ump> {
        let first = *self.words.first()?;
        let n = packet_words((first >> 28) as u8);
        if self.words.len() < n {
            self.words = &[];
            return None;
        }
        let (head, rest) = self.words.split_at(n);
        self.words = rest;
        Ump::from_words(head)
    }
}

// ---------------------------------------------------------------------------------------------
// MIDI 1.0 bytes <-> UMP (MIDI 1.0 protocol: MT1 / MT2 / MT3)
// ---------------------------------------------------------------------------------------------

/// Wraps one complete MIDI 1.0 message (as produced by `Midi1Parser`; SysEx including `F0`/`F7`)
/// in UMP packets of the MIDI 1.0 protocol (MT1, MT2, MT3). Lossless.
pub fn midi1_bytes_to_ump(bytes: &[u8], group: u8, out: &mut (impl FnMut(Ump) + ?Sized)) {
    let Some(&status) = bytes.first() else {
        return;
    };
    let d = |i: usize| bytes.get(i).copied().unwrap_or(0) & 0x7F;
    match status {
        0x80..=0xEF => out(Ump::midi1_cv(group, status >> 4, status & 0xF, d(1), d(2))),
        0xF0 => {
            let end = bytes.len() - usize::from(bytes.last() == Some(&0xF7) && bytes.len() > 1);
            let payload = &bytes[1..end];
            if payload.len() <= 6 {
                out(Ump::sysex7(group, 0, payload));
            } else {
                let chunks = payload.chunks(6);
                let last = chunks.len() - 1;
                for (i, chunk) in chunks.enumerate() {
                    let st = match i {
                        0 => 1,
                        i if i == last => 3,
                        _ => 2,
                    };
                    out(Ump::sysex7(group, st, chunk));
                }
            }
        }
        0xF1..=0xFF => out(Ump::system(group, status, d(1), d(2))),
        _ => {}
    }
}

/// Reassembles MT3 SysEx packets into `F0 .. F7` messages.
///
/// The buffer is allocated once in [`new`](Self::new) and never grows, so `push` is allocation
/// free. A message that exceeds the capacity is dropped as a whole (never delivered truncated)
/// and counted in [`oversized`](Self::oversized). There is deliberately no `Default`: a
/// zero-capacity reassembler would drop everything.
#[derive(Debug, Clone)]
pub struct Sysex7Reassembler {
    buf: Vec<u8>,
    capacity: usize,
    active: bool,
    overflow: bool,
    oversized: u64,
    orphaned: u64,
}

impl Sysex7Reassembler {
    /// Creates a reassembler for messages up to `capacity` bytes including `F0`/`F7`.
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(2);
        Self {
            buf: Vec::with_capacity(capacity),
            capacity,
            active: false,
            overflow: false,
            oversized: 0,
            orphaned: 0,
        }
    }

    /// Messages dropped because they exceeded the capacity.
    pub fn oversized(&self) -> u64 {
        self.oversized
    }

    /// Continue/end packets that arrived without a start packet.
    pub fn orphaned(&self) -> u64 {
        self.orphaned
    }

    /// Feeds an MT3 packet; calls `out` with the complete `F0 .. F7` message when finished.
    pub fn push(&mut self, ump: &Ump, out: &mut impl FnMut(&[u8])) {
        if ump.message_type() != mt::SYSEX7 {
            return;
        }
        let status = ump.opcode();
        let n = usize::from(ump.channel()).min(6);
        let w0 = ump.words[0].to_be_bytes();
        let w1 = ump.words[1].to_be_bytes();
        let all = [w0[2], w0[3], w1[0], w1[1], w1[2], w1[3]];
        if status == 0 || status == 1 {
            if self.active {
                // A new start while one is open: the old one was cut short.
                self.oversized += u64::from(self.overflow);
            }
            self.buf.clear();
            self.buf.push(0xF0);
            self.active = true;
            self.overflow = false;
        }
        if !self.active {
            self.orphaned += 1;
            return;
        }
        if !self.overflow {
            // Keep one byte of room for the closing F7.
            if self.buf.len() + n + 1 > self.capacity {
                self.overflow = true;
            } else {
                self.buf.extend_from_slice(&all[..n]);
            }
        }
        if status == 0 || status == 3 {
            self.active = false;
            if self.overflow {
                self.oversized += 1;
                self.overflow = false;
            } else {
                self.buf.push(0xF7);
                out(&self.buf);
            }
            self.buf.clear();
        }
    }
}

/// Encodes a MIDI 1.0 protocol packet (MT1/MT2) as bytes. Returns the byte count.
pub fn midi1_ump_to_bytes(ump: &Ump, out: &mut [u8; 3]) -> usize {
    match ump.message_type() {
        mt::SYSTEM => {
            let status = (ump.words[0] >> 16) as u8;
            out[0] = status;
            out[1] = (ump.words[0] >> 8) as u8 & 0x7F;
            out[2] = ump.words[0] as u8 & 0x7F;
            match status {
                0xF1 | 0xF3 => 2,
                0xF2 => 3,
                _ => 1,
            }
        }
        mt::MIDI1_CV => {
            let opcode = ump.opcode();
            out[0] = (opcode << 4) | ump.channel();
            out[1] = ump.byte3() & 0x7F;
            out[2] = ump.byte4() & 0x7F;
            if matches!(opcode, 0xC | 0xD) { 2 } else { 3 }
        }
        _ => 0,
    }
}

// ---------------------------------------------------------------------------------------------
// MIDI 1.0 protocol <-> MIDI 2.0 protocol
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default)]
struct ChannelState {
    bank_msb: u8,
    bank_lsb: u8,
    bank_pending: bool,
    sel_msb: u8,
    sel_lsb: u8,
    sel_is_nrpn: bool,
    sel_valid: bool,
    data_msb: u8,
    data_lsb: u8,
}

/// Stateful MIDI 1.0 protocol -> MIDI 2.0 protocol translator (`MT2` in, `MT4` out).
///
/// Tracks per-group/per-channel bank select and RPN/NRPN selection. MT1, MT3 and all other
/// packets pass through unchanged.
#[derive(Debug, Clone)]
pub struct Midi1ToMidi2 {
    state: [[ChannelState; 16]; 16],
}

impl Default for Midi1ToMidi2 {
    fn default() -> Self {
        Self::new()
    }
}

impl Midi1ToMidi2 {
    /// Creates a translator with cleared controller state.
    pub fn new() -> Self {
        Self {
            state: [[ChannelState::default(); 16]; 16],
        }
    }

    /// Translates one packet.
    pub fn translate(&mut self, ump: &Ump, out: &mut (impl FnMut(Ump) + ?Sized)) {
        if ump.message_type() != mt::MIDI1_CV {
            out(*ump);
            return;
        }
        let (g, ch) = (ump.group(), ump.channel());
        let (d1, d2) = (ump.byte3() & 0x7F, ump.byte4() & 0x7F);
        let st = &mut self.state[usize::from(g)][usize::from(ch)];
        match ump.opcode() {
            0x8 => out(Ump::note_off(
                g,
                ch,
                d1,
                scale::up(u32::from(d2), 7, 16) as u16,
                0,
                0,
            )),
            0x9 => {
                if d2 == 0 {
                    out(Ump::note_off(g, ch, d1, 0x8000, 0, 0));
                } else {
                    out(Ump::note_on(
                        g,
                        ch,
                        d1,
                        scale::up(u32::from(d2), 7, 16) as u16,
                        0,
                        0,
                    ));
                }
            }
            0xA => out(Ump::midi2_cv(
                g,
                op::POLY_PRESSURE,
                ch,
                d1,
                0,
                scale::up7(d2),
            )),
            0xB => match d1 {
                crate::cc::BANK_SELECT_MSB => {
                    st.bank_msb = d2;
                    st.bank_pending = true;
                }
                crate::cc::BANK_SELECT_LSB => {
                    st.bank_lsb = d2;
                    st.bank_pending = true;
                }
                crate::cc::RPN_MSB | crate::cc::NRPN_MSB => {
                    st.sel_msb = d2;
                    st.sel_is_nrpn = d1 == crate::cc::NRPN_MSB;
                    st.sel_valid = false;
                    st.data_msb = 0;
                    st.data_lsb = 0;
                }
                crate::cc::RPN_LSB | crate::cc::NRPN_LSB => {
                    st.sel_lsb = d2;
                    st.sel_is_nrpn = d1 == crate::cc::NRPN_LSB;
                    // 127/127 is the "null" selection: data entry no longer addresses a parameter.
                    st.sel_valid = !(st.sel_msb == 127 && st.sel_lsb == 127);
                    st.data_msb = 0;
                    st.data_lsb = 0;
                }
                crate::cc::DATA_ENTRY_MSB | crate::cc::DATA_ENTRY_LSB if st.sel_valid => {
                    if d1 == crate::cc::DATA_ENTRY_MSB {
                        st.data_msb = d2;
                    } else {
                        st.data_lsb = d2;
                    }
                    let v14 = (u16::from(st.data_msb) << 7) | u16::from(st.data_lsb);
                    let opc = if st.sel_is_nrpn { op::NRPN } else { op::RPN };
                    out(Ump::midi2_cv(
                        g,
                        opc,
                        ch,
                        st.sel_msb,
                        st.sel_lsb,
                        scale::up14(v14),
                    ));
                }
                _ => out(Ump::midi2_cv(
                    g,
                    op::CONTROL_CHANGE,
                    ch,
                    d1,
                    0,
                    scale::up7(d2),
                )),
            },
            0xC => {
                let valid = st.bank_pending;
                st.bank_pending = false;
                let w1 = (u32::from(d1) << 24)
                    | if valid {
                        (u32::from(st.bank_msb) << 8) | u32::from(st.bank_lsb)
                    } else {
                        0
                    };
                out(Ump::midi2_cv(
                    g,
                    op::PROGRAM_CHANGE,
                    ch,
                    0,
                    u8::from(valid),
                    w1,
                ));
            }
            0xD => out(Ump::midi2_cv(
                g,
                op::CHANNEL_PRESSURE,
                ch,
                0,
                0,
                scale::up7(d1),
            )),
            0xE => {
                let v14 = (u16::from(d2) << 7) | u16::from(d1);
                out(Ump::midi2_cv(g, op::PITCH_BEND, ch, 0, 0, scale::up14(v14)));
            }
            _ => {}
        }
    }
}

/// Translates a MIDI 2.0 channel voice packet to MIDI 1.0 protocol packets (MT2). Other packets
/// pass through; MIDI 2.0-only messages are dropped.
pub fn midi2_to_midi1(ump: &Ump, out: &mut (impl FnMut(Ump) + ?Sized)) {
    if ump.message_type() != mt::MIDI2_CV {
        out(*ump);
        return;
    }
    let (g, ch) = (ump.group(), ump.channel());
    let note = ump.byte3() & 0x7F;
    let w1 = ump.words[1];
    let cc = |index: u8, value: u8| Ump::midi1_cv(g, 0xB, ch, index, value);
    match ump.opcode() {
        op::NOTE_OFF => {
            let v = scale::down(w1 >> 16, 16, 7) as u8;
            out(Ump::midi1_cv(g, 0x8, ch, note, v));
        }
        op::NOTE_ON => {
            let v = (scale::down(w1 >> 16, 16, 7) as u8).max(1);
            out(Ump::midi1_cv(g, 0x9, ch, note, v));
        }
        op::POLY_PRESSURE => out(Ump::midi1_cv(g, 0xA, ch, note, scale::down7(w1))),
        op::CONTROL_CHANGE => out(cc(ump.byte3() & 0x7F, scale::down7(w1))),
        op::RPN | op::NRPN => {
            let (msb_cc, lsb_cc) = if ump.opcode() == op::NRPN {
                (crate::cc::NRPN_MSB, crate::cc::NRPN_LSB)
            } else {
                (crate::cc::RPN_MSB, crate::cc::RPN_LSB)
            };
            let v14 = scale::down14(w1);
            out(cc(msb_cc, ump.byte3() & 0x7F));
            out(cc(lsb_cc, ump.byte4() & 0x7F));
            out(cc(crate::cc::DATA_ENTRY_MSB, (v14 >> 7) as u8 & 0x7F));
            out(cc(crate::cc::DATA_ENTRY_LSB, v14 as u8 & 0x7F));
        }
        op::PROGRAM_CHANGE => {
            if ump.byte4() & 1 != 0 {
                out(cc(crate::cc::BANK_SELECT_MSB, (w1 >> 8) as u8 & 0x7F));
                out(cc(crate::cc::BANK_SELECT_LSB, w1 as u8 & 0x7F));
            }
            out(Ump::midi1_cv(g, 0xC, ch, (w1 >> 24) as u8 & 0x7F, 0));
        }
        op::CHANNEL_PRESSURE => out(Ump::midi1_cv(g, 0xD, ch, scale::down7(w1), 0)),
        op::PITCH_BEND => {
            let v14 = scale::down14(w1);
            out(Ump::midi1_cv(
                g,
                0xE,
                ch,
                v14 as u8 & 0x7F,
                (v14 >> 7) as u8 & 0x7F,
            ));
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------------------------
// hyperion_core::EventBody <-> UMP
// ---------------------------------------------------------------------------------------------

fn unit_to_u32(v: f64) -> u32 {
    (v.clamp(0.0, 1.0) * f64::from(u32::MAX)).round() as u32
}

fn u32_to_unit(v: u32) -> f64 {
    f64::from(v) / f64::from(u32::MAX)
}

fn velocity_to_u16(v: f32) -> u16 {
    (f64::from(v).clamp(0.0, 1.0) * 65535.0).round() as u16
}

fn u16_to_velocity(v: u16) -> f32 {
    (f64::from(v) / 65535.0) as f32
}

/// Encodes an event as a MIDI 2.0 protocol packet. Returns `None` for events with no UMP form
/// (`SysEx` arena references and `Param`).
///
/// `NoteChoke` has no MIDI 2.0 counterpart and is sent as a note off with velocity 0.
/// `NoteOn` tuning is carried as the pitch 7.9 attribute (type 3). Per-note expression maps to
/// registered per-note controllers (volume 7, pan 10, expression 11, brightness 74, vibrato 1),
/// poly pressure (pressure) and per-note pitch bend (tuning, [`PER_NOTE_BEND_RANGE_SEMITONES`]).
pub fn event_to_ump(body: &EventBody, group: u8) -> Option<Ump> {
    let g = group;
    Some(match *body {
        EventBody::NoteOn {
            channel,
            key,
            velocity,
            tuning,
            ..
        } => {
            let vel = velocity_to_u16(velocity).max(1);
            if tuning == 0.0 {
                Ump::note_on(g, channel, key, vel, 0, 0)
            } else {
                let pitch = ((f64::from(key) + f64::from(tuning) / 100.0) * 512.0)
                    .round()
                    .clamp(0.0, 65535.0) as u16;
                Ump::note_on(g, channel, key, vel, 3, pitch)
            }
        }
        EventBody::NoteOff {
            channel,
            key,
            velocity,
            ..
        } => Ump::note_off(g, channel, key, velocity_to_u16(velocity), 0, 0),
        EventBody::NoteChoke { channel, key, .. } => Ump::note_off(g, channel, key, 0, 0, 0),
        EventBody::NoteExpression {
            channel,
            key,
            kind,
            value,
            ..
        } => match kind {
            NoteExpression::Tuning => {
                let v = 0.5 + value / (2.0 * PER_NOTE_BEND_RANGE_SEMITONES);
                Ump::midi2_cv(g, op::PER_NOTE_BEND, channel, key, 0, unit_to_u32(v))
            }
            NoteExpression::Pressure => {
                Ump::midi2_cv(g, op::POLY_PRESSURE, channel, key, 0, unit_to_u32(value))
            }
            other => Ump::midi2_cv(
                g,
                op::REGISTERED_PER_NOTE,
                channel,
                key,
                per_note_index(other)?,
                unit_to_u32(value),
            ),
        },
        EventBody::PolyPressure {
            channel,
            key,
            value,
        } => Ump::midi2_cv(g, op::POLY_PRESSURE, channel, key, 0, value),
        EventBody::ControlChange {
            channel,
            controller,
            value,
        } => Ump::midi2_cv(g, op::CONTROL_CHANGE, channel, controller, 0, value),
        EventBody::ChannelPressure { channel, value } => {
            Ump::midi2_cv(g, op::CHANNEL_PRESSURE, channel, 0, 0, value)
        }
        EventBody::PitchBend { channel, value } => {
            Ump::midi2_cv(g, op::PITCH_BEND, channel, 0, 0, value)
        }
        EventBody::ProgramChange {
            channel,
            program,
            bank,
        } => {
            let (valid, msb, lsb) = bank.map_or((0, 0, 0), |(m, l)| (1, m, l));
            let w1 = (u32::from(program) << 24) | (u32::from(msb) << 8) | u32::from(lsb);
            Ump::midi2_cv(g, op::PROGRAM_CHANGE, channel, 0, valid, w1)
        }
        EventBody::Midi1 { bytes, len } => {
            let mut packet = None;
            midi1_bytes_to_ump(&bytes[..usize::from(len).min(3)], g, &mut |p| {
                packet = Some(p);
            });
            packet?
        }
        EventBody::Ump { words, len } => Ump::from_words(&words[..usize::from(len).min(4)])?,
        EventBody::SysEx { .. } | EventBody::Param { .. } => return None,
        _ => return None,
    })
}

/// Decodes a UMP into an event. MT4 channel voice messages become the matching [`EventBody`]
/// variant; MT1 becomes `Midi1`; MT2 is up-scaled to the 32-bit event resolution; everything
/// else (RPN/NRPN, per-note management, SysEx, data messages) is preserved as
/// [`EventBody::Ump`].
pub fn ump_to_event(ump: &Ump) -> Option<EventBody> {
    match ump.message_type() {
        mt::MIDI1_CV | mt::SYSTEM => {
            let mut bytes = [0u8; 3];
            let n = midi1_ump_to_bytes(ump, &mut bytes);
            crate::convert::decode_event(&bytes[..n])
        }
        mt::MIDI2_CV => Some(decode_midi2(ump)),
        mt::UTILITY => None,
        _ => Some(EventBody::Ump {
            words: ump.words,
            len: ump.len,
        }),
    }
}

fn decode_midi2(ump: &Ump) -> EventBody {
    let channel = ump.channel();
    let note = ump.byte3() & 0x7F;
    let w1 = ump.words[1];
    let passthrough = || EventBody::Ump {
        words: ump.words,
        len: ump.len,
    };
    match ump.opcode() {
        op::NOTE_ON => {
            let tuning = if ump.byte4() == 3 {
                ((f64::from(w1 & 0xFFFF) / 512.0 - f64::from(note)) * 100.0) as f32
            } else {
                0.0
            };
            EventBody::NoteOn {
                channel,
                key: note,
                velocity: u16_to_velocity((w1 >> 16) as u16),
                note_id: -1,
                tuning,
            }
        }
        op::NOTE_OFF => EventBody::NoteOff {
            channel,
            key: note,
            velocity: u16_to_velocity((w1 >> 16) as u16),
            note_id: -1,
        },
        op::POLY_PRESSURE => EventBody::PolyPressure {
            channel,
            key: note,
            value: w1,
        },
        op::CONTROL_CHANGE => EventBody::ControlChange {
            channel,
            controller: note,
            value: w1,
        },
        op::PROGRAM_CHANGE => EventBody::ProgramChange {
            channel,
            program: (w1 >> 24) as u8 & 0x7F,
            bank: (ump.byte4() & 1 != 0).then_some(((w1 >> 8) as u8 & 0x7F, w1 as u8 & 0x7F)),
        },
        op::CHANNEL_PRESSURE => EventBody::ChannelPressure { channel, value: w1 },
        op::PITCH_BEND => EventBody::PitchBend { channel, value: w1 },
        op::PER_NOTE_BEND => EventBody::NoteExpression {
            channel,
            key: note,
            note_id: -1,
            kind: NoteExpression::Tuning,
            value: (u32_to_unit(w1) - 0.5) * 2.0 * PER_NOTE_BEND_RANGE_SEMITONES,
        },
        op::REGISTERED_PER_NOTE => match kind_for_index(ump.byte4()) {
            Some(kind) => EventBody::NoteExpression {
                channel,
                key: note,
                note_id: -1,
                kind,
                value: u32_to_unit(w1),
            },
            None => passthrough(),
        },
        _ => passthrough(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(f: impl FnOnce(&mut dyn FnMut(Ump))) -> Vec<Ump> {
        let mut v = Vec::new();
        f(&mut |u| v.push(u));
        v
    }

    #[test]
    fn packet_sizes_match_spec() {
        let sizes: Vec<usize> = (0..16).map(packet_words).collect();
        assert_eq!(sizes, [1, 1, 1, 2, 2, 4, 1, 1, 2, 2, 2, 3, 3, 4, 4, 4]);
    }

    #[test]
    fn packet_bit_layout() {
        // MIDI 2.0 note on, group 1, channel 2, note 60, velocity 0xC000, attribute type 3/0x1234.
        let u = Ump::note_on(1, 2, 60, 0xC000, 3, 0x1234);
        assert_eq!(u.words(), [0x4192_3C03, 0xC000_1234]);
        // MIDI 1.0 CV in UMP: note on group 0 ch 0 note 60 vel 100.
        assert_eq!(Ump::midi1_cv(0, 9, 0, 60, 100).words(), [0x2090_3C64]);
        // System: MIDI clock.
        assert_eq!(Ump::system(0, 0xF8, 0, 0).words(), [0x10F8_0000]);
        // SysEx7 complete with 2 bytes.
        assert_eq!(Ump::sysex7(0, 0, &[0x7E, 0x7F]).words(), [0x3002_7E7F, 0]);
    }

    #[test]
    fn stream_iterates_mixed_sizes() {
        let words = [
            0x2090_3C64,
            0x4090_3C00,
            0x8000_0000,
            0x10F8_0000,
            0x4090_3C00,
        ];
        let packets: Vec<_> = UmpStream::new(&words).collect();
        assert_eq!(packets.len(), 3);
        assert_eq!(packets[1].words(), [0x4090_3C00, 0x8000_0000]);
        assert!(Ump::from_words(&[0x4090_3C00]).is_none());
    }

    #[test]
    fn midi1_note_on_off_to_midi2() {
        let mut t = Midi1ToMidi2::new();
        let on = Ump::midi1_cv(0, 9, 3, 60, 100);
        let got = collect(|o| t.translate(&on, o));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].opcode(), op::NOTE_ON);
        assert_eq!(got[0].words[1] >> 16, scale::up(100, 7, 16));
        // Velocity 0 note on -> note off 0x8000.
        let zero = Ump::midi1_cv(0, 9, 3, 60, 0);
        let got = collect(|o| t.translate(&zero, o));
        assert_eq!(got[0].opcode(), op::NOTE_OFF);
        assert_eq!(got[0].words[1] >> 16, 0x8000);
        // Extremes.
        let max = collect(|o| t.translate(&Ump::midi1_cv(0, 9, 0, 1, 127), o));
        assert_eq!(max[0].words[1] >> 16, 0xFFFF);
        let off64 = collect(|o| t.translate(&Ump::midi1_cv(0, 8, 0, 1, 64), o));
        assert_eq!(off64[0].words[1] >> 16, 0x8000);
    }

    #[test]
    fn midi2_note_on_velocity_never_becomes_zero() {
        let u = Ump::note_on(0, 0, 60, 0x0001, 0, 0);
        let got = collect(|o| midi2_to_midi1(&u, o));
        assert_eq!(got[0].byte4(), 1);
        let off = Ump::note_off(0, 0, 60, 0x8000, 0, 0);
        let got = collect(|o| midi2_to_midi1(&off, o));
        assert_eq!(got[0].opcode(), 0x8);
        assert_eq!(got[0].byte4(), 64);
    }

    #[test]
    fn controllers_scale_min_centre_max() {
        let mut t = Midi1ToMidi2::new();
        for (v, expect) in [(0u8, 0u32), (64, 0x8000_0000), (127, 0xFFFF_FFFF)] {
            let got = collect(|o| t.translate(&Ump::midi1_cv(0, 0xB, 1, 7, v), o));
            assert_eq!(got[0].opcode(), op::CONTROL_CHANGE);
            assert_eq!(got[0].byte3(), 7);
            assert_eq!(got[0].words[1], expect);
        }
        for (lsb, msb, expect) in [(0u8, 0x40u8, 0x8000_0000u32), (0x7F, 0x7F, 0xFFFF_FFFF)] {
            let got = collect(|o| t.translate(&Ump::midi1_cv(0, 0xE, 0, lsb, msb), o));
            assert_eq!(got[0].words[1], expect);
        }
        let got = collect(|o| t.translate(&Ump::midi1_cv(0, 0xD, 0, 127, 0), o));
        assert_eq!(got[0].words[1], 0xFFFF_FFFF);
        let got = collect(|o| t.translate(&Ump::midi1_cv(0, 0xA, 0, 60, 64), o));
        assert_eq!((got[0].byte3(), got[0].words[1]), (60, 0x8000_0000));
    }

    #[test]
    fn rpn_sequence_becomes_one_rpn_message() {
        let mut t = Midi1ToMidi2::new();
        let cc = |n, v| Ump::midi1_cv(0, 0xB, 0, n, v);
        let mut got = Vec::new();
        for (n, v) in [(101, 0), (100, 0), (6, 48), (38, 0)] {
            got.extend(collect(|o| t.translate(&cc(n, v), o)));
        }
        // Selection CCs are swallowed; each data entry emits the RPN with the current value.
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].opcode(), op::RPN);
        assert_eq!((got[1].byte3(), got[1].byte4()), (0, 0));
        assert_eq!(got[1].words[1], scale::up14(48 << 7));
        // RPN null selection: data entry is an ordinary controller again.
        let mut t = Midi1ToMidi2::new();
        for (n, v) in [(101, 127), (100, 127)] {
            assert!(collect(|o| t.translate(&cc(n, v), o)).is_empty());
        }
        let got = collect(|o| t.translate(&cc(6, 10), o));
        assert_eq!(got[0].opcode(), op::CONTROL_CHANGE);
    }

    #[test]
    fn nrpn_and_back_to_midi1() {
        let mut t = Midi1ToMidi2::new();
        let cc = |n, v| Ump::midi1_cv(2, 0xB, 5, n, v);
        let mut last = None;
        for (n, v) in [(99, 3), (98, 9), (6, 100), (38, 5)] {
            collect(|o| t.translate(&cc(n, v), o))
                .into_iter()
                .for_each(|u| last = Some(u));
        }
        let nrpn = last.unwrap();
        assert_eq!(
            (nrpn.opcode(), nrpn.byte3(), nrpn.byte4()),
            (op::NRPN, 3, 9)
        );
        let back = collect(|o| midi2_to_midi1(&nrpn, o));
        let seq: Vec<(u8, u8)> = back.iter().map(|u| (u.byte3(), u.byte4())).collect();
        assert_eq!(seq, [(99, 3), (98, 9), (6, 100), (38, 5)]);
    }

    #[test]
    fn bank_select_and_program_change() {
        let mut t = Midi1ToMidi2::new();
        let cc = |n, v| Ump::midi1_cv(0, 0xB, 0, n, v);
        assert!(collect(|o| t.translate(&cc(0, 2), o)).is_empty());
        assert!(collect(|o| t.translate(&cc(32, 5), o)).is_empty());
        let pc = collect(|o| t.translate(&Ump::midi1_cv(0, 0xC, 0, 17, 0), o));
        assert_eq!(pc[0].opcode(), op::PROGRAM_CHANGE);
        assert_eq!(pc[0].byte4() & 1, 1);
        assert_eq!(pc[0].words[1], (17 << 24) | (2 << 8) | 5);
        // Without a new bank select the next program change carries no bank.
        let pc2 = collect(|o| t.translate(&Ump::midi1_cv(0, 0xC, 0, 18, 0), o));
        assert_eq!(pc2[0].byte4() & 1, 0);
        // Back to MIDI 1.0: CC0, CC32, PC.
        let back = collect(|o| midi2_to_midi1(&pc[0], o));
        assert_eq!(back.len(), 3);
        assert_eq!((back[0].byte3(), back[0].byte4()), (0, 2));
        assert_eq!((back[1].byte3(), back[1].byte4()), (32, 5));
        assert_eq!((back[2].opcode(), back[2].byte3()), (0xC, 17));
    }

    #[test]
    fn midi2_only_messages_are_dropped_for_midi1() {
        for u in [
            Ump::midi2_cv(0, op::PER_NOTE_BEND, 0, 60, 0, 0x8000_0000),
            Ump::midi2_cv(0, op::REGISTERED_PER_NOTE, 0, 60, 7, 1),
            Ump::midi2_cv(0, op::PER_NOTE_MANAGEMENT, 0, 60, 3, 0),
            Ump::midi2_cv(0, op::RELATIVE_RPN, 0, 0, 0, 1),
        ] {
            assert!(collect(|o| midi2_to_midi1(&u, o)).is_empty());
        }
    }

    #[test]
    fn midi1_downscale_round_trips_every_7_bit_value() {
        let mut t = Midi1ToMidi2::new();
        for v in 1u8..=127 {
            let up = collect(|o| t.translate(&Ump::midi1_cv(0, 0x9, 0, 60, v), o));
            let down = collect(|o| midi2_to_midi1(&up[0], o));
            assert_eq!(down[0].byte4(), v);
        }
        for v in 0u8..=127 {
            let up = collect(|o| t.translate(&Ump::midi1_cv(0, 0xB, 0, 20, v), o));
            let down = collect(|o| midi2_to_midi1(&up[0], o));
            assert_eq!(down[0].byte4(), v);
        }
        for v14 in (0u16..=0x3FFF).step_by(13) {
            let (lsb, msb) = ((v14 & 0x7F) as u8, (v14 >> 7) as u8);
            let up = collect(|o| t.translate(&Ump::midi1_cv(0, 0xE, 0, lsb, msb), o));
            let down = collect(|o| midi2_to_midi1(&up[0], o));
            assert_eq!((down[0].byte3(), down[0].byte4()), (lsb, msb));
        }
    }

    #[test]
    fn sysex_round_trip_all_lengths() {
        for n in 0usize..40 {
            let mut msg = vec![0xF0];
            msg.extend((0..n).map(|i| (i as u8) & 0x7F));
            msg.push(0xF7);
            let packets = collect(|o| midi1_bytes_to_ump(&msg, 4, o));
            let statuses: Vec<u8> = packets.iter().map(Ump::opcode).collect();
            match n {
                0..=6 => assert_eq!(statuses, [0]),
                _ => {
                    assert_eq!(statuses.first(), Some(&1));
                    assert_eq!(statuses.last(), Some(&3));
                    assert!(statuses[1..statuses.len() - 1].iter().all(|s| *s == 2));
                }
            }
            let mut r = Sysex7Reassembler::new(256);
            let mut out = Vec::new();
            for p in &packets {
                r.push(p, &mut |m| out.push(m.to_vec()));
            }
            assert_eq!(out, [msg], "n = {n}");
        }
    }

    #[test]
    fn sysex_reassembler_drops_oversized_messages_and_counts_them() {
        let mut msg = vec![0xF0];
        msg.extend(std::iter::repeat_n(5u8, 40));
        msg.push(0xF7);
        let packets = collect(|o| midi1_bytes_to_ump(&msg, 0, o));
        let mut r = Sysex7Reassembler::new(16);
        let cap = r.buf.capacity();
        let mut out = Vec::new();
        for p in &packets {
            r.push(p, &mut |m| out.push(m.to_vec()));
        }
        assert!(out.is_empty(), "no truncated delivery");
        assert_eq!(r.oversized(), 1);
        assert_eq!(r.buf.capacity(), cap, "never grows");
        // The next message goes through; a stray continuation is counted.
        let small = collect(|o| midi1_bytes_to_ump(&[0xF0, 1, 2, 0xF7], 0, o));
        r.push(&small[0], &mut |m| out.push(m.to_vec()));
        assert_eq!(out, [vec![0xF0, 1, 2, 0xF7]]);
        r.push(&Ump::sysex7(0, 2, &[1]), &mut |_| panic!("orphan"));
        assert_eq!(r.orphaned(), 1);
    }

    #[test]
    fn event_round_trip_through_ump() {
        let events = [
            EventBody::NoteOn {
                channel: 3,
                key: 64,
                velocity: 0.5,
                note_id: -1,
                tuning: 0.0,
            },
            EventBody::NoteOn {
                channel: 0,
                key: 60,
                velocity: 1.0,
                note_id: -1,
                tuning: 25.0,
            },
            EventBody::NoteOff {
                channel: 15,
                key: 1,
                velocity: 0.25,
                note_id: -1,
            },
            EventBody::PolyPressure {
                channel: 2,
                key: 70,
                value: 0x1234_5678,
            },
            EventBody::ControlChange {
                channel: 9,
                controller: 74,
                value: 0xDEAD_BEEF,
            },
            EventBody::ChannelPressure {
                channel: 1,
                value: 7,
            },
            EventBody::PitchBend {
                channel: 1,
                value: 0x8000_0000,
            },
            EventBody::ProgramChange {
                channel: 4,
                program: 99,
                bank: Some((3, 4)),
            },
            EventBody::ProgramChange {
                channel: 4,
                program: 5,
                bank: None,
            },
        ];
        for e in events {
            let u = event_to_ump(&e, 0).unwrap();
            let back = ump_to_event(&u).unwrap();
            match (e, back) {
                (
                    EventBody::NoteOn {
                        velocity: a,
                        tuning: ta,
                        ..
                    },
                    EventBody::NoteOn {
                        velocity: b,
                        tuning: tb,
                        ..
                    },
                ) => {
                    assert!((a - b).abs() < 1e-4);
                    assert!((ta - tb).abs() < 0.2, "{ta} vs {tb}");
                }
                (
                    EventBody::NoteOff { velocity: a, .. },
                    EventBody::NoteOff { velocity: b, .. },
                ) => {
                    assert!((a - b).abs() < 1e-4);
                }
                (a, b) => assert_eq!(a, b),
            }
        }
    }

    #[test]
    fn note_expression_maps_to_per_note_messages() {
        let tune = EventBody::NoteExpression {
            channel: 1,
            key: 60,
            note_id: -1,
            kind: NoteExpression::Tuning,
            value: 12.0,
        };
        let u = event_to_ump(&tune, 0).unwrap();
        assert_eq!(u.opcode(), op::PER_NOTE_BEND);
        let EventBody::NoteExpression { value, .. } = ump_to_event(&u).unwrap() else {
            panic!("expected expression");
        };
        assert!((value - 12.0).abs() < 1e-6);
        let bright = EventBody::NoteExpression {
            channel: 1,
            key: 60,
            note_id: -1,
            kind: NoteExpression::Brightness,
            value: 0.5,
        };
        let u = event_to_ump(&bright, 0).unwrap();
        assert_eq!((u.opcode(), u.byte4()), (op::REGISTERED_PER_NOTE, 74));
        assert_eq!(ump_to_event(&u).unwrap(), {
            let EventBody::NoteExpression { value, .. } = ump_to_event(&u).unwrap() else {
                panic!();
            };
            EventBody::NoteExpression {
                channel: 1,
                key: 60,
                note_id: -1,
                kind: NoteExpression::Brightness,
                value,
            }
        });
    }
}
