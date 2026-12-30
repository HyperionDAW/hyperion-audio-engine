//! MIDI record-take rules (matches HyperION 1.x, including its note-recording part).
//!
//! Two kinds of rules live here, both pure so they are testable without the engine:
//!
//! * **Where a hit lands.** The old app estimated the heard beat from the transport cursor stamp
//!   plus wall-clock time since the stamp (clamped to max(50 ms, two blocks)), minus one block and
//!   the device output latency ([`legacy_heard_beat`], kept for comparison). The new path maps
//!   the input's host timestamp to the stream sample with the jitter-filtered
//!   [`SampleClock`] and subtracts the same block + output latency ([`heard_sample`]); the engine
//!   turns that sample into a beat with its tempo map. No wall-clock clamp is needed.
//! * **What a take writes.** Pattern takes snap to the nearest sixteenth ([`nearest_step`]),
//!   grow by a bar before the cursor reaches the end when the loop is off ([`grown_length`],
//!   [`clip_grown_length`]) and are trimmed to the bars that hold notes after Stop
//!   ([`trimmed_length`], [`clip_trimmed_length`]); Drum Pad takes follow the hits
//!   ([`pad_take_should_grow`], [`wrapped_trim_length`], [`pad_hit_repeat`]). Notes pair on note
//!   number ([`NoteRecorder`]): a note shorter than 0.1 beat becomes 0.25 beat, notes still held
//!   at Stop close at the stop beat (at least 0.1 beat), and a pattern note within 0.05 beat of
//!   an existing one with the same pitch is skipped ([`is_duplicate`]).

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "step arithmetic on small, range-checked values"
)]

use crate::mapper::SampleClock;

/// Sixteenth steps per bar.
pub const STEPS_PER_BAR: i32 = 16;
/// Longest pattern, in steps.
pub const MAX_PATTERN_STEPS: i32 = 256;
/// Beats per bar of a song clip take.
pub const BEATS_PER_BAR: f64 = 4.0;
/// Past an onset, the block containing it may still be in flight: writes wait this long
/// (beats) after the cursor crosses it. Longer than an audio block.
pub const ECHO_MARGIN: f64 = 1.0 / 32.0;
/// Notes shorter than this (beats) are written with [`SHORT_NOTE_LENGTH`].
pub const MIN_NOTE_LENGTH: f64 = 0.1;
/// Length of a note recorded shorter than [`MIN_NOTE_LENGTH`].
pub const SHORT_NOTE_LENGTH: f64 = 0.25;
/// Shortest note closed by Stop (beats).
pub const MIN_STOP_LENGTH: f64 = 0.1;
/// A pattern note this close (beats) to an existing note of the same pitch is a duplicate.
pub const DUPLICATE_WINDOW: f64 = 0.05;

/// Forward distance (beats) from the cursor to an onset in a loop, `[0, loop)`.
pub fn ahead_beats(cursor_beat: f64, onset_beat: f64, loop_beats: f64) -> f64 {
    if loop_beats <= 0.0 {
        return 0.0;
    }
    let d = (onset_beat - cursor_beat) % loop_beats;
    if d < 0.0 { d + loop_beats } else { d }
}

/// A live hit rounded forward onto an onset the cursor has not reached yet would sound twice
/// (the monitor now, the pattern a few ms later): such a write waits until the cursor has
/// passed the onset by `margin` (at least [`ECHO_MARGIN`]). `window` is how far ahead a rounded
/// onset can be (half a grid cell). `loop_beats <= 0` is a straight song timeline.
pub fn onset_pending(
    cursor_beat: f64,
    onset_beat: f64,
    loop_beats: f64,
    window: f64,
    margin: f64,
) -> bool {
    let margin = margin.max(ECHO_MARGIN);
    if loop_beats <= 0.0 {
        let ahead = onset_beat - cursor_beat;
        return ahead <= window && ahead > -margin;
    }
    let ahead = ahead_beats(cursor_beat, onset_beat, loop_beats);
    ahead <= window || loop_beats - ahead < margin
}

/// One and a half audio blocks in beats (at least [`ECHO_MARGIN`]): the block that may still be
/// rendering when the cursor is read.
pub fn render_margin_beats(sample_rate: f64, bpm: f64, block_frames: u32) -> f64 {
    if sample_rate <= 0.0 || bpm <= 0.0 {
        return ECHO_MARGIN;
    }
    ECHO_MARGIN.max(1.5 * f64::from(block_frames.max(1)) * bpm / (60.0 * sample_rate))
}

/// The legacy heard-beat estimate: cursor beat (end of the last rendered block) + wall-clock
/// time since the cursor stamp, clamped to `[0, max(50 ms, 2 blocks)]`, minus one block and the
/// device output latency; wrapped into the loop when `loop_beats > 0`. Kept as the reference the
/// sample-accurate [`heard_sample`] replaces.
pub fn legacy_heard_beat(
    cursor_beat: f64,
    elapsed_ms: f64,
    sample_rate: f64,
    bpm: f64,
    block_frames: u32,
    latency_frames: u32,
    loop_beats: f64,
) -> f64 {
    if sample_rate <= 0.0 || bpm <= 0.0 {
        return cursor_beat;
    }
    let samples_per_beat = sample_rate * 60.0 / bpm;
    let block_ms = 1000.0 * f64::from(block_frames.max(1)) / sample_rate;
    let elapsed = elapsed_ms.clamp(0.0, 50.0_f64.max(block_ms * 2.0));
    let mut beat = cursor_beat + elapsed * 0.001 * bpm / 60.0
        - (f64::from(block_frames) + f64::from(latency_frames)) / samples_per_beat;
    if loop_beats > 0.0 {
        beat %= loop_beats;
        if beat < 0.0 {
            beat += loop_beats;
        }
    }
    beat
}

/// The stream sample the player heard at `host_ns` (an input timestamp): the sample being
/// rendered then ([`SampleClock::sample_at`]) minus the block in flight and the device output
/// latency. The engine maps it to a beat with its tempo map (and wraps it into a pattern loop).
pub fn heard_sample(
    clock: &SampleClock,
    host_ns: f64,
    block_frames: u32,
    latency_frames: u32,
) -> f64 {
    clock.sample_at(host_ns) - f64::from(block_frames) - f64::from(latency_frames)
}

/// Nearest sixteenth step (a tie rounds up), wrapped into a pattern of `length` steps.
pub fn nearest_step(beat: f64, length: i32) -> i32 {
    let length = length.max(1);
    ((beat * 4.0 + 0.5).floor() as i32).rem_euclid(length)
}

/// `steps` rounded up to whole bars, at least one bar.
pub fn bar_ceil(steps: i32) -> i32 {
    STEPS_PER_BAR.max(((steps + STEPS_PER_BAR - 1) / STEPS_PER_BAR) * STEPS_PER_BAR)
}

/// Loop off: before the cursor reaches the end (within `lookahead_steps`, legacy 8), the pattern
/// grows to the next bar so a take keeps running until Stop instead of wrapping onto itself.
pub fn grown_length(length: i32, cursor_step: f64, lookahead_steps: i32) -> i32 {
    let length = length.clamp(1, MAX_PATTERN_STEPS);
    if length >= MAX_PATTERN_STEPS || cursor_step < f64::from(length - lookahead_steps) {
        return length;
    }
    MAX_PATTERN_STEPS.min((length / STEPS_PER_BAR + 1) * STEPS_PER_BAR)
}

/// After Stop: keep the bars the take wrote into, never shorter than before.
pub fn trimmed_length(start_length: i32, current_length: i32, last_step_exclusive: i32) -> i32 {
    let needed = start_length.max(if last_step_exclusive > start_length {
        bar_ceil(last_step_exclusive)
    } else {
        start_length
    });
    needed.clamp(1, start_length.max(current_length).max(1))
}

/// Song MIDI clip take (loop off): the clip grows to the next bar before the cursor reaches its
/// end (within `lookahead_beats`, legacy 2), never past `limit_beats` (the next clip).
pub fn clip_grown_length(
    length_beats: f64,
    cursor_in_clip: f64,
    limit_beats: f64,
    lookahead_beats: f64,
) -> f64 {
    if cursor_in_clip < length_beats - lookahead_beats {
        return length_beats;
    }
    let next_bar = ((length_beats / BEATS_PER_BAR + 1.0e-9).floor() + 1.0) * BEATS_PER_BAR;
    length_beats.max(next_bar.min(limit_beats))
}

/// After Stop: keep the bars holding recorded notes (whole notes), never shorter than before
/// the take, never longer than grown.
pub fn clip_trimmed_length(start_length: f64, current_length: f64, last_note_end: f64) -> f64 {
    let needed = if last_note_end > start_length + 1.0e-9 {
        (last_note_end / BEATS_PER_BAR - 1.0e-9).ceil() * BEATS_PER_BAR
    } else {
        start_length
    };
    needed.clamp(start_length, start_length.max(current_length))
}

/// Drum Pad take, loop off: the next bar is added only while the player keeps hitting into the
/// last bar (or a hit still waits for the cursor).
pub fn pad_take_should_grow(length: i32, written_step_exclusive: i32, pending_writes: i32) -> bool {
    pending_writes > 0 || written_step_exclusive > length - STEPS_PER_BAR
}

/// A Drum Pad take that stopped growing ends once the cursor has wrapped into the bars it
/// keeps. Returns the new length, or `current_length` when not yet.
pub fn wrapped_trim_length(
    start_length: i32,
    current_length: i32,
    last_step_exclusive: i32,
    cursor_step: f64,
) -> i32 {
    let trimmed = trimmed_length(start_length, current_length, last_step_exclusive);
    if trimmed < current_length && cursor_step < f64::from(trimmed) - 1.0 {
        trimmed
    } else {
        current_length
    }
}

/// Which pattern editors a take records into (the arm flags of HyperION 1.x).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PatternTakeArm {
    /// The Drum Pad records.
    pub drum_pad: bool,
    /// The Piano Roll records.
    pub piano_roll: bool,
}

/// Loop off, one service tick of a pattern take: with the Piano Roll armed the pattern grows by
/// [`grown_length`] whether or not anything was played; a Drum Pad-only take grows only while
/// [`pad_take_should_grow`] holds. A take that records nothing keeps `length`.
pub fn pattern_take_grown_length(
    arm: PatternTakeArm,
    length: i32,
    cursor_step: f64,
    lookahead_steps: i32,
    written_step_exclusive: i32,
    pending_writes: i32,
) -> i32 {
    if arm.piano_roll
        || (arm.drum_pad && pad_take_should_grow(length, written_step_exclusive, pending_writes))
    {
        grown_length(length, cursor_step, lookahead_steps)
    } else {
        length
    }
}

/// Pad hit on a step that is already on: a second hit in the same pass makes a roll (repeat + 1,
/// max 6); a hit on a later pass (or on a drawn step) keeps the step's repeat. With pad note
/// repeat on, the pad's repeat (1..=6) is written.
pub fn pad_hit_repeat(
    step_was_on: bool,
    existing_repeat: i32,
    same_step_this_pass: bool,
    pad_note_repeat: bool,
    pad_repeat: i32,
) -> i32 {
    if pad_note_repeat {
        return pad_repeat.clamp(1, 6);
    }
    if !step_was_on {
        return 1;
    }
    let existing = existing_repeat.clamp(1, 6);
    if same_step_this_pass {
        (existing + 1).clamp(1, 6)
    } else {
        existing
    }
}

/// Same pass: the step was hit again before the loop could come round to it.
pub fn pad_hit_same_pass(elapsed_ms: f64, loop_ms: f64, step_ms: f64) -> bool {
    elapsed_ms >= 0.0 && elapsed_ms < step_ms.max(loop_ms - 0.5 * step_ms)
}

/// A pattern note `(pitch, beat)` would duplicate one of `existing` (same pitch within
/// [`DUPLICATE_WINDOW`] beats).
pub fn is_duplicate(existing: impl IntoIterator<Item = (u8, f64)>, pitch: u8, beat: f64) -> bool {
    existing
        .into_iter()
        .any(|(p, b)| p == pitch && (b - beat).abs() < DUPLICATE_WINDOW)
}

/// A recorded note.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RecordedNote {
    /// Note number.
    pub pitch: u8,
    /// Note-on velocity (1..=127).
    pub velocity: u8,
    /// MIDI channel (0..=15) of the note-on; the member channel of an MPE note.
    pub channel: u8,
    /// Start (beats).
    pub start_beat: f64,
    /// Length (beats).
    pub length_beats: f64,
}

#[derive(Debug, Clone, Copy)]
struct Held {
    pitch: u8,
    velocity: u8,
    channel: u8,
    start_beat: f64,
}

/// Pairs note-ons and note-offs of a take. Fixed capacity, set at construction; no allocation
/// afterwards (a note-on beyond the capacity is dropped and counted).
#[derive(Debug, Clone)]
pub struct NoteRecorder {
    held: Vec<Held>,
    capacity: usize,
    dropped: u64,
}

impl NoteRecorder {
    /// Creates a recorder holding at most `capacity` notes at once.
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            held: Vec::with_capacity(capacity),
            capacity,
            dropped: 0,
        }
    }

    /// Notes held now.
    pub fn held(&self) -> usize {
        self.held.len()
    }

    /// Note-ons dropped because the recorder was full.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// A note-on at `beat`. Returns `false` when it was dropped.
    pub fn note_on(&mut self, pitch: u8, velocity: u8, channel: u8, beat: f64) -> bool {
        if self.held.len() >= self.capacity {
            self.dropped += 1;
            return false;
        }
        self.held.push(Held {
            pitch,
            velocity,
            channel,
            start_beat: beat,
        });
        true
    }

    /// A note-off at `beat`: closes the oldest held note with this pitch (any channel, like the
    /// old recorder). A note shorter than [`MIN_NOTE_LENGTH`] gets [`SHORT_NOTE_LENGTH`].
    pub fn note_off(&mut self, pitch: u8, beat: f64) -> Option<RecordedNote> {
        let index = self.held.iter().position(|h| h.pitch == pitch)?;
        let h = self.held.remove(index);
        let mut length = beat - h.start_beat;
        if length < MIN_NOTE_LENGTH {
            length = SHORT_NOTE_LENGTH;
        }
        Some(RecordedNote {
            pitch: h.pitch,
            velocity: h.velocity,
            channel: h.channel,
            start_beat: h.start_beat,
            length_beats: length,
        })
    }

    /// Stop: closes every held note at `stop_beat` (at least [`MIN_STOP_LENGTH`]), in note-on
    /// order. Devices may still send the note-off later; it then finds nothing.
    pub fn stop(&mut self, stop_beat: f64, mut emit: impl FnMut(RecordedNote)) {
        for h in self.held.drain(..) {
            emit(RecordedNote {
                pitch: h.pitch,
                velocity: h.velocity,
                channel: h.channel,
                start_beat: h.start_beat,
                length_beats: MIN_STOP_LENGTH.max(stop_beat - h.start_beat),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn onset_pending_matches_legacy_cases() {
        // Straight timeline: an onset just ahead waits, one well past does not.
        assert!(onset_pending(1.0, 1.1, 0.0, 0.125, 0.0));
        assert!(onset_pending(1.0, 0.99, 0.0, 0.125, 0.0));
        assert!(!onset_pending(1.0, 0.9, 0.0, 0.125, 0.0));
        assert!(!onset_pending(1.0, 1.5, 0.0, 0.125, 0.0));
        // Loop of 4 beats: an onset behind the cursor across the wrap is ahead.
        assert!((ahead_beats(3.9, 0.0, 4.0) - 0.1).abs() < 1e-12);
        assert!(onset_pending(3.9, 0.0, 4.0, 0.125, 0.0));
        assert!(onset_pending(0.01, 0.0, 4.0, 0.125, 0.0)); // within the echo margin
        assert!(!onset_pending(0.5, 0.0, 4.0, 0.125, 0.0));
        assert!((render_margin_beats(48_000.0, 120.0, 512) - 1.5 * 512.0 / 24_000.0).abs() < 1e-12);
        assert!((render_margin_beats(48_000.0, 120.0, 64) - ECHO_MARGIN).abs() < 1e-12);
    }

    #[test]
    fn legacy_heard_beat_clamps_and_wraps() {
        // 120 BPM, 48 kHz: 24000 samples per beat. Block 480 + latency 960 = 0.06 beat.
        let b = legacy_heard_beat(2.0, 10.0, 48_000.0, 120.0, 480, 960, 0.0);
        assert!((b - (2.0 + 0.02 - 0.06)).abs() < 1e-12);
        // Elapsed clamped to 50 ms (two blocks are 20 ms).
        let b = legacy_heard_beat(2.0, 500.0, 48_000.0, 120.0, 480, 960, 0.0);
        assert!((b - (2.0 + 0.1 - 0.06)).abs() < 1e-12);
        // Wraps into the loop.
        let b = legacy_heard_beat(0.0, 0.0, 48_000.0, 120.0, 480, 960, 4.0);
        assert!((b - 3.94).abs() < 1e-12);
    }

    #[test]
    fn heard_sample_subtracts_block_and_latency_from_the_mapped_sample() {
        let mut clock = SampleClock::new(48_000.0, 0.05);
        // Callbacks every 10 ms, 480 frames, starting at host 1 s.
        for i in 0..50u64 {
            clock.update(i * 480, 1_000_000_000 + i * 10_000_000);
        }
        let host = 1_000_000_000.0 + 49.0 * 10_000_000.0 + 5_000_000.0; // half a block later
        let s = heard_sample(&clock, host, 480, 960);
        assert!((s - (49.0 * 480.0 + 240.0 - 1440.0)).abs() < 1.0, "{s}");
    }

    #[test]
    fn step_rounding_and_lengths() {
        assert_eq!(nearest_step(0.124, 16), 0);
        assert_eq!(nearest_step(0.125, 16), 1); // tie rounds up
        assert_eq!(nearest_step(3.9, 16), 0); // wraps
        assert_eq!(nearest_step(-0.25, 16), 15);
        assert_eq!(bar_ceil(1), 16);
        assert_eq!(bar_ceil(17), 32);
        assert_eq!(grown_length(16, 7.9, 8), 16);
        assert_eq!(grown_length(16, 8.0, 8), 32);
        assert_eq!(grown_length(256, 255.0, 8), 256);
        assert_eq!(grown_length(250, 249.0, 8), 256);
        assert_eq!(trimmed_length(16, 48, 17), 32);
        assert_eq!(trimmed_length(16, 48, 10), 16);
        assert_eq!(trimmed_length(16, 48, 60), 48);
        assert!((clip_grown_length(8.0, 5.9, 100.0, 2.0) - 8.0).abs() < 1e-12);
        assert!((clip_grown_length(8.0, 6.0, 100.0, 2.0) - 12.0).abs() < 1e-12);
        assert!((clip_grown_length(8.0, 6.0, 10.0, 2.0) - 10.0).abs() < 1e-12);
        assert!((clip_trimmed_length(8.0, 16.0, 9.0) - 12.0).abs() < 1e-12);
        assert!((clip_trimmed_length(8.0, 16.0, 7.0) - 8.0).abs() < 1e-12);
        assert!((clip_trimmed_length(8.0, 16.0, 20.0) - 16.0).abs() < 1e-12);
    }

    #[test]
    fn drum_pad_take_rules() {
        assert!(pad_take_should_grow(32, 17, 0));
        assert!(!pad_take_should_grow(32, 16, 0));
        assert!(pad_take_should_grow(32, 0, 1));
        // Kept 16, grown to 32: trimmed once the cursor is back inside the first bar.
        assert_eq!(wrapped_trim_length(16, 32, 10, 20.0), 32);
        assert_eq!(wrapped_trim_length(16, 32, 10, 3.0), 16);
        assert_eq!(pad_hit_repeat(false, 3, true, false, 1), 1);
        assert_eq!(pad_hit_repeat(true, 3, true, false, 1), 4);
        assert_eq!(pad_hit_repeat(true, 6, true, false, 1), 6);
        assert_eq!(pad_hit_repeat(true, 3, false, false, 1), 3);
        assert_eq!(pad_hit_repeat(true, 3, false, true, 9), 6);
        assert!(pad_hit_same_pass(100.0, 2000.0, 125.0));
        assert!(!pad_hit_same_pass(1950.0, 2000.0, 125.0));
        assert!(!pad_hit_same_pass(-1.0, 2000.0, 125.0));
    }

    #[test]
    fn note_pairing_short_notes_stop_and_duplicates() {
        let mut r = NoteRecorder::new(2);
        assert!(r.note_on(60, 100, 0, 1.0));
        assert!(r.note_on(60, 90, 1, 1.5));
        assert!(!r.note_on(62, 80, 0, 1.6));
        assert_eq!(r.dropped(), 1);
        // The oldest held note with the pitch closes first; a short one becomes 0.25 beat.
        let n = r.note_off(60, 1.05).unwrap();
        assert_eq!((n.velocity, n.channel), (100, 0));
        assert!((n.length_beats - SHORT_NOTE_LENGTH).abs() < 1e-12);
        assert!(r.note_off(61, 2.0).is_none());
        let mut closed = Vec::new();
        r.stop(1.55, |n| closed.push(n));
        assert_eq!(closed.len(), 1);
        assert!((closed[0].length_beats - MIN_STOP_LENGTH).abs() < 1e-12);
        assert_eq!(r.held(), 0);
        assert!(r.note_off(60, 3.0).is_none());

        let existing = [(60u8, 1.0), (64, 2.0)];
        assert!(is_duplicate(existing, 60, 1.04));
        assert!(!is_duplicate(existing, 60, 1.05));
        assert!(!is_duplicate(existing, 61, 1.0));
    }

    /// 1.x: near the end of a 16-step pattern a Piano Roll take
    /// adds a bar with no hits; a Drum Pad-only take waits for a hit.
    #[test]
    fn a_piano_roll_take_grows_without_hits_and_a_pad_take_waits_for_one() {
        let piano = PatternTakeArm {
            drum_pad: true,
            piano_roll: true,
        };
        let pad = PatternTakeArm {
            drum_pad: true,
            piano_roll: false,
        };
        assert_eq!(pattern_take_grown_length(piano, 16, 14.0, 8, 0, 0), 32);
        assert_eq!(pattern_take_grown_length(pad, 16, 14.0, 8, 0, 0), 16);
        assert_eq!(pattern_take_grown_length(pad, 16, 14.0, 8, 0, 1), 32);
        assert_eq!(
            pattern_take_grown_length(PatternTakeArm::default(), 16, 14.0, 8, 0, 1),
            16
        );
        assert_eq!(pattern_take_grown_length(piano, 16, 3.0, 8, 0, 0), 16);
    }

    /// The 1.x record-take regression cases, with the 2.0 echo margin left at its floor, the
    /// legacy half-step window (0.135 beat), the 8-step pattern lookahead and the 2-beat clip
    /// lookahead.
    #[test]
    fn the_legacy_record_take_regression_cases_hold() {
        let (lp, window) = (4.0, 0.125 + 0.01);
        let pending = |cursor: f64, onset: f64| onset_pending(cursor, onset, lp, window, 0.0);
        // A late hit rounded forward onto step 4 waits until the cursor passes it.
        assert!(pending(0.93, 1.0));
        // Just crossed: the block that plays it may still be rendering.
        assert!(pending(1.0 + ECHO_MARGIN * 0.5, 1.0));
        assert!(!pending(1.05, 1.0));
        // An early hit rounded back onto a played step is written at once.
        assert!(!pending(1.10, 1.0));
        // Across the loop wrap.
        assert!(pending(3.95, 0.0));
        assert!(!pending(0.06, 0.0));
        // A far-ahead onset is never taken for a rounded echo.
        assert!(!pending(0.0, 2.0));

        // Growth only near the end, by whole bars (a partial bar rounds up), capped at 256.
        assert_eq!(grown_length(16, 4.0, 8), 16);
        assert_eq!(grown_length(16, 9.0, 8), 32);
        assert_eq!(grown_length(12, 5.0, 8), 16);
        assert_eq!(grown_length(256, 255.0, 8), 256);
        // Trim after Stop.
        assert_eq!(trimmed_length(16, 64, 0), 16);
        assert_eq!(trimmed_length(16, 64, 17), 32);
        assert_eq!(trimmed_length(16, 64, 48), 48);
        assert_eq!(trimmed_length(32, 48, 10), 32);
        assert_eq!(trimmed_length(12, 32, 0), 12);
        // The middle of a step never rounds up early.
        assert_eq!(nearest_step(0.30, 16), 1);
        assert_eq!(nearest_step(0.37, 16), 1);
        assert_eq!(nearest_step(0.38, 16), 2);

        // Song clips: a straight timeline; a forward-snapped note waits, a passed one is written.
        assert!(onset_pending(9.95, 10.0, 0.0, window, 0.0));
        assert!(!onset_pending(10.2, 10.0, 0.0, window, 0.0));
        let grown =
            |length: f64, cursor: f64, limit: f64| clip_grown_length(length, cursor, limit, 2.0);
        assert!((grown(8.0, 5.0, 1.0e9) - 8.0).abs() < 1e-12);
        assert!((grown(8.0, 6.5, 1.0e9) - 12.0).abs() < 1e-12);
        assert!((grown(8.0, 6.5, 10.0) - 10.0).abs() < 1e-12);
        assert!((grown(8.0, 7.9, 8.0) - 8.0).abs() < 1e-12);
        assert!((clip_trimmed_length(8.0, 20.0, 0.0) - 8.0).abs() < 1e-12);
        assert!((clip_trimmed_length(8.0, 20.0, 9.5) - 12.0).abs() < 1e-12);
        assert!((clip_trimmed_length(8.0, 10.0, 11.0) - 10.0).abs() < 1e-12);
    }
}
