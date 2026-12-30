//! The notes a track's chain holds, for "All notes off": explicit
//! note-offs reach instruments that ignore CC 123.

use hyperion_core::{Event, EventBody, EventBuffer};
use hyperion_midi::cc;

/// The controllers "All notes off" sends on every channel: sustain off, all sound off, all
/// notes off.
const PANIC_CONTROLLERS: [u8; 3] = [cc::SUSTAIN, cc::ALL_SOUND_OFF, cc::ALL_NOTES_OFF];

/// Room "All notes off" keeps for its controllers: 16 channels times
/// [`PANIC_CONTROLLERS`].
pub(crate) const PANIC_CONTROLLER_EVENTS: usize = 16 * PANIC_CONTROLLERS.len();

/// One bit per channel and key: fixed size, no allocation, `Copy`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct HeldNotes([u128; 16]);

impl HeldNotes {
    /// Follows what the chain hears: a note-on holds its key, a note-off (or a note-on at
    /// velocity 0, or a choke) lets it go, and CC 120 or 123 lets the channel go.
    pub(crate) fn hear(&mut self, events: &[Event]) {
        for event in events {
            match event.body {
                EventBody::NoteOn {
                    channel,
                    key,
                    velocity,
                    ..
                } => {
                    if let Some(bits) = self.0.get_mut(usize::from(channel)) {
                        let bit = 1u128 << (key & 0x7f);
                        if velocity > 0.0 {
                            *bits |= bit;
                        } else {
                            *bits &= !bit;
                        }
                    }
                }
                EventBody::NoteOff { channel, key, .. }
                | EventBody::NoteChoke { channel, key, .. } => {
                    if let Some(bits) = self.0.get_mut(usize::from(channel)) {
                        *bits &= !(1u128 << (key & 0x7f));
                    }
                }
                EventBody::ControlChange {
                    channel,
                    controller,
                    ..
                } if controller == cc::ALL_SOUND_OFF || controller == cc::ALL_NOTES_OFF => {
                    if let Some(bits) = self.0.get_mut(usize::from(channel)) {
                        *bits = 0;
                    }
                }
                _ => {}
            }
        }
    }

    /// Calls `off(channel, key)` for every held note, channel by channel, low keys first,
    /// and forgets them.
    pub(crate) fn release(&mut self, mut off: impl FnMut(u8, u8)) {
        for (channel, bits) in (0u8..).zip(self.0.iter_mut()) {
            let mut left = core::mem::take(bits);
            while left != 0 {
                // A u128 has 128 bits: the key is below 128.
                let key = u8::try_from(left.trailing_zeros()).unwrap_or(127);
                left &= left - 1;
                off(channel, key);
            }
        }
    }

    /// Writes "All notes off" into `out` at frame 0: a note-off
    /// for every held note, then [`PANIC_CONTROLLERS`] on every channel, and forgets the notes.
    ///
    /// `out` is a track event buffer ([`TRACK_EVENT_CAPACITY`](super::TRACK_EVENT_CAPACITY),
    /// 2048 events; up to 2048 notes can be held). The controllers always fit: note-offs stop
    /// [`PANIC_CONTROLLER_EVENTS`] short of the capacity, and the notes left out are ended by
    /// all sound off and all notes off. Real-time safe.
    pub(crate) fn all_notes_off(&mut self, out: &mut EventBuffer) {
        let room = out.capacity().saturating_sub(PANIC_CONTROLLER_EVENTS);
        self.release(|channel, key| {
            if out.len() < room {
                let _ = out.push(Event::new(
                    0,
                    EventBody::NoteOff {
                        channel,
                        key,
                        velocity: 0.0,
                        note_id: -1,
                    },
                ));
            }
        });
        for channel in 0..16u8 {
            for controller in PANIC_CONTROLLERS {
                let _ = out.push(Event::new(
                    0,
                    EventBody::ControlChange {
                        channel,
                        controller,
                        value: 0,
                    },
                ));
            }
        }
    }

    /// Held notes.
    #[cfg(test)]
    pub(crate) fn count(&self) -> u32 {
        self.0.iter().map(|b| b.count_ones()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(channel: u8, key: u8, velocity: f32) -> Event {
        Event::new(
            0,
            EventBody::NoteOn {
                channel,
                key,
                velocity,
                note_id: -1,
                tuning: 0.0,
            },
        )
    }

    fn off(channel: u8, key: u8) -> Event {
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

    fn control(channel: u8, controller: u8) -> Event {
        Event::new(
            0,
            EventBody::ControlChange {
                channel,
                controller,
                value: 0,
            },
        )
    }

    #[test]
    fn notes_are_held_until_released_and_released_once() {
        let mut held = HeldNotes::default();
        held.hear(&[
            on(0, 60, 0.8),
            on(0, 127, 0.5),
            on(15, 0, 1.0),
            on(3, 64, 0.7),
        ]);
        held.hear(&[off(3, 64), on(2, 10, 0.0)]);
        assert_eq!(held.count(), 3);
        let mut released = Vec::new();
        held.release(|channel, key| released.push((channel, key)));
        assert_eq!(released, [(0, 60), (0, 127), (15, 0)]);
        assert_eq!(held, HeldNotes::default());
        held.release(|_, _| panic!("nothing is held"));
    }

    /// Every key of every channel held, in a track-sized buffer: note-offs fill it up to
    /// the controllers' room, and all 48 controllers are in, last.
    #[test]
    fn all_notes_off_keeps_room_for_the_controllers_when_every_note_is_held() {
        let mut held = HeldNotes::default();
        let all: Vec<Event> = (0..16u8)
            .flat_map(|channel| (0..128u8).map(move |key| on(channel, key, 1.0)))
            .collect();
        held.hear(&all);
        assert_eq!(held.count(), 2048);
        let mut out = EventBuffer::with_capacity(super::super::TRACK_EVENT_CAPACITY);
        held.all_notes_off(&mut out);
        let events = out.as_slice();
        assert_eq!(events.len(), super::super::TRACK_EVENT_CAPACITY);
        let offs = events
            .iter()
            .filter(|e| matches!(e.body, EventBody::NoteOff { .. }))
            .count();
        assert_eq!(
            offs,
            super::super::TRACK_EVENT_CAPACITY - PANIC_CONTROLLER_EVENTS
        );
        let controllers: Vec<(u8, u8)> = events[offs..]
            .iter()
            .filter_map(|e| match e.body {
                EventBody::ControlChange {
                    channel,
                    controller,
                    ..
                } => Some((channel, controller)),
                _ => None,
            })
            .collect();
        let expected: Vec<(u8, u8)> = (0..16u8)
            .flat_map(|channel| [64u8, 120, 123].map(|controller| (channel, controller)))
            .collect();
        assert_eq!(controllers, expected);
        assert_eq!(held, HeldNotes::default());

        // A small buffer: the controllers still go in whole.
        held.hear(&all);
        let mut small = EventBuffer::with_capacity(PANIC_CONTROLLER_EVENTS + 1);
        held.all_notes_off(&mut small);
        assert_eq!(small.len(), PANIC_CONTROLLER_EVENTS + 1);
        assert!(matches!(
            small.as_slice()[0].body,
            EventBody::NoteOff { .. }
        ));
    }

    #[test]
    fn all_notes_off_and_all_sound_off_let_their_channel_go() {
        let mut held = HeldNotes::default();
        held.hear(&[on(0, 60, 1.0), on(1, 61, 1.0), on(2, 62, 1.0)]);
        held.hear(&[
            control(0, cc::ALL_NOTES_OFF),
            control(1, cc::ALL_SOUND_OFF),
            control(2, 64),
        ]);
        let mut released = Vec::new();
        held.release(|channel, key| released.push((channel, key)));
        assert_eq!(released, [(2, 62)]);
    }
}
