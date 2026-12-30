//! Per-unit realtime state and the note units (Transpose, Scale, Chord, Velocity, Humanize).
//!
//! Everything here runs on the audio thread: fixed arrays and pre-sized lists, no allocation
//! after construction. Channel and note values index tables after masking (`& 15`, `& 127`).

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    reason = "MIDI note arithmetic in i32/i64 with explicit clamps, like the legacy chain"
)]

use super::spec::{NUM_PARAMS, chord_intervals, scale_mask};

/// Maximum note events per unit stage and block.
pub const MAX_EVENTS: usize = 1024;
/// Maximum delayed note events a unit keeps for later blocks.
pub const MAX_PENDING: usize = 512;
/// Most outputs one input note can map to (the played note plus four chord tones).
pub(crate) const MAX_MAPPED: usize = 5;
/// Most keys an arpeggiator holds.
pub(crate) const MAX_HELD: usize = 32;

/// A note event in chain time (absolute sample position).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct NoteEvent {
    /// Absolute chain sample.
    pub time: i64,
    /// Channel 0..=15.
    pub channel: u8,
    /// Note 0..=127.
    pub note: u8,
    /// Velocity 1..=127, 0 = note-off.
    pub velocity: u8,
}

impl NoteEvent {
    pub(crate) const fn is_on(&self) -> bool {
        self.velocity > 0
    }
}

pub(crate) fn ch(c: u8) -> usize {
    usize::from(c & 15)
}

pub(crate) fn key(n: u8) -> usize {
    usize::from(n & 127)
}

/// Nearest integer, halves to even (the legacy rounding of this value).
pub(crate) fn round_half_even(x: f32) -> i32 {
    x.round_ties_even() as i32
}

/// A pre-sized note list. Adding past its capacity drops the event (legacy behaviour).
#[derive(Debug)]
pub(crate) struct EventList {
    items: Vec<NoteEvent>,
}

impl EventList {
    /// Allocates room for `capacity` events (control thread).
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            items: Vec::with_capacity(capacity),
        }
    }

    pub(crate) fn clear(&mut self) {
        self.items.clear();
    }

    pub(crate) fn add(&mut self, e: NoteEvent) {
        if self.items.len() < self.items.capacity() {
            self.items.push(e);
        }
    }

    pub(crate) fn as_slice(&self) -> &[NoteEvent] {
        &self.items
    }

    /// Stable sort by time; note-offs before note-ons at the same time.
    pub(crate) fn sort(&mut self) {
        let items = self.items.as_mut_slice();
        for i in 1..items.len() {
            let e = items[i];
            let mut j = i;
            while j > 0 {
                let prev = items[j - 1];
                if prev.time > e.time || (prev.time == e.time && prev.is_on() && !e.is_on()) {
                    items[j] = prev;
                    j -= 1;
                } else {
                    break;
                }
            }
            items[j] = e;
        }
    }
}

/// An arpeggiator key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Held {
    pub channel: u8,
    pub note: u8,
    pub velocity: u8,
    pub order: u32,
}

/// Realtime state of one unit slot.
#[derive(Debug)]
pub(crate) struct UnitState {
    /// What each held input note became (up to five outputs, -1 = unused).
    pub map: [[[i8; MAX_MAPPED]; 128]; 16],
    /// Humanize delay given to each held note (its off keeps it).
    pub delay: [[i32; 128]; 16],
    /// Events scheduled at or after the end of the block they were made in.
    pub pending: Vec<NoteEvent>,
    // Arpeggiator.
    pub held: [Held; MAX_HELD],
    pub held_count: usize,
    pub step: i64,
    pub order_counter: u32,
    /// Latch: the next note-on starts a new set.
    pub latch_armed: bool,
    pub next_free_step: i64,
    pub last_step_ppq: f64,
    /// First and end beat of the last block that played on the song grid (-1 = none).
    pub last_block: (f64, f64),
    /// xorshift32 state (see [`UnitState::next`]).
    pub random: u32,
}

/// Seed of every unit's random generator (legacy value; never reseeded on reset).
pub const RANDOM_SEED: u32 = 0x9E37_79B9;

impl UnitState {
    /// A cleared state with its pending list allocated (control thread).
    pub(crate) fn new() -> Self {
        Self {
            map: [[[-1; MAX_MAPPED]; 128]; 16],
            delay: [[0; 128]; 16],
            pending: Vec::with_capacity(MAX_PENDING),
            held: [Held::default(); MAX_HELD],
            held_count: 0,
            step: 0,
            order_counter: 0,
            latch_armed: false,
            next_free_step: -1,
            last_step_ppq: -1.0,
            last_block: (-1.0, -1.0),
            random: RANDOM_SEED,
        }
    }

    pub(crate) fn clear_maps(&mut self) {
        for c in &mut self.map {
            for n in c.iter_mut() {
                *n = [-1; MAX_MAPPED];
            }
        }
        for c in &mut self.delay {
            c.fill(0);
        }
    }

    /// Legacy xorshift32 (13, 17, 5): bit-equal random sequences with the old chain.
    pub(crate) fn next(&mut self) -> u32 {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 17;
        self.random ^= self.random << 5;
        self.random
    }

    /// Adds `e` to `out` when it falls inside the block, else keeps it for a later block. A full
    /// queue drops note-ons but never a note-off (it is sent at the end of this block).
    pub(crate) fn schedule(&mut self, out: &mut EventList, e: NoteEvent, block_end: i64) {
        if e.time < block_end {
            out.add(e);
        } else if self.pending.len() < self.pending.capacity() {
            self.pending.push(e);
        } else if !e.is_on() {
            out.add(NoteEvent {
                time: block_end - 1,
                ..e
            });
        }
    }

    /// Moves pending events due before `block_end` to `out`.
    pub(crate) fn flush_pending(&mut self, out: &mut EventList, block_end: i64) {
        let mut keep = 0;
        for i in 0..self.pending.len() {
            let e = self.pending[i];
            if e.time < block_end {
                out.add(e);
            } else {
                self.pending[keep] = e;
                keep += 1;
            }
        }
        self.pending.truncate(keep);
    }

    /// Maps a note to one or more shifted notes, remembering the result for its note-off.
    /// Notes `k > 0` are strummed `k * strum` samples later and get `added_velocity` percent of
    /// the played velocity.
    pub(crate) fn mapped(
        &mut self,
        out: &mut EventList,
        e: NoteEvent,
        shifts: &[i32],
        strum: i32,
        added_velocity: i32,
        block_end: i64,
    ) {
        let slot = self.map[ch(e.channel)][key(e.note)];
        if !e.is_on() {
            if slot[0] < 0 {
                // A key pressed before this unit existed: release it as is.
                out.add(e);
                return;
            }
            for (k, &note) in slot.iter().enumerate() {
                if note < 0 {
                    break;
                }
                let off = NoteEvent {
                    note: note as u8,
                    time: e.time + k as i64 * i64::from(strum),
                    ..e
                };
                self.schedule(out, off, block_end);
            }
            self.map[ch(e.channel)][key(e.note)] = [-1; MAX_MAPPED];
            return;
        }
        if slot[0] >= 0 {
            // Retrigger of a held key: end what it started first.
            for &note in &slot {
                if note < 0 {
                    break;
                }
                out.add(NoteEvent {
                    note: note as u8,
                    velocity: 0,
                    ..e
                });
            }
        }
        let mut written = [-1i8; MAX_MAPPED];
        let mut count = 0usize;
        for (k, shift) in shifts.iter().enumerate() {
            if count >= MAX_MAPPED {
                break;
            }
            let note = i32::from(e.note) + shift;
            if !(0..=127).contains(&note) {
                continue;
            }
            let velocity = if k > 0 {
                (i32::from(e.velocity) * added_velocity / 100).clamp(1, 127) as u8
            } else {
                e.velocity
            };
            let on = NoteEvent {
                note: note as u8,
                time: e.time + count as i64 * i64::from(strum),
                velocity,
                ..e
            };
            written[count] = note as i8;
            count += 1;
            self.schedule(out, on, block_end);
        }
        self.map[ch(e.channel)][key(e.note)] = written;
    }
}

/// Block-wide values every unit needs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BlockCtx {
    /// Chain sample of the block's first frame.
    pub clock: i64,
    /// Frames in the block.
    pub frames: i64,
    pub sample_rate: f64,
}

impl BlockCtx {
    pub(crate) const fn end(&self) -> i64 {
        self.clock + self.frames
    }
}

type Params = [f32; NUM_PARAMS];

fn ip(p: &Params, i: usize) -> i32 {
    round_half_even(p[i % NUM_PARAMS])
}

/// Transpose: `p0` semitones + 12 * `p1` octaves.
pub(crate) fn transpose(
    s: &mut UnitState,
    p: &Params,
    input: &[NoteEvent],
    out: &mut EventList,
    ctx: &BlockCtx,
) {
    let shift = [ip(p, 0) + 12 * ip(p, 1)];
    for &e in input {
        s.mapped(out, e, &shift, 0, 100, ctx.end());
    }
}

/// Scale: root `p0`, scale `p1`, mode `p2` (Nearest, Up, Down, Filter).
pub(crate) fn scale(
    s: &mut UnitState,
    p: &Params,
    input: &[NoteEvent],
    out: &mut EventList,
    ctx: &BlockCtx,
) {
    let root = ip(p, 0);
    let mode = ip(p, 2);
    let mask = scale_mask(ip(p, 1));
    let in_scale = |degree: i32| (mask >> degree.rem_euclid(12)) & 1 != 0;
    for &e in input {
        if !e.is_on() {
            s.mapped(out, e, &[], 0, 100, ctx.end());
            continue;
        }
        let degree = (i32::from(e.note) - root).rem_euclid(12);
        let mut shift = 0;
        if !in_scale(degree) {
            if mode == 3 {
                continue; // filter: out-of-scale notes are dropped (their off finds no map)
            }
            let mut up = 1;
            let mut down = 1;
            while up < 12 && !in_scale(degree + up) {
                up += 1;
            }
            while down < 12 && !in_scale(degree - down + 12) {
                down += 1;
            }
            shift = match mode {
                1 => up,
                2 => -down,
                _ if up <= down => up,
                _ => -down,
            };
        }
        s.mapped(out, e, &[shift], 0, 100, ctx.end());
    }
}

/// Chord: chord `p0`, inversion `p1`, strum `p2` ms, added velocity `p3` %.
pub(crate) fn chord(
    s: &mut UnitState,
    p: &Params,
    input: &[NoteEvent],
    out: &mut EventList,
    ctx: &BlockCtx,
) {
    let (extra, count) = chord_intervals(ip(p, 0));
    let mut intervals = [0i32; MAX_MAPPED];
    intervals[1..=count].copy_from_slice(&extra[..count]);
    let inversion = ip(p, 1).clamp(0, count as i32) as usize;
    for interval in intervals.iter_mut().take(inversion) {
        *interval += 12; // lowest notes move up an octave
    }
    let strum = (p[2] * 0.001 * ctx.sample_rate as f32) as i32;
    let added = ip(p, 3);
    for &e in input {
        s.mapped(out, e, &intervals[..=count], strum, added, ctx.end());
    }
}

/// Velocity: gain `p0` %, offset `p1`, range `p2..p3`, random `p4`, fixed `p5` (0 = off).
pub(crate) fn velocity(s: &mut UnitState, p: &Params, input: &[NoteEvent], out: &mut EventList) {
    let gain = p[0] * 0.01;
    let offset = ip(p, 1);
    let lo = ip(p, 2);
    let hi = lo.max(ip(p, 3));
    let random = ip(p, 4);
    let fixed = ip(p, 5);
    for &e in input {
        let mut e = e;
        if e.is_on() {
            let mut v = if fixed > 0 {
                fixed
            } else {
                round_half_even(f32::from(e.velocity) * gain) + offset
            };
            if random > 0 {
                v += (s.next() % (2 * random + 1) as u32) as i32 - random;
            }
            e.velocity = v.clamp(1, 127).clamp(lo, hi) as u8;
        }
        out.add(e);
    }
}

/// Humanize: random delay up to `p0` ms per note (its off keeps it), velocity +-`p1`.
pub(crate) fn humanize(
    s: &mut UnitState,
    p: &Params,
    input: &[NoteEvent],
    out: &mut EventList,
    ctx: &BlockCtx,
) {
    let max_delay = (p[0] * 0.001 * ctx.sample_rate as f32) as i32;
    let random = ip(p, 1);
    for &e in input {
        let mut e = e;
        if e.is_on() {
            let d = if max_delay > 0 {
                (s.next() % (max_delay as u32 + 1)) as i32
            } else {
                0
            };
            s.delay[ch(e.channel)][key(e.note)] = d;
            e.time += i64::from(d);
            if random > 0 {
                let v =
                    i32::from(e.velocity) + (s.next() % (2 * random + 1) as u32) as i32 - random;
                e.velocity = v.clamp(1, 127) as u8;
            }
        } else {
            // The off keeps its note's delay: order holds.
            e.time += i64::from(s.delay[ch(e.channel)][key(e.note)]);
        }
        s.schedule(out, e, ctx.end());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(time: i64, note: u8, velocity: u8) -> NoteEvent {
        NoteEvent {
            time,
            channel: 0,
            note,
            velocity,
        }
    }

    #[test]
    fn sort_is_stable_with_offs_first() {
        let mut l = EventList::new(8);
        l.add(ev(5, 1, 100));
        l.add(ev(5, 2, 0));
        l.add(ev(1, 3, 100));
        l.add(ev(5, 4, 100));
        l.add(ev(5, 5, 0));
        l.sort();
        let notes: Vec<u8> = l.as_slice().iter().map(|e| e.note).collect();
        assert_eq!(notes, [3, 2, 5, 1, 4]);
    }

    #[test]
    fn list_drops_past_capacity() {
        let mut l = EventList::new(2);
        for i in 0..4 {
            l.add(ev(i, 60, 1));
        }
        assert_eq!(l.as_slice().len(), 2);
    }

    #[test]
    fn xorshift_matches_legacy_first_values() {
        let mut s = UnitState::new();
        // Reference: x ^= x << 13; x ^= x >> 17; x ^= x << 5 from 0x9E3779B9 (u32 wrapping).
        let mut x: u32 = RANDOM_SEED;
        for _ in 0..5 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            assert_eq!(s.next(), x);
        }
    }

    #[test]
    fn full_pending_never_loses_a_note_off() {
        let mut s = UnitState::new();
        let mut out = EventList::new(MAX_EVENTS);
        for i in 0..MAX_PENDING {
            s.schedule(&mut out, ev(1000 + i as i64, 60, 100), 512);
        }
        assert!(out.as_slice().is_empty());
        s.schedule(&mut out, ev(2000, 61, 100), 512);
        s.schedule(&mut out, ev(2000, 62, 0), 512);
        assert_eq!(out.as_slice(), &[ev(511, 62, 0)]);
    }

    #[test]
    fn mapping_releases_what_it_started() {
        let mut s = UnitState::new();
        let mut out = EventList::new(16);
        s.mapped(&mut out, ev(0, 60, 100), &[0, 4, 7], 0, 50, 512);
        s.mapped(&mut out, ev(10, 60, 0), &[], 0, 100, 512);
        let got: Vec<(u8, u8)> = out
            .as_slice()
            .iter()
            .map(|e| (e.note, e.velocity))
            .collect();
        assert_eq!(
            got,
            [(60, 100), (64, 50), (67, 50), (60, 0), (64, 0), (67, 0)]
        );
    }
}
