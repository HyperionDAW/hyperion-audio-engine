//! MPE on the plug-in chain side, as in HyperION 1.x: what the MIDI stream announced, and the per-slot adaptation for
//! instruments that cannot hear RPN.
//!
//! Per block the engine calls [`ChainMpeState::track`] once with the chain's MIDI, then per
//! instrument slot:
//! 1. if the slot has an "MPE" on/off parameter and [`SlotMpeTranslator::member_note_arrived`]
//!    returns `true` (once per slot), it switches the parameter on when it is off and never
//!    touches it again;
//! 2. if the slot needs translation (it ignores RPN), [`SlotMpeTranslator::translate`] rewrites
//!    the block's events for it.
//!
//! Channels are 0-based (the legacy "channel 1" is 0).

use hyperion_core::event::{Event, EventBody, scale};

use super::{MASTER_BEND_RANGE, MEMBER_BEND_RANGE};

/// What the chain's MIDI stream announced (audio thread).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChainMpeState {
    rpn_msb: [u8; 16],
    rpn_lsb: [u8; 16],
    declared_bend_range: [f64; 16],
    /// Bit per channel: the stream set its bend range.
    announced: u16,
    lower_zone_members: u8,
}

impl Default for ChainMpeState {
    fn default() -> Self {
        Self::new()
    }
}

impl ChainMpeState {
    /// Nothing announced yet: no zone, every bend range 2 semitones.
    pub const fn new() -> Self {
        Self {
            rpn_msb: [127; 16],
            rpn_lsb: [127; 16],
            declared_bend_range: [MASTER_BEND_RANGE; 16],
            announced: 0,
            lower_zone_members: 0,
        }
    }

    /// Tracks RPN selection, RPN 0 (bend range, at least 1) and the MPE configuration message on
    /// channel 0 (RPN 6: member count; master range 2, members 48). Real-time safe.
    pub fn track(&mut self, events: &[Event]) {
        for e in events {
            self.track_body(&e.body);
        }
    }

    /// [`Self::track`] for one event. Real-time safe.
    pub fn track_body(&mut self, body: &EventBody) {
        if let EventBody::ControlChange {
            channel,
            controller,
            value,
        } = *body
        {
            self.track_cc(channel, controller, scale::down7(value));
        }
    }

    fn track_cc(&mut self, channel: u8, controller: u8, value: u8) {
        let c = usize::from(channel & 0xF);
        match controller {
            101 => self.rpn_msb[c] = value,
            100 => self.rpn_lsb[c] = value,
            6 if self.rpn_msb[c] == 0 && self.rpn_lsb[c] == 0 => {
                self.declared_bend_range[c] = f64::from(value.max(1));
                self.announced |= 1 << c;
            }
            6 if c == 0 && self.rpn_msb[c] == 0 && self.rpn_lsb[c] == 6 => {
                self.lower_zone_members = value.min(15);
                self.declared_bend_range[0] = MASTER_BEND_RANGE;
                self.announced |= 1;
                for member in 1..=usize::from(self.lower_zone_members) {
                    self.declared_bend_range[member] = MEMBER_BEND_RANGE;
                    self.announced |= 1 << member;
                }
            }
            _ => {}
        }
    }

    /// Bend range (semitones) the stream declared for `channel`.
    pub fn declared_bend_range(&self, channel: u8) -> f64 {
        self.declared_bend_range[usize::from(channel & 0xF)]
    }

    /// The bend range the stream set for `channel`, by RPN 0 or an MPE zone; `None` while it
    /// said nothing about that channel.
    pub fn announced_bend_range(&self, channel: u8) -> Option<f64> {
        (self.announced & (1 << (channel & 0xF)) != 0).then(|| self.declared_bend_range(channel))
    }

    /// Member channels of the announced lower zone (0 = none).
    pub fn lower_zone_members(&self) -> u8 {
        self.lower_zone_members
    }

    /// `channel` carries MPE traffic: a member of the announced zone, or a channel whose bend
    /// range was set away from 2 by RPN. Ordinary multi-channel MIDI is not.
    pub fn is_mpe_channel(&self, channel: u8) -> bool {
        let channel = channel & 0xF;
        (self.declared_bend_range(channel) - MASTER_BEND_RANGE).abs() > 0.01
            || (channel >= 1 && channel <= self.lower_zone_members)
    }
}

fn channel_of(body: &EventBody) -> Option<u8> {
    match *body {
        EventBody::NoteOn { channel, .. }
        | EventBody::NoteOff { channel, .. }
        | EventBody::ControlChange { channel, .. }
        | EventBody::ChannelPressure { channel, .. }
        | EventBody::PitchBend { channel, .. } => Some(channel & 0xF),
        _ => None,
    }
}

fn with_channel(body: EventBody, target: u8) -> EventBody {
    match body {
        EventBody::PitchBend { value, .. } => EventBody::PitchBend {
            channel: target,
            value,
        },
        EventBody::ChannelPressure { value, .. } => EventBody::ChannelPressure {
            channel: target,
            value,
        },
        EventBody::ControlChange {
            controller, value, ..
        } => EventBody::ControlChange {
            channel: target,
            controller,
            value,
        },
        other => other,
    }
}

/// The drum channel (legacy "channel 10"): the single-channel output leaves it alone.
const DRUM_CHANNEL: u8 = 9;

/// Per-slot MPE adaptation state (audio thread; one per instrument slot). Fixed size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SlotMpeTranslator {
    switch_checked: bool,
    /// The focus voice's channel: the one channel 0 speaks for (0 = none).
    lead_channel: u8,
    /// Notes held per channel, and in all (single-channel output).
    held: [u16; 16],
    held_total: u16,
    /// When each channel's latest note started (a running count).
    stamp: [u32; 16],
    clock: u32,
    /// Each member channel's latest bend (14 bits) and the range it was declared in.
    bend: [u16; 16],
    bend_range: [u8; 16],
    /// Each member channel's latest pressure, CC 74, CC 1 and CC 11 (`None`: never sent).
    expression: [[Option<u32>; 4]; 16],
    /// The bend sent on channel 0 last (14 bits; `None` after a bend this slot did not make).
    sent_bend: Option<u16>,
    /// RPN selection on channel 0 (7 bits).
    rpn: (u8, u8),
}

impl SlotMpeTranslator {
    /// A fresh slot (the "MPE" switch not yet checked, no lead channel, nothing held).
    pub const fn new() -> Self {
        Self {
            switch_checked: false,
            lead_channel: 0,
            held: [0; 16],
            held_total: 0,
            stamp: [0; 16],
            clock: 0,
            bend: [8192; 16],
            bend_range: [48; 16],
            expression: [[None; 4]; 16],
            sent_bend: None,
            rpn: (127, 127),
        }
    }

    /// The member channel whose expression a single-channel target hears (0 = none yet).
    pub fn lead_channel(&self) -> u8 {
        self.lead_channel
    }

    /// `true` once: the first block in which a note-on arrives on a member channel (inside the
    /// announced zone, or on a channel whose bend range RPN changed). The engine then switches
    /// the slot's "MPE" parameter on if it is off. The zone is announced only at start/seek, so
    /// expression added while playing has no zone until the next start (legacy behaviour).
    pub fn member_note_arrived(&mut self, state: &ChainMpeState, events: &[Event]) -> bool {
        if self.switch_checked {
            return false;
        }
        let member = events.iter().any(|e| {
            matches!(e.body, EventBody::NoteOn { channel, .. }
                if channel >= 1 && (channel <= state.lower_zone_members
                    || (state.declared_bend_range(channel) - MASTER_BEND_RANGE).abs() > 0.01))
        });
        if member {
            self.switch_checked = true;
        }
        member
    }

    /// Rewrites one block's events for a slot that cannot hear RPN, emitting the result in order.
    /// Events for which `is_live(index)` is true (keyboard or controller input of this block)
    /// are never changed: a player's wheel already speaks the plug-in's own range.
    ///
    /// * `per_note == true` (the plug-in's MPE mode is on, or it bends per channel): pitch bend
    ///   on MPE channels ([`ChainMpeState::is_mpe_channel`]) is rescaled from the declared range
    ///   to 48 semitones on member channels (2 on channel 0); everything else passes untouched.
    /// * `per_note == false` (a single-channel instrument; legacy classic pitch output), while the
    ///   stream carries MPE (a zone or an MPE channel): the newest held voice is the **focus** (the
    ///   lead channel) and channel 0 speaks for it.
    ///   - At the first note-on while nothing is held, RPN 0 = `compat_range` (rounded, 1..=48)
    ///     goes out on channel 0, then the RPN is deselected.
    ///   - When the focus changes (a note-on on another member channel, or the focus voice ends
    ///     while others are held: the newest of them), its latest bend (rescaled from its
    ///     declared range to `compat_range`), pressure, CC 74, CC 1 and CC 11 go out on
    ///     channel 0 before the note.
    ///   - The focus voice's bends, pressure and CC 74 / 1 / 11 go to channel 0; other member
    ///     channels' are kept for when they take the focus, and dropped. Other controllers
    ///     move to channel 0.
    ///   - The member channels' RPN and data-entry controllers (their 48-semitone ranges) and
    ///     the zone message on channel 0 are dropped.
    ///   - Notes stay on their channels (an instrument that cannot hear RPN listens on all);
    ///     the drum channel and plain multi-channel MIDI without MPE pass untouched; CC 120 / 123
    ///     forget what is held. A repeated bend value is not sent twice.
    pub fn translate(
        &mut self,
        state: &ChainMpeState,
        per_note: bool,
        compat_range: f64,
        events: &[Event],
        is_live: impl Fn(usize) -> bool,
        out: &mut impl FnMut(Event),
    ) {
        if per_note {
            Self::rescale_members(state, events, is_live, out);
            return;
        }
        let range = if compat_range > 0.0 {
            compat_range.round().clamp(1.0, 48.0)
        } else {
            MASTER_BEND_RANGE
        };
        let mpe_stream = state.lower_zone_members() > 0;
        for (index, event) in events.iter().enumerate() {
            let Some(channel) = channel_of(&event.body) else {
                out(*event);
                continue;
            };
            let handled = channel != DRUM_CHANNEL
                && (state.is_mpe_channel(channel) || (channel == 0 && mpe_stream));
            if !handled || is_live(index) {
                out(*event);
                continue;
            }
            self.fold(state, range, event, channel, out);
        }
    }

    /// The per-note case of [`translate`](Self::translate).
    fn rescale_members(
        state: &ChainMpeState,
        events: &[Event],
        is_live: impl Fn(usize) -> bool,
        out: &mut impl FnMut(Event),
    ) {
        for (index, event) in events.iter().enumerate() {
            let EventBody::PitchBend { channel, value } = event.body else {
                out(*event);
                continue;
            };
            let channel = channel & 0xF;
            if !state.is_mpe_channel(channel) || is_live(index) {
                out(*event);
                continue;
            }
            let from = state.declared_bend_range(channel);
            let to = if channel >= 1 {
                MEMBER_BEND_RANGE
            } else {
                MASTER_BEND_RANGE
            };
            if (from - to).abs() <= 0.01 {
                out(*event);
                continue;
            }
            let semitones = (f64::from(scale::down14(value)) - 8192.0) / 8191.0 * from;
            let body = EventBody::PitchBend {
                channel,
                value: scale::up14(wire_for(semitones, to)),
            };
            out(Event { body, ..*event });
        }
    }

    /// One event of the single-channel case of [`translate`](Self::translate).
    fn fold(
        &mut self,
        state: &ChainMpeState,
        range: f64,
        event: &Event,
        channel: u8,
        out: &mut impl FnMut(Event),
    ) {
        let c = usize::from(channel);
        let to_master = |body: EventBody| Event {
            body: with_channel(body, 0),
            ..*event
        };
        match event.body {
            EventBody::NoteOn { .. } => {
                if self.held_total == 0 {
                    send_range(event, range, out);
                }
                self.held[c] = self.held[c].saturating_add(1);
                self.held_total = self.held_total.saturating_add(1);
                self.clock = self.clock.wrapping_add(1);
                self.stamp[c] = self.clock;
                // A plain channel-0 note after the bent voice ended starts from the centre.
                let takes = if channel >= 1 {
                    channel != self.lead_channel
                } else {
                    self.lead_channel != 0 && self.held[usize::from(self.lead_channel)] == 0
                };
                if takes {
                    self.lead_channel = channel;
                    self.send_focus(event, range, out);
                }
                out(*event);
            }
            EventBody::NoteOff { .. } => {
                out(*event);
                if self.held[c] > 0 {
                    self.held[c] -= 1;
                    self.held_total = self.held_total.saturating_sub(1);
                }
                if channel == self.lead_channel && self.held[c] == 0 {
                    let next = (1..16u8)
                        .filter(|&m| self.held[usize::from(m)] > 0)
                        .max_by_key(|&m| self.stamp[usize::from(m)]);
                    if let Some(next) = next {
                        self.lead_channel = next;
                        self.send_focus(event, range, out);
                    }
                }
            }
            EventBody::PitchBend { value, .. } => {
                if channel == 0 {
                    // Channel 0's own bend: rescaled from its declared range only.
                    let from = state.declared_bend_range(0);
                    let semitones = (f64::from(scale::down14(value)) - 8192.0) / 8191.0 * from;
                    let wire = if (from - range).abs() > 0.01 {
                        wire_for(semitones, range)
                    } else {
                        scale::down14(value)
                    };
                    self.sent_bend = None;
                    out(Event {
                        body: EventBody::PitchBend {
                            channel: 0,
                            value: scale::up14(wire),
                        },
                        ..*event
                    });
                    return;
                }
                self.bend[c] = scale::down14(value);
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "a declared range is 1..=127 whole semitones"
                )]
                let declared = state.declared_bend_range(channel).round().clamp(1.0, 127.0) as u8;
                self.bend_range[c] = declared;
                if channel == self.lead_channel {
                    self.send_bend(event, range, out);
                }
            }
            EventBody::ControlChange {
                controller, value, ..
            } => {
                let v7 = scale::down7(value);
                match controller {
                    crate::cc::ALL_SOUND_OFF | crate::cc::ALL_NOTES_OFF => {
                        self.held = [0; 16];
                        self.held_total = 0;
                        self.lead_channel = 0;
                    }
                    crate::cc::RPN_MSB
                    | crate::cc::RPN_LSB
                    | crate::cc::DATA_ENTRY_MSB
                    | crate::cc::DATA_ENTRY_LSB => {
                        // The member channels' ranges and the zone message stay out.
                        if channel >= 1 {
                            return;
                        }
                        match controller {
                            crate::cc::RPN_MSB => self.rpn.0 = v7,
                            crate::cc::RPN_LSB => self.rpn.1 = v7,
                            _ if self.rpn == (0, 6) => return,
                            _ => {}
                        }
                    }
                    crate::cc::BRIGHTNESS | crate::cc::MOD_WHEEL | crate::cc::EXPRESSION
                        if channel >= 1 =>
                    {
                        let slot = match controller {
                            crate::cc::BRIGHTNESS => 1,
                            crate::cc::MOD_WHEEL => 2,
                            _ => 3,
                        };
                        self.expression[c][slot] = Some(value);
                        if channel != self.lead_channel {
                            return;
                        }
                    }
                    _ => {}
                }
                out(to_master(event.body));
            }
            EventBody::ChannelPressure { value, .. } => {
                if channel >= 1 {
                    self.expression[c][0] = Some(value);
                    if channel != self.lead_channel {
                        return;
                    }
                }
                out(to_master(event.body));
            }
            _ => out(*event),
        }
    }

    /// The focus voice's bend and kept expression, on channel 0 at `at`'s frame.
    fn send_focus(&mut self, at: &Event, range: f64, out: &mut impl FnMut(Event)) {
        self.send_bend(at, range, out);
        let lead = usize::from(self.lead_channel);
        if lead == 0 {
            return;
        }
        let [pressure, cc74, cc1, cc11] = self.expression[lead];
        if let Some(value) = pressure {
            out(Event {
                body: EventBody::ChannelPressure { channel: 0, value },
                ..*at
            });
        }
        for (controller, value) in [
            (crate::cc::BRIGHTNESS, cc74),
            (crate::cc::MOD_WHEEL, cc1),
            (crate::cc::EXPRESSION, cc11),
        ] {
            if let Some(value) = value {
                out(Event {
                    body: EventBody::ControlChange {
                        channel: 0,
                        controller,
                        value,
                    },
                    ..*at
                });
            }
        }
    }

    /// The focus voice's bend rescaled to `range`, on channel 0 unless it was the last one sent.
    fn send_bend(&mut self, at: &Event, range: f64, out: &mut impl FnMut(Event)) {
        let lead = usize::from(self.lead_channel);
        let semitones = if lead == 0 {
            0.0
        } else {
            (f64::from(self.bend[lead]) - 8192.0) / 8191.0 * f64::from(self.bend_range[lead])
        };
        let wire = wire_for(semitones, range);
        if self.sent_bend == Some(wire) {
            return;
        }
        self.sent_bend = Some(wire);
        out(Event {
            body: EventBody::PitchBend {
                channel: 0,
                value: scale::up14(wire),
            },
            ..*at
        });
    }
}

/// RPN 0 (bend range) = `range` semitones on channel 0 at `at`'s frame, then RPN null.
fn send_range(at: &Event, range: f64, out: &mut impl FnMut(Event)) {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to 1..=48"
    )]
    let semitones = range.round().clamp(1.0, 48.0) as u8;
    for (controller, value) in [
        (crate::cc::RPN_MSB, 0),
        (crate::cc::RPN_LSB, 0),
        (crate::cc::DATA_ENTRY_MSB, semitones),
        (crate::cc::DATA_ENTRY_LSB, 0),
        (crate::cc::RPN_MSB, 127),
        (crate::cc::RPN_LSB, 127),
    ] {
        out(Event {
            body: EventBody::ControlChange {
                channel: 0,
                controller,
                value: scale::up7(value),
            },
            ..*at
        });
    }
}

/// `semitones` as a 14-bit bend for a wheel of `range` semitones.
fn wire_for(semitones: f64, range: f64) -> u16 {
    let x = (semitones / range.max(1e-9)).clamp(-1.0, 1.0);
    let span = if x >= 0.0 { 8191.0 } else { 8192.0 };
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to 0..=16383"
    )]
    let wire = (8192.0 + (x * span).round()).clamp(0.0, 16383.0) as u16;
    wire
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpe::{MpeZone, ZoneKind, zone_setup_messages};

    fn cc(frame: u32, channel: u8, controller: u8, value: u8) -> Event {
        Event::new(
            frame,
            EventBody::ControlChange {
                channel,
                controller,
                value: scale::up7(value),
            },
        )
    }

    fn bend(frame: u32, channel: u8, v14: u16) -> Event {
        Event::new(
            frame,
            EventBody::PitchBend {
                channel,
                value: scale::up14(v14),
            },
        )
    }

    fn on(frame: u32, channel: u8, key: u8) -> Event {
        Event::new(
            frame,
            EventBody::NoteOn {
                channel,
                key,
                velocity: 0.8,
                note_id: -1,
                tuning: 0.0,
            },
        )
    }

    fn zone() -> Vec<Event> {
        let z = MpeZone {
            kind: ZoneKind::Lower,
            members: 15,
        };
        zone_setup_messages(z)
            .iter()
            .map(|[_, c, v]| cc(0, 0, *c, *v))
            .collect()
    }

    fn run(
        t: &mut SlotMpeTranslator,
        s: &ChainMpeState,
        per_note: bool,
        events: &[Event],
    ) -> Vec<Event> {
        let mut out = Vec::new();
        t.translate(s, per_note, 2.0, events, |_| false, &mut |e| out.push(e));
        out
    }

    fn v14(e: &Event) -> (u8, u16) {
        match e.body {
            EventBody::PitchBend { channel, value } => (channel, scale::down14(value)),
            _ => panic!("not a bend: {e:?}"),
        }
    }

    #[test]
    fn tracks_mcm_and_rpn0() {
        let mut s = ChainMpeState::new();
        assert!(!s.is_mpe_channel(3));
        s.track(&zone());
        assert_eq!(s.lower_zone_members(), 15);
        assert!((s.declared_bend_range(0) - 2.0).abs() < 1e-12);
        assert!((s.declared_bend_range(5) - 48.0).abs() < 1e-12);
        assert!(s.is_mpe_channel(5) && !s.is_mpe_channel(0));
        // RPN 0 = 24 on channel 3; value 0 becomes 1.
        s.track(&[cc(0, 3, 101, 0), cc(0, 3, 100, 0), cc(0, 3, 6, 24)]);
        assert!((s.declared_bend_range(3) - 24.0).abs() < 1e-12);
        let mut t = ChainMpeState::new();
        t.track(&[cc(0, 4, 101, 0), cc(0, 4, 100, 0), cc(0, 4, 6, 0)]);
        assert!((t.declared_bend_range(4) - 1.0).abs() < 1e-12);
        assert!(t.is_mpe_channel(4));
    }

    #[test]
    fn member_note_flag_fires_once() {
        let mut s = ChainMpeState::new();
        let mut t = SlotMpeTranslator::new();
        assert!(!t.member_note_arrived(&s, &[on(0, 2, 60)])); // no zone yet
        s.track(&zone());
        assert!(t.member_note_arrived(&s, &[on(0, 2, 60)]));
        assert!(!t.member_note_arrived(&s, &[on(0, 3, 60)]));
    }

    #[test]
    fn per_note_target_passes_member_bends_at_48() {
        let mut s = ChainMpeState::new();
        s.track(&zone());
        let mut t = SlotMpeTranslator::new();
        let events = [bend(0, 1, 9000), on(0, 1, 60), bend(10, 0, 8000)];
        assert_eq!(run(&mut t, &s, true, &events), events.to_vec());
        // A member channel whose declared range is 24 is rescaled to 48.
        s.track(&[cc(0, 2, 101, 0), cc(0, 2, 100, 0), cc(0, 2, 6, 24)]);
        let out = run(&mut t, &s, true, &[bend(0, 2, 8192 + 4096)]);
        assert_eq!(v14(&out[0]), (2, 8192 + 2048));
    }

    fn cc_of(e: &Event) -> (u8, u8, u8) {
        match e.body {
            EventBody::ControlChange {
                channel,
                controller,
                value,
            } => (channel, controller, scale::down7(value)),
            _ => panic!("not a controller: {e:?}"),
        }
    }

    fn off(frame: u32, channel: u8, key: u8) -> Event {
        Event::new(
            frame,
            EventBody::NoteOff {
                channel,
                key,
                velocity: 0.0,
                note_id: -1,
            },
        )
    }

    fn pressure(frame: u32, channel: u8, value: u8) -> Event {
        Event::new(
            frame,
            EventBody::ChannelPressure {
                channel,
                value: scale::up7(value),
            },
        )
    }

    /// A member bend of `semis` semitones at the 48-semitone member range.
    fn st(semis: f64) -> u16 {
        (8192.0 + semis / 48.0 * 8191.0).round() as u16
    }

    /// `semis` at a two-semitone wheel, from the quantised member bend.
    fn at_two(member: u16) -> u16 {
        let semis = (f64::from(member) - 8192.0) / 8191.0 * 48.0;
        wire_for(semis, 2.0)
    }

    const RANGE_2: [(u8, u8, u8); 6] = [
        (0, 101, 0),
        (0, 100, 0),
        (0, 6, 2),
        (0, 38, 0),
        (0, 101, 127),
        (0, 100, 127),
    ];

    #[test]
    fn single_channel_target_hears_the_focus_voice_on_channel_0() {
        let mut s = ChainMpeState::new();
        s.track(&zone());
        let mut t = SlotMpeTranslator::new();
        // Note A on ch1 seeded +1 st; note B on ch2 seeded +2 st at a later frame; a later bend
        // on ch1 is kept but not sent because ch2 has the focus; pressure of the focus moves
        // to ch0.
        let events = [
            bend(0, 1, st(1.0)),
            on(0, 1, 60),
            bend(5, 2, st(2.0)),
            on(5, 2, 64),
            bend(9, 1, st(3.0)),
            pressure(9, 2, 100),
        ];
        let out = run(&mut t, &s, false, &events);
        assert_eq!(out.len(), 11, "{out:?}");
        // The first held note: RPN 0 = 2 on channel 0, then the voice's seed bend, then it.
        let range: Vec<_> = out[..6].iter().map(cc_of).collect();
        assert_eq!(range, RANGE_2);
        assert_eq!(v14(&out[6]), (0, at_two(st(1.0))));
        assert_eq!(out[7], events[1]); // notes stay on their member channels
        // The second voice takes the focus with its own seed.
        assert_eq!(v14(&out[8]), (0, at_two(st(2.0))));
        assert_eq!(out[9], events[3]);
        assert_eq!(out[10].body, pressure(0, 0, 100).body);
        assert_eq!(t.lead_channel(), 2);
    }

    #[test]
    fn the_focus_returns_to_the_newest_held_voice_with_its_expression() {
        let mut s = ChainMpeState::new();
        s.track(&zone());
        let mut t = SlotMpeTranslator::new();
        let first = [
            bend(0, 1, st(1.0)),
            pressure(0, 1, 40),
            cc(0, 1, 74, 70),
            on(0, 1, 60),
        ];
        let _ = run(&mut t, &s, false, &first);
        // Ch2 plays over it with its own expression, then ends: ch1 takes the focus again
        // and its bend, pressure and CC 74 go out before anything else of the block.
        let second = [
            cc(2, 2, 11, 90),
            on(2, 2, 64),
            pressure(3, 1, 45),
            off(8, 2, 64),
        ];
        let out = run(&mut t, &s, false, &second);
        // No range (ch1 is still held); the focus moves to ch2: centre bend, its CC 11.
        assert_eq!(v14(&out[0]), (0, 8192));
        assert_eq!(cc_of(&out[1]), (0, 11, 90));
        assert_eq!(out[2], second[1]);
        // Ch1's pressure while ch2 leads is kept, not sent; ch2's note-off passes.
        assert_eq!(out[3], second[3]);
        assert_eq!(v14(&out[4]), (0, at_two(st(1.0))));
        assert_eq!(out[5].body, pressure(0, 0, 45).body);
        assert_eq!(cc_of(&out[6]), (0, 74, 70));
        assert_eq!(out.len(), 7, "{out:?}");
        assert_eq!(t.lead_channel(), 1);

        // Nothing held any more: the next note sends the range again.
        let out = run(&mut t, &s, false, &[off(0, 1, 60), on(4, 3, 62)]);
        let range: Vec<_> = out[1..7].iter().map(cc_of).collect();
        assert_eq!(range, RANGE_2);
    }

    #[test]
    fn member_ranges_and_the_zone_message_stay_out() {
        let mut s = ChainMpeState::new();
        s.track(&zone());
        let mut t = SlotMpeTranslator::new();
        let mut events = zone();
        events.extend([
            cc(0, 3, 101, 0),
            cc(0, 3, 100, 0),
            cc(0, 3, 6, 48),
            cc(0, 3, 38, 0),
            cc(0, 3, 64, 127),
        ]);
        let out = run(&mut t, &s, false, &events);
        // The zone message's RPN selection passes on channel 0, its data entry does not; the
        // member channel's RPN is dropped and its sustain moves to channel 0.
        assert!(out.iter().all(|e| cc_of(e).0 == 0), "{out:?}");
        assert!(out.iter().all(|e| cc_of(e).1 != 6 && cc_of(e).1 != 38));
        assert_eq!(cc_of(out.last().unwrap()), (0, 64, 127));
    }

    #[test]
    fn live_events_and_ordinary_channels_pass_untouched() {
        let mut s = ChainMpeState::new();
        s.track(&zone());
        let mut t = SlotMpeTranslator::new();
        let events = [on(0, 3, 60), bend(1, 3, 12_000), bend(2, 3, 12_000)];
        let mut out = Vec::new();
        t.translate(&s, false, 2.0, &events, |i| i == 1, &mut |e| out.push(e));
        assert!(out.contains(&events[1])); // live: untouched
        assert_eq!(v14(out.last().unwrap()).0, 0); // rendered: folded
        // Without a zone or RPN, multi-channel MIDI is not MPE; the drum channel never is.
        let plain = ChainMpeState::new();
        let events = [on(0, 3, 60), bend(1, 3, 12_000)];
        assert_eq!(run(&mut t, &plain, false, &events), events.to_vec());
        let drums = [on(0, 9, 36), bend(1, 9, 12_000)];
        assert_eq!(run(&mut t, &s, false, &drums), drums.to_vec());
    }
}
