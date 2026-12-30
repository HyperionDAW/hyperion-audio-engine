//! Expression-map articulations of MIDI clip notes.
//!
//! A sample library picks its playing technique from a key switch, a controller or a program
//! change sent ahead of the note. The project resolves which articulation each note uses (score
//! marks, a technique picked by name, else the map's "natural" entry); the engine plays it:
//!
//! * **Before the onset**, at the note's frame, the articulation's actions in their saved order:
//!   a key switch is a note-on (velocity clamped to 1..=127) immediately followed by its
//!   note-off, a controller is a control change, a program is a program change. A chased note
//!   (start, locate, loop wrap) gets its actions again at the chase frame.
//! * **On the note:** the articulation's channel (when it has one) replaces the note's channel
//!   for the note and its actions, and its velocity factor multiplies the clip gain and fade
//!   scale.
//!
//! An articulation's transpose and length factor change the note before legato voices are
//! linked (as in 1.x), so the project side applies
//! them to the note it describes; the engine plays the key and length it is given.

use hyperion_core::event::scale;
use hyperion_core::{Event, EventBody};

/// One MIDI message an articulation sends before its note.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArticulationAction {
    /// Key switch: a note-on of `key` with `velocity` (clamped to 1..=127) and its note-off.
    KeySwitch {
        /// Key 0..=127.
        key: u8,
        /// Velocity 0..=127; 0 plays as 1 so the note-on is not read as a note-off.
        velocity: u8,
    },
    /// Control change.
    Controller {
        /// Controller number 0..=127.
        number: u8,
        /// Value 0..=127.
        value: u8,
    },
    /// Program change.
    Program {
        /// Program 0..=127.
        program: u8,
    },
}

impl ArticulationAction {
    /// Number of events this action becomes.
    #[must_use]
    pub const fn event_count(self) -> usize {
        match self {
            Self::KeySwitch { .. } => 2,
            Self::Controller { .. } | Self::Program { .. } => 1,
        }
    }

    /// Calls `push` with the events of this action at `frame` on `channel` (0..=15), in order.
    pub(super) fn emit(self, frame: u32, channel: u8, push: &mut impl FnMut(Event)) {
        let channel = channel & 0x0f;
        match self {
            Self::KeySwitch { key, velocity } => {
                let key = key & 0x7f;
                push(Event::new(
                    frame,
                    EventBody::NoteOn {
                        channel,
                        key,
                        velocity: f32::from(velocity.clamp(1, 127)) / 127.0,
                        note_id: -1,
                        tuning: 0.0,
                    },
                ));
                push(Event::new(
                    frame,
                    EventBody::NoteOff {
                        channel,
                        key,
                        velocity: 0.0,
                        note_id: -1,
                    },
                ));
            }
            Self::Controller { number, value } => push(Event::new(
                frame,
                EventBody::ControlChange {
                    channel,
                    controller: number & 0x7f,
                    value: scale::up7(value & 0x7f),
                },
            )),
            Self::Program { program } => push(Event::new(
                frame,
                EventBody::ProgramChange {
                    channel,
                    program: program & 0x7f,
                    bank: None,
                },
            )),
        }
    }
}

/// One articulation of a track's expression map, as a MIDI clip carries it
/// ([`MidiClipDesc::articulations`](super::MidiClipDesc::articulations)).
#[derive(Debug, Clone, PartialEq)]
pub struct ArticulationDesc {
    /// Channel 1..=16 for the note and its actions; `None` (or any other value) keeps the
    /// note's own channel.
    pub channel: Option<u8>,
    /// Factor on the onset velocity, applied with the clip gain and fades (non-finite = 1,
    /// negative = 0).
    pub velocity_factor: f32,
    /// What is sent before the note, in order.
    pub actions: Vec<ArticulationAction>,
}

impl Default for ArticulationDesc {
    /// Sends nothing and leaves the note as it is.
    fn default() -> Self {
        Self {
            channel: None,
            velocity_factor: 1.0,
            actions: Vec::new(),
        }
    }
}

impl ArticulationDesc {
    /// The project channel (1..=16) a note saved on `channel` plays on.
    #[must_use]
    pub fn channel_for(&self, channel: u8) -> u8 {
        self.channel
            .filter(|c| (1..=16).contains(c))
            .unwrap_or(channel)
    }

    /// The factor on the onset velocity.
    #[must_use]
    pub fn velocity_scale(&self) -> f32 {
        if self.velocity_factor.is_finite() {
            self.velocity_factor.max(0.0)
        } else {
            1.0
        }
    }
}
