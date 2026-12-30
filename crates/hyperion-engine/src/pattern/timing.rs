//! Pure timing helpers of the pattern engine and the instance clock that
//! maps a pattern occurrence onto timeline samples.
//!
//! The free functions reproduce the HyperION 1.x pattern-timing
//! arithmetic and are unit-tested against the legacy regression values. The player itself does not
//! use the block-relative helpers ([`event_offset_in_block`], [`note_onset`]): it computes absolute
//! event times with an instance clock, which gives the same positions without depending on how the
//! timeline is split into blocks.

use crate::tempo::TempoMap;

/// An engine constant rounded to the nearest integer, halves to even, as the legacy engine did.
#[allow(
    clippy::cast_possible_truncation,
    reason = "engine constants are small; the cast saturates"
)]
pub(crate) fn round_half_even(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// `a` continues `expected` within one sample, optionally
/// modulo `loop_len`.
pub fn positions_match(a: i64, expected: i64, loop_len: i64) -> bool {
    let d = (a - expected).abs();
    d <= 1 || (loop_len > 0 && (d - loop_len).abs() <= 1)
}

/// Offset of the pattern-local event `event` inside the
/// half-open window of `len` samples that starts at pattern-local `block_start`, both taken modulo
/// `loop_len`. An event exactly at the window end belongs to the next window.
pub fn event_offset_in_block(block_start: i64, len: i64, loop_len: i64, event: i64) -> Option<i64> {
    if loop_len <= 0 || len <= 0 {
        return None;
    }
    let start = block_start.rem_euclid(loop_len);
    let event = event.rem_euclid(loop_len);
    let distance = (event - start).rem_euclid(loop_len);
    (distance < len).then_some(distance)
}

/// Result of [`note_onset`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NoteOnset {
    /// The note starts in this window (fresh or resumed).
    pub trigger: bool,
    /// The note was already sounding at the window start and is chased.
    pub resumed: bool,
    /// Offset of the trigger inside the window.
    pub offset: i64,
    /// Samples the chased note has already played (0 for a fresh onset).
    pub elapsed: i64,
}

/// A fresh onset inside the window, or with `resume` a note that
/// started `elapsed` samples before the window and lasts `duration` samples.
pub fn note_onset(
    block_start: i64,
    len: i64,
    loop_len: i64,
    start: i64,
    duration: i64,
    resume: bool,
) -> NoteOnset {
    if duration <= 0 || loop_len <= 0 || len <= 0 {
        return NoteOnset::default();
    }
    if let Some(offset) = event_offset_in_block(block_start, len, loop_len, start) {
        return NoteOnset {
            trigger: true,
            resumed: false,
            offset,
            elapsed: 0,
        };
    }
    let elapsed =
        (block_start.rem_euclid(loop_len) - start.rem_euclid(loop_len)).rem_euclid(loop_len);
    if resume && elapsed > 0 && elapsed < duration {
        return NoteOnset {
            trigger: true,
            resumed: true,
            offset: 0,
            elapsed,
        };
    }
    NoteOnset::default()
}

/// Part of a clip inside one block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ClipRegion {
    /// First block frame covered by the clip.
    pub first_in_block: i64,
    /// Source (pattern-local) sample of that frame.
    pub first_in_source: i64,
    /// Number of covered samples (0 = no overlap).
    pub samples: i64,
}

/// Overlap of the clip `[clip_start, clip_end)` with the block
/// `[block_start, block_start + n)`; a left-trimmed clip advances its source by `source_offset`.
pub fn clip_block_region(
    clip_start: i64,
    clip_end: i64,
    source_offset: i64,
    block_start: i64,
    n: i64,
) -> ClipRegion {
    let first = clip_start.max(block_start);
    let last = clip_end.min(block_start + n);
    if last <= first {
        return ClipRegion::default();
    }
    ClipRegion {
        first_in_block: first - block_start,
        first_in_source: source_offset.max(0) + first - clip_start,
        samples: last - first,
    }
}

/// Stopped-audition tail in blocks.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "block counts are small and the cast saturates"
)]
pub fn preview_release_blocks(sample_rate: f64, block_size: usize) -> i64 {
    let sr = sample_rate.max(1.0);
    let block = (block_size as f64).max(1.0);
    ((sr * 3.0 / block).ceil() as i64).max(1)
}

/// Length of the Pattern-mode wrap bridge (`clamp(round(sr * 0.5 ms), 16, 48)`).
pub fn bridge_samples(sample_rate: f64) -> usize {
    usize::try_from(round_half_even(sample_rate * 0.0005).clamp(16, 48)).unwrap_or(16)
}

/// Mono choke fade length (`clamp(round(sr * 8 ms), 16, 1024)`).
pub fn choke_fade_samples(sample_rate: f64) -> i64 {
    round_half_even(sample_rate * 0.008).clamp(16, 1024)
}

/// Per-voice safety attack (`clamp(round(sr * 0.25 ms), 8, 32)`).
pub fn safety_attack_samples(sample_rate: f64) -> i64 {
    round_half_even(sample_rate * 0.000_25).clamp(8, 32)
}

/// Minimum source-boundary fade (`clamp(round(sr * 0.18 ms), 8, 32)`).
pub fn min_boundary_fade_samples(sample_rate: f64) -> i64 {
    round_half_even(sample_rate * 0.000_18).clamp(8, 32)
}

/// Retrigger transition length (`clamp(trunc(sr * 1.5 ms), 16, 576)`).
#[allow(
    clippy::cast_possible_truncation,
    reason = "legacy truncating (int) cast of a small positive value"
)]
pub fn retrigger_samples(sample_rate: f64) -> i32 {
    ((sample_rate * 0.0015) as i32).clamp(16, 576)
}

/// Pattern-mode selection loop in pattern-local beats.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PatternLoop {
    /// Loop start (pattern-local beats).
    pub start_beats: f64,
    /// Loop end (pattern-local beats); loops shorter than [`MIN_LOOP_BEATS`] are ignored.
    pub end_beats: f64,
}

/// Minimum selection-loop length in beats.
pub const MIN_LOOP_BEATS: f64 = 0.0625;

/// Pattern-mode loop resolved to samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LoopSamples {
    /// Pattern length in samples (always `> 0`).
    pub(crate) pattern: i64,
    /// Active selection `[start, end)` inside the pattern, if any.
    pub(crate) selection: Option<(i64, i64)>,
}

impl LoopSamples {
    /// Resolves the pattern length and an optional selection loop with `tempo` (pattern beat 0 =
    /// map beat 0, like the legacy Pattern-mode cursor).
    pub(crate) fn resolve(
        tempo: &TempoMap,
        pattern_beats: f64,
        loop_range: Option<PatternLoop>,
    ) -> Self {
        let pattern = tempo.beats_to_samples(pattern_beats.max(0.25)).max(1);
        let selection = loop_range.and_then(|l| {
            if !(l.start_beats.is_finite() && l.end_beats.is_finite()) {
                return None;
            }
            let start = l.start_beats.clamp(0.0, pattern_beats);
            let end = l.end_beats.clamp(0.0, pattern_beats);
            if end - start < MIN_LOOP_BEATS {
                return None;
            }
            let s = tempo.beats_to_samples(start).clamp(0, pattern - 1);
            let e = tempo.beats_to_samples(end).clamp(s + 1, pattern);
            Some((s, e))
        });
        Self { pattern, selection }
    }

    /// Splits `frames` samples starting at cursor `pos` into continuous pieces, calling
    /// `piece(t0, t1, frame_offset, after_wrap)` for each; returns the cursor after the last
    /// sample. A piece starts `after_wrap` when the cursor jumped back to a loop start before it.
    pub(crate) fn split(
        &self,
        pos: i64,
        frames: i64,
        mut piece: impl FnMut(i64, i64, i64, bool),
    ) -> i64 {
        let mut pos = pos.rem_euclid(self.pattern);
        let mut done = 0i64;
        let mut wrapped = false;
        while done < frames {
            let limit = match self.selection {
                Some((_, end)) if pos < end => end,
                _ => self.pattern,
            };
            let take = (frames - done).min(limit - pos).max(1);
            piece(pos, pos + take, done, wrapped);
            done += take;
            pos += take;
            wrapped = false;
            if pos >= limit {
                pos = match self.selection {
                    Some((start, end)) if limit == end => start,
                    _ => 0,
                };
                wrapped = true;
            }
        }
        pos
    }
}

/// Pattern-mode cursor after `frames` samples from `pos` (the cursor wraps exactly at the loop end,
/// every time it is crossed). The engine advances
/// its Pattern-mode cursor with this so it stays in step with
/// [`PatternPlayer::render_pattern`](super::PatternPlayer::render_pattern).
pub fn advance_pattern_cursor(
    tempo: &TempoMap,
    pattern_beats: f64,
    loop_range: Option<PatternLoop>,
    pos: i64,
    frames: i64,
) -> i64 {
    LoopSamples::resolve(tempo, pattern_beats, loop_range).split(
        pos,
        frames.max(0),
        |_, _, _, _| {},
    )
}

/// How an instance maps pattern-local beats to its time axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ClockKind {
    /// Constant spacing: `time(k, beat) = origin + k * loop_len + S(beat)` with
    /// `S = tempo.beats_to_samples` (legacy arithmetic: every event rounded on its own from pattern
    /// beat 0). Used without tempo changes and for the Pattern-mode cursor.
    Periodic {
        /// Time of pattern beat 0 of iteration 0.
        origin: i64,
        /// Samples per pattern iteration (`> 0`).
        loop_len: i64,
    },
    /// Tempo-map spacing: `time(k, beat) = S(base + k * P + beat)` in song beats.
    Mapped {
        /// Song beat of pattern beat 0 of iteration 0 (`clip start - source offset`).
        base: f64,
    },
}

/// Maps occurrences of a periodic pattern onto an instance's time axis (timeline samples in Song
/// mode, the Pattern-mode cursor in Pattern mode). Every function is pure.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct InstanceClock {
    pub(crate) kind: ClockKind,
    /// Pattern length in beats (`> 0`).
    pub(crate) pattern_beats: f64,
}

impl InstanceClock {
    /// Time of `beat` (pattern-local, may exceed the pattern for note ends) in iteration `k`.
    #[allow(
        clippy::cast_precision_loss,
        reason = "iteration counts stay far below 2^53"
    )]
    pub(crate) fn time(&self, tempo: &TempoMap, k: i64, beat: f64) -> i64 {
        match self.kind {
            ClockKind::Periodic { origin, loop_len } => origin
                .saturating_add(k.saturating_mul(loop_len))
                .saturating_add(tempo.beats_to_samples(beat)),
            ClockKind::Mapped { base } => {
                tempo.beats_to_samples(base + k as f64 * self.pattern_beats + beat)
            }
        }
    }

    /// Iteration that (approximately, +-1) contains time `t`.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "iteration counts are bounded by song length; the cast saturates"
    )]
    pub(crate) fn iteration_hint(&self, tempo: &TempoMap, t: i64) -> i64 {
        match self.kind {
            ClockKind::Periodic { origin, loop_len } => (t - origin).div_euclid(loop_len.max(1)),
            ClockKind::Mapped { base } => {
                ((tempo.samples_to_beats(t) - base) / self.pattern_beats).floor() as i64
            }
        }
    }

    /// Pattern-local beat at time `t` (with the instance's own position, also in Song mode).
    pub(crate) fn local_beat(&self, tempo: &TempoMap, t: i64) -> f64 {
        match self.kind {
            ClockKind::Periodic { origin, loop_len } => {
                tempo.samples_to_beats((t - origin).rem_euclid(loop_len.max(1)))
            }
            ClockKind::Mapped { base } => {
                (tempo.samples_to_beats(t) - base).rem_euclid(self.pattern_beats)
            }
        }
    }

    /// Latest iteration `k` whose occurrence of `beat` starts strictly before `t`, and its time.
    pub(crate) fn latest_before(&self, tempo: &TempoMap, beat: f64, t: i64) -> (i64, i64) {
        let hint = self.iteration_hint(tempo, t);
        for k in [hint + 1, hint, hint - 1] {
            let time = self.time(tempo, k, beat);
            if time < t {
                return (k, time);
            }
        }
        let k = hint - 2;
        (k, self.time(tempo, k, beat))
    }
}

#[cfg(test)]
mod tests {
    use hyperion_core::TimeSignature;

    use super::*;

    /// Engine constants (bridge, fade and attack lengths) round a tie to the even neighbour,
    /// as the legacy engine did; a tie away from zero would give one sample more at such rates.
    #[test]
    fn engine_constants_round_a_tie_to_the_even_neighbour() {
        assert_eq!(round_half_even(22.5), 22);
        assert_eq!(round_half_even(23.5), 24);
        assert_eq!(round_half_even(22.500_001), 23);
        assert_eq!(round_half_even(-0.5), 0);
    }

    #[test]
    fn t1_llround_per_event() {
        let map = TempoMap::constant(44_100.0, 124.0, TimeSignature::COMMON);
        assert_eq!(map.beats_to_samples(0.25), 5335);
        assert_eq!(map.beats_to_samples(0.5), 10669);
        assert_eq!(map.beats_to_samples(4.0), 85355);
    }

    #[test]
    fn t2_t3_clip_block_region() {
        assert_eq!(
            clip_block_region(1000, 1600, 2400, 1400, 512),
            ClipRegion {
                first_in_block: 0,
                first_in_source: 2800,
                samples: 200
            }
        );
        assert_eq!(
            clip_block_region(1200, 1600, 0, 1000, 512),
            ClipRegion {
                first_in_block: 200,
                first_in_source: 0,
                samples: 312
            }
        );
        assert_eq!(clip_block_region(1200, 1600, 0, 1600, 512).samples, 0);
    }

    #[test]
    fn t4_t5_t6_note_onset() {
        let a = note_onset(900, 256, 1000, 0, 300, true);
        assert!(a.trigger && !a.resumed);
        assert_eq!(a.offset, 100);
        let b = note_onset(100, 128, 1000, 0, 300, true);
        assert!(b.trigger && b.resumed);
        assert_eq!((b.offset, b.elapsed), (0, 100));
        assert!(!note_onset(100, 128, 1000, 0, 300, false).trigger);
        assert!(!note_onset(900, 100, 1000, 0, 300, false).trigger);
    }

    #[test]
    fn t7_positions_match() {
        assert!(positions_match(0, 999, 1000));
        assert!(!positions_match(0, 990, 1000));
    }

    #[test]
    fn t8_event_window_is_half_open() {
        assert_eq!(event_offset_in_block(95_900, 512, 96_000, 0), Some(100));
        assert_eq!(event_offset_in_block(95_900, 512, 96_000, 95_900), Some(0));
        assert_eq!(event_offset_in_block(95_488, 512, 96_000, 0), None);
    }

    /// As in 1.x: across 3 rates, 3 tempos and 5 block sizes, 4096
    /// blocks around a bar loop find the downbeat exactly when the half-open block holds it,
    /// at its exact offset.
    #[test]
    fn the_loop_downbeat_follows_the_half_open_block_rule_everywhere() {
        for rate in [44_100i64, 48_000, 96_000] {
            for bpm in [73i64, 120, 157] {
                #[allow(
                    clippy::cast_precision_loss,
                    clippy::cast_possible_truncation,
                    reason = "small test values"
                )]
                let loop_len = (rate as f64 * 60.0 / bpm as f64 * 4.0).round() as i64;
                for block in [64i64, 127, 256, 511, 1024] {
                    let mut playhead = loop_len - block / 2;
                    let mut downbeats = 0;
                    for _ in 0..4096 {
                        let expected = (loop_len - playhead % loop_len) % loop_len;
                        let got = event_offset_in_block(playhead, block, loop_len, 0);
                        assert_eq!(
                            got,
                            (expected < block).then_some(expected),
                            "{rate} {bpm} {block} at {playhead}"
                        );
                        downbeats += usize::from(got.is_some());
                        playhead = (playhead + block) % loop_len;
                    }
                    assert!(downbeats > 0, "{rate} {bpm} {block}");
                }
            }
        }
    }

    #[test]
    fn e1_preview_release_blocks() {
        assert_eq!(preview_release_blocks(48_000.0, 512), 282);
    }

    #[test]
    fn engine_constants() {
        assert_eq!(bridge_samples(48_000.0), 24);
        assert_eq!(choke_fade_samples(48_000.0), 384);
        assert_eq!(safety_attack_samples(48_000.0), 12);
        assert_eq!(min_boundary_fade_samples(48_000.0), 9);
        assert_eq!(retrigger_samples(44_100.0), 66);
        assert_eq!(retrigger_samples(48_000.0), 72);
        assert_eq!(retrigger_samples(8_000.0), 16);
        assert_eq!(retrigger_samples(384_000.0), 576);
    }

    #[test]
    fn cursor_wraps_at_pattern_and_selection_end() {
        let map = TempoMap::constant(48_000.0, 120.0, TimeSignature::COMMON);
        // 4 beats = 96000 samples.
        assert_eq!(advance_pattern_cursor(&map, 4.0, None, 95_744, 512), 256);
        let sel = Some(PatternLoop {
            start_beats: 1.0,
            end_beats: 2.0,
        });
        // From before the loop end: wraps to the loop start.
        assert_eq!(advance_pattern_cursor(&map, 4.0, sel, 47_900, 200), 24_100);
        // A block longer than the loop wraps several times.
        assert_eq!(
            advance_pattern_cursor(&map, 4.0, sel, 24_000, 60_000),
            36_000
        );
        // After the loop end: plays to the pattern end first.
        assert_eq!(advance_pattern_cursor(&map, 4.0, sel, 95_900, 200), 100);
        let mut pieces = Vec::new();
        LoopSamples::resolve(&map, 4.0, sel).split(47_900, 200, |a, b, f, w| {
            pieces.push((a, b, f, w));
        });
        assert_eq!(
            pieces,
            vec![(47_900, 48_000, 0, false), (24_000, 24_100, 100, true)]
        );
    }

    #[test]
    fn periodic_clock_matches_legacy_modulo() {
        let map = TempoMap::constant(44_100.0, 124.0, TimeSignature::COMMON);
        let clock = InstanceClock {
            kind: ClockKind::Periodic {
                origin: 1000,
                loop_len: map.beats_to_samples(4.0),
            },
            pattern_beats: 4.0,
        };
        assert_eq!(clock.time(&map, 0, 0.25), 1000 + 5335);
        assert_eq!(clock.time(&map, 2, 0.0), 1000 + 2 * 85_355);
        assert_eq!(clock.iteration_hint(&map, 999), -1);
        assert_eq!(clock.latest_before(&map, 0.0, 1000), (-1, 1000 - 85_355));
        assert_eq!(clock.latest_before(&map, 0.0, 1001), (0, 1000));
    }
}
