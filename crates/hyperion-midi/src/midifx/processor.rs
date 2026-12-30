//! The audio-thread half of the chain.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    reason = "frame offsets are clamped to the block before narrowing"
)]

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

use hyperion_core::event::{Event, EventBody, EventBuffer};
use hyperion_rt::{AtomicF32, AtomicF64, spsc, triple};

use super::hosted::{HOST_BLOCK, HostedUnit};
use super::spec::{NUM_PARAMS, UnitType};
use super::units::{self, BlockCtx, EventList, MAX_EVENTS, NoteEvent, UnitState, ch, key};
use super::{MAX_UNITS, Position, arp};
use crate::cc;

/// Capacity of the processor's output list (non-note events, releases and notes of one block).
/// Events beyond it are dropped and counted ([`MidiFxChain::dropped_events`](super::MidiFxChain::dropped_events)).
pub const OUTPUT_CAPACITY: usize = 4096;
/// Hosted units the audio side can hold at once (every slot plus replacements in flight).
pub(crate) const HOSTED_CAPACITY: usize = 2 * MAX_UNITS;
/// Capacity of the hosted-unit command queue.
pub(crate) const COMMAND_CAPACITY: usize = 32;

/// One slot of the published settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SlotSettings {
    pub kind: UnitType,
    pub enabled: bool,
    pub params: [f32; NUM_PARAMS],
    /// Id of the hosted unit running this slot (0 = none).
    pub hosted: u32,
}

impl SlotSettings {
    pub(crate) const EMPTY: Self = Self {
        kind: UnitType::None,
        enabled: true,
        params: [0.0; NUM_PARAMS],
        hosted: 0,
    };
}

/// Everything the audio thread reads about the chain, published as one value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Snapshot {
    pub slots: [SlotSettings; MAX_UNITS],
    /// Bumped by every structural edit; a change releases every sounding note.
    pub revision: u32,
}

impl Snapshot {
    pub(crate) const EMPTY: Self = Self {
        slots: [SlotSettings::EMPTY; MAX_UNITS],
        revision: 0,
    };
}

/// Audio -> UI values (relaxed atomics) and the prepared sample rate.
#[derive(Debug)]
pub(crate) struct Telemetry {
    pub pulse: [AtomicF32; MAX_UNITS],
    pub held: [AtomicI32; MAX_UNITS],
    pub sounding: AtomicI32,
    pub dropped: AtomicU64,
    pub host_rate: AtomicF64,
}

impl Telemetry {
    pub(crate) fn new() -> Self {
        Self {
            pulse: std::array::from_fn(|_| AtomicF32::new(0.0)),
            held: std::array::from_fn(|_| AtomicI32::new(0)),
            sounding: AtomicI32::new(0),
            dropped: AtomicU64::new(0),
            host_rate: AtomicF64::new(44_100.0),
        }
    }
}

/// Control -> audio hosted-unit commands.
pub(crate) enum HostedCommand {
    /// Take ownership of a prepared unit under `id`.
    Install { id: u32, unit: Box<dyn HostedUnit> },
    /// Hand the unit `id` back to the control thread.
    Retire { id: u32 },
}

struct HostedEntry {
    id: u32,
    unit: Box<dyn HostedUnit>,
    /// End every note on the next block (structural edit, all-notes-off).
    release: bool,
}

/// The audio-thread half of a MIDI FX chain (see the [module docs](super)).
pub struct MidiFxProcessor {
    settings: triple::Reader<Snapshot>,
    commands: spsc::Consumer<HostedCommand>,
    returns: spsc::Producer<Box<dyn HostedUnit>>,
    telemetry: Arc<Telemetry>,
    units: [Box<UnitState>; MAX_UNITS],
    hosted: [Option<HostedEntry>; HOSTED_CAPACITY],
    sounding: [[u8; 128]; 16],
    keys_down: [[bool; 128]; 16],
    sounding_total: i32,
    seen_revision: u32,
    was_playing: bool,
    sample_rate: f64,
    clock: i64,
    a: EventList,
    b: EventList,
    output: EventBuffer,
    host_events: EventBuffer,
}

impl fmt::Debug for MidiFxProcessor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MidiFxProcessor")
            .field("sample_rate", &self.sample_rate)
            .field("clock", &self.clock)
            .field("sounding_total", &self.sounding_total)
            .finish_non_exhaustive()
    }
}

impl MidiFxProcessor {
    /// Allocates every buffer (control thread). Built by [`MidiFxChain::new`](super::MidiFxChain::new).
    pub(crate) fn new(
        settings: triple::Reader<Snapshot>,
        commands: spsc::Consumer<HostedCommand>,
        returns: spsc::Producer<Box<dyn HostedUnit>>,
        telemetry: Arc<Telemetry>,
    ) -> Self {
        Self {
            settings,
            commands,
            returns,
            telemetry,
            units: std::array::from_fn(|_| Box::new(UnitState::new())),
            hosted: std::array::from_fn(|_| None),
            sounding: [[0; 128]; 16],
            keys_down: [[false; 128]; 16],
            sounding_total: 0,
            seen_revision: 0,
            was_playing: false,
            sample_rate: 44_100.0,
            clock: 0,
            a: EventList::new(MAX_EVENTS),
            b: EventList::new(MAX_EVENTS),
            output: EventBuffer::with_capacity(OUTPUT_CAPACITY),
            host_events: EventBuffer::with_capacity(2 * MAX_EVENTS),
        }
    }

    /// Sets the sample rate, prepares the hosted units it holds and forgets every note and key. Not
    /// real-time safe: call while the audio thread is stopped.
    pub fn prepare(&mut self, sample_rate: f64) {
        self.sample_rate = if sample_rate > 0.0 && sample_rate.is_finite() {
            sample_rate
        } else {
            44_100.0
        };
        self.telemetry
            .host_rate
            .store(self.sample_rate, Ordering::Relaxed);
        self.apply_commands();
        for entry in self.hosted.iter_mut().flatten() {
            entry.unit.prepare(self.sample_rate, HOST_BLOCK);
        }
        self.sounding = [[0; 128]; 16];
        self.sounding_total = 0;
        self.reset_units(false);
        self.seen_revision = self.settings.read().revision;
        self.was_playing = false;
    }

    /// The prepared sample rate.
    #[must_use]
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Notes the chain has sounding right now (audio-thread view).
    #[must_use]
    pub fn sounding_count(&self) -> usize {
        self.sounding_total.max(0) as usize
    }

    /// Audio thread: runs the chain over one block. `events` holds the block's events sorted by
    /// frame (`0..num_samples`); on return it holds the chain's output, sorted by frame. Note
    /// events are rebuilt (channel, key, 7-bit velocity; note ids are not carried), every other
    /// event passes through at its frame, before the notes of the same frame. Events that do
    /// not fit `events`' capacity are dropped and counted.
    pub fn process(&mut self, events: &mut EventBuffer, num_samples: usize, position: Position) {
        self.apply_commands();
        let snap = *self.settings.read();
        if num_samples == 0 {
            return;
        }
        let frames = num_samples as i64;
        let active = snap
            .slots
            .iter()
            .any(|s| s.kind != UnitType::None && s.enabled);
        if !active && snap.revision == self.seen_revision && self.sounding_total == 0 {
            self.clock += frames;
            return;
        }
        let pos = position.sanitized();
        let last = frames - 1;

        self.output.clear();
        self.a.clear();
        // Structural change or transport stop: release everything that sounds.
        let stopped = self.was_playing && !pos.playing;
        self.was_playing = pos.playing;
        if snap.revision != self.seen_revision || stopped {
            self.seen_revision = snap.revision;
            self.release_all(0);
            self.reset_units(stopped);
        }

        for e in events.as_slice() {
            let offset = i64::from(e.frame).clamp(0, last);
            let time = self.clock + offset;
            match e.body {
                EventBody::NoteOn {
                    channel,
                    key,
                    velocity,
                    ..
                } => self.a.add(NoteEvent {
                    time,
                    channel: channel & 15,
                    note: key & 127,
                    velocity: velocity_7bit(velocity).max(1),
                }),
                EventBody::NoteOff { channel, key, .. }
                | EventBody::NoteChoke { channel, key, .. } => self.a.add(NoteEvent {
                    time,
                    channel: channel & 15,
                    note: key & 127,
                    velocity: 0,
                }),
                EventBody::ControlChange { controller, .. }
                    if controller == cc::ALL_NOTES_OFF || controller == cc::ALL_SOUND_OFF =>
                {
                    self.release_all(offset as u32);
                    self.reset_units(false);
                    self.push_output(Event {
                        frame: offset as u32,
                        ..*e
                    });
                }
                _ => self.push_output(Event {
                    frame: offset as u32,
                    ..*e
                }),
            }
        }

        let ctx = BlockCtx {
            clock: self.clock,
            frames,
            sample_rate: self.sample_rate,
        };
        for u in 0..MAX_UNITS {
            let slot = snap.slots[u];
            if slot.kind == UnitType::None || !slot.enabled {
                continue;
            }
            self.b.clear();
            let s = &mut *self.units[u];
            s.flush_pending(&mut self.b, ctx.end());
            let input = self.a.as_slice();
            let out = &mut self.b;
            match slot.kind {
                UnitType::Transpose => units::transpose(s, &slot.params, input, out, &ctx),
                UnitType::Scale => units::scale(s, &slot.params, input, out, &ctx),
                UnitType::Chord => units::chord(s, &slot.params, input, out, &ctx),
                UnitType::Velocity => units::velocity(s, &slot.params, input, out),
                UnitType::Humanize => units::humanize(s, &slot.params, input, out, &ctx),
                UnitType::Arpeggiator => {
                    let pulse =
                        arp::run(s, &slot.params, &mut self.keys_down, input, out, &ctx, &pos);
                    if let Some(p) = pulse {
                        self.telemetry.pulse[u].store(p, Ordering::Relaxed);
                    }
                    self.telemetry.held[u].store(s.held_count as i32, Ordering::Relaxed);
                }
                UnitType::HyperArp => run_hosted(
                    &mut self.hosted,
                    &mut self.host_events,
                    &mut self.output,
                    &self.telemetry,
                    slot.hosted,
                    input,
                    out,
                    &ctx,
                    &pos,
                ),
                UnitType::None => {}
            }
            self.b.sort();
            std::mem::swap(&mut self.a, &mut self.b);
        }

        for i in 0..self.a.as_slice().len() {
            let e = self.a.as_slice()[i];
            let offset = (e.time - self.clock).clamp(0, last) as u32;
            let (c, k) = (ch(e.channel), key(e.note));
            let count = self.sounding[c][k];
            let body = if e.is_on() {
                if count < 255 {
                    self.sounding[c][k] = count + 1;
                }
                self.sounding_total += 1;
                Some(note_on(e.channel, e.note, e.velocity))
            } else if count > 1 {
                self.sounding[c][k] = count - 1; // another source still holds this pitch
                self.sounding_total -= 1;
                None
            } else {
                // Last holder, or a note started before the chain changed: always release.
                if count == 1 {
                    self.sounding_total -= 1;
                }
                self.sounding[c][k] = 0;
                Some(note_off(e.channel, e.note))
            };
            if let Some(body) = body {
                self.push_output(Event::new(offset, body));
            }
        }
        self.telemetry
            .sounding
            .store(self.sounding_total, Ordering::Relaxed);

        self.output.sort_by_frame();
        events.clear();
        let mut dropped = 0u64;
        for e in self.output.as_slice() {
            if events.push(*e).is_err() {
                dropped += 1;
            }
        }
        if dropped > 0 {
            self.telemetry.dropped.fetch_add(dropped, Ordering::Relaxed);
        }
        self.clock += frames;
    }

    fn push_output(&mut self, e: Event) {
        if self.output.push(e).is_err() {
            self.telemetry.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Takes hosted units in and hands replaced ones back. Bounded by the queue contents; a
    /// command is only taken when its possible return fits, so nothing is dropped here.
    fn apply_commands(&mut self) {
        while self.returns.free_slots() > 0 {
            let Some(command) = self.commands.pop() else {
                break;
            };
            match command {
                HostedCommand::Install { id, unit } => {
                    if let Some(free) = self.hosted.iter_mut().find(|e| e.is_none()) {
                        *free = Some(HostedEntry {
                            id,
                            unit,
                            release: false,
                        });
                    } else {
                        self.give_back(unit);
                    }
                }
                HostedCommand::Retire { id } => {
                    let found = self
                        .hosted
                        .iter_mut()
                        .find(|e| e.as_ref().is_some_and(|e| e.id == id))
                        .and_then(Option::take);
                    if let Some(entry) = found {
                        self.give_back(entry.unit);
                    }
                }
            }
        }
    }

    fn give_back(&mut self, unit: Box<dyn HostedUnit>) {
        if let Err(unit) = self.returns.push(unit) {
            // Unreachable: a free return slot was checked before taking the command. Leaking
            // is the only real-time safe way out (dropping would free on this thread).
            debug_assert!(false, "hosted return queue full");
            std::mem::forget(unit);
        }
    }

    fn release_all(&mut self, offset: u32) {
        for c in 0..16u8 {
            for note in 0..128u8 {
                if self.sounding[usize::from(c)][usize::from(note)] > 0 {
                    self.sounding[usize::from(c)][usize::from(note)] = 0;
                    self.push_output(Event::new(offset, note_off(c, note)));
                }
            }
        }
        self.sounding_total = 0;
    }

    fn reset_units(&mut self, keep_held: bool) {
        for s in &mut self.units {
            s.clear_maps();
            s.pending.clear();
            s.step = 0;
            s.next_free_step = -1;
            s.last_step_ppq = -1.0;
            s.last_block = (-1.0, -1.0);
            if !keep_held {
                s.held_count = 0;
                s.latch_armed = false;
            }
        }
        if !keep_held {
            for entry in self.hosted.iter_mut().flatten() {
                entry.release = true;
            }
            self.keys_down = [[false; 128]; 16];
        }
    }
}

/// A hosted plug-in rewrites the unit's notes; without one (still loading, or a block longer
/// than [`HOST_BLOCK`]) they pass through.
#[allow(
    clippy::too_many_arguments,
    reason = "disjoint borrows of the processor's fields"
)]
fn run_hosted(
    hosted: &mut [Option<HostedEntry>; HOSTED_CAPACITY],
    host_events: &mut EventBuffer,
    output: &mut EventBuffer,
    telemetry: &Telemetry,
    id: u32,
    input: &[NoteEvent],
    out: &mut EventList,
    ctx: &BlockCtx,
    pos: &Position,
) {
    let entry = hosted.iter_mut().flatten().find(|e| id != 0 && e.id == id);
    let frames = ctx.frames.max(1);
    let Some(entry) = entry.filter(|_| frames <= HOST_BLOCK as i64) else {
        for &e in input {
            out.add(e);
        }
        return;
    };
    host_events.clear();
    let last = frames - 1;
    for e in input {
        let frame = (e.time - ctx.clock).clamp(0, last) as u32;
        let body = if e.is_on() {
            note_on(e.channel, e.note, e.velocity)
        } else {
            note_off(e.channel, e.note)
        };
        let _ = host_events.push(Event::new(frame, body));
    }
    let release = std::mem::take(&mut entry.release);
    entry
        .unit
        .process(host_events, frames as usize, pos, release);
    for e in host_events.as_slice() {
        let frame = i64::from(e.frame).clamp(0, last);
        let time = ctx.clock + frame;
        match e.body {
            EventBody::NoteOn {
                channel,
                key,
                velocity,
                ..
            } => out.add(NoteEvent {
                time,
                channel: channel & 15,
                note: key & 127,
                velocity: velocity_7bit(velocity).max(1),
            }),
            EventBody::NoteOff { channel, key, .. } | EventBody::NoteChoke { channel, key, .. } => {
                out.add(NoteEvent {
                    time,
                    channel: channel & 15,
                    note: key & 127,
                    velocity: 0,
                });
            }
            _ => {
                if output
                    .push(Event {
                        frame: frame as u32,
                        ..*e
                    })
                    .is_err()
                {
                    telemetry.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

/// Normalised velocity to 7 bits (round to nearest, like the MIDI encoder).
fn velocity_7bit(v: f32) -> u8 {
    if v.is_nan() {
        return 0;
    }
    (v.clamp(0.0, 1.0) * 127.0).round() as u8
}

fn note_on(channel: u8, note: u8, velocity: u8) -> EventBody {
    EventBody::NoteOn {
        channel,
        key: note,
        velocity: f32::from(velocity) / 127.0,
        note_id: -1,
        tuning: 0.0,
    }
}

fn note_off(channel: u8, note: u8) -> EventBody {
    EventBody::NoteOff {
        channel,
        key: note,
        velocity: 0.0,
        note_id: -1,
    }
}
