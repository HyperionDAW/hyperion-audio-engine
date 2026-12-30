//! MPE (MIDI Polyphonic Expression): zone configuration, RPN tracking and member-channel ->
//! per-note expression mapping, plus the reverse helpers used when writing MPE data.
//!
//! Behaviour reference is the legacy app: zone announcement is RPN 6 on
//! the master channel followed by RPN null, member bend range is 48 semitones (RPN 0) and the
//! pitch encoding is `8192 + round(st / range * 8191)` clamped to 0..=16383. The exporter and
//! the playback path share [`zone_setup_messages`] so the two can no longer disagree.

#![allow(
    clippy::cast_possible_truncation,
    reason = "values are clamped before every narrowing cast"
)]

use hyperion_core::event::{EventBody, NoteExpression};

mod chain;
mod clip;
mod take;
mod tuning;

pub use chain::{ChainMpeState, SlotMpeTranslator};
pub use clip::{
    DRUM_CHANNEL, Dimension, MEMBER_CHANNELS, MpeAllocNote, RESET_MAX_EVENTS, SEED_MAX_EVENTS,
    Seed, allocate_member_channels, dimension_event, reset_events, seed_events, wire_value,
};
pub use take::{
    ExpressionPoint, ExpressionTake, MAX_RECORDED_POINTS, RecordedExpression, RecordedMpeNote,
    expression_of, expression_over,
};
pub use tuning::NoteTuner;

/// Pitch bend range of a master channel (semitones; the MIDI default).
pub const MASTER_BEND_RANGE: f64 = 2.0;
/// Pitch bend range of an MPE member channel (semitones; MPE 1.0 default, the legacy encoding).
pub const MEMBER_BEND_RANGE: f64 = 48.0;
/// Semitones of a pitch expression curve at full scale (legacy curve value ±1 = ±4 semitones).
pub const PITCH_CURVE_SEMITONES: f64 = 4.0;

/// Which half of the channel range a zone owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ZoneKind {
    /// Master channel 1 (index 0), members ascending from channel 2.
    Lower,
    /// Master channel 16 (index 15), members descending from channel 15.
    Upper,
}

/// One MPE zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MpeZone {
    /// Lower or upper zone.
    pub kind: ZoneKind,
    /// Number of member channels (1..=15).
    pub members: u8,
}

impl MpeZone {
    /// Master channel (0-based).
    pub const fn master(&self) -> u8 {
        match self.kind {
            ZoneKind::Lower => 0,
            ZoneKind::Upper => 15,
        }
    }

    /// `true` if `channel` (0-based) is one of this zone's member channels.
    pub const fn contains_member(&self, channel: u8) -> bool {
        let m = self.members;
        match self.kind {
            ZoneKind::Lower => channel >= 1 && channel <= m,
            ZoneKind::Upper => channel < 15 && channel >= 15u8.saturating_sub(m),
        }
    }

    /// First member channel (0-based) handed out by an allocator.
    pub const fn first_member(&self) -> u8 {
        match self.kind {
            ZoneKind::Lower => 1,
            ZoneKind::Upper => 14,
        }
    }
}

/// Zone layout of a MIDI stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MpeConfig {
    /// Lower zone, if enabled.
    pub lower: Option<MpeZone>,
    /// Upper zone, if enabled.
    pub upper: Option<MpeZone>,
}

impl MpeConfig {
    /// Lower zone only, with `members` member channels (the usual single-zone setup).
    pub const fn lower_zone(members: u8) -> Self {
        Self {
            lower: Some(MpeZone {
                kind: ZoneKind::Lower,
                members,
            }),
            upper: None,
        }
    }

    /// The zone whose member channel `channel` is.
    pub fn member_zone(&self, channel: u8) -> Option<MpeZone> {
        [self.lower, self.upper]
            .into_iter()
            .flatten()
            .find(|z| z.contains_member(channel))
    }

    /// `true` if `channel` is a master channel of an enabled zone.
    pub fn is_master(&self, channel: u8) -> bool {
        [self.lower, self.upper]
            .into_iter()
            .flatten()
            .any(|z| z.master() == channel)
    }

    /// Applies an MPE Configuration Message (RPN 6) received on `channel`. `members == 0`
    /// disables the zone. Returns `false` if `channel` is not a master channel (0 or 15).
    pub fn apply_mcm(&mut self, channel: u8, members: u8) -> bool {
        let members = members.min(15);
        let kind = match channel {
            0 => ZoneKind::Lower,
            15 => ZoneKind::Upper,
            _ => return false,
        };
        let zone = (members > 0).then_some(MpeZone { kind, members });
        match kind {
            ZoneKind::Lower => self.lower = zone,
            ZoneKind::Upper => self.upper = zone,
        }
        // The two zones share 14 member channels; the zone announced last keeps its size and
        // the other one shrinks (or disappears).
        if let (Some(l), Some(u)) = (self.lower, self.upper)
            && l.members.saturating_add(u.members) > 14
        {
            {
                match kind {
                    ZoneKind::Lower => {
                        let rest = 14u8.saturating_sub(l.members);
                        self.upper = (rest > 0).then_some(MpeZone {
                            kind: ZoneKind::Upper,
                            members: rest,
                        });
                    }
                    ZoneKind::Upper => {
                        let rest = 14u8.saturating_sub(u.members);
                        self.lower = (rest > 0).then_some(MpeZone {
                            kind: ZoneKind::Lower,
                            members: rest,
                        });
                    }
                }
            }
        }
        true
    }
}

/// A 3-byte MIDI 1.0 control change message.
pub type Cc3 = [u8; 3];

/// RPN 6 zone announcement for `zone` followed by RPN null (5 control changes).
pub fn zone_setup_messages(zone: MpeZone) -> [Cc3; 5] {
    let c = 0xB0 | zone.master();
    [
        [c, 101, 0],
        [c, 100, 6],
        [c, 6, zone.members.min(15)],
        [c, 101, 127],
        [c, 100, 127],
    ]
}

/// RPN 0 pitch bend sensitivity (whole semitones) for `channel`, followed by RPN null.
pub fn bend_range_messages(channel: u8, semitones: u8) -> [Cc3; 6] {
    let c = 0xB0 | (channel & 0xF);
    [
        [c, 101, 0],
        [c, 100, 0],
        [c, 6, semitones.min(127)],
        [c, 38, 0],
        [c, 101, 127],
        [c, 100, 127],
    ]
}

/// Encodes a per-note pitch offset as a 14-bit pitch bend value (legacy encoding).
pub fn semitones_to_bend14(semitones: f64, range: f64) -> u16 {
    let v = 8192.0 + (semitones / range * 8191.0).round();
    v.clamp(0.0, 16383.0) as u16
}

/// Encodes a bipolar `-1.0..=1.0` expression value as a 7-bit controller value (legacy encoding
/// for pressure and CC74).
pub fn bipolar_to_7bit(v: f64) -> u8 {
    ((v + 1.0) / 2.0 * 127.0).round().clamp(0.0, 127.0) as u8
}

/// Round-robin member channel allocator used when writing MPE (one note per channel).
#[derive(Debug, Clone)]
pub struct ChannelAllocator {
    zone: MpeZone,
    key_on_channel: [Option<u8>; 16],
    next: u8,
}

impl ChannelAllocator {
    /// Creates an allocator for `zone` (at most 15 member channels are used).
    pub fn new(zone: MpeZone) -> Self {
        Self {
            zone: MpeZone {
                members: zone.members.min(15),
                ..zone
            },
            key_on_channel: [None; 16],
            next: 0,
        }
    }

    fn channel_at(&self, i: u8) -> u8 {
        match self.zone.kind {
            ZoneKind::Lower => 1 + i,
            ZoneKind::Upper => 14 - i,
        }
    }

    /// Assigns a free member channel to a new note. When every member sounds, `None` is
    /// returned (the caller decides: steal, or suppress expression).
    pub fn note_on(&mut self, key: u8) -> Option<u8> {
        let n = self.zone.members;
        for step in 0..n {
            let i = (self.next + step) % n;
            let ch = self.channel_at(i);
            if self.key_on_channel[usize::from(ch)].is_none() {
                self.key_on_channel[usize::from(ch)] = Some(key);
                self.next = (i + 1) % n;
                return Some(ch);
            }
        }
        None
    }

    /// Releases the channel carrying `key`; returns it.
    pub fn note_off(&mut self, key: u8) -> Option<u8> {
        let ch = (0..self.zone.members)
            .map(|i| self.channel_at(i))
            .find(|ch| self.key_on_channel[usize::from(*ch)] == Some(key))?;
        self.key_on_channel[usize::from(ch)] = None;
        Some(ch)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct RpnState {
    msb: u8,
    lsb: u8,
    null: bool,
    nrpn: bool,
    data_msb: u8,
}

#[derive(Debug, Clone, Copy)]
struct ChannelState {
    rpn: RpnState,
    bend_range: f64,
    note: Option<(u8, i32)>,
    bend: Option<u32>,
    pressure: Option<u32>,
    brightness: Option<u32>,
}

impl ChannelState {
    const fn new(range: f64) -> Self {
        Self {
            rpn: RpnState {
                msb: 127,
                lsb: 127,
                null: true,
                nrpn: false,
                data_msb: 0,
            },
            bend_range: range,
            note: None,
            bend: None,
            pressure: None,
            brightness: None,
        }
    }
}

/// Maps MPE member-channel messages to per-note expression events.
///
/// Feed every decoded event through [`MpeTracker::process`]. Events on member channels are
/// translated: pitch bend -> [`NoteExpression::Tuning`] (semitones, using the tracked RPN 0
/// range), channel pressure -> [`NoteExpression::Pressure`], CC74 -> [`NoteExpression::Brightness`]
/// (normalised `0..=1`). Everything else, including master channel traffic, passes through.
/// RPN 0 and RPN 6 (zone announcements) are tracked on all channels and also passed through.
#[derive(Debug, Clone)]
pub struct MpeTracker {
    config: MpeConfig,
    channels: [ChannelState; 16],
    /// Emit the last known bend/pressure/CC74 right after a note on (MPE sends them *before*
    /// the note on).
    pub emit_initial_expression: bool,
}

impl MpeTracker {
    /// Default pitch bend range of a master channel (semitones).
    pub const MASTER_BEND_RANGE: f64 = MASTER_BEND_RANGE;
    /// Default pitch bend range of a member channel (semitones).
    pub const MEMBER_BEND_RANGE: f64 = MEMBER_BEND_RANGE;

    /// Creates a tracker for `config`.
    pub fn new(config: MpeConfig) -> Self {
        let mut t = Self {
            config,
            channels: [ChannelState::new(Self::MASTER_BEND_RANGE); 16],
            emit_initial_expression: true,
        };
        t.reset_ranges();
        t
    }

    fn reset_ranges(&mut self) {
        for ch in 0..16u8 {
            let range = if self.config.member_zone(ch).is_some() {
                Self::MEMBER_BEND_RANGE
            } else {
                Self::MASTER_BEND_RANGE
            };
            self.channels[usize::from(ch)].bend_range = range;
        }
    }

    /// Current zone layout.
    pub fn config(&self) -> MpeConfig {
        self.config
    }

    /// Processes one event; `out` receives the translated event(s).
    pub fn process(&mut self, body: &EventBody, out: &mut impl FnMut(EventBody)) {
        match *body {
            EventBody::ControlChange {
                channel,
                controller,
                value,
            } => {
                self.track_rpn(channel, controller, value);
                if controller == crate::cc::BRIGHTNESS && self.is_member(channel) {
                    let st = &mut self.channels[usize::from(channel)];
                    st.brightness = Some(value);
                    if let Some((key, id)) = st.note {
                        out(expr(
                            channel,
                            key,
                            id,
                            NoteExpression::Brightness,
                            unit(value),
                        ));
                    }
                } else {
                    out(*body);
                }
            }
            EventBody::PitchBend { channel, value } if self.is_member(channel) => {
                let st = &mut self.channels[usize::from(channel)];
                st.bend = Some(value);
                if let Some((key, id)) = st.note {
                    let semis = bend_semitones(value, st.bend_range);
                    out(expr(channel, key, id, NoteExpression::Tuning, semis));
                }
            }
            EventBody::ChannelPressure { channel, value } if self.is_member(channel) => {
                let st = &mut self.channels[usize::from(channel)];
                st.pressure = Some(value);
                if let Some((key, id)) = st.note {
                    out(expr(
                        channel,
                        key,
                        id,
                        NoteExpression::Pressure,
                        unit(value),
                    ));
                }
            }
            EventBody::NoteOn {
                channel,
                key,
                note_id,
                ..
            } if self.is_member(channel) => {
                out(*body);
                let emit = self.emit_initial_expression;
                let st = &mut self.channels[usize::from(channel)];
                st.note = Some((key, note_id));
                if emit {
                    if let Some(b) = st.bend.filter(|b| *b != 0x8000_0000) {
                        let semis = bend_semitones(b, st.bend_range);
                        out(expr(channel, key, note_id, NoteExpression::Tuning, semis));
                    }
                    if let Some(p) = st.pressure.filter(|p| *p != 0) {
                        out(expr(
                            channel,
                            key,
                            note_id,
                            NoteExpression::Pressure,
                            unit(p),
                        ));
                    }
                    if let Some(b) = st.brightness {
                        out(expr(
                            channel,
                            key,
                            note_id,
                            NoteExpression::Brightness,
                            unit(b),
                        ));
                    }
                }
            }
            EventBody::NoteOff { channel, key, .. } | EventBody::NoteChoke { channel, key, .. }
                if self.is_member(channel) =>
            {
                out(*body);
                let st = &mut self.channels[usize::from(channel)];
                if st.note.is_some_and(|(k, _)| k == key) {
                    st.note = None;
                    // MPE: pressure returns to zero with the note; bend and timbre persist.
                    st.pressure = None;
                }
            }
            _ => out(*body),
        }
    }

    fn is_member(&self, channel: u8) -> bool {
        self.config.member_zone(channel & 0xF).is_some()
    }

    fn track_rpn(&mut self, channel: u8, controller: u8, value: u32) {
        let v = hyperion_core::event::scale::down7(value);
        let ch = usize::from(channel & 0xF);
        let r = &mut self.channels[ch].rpn;
        match controller {
            crate::cc::RPN_MSB | crate::cc::NRPN_MSB => {
                r.msb = v;
                r.nrpn = controller == crate::cc::NRPN_MSB;
            }
            crate::cc::RPN_LSB | crate::cc::NRPN_LSB => {
                r.lsb = v;
                r.nrpn = controller == crate::cc::NRPN_LSB;
                r.null = r.msb == 127 && r.lsb == 127;
            }
            crate::cc::DATA_ENTRY_MSB if !r.null && !r.nrpn => {
                r.data_msb = v;
                match (r.msb, r.lsb) {
                    (0, 0) => self.channels[ch].bend_range = f64::from(v),
                    (0, 6) => {
                        let cfg_changed = self.config.apply_mcm(channel & 0xF, v);
                        if cfg_changed {
                            self.reset_ranges();
                        }
                    }
                    _ => {}
                }
            }
            crate::cc::DATA_ENTRY_LSB if !r.null && !r.nrpn && (r.msb, r.lsb) == (0, 0) => {
                // Cents part of the bend range.
                self.channels[ch].bend_range = f64::from(r.data_msb) + f64::from(v) / 100.0;
            }
            _ => {}
        }
    }
}

fn unit(v: u32) -> f64 {
    f64::from(v) / f64::from(u32::MAX)
}

fn bend_semitones(value: u32, range: f64) -> f64 {
    (f64::from(value) - 2_147_483_648.0) / 2_147_483_648.0 * range
}

fn expr(channel: u8, key: u8, note_id: i32, kind: NoteExpression, value: f64) -> EventBody {
    EventBody::NoteExpression {
        channel,
        key,
        note_id,
        kind,
        value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::decode_event;

    fn feed(t: &mut MpeTracker, bytes: &[u8]) -> Vec<EventBody> {
        let mut out = Vec::new();
        t.process(&decode_event(bytes).unwrap(), &mut |e| out.push(e));
        out
    }

    #[test]
    fn zone_geometry() {
        let lower = MpeZone {
            kind: ZoneKind::Lower,
            members: 15,
        };
        assert!(!lower.contains_member(0));
        assert!((1..=15).all(|c| lower.contains_member(c)));
        let upper = MpeZone {
            kind: ZoneKind::Upper,
            members: 4,
        };
        assert!((11..=14).all(|c| upper.contains_member(c)));
        assert!(!upper.contains_member(15) && !upper.contains_member(10));
    }

    #[test]
    fn mcm_via_rpn_6_configures_zone() {
        let mut t = MpeTracker::new(MpeConfig::default());
        for m in zone_setup_messages(MpeZone {
            kind: ZoneKind::Lower,
            members: 15,
        }) {
            feed(&mut t, &m);
        }
        assert_eq!(t.config(), MpeConfig::lower_zone(15));
        // Disable again.
        for m in zone_setup_messages(MpeZone {
            kind: ZoneKind::Lower,
            members: 0,
        }) {
            feed(&mut t, &m);
        }
        assert_eq!(t.config(), MpeConfig::default());
    }

    #[test]
    fn zones_share_the_channel_budget() {
        let mut c = MpeConfig::default();
        assert!(c.apply_mcm(0, 10));
        assert!(c.apply_mcm(15, 8));
        assert_eq!(c.upper.unwrap().members, 8);
        assert_eq!(c.lower.unwrap().members, 6);
        assert!(!c.apply_mcm(3, 5));
    }

    #[test]
    fn a_zone_of_all_channels_ends_the_other_zone() {
        let mut c = MpeConfig::default();
        assert!(c.apply_mcm(15, 4));
        assert!(c.apply_mcm(0, 15));
        assert_eq!(c.lower.unwrap().members, 15);
        assert_eq!(c.upper, None);
        // The other way round, and with a count no zone can have.
        assert!(c.apply_mcm(15, 127));
        assert_eq!(c.upper.unwrap().members, 15);
        assert_eq!(c.lower, None);
    }

    #[test]
    fn a_zone_with_too_many_members_uses_the_channels_there_are() {
        for kind in [ZoneKind::Lower, ZoneKind::Upper] {
            let zone = MpeZone { kind, members: 200 };
            assert!(zone.contains_member(7));
            let mut a = ChannelAllocator::new(zone);
            let mut seen: Vec<u8> = (0..15).map(|key| a.note_on(key).unwrap()).collect();
            assert_eq!(a.note_on(99), None);
            seen.sort_unstable();
            seen.dedup();
            assert_eq!(seen.len(), 15, "{kind:?}");
            assert!(seen.iter().all(|&ch| ch < 16));
            assert!(a.note_off(3).is_some());
        }
    }

    #[test]
    fn member_channel_messages_become_note_expression() {
        let mut t = MpeTracker::new(MpeConfig::lower_zone(15));
        // Expression sent before the note on is applied when the note starts.
        assert!(feed(&mut t, &[0xE2, 0x7F, 0x7F]).is_empty()); // bend max on channel 3
        assert!(feed(&mut t, &[0xD2, 127]).is_empty());
        assert!(feed(&mut t, &[0xB2, 74, 127]).is_empty());
        let on = feed(&mut t, &[0x92, 60, 100]);
        assert!(matches!(
            on[0],
            EventBody::NoteOn {
                channel: 2,
                key: 60,
                ..
            }
        ));
        let kinds: Vec<_> = on[1..]
            .iter()
            .map(|e| match e {
                EventBody::NoteExpression { kind, value, .. } => (*kind, *value),
                _ => panic!(),
            })
            .collect();
        assert_eq!(kinds[0].0, NoteExpression::Tuning);
        assert!((kinds[0].1 - 48.0).abs() < 1e-3, "{}", kinds[0].1);
        assert_eq!(kinds[1], (NoteExpression::Pressure, 1.0));
        assert_eq!(kinds[2], (NoteExpression::Brightness, 1.0));
        // Live bend while the note sounds.
        let live = feed(&mut t, &[0xE2, 0, 0x40]);
        match live[0] {
            EventBody::NoteExpression {
                key: 60,
                kind: NoteExpression::Tuning,
                value,
                ..
            } => assert!(value.abs() < 1e-9),
            ref e => panic!("{e:?}"),
        }
    }

    #[test]
    fn bend_range_follows_rpn_0() {
        let mut t = MpeTracker::new(MpeConfig::lower_zone(15));
        for m in bend_range_messages(1, 12) {
            feed(&mut t, &m);
        }
        feed(&mut t, &[0x91, 62, 100]);
        let e = feed(&mut t, &[0xE1, 0x7F, 0x7F]);
        let EventBody::NoteExpression { value, .. } = e[0] else {
            panic!()
        };
        assert!((value - 12.0).abs() < 1e-3);
    }

    #[test]
    fn master_and_non_mpe_traffic_passes_through() {
        let mut t = MpeTracker::new(MpeConfig::lower_zone(15));
        for bytes in [
            &[0xE0u8, 0, 0x50][..],
            &[0xD0, 10],
            &[0xB0, 74, 3],
            &[0x90, 60, 100],
            &[0xB5, 64, 127],
        ] {
            let body = decode_event(bytes).unwrap();
            let mut out = Vec::new();
            t.process(&body, &mut |e| out.push(e));
            assert_eq!(out, [body]);
        }
    }

    #[test]
    fn note_off_clears_note_and_pressure_only() {
        let mut t = MpeTracker::new(MpeConfig::lower_zone(15));
        feed(&mut t, &[0x91, 60, 100]);
        feed(&mut t, &[0xD1, 90]);
        feed(&mut t, &[0x81, 60, 0]);
        // New note on the same channel: no stale pressure.
        let on = feed(&mut t, &[0x91, 62, 100]);
        assert_eq!(on.len(), 1);
    }

    #[test]
    fn allocator_round_robins_and_exhausts() {
        let zone = MpeZone {
            kind: ZoneKind::Lower,
            members: 3,
        };
        let mut a = ChannelAllocator::new(zone);
        assert_eq!(a.note_on(60), Some(1));
        assert_eq!(a.note_on(61), Some(2));
        assert_eq!(a.note_on(62), Some(3));
        assert_eq!(a.note_on(63), None);
        assert_eq!(a.note_off(61), Some(2));
        assert_eq!(a.note_on(64), Some(2));
        let upper = MpeZone {
            kind: ZoneKind::Upper,
            members: 2,
        };
        let mut u = ChannelAllocator::new(upper);
        assert_eq!((u.note_on(1), u.note_on(2)), (Some(14), Some(13)));
    }

    #[test]
    fn legacy_encodings() {
        assert_eq!(semitones_to_bend14(0.0, 48.0), 8192);
        assert_eq!(semitones_to_bend14(48.0, 48.0), 16383);
        assert_eq!(semitones_to_bend14(-48.0, 48.0), 1);
        assert_eq!(semitones_to_bend14(-100.0, 48.0), 0);
        assert_eq!(bipolar_to_7bit(-1.0), 0);
        assert_eq!(bipolar_to_7bit(1.0), 127);
    }
}
