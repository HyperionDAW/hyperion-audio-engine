//! MIDI input channel of an insert slot ([`InsertDesc::midi_channel`](crate::session::InsertDesc)):
//! the insert hears one MIDI channel of the track's stream (clips, pattern lanes and live
//! input alike), as a part of a multi-timbral setup does.
//!
//! Rules:
//! * events on the slot's channel pass, and events that have no channel (parameters, SysEx);
//! * releases pass on every channel, so a note can never be left hanging when the filter
//!   changes while it sounds: note-offs, note chokes and the channel mode controllers
//!   (120 and up: all sound off, all notes off, …);
//! * a slot on channel 1, the master channel of the MPE lower zone, also hears the zone's
//!   member channels once the stream has announced the zone (RPN 6 on channel 1);
//! * the channel of an event is never rewritten.

use hyperion_core::{Event, EventBody, EventBuffer};
use hyperion_midi::mpe::ChainMpeState;

/// First channel mode controller (all sound off); they pass on every channel.
const FIRST_CHANNEL_MODE_CONTROLLER: u8 = 120;

/// The channel filter of one insert slot (audio thread).
#[derive(Debug, Clone, Copy)]
pub(crate) struct MidiChannelFilter {
    /// The channel the slot hears, 0-based.
    channel: u8,
    /// What the track's stream announced: the member count of the MPE lower zone.
    chain: ChainMpeState,
}

impl MidiChannelFilter {
    /// The filter for a slot set to `midi_channel` (1..=16); `None` for 0 (every channel) and
    /// for values that are no channel.
    pub(crate) fn new(midi_channel: u8) -> Option<Self> {
        (1..=16).contains(&midi_channel).then(|| Self {
            channel: midi_channel - 1,
            chain: ChainMpeState::new(),
        })
    }

    /// What the stream announced before a plan swap stays known.
    pub(crate) fn adopt(&mut self, old: &Self) {
        self.chain = old.chain;
    }

    /// `true` when the slot hears `body`.
    fn passes(&self, body: &EventBody) -> bool {
        let channel = match *body {
            // Releases pass on every channel.
            EventBody::NoteOff { .. } | EventBody::NoteChoke { .. } => return true,
            EventBody::ControlChange { controller, .. }
                if controller >= FIRST_CHANNEL_MODE_CONTROLLER =>
            {
                return true;
            }
            EventBody::NoteOn { channel, .. }
            | EventBody::NoteExpression { channel, .. }
            | EventBody::PolyPressure { channel, .. }
            | EventBody::ControlChange { channel, .. }
            | EventBody::ChannelPressure { channel, .. }
            | EventBody::PitchBend { channel, .. }
            | EventBody::ProgramChange { channel, .. } => channel & 0xF,
            EventBody::Midi1 { bytes, len } => {
                let status = bytes[0];
                if len == 0 || !(0x80..0xF0).contains(&status) {
                    // System messages have no channel.
                    return true;
                }
                let release = status & 0xF0 == 0x80
                    || (status & 0xF0 == 0x90 && bytes[2] == 0)
                    || (status & 0xF0 == 0xB0 && bytes[1] >= FIRST_CHANNEL_MODE_CONTROLLER);
                if release {
                    return true;
                }
                status & 0x0F
            }
            // Parameters, SysEx and everything else without a channel.
            _ => return true,
        };
        channel == self.channel
            || (self.channel == 0 && (1..=self.chain.lower_zone_members()).contains(&channel))
    }

    /// Filters the track's `events` for the slot. Returns `false` when the slot hears all of
    /// them (`out` is then unused); otherwise `out` holds the ones it hears, in order.
    ///
    /// A zone announcement counts for the whole block it arrives in, as in the legacy chain
    /// (it reads the block's RPN messages before any slot runs). Real-time safe (`out` has
    /// the capacity of `events`).
    pub(crate) fn apply(&mut self, events: &[Event], out: &mut EventBuffer) -> bool {
        out.clear();
        self.chain.track(events);
        let mut dropped = false;
        for (index, event) in events.iter().enumerate() {
            if self.passes(&event.body) {
                if dropped {
                    let _ = out.push(*event);
                }
            } else if !dropped {
                dropped = true;
                for kept in &events[..index] {
                    let _ = out.push(*kept);
                }
            }
        }
        dropped
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use super::*;

    fn note_on(channel: u8, key: u8) -> Event {
        Event::new(
            0,
            EventBody::NoteOn {
                channel,
                key,
                velocity: 0.8,
                note_id: -1,
                tuning: 0.0,
            },
        )
    }

    fn note_off(channel: u8, key: u8) -> Event {
        Event::new(
            0,
            EventBody::NoteOff {
                channel,
                key,
                velocity: 0.0,
                note_id: -1,
            },
        )
    }

    fn cc(channel: u8, controller: u8, value7: u8) -> Event {
        Event::new(
            0,
            EventBody::ControlChange {
                channel,
                controller,
                value: hyperion_core::event::scale::up7(value7),
            },
        )
    }

    fn filtered(filter: &mut MidiChannelFilter, events: &[Event]) -> Vec<Event> {
        let mut out = EventBuffer::with_capacity(events.len());
        if filter.apply(events, &mut out) {
            out.as_slice().to_vec()
        } else {
            events.to_vec()
        }
    }

    #[test]
    fn zero_and_out_of_range_channels_are_no_filter() {
        assert!(MidiChannelFilter::new(0).is_none());
        assert!(MidiChannelFilter::new(17).is_none());
        assert!(MidiChannelFilter::new(1).is_some());
        assert!(MidiChannelFilter::new(16).is_some());
    }

    #[test]
    fn only_the_slot_channel_passes_and_nothing_is_rewritten() {
        // Slot channel 3 is channel 2, 0-based.
        let mut filter = MidiChannelFilter::new(3).unwrap();
        let events = [
            note_on(0, 60),
            note_on(2, 61),
            cc(1, 7, 100),
            cc(2, 7, 90),
            Event::new(
                0,
                EventBody::PitchBend {
                    channel: 5,
                    value: 0,
                },
            ),
        ];
        assert_eq!(
            filtered(&mut filter, &events),
            vec![note_on(2, 61), cc(2, 7, 90)]
        );
        // A block the slot hears whole is not copied.
        let mut out = EventBuffer::with_capacity(4);
        assert!(!filter.apply(&[note_on(2, 62), cc(2, 1, 5)], &mut out));
    }

    #[test]
    fn releases_and_events_without_a_channel_pass_on_every_channel() {
        let mut filter = MidiChannelFilter::new(3).unwrap();
        let param = Event::new(
            0,
            EventBody::Param {
                id: hyperion_core::ParamId(7),
                value: 0.5,
            },
        );
        let raw_off = Event::new(
            0,
            EventBody::Midi1 {
                bytes: [0x95, 60, 0],
                len: 3,
            },
        );
        let raw_on = Event::new(
            0,
            EventBody::Midi1 {
                bytes: [0x95, 60, 100],
                len: 3,
            },
        );
        let clock = Event::new(
            0,
            EventBody::Midi1 {
                bytes: [0xF8, 0, 0],
                len: 1,
            },
        );
        let events = [
            note_on(7, 60),
            note_off(7, 60),
            cc(9, 123, 0),
            cc(9, 119, 0),
            param,
            raw_off,
            raw_on,
            clock,
        ];
        assert_eq!(
            filtered(&mut filter, &events),
            vec![note_off(7, 60), cc(9, 123, 0), param, raw_off, clock]
        );
    }

    #[test]
    fn a_slot_on_the_master_channel_hears_the_announced_zone_members() {
        let mut filter = MidiChannelFilter::new(1).unwrap();
        // No zone yet: only channel 1.
        assert_eq!(
            filtered(&mut filter, &[note_on(0, 60), note_on(1, 61)]),
            vec![note_on(0, 60)]
        );
        // RPN 6 on channel 1 with 3 members: the member notes of the same block pass, also
        // the one in front of the message.
        let zone = [cc(0, 101, 0), cc(0, 100, 6), cc(0, 6, 3)];
        let mut events = vec![note_on(2, 59)];
        events.extend(zone);
        events.extend([note_on(3, 62), note_on(4, 63)]);
        let mut expected = vec![note_on(2, 59)];
        expected.extend(zone);
        expected.push(note_on(3, 62));
        assert_eq!(filtered(&mut filter, &events), expected);

        // A slot on another channel never widens, and a new plan keeps what was announced.
        let mut other = MidiChannelFilter::new(2).unwrap();
        assert_eq!(filtered(&mut other, &events), Vec::<Event>::new());
        let mut next = MidiChannelFilter::new(1).unwrap();
        next.adopt(&filter);
        assert_eq!(
            filtered(&mut next, &[note_on(2, 64), note_on(5, 65)]),
            vec![note_on(2, 64)]
        );
    }
}
