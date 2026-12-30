//! Native per-note tuning for a plug-in that takes it (VST3 `kTuningTypeID` note expression,
//! CLAP `CLAP_NOTE_EXPRESSION_TUNING`): the member-channel pitch bends of an MPE stream become
//! tuning expressions on the notes held on that channel, instead of channel bends.
//!
//! Both formats address a note expression to one note by its id (VST3 needs it; CLAP also
//! matches port/channel/key), so member-channel notes without an id get one here, and their
//! note-off carries the same id.

use hyperion_core::event::{Event, EventBody, NoteExpression, NoteId, scale};

use super::chain::ChainMpeState;

/// Notes tracked per channel (an MPE member channel normally holds one).
const HELD_PER_CHANNEL: usize = 8;

/// First id given to a note that came without one (well above the ids the clip player uses).
const SYNTHETIC_ID_BASE: NoteId = 0x4000_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Held {
    key: u8,
    id: NoteId,
}

/// Per-slot state of the native tuning path (audio thread; one per instrument slot). Fixed
/// size; [`NoteTuner::tune`] allocates nothing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NoteTuner {
    /// Notes held per channel, oldest first (`None`: free).
    held: [[Option<Held>; HELD_PER_CHANNEL]; 16],
    /// Each member channel's latest bend, in semitones.
    tuning: [f64; 16],
    next_id: NoteId,
}

impl Default for NoteTuner {
    fn default() -> Self {
        Self::new()
    }
}

impl NoteTuner {
    /// Nothing held, every channel at its centre.
    pub const fn new() -> Self {
        Self {
            held: [[None; HELD_PER_CHANNEL]; 16],
            tuning: [0.0; 16],
            next_id: SYNTHETIC_ID_BASE,
        }
    }

    /// The tuning (semitones) a note starting on `channel` now gets.
    pub fn tuning(&self, channel: u8) -> f64 {
        self.tuning[usize::from(channel & 0xF)]
    }

    /// Rewrites one block's events, emitting the result in order. On member channels (1..=15)
    /// that carry MPE ([`ChainMpeState::is_mpe_channel`]):
    /// * a pitch bend is read in the range the stream declared for the channel and goes out as
    ///   a [`NoteExpression::Tuning`] (semitones) for each note held there; the bend itself is
    ///   dropped;
    /// * a note-on without an id (`note_id < 0`) gets one; when the channel is bent, its tuning
    ///   follows the note at the same frame;
    /// * a note-off takes the id of the note it ends.
    ///
    /// Channel 0 (the zone's master channel: its bend moves every note), other channels,
    /// everything else, and the events for which `is_live(index)` is true pass unchanged.
    /// CC 120 / 123 forget the notes held on their channel. Real-time safe.
    pub fn tune(
        &mut self,
        state: &ChainMpeState,
        events: &[Event],
        is_live: impl Fn(usize) -> bool,
        out: &mut impl FnMut(Event),
    ) {
        for (index, event) in events.iter().enumerate() {
            if is_live(index) {
                out(*event);
                continue;
            }
            match event.body {
                EventBody::NoteOn {
                    channel,
                    key,
                    velocity,
                    note_id,
                    tuning,
                } if Self::member(state, channel) => {
                    let channel = channel & 0xF;
                    let id = if note_id >= 0 {
                        note_id
                    } else {
                        self.fresh_id()
                    };
                    self.hold(channel, key, id);
                    out(Event {
                        body: EventBody::NoteOn {
                            channel,
                            key,
                            velocity,
                            note_id: id,
                            tuning,
                        },
                        ..*event
                    });
                    let semitones = self.tuning(channel);
                    if semitones != 0.0 {
                        out(Event {
                            body: tuning_of(channel, key, id, semitones),
                            ..*event
                        });
                    }
                }
                EventBody::NoteOff {
                    channel,
                    key,
                    velocity,
                    note_id,
                } if Self::member(state, channel) => {
                    let channel = channel & 0xF;
                    let id = self.release(channel, key, note_id).unwrap_or(note_id);
                    out(Event {
                        body: EventBody::NoteOff {
                            channel,
                            key,
                            velocity,
                            note_id: id,
                        },
                        ..*event
                    });
                }
                EventBody::PitchBend { channel, value } if Self::member(state, channel) => {
                    let channel = channel & 0xF;
                    let from = state.declared_bend_range(channel);
                    let semitones = (f64::from(scale::down14(value)) - 8192.0) / 8191.0 * from;
                    self.tuning[usize::from(channel)] = semitones;
                    for held in self.held[usize::from(channel)].iter().flatten() {
                        out(Event {
                            body: tuning_of(channel, held.key, held.id, semitones),
                            ..*event
                        });
                    }
                }
                EventBody::ControlChange {
                    channel,
                    controller: crate::cc::ALL_SOUND_OFF | crate::cc::ALL_NOTES_OFF,
                    ..
                } => {
                    self.held[usize::from(channel & 0xF)] = [None; HELD_PER_CHANNEL];
                    out(*event);
                }
                _ => out(*event),
            }
        }
    }

    fn member(state: &ChainMpeState, channel: u8) -> bool {
        channel & 0xF >= 1 && state.is_mpe_channel(channel)
    }

    fn fresh_id(&mut self) -> NoteId {
        let id = self.next_id;
        self.next_id = if id == NoteId::MAX {
            SYNTHETIC_ID_BASE
        } else {
            id + 1
        };
        id
    }

    /// Records a held note; a full channel forgets its oldest note.
    fn hold(&mut self, channel: u8, key: u8, id: NoteId) {
        let slots = &mut self.held[usize::from(channel)];
        let note = Some(Held { key, id });
        if let Some(free) = slots.iter_mut().find(|s| s.is_none()) {
            *free = note;
        } else {
            slots.rotate_left(1);
            slots[HELD_PER_CHANNEL - 1] = note;
        }
    }

    /// Forgets the held note `key` (with `note_id` when it has one; else the oldest on the
    /// key) and returns its id.
    fn release(&mut self, channel: u8, key: u8, note_id: NoteId) -> Option<NoteId> {
        let slots = &mut self.held[usize::from(channel)];
        let at = slots
            .iter()
            .position(|s| s.is_some_and(|h| h.key == key && (note_id < 0 || h.id == note_id)))?;
        let id = slots[at].map(|h| h.id);
        slots[at..].rotate_left(1);
        slots[HELD_PER_CHANNEL - 1] = None;
        id
    }
}

fn tuning_of(channel: u8, key: u8, note_id: NoteId, semitones: f64) -> EventBody {
    EventBody::NoteExpression {
        channel,
        key,
        note_id,
        kind: NoteExpression::Tuning,
        value: semitones,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpe::{MpeZone, ZoneKind, zone_setup_messages};

    fn zone(members: u8) -> ChainMpeState {
        let events: Vec<Event> = zone_setup_messages(MpeZone {
            kind: ZoneKind::Lower,
            members,
        })
        .iter()
        .map(|[_, c, v]| {
            Event::new(
                0,
                EventBody::ControlChange {
                    channel: 0,
                    controller: *c,
                    value: scale::up7(*v),
                },
            )
        })
        .collect();
        let mut state = ChainMpeState::new();
        state.track(&events);
        state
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

    fn on(frame: u32, channel: u8, key: u8, note_id: NoteId) -> Event {
        Event::new(
            frame,
            EventBody::NoteOn {
                channel,
                key,
                velocity: 0.8,
                note_id,
                tuning: 0.0,
            },
        )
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

    fn run(tuner: &mut NoteTuner, state: &ChainMpeState, events: &[Event]) -> Vec<Event> {
        let mut out = Vec::new();
        tuner.tune(state, events, |_| false, &mut |e| out.push(e));
        out
    }

    /// The semitones a 14-bit bend means on a 48-semitone member channel.
    fn semis(v14: u16) -> f64 {
        (f64::from(v14) - 8192.0) / 8191.0 * 48.0
    }

    #[test]
    fn member_bends_become_tuning_on_the_held_note() {
        let state = zone(15);
        let mut tuner = NoteTuner::new();
        let out = run(
            &mut tuner,
            &state,
            &[on(0, 2, 60, -1), bend(8, 2, 9000), off(20, 2, 60)],
        );
        assert_eq!(out.len(), 3, "the bend is replaced, not added: {out:?}");
        let EventBody::NoteOn { note_id, .. } = out[0].body else {
            panic!("{out:?}");
        };
        assert!(note_id >= SYNTHETIC_ID_BASE, "an id was given");
        assert_eq!(out[1].frame, 8);
        match out[1].body {
            EventBody::NoteExpression {
                channel: 2,
                key: 60,
                note_id: id,
                kind: NoteExpression::Tuning,
                value,
            } => {
                assert_eq!(id, note_id);
                assert!((value - semis(9000)).abs() < 1e-9, "{value}");
            }
            other => panic!("{other:?}"),
        }
        assert!(
            matches!(out[2].body, EventBody::NoteOff { note_id: id, .. } if id == note_id),
            "the note-off ends the same note"
        );
        assert!(
            !out.iter()
                .any(|e| matches!(e.body, EventBody::PitchBend { .. }))
        );
    }

    #[test]
    fn a_bend_before_the_note_tunes_it_at_its_start() {
        let state = zone(15);
        let mut tuner = NoteTuner::new();
        let out = run(&mut tuner, &state, &[bend(0, 3, 4000), on(0, 3, 64, 77)]);
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(matches!(out[0].body, EventBody::NoteOn { note_id: 77, .. }));
        assert!(matches!(
            out[1].body,
            EventBody::NoteExpression { note_id: 77, key: 64, kind: NoteExpression::Tuning, value, .. }
                if (value - semis(4000)).abs() < 1e-9
        ));
        // Back at the centre: a new note starts untuned.
        let out = run(&mut tuner, &state, &[bend(0, 3, 8192), on(1, 3, 65, -1)]);
        assert_eq!(
            out.len(),
            2,
            "one expression for the held note, then the note"
        );
        assert!(matches!(out[1].body, EventBody::NoteOn { key: 65, .. }));
    }

    #[test]
    fn master_channel_plain_midi_and_live_input_pass_unchanged() {
        let state = zone(15);
        let mut tuner = NoteTuner::new();
        let events = [on(0, 0, 60, -1), bend(1, 0, 9000), bend(2, 4, 9000)];
        let mut out = Vec::new();
        tuner.tune(&state, &events, |i| i == 2, &mut |e| out.push(e));
        assert_eq!(out, events, "master channel and live wheel");

        // Without a zone, channel 5 is ordinary multi-channel MIDI.
        let plain = ChainMpeState::new();
        let events = [on(0, 5, 60, -1), bend(1, 5, 9000)];
        assert_eq!(run(&mut NoteTuner::new(), &plain, &events), events);
    }

    #[test]
    fn all_notes_off_forgets_the_channel() {
        let state = zone(15);
        let mut tuner = NoteTuner::new();
        run(&mut tuner, &state, &[on(0, 2, 60, -1)]);
        let all_off = Event::new(
            1,
            EventBody::ControlChange {
                channel: 2,
                controller: crate::cc::ALL_NOTES_OFF,
                value: 0,
            },
        );
        let out = run(&mut tuner, &state, &[all_off, bend(2, 2, 9000)]);
        assert_eq!(out, [all_off], "nothing held to tune");
    }

    #[test]
    fn a_full_channel_forgets_its_oldest_note() {
        let state = zone(15);
        let mut tuner = NoteTuner::new();
        let notes: Vec<Event> = (0..=HELD_PER_CHANNEL as u8)
            .map(|k| on(0, 1, 40 + k, i32::from(k)))
            .collect();
        run(&mut tuner, &state, &notes);
        let out = run(&mut tuner, &state, &[bend(1, 1, 9000)]);
        assert_eq!(out.len(), HELD_PER_CHANNEL);
        assert!(
            !out.iter()
                .any(|e| matches!(e.body, EventBody::NoteExpression { note_id: 0, .. }))
        );
    }
}
