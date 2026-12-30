//! Keyboard note state for on-screen and computer keyboards (which notes are down, with
//! their velocities).
//!
//! [`HeldNotes`] is a 16 x 128 bit matrix plus the velocity of each held key, and a change
//! counter. UI code calls [`HeldNotes::press`]/[`HeldNotes::release`]; each gesture changes the
//! matrix, bumps [`HeldNotes::revision`] and is queued for the audio side, which collects it
//! with [`HeldNotes::take_gestures`]. Incoming MIDI (to show hardware playing on the keys) goes
//! through [`HeldNotes::mirror`], which changes the matrix and the counter but queues nothing.
//! Whoever draws the keys compares the counter with the one it drew last; there is no
//! callback list.
//!
//! Rules: releasing a key that is not held does nothing (a stray note-off must not count as
//! a change), [`HeldNotes::release_all`] lets go of every held key. Octave remapping and the
//! on-screen velocity cap stay in the instrument UI.
//!
//! # Threading
//!
//! `HeldNotes` is a **UI-side** type: it queues gestures in a `Vec`, so none of its methods are
//! real-time safe. Call it from the UI/message thread only. The audio thread never touches it:
//! it receives the gestures as plain events, handed over through the lock-free queue in
//! `hyperion-rt`/`hyperion-engine` after [`HeldNotes::take_gestures`] ran on the UI side.
//! Incoming hardware MIDI that should light the keys is likewise forwarded to the UI thread and
//! applied there with [`HeldNotes::mirror`]; do not call it from a MIDI callback or the audio
//! callback.

use hyperion_core::event::EventBody;

/// A key gesture produced by the keyboard.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum KeyGesture {
    /// Key pressed.
    NoteOn {
        /// Channel 0..=15.
        channel: u8,
        /// Key 0..=127.
        note: u8,
        /// Normalised velocity.
        velocity: f32,
    },
    /// Key released.
    NoteOff {
        /// Channel 0..=15.
        channel: u8,
        /// Key 0..=127.
        note: u8,
        /// Normalised release velocity.
        velocity: f32,
    },
}

impl KeyGesture {
    /// The matching engine event (`note_id` unspecified).
    pub fn to_event_body(self) -> EventBody {
        match self {
            Self::NoteOn {
                channel,
                note,
                velocity,
            } => EventBody::NoteOn {
                channel,
                key: note,
                velocity,
                note_id: -1,
                tuning: 0.0,
            },
            Self::NoteOff {
                channel,
                note,
                velocity,
            } => EventBody::NoteOff {
                channel,
                key: note,
                velocity,
                note_id: -1,
            },
        }
    }
}

/// Most gestures kept for the audio side; later ones are counted in
/// [`HeldNotes::lost_gestures`] and dropped.
const GESTURE_CAPACITY: usize = 1024;

/// Which keys of a 16-channel keyboard are held, with their velocities.
#[derive(Debug, Clone)]
pub struct HeldNotes {
    /// Bit `n` of word `c`: key `n` held on channel `c`.
    held: [u128; 16],
    velocity: Box<[[f32; 128]; 16]>,
    revision: u64,
    gestures: Vec<KeyGesture>,
    lost: u64,
}

impl Default for HeldNotes {
    fn default() -> Self {
        Self::new()
    }
}

impl HeldNotes {
    /// No key held.
    pub fn new() -> Self {
        Self {
            held: [0; 16],
            velocity: Box::new([[0.0; 128]; 16]),
            revision: 0,
            gestures: Vec::with_capacity(GESTURE_CAPACITY),
            lost: 0,
        }
    }

    /// `true` if `note` is held on `channel`.
    pub fn is_held(&self, channel: u8, note: u8) -> bool {
        self.held[usize::from(channel & 0xF)] >> (note & 0x7F) & 1 != 0
    }

    /// `true` if `note` is held on any channel.
    pub fn is_held_anywhere(&self, note: u8) -> bool {
        self.held.iter().any(|d| d >> (note & 0x7F) & 1 != 0)
    }

    /// Bit mask of the keys held on `channel` (bit `n` = note `n`).
    pub fn held_mask(&self, channel: u8) -> u128 {
        self.held[usize::from(channel & 0xF)]
    }

    /// Velocity a key was pressed with (0.0 when not held).
    pub fn velocity(&self, channel: u8, note: u8) -> f32 {
        self.velocity[usize::from(channel & 0xF)][usize::from(note & 0x7F)]
    }

    /// Goes up by one on every change of the held keys (press, re-press, release).
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Gestures dropped because the queue for the audio side was full.
    pub fn lost_gestures(&self) -> u64 {
        self.lost
    }

    /// Sets or clears one key; returns `false` (and changes nothing) for releasing a key that
    /// is not held.
    fn set(&mut self, channel: u8, note: u8, velocity: Option<f32>) -> bool {
        let (c, n) = (usize::from(channel & 0xF), note & 0x7F);
        let bit = 1u128 << n;
        match velocity {
            Some(v) => {
                self.held[c] |= bit;
                self.velocity[c][usize::from(n)] = v;
            }
            None if self.held[c] & bit == 0 => return false,
            None => {
                self.held[c] &= !bit;
                self.velocity[c][usize::from(n)] = 0.0;
            }
        }
        self.revision += 1;
        true
    }

    fn send(&mut self, gesture: KeyGesture) {
        if self.gestures.len() < GESTURE_CAPACITY {
            self.gestures.push(gesture);
        } else {
            self.lost += 1;
        }
    }

    /// A key pressed in the UI: holds it and queues the gesture.
    pub fn press(&mut self, channel: u8, note: u8, velocity: f32) {
        let velocity = velocity.clamp(0.0, 1.0);
        self.set(channel, note, Some(velocity));
        self.send(KeyGesture::NoteOn {
            channel: channel & 0xF,
            note: note & 0x7F,
            velocity,
        });
    }

    /// A key let go in the UI. Nothing happens when the key is not held.
    pub fn release(&mut self, channel: u8, note: u8, velocity: f32) {
        let velocity = velocity.clamp(0.0, 1.0);
        if self.set(channel, note, None) {
            self.send(KeyGesture::NoteOff {
                channel: channel & 0xF,
                note: note & 0x7F,
                velocity,
            });
        }
    }

    /// Lets go of every held key on `channel` (`None` = every channel), one gesture per key.
    pub fn release_all(&mut self, channel: Option<u8>) {
        let channels = channel.map_or(0..=15u8, |c| (c & 0xF)..=(c & 0xF));
        for c in channels {
            for note in keys_in(self.held[usize::from(c)]) {
                self.release(c, note, 0.0);
            }
        }
    }

    /// Shows an incoming event on the keys (note on/off, choke, all notes off / all sound off)
    /// without queueing anything. Returns `true` if a key changed.
    pub fn mirror(&mut self, body: &EventBody) -> bool {
        match *body {
            EventBody::NoteOn {
                channel,
                key,
                velocity,
                ..
            } => self.set(channel, key, Some(velocity)),
            EventBody::NoteOff { channel, key, .. } | EventBody::NoteChoke { channel, key, .. } => {
                self.set(channel, key, None)
            }
            EventBody::ControlChange {
                channel,
                controller,
                ..
            } if controller == crate::cc::ALL_NOTES_OFF
                || controller == crate::cc::ALL_SOUND_OFF =>
            {
                let mask = self.held[usize::from(channel & 0xF)];
                for note in keys_in(mask) {
                    self.set(channel, note, None);
                }
                mask != 0
            }
            _ => false,
        }
    }

    /// Hands the queued UI gestures to `out` in order and empties the queue.
    pub fn take_gestures(&mut self, out: &mut impl FnMut(KeyGesture)) {
        for g in self.gestures.drain(..) {
            out(g);
        }
    }
}

/// The keys whose bits are set in `mask`, lowest first.
fn keys_in(mask: u128) -> impl Iterator<Item = u8> {
    (0..128u8).filter(move |&n| mask >> n & 1 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_keys_and_counts_changes() {
        let mut k = HeldNotes::new();
        k.press(0, 60, 0.5);
        k.press(1, 60, 0.9);
        assert!(k.is_held(0, 60) && k.is_held(1, 60) && !k.is_held(2, 60));
        assert!(k.is_held_anywhere(60) && !k.is_held_anywhere(61));
        assert_eq!(k.held_mask(0), 1u128 << 60);
        assert!((k.velocity(1, 60) - 0.9).abs() < 1e-6);
        assert_eq!(k.revision(), 2);
        k.release(0, 60, 0.0);
        assert!(!k.is_held(0, 60));
        assert!(k.velocity(0, 60).abs() < f32::EPSILON);
        assert_eq!(k.revision(), 3);
    }

    #[test]
    fn stray_release_changes_nothing_and_is_not_queued() {
        let mut k = HeldNotes::new();
        k.release(0, 60, 0.0);
        assert_eq!(k.revision(), 0);
        let mut got = Vec::new();
        k.take_gestures(&mut |g| got.push(g));
        assert!(got.is_empty());
    }

    #[test]
    fn gestures_are_queued_in_order_and_taken_once() {
        let mut k = HeldNotes::new();
        k.press(0, 60, 1.0);
        k.press(0, 64, 0.5);
        k.release(0, 60, 0.0);
        let mut got = Vec::new();
        k.take_gestures(&mut |g| got.push(g.to_event_body()));
        assert_eq!(got.len(), 3);
        assert!(matches!(got[2], EventBody::NoteOff { key: 60, .. }));
        let mut again = 0;
        k.take_gestures(&mut |_| again += 1);
        assert_eq!(again, 0);
    }

    #[test]
    fn release_all_lets_go_of_everything_with_one_gesture_per_key() {
        let mut k = HeldNotes::new();
        for n in [10u8, 20, 30] {
            k.press(0, n, 1.0);
        }
        k.press(3, 40, 1.0);
        k.take_gestures(&mut |_| {});
        k.release_all(Some(0));
        assert_eq!(k.held_mask(0), 0);
        assert!(k.is_held(3, 40));
        let mut offs = 0;
        k.take_gestures(&mut |g| offs += usize::from(matches!(g, KeyGesture::NoteOff { .. })));
        assert_eq!(offs, 3);
        k.release_all(None);
        assert_eq!(k.held_mask(3), 0);
    }

    #[test]
    fn incoming_events_are_mirrored_without_queueing() {
        let mut k = HeldNotes::new();
        let on = crate::convert::decode_event(&[0x90, 72, 100]).unwrap();
        assert!(k.mirror(&on));
        assert!(k.is_held(0, 72));
        let panic = crate::convert::decode_event(&[0xB0, 123, 0]).unwrap();
        assert!(k.mirror(&panic));
        assert!(!k.is_held(0, 72));
        assert!(!k.mirror(&panic), "nothing left to release");
        let mut n = 0;
        k.take_gestures(&mut |_| n += 1);
        assert_eq!(n, 0);
        let cc = crate::convert::decode_event(&[0xB0, 1, 5]).unwrap();
        assert!(!k.mirror(&cc));
    }

    #[test]
    fn gesture_queue_is_bounded() {
        let mut k = HeldNotes::new();
        for _ in 0..GESTURE_CAPACITY + 10 {
            k.press(0, 60, 1.0);
        }
        assert_eq!(k.lost_gestures(), 10);
    }
}
