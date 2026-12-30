//! The chain's built-in Arpeggiator unit.
//!
//! Parameters: mode `p0` (Up, Down, Up/Down, Down/Up, Random, As Played, Chord), rate `p1`,
//! octaves `p2`, gate `p3` %, swing `p4` %, latch `p5`, fixed velocity `p6` (0 = as played).
//! While the transport plays with a beat position the steps lock to the song grid (swing delays
//! every second step); otherwise a free clock at the project tempo starts with the first key.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    reason = "step arithmetic in f64/i64 like the legacy chain; values are clamped"
)]

use super::Position;
use super::spec::{NUM_PARAMS, rate_beats};
use super::units::{
    BlockCtx, EventList, Held, MAX_HELD, NoteEvent, UnitState, ch, key, round_half_even,
};

/// Runs one arpeggiator block. `keys_down` is the chain-wide physical key state; returns the
/// step pulse (0 or 1) of the last step fired, if any.
pub(crate) fn run(
    s: &mut UnitState,
    p: &[f32; NUM_PARAMS],
    keys_down: &mut [[bool; 128]; 16],
    input: &[NoteEvent],
    out: &mut EventList,
    ctx: &BlockCtx,
    pos: &Position,
) -> Option<f32> {
    let latch = round_half_even(p[5]) != 0;
    let mut first_on: i64 = -1;
    for &e in input {
        if e.is_on() {
            if latch && s.latch_armed {
                s.held_count = 0;
                s.latch_armed = false;
            }
            if first_on < 0 {
                first_on = e.time;
            }
            let present = s.held[..s.held_count]
                .iter()
                .any(|h| h.note == e.note && h.channel == e.channel);
            if !present && s.held_count < MAX_HELD {
                s.held[s.held_count] = Held {
                    channel: e.channel,
                    note: e.note,
                    velocity: e.velocity,
                    order: s.order_counter,
                };
                s.held_count += 1;
                s.order_counter = s.order_counter.wrapping_add(1);
            }
            keys_down[ch(e.channel)][key(e.note)] = true;
        } else {
            keys_down[ch(e.channel)][key(e.note)] = false;
            let found = s.held[..s.held_count]
                .iter()
                .position(|h| h.note == e.note && h.channel == e.channel);
            let Some(found) = found else {
                out.add(e); // not an arp key (pressed before the arp): release it
                continue;
            };
            if !latch {
                s.held.copy_within(found + 1..s.held_count, found);
                s.held_count -= 1;
            }
        }
    }
    if latch {
        let physically_held = s.held[..s.held_count]
            .iter()
            .filter(|h| keys_down[ch(h.channel)][key(h.note)])
            .count();
        if physically_held == 0 && s.held_count > 0 {
            s.latch_armed = true;
        }
    }
    let samples_per_beat = ctx.sample_rate * 60.0 / pos.bpm;
    let grid = pos.ppq.filter(|_| pos.playing);
    let earliest = grid.map_or(0.0, |ppq| follow(s, ppq, ctx, samples_per_beat));
    if s.held_count == 0 {
        s.step = 0;
        s.next_free_step = -1;
        return None;
    }

    let step_beats = rate_beats(round_half_even(p[1]));
    let step_samples = step_beats * samples_per_beat;
    let gate = f64::from(p[3]) * 0.01;
    let swing = f64::from(p[4]) * 0.01 * 0.5;
    let block_end = ctx.end();
    let length = (((step_samples * gate) as i64) - 1).max(1);
    let mut pulse = None;

    if let Some(ppq) = grid {
        // Steps lock to the song grid; swing delays every second step. The search starts one step
        // early: a delayed step can fall into this block while its grid line lies before it.
        let block_beats = ctx.frames as f64 / samples_per_beat;
        let mut k = ((ppq - ROUNDING) / step_beats).ceil() - 1.0;
        loop {
            let odd = (k as i64) & 1 != 0;
            let beat = k * step_beats + if odd { swing * step_beats } else { 0.0 };
            if beat >= ppq + block_beats {
                break;
            }
            if beat >= earliest && beat > s.last_step_ppq {
                s.last_step_ppq = beat;
                emit_step(
                    s,
                    p,
                    out,
                    ctx.clock + (((beat - ppq) * samples_per_beat) as i64).max(0),
                    length,
                    block_end,
                );
                pulse = Some(((k as i64) & 1) as f32);
            }
            k += 1.0;
        }
        s.next_free_step = -1;
    } else {
        // Stopped: free-running clock at the project tempo, starting with the first key.
        if s.next_free_step < ctx.clock {
            s.next_free_step = if first_on >= 0 { first_on } else { ctx.clock };
        }
        while s.next_free_step < block_end {
            let t = s.next_free_step;
            pulse = Some((s.step & 1) as f32);
            emit_step(s, p, out, t, length, block_end);
            let odd = s.step & 1 != 0;
            let advance = (step_samples * (1.0 + if odd { -swing } else { swing })) as i64;
            s.next_free_step = t + advance.max(1);
        }
        s.last_step_ppq = -1.0;
        s.last_block = (-1.0, -1.0);
    }
    pulse
}

/// Beats a step may lie before the block and still belong to it: the block's end and the next
/// block's start are computed apart and can differ in the last digits.
const ROUNDING: f64 = 1.0e-9;

/// Follows the song position; returns the earliest beat a step of this block may have.
///
/// When the position went back (a loop wrap; a locate clears the state before), the steps there
/// play again. Loop ends lie on whole samples, so the grid step at the wrap can be up to a sample
/// away from it on either side: it plays once, not twice and not never. A position that stands
/// still is not a wrap.
fn follow(s: &mut UnitState, ppq: f64, ctx: &BlockCtx, samples_per_beat: f64) -> f64 {
    let sample = 1.0 / samples_per_beat;
    let mut earliest = ppq - ROUNDING;
    let (start, end) = s.last_block;
    if ppq < start {
        if s.last_step_ppq >= end - sample {
            s.last_step_ppq = ppq + sample; // the step at the wrap has just played
        } else {
            s.last_step_ppq = -1.0;
            earliest = ppq - sample;
        }
    }
    s.last_block = (ppq, ppq + ctx.frames as f64 * sample);
    earliest
}

fn emit_step(
    s: &mut UnitState,
    p: &[f32; NUM_PARAMS],
    out: &mut EventList,
    time: i64,
    length: i64,
    block_end: i64,
) {
    let mode = round_half_even(p[0]);
    let octaves = round_half_even(p[2]).clamp(1, 4) as usize;
    let fixed_velocity = round_half_even(p[6]);
    let count = s.held_count.min(MAX_HELD);
    if count == 0 {
        return;
    }
    // Sorted copy (by pitch, or by play order for As Played).
    let mut notes = s.held;
    for i in 1..count {
        let v = notes[i];
        let mut j = i;
        while j > 0
            && (if mode == 5 {
                notes[j - 1].order > v.order
            } else {
                notes[j - 1].note > v.note
            })
        {
            notes[j] = notes[j - 1];
            j -= 1;
        }
        notes[j] = v;
    }
    let total = count * octaves;
    let mut play = |s: &mut UnitState, index: usize| {
        let h = notes[index % count];
        let note = usize::from(h.note) + 12 * (index / count);
        if note > 127 {
            return;
        }
        let velocity = if fixed_velocity > 0 {
            fixed_velocity.clamp(1, 127) as u8
        } else {
            h.velocity
        };
        let on = NoteEvent {
            time,
            channel: h.channel,
            note: note as u8,
            velocity,
        };
        s.schedule(out, on, block_end);
        s.schedule(
            out,
            NoteEvent {
                time: time + length,
                velocity: 0,
                ..on
            },
            block_end,
        );
    };
    if mode == 6 {
        // Chord: all held notes every step.
        for i in 0..count {
            play(s, i);
        }
        s.step = s.step.wrapping_add(1);
        return;
    }
    let step = s.step.rem_euclid(total as i64) as usize;
    let position = match mode {
        1 => total - 1 - step,
        2 | 3 => {
            let period = (2 * total).saturating_sub(2).max(1);
            let k = s.step.rem_euclid(period as i64) as usize;
            let up = if k < total { k } else { period - k };
            if total == 1 {
                0
            } else if mode == 2 {
                up
            } else {
                total - 1 - up
            }
        }
        4 => (s.next() % total as u32) as usize,
        _ => step,
    };
    play(s, position);
    s.step = s.step.wrapping_add(1);
}
