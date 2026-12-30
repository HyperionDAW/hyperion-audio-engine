//! Plug-in lane MIDI: sample-accurate note-ons and note-offs with a
//! fixed ledger so every note-on gets its note-off, and native slides as channel pitch bend.
//!
//! Expressive notes (a curve, vibrato or a connection; see [`super::mpe`]) play on a member
//! channel of their own. Before the first of them the lower MPE zone is announced on channel 1
//! (15 members); each gets its bend range (RPN 0 = 48 semitones) and neutral controllers ahead
//! of its note-on, then its curve, vibrato and connection glides as pitch bend, channel
//! pressure, CC 74, CC 1 or CC 11 every 32 samples from the note's start (only when the value
//! moved: 16 wheel steps for curves and glides, 2 for vibrato alone, 1 for 7-bit values), and
//! at its note-off whatever it moved goes back to neutral.
//!
//! Times are on the player's render clock (frames rendered since the last reset), so a note-off is
//! due a fixed number of samples after its note-on however the timeline is split into blocks or
//! wrapped by a Pattern-mode loop. Events of one frame are ordered by a canonical key (note-offs
//! and wheel resets, then controllers, then note-ons; then pattern, lane, owner, note), never by
//! the order the player happened to produce them in, so the stream is the same for any block
//! partition.

use hyperion_core::event::scale::{up7, up14};
use hyperion_core::{Event, EventBody, EventBuffer};

use super::expr::{ExprTarget, transition_shape};
use super::model::LaneSnapshot;
use super::mpe::{
    MEMBER_BEND_RANGE, UNSENT, claim_member, curve_bend, curve_controller, glide_bend,
    glide_controller, seed_bend, seed_controller, vibrato_bend,
};
use super::player::PlayerStats;

/// No scheduled note-off (outgoing legato).
pub(crate) const NO_DUE: i64 = i64::MAX;

/// Due of an entry whose note-off found the queue full: long past, so the next chunk sends it.
/// Far enough from the end of the range for clock arithmetic.
const OVERDUE: i64 = i64::MIN / 4;

/// Pitch-bend range negotiated for native slides (RPN 0, semitones).
pub const SLIDE_BEND_RANGE: i32 = 48;

/// Decimation of slide pitch bends in samples.
pub const SLIDE_BEND_INTERVAL: i64 = 32;

/// Connection glides followed per held note.
pub(crate) const MAX_GLIDES: usize = 2;

/// Plug-ins whose MPE zone has been announced since the last flush.
const MAX_ZONED: usize = 32;

/// Expression timing of a member-channel note, on the render clock.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct ExprInit {
    /// Onset of the note.
    pub(crate) start: i64,
    /// First render-clock time the streams may send at (just after the note-on).
    pub(crate) from: i64,
    /// Length in samples.
    pub(crate) length: i64,
    /// Samples from the onset after which vibrato alone stops.
    pub(crate) vibrato_end: i64,
    /// Seconds per beat at the note (vibrato delay).
    pub(crate) seconds_per_beat: f64,
    /// Semitones from the held key to the note (a legato voice keeps its first key).
    pub(crate) offset: f32,
    /// `[start, end)` of the note's connection glides, by index in its glide table.
    pub(crate) glides: [(i64, i64); MAX_GLIDES],
}

/// Expression state of a ledger slot.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ExprState {
    on: bool,
    init: ExprInit,
    /// Last value sent per target (pitch, pressure, timbre, CC 1, velocity).
    last: [i32; 5],
    glide_last: [i32; MAX_GLIDES],
    /// Targets moved since the note-on (bit per target): reset at the note-off.
    touched: u8,
    /// Render-clock time up to which the streams have been sent.
    done: i64,
}

impl Default for ExprState {
    fn default() -> Self {
        Self {
            on: false,
            init: ExprInit::default(),
            last: [UNSENT; 5],
            glide_last: [UNSENT; MAX_GLIDES],
            touched: 0,
            done: 0,
        }
    }
}

const fn slot_of(target: ExprTarget) -> usize {
    match target {
        ExprTarget::Pitch => 0,
        ExprTarget::Pressure => 1,
        ExprTarget::Timbre => 2,
        ExprTarget::Cc => 3,
        ExprTarget::Velocity => 4,
    }
}

/// Neutral value of each target slot.
const NEUTRAL: [i32; 5] = [8192, 0, 64, 0, 127];

/// The MIDI event that sets target `slot` to `value` on `channel`.
fn slot_body(channel: u8, slot: usize, value: i32) -> EventBody {
    let seven = up7(u8::try_from(value.clamp(0, 127)).unwrap_or(0));
    match slot {
        0 => EventBody::PitchBend {
            channel,
            value: up14(u16::try_from(value.clamp(0, 16_383)).unwrap_or(8192)),
        },
        1 => EventBody::ChannelPressure {
            channel,
            value: seven,
        },
        _ => EventBody::ControlChange {
            channel,
            controller: match slot {
                2 => 74,
                3 => 1,
                _ => 11,
            },
            value: seven,
        },
    }
}

/// One held note.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct LedgerEntry {
    pub(crate) active: bool,
    pub(crate) owner: u64,
    pub(crate) pattern: u8,
    pub(crate) lane: u32,
    pub(crate) note_id: u32,
    /// `note id * 100 + roll slice` (legacy sub-note id).
    pub(crate) sub_id: u64,
    pub(crate) channel: u8,
    pub(crate) key: u8,
    pub(crate) port: u16,
    /// Member channel `2..=16` the pattern gave the note (`0`: none); the channel it plays
    /// on is `channel`.
    pub(crate) member: u8,
    /// Render-clock time of the note-off.
    pub(crate) due: i64,
    /// Reset the pitch wheel after the note-off (native slide source).
    pub(crate) bend_reset: bool,
    /// Onset of the note in pattern beats (`NaN` once a legato chain re-keyed the entry):
    /// with `key` it tells an edited pattern's note apart from a moved one.
    pub(crate) beat: f64,
    /// Render-clock time of the onset.
    pub(crate) start: i64,
    /// Samples per beat of the note at its onset (`0`: the due is not recomputed). In a legato
    /// chain this and `start` belong to the note the chain has reached.
    pub(crate) per_beat: f64,
    /// Render-clock time of the clip end (`NO_DUE`: none).
    pub(crate) clip_due: i64,
    /// The note a legato connection leads to ends or takes over this one, not its own length.
    pub(crate) open: bool,
}

/// The note a legato connection leads to, as the held entry takes it over.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct LegatoTarget {
    pub(crate) note_id: u32,
    pub(crate) sub_id: u64,
    pub(crate) due: i64,
    pub(crate) open: bool,
    pub(crate) start: i64,
    pub(crate) per_beat: f64,
}

/// What an edit of the pattern set does to a held note.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum HeldEdit {
    /// The note goes on unchanged.
    Keep,
    /// The note ends at the edit.
    Release,
    /// The note goes on and ends at this render-clock time.
    Due(i64),
}

/// A native slide sending pitch bends.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct SlideBend {
    pub(crate) active: bool,
    pub(crate) owner: u64,
    pub(crate) pattern: u8,
    pub(crate) lane: u32,
    pub(crate) channel: u8,
    pub(crate) port: u16,
    /// Render-clock time of the slide onset.
    pub(crate) start: i64,
    pub(crate) length: i64,
    /// Semitones from the held note to the slide's key, in the lane's scale.
    pub(crate) delta: f32,
    /// Render-clock time of the range RPN (onset, or the chase point).
    pub(crate) rpn_at: i64,
}

/// Canonical order of events at one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct OrderKey {
    phase: u8,
    pattern: u8,
    lane: u32,
    owner: u64,
    sub: u64,
    minor: u8,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Queued {
    frame: u32,
    key: OrderKey,
    seq: u32,
    event: Event,
}

/// Note-offs and wheel resets, then controllers, then note-ons.
const PHASE_OFF: u8 = 0;
const PHASE_CTRL: u8 = 1;
const PHASE_ON: u8 = 2;

/// Ledger, active slides and the per-chunk event queue.
#[derive(Debug, Clone)]
pub(crate) struct MidiState {
    ledger: Box<[LedgerEntry]>,
    /// Expression state of the ledger slot of the same index.
    expr: Box<[ExprState]>,
    slides: Box<[SlideBend]>,
    queue: Vec<Queued>,
    seq: u32,
    zoned: [u16; MAX_ZONED],
    zoned_len: usize,
}

/// Velocity of a plug-in lane note (rounded, never 0).
#[allow(clippy::cast_possible_truncation, reason = "clamped to 1..=127 first")]
pub(crate) fn note_velocity(lane_velocity: f32, note_velocity: f32) -> f32 {
    let v = (lane_velocity * (note_velocity / 127.0)).round();
    let v = if v.is_finite() {
        v.clamp(1.0, 127.0)
    } else {
        100.0
    };
    f32::from(v as u8) / 127.0
}

/// Legacy slide bend value for `elapsed` of `length` samples (smoothstep, +-48 st range).
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "clamped 14-bit value"
)]
pub(crate) fn slide_bend(elapsed: i64, length: i64, delta: f32) -> u16 {
    let t = (elapsed as f64 / length.max(1) as f64).clamp(0.0, 1.0);
    let shaped = t * t * (3.0 - 2.0 * t);
    let bend = (8192.0 + shaped * f64::from(delta) * (8192.0 / f64::from(SLIDE_BEND_RANGE)))
        .round_ties_even();
    bend.clamp(0.0, 16_383.0) as u16
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "the core note id is an i32; legacy sub ids wrap the same way"
)]
fn core_note_id(sub_id: u64) -> i32 {
    sub_id as i32
}

#[allow(
    clippy::cast_sign_loss,
    reason = "render-clock times are non-negative; only used as an ordering key"
)]
fn time_key(t: i64) -> u64 {
    t as u64
}

impl MidiState {
    pub(crate) fn new(ledger: usize, slides: usize, queue: usize) -> Self {
        Self {
            ledger: vec![LedgerEntry::default(); ledger.max(1)].into_boxed_slice(),
            expr: vec![ExprState::default(); ledger.max(1)].into_boxed_slice(),
            slides: vec![SlideBend::default(); slides.max(1)].into_boxed_slice(),
            queue: Vec::with_capacity(queue.max(16)),
            seq: 0,
            zoned: [0; MAX_ZONED],
            zoned_len: 0,
        }
    }

    /// The next member-channel note announces its plug-in's MPE zone again (after a stop or
    /// a seek).
    pub(crate) fn forget_zones(&mut self) {
        self.zoned_len = 0;
    }

    /// Forgets everything without sending note-offs.
    pub(crate) fn reset(&mut self) {
        for e in self.ledger.iter_mut() {
            e.active = false;
        }
        for x in self.expr.iter_mut() {
            x.on = false;
        }
        for s in self.slides.iter_mut() {
            s.active = false;
        }
        self.queue.clear();
        self.seq = 0;
        self.zoned_len = 0;
    }

    pub(crate) fn held_notes(&self) -> usize {
        self.ledger.iter().filter(|e| e.active).count()
    }

    /// Some note is held, a slide runs or a note-off still waits for room.
    pub(crate) fn is_active(&self) -> bool {
        self.ledger.iter().any(|e| e.active)
            || self.slides.iter().any(|s| s.active)
            || !self.queue.is_empty()
    }

    /// Moves the held notes and slides of `pattern` from `from` here, their times moved by
    /// `shift` samples (the difference of the two render clocks). A note without a free slot
    /// stays behind and is counted. Real-time safe.
    pub(crate) fn take_pattern(
        &mut self,
        from: &mut Self,
        pattern: u8,
        shift: i64,
        stats: &mut PlayerStats,
    ) {
        let moved = |time: i64| {
            if time == NO_DUE {
                NO_DUE
            } else {
                time.saturating_add(shift)
            }
        };
        for (old, old_expr) in from.ledger.iter_mut().zip(from.expr.iter_mut()) {
            if !old.active || old.pattern != pattern {
                continue;
            }
            let Some(slot) = self.ledger.iter().position(|e| !e.active) else {
                stats.midi_dropped += 1;
                continue;
            };
            let mut entry = *old;
            entry.due = moved(entry.due);
            entry.start = moved(entry.start);
            entry.clip_due = moved(entry.clip_due);
            let mut expr = *old_expr;
            expr.init.start = moved(expr.init.start);
            expr.init.from = moved(expr.init.from);
            for (start, end) in &mut expr.init.glides {
                *start = moved(*start);
                *end = moved(*end);
            }
            expr.done = moved(expr.done);
            if let (Some(e), Some(x)) = (self.ledger.get_mut(slot), self.expr.get_mut(slot)) {
                *e = entry;
                *x = expr;
            }
            old.active = false;
            old_expr.on = false;
        }
        for old in from.slides.iter_mut() {
            if !old.active || old.pattern != pattern {
                continue;
            }
            if let Some(free) = self.slides.iter_mut().find(|s| !s.active) {
                *free = SlideBend {
                    start: moved(old.start),
                    rpn_at: moved(old.rpn_at),
                    ..*old
                };
            }
            old.active = false;
        }
        for &port in from.zoned.iter().take(from.zoned_len) {
            if !self.zoned[..self.zoned_len].contains(&port)
                && let Some(free) = self.zoned.get_mut(self.zoned_len)
            {
                *free = port;
                self.zoned_len += 1;
            }
        }
    }

    /// Bit `p` set for every pattern `p < 64` with a held note of `owner`.
    pub(crate) fn patterns_held_by(&self, owner: u64) -> u64 {
        self.ledger
            .iter()
            .filter(|e| e.active && e.owner == owner)
            .fold(0, |bits, e| bits | 1u64 << e.pattern.min(63))
    }

    /// Queues an event; `false` (and counted) when the queue is full.
    fn push(
        &mut self,
        frame: i64,
        key: OrderKey,
        port: u16,
        body: EventBody,
        stats: &mut PlayerStats,
    ) -> bool {
        if self.queue.len() == self.queue.capacity() {
            stats.midi_dropped += 1;
            return false;
        }
        let frame = u32::try_from(frame.max(0)).unwrap_or(u32::MAX);
        self.queue.push(Queued {
            frame,
            key,
            seq: self.seq,
            event: Event { frame, port, body },
        });
        self.seq = self.seq.wrapping_add(1);
        true
    }

    /// The note-off of an entry. With a full queue the entry stays, long overdue, so that the
    /// next chunk sends it.
    fn off(&mut self, index: usize, frame: i64, stats: &mut PlayerStats) {
        let e = self.ledger[index];
        let key = OrderKey {
            phase: PHASE_OFF,
            pattern: e.pattern,
            lane: e.lane,
            owner: e.owner,
            sub: e.sub_id,
            minor: 0,
        };
        let sent = self.push(
            frame,
            key,
            e.port,
            EventBody::NoteOff {
                channel: e.channel,
                key: e.key,
                velocity: 0.0,
                note_id: core_note_id(e.sub_id),
            },
            stats,
        );
        if !sent {
            let entry = &mut self.ledger[index];
            entry.due = OVERDUE;
            entry.open = false;
            return;
        }
        self.ledger[index].active = false;
        let x = self.expr[index];
        self.expr[index].on = false;
        let touched = if x.on { x.touched } else { 0 };
        if e.bend_reset && touched & 1 == 0 {
            self.push(
                frame,
                OrderKey { minor: 1, ..key },
                e.port,
                EventBody::PitchBend {
                    channel: e.channel,
                    value: up14(8192),
                },
                stats,
            );
        }
        // Only what the note moved goes back to neutral.
        for (slot, neutral) in NEUTRAL.into_iter().enumerate() {
            if touched & (1 << slot) != 0 {
                self.push(
                    frame,
                    OrderKey {
                        minor: 2 + u8::try_from(slot).unwrap_or(0),
                        ..key
                    },
                    e.port,
                    slot_body(e.channel, slot, neutral),
                    stats,
                );
            }
        }
    }

    /// The channel `1..=16` a note with member channel `member` gets on plug-in `port`, or 0
    /// when none is free: the channel a held note of the same lane and member already uses,
    /// else [`claim_member`] against the lanes' ordinary channels (`ordinary`, bit per
    /// 1-based channel) and every channel still held on the plug-in at `now` (notes whose
    /// note-off is due by then do not count, whether or not it has been sent yet).
    ///
    /// Lanes are walked one after the other inside a chunk, so a member note another lane
    /// starts earlier in the same chunk is not seen here: which channel two lanes' member
    /// notes get on a shared plug-in can depend on the chunk size (they never share one once
    /// both are held across a chunk border).
    pub(crate) fn claim(
        &self,
        port: u16,
        lane: (u64, u8, u32),
        member: u8,
        ordinary: u32,
        now: i64,
    ) -> u8 {
        let mut used = ordinary;
        for e in self
            .ledger
            .iter()
            .filter(|e| e.active && e.port == port && e.due > now)
        {
            if (e.owner, e.pattern, e.lane) == lane && e.member == member {
                return e.channel + 1;
            }
            used |= 1 << (e.channel.min(15) + 1);
        }
        claim_member(member, used)
    }

    /// Announces the lower MPE zone (channel 1 master, 15 members) on `port` once per run.
    fn zone(&mut self, port: u16, frame: i64, stats: &mut PlayerStats) {
        if self.zoned[..self.zoned_len].contains(&port) {
            return;
        }
        if let Some(slot) = self.zoned.get_mut(self.zoned_len) {
            *slot = port;
            self.zoned_len += 1;
        }
        for (minor, (cc, v)) in [(101u8, 0u8), (100, 6), (6, 15), (101, 127), (100, 127)]
            .into_iter()
            .enumerate()
        {
            self.push(
                frame,
                OrderKey {
                    phase: PHASE_CTRL,
                    pattern: 0,
                    lane: 0,
                    owner: 0,
                    sub: 0,
                    minor: u8::try_from(minor).unwrap_or(0),
                },
                port,
                EventBody::ControlChange {
                    channel: 0,
                    controller: cc,
                    value: up7(v),
                },
                stats,
            );
        }
    }

    /// Note-offs at their due frames for entries of `(pattern, lane)` due at or before `until`.
    pub(crate) fn release_due_lane(
        &mut self,
        pattern: u8,
        lane: u32,
        until: i64,
        r0: i64,
        stats: &mut PlayerStats,
    ) {
        for i in 0..self.ledger.len() {
            let e = &self.ledger[i];
            if e.active && e.pattern == pattern && e.lane == lane && e.due <= until {
                let frame = e.due - r0;
                self.off(i, frame, stats);
            }
        }
    }

    /// Note-offs for every entry due before `r_end`.
    pub(crate) fn release_due(&mut self, r_end: i64, r0: i64, stats: &mut PlayerStats) {
        for i in 0..self.ledger.len() {
            let e = &self.ledger[i];
            if e.active && e.due < r_end {
                let frame = e.due - r0;
                self.off(i, frame, stats);
            }
        }
    }

    /// Applies an edit of the pattern set to the held notes: `edit` decides per entry whether
    /// it goes on, ends at `frame` or gets a new due.
    pub(crate) fn edit_held(
        &mut self,
        frame: i64,
        stats: &mut PlayerStats,
        mut edit: impl FnMut(&LedgerEntry) -> HeldEdit,
    ) {
        for i in 0..self.ledger.len() {
            // An overdue note has ended; no edit brings it back.
            if !self.ledger[i].active || self.ledger[i].due < OVERDUE / 2 {
                continue;
            }
            match edit(&self.ledger[i]) {
                HeldEdit::Keep => {}
                HeldEdit::Release => self.off(i, frame, stats),
                HeldEdit::Due(due) => {
                    let e = &mut self.ledger[i];
                    e.due = due;
                    e.open = false;
                }
            }
        }
    }

    /// Immediate note-offs at `frame` for entries matching `pred`.
    pub(crate) fn release_where(
        &mut self,
        frame: i64,
        stats: &mut PlayerStats,
        pred: impl Fn(&LedgerEntry) -> bool,
    ) {
        for i in 0..self.ledger.len() {
            if self.ledger[i].active && pred(&self.ledger[i]) {
                self.off(i, frame, stats);
            }
        }
    }

    /// Stops slides matching `pred` (no further bends).
    pub(crate) fn stop_slides(&mut self, pred: impl Fn(&SlideBend) -> bool) {
        for s in self.slides.iter_mut() {
            if s.active && pred(s) {
                s.active = false;
            }
        }
    }

    /// Re-keys the held source note of an incoming legato to its target; `true` when
    /// the target's note-on is suppressed.
    #[allow(clippy::too_many_arguments, reason = "plain note fields")]
    pub(crate) fn legato_rekey(
        &mut self,
        owner: u64,
        pattern: u8,
        lane: u32,
        from: u32,
        target: LegatoTarget,
        bend_reset: bool,
        expr: Option<(ExprInit, u8)>,
        scale: &LaneSnapshot,
    ) -> bool {
        let from_sub = u64::from(from) * 100;
        if let Some(i) = self.ledger.iter().position(|e| {
            e.active
                && e.owner == owner
                && e.pattern == pattern
                && e.lane == lane
                && e.sub_id == from_sub
        }) {
            let e = &mut self.ledger[i];
            e.note_id = target.note_id;
            e.sub_id = target.sub_id;
            e.due = target.due;
            e.open = target.open;
            e.bend_reset = bend_reset;
            // The entry sounds the source key for the target note: an edit only checks that
            // the target is still there.
            e.beat = f64::NAN;
            e.start = target.start;
            e.per_beat = target.per_beat;
            // The voice keeps its key and its channel: the target's expression continues
            // on it, shifted by the distance from the held key.
            let x = &mut self.expr[i];
            if x.on
                && let Some((init, key)) = expr
            {
                x.init = ExprInit {
                    offset: f32::from(key) - f32::from(e.key) + scale.key_shift(i32::from(key))
                        - scale.key_shift(i32::from(e.key)),
                    ..init
                };
                x.glide_last = [UNSENT; MAX_GLIDES];
            }
            true
        } else {
            false
        }
    }

    /// Starts a note unless its sub-note is already held; drops it when the ledger is full.
    pub(crate) fn note_on(
        &mut self,
        entry: LedgerEntry,
        velocity: f32,
        frame: i64,
        stats: &mut PlayerStats,
    ) {
        self.start(entry, velocity, frame, None, stats);
    }

    /// [`note_on`](Self::note_on) of a note on a member channel (`entry.channel`): the zone
    /// announcement if it is due, the channel's bend range and neutral controllers, the
    /// curve's value at the note start (`seed`), then the note-on.
    pub(crate) fn note_on_member(
        &mut self,
        entry: LedgerEntry,
        velocity: f32,
        frame: i64,
        expr: (ExprInit, Option<(ExprTarget, f32)>),
        stats: &mut PlayerStats,
    ) {
        self.start(entry, velocity, frame, Some(expr), stats);
    }

    fn start(
        &mut self,
        entry: LedgerEntry,
        velocity: f32,
        frame: i64,
        expr: Option<(ExprInit, Option<(ExprTarget, f32)>)>,
        stats: &mut PlayerStats,
    ) {
        if self.ledger.iter().any(|e| {
            e.active
                && e.owner == entry.owner
                && e.pattern == entry.pattern
                && e.lane == entry.lane
                && e.sub_id == entry.sub_id
        }) {
            return;
        }
        let Some(index) = self.ledger.iter().position(|e| !e.active) else {
            stats.ledger_full += 1;
            return;
        };
        self.ledger[index] = LedgerEntry {
            active: true,
            ..entry
        };
        self.expr[index] = ExprState::default();
        let on_key = OrderKey {
            phase: PHASE_ON,
            pattern: entry.pattern,
            lane: entry.lane,
            owner: entry.owner,
            sub: entry.sub_id,
            minor: 0,
        };
        if let Some((init, seed)) = expr {
            self.zone(entry.port, frame, stats);
            let key = OrderKey {
                phase: PHASE_CTRL,
                ..on_key
            };
            let range = u8::try_from(MEMBER_BEND_RANGE).unwrap_or(48);
            // The bend range first: without it most plug-ins read the wheel as +-2.
            let setup = [
                (101u8, 0u8),
                (100, 0),
                (6, range),
                (38, 0),
                (101, 127),
                (100, 127),
            ]
            .map(|(controller, v)| EventBody::ControlChange {
                channel: entry.channel,
                controller,
                value: up7(v),
            })
            .into_iter()
            .chain([0, 1, 2, 4, 3].map(|slot| slot_body(entry.channel, slot, NEUTRAL[slot])));
            for (minor, body) in setup.enumerate() {
                self.push(
                    frame,
                    OrderKey {
                        minor: u8::try_from(minor).unwrap_or(0),
                        ..key
                    },
                    entry.port,
                    body,
                    stats,
                );
            }
            let mut state = ExprState {
                on: true,
                init,
                done: init.from,
                ..ExprState::default()
            };
            if let Some((target, value)) = seed {
                let slot = slot_of(target);
                let wire = if slot == 0 {
                    seed_bend(value)
                } else {
                    seed_controller(value)
                };
                state.last[slot] = wire;
                state.touched |= 1 << slot;
                self.push(
                    frame,
                    OrderKey { minor: 11, ..key },
                    entry.port,
                    slot_body(entry.channel, slot, wire),
                    stats,
                );
            }
            self.expr[index] = state;
        }
        self.push(
            frame,
            on_key,
            entry.port,
            EventBody::NoteOn {
                channel: entry.channel,
                key: entry.key,
                velocity,
                note_id: core_note_id(entry.sub_id),
                tuning: 0.0,
            },
            stats,
        );
    }

    /// Curve, vibrato and glide values of the member-channel notes `(pattern, lane)` holds,
    /// at every 32nd sample from each note's start, from where the last call stopped up to
    /// `span.1` (`span.0` is the chunk start). Call it before anything that ends or re-keys a
    /// note at `span.1`, so the stream does not depend on how the timeline is cut into chunks.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::too_many_lines,
        reason = "sample counts far below 2^52; curve times in float like the curves"
    )]
    pub(crate) fn emit_expression(
        &mut self,
        pattern: u8,
        lane_index: u32,
        lane: &LaneSnapshot,
        span: (i64, i64),
        sample_rate: f64,
        stats: &mut PlayerStats,
    ) {
        let (r0, r_end) = span;
        for i in 0..self.ledger.len() {
            let e = self.ledger[i];
            let mut x = self.expr[i];
            if !(e.active && x.on && e.pattern == pattern && e.lane == lane_index) {
                continue;
            }
            let Some(info) = lane.note(e.note_id) else {
                continue;
            };
            let init = x.init;
            let length = init.length.max(1);
            let note_seconds = length as f64 / sample_rate;
            let until = r_end.min(e.due);
            let key = OrderKey {
                phase: PHASE_CTRL,
                pattern,
                lane: lane_index,
                owner: e.owner,
                sub: e.sub_id,
                minor: 0,
            };
            // The value at the onset went out with the note-on.
            let from = r0.max(init.start + 1).max(x.done);
            let mut j =
                (from - init.start + SLIDE_BEND_INTERVAL - 1).div_euclid(SLIDE_BEND_INTERVAL);
            loop {
                let elapsed = j * SLIDE_BEND_INTERVAL;
                let at = init.start + elapsed;
                if at >= until {
                    break;
                }
                j += 1;
                let frame = at - r0;
                let vibrato = |x: &ExprState| {
                    info.vibrato.as_ref().map_or(0.0, |v| {
                        v.semitones_at(
                            elapsed as f64 / sample_rate,
                            note_seconds,
                            x.init.seconds_per_beat,
                        )
                    })
                };
                // What the curve drives here: the target of the point it is at, else the note's
                // own.
                let t = elapsed as f64 / length as f64;
                let target = info
                    .curve
                    .as_ref()
                    .and_then(|curve| curve.target_at(t))
                    .unwrap_or(info.target);
                let pitch_curve = info.curve.is_some() && target == ExprTarget::Pitch;
                let mut sends: [Option<(usize, i32, i32, u8)>; 2 + MAX_GLIDES] =
                    [None; 2 + MAX_GLIDES];
                if elapsed < length
                    && let Some(curve) = &info.curve
                {
                    let value = curve.value_at(t);
                    let slot = slot_of(target);
                    sends[0] = Some(if slot == 0 {
                        (0, curve_bend(value, init.offset, vibrato(&x)), 16, 20)
                    } else {
                        (slot, curve_controller(value), 1, 20)
                    });
                }
                if !pitch_curve && info.vibrato.is_some() && elapsed < init.vibrato_end {
                    sends[1] = Some((0, vibrato_bend(vibrato(&x) + init.offset), 2, 21));
                }
                for (slot, (value, threshold, minor)) in sends[..2]
                    .iter()
                    .flatten()
                    .map(|&(slot, value, threshold, minor)| (slot, (value, threshold, minor)))
                {
                    if x.last[slot] == UNSENT || (value - x.last[slot]).abs() >= threshold {
                        x.last[slot] = value;
                        x.touched |= 1 << slot;
                        self.push(
                            frame,
                            OrderKey { minor, ..key },
                            e.port,
                            slot_body(e.channel, slot, value),
                            stats,
                        );
                    }
                }
                for (g, window) in info.glides.iter().take(MAX_GLIDES).enumerate() {
                    let (start, end) = init.glides[g];
                    if end <= start || at < start || at >= end {
                        continue;
                    }
                    let t = (at - start) as f64 / (end - start) as f64;
                    let progress = transition_shape(&window.shape, t as f32);
                    let slot = slot_of(window.target);
                    let (value, threshold) = if slot == 0 {
                        (glide_bend(progress, window.semitones, window.amount), 16)
                    } else {
                        (glide_controller(progress, window.amount), 1)
                    };
                    if x.glide_last[g] == UNSENT || (value - x.glide_last[g]).abs() >= threshold {
                        x.glide_last[g] = value;
                        x.touched |= 1 << slot;
                        self.push(
                            frame,
                            OrderKey {
                                minor: 30 + u8::try_from(g).unwrap_or(0),
                                ..key
                            },
                            e.port,
                            slot_body(e.channel, slot, value),
                            stats,
                        );
                    }
                }
            }
            x.done = x.done.max(until);
            self.expr[i] = x;
        }
    }

    /// Registers a native slide; bends are emitted by [`MidiState::emit_slides`].
    pub(crate) fn start_slide(&mut self, slide: SlideBend, stats: &mut PlayerStats) {
        match self.slides.iter_mut().find(|s| !s.active) {
            Some(s) => {
                *s = SlideBend {
                    active: true,
                    ..slide
                };
            }
            None => stats.slides_dropped += 1,
        }
    }

    /// Range RPN and pitch bends of all slides inside `[r0, r_end)`.
    pub(crate) fn emit_slides(&mut self, r0: i64, r_end: i64, stats: &mut PlayerStats) {
        for i in 0..self.slides.len() {
            let s = self.slides[i];
            if !s.active {
                continue;
            }
            let key = OrderKey {
                phase: PHASE_CTRL,
                pattern: s.pattern,
                lane: s.lane,
                owner: s.owner,
                sub: time_key(s.start),
                minor: 0,
            };
            if s.rpn_at >= r0 && s.rpn_at < r_end {
                let f = s.rpn_at - r0;
                for (minor, (cc, v)) in [
                    (101u8, 0u8),
                    (100, 0),
                    (6, 48),
                    (38, 0),
                    (101, 127),
                    (100, 127),
                ]
                .into_iter()
                .enumerate()
                {
                    self.push(
                        f,
                        OrderKey {
                            minor: u8::try_from(minor).unwrap_or(0),
                            ..key
                        },
                        s.port,
                        EventBody::ControlChange {
                            channel: s.channel,
                            controller: cc,
                            value: up7(v),
                        },
                        stats,
                    );
                }
                // A chased slide sets the wheel to its current value at once.
                let elapsed = s.rpn_at - s.start;
                if elapsed > 0 && (elapsed % SLIDE_BEND_INTERVAL != 0 || elapsed >= s.length) {
                    self.push(
                        f,
                        OrderKey { minor: 6, ..key },
                        s.port,
                        EventBody::PitchBend {
                            channel: s.channel,
                            value: up14(slide_bend(elapsed.min(s.length), s.length, s.delta)),
                        },
                        stats,
                    );
                }
                if elapsed >= s.length {
                    self.slides[i].active = false;
                    continue;
                }
            }
            // Bends at start + 32 j, not before the RPN.
            let from = r0.max(s.rpn_at);
            let mut j = (from - s.start + SLIDE_BEND_INTERVAL - 1).div_euclid(SLIDE_BEND_INTERVAL);
            loop {
                let elapsed = j * SLIDE_BEND_INTERVAL;
                let t = s.start + elapsed;
                if elapsed >= s.length || t >= r_end {
                    break;
                }
                self.push(
                    t - r0,
                    OrderKey { minor: 7, ..key },
                    s.port,
                    EventBody::PitchBend {
                        channel: s.channel,
                        value: up14(slide_bend(elapsed, s.length, s.delta)),
                    },
                    stats,
                );
                j += 1;
            }
            let last = s.start + (s.length - 1).max(0) / SLIDE_BEND_INTERVAL * SLIDE_BEND_INTERVAL;
            if last < r_end {
                self.slides[i].active = false;
            }
        }
    }

    /// Sorts the queued events canonically and appends them to `out` with `frame_offset` added.
    /// Note-offs go first when `out` lacks room.
    pub(crate) fn flush(
        &mut self,
        out: &mut EventBuffer,
        frame_offset: usize,
        stats: &mut PlayerStats,
    ) {
        if self.queue.is_empty() {
            return;
        }
        self.queue.sort_unstable_by_key(|q| (q.frame, q.key, q.seq));
        let offset = u32::try_from(frame_offset).unwrap_or(u32::MAX);
        let was_empty = out.is_empty();
        let room = out.capacity() - out.len();
        let fits = room >= self.queue.len();
        for pass in [true, false] {
            if fits && !pass {
                continue;
            }
            self.queue.retain_mut(|q| {
                if !fits && (q.key.phase == PHASE_OFF) != pass {
                    return true;
                }
                let mut e = q.event;
                e.frame = q.frame.saturating_add(offset);
                if out.push(e).is_ok() {
                    return false;
                }
                stats.midi_dropped += 1;
                // A note-off without room is the first thing of the next chunk.
                q.frame = 0;
                matches!(e.body, EventBody::NoteOff { .. })
            });
        }
        if !fits || !was_empty {
            out.sort_by_frame();
        }
        if self.queue.is_empty() {
            self.seq = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn d18_slide_bend_midpoint() {
        assert_eq!(slide_bend(6000, 12_000, 12.0), 9216);
        assert_eq!(slide_bend(0, 12_000, 12.0), 8192);
        assert_eq!(slide_bend(12_000, 12_000, 12.0), 10_240);
    }

    #[test]
    fn b27_velocity_never_zero() {
        assert!((note_velocity(100.0, 100.0) - 79.0 / 127.0).abs() < 1e-6);
        assert!((note_velocity(1.0, 1.0) - 1.0 / 127.0).abs() < 1e-6);
    }

    #[test]
    fn t17_off_before_on_at_equal_frames() {
        let mut m = MidiState::new(8, 4, 64);
        let mut stats = PlayerStats::default();
        let entry = LedgerEntry {
            owner: 1,
            sub_id: 100,
            note_id: 1,
            key: 60,
            due: 50,
            ..LedgerEntry::default()
        };
        m.note_on(entry, 0.5, 0, &mut stats);
        // The same note restarts exactly when it ends.
        m.release_due_lane(0, 0, 50, 0, &mut stats);
        m.note_on(LedgerEntry { due: 100, ..entry }, 0.5, 50, &mut stats);
        let mut out = EventBuffer::with_capacity(16);
        m.flush(&mut out, 0, &mut stats);
        let ev = out.as_slice();
        assert_eq!(ev.len(), 3);
        assert!(matches!(ev[1].body, EventBody::NoteOff { .. }) && ev[1].frame == 50);
        assert!(matches!(ev[2].body, EventBody::NoteOn { .. }) && ev[2].frame == 50);
    }

    #[test]
    fn full_output_keeps_note_offs() {
        let mut m = MidiState::new(8, 4, 64);
        let mut stats = PlayerStats::default();
        for k in 0..4u64 {
            let e = LedgerEntry {
                owner: 1,
                sub_id: 100 + k,
                key: 60,
                due: 10,
                ..LedgerEntry::default()
            };
            m.note_on(e, 0.5, 0, &mut stats);
        }
        m.flush(&mut EventBuffer::with_capacity(16), 0, &mut stats);
        m.release_due(20, 0, &mut stats);
        m.note_on(
            LedgerEntry {
                owner: 2,
                sub_id: 1,
                due: 50,
                ..LedgerEntry::default()
            },
            0.5,
            5,
            &mut stats,
        );
        let mut out = EventBuffer::with_capacity(4);
        m.flush(&mut out, 0, &mut stats);
        assert_eq!(out.len(), 4);
        assert!(
            out.as_slice()
                .iter()
                .all(|e| matches!(e.body, EventBody::NoteOff { .. }))
        );
        assert_eq!(stats.midi_dropped, 1);
    }

    /// Every note-on gets exactly one note-off, also when the queue or the output has no room
    /// for it in the chunk the note ends in.
    #[test]
    fn a_note_off_without_room_comes_with_the_next_chunk() {
        for (queue, output) in [(16, 32), (64, 3)] {
            let mut m = MidiState::new(24, 4, queue);
            let mut stats = PlayerStats::default();
            let mut offs = Vec::new();
            let mut take = |m: &mut MidiState, stats: &mut PlayerStats| {
                let mut out = EventBuffer::with_capacity(output);
                m.flush(&mut out, 0, stats);
                offs.extend(out.as_slice().iter().filter_map(|e| match e.body {
                    EventBody::NoteOff { key, .. } => Some(key),
                    _ => None,
                }));
            };
            for key in 60..84u8 {
                m.note_on(
                    LedgerEntry {
                        owner: 1,
                        sub_id: u64::from(key),
                        key,
                        due: 100,
                        ..LedgerEntry::default()
                    },
                    0.5,
                    0,
                    &mut stats,
                );
                take(&mut m, &mut stats);
            }
            for chunk in 0..9 {
                let start = 64 * (chunk + 1);
                m.release_due(start + 64, start, &mut stats);
                take(&mut m, &mut stats);
            }
            assert!(!m.is_active(), "queue {queue}, output {output}");
            offs.sort_unstable();
            let expected: Vec<u8> = (60..84).collect();
            assert_eq!(offs, expected, "queue {queue}, output {output}");
        }
    }

    /// 1.x (MPE destination broker): on one plug-in, a second
    /// pattern holding member 2 gets another channel; a claim of the pattern that holds the
    /// channel gets it back, also in a later callback; another plug-in is not coupled (it
    /// gets channel 2 too); a new pattern never takes a held channel or the reserved drum
    /// channel, and when the members run out the claim is 0 instead of a stolen channel.
    #[test]
    fn member_channels_are_held_per_pattern_and_never_shared_on_one_plug_in() {
        let mut m = MidiState::new(32, 4, 256);
        let mut stats = PlayerStats::default();
        // Legacy channel 10 is a lane's ordinary channel on plug-in 5.
        let ordinary = 1u32 << 10;
        let mut hold = |m: &mut MidiState, owner: u64, pattern: u8, channel: u8| {
            m.note_on(
                LedgerEntry {
                    owner,
                    pattern,
                    sub_id: 100 + u64::from(pattern),
                    note_id: 1,
                    key: 60,
                    port: 5,
                    channel: channel - 1,
                    member: 2,
                    due: 10_000,
                    ..LedgerEntry::default()
                },
                0.5,
                0,
                &mut stats,
            );
        };
        let first = m.claim(5, (1, 0, 0), 2, ordinary, 0);
        assert_eq!(first, 2);
        hold(&mut m, 1, 0, first);
        let overlapping = m.claim(5, (2, 1, 0), 2, ordinary, 0);
        assert!(overlapping > 0 && overlapping != first, "{overlapping}");
        hold(&mut m, 2, 1, overlapping);
        // Within the pattern its channel stays; another plug-in is independent.
        assert_eq!(m.claim(5, (1, 0, 0), 2, ordinary, 0), first);
        assert_eq!(m.claim(6, (1, 0, 0), 2, ordinary, 0), 2);
        // A later callback: the held voice keeps its channel.
        assert_eq!(m.claim(5, (2, 1, 0), 2, ordinary, 5_000), overlapping);
        // New patterns take what is free, never a held channel or channel 10.
        let mut members = 2;
        for pattern in 2..30u8 {
            let member = m.claim(5, (u64::from(pattern) + 1, pattern, 0), 2, ordinary, 0);
            if member > 0 {
                assert!(
                    member != first && member != overlapping && member != 10 && member != 1,
                    "pattern {pattern} got {member}"
                );
                members += 1;
                hold(&mut m, u64::from(pattern) + 1, pattern, member);
            }
        }
        assert_eq!(members, 14);
        assert_eq!(m.claim(5, (40, 31, 0), 2, ordinary, 0), 0);
        assert_eq!(stats.ledger_full, 0);
    }

    /// 1.x (expression state cache): equal note ids in a copied
    /// pattern, another song clip of the pattern and a copied lane are separate held notes,
    /// each with its own expression state; the same note again is not a second one; a full
    /// ledger refuses a new note instead of overwriting a held one; and releasing one pattern's
    /// notes leaves the others held.
    #[test]
    fn equal_note_ids_of_copied_patterns_and_lanes_stay_apart_and_a_full_ledger_steals_nothing() {
        let mut m = MidiState::new(4, 4, 256);
        let mut stats = PlayerStats::default();
        let held = |owner: u64, pattern: u8, lane: u32| LedgerEntry {
            owner,
            pattern,
            lane,
            sub_id: 100,
            note_id: 1,
            key: 60,
            port: 5,
            due: 10_000,
            ..LedgerEntry::default()
        };
        let four = [(1, 0, 0), (2, 0, 0), (1, 1, 0), (1, 0, 1)];
        for (owner, pattern, lane) in four {
            m.note_on(held(owner, pattern, lane), 0.5, 0, &mut stats);
        }
        assert_eq!(m.held_notes(), 4);
        // The same note of the same clip, pattern and lane is not held twice.
        m.note_on(held(1, 0, 0), 0.5, 10, &mut stats);
        assert_eq!(m.held_notes(), 4);
        assert_eq!(stats.ledger_full, 0);
        // Full: a fifth note is counted and refused; every held note keeps its slot.
        m.note_on(held(3, 0, 0), 0.5, 20, &mut stats);
        assert_eq!(stats.ledger_full, 1);
        let slots: Vec<(u64, u8, u32)> = m
            .ledger
            .iter()
            .filter(|e| e.active)
            .map(|e| (e.owner, e.pattern, e.lane))
            .collect();
        assert_eq!(slots, four);
        // Clearing pattern 1 of clip 1 leaves its pattern 0 and clip 2 held.
        m.release_where(30, &mut stats, |e| e.owner == 1 && e.pattern == 1);
        assert_eq!(m.held_notes(), 3);
        assert_eq!(m.patterns_held_by(1), 0b1);
        assert_eq!(m.patterns_held_by(2), 0b1);
    }
}
