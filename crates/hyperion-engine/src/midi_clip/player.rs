//! Real-time MIDI clip player with an active-note ledger.

use core::fmt;

use hyperion_core::event::scale;
use hyperion_core::{Event, EventBody, EventBuffer};

use super::EXPRESSION_STEP_SAMPLES;
use super::articulation::ArticulationAction;
use super::compile::{CompiledMidiClips, Onset, ScheduledNote};
use super::expression::ScheduledExpression;
use super::{MIDI_CHANNELS, MIDI_KEYS};
use hyperion_midi::mpe::{Dimension, dimension_event};

const SLOTS: usize = MIDI_CHANNELS * MIDI_KEYS;

/// Events the player could not deliver because the output [`EventBuffer`] was full.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OverflowStats {
    /// Note-ons (scheduled or chased) that were not sent. The ledger never counts them, so their
    /// releases are not sent either.
    pub dropped_note_ons: u64,
    /// Note-offs that did not fit; they stay in the ledger and are sent first at the next
    /// [`MidiClipPlayer::render`] / [`MidiClipPlayer::all_notes_off`] call.
    pub deferred_note_offs: u64,
    /// Controller messages (CC 120/123, MPE zone) that were not sent.
    pub dropped_controls: u64,
}

impl OverflowStats {
    /// Sum of all counters.
    pub fn total(&self) -> u64 {
        self.dropped_note_ons + self.deferred_note_offs + self.dropped_controls
    }
}

/// Real-time MIDI clip player for one instrument track.
///
/// Holds the playback cursors and a ledger of sounding notes per (channel, key). All storage is
/// inline; no method allocates, locks or panics.
///
/// Event order inside one call is ascending by frame; events are appended to `out` with
/// [`EventBuffer::push`]. If `out` already holds events with later frames (other sources), sort
/// it afterwards with the stable [`EventBuffer::sort_by_frame`], which keeps this player's
/// same-frame ordering.
///
/// Transport mapping: play start, locate and loop wrap pass `discontinuity = true` (a segment
/// that does not continue the previous one is treated as a discontinuity anyway). Stop, track
/// mute and bypass call [`MidiClipPlayer::stop`] and stop rendering; the next render chases.
pub struct MidiClipPlayer {
    /// Sounding note count per slot (`channel * 128 + key`): onsets sent minus releases sent.
    sounding: [u16; SLOTS],
    /// Releases owed per slot (part of `sounding` that should already have been released but
    /// did not fit into an earlier output buffer).
    owed: [u16; SLOTS],
    /// Sum of `sounding`.
    active: u32,
    /// Sum of `owed`.
    owed_total: u32,
    /// Identity of the compiled set rendered last.
    generation: Option<u64>,
    /// Content identity of the compiled set rendered last.
    content_revision: Option<u64>,
    /// Timeline sample where the next continuous segment starts.
    next_sample: Option<i64>,
    /// The user drags the playhead: no onsets ([`Self::set_scrubbing`]).
    scrubbing: bool,
    /// Next note (onset) to emit.
    note_cursor: usize,
    /// Next release to emit.
    release_cursor: usize,
    /// Sounding notes whose expression is evaluated on the grid (indices into the compiled
    /// set's expressions; the first `expressive_count` entries).
    expressive: [u32; MAX_EXPRESSIVE],
    expressive_count: usize,
    /// The set rendered last uses MPE (its member channels carry per-note state).
    mpe: bool,
    /// The set rendered last links legato voices.
    links: bool,
    /// Scratch of a set change: notes of the new set per slot that sound under the playhead.
    wanted: [u16; SLOTS],
    /// Per channel: the note-off resets (`RESET_*` bits) a started note still owes. Set at the
    /// onset, cleared when a scheduled release sends them; [`Self::all_notes_off`] (loop wrap,
    /// locate, stop) sends what is left, so the next note on the channel never inherits them.
    resets_owed: [u8; MIDI_CHANNELS],
    /// Channels (bit per channel) an expressive note has bent: its pitch stays through the
    /// release tail, so the next note there without expression of its own is re-centred
    /// right before its note-on (1.x reset the bend of a curve-only pitch note).
    bent: u16,
    overflow: OverflowStats,
}

/// Most notes whose expression curves run at once (an MPE zone has 15 member channels).
const MAX_EXPRESSIVE: usize = 32;

/// [`MidiClipPlayer::resets_owed`] bits.
const RESET_PRESSURE: u8 = 1;
const RESET_MOD_WHEEL: u8 = 2;
const RESET_EXPRESSION: u8 = 4;
const RESET_PORTAMENTO: u8 = 8;

impl Default for MidiClipPlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for MidiClipPlayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MidiClipPlayer")
            .field("active", &self.active)
            .field("owed_total", &self.owed_total)
            .field("generation", &self.generation)
            .field("content_revision", &self.content_revision)
            .field("next_sample", &self.next_sample)
            .field("note_cursor", &self.note_cursor)
            .field("release_cursor", &self.release_cursor)
            .field("overflow", &self.overflow)
            .finish_non_exhaustive()
    }
}

/// MIDI 1.0 controller numbers used by the player.
mod cc {
    pub(super) const DATA_ENTRY_MSB: u8 = 6;
    pub(super) const RPN_LSB: u8 = 100;
    pub(super) const RPN_MSB: u8 = 101;
    pub(super) const ALL_SOUND_OFF: u8 = 120;
    pub(super) const ALL_NOTES_OFF: u8 = 123;
    pub(super) const PORTAMENTO_TIME: u8 = 5;
    pub(super) const PORTAMENTO: u8 = 65;
}

/// The compiled expression behind a note's link, with the link.
fn expression_of(
    clips: &CompiledMidiClips,
    link: Option<u32>,
) -> Option<(u32, &ScheduledExpression)> {
    let link = link?;
    clips.expression(link).map(|expression| (link, expression))
}

/// Ledger slot of (channel, key); always `< SLOTS`.
fn slot(channel: u8, key: u8) -> usize {
    (usize::from(channel & 0x0f) << 7) | usize::from(key & 0x7f)
}

/// (channel, key) of a ledger slot.
fn slot_note(slot: usize) -> (u8, u8) {
    let channel = u8::try_from((slot >> 7) & 0x0f).unwrap_or(0);
    let key = u8::try_from(slot & 0x7f).unwrap_or(0);
    (channel, key)
}

fn note_off(frame: u32, channel: u8, key: u8) -> Event {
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

fn controller(frame: u32, channel: u8, controller: u8, value: u8) -> Event {
    Event::new(
        frame,
        EventBody::ControlChange {
            channel,
            controller,
            value: scale::up7(value),
        },
    )
}

/// The [`MidiClipPlayer::resets_owed`] bits of an expressive note.
fn expression_bits(expression: &ScheduledExpression) -> u8 {
    let (pressure, mod_wheel, expression) = expression.resets();
    (if pressure { RESET_PRESSURE } else { 0 })
        | (if mod_wheel { RESET_MOD_WHEEL } else { 0 })
        | (if expression { RESET_EXPRESSION } else { 0 })
}

fn free_slots(out: &EventBuffer) -> usize {
    out.capacity().saturating_sub(out.len())
}

impl MidiClipPlayer {
    /// A stopped player with an empty ledger.
    pub fn new() -> Self {
        Self {
            sounding: [0; SLOTS],
            owed: [0; SLOTS],
            active: 0,
            owed_total: 0,
            generation: None,
            content_revision: None,
            next_sample: None,
            scrubbing: false,
            note_cursor: 0,
            release_cursor: 0,
            expressive: [0; MAX_EXPRESSIVE],
            expressive_count: 0,
            mpe: false,
            links: false,
            wanted: [0; SLOTS],
            resets_owed: [0; MIDI_CHANNELS],
            bent: 0,
            overflow: OverflowStats::default(),
        }
    }

    /// Number of sounding notes (onsets sent and not yet released).
    pub fn active_notes(&self) -> u32 {
        self.active
    }

    /// `true` if at least one note sounds on `channel` (0..=15) / `key` (0..=127).
    pub fn is_sounding(&self, channel: u8, key: u8) -> bool {
        channel < 16
            && key < 128
            && self
                .sounding
                .get(slot(channel, key))
                .is_some_and(|&n| n > 0)
    }

    /// Overflow counters since creation (see [`OverflowStats`]).
    pub fn overflow_stats(&self) -> OverflowStats {
        self.overflow
    }

    /// Forgets all state without sending anything (instrument reset or re-prepare). The next
    /// render behaves like the first one: CC 120/123 and chase.
    pub fn reset(&mut self) {
        self.sounding = [0; SLOTS];
        self.owed = [0; SLOTS];
        self.active = 0;
        self.owed_total = 0;
        self.generation = None;
        self.content_revision = None;
        self.next_sample = None;
        self.note_cursor = 0;
        self.release_cursor = 0;
        self.expressive_count = 0;
        self.resets_owed = [0; MIDI_CHANNELS];
        self.bent = 0;
    }

    /// Releases every sounding note at `frame` (one note-off per sounding onset, `note_id -1`)
    /// and returns how many note-offs were sent. Releases that do not fit stay owed and go out
    /// first on the next call. Does not change the playback position.
    ///
    /// Behind the note-offs, each channel gets the resets its notes still owe (pressure 0,
    /// CC 1 0, CC 11 127, CC 65 off), as a scheduled release would send them. A note whose
    /// release falls on the loop end or after the stop point is ended here, and without them
    /// the next note on its member channel would start with its pressure and controllers.
    pub fn all_notes_off(&mut self, frame: u32, out: &mut EventBuffer) -> usize {
        // Expression curves end with their notes.
        self.expressive_count = 0;
        let sent = self.release_all(frame, out);
        self.send_owed_resets(frame, out);
        sent
    }

    /// Sends the resets every channel still owes (see [`Self::resets_owed`]) at `frame`.
    fn send_owed_resets(&mut self, frame: u32, out: &mut EventBuffer) {
        for channel in 0..MIDI_CHANNELS {
            let Some(bits) = self.resets_owed.get_mut(channel).map(core::mem::take) else {
                break;
            };
            if bits == 0 {
                continue;
            }
            let channel = u8::try_from(channel).unwrap_or(0);
            hyperion_midi::mpe::reset_events(
                channel,
                bits & RESET_PRESSURE != 0,
                bits & RESET_MOD_WHEEL != 0,
                bits & RESET_EXPRESSION != 0,
                &mut |body| self.push_control(Event::new(frame, body), out),
            );
            if bits & RESET_PORTAMENTO != 0 {
                self.push_control(controller(frame, channel, cc::PORTAMENTO, 0), out);
            }
        }
    }

    /// One note-off per sounding onset; see [`Self::all_notes_off`].
    fn release_all(&mut self, frame: u32, out: &mut EventBuffer) -> usize {
        if self.active == 0 {
            return 0;
        }
        let mut sent = 0;
        let mut full = false;
        for index in 0..SLOTS {
            let Some(&count) = self.sounding.get(index) else {
                break;
            };
            if count == 0 {
                continue;
            }
            let (channel, key) = slot_note(index);
            let mut remaining = count;
            while remaining > 0 && !full {
                if out.push(note_off(frame, channel, key)).is_ok() {
                    remaining -= 1;
                    sent += 1;
                } else {
                    full = true;
                }
            }
            self.set_after_release(index, count, remaining);
        }
        sent
    }

    /// While `scrubbing` (the user drags the playhead) no
    /// note starts: onsets and chases send nothing, their articulation and seed events
    /// included; releases of sounding notes still go out. When it ends, the next render
    /// chases the notes under the playhead, as after a locate. Real-time safe.
    pub fn set_scrubbing(&mut self, scrubbing: bool) {
        if self.scrubbing && !scrubbing {
            self.next_sample = None;
        }
        self.scrubbing = scrubbing;
    }

    /// [`all_notes_off`](Self::all_notes_off) plus forgetting the playback position, so the next
    /// render is a discontinuity (chase). Use for transport stop, track mute and bypass.
    pub fn stop(&mut self, frame: u32, out: &mut EventBuffer) -> usize {
        self.next_sample = None;
        self.all_notes_off(frame, out)
    }

    /// Renders the timeline samples `[segment_start, segment_start + frames)` into `out`.
    ///
    /// An event at timeline sample `t` gets `frame = frame_offset + (t - segment_start)`, so a
    /// block split at a loop end renders its second segment with `frame_offset` = split point.
    /// `discontinuity` marks play start, locate and loop wrap: everything sounding is released
    /// at `frame_offset`, then notes sounding at `segment_start` are chased there.
    ///
    /// A change of the compiled set while playback continues (an edit) carries the notes over:
    /// a sounding note that the new set still has under the playhead (same channel and key)
    /// goes on, the others are released, and a new note under the playhead starts; no
    /// controller reset. A change together with a discontinuity, or one where either set has
    /// note expression or MPE, releases all notes, sends CC 120/123 on all channels (only if
    /// the content changed) and chases.
    ///
    /// Real-time safe: `O(log n + events)` for a continuous segment.
    pub fn render(
        &mut self,
        clips: &CompiledMidiClips,
        segment_start: i64,
        frames: u32,
        frame_offset: u32,
        discontinuity: bool,
        out: &mut EventBuffer,
    ) {
        if frames == 0 {
            return;
        }
        let segment_end = segment_start.saturating_add(i64::from(frames));

        // Releases that did not fit earlier come before anything else.
        self.flush_owed(frame_offset, out);

        let mut jump = discontinuity || self.next_sample != Some(segment_start);
        // An edit while playing: notes that go on in the new set are not restruck.
        let mut carry = false;
        if self.generation != Some(clips.generation()) {
            let content_changed = self.content_revision != Some(clips.content_revision());
            carry = !jump
                && self.generation.is_some()
                && !self.mpe
                && !self.links
                && self.expressive_count == 0
                && !clips.uses_mpe()
                && !clips.has_expressions()
                && !clips.has_links();
            if !carry {
                self.all_notes_off(frame_offset, out);
                if content_changed {
                    // Legacy order per channel: CC 120 then CC 123, before any onset.
                    for channel in 0..16 {
                        self.push_control(
                            controller(frame_offset, channel, cc::ALL_SOUND_OFF, 0),
                            out,
                        );
                        self.push_control(
                            controller(frame_offset, channel, cc::ALL_NOTES_OFF, 0),
                            out,
                        );
                    }
                }
            }
            self.generation = Some(clips.generation());
            self.content_revision = Some(clips.content_revision());
            self.mpe = clips.uses_mpe();
            self.links = clips.has_links();
            jump = true;
        } else if jump {
            self.all_notes_off(frame_offset, out);
        }

        if jump {
            if clips.uses_mpe() {
                self.push_mpe_zone(frame_offset, out);
            }
            self.note_cursor = clips.first_note_at_or_after(segment_start);
            self.release_cursor = clips.first_release_at_or_after(0, segment_start);
        }
        let release_end = clips.first_release_at_or_after(self.release_cursor, segment_end);

        if carry {
            let reserve = release_end.saturating_sub(self.release_cursor);
            self.carry_over(clips, segment_start, frame_offset, reserve, out);
        } else if jump {
            // Every release of this segment stays reserved while chasing.
            let reserve = release_end.saturating_sub(self.release_cursor);
            clips.for_each_sounding_indexed(self.note_cursor, segment_start, &mut |index, note| {
                // A chased note is seeded at its position under the playhead.
                let expression = expression_of(clips, clips.note_expression(index));
                self.push_note_on(
                    note,
                    expression,
                    (clips.note_onset(index), clips.note_actions(index)),
                    Some(segment_start),
                    frame_offset,
                    reserve,
                    out,
                );
            });
        }

        let frame_at = |sample: i64| {
            frame_offset.saturating_add(u32::try_from(sample - segment_start).unwrap_or(0))
        };
        loop {
            let release = clips
                .release(self.release_cursor)
                .filter(|r| r.sample < segment_end)
                .copied();
            let note = clips
                .note(self.note_cursor)
                .filter(|n| n.start < segment_end)
                .copied();
            match (release, note) {
                // Releases first at equal samples (two-phase hand-off).
                (Some(r), n) if n.is_none_or(|n| r.sample <= n.start) => {
                    let expression =
                        expression_of(clips, clips.release_expression(self.release_cursor));
                    self.release_cursor += 1;
                    self.push_release(
                        frame_at(r.sample),
                        r.channel,
                        r.key,
                        expression.map(|(_, e)| e),
                        r.portamento,
                        out,
                    );
                }
                (_, Some(n)) => {
                    let expression = expression_of(clips, clips.note_expression(self.note_cursor));
                    let onset = (
                        clips.note_onset(self.note_cursor),
                        clips.note_actions(self.note_cursor),
                    );
                    self.note_cursor += 1;
                    let reserve = release_end.saturating_sub(self.release_cursor);
                    self.push_note_on(&n, expression, onset, None, frame_at(n.start), reserve, out);
                }
                (_, None) => break,
            }
        }

        // Expression curves of the sounding notes: one evaluation every
        // `EXPRESSION_STEP_SAMPLES` samples, on a grid that starts with each note.
        let mut pushed = false;
        let mut dropped = 0u64;
        let mut kept = 0usize;
        for i in 0..self.expressive_count {
            let Some(&link) = self.expressive.get(i) else {
                break;
            };
            let Some(expression) = clips.expression(link) else {
                continue;
            };
            let from = segment_start.max(expression.start);
            let to = segment_end.min(expression.end);
            if from < to {
                let steps = (from - expression.start + EXPRESSION_STEP_SAMPLES - 1)
                    .div_euclid(EXPRESSION_STEP_SAMPLES);
                let mut sample = expression.start + steps * EXPRESSION_STEP_SAMPLES;
                while sample < to {
                    let before = sample - EXPRESSION_STEP_SAMPLES;
                    let previous =
                        (before >= expression.start).then(|| expression.position(before));
                    let frame = frame_at(sample);
                    expression.step(expression.position(sample), previous, &mut |body| {
                        if out.push(Event::new(frame, body)).is_ok() {
                            pushed = true;
                        } else {
                            dropped += 1;
                        }
                    });
                    sample += EXPRESSION_STEP_SAMPLES;
                }
            }
            if expression.end > segment_end {
                if let Some(slot) = self.expressive.get_mut(kept) {
                    *slot = link;
                }
                kept += 1;
            }
        }
        self.expressive_count = kept;
        self.overflow.dropped_controls = self.overflow.dropped_controls.saturating_add(dropped);
        if pushed {
            // The curve events were appended behind the notes; the stable sort puts them in
            // time order and keeps them behind the notes of their frame.
            out.sort_by_frame();
        }
        self.next_sample = Some(segment_end);
    }

    /// A set change while playing: per (channel, key), as many sounding notes go on as the new
    /// set has under the playhead at `segment_start`; the rest are released at `frame_offset`,
    /// and notes of the new set that are not yet sounding start there. `note_cursor` is the
    /// new set's first note at or after `segment_start`.
    fn carry_over(
        &mut self,
        clips: &CompiledMidiClips,
        segment_start: i64,
        frame_offset: u32,
        reserve: usize,
        out: &mut EventBuffer,
    ) {
        self.wanted = [0; SLOTS];
        let wanted = &mut self.wanted;
        clips.for_each_sounding_indexed(self.note_cursor, segment_start, &mut |_, note| {
            if let Some(w) = wanted.get_mut(slot(note.channel, note.key)) {
                *w = w.saturating_add(1);
            }
        });
        if self.active > 0 {
            for index in 0..SLOTS {
                let (Some(&sounding), Some(&owed)) =
                    (self.sounding.get(index), self.owed.get(index))
                else {
                    break;
                };
                let live = sounding.saturating_sub(owed);
                if live == 0 {
                    continue;
                }
                let want = self.wanted.get(index).copied().unwrap_or(0);
                let keep = live.min(want);
                let (channel, key) = slot_note(index);
                for _ in keep..live {
                    self.push_release(frame_offset, channel, key, None, false, out);
                }
                if let Some(w) = self.wanted.get_mut(index) {
                    *w = want - keep;
                }
            }
        }
        let first = self.note_cursor;
        clips.for_each_sounding_indexed(first, segment_start, &mut |note_index, note| {
            let index = slot(note.channel, note.key);
            if self.wanted.get(index).is_some_and(|&w| w > 0) {
                if let Some(w) = self.wanted.get_mut(index) {
                    *w -= 1;
                }
                self.push_note_on(
                    note,
                    None,
                    (clips.note_onset(note_index), clips.note_actions(note_index)),
                    Some(segment_start),
                    frame_offset,
                    reserve,
                    out,
                );
            }
        });
    }

    /// Updates the ledger of `index` after `count - remaining` of its `count` notes were released.
    /// The `remaining` ones become owed.
    fn set_after_release(&mut self, index: usize, count: u16, remaining: u16) {
        let released = count.saturating_sub(remaining);
        let (Some(sounding), Some(owed)) = (self.sounding.get_mut(index), self.owed.get_mut(index))
        else {
            return;
        };
        *sounding = remaining;
        self.active = self.active.saturating_sub(u32::from(released));
        let previously_owed = *owed;
        *owed = remaining;
        // Releases already owed are not counted as deferred twice.
        let newly_owed = remaining.saturating_sub(previously_owed.saturating_sub(released));
        self.overflow.deferred_note_offs = self
            .overflow
            .deferred_note_offs
            .saturating_add(u64::from(newly_owed));
        self.owed_total = self
            .owed_total
            .saturating_add(u32::from(remaining))
            .saturating_sub(u32::from(previously_owed));
    }

    /// Sends owed releases; stops at the first one that does not fit.
    fn flush_owed(&mut self, frame: u32, out: &mut EventBuffer) {
        if self.owed_total == 0 {
            return;
        }
        for index in 0..SLOTS {
            if self.owed_total == 0 {
                return;
            }
            if !self.flush_owed_slot(index, frame, out) {
                return;
            }
        }
    }

    /// Sends the owed releases of one slot; `false` when `out` is full.
    fn flush_owed_slot(&mut self, index: usize, frame: u32, out: &mut EventBuffer) -> bool {
        let (channel, key) = slot_note(index);
        loop {
            let owed = self.owed.get(index).copied().unwrap_or(0);
            if owed == 0 {
                return true;
            }
            if out.push(note_off(frame, channel, key)).is_err() {
                return false;
            }
            if let (Some(o), Some(s)) = (self.owed.get_mut(index), self.sounding.get_mut(index)) {
                *o = o.saturating_sub(1);
                *s = s.saturating_sub(1);
            }
            self.owed_total = self.owed_total.saturating_sub(1);
            self.active = self.active.saturating_sub(1);
        }
    }

    /// Scheduled release: sent only while the key has a sounding, not yet owed note. The
    /// expression reset and, after a `portamento` note, CC 65 off follow the note-off.
    fn push_release(
        &mut self,
        frame: u32,
        channel: u8,
        key: u8,
        expression: Option<&ScheduledExpression>,
        portamento: bool,
        out: &mut EventBuffer,
    ) {
        let index = slot(channel, key);
        let (Some(&sounding), Some(&owed)) = (self.sounding.get(index), self.owed.get(index))
        else {
            return;
        };
        if sounding <= owed {
            // Not sounding (onset dropped, or released by a flush): nothing to end.
            return;
        }
        if out.push(note_off(frame, channel, key)).is_ok() {
            if let Some(s) = self.sounding.get_mut(index) {
                *s = s.saturating_sub(1);
            }
            self.active = self.active.saturating_sub(1);
            // The expression reset follows the note-off.
            if let Some(expression) = expression {
                expression.reset(&mut |body| self.push_control(Event::new(frame, body), out));
                self.settle_resets(expression.channel, expression_bits(expression));
            }
            if portamento {
                self.push_control(controller(frame, channel, cc::PORTAMENTO, 0), out);
                self.settle_resets(channel, RESET_PORTAMENTO);
            }
        } else {
            if let Some(o) = self.owed.get_mut(index) {
                *o = o.saturating_add(1);
            }
            self.owed_total = self.owed_total.saturating_add(1);
            self.overflow.deferred_note_offs = self.overflow.deferred_note_offs.saturating_add(1);
        }
    }

    /// Onset: sent only if `out` keeps room for the `reserve` releases still due in this
    /// segment, and only after any owed release of the same key.
    ///
    /// The note's articulation actions (key switches, controllers, program changes) go first,
    /// on the note's channel, then a scheduled onset's portamento (CC 5, CC 65 on). An
    /// expressive note is then seeded, at its start or (chased) at its position at timeline
    /// sample `chase_at`, and joins the notes whose curves run. The onset is dropped as a
    /// whole, actions included, when `out` cannot hold all of it.
    ///
    /// A note that continues a legato voice sends nothing at its scheduled start: its curves
    /// join the running ones and bend the voice. Chased, it starts like any note.
    #[allow(
        clippy::too_many_arguments,
        reason = "one call per onset kind; the arguments are what that onset sends"
    )]
    fn push_note_on(
        &mut self,
        note: &ScheduledNote,
        expression: Option<(u32, &ScheduledExpression)>,
        (onset, actions): (Onset, &[ArticulationAction]),
        chase_at: Option<i64>,
        frame: u32,
        reserve: usize,
        out: &mut EventBuffer,
    ) {
        if self.scrubbing {
            return;
        }
        if onset.continues && chase_at.is_none() {
            if let Some((link, expression)) = expression
                && expression.has_steps()
                && let Some(slot) = self.expressive.get_mut(self.expressive_count)
            {
                *slot = link;
                self.expressive_count += 1;
            }
            return;
        }
        let portamento = onset.portamento.filter(|_| chase_at.is_none());
        let index = slot(note.channel, note.key);
        if self.owed.get(index).is_some_and(|&o| o > 0) && !self.flush_owed_slot(index, frame, out)
        {
            self.count_dropped_note_on();
            return;
        }
        let saturated = self.sounding.get(index).is_none_or(|&s| s == u16::MAX);
        let channel_bit = 1u16 << (note.channel & 0x0f);
        let recentre = expression.is_none() && self.bent & channel_bit != 0;
        let seed_events = if expression.is_some() {
            hyperion_midi::mpe::SEED_MAX_EVENTS
        } else {
            usize::from(recentre)
        };
        let action_events: usize = actions.iter().map(|a| a.event_count()).sum::<usize>()
            + if portamento.is_some() { 2 } else { 0 };
        if saturated || free_slots(out) <= reserve + seed_events + action_events {
            self.count_dropped_note_on();
            return;
        }
        for action in actions {
            action.emit(frame, note.channel, &mut |event| {
                let _ = out.push(event);
            });
        }
        if let Some(time) = portamento {
            let _ = out.push(controller(frame, note.channel, cc::PORTAMENTO_TIME, time));
            let _ = out.push(controller(frame, note.channel, cc::PORTAMENTO, 127));
        }
        if let Some((_, expression)) = expression {
            let position = chase_at.map_or(0.0, |sample| expression.position(sample));
            expression.seed(position, &mut |body| {
                let _ = out.push(Event::new(frame, body));
            });
            self.bent |= 1u16 << (expression.channel & 0x0f);
        } else if recentre {
            let centre = dimension_event(note.channel, Dimension::Pitch, 0.0);
            if out.push(Event::new(frame, centre)).is_ok() {
                self.bent &= !channel_bit;
            }
        }
        let event = Event::new(
            frame,
            EventBody::NoteOn {
                channel: note.channel & 0x0f,
                key: note.key & 0x7f,
                velocity: note.velocity,
                note_id: -1,
                tuning: 0.0,
            },
        );
        if out.push(event).is_ok() {
            if let Some(s) = self.sounding.get_mut(index) {
                *s = s.saturating_add(1);
            }
            self.active = self.active.saturating_add(1);
            if let Some((_, expression)) = expression {
                self.owe_resets(expression.channel, expression_bits(expression));
            }
            if portamento.is_some() {
                self.owe_resets(note.channel, RESET_PORTAMENTO);
            }
            if let Some((link, expression)) = expression
                && expression.has_steps()
                && let Some(slot) = self.expressive.get_mut(self.expressive_count)
            {
                *slot = link;
                self.expressive_count += 1;
            }
        } else {
            self.count_dropped_note_on();
        }
    }

    /// A started note on `channel` owes the `bits` resets at its note-off.
    fn owe_resets(&mut self, channel: u8, bits: u8) {
        if let Some(owed) = self.resets_owed.get_mut(usize::from(channel & 0x0f)) {
            *owed |= bits;
        }
    }

    /// A scheduled release sent the `bits` resets on `channel`. They stay owed while another
    /// note sounds there: its curve may set the value again before it ends.
    fn settle_resets(&mut self, channel: u8, bits: u8) {
        let first = slot(channel, 0);
        let busy = self
            .sounding
            .get(first..first + MIDI_KEYS)
            .is_some_and(|keys| keys.iter().any(|&n| n > 0));
        if busy {
            return;
        }
        if let Some(owed) = self.resets_owed.get_mut(usize::from(channel & 0x0f)) {
            *owed &= !bits;
        }
    }

    fn count_dropped_note_on(&mut self) {
        self.overflow.dropped_note_ons = self.overflow.dropped_note_ons.saturating_add(1);
    }

    fn push_control(&mut self, event: Event, out: &mut EventBuffer) {
        if out.push(event).is_err() {
            self.overflow.dropped_controls = self.overflow.dropped_controls.saturating_add(1);
        }
    }

    /// MPE Configuration Message on channel 1: lower zone with 15 member channels, then RPN
    /// null.
    fn push_mpe_zone(&mut self, frame: u32, out: &mut EventBuffer) {
        for (number, value) in [
            (cc::RPN_MSB, 0),
            (cc::RPN_LSB, 6),
            (cc::DATA_ENTRY_MSB, 15),
            (cc::RPN_MSB, 127),
            (cc::RPN_LSB, 127),
        ] {
            self.push_control(controller(frame, 0, number, value), out);
        }
    }
}
