//! Plays an instrument's notes in a scale: the last step before the instrument, behind its MPE
//! adaptation and its host transpose, so a transpose moves by scale steps and every bend adds to
//! the scale.
//!
//! The scale reaches the instrument in one of two ways:
//!
//! * [`Delivery::NoteStart`]: as the tuning of the note-on (stock instruments, and hosts whose
//!   format carries it there);
//! * [`Delivery::Expression`]: as a tuning note expression right behind the note-on, for a
//!   plug-in that takes them (VST3 `kTuningTypeID`, CLAP `CLAP_NOTE_EXPRESSION_TUNING`). Both
//!   address one note by its id, so a note without an id gets one here.
//!
//! A tuning expression is absolute, so one that comes in (a bend) has the note's scale tuning
//! added in both ways. A held note keeps the tuning it started with when the scale changes.

use hyperion_core::event::{Event, EventBody, NoteExpression, NoteId};

use crate::scale::TuningTable;

/// How the scale is handed to the instrument (see the module text).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Delivery {
    /// The tuning of the note-on.
    #[default]
    NoteStart,
    /// A tuning note expression behind the note-on.
    Expression,
}

/// Notes followed at a time; more than any instrument plays. One past it still starts in tune.
const HELD: usize = 256;

/// First id given to a note that came without one: away from the ids of the clip player and
/// of [`NoteTuner`](crate::mpe::NoteTuner).
const SYNTHETIC_ID_BASE: NoteId = 0x5000_0000;
const SYNTHETIC_ID_LAST: NoteId = 0x5FFF_FFFF;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Held {
    channel: u8,
    key: u8,
    id: NoteId,
    cents: f32,
    /// The scale has no pitch for the key: the note was not played.
    silent: bool,
}

const NOTHING: Held = Held {
    channel: 0,
    key: 0,
    id: -1,
    cents: 0.0,
    silent: false,
};

/// Per-instrument state of the scale step (audio thread). Fixed size; [`Retuner::retune`]
/// allocates nothing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Retuner {
    /// The held notes, oldest first, in the first `len` places.
    held: [Held; HELD],
    len: usize,
    next_id: NoteId,
}

impl Default for Retuner {
    fn default() -> Self {
        Self::new()
    }
}

impl Retuner {
    /// Nothing held.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            held: [NOTHING; HELD],
            len: 0,
            next_id: SYNTHETIC_ID_BASE,
        }
    }

    /// Forgets the held notes (the instrument was reset).
    pub fn reset(&mut self) {
        self.len = 0;
    }

    /// Rewrites one block's events for an instrument that plays in `table`, in order. At most
    /// two events come out for one that goes in. Real-time safe.
    pub fn retune(
        &mut self,
        table: &TuningTable,
        delivery: Delivery,
        events: &[Event],
        out: &mut impl FnMut(Event),
    ) {
        for event in events {
            let mut body = event.body;
            match &mut body {
                EventBody::NoteOn {
                    channel,
                    key,
                    note_id,
                    tuning,
                    ..
                } => {
                    let silent = !table.sounds(*key);
                    let cents = table.cents(*key);
                    if !silent && delivery == Delivery::Expression && *note_id < 0 {
                        *note_id = self.fresh_id();
                    }
                    self.hold(Held {
                        channel: *channel & 0xF,
                        key: *key,
                        id: *note_id,
                        cents,
                        silent,
                    });
                    if silent {
                        continue;
                    }
                    if delivery == Delivery::NoteStart {
                        *tuning += cents;
                    } else {
                        let start = EventBody::NoteExpression {
                            channel: *channel,
                            key: *key,
                            note_id: *note_id,
                            kind: NoteExpression::Tuning,
                            value: f64::from(cents) / 100.0,
                        };
                        out(Event { body, ..*event });
                        if cents != 0.0 {
                            out(Event {
                                body: start,
                                ..*event
                            });
                        }
                        continue;
                    }
                }
                EventBody::NoteOff {
                    channel,
                    key,
                    note_id,
                    ..
                }
                | EventBody::NoteChoke {
                    channel,
                    key,
                    note_id,
                } => {
                    if let Some(at) = self.find(*channel, *key, *note_id) {
                        let note = self.release(at);
                        if note.silent {
                            continue;
                        }
                        if *note_id < 0 {
                            *note_id = note.id;
                        }
                    }
                }
                EventBody::NoteExpression {
                    channel,
                    key,
                    note_id,
                    kind,
                    value,
                } => {
                    if let Some(note) = self.find(*channel, *key, *note_id).map(|at| self.held[at])
                    {
                        if note.silent {
                            continue;
                        }
                        if *note_id < 0 {
                            *note_id = note.id;
                        }
                        if *kind == NoteExpression::Tuning {
                            *value += f64::from(note.cents) / 100.0;
                        }
                    }
                }
                EventBody::PolyPressure { channel, key, .. } => {
                    if self
                        .find(*channel, *key, -1)
                        .is_some_and(|at| self.held[at].silent)
                    {
                        continue;
                    }
                }
                EventBody::ControlChange {
                    channel,
                    controller: crate::cc::ALL_SOUND_OFF | crate::cc::ALL_NOTES_OFF,
                    ..
                } => self.forget_channel(*channel & 0xF),
                _ => {}
            }
            out(Event { body, ..*event });
        }
    }

    fn fresh_id(&mut self) -> NoteId {
        let id = self.next_id;
        self.next_id = if id >= SYNTHETIC_ID_LAST {
            SYNTHETIC_ID_BASE
        } else {
            id + 1
        };
        id
    }

    /// Records a held note; a full table forgets its oldest one.
    fn hold(&mut self, note: Held) {
        if self.len == HELD {
            self.release(0);
        }
        self.held[self.len] = note;
        self.len += 1;
    }

    /// The note `id`, else (an id below 0, or one that is not held) the oldest on the key.
    fn find(&self, channel: u8, key: u8, id: NoteId) -> Option<usize> {
        let held = &self.held[..self.len];
        if id >= 0
            && let Some(at) = held.iter().position(|h| h.id == id)
        {
            return Some(at);
        }
        held.iter()
            .position(|h| h.channel == channel & 0xF && h.key == key && (id < 0 || h.id < 0))
    }

    fn release(&mut self, at: usize) -> Held {
        let note = self.held[at];
        self.held.copy_within(at + 1..self.len, at);
        self.len -= 1;
        note
    }

    fn forget_channel(&mut self, channel: u8) {
        let mut kept = 0;
        for at in 0..self.len {
            if self.held[at].channel != channel {
                self.held[kept] = self.held[at];
                kept += 1;
            }
        }
        self.len = kept;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::float_cmp)]

    use super::*;

    /// 19 equal steps to the octave: key 61 is 63.16 cents above key 60.
    fn nineteen() -> TuningTable {
        let mut scl = String::from("19 equal\n19\n");
        for step in 1..=19 {
            scl.push_str(&format!("{:.6}\n", f64::from(step) * 1200.0 / 19.0));
        }
        TuningTable::from_texts(&scl, None).unwrap()
    }

    /// Only every second key of an octave has a pitch.
    fn with_gaps() -> TuningTable {
        TuningTable::from_texts(
            "two\n2\n600.\n2/1\n",
            Some("4\n0\n127\n60\n60\n261.625565\n2\n0\nx\n1\nx\n"),
        )
        .unwrap()
    }

    fn on(key: u8, note_id: NoteId) -> Event {
        Event::new(
            3,
            EventBody::NoteOn {
                channel: 0,
                key,
                velocity: 0.8,
                note_id,
                tuning: 0.0,
            },
        )
    }

    fn off(key: u8, note_id: NoteId) -> Event {
        Event::new(
            9,
            EventBody::NoteOff {
                channel: 0,
                key,
                velocity: 0.0,
                note_id,
            },
        )
    }

    fn bend(key: u8, note_id: NoteId, value: f64) -> Event {
        Event::new(
            5,
            EventBody::NoteExpression {
                channel: 0,
                key,
                note_id,
                kind: NoteExpression::Tuning,
                value,
            },
        )
    }

    fn run(r: &mut Retuner, t: &TuningTable, d: Delivery, events: &[Event]) -> Vec<Event> {
        let mut out = Vec::new();
        r.retune(t, d, events, &mut |e| out.push(e));
        out
    }

    fn tuned(event: &Event) -> f64 {
        match event.body {
            EventBody::NoteExpression { value, .. } => value * 100.0,
            EventBody::NoteOn { tuning, .. } => f64::from(tuning),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_stock_instrument_gets_the_scale_with_the_note() {
        let table = nineteen();
        let events = [on(60, -1), on(61, -1), off(61, -1)];
        let out = run(&mut Retuner::new(), &table, Delivery::NoteStart, &events);
        assert_eq!(out.len(), 3);
        assert_eq!(tuned(&out[1]), f64::from(table.cents(61)));
        assert_eq!(out[2], off(61, -1), "nothing else about the note changes");
    }

    #[test]
    fn a_plug_in_gets_one_expression_addressed_to_its_note() {
        let table = nineteen();
        let mut r = Retuner::new();
        let out = run(
            &mut r,
            &table,
            Delivery::Expression,
            &[on(64, -1), bend(64, -1, 2.0), off(64, -1)],
        );
        assert_eq!(out.len(), 4, "{out:?}");
        let id = |e: &Event| match e.body {
            EventBody::NoteOn { note_id, .. }
            | EventBody::NoteOff { note_id, .. }
            | EventBody::NoteExpression { note_id, .. } => note_id,
            other => panic!("{other:?}"),
        };
        assert!(id(&out[0]) >= SYNTHETIC_ID_BASE);
        assert!(out.iter().all(|e| id(e) == id(&out[0])));
        assert_eq!(tuned(&out[0]), 0.0, "not twice");
        let scale = f64::from(table.cents(64));
        assert!((tuned(&out[1]) - scale).abs() < 1e-6);
        assert!(
            (tuned(&out[2]) - (scale + 200.0)).abs() < 1e-6,
            "the bend adds to the scale"
        );
        assert_eq!(r.len, 0);
    }

    #[test]
    fn a_key_without_a_pitch_is_silent_from_start_to_end() {
        let table = with_gaps();
        assert!(table.sounds(60) && !table.sounds(61));
        let events = [
            on(61, 7),
            bend(61, 7, 1.0),
            on(60, 8),
            off(61, 7),
            off(60, 8),
        ];
        for delivery in [Delivery::NoteStart, Delivery::Expression] {
            let mut r = Retuner::new();
            let out = run(&mut r, &table, delivery, &events);
            assert!(
                out.iter().all(|e| !matches!(
                    e.body,
                    EventBody::NoteOn { key: 61, .. }
                        | EventBody::NoteOff { key: 61, .. }
                        | EventBody::NoteExpression { key: 61, .. }
                )),
                "{out:?}"
            );
            assert_eq!(out.last(), Some(&off(60, 8)));
            assert_eq!(r.len, 0);
        }
    }

    #[test]
    fn a_held_note_keeps_its_tuning_when_the_scale_changes() {
        let (first, second) = (nineteen(), with_gaps());
        let mut r = Retuner::new();
        run(&mut r, &first, Delivery::Expression, &[on(61, 5)]);
        let out = run(
            &mut r,
            &second,
            Delivery::Expression,
            &[bend(61, 5, 1.0), off(61, 5)],
        );
        assert_eq!(out.len(), 2, "its end is not lost");
        assert!((tuned(&out[0]) - (f64::from(first.cents(61)) + 100.0)).abs() < 1e-6);
    }

    #[test]
    fn more_notes_than_it_follows_all_start_in_tune() {
        let table = nineteen();
        let mut r = Retuner::new();
        for n in 0..600u32 {
            let key = u8::try_from(n % 128).unwrap();
            let id = i32::try_from(n).unwrap();
            let out = run(&mut r, &table, Delivery::NoteStart, &[on(key, id)]);
            assert_eq!(tuned(&out[0]), f64::from(table.cents(key)));
        }
        assert_eq!(r.len, HELD);
        let all_off = Event::new(
            0,
            EventBody::ControlChange {
                channel: 0,
                controller: crate::cc::ALL_NOTES_OFF,
                value: 0,
            },
        );
        assert_eq!(
            run(&mut r, &table, Delivery::NoteStart, &[all_off]).len(),
            1
        );
        assert_eq!(r.len, 0);
    }
}
