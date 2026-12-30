//! Live MIDI sent ahead of time: an editor's strum or arpeggio step queued now to sound a
//! number of frames later (legacy Chord Pads sent each note from a 1 ms timer thread at its
//! time; here the audio side places it on its frame).
//!
//! [`LiveMidiSender::send_delayed`](crate::engine::LiveMidiSender::send_delayed) queues an
//! event with a delay and a tag; the engine holds it in a fixed-size table and places it at its
//! frame in the device block where it falls due, so events queued together keep their spacing
//! to the frame. [`LiveMidiSender::cancel_delayed`](crate::engine::LiveMidiSender::cancel_delayed)
//! drops a tag's pending note-ons and plays its other pending events (note-offs) at once: the
//! pending notes of a released pad never start, the sounding ones end.

use hyperion_core::EventBody;

use crate::engine::LiveMidiEvent;
use crate::session::TrackId;

/// Delayed live MIDI events the engine holds at most. A delayed event that does not fit is
/// dropped and counted as a lost live event, except a note-off, which plays at once (early
/// rather than never).
pub const DELAYED_LIVE_MIDI_CAPACITY: usize = 256;

/// One item of the live MIDI queue. `epoch` is the project epoch the sender saw
/// ([`crate::engine::EngineShared::project_epoch`]); 0 is not checked. An item with another
/// non-zero epoch than the engine's when the audio thread takes it is dropped.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum LiveItem {
    /// Plays at its time stamp's frame (the start of the next block without one).
    Now { event: LiveMidiEvent, epoch: u64 },
    /// Plays `delay_frames` frames after its time stamp's frame.
    Later {
        event: LiveMidiEvent,
        delay_frames: u32,
        tag: u32,
        epoch: u64,
    },
    /// Ends the pending events of `tag` on `track`.
    Cancel { track: TrackId, tag: u32 },
    /// A note for a pattern lane, at its time stamp's frame
    /// ([`crate::engine::LiveMidiSender::send_lane`]).
    Lane {
        note: crate::engine::LiveLaneNote,
        epoch: u64,
    },
    /// Ends a lane note `delay_ms` after the start of the next block
    /// ([`crate::engine::LiveMidiSender::preview_lane`]).
    LaneRelease {
        key: LaneKey,
        delay_ms: u32,
        epoch: u64,
    },
}

#[derive(Debug, Clone, Copy)]
struct Pending {
    /// Frames from the start of the block being collected.
    due: u64,
    tag: u32,
    event: LiveMidiEvent,
}

/// The pending delayed events. Allocates its table once; every call after is real-time safe.
#[derive(Debug)]
pub(crate) struct DelayedLiveMidi {
    pending: Vec<Pending>,
    /// The project went off: what is pending waits for the first block that plays again.
    off: bool,
}

impl DelayedLiveMidi {
    pub(crate) fn new() -> Self {
        Self {
            pending: Vec::with_capacity(DELAYED_LIVE_MIDI_CAPACITY),
            off: false,
        }
    }

    /// Holds `event` until frame `due` of the block being collected (frames past its end
    /// fall in later blocks); `false` when the table is full.
    pub(crate) fn hold(&mut self, event: LiveMidiEvent, due: u64, tag: u32) -> bool {
        if self.pending.len() >= DELAYED_LIVE_MIDI_CAPACITY {
            return false;
        }
        self.pending.push(Pending { due, tag, event });
        true
    }

    /// Drops the pending note-ons of `tag` on `track` and makes its other pending events due
    /// at the start of the block being collected.
    pub(crate) fn cancel(&mut self, track: TrackId, tag: u32) {
        self.pending.retain_mut(|p| {
            if p.event.track != track || p.tag != tag {
                return true;
            }
            if matches!(p.event.body, EventBody::NoteOn { .. }) {
                return false;
            }
            p.due = 0;
            true
        });
    }

    /// Hands the events due in a block of `frames` frames to `place` (frame, event) in the
    /// order they were queued; one `place` refuses (no room) stays due at the start of the next
    /// block. The others move on by `frames`.
    pub(crate) fn release(
        &mut self,
        frames: u32,
        mut place: impl FnMut(u32, &LiveMidiEvent) -> bool,
    ) {
        let frames = u64::from(frames);
        self.pending.retain_mut(|p| {
            if p.due < frames {
                // `due < frames <= u32::MAX`.
                let frame = u32::try_from(p.due).unwrap_or(u32::MAX);
                if place(frame, &p.event) {
                    return false;
                }
                p.due = 0;
                return true;
            }
            p.due -= frames;
            true
        });
    }

    /// Drops every pending event.
    pub(crate) fn clear(&mut self) {
        self.pending.clear();
        self.off = false;
    }

    /// Hands what waited while the project was off to `place`, at the start of the block: call
    /// it before the block's new events, so that a key pressed again is not ended by its old
    /// note-off.
    pub(crate) fn release_off(&mut self, mut place: impl FnMut(u32, &LiveMidiEvent) -> bool) {
        if core::mem::take(&mut self.off) {
            self.pending
                .retain(|p| !(ends_sound(&p.event.body) && place(0, &p.event)));
            // The pedals still down, after every release.
            self.pending
                .retain(|p| ends_sound(&p.event.body) || !place(0, &p.event));
        }
    }

    /// The project is off: drops every pending event that would start something and makes the
    /// ones that end a sound due at the start of the first block that plays again. Once per
    /// time off: later only [`hold_release`](Self::hold_release) adds.
    pub(crate) fn keep_releases(&mut self) {
        if core::mem::replace(&mut self.off, true) {
            return;
        }
        self.pending.retain_mut(|p| {
            p.due = 0;
            ends_sound(&p.event.body)
        });
    }

    /// Holds an event that arrived while the project is off for the first block that plays
    /// again when it ends a sound (any other event is dropped); the same release waits once.
    /// A sustain pedal also keeps its last state: pressed and still down, it goes down again
    /// after the releases. `false` when the table is full.
    pub(crate) fn hold_release(&mut self, event: LiveMidiEvent) -> bool {
        if let Some(channel) = pedal(&event.body) {
            // The newest state replaces a press that waits.
            self.pending.retain(|p| {
                ends_sound(&p.event.body)
                    || p.event.track != event.track
                    || p.event.port != event.port
                    || pedal(&p.event.body) != Some(channel)
            });
            if !ends_sound(&event.body) {
                return self.hold(event, 0, 0);
            }
        }
        !ends_sound(&event.body)
            || self.pending.iter().any(|p| {
                p.event.track == event.track
                    && p.event.port == event.port
                    && same_release(&p.event.body, &event.body)
            })
            || self.hold(event, 0, 0)
    }

    /// Number of pending events.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.pending.len()
    }
}

/// The channel of a sustain pedal event.
fn pedal(body: &EventBody) -> Option<u8> {
    match *body {
        EventBody::ControlChange {
            channel,
            controller: 64,
            ..
        } => Some(channel),
        _ => None,
    }
}

/// Whether `body` ends a sound: a note's end or a released sustain pedal.
fn ends_sound(body: &EventBody) -> bool {
    match *body {
        EventBody::NoteOff { .. } | EventBody::NoteChoke { .. } => true,
        // Below the middle the pedal is up (MIDI 1.0: 0..=63).
        EventBody::ControlChange {
            controller: 64,
            value,
            ..
        } => value < 0x8000_0000,
        _ => false,
    }
}

/// Whether two events of [`ends_sound`] end the same thing.
fn same_release(a: &EventBody, b: &EventBody) -> bool {
    let key = |body: &EventBody| match *body {
        EventBody::NoteOff {
            channel,
            key,
            note_id,
            ..
        } => Some((0u8, channel, key, note_id)),
        EventBody::NoteChoke {
            channel,
            key,
            note_id,
        } => Some((1, channel, key, note_id)),
        EventBody::ControlChange {
            channel,
            controller,
            ..
        } => Some((2, channel, controller, -1)),
        _ => None,
    };
    key(a) == key(b)
}

/// Timed releases of pattern lane preview notes the engine holds at most
/// ([`LiveMidiSender::preview_lane`](crate::engine::LiveMidiSender::preview_lane)). One more
/// releases at once (the preview is cut short rather than left hanging).
pub const LANE_RELEASE_CAPACITY: usize = 64;

/// Which lane note a release ends: pattern, lane, channel, key.
pub(crate) type LaneKey = (u8, u32, u8, u8);

/// The pending timed note-offs of lane previews (a pad
/// preview note ends 220 ms after its press; a press of the same note on the same lane before
/// then moves the release, it never adds a second one). Allocates its table once; every call
/// after is real-time safe.
#[derive(Debug)]
pub(crate) struct LaneReleases {
    /// (frames from the start of the block being collected, note).
    pending: Vec<(u64, LaneKey)>,
    /// A release came while the project was off: it plays before the next block's new notes.
    off: bool,
}

impl LaneReleases {
    pub(crate) fn new() -> Self {
        Self {
            pending: Vec::with_capacity(LANE_RELEASE_CAPACITY),
            off: false,
        }
    }

    /// Ends `key` at frame `due` of the block being collected; a pending release of the same
    /// note moves there. `false` when the table is full (the caller releases at once).
    pub(crate) fn schedule(&mut self, key: LaneKey, due: u64) -> bool {
        if let Some(pending) = self.pending.iter_mut().find(|(_, k)| *k == key) {
            pending.0 = due;
            return true;
        }
        if self.pending.len() >= LANE_RELEASE_CAPACITY {
            return false;
        }
        self.pending.push((due, key));
        true
    }

    /// Ends `key` at the start of the first block that plays again: the project is off.
    /// `false` when the table is full.
    pub(crate) fn schedule_off(&mut self, key: LaneKey) -> bool {
        self.off = true;
        self.schedule(key, 0)
    }

    /// Hands what [`schedule_off`](Self::schedule_off) kept to `place`, at the start of the
    /// block: call it before the block's new notes.
    pub(crate) fn release_off(&mut self, mut place: impl FnMut(u32, LaneKey) -> bool) {
        if core::mem::take(&mut self.off) {
            self.pending.retain(|&(due, key)| due > 0 || !place(0, key));
        }
    }

    /// Hands the releases due in a block of `frames` frames to `place` (frame, note); one
    /// `place` refuses stays due at the start of the next block. The others move on.
    pub(crate) fn release(&mut self, frames: u32, mut place: impl FnMut(u32, LaneKey) -> bool) {
        let frames = u64::from(frames);
        self.pending.retain_mut(|(due, key)| {
            if *due < frames {
                let frame = u32::try_from(*due).unwrap_or(u32::MAX);
                if place(frame, *key) {
                    return false;
                }
                *due = 0;
                return true;
            }
            *due -= frames;
            true
        });
    }

    /// Drops every pending release (a new project: its lanes are not the old ones).
    pub(crate) fn clear(&mut self) {
        self.pending.clear();
        self.off = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(key: u8, on: bool) -> LiveMidiEvent {
        LiveMidiEvent {
            track: TrackId(3),
            body: if on {
                EventBody::NoteOn {
                    channel: 0,
                    key,
                    velocity: 0.8,
                    note_id: -1,
                    tuning: 0.0,
                }
            } else {
                EventBody::NoteOff {
                    channel: 0,
                    key,
                    velocity: 0.0,
                    note_id: -1,
                }
            },
            host_time_ns: 0,
            port: 0,
        }
    }

    fn block(delayed: &mut DelayedLiveMidi, frames: u32) -> Vec<(u32, EventBody)> {
        let mut out = Vec::new();
        delayed.release(frames, |frame, event| {
            out.push((frame, event.body));
            true
        });
        out
    }

    #[test]
    fn delayed_events_land_on_their_frame_across_blocks_and_cancel_ends_a_tag() {
        let mut delayed = DelayedLiveMidi::new();
        // A three-note strum, 10 ms apart at 48 kHz, queued together in block 0 (256 frames).
        for (i, key) in [60u8, 64, 67].into_iter().enumerate() {
            assert!(delayed.hold(note(key, true), 480 * i as u64, 1));
            assert!(delayed.hold(note(key, false), 480 * i as u64 + 4_000, 1));
        }
        let mut heard = Vec::new();
        for b in 0..6u32 {
            for (frame, body) in block(&mut delayed, 256) {
                heard.push((b * 256 + frame, body));
            }
        }
        let ons: Vec<u32> = heard
            .iter()
            .filter(|(_, b)| matches!(b, EventBody::NoteOn { .. }))
            .map(|(f, _)| *f)
            .collect();
        assert_eq!(ons, [0, 480, 960]);
        // The note-offs are later than 6 blocks: still pending.
        assert_eq!(delayed.len(), 3);

        // Released before the second and third note start: those never start, the first ends
        // at once.
        let mut delayed = DelayedLiveMidi::new();
        for (i, key) in [60u8, 64, 67].into_iter().enumerate() {
            assert!(delayed.hold(note(key, true), 480 * i as u64, 1));
            assert!(delayed.hold(note(key, false), 480 * i as u64 + 4_000, 1));
        }
        // Another tag and another track stay.
        assert!(delayed.hold(note(72, true), 600, 2));
        assert!(delayed.hold(
            LiveMidiEvent {
                track: TrackId(4),
                ..note(48, true)
            },
            600,
            1
        ));
        assert_eq!(block(&mut delayed, 256).len(), 1);
        delayed.cancel(TrackId(3), 1);
        let next = block(&mut delayed, 256);
        assert_eq!(next.len(), 3, "{next:?}");
        assert!(
            next.iter()
                .all(|(f, b)| *f == 0 && matches!(b, EventBody::NoteOff { .. }))
        );
        let rest = block(&mut delayed, 256);
        assert_eq!(rest.len(), 2);
        assert!(rest.iter().all(|(f, _)| *f == 600 - 512));
        assert_eq!(delayed.len(), 0);
    }

    #[test]
    fn a_full_table_refuses_and_a_refused_place_waits_for_the_next_block() {
        let mut delayed = DelayedLiveMidi::new();
        for i in 0..DELAYED_LIVE_MIDI_CAPACITY {
            assert!(delayed.hold(note(60, true), i as u64, 0));
        }
        assert!(!delayed.hold(note(61, true), 0, 0));
        // Room for ten per block.
        let mut placed = 0;
        delayed.release(512, |_, _| {
            placed += 1;
            placed <= 10
        });
        assert_eq!(delayed.len(), DELAYED_LIVE_MIDI_CAPACITY - 10);
        let mut frames = Vec::new();
        delayed.release(512, |frame, _| {
            frames.push(frame);
            true
        });
        assert!(frames.iter().all(|f| *f == 0));
        assert_eq!(frames.len(), DELAYED_LIVE_MIDI_CAPACITY - 10);
    }

    /// The sustain pedal keeps its last state over a project that is off, after the releases.
    #[test]
    fn a_pedal_pressed_again_while_the_project_is_off_is_down_when_it_comes_back() {
        let pedal = |port: u16, value: u32| LiveMidiEvent {
            body: EventBody::ControlChange {
                channel: 0,
                controller: 64,
                value,
            },
            port,
            ..note(0, false)
        };
        let back = |events: &[LiveMidiEvent]| {
            let mut delayed = DelayedLiveMidi::new();
            for event in events {
                delayed.keep_releases();
                assert!(delayed.hold_release(*event));
            }
            let mut out = Vec::new();
            delayed.release_off(|_, event| {
                out.push((event.port, event.body));
                true
            });
            assert_eq!(delayed.len(), 0);
            out
        };
        let (up, down) = (pedal(0, 0), pedal(0, u32::MAX));
        // Down again after the release: the old notes end, then the pedal is down. A key let
        // go later still ends first.
        assert_eq!(
            back(&[up, down, up, down, note(60, false)]),
            [(0, up.body), (0, note(60, false).body), (0, down.body)]
        );
        // Up in the end; another keyboard's pedal is its own.
        assert_eq!(
            back(&[pedal(1, u32::MAX), down, up]),
            [(0, up.body), (1, down.body)]
        );
    }

    /// While the project is off only releases wait, each once, however long it takes.
    #[test]
    fn an_off_project_keeps_each_release_once_and_no_note_start() {
        let pedal = |value: u32| LiveMidiEvent {
            body: EventBody::ControlChange {
                channel: 0,
                controller: 64,
                value,
            },
            ..note(0, false)
        };
        let mut delayed = DelayedLiveMidi::new();
        assert!(delayed.hold(note(60, true), 5_000, 1));
        assert!(delayed.hold(note(60, false), 9_000, 1));
        delayed.keep_releases();
        for _ in 0..DELAYED_LIVE_MIDI_CAPACITY {
            assert!(delayed.hold_release(note(60, false)));
            assert!(delayed.hold_release(note(62, true)));
            assert!(delayed.hold_release(note(62, false)));
            assert!(delayed.hold_release(pedal(u32::MAX)));
            assert!(delayed.hold_release(pedal(0)));
            delayed.keep_releases();
        }
        assert_eq!(
            block(&mut delayed, 64),
            [
                (0, note(60, false).body),
                (0, note(62, false).body),
                (0, pedal(0).body)
            ]
        );
        assert_eq!(delayed.len(), 0);
    }
}
