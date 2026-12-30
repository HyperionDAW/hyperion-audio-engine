//! The single latency model of the recorder: which timeline position a captured input frame
//! belongs to, for the engine and the app alike.
//!
//! A frame the device delivers to the callback at device time `D` (frames since the engine
//! started) was played by the performer `input` frames earlier, in response to what they heard,
//! which the engine had rendered another `output` frames earlier. So the frame belongs to the
//! timeline position the engine rendered at device time `D - compensation` with
//! `compensation = input + output + user_offset`.
//!
//! Inside one contiguous rolling block this is the formula
//! [`compensated_position`]: `timeline = output_block_timeline_start + frame - compensation`.
//! Across loop wraps, locates, punch points and transport stops the timeline is not a straight
//! line, so [`TimelineHistory`] keeps the recent device-time -> timeline mapping (one span per
//! transport [`Segment`], merged while contiguous) and the recorder looks the delayed position up
//! there. The tail of a loop pass captured after the wrap therefore lands at the end of the pass
//! it was played in, and the input that arrives after the transport stopped (post-roll) still
//! belongs to the take.

use crate::transport::Segment;

/// Latency figures in samples at the engine sample rate.
///
/// `output` must include every delay between the engine's render and the performer's ear that
/// the device does not report itself (for example the master bus plug-in delay of the monitored
/// mix), `input` every delay between the performer and the callback (device input latency plus
/// input-insert latency).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct LatencyModel {
    /// Device input latency.
    pub input: u32,
    /// Device output latency (plus the monitored mix's processing delay).
    pub output: u32,
    /// MIDI input latency: delay between a key press and the stream position its event is
    /// stamped with. Positions from `SampleClock::sample_at(host_ns)` already are the press
    /// time, so this is only the interface/driver transmission delay (often 0).
    pub midi_input: u32,
    /// Manual correction added to both compensations (positive = recordings move earlier).
    /// Calibrated loopback offsets go here.
    pub user_offset: i32,
}

impl LatencyModel {
    /// Audio latency model with no MIDI latency and no user offset.
    pub const fn new(input: u32, output: u32) -> Self {
        Self {
            input,
            output,
            midi_input: 0,
            user_offset: 0,
        }
    }

    /// Frames between the render of a timeline position and the capture of the audio played
    /// against it: `max(0, input + output + user_offset)`.
    pub fn audio_compensation(&self) -> i64 {
        (i64::from(self.input) + i64::from(self.output) + i64::from(self.user_offset)).max(0)
    }

    /// Frames between the render of a timeline position and the MIDI event played against it:
    /// `max(0, midi_input + output + user_offset)`.
    pub fn midi_compensation(&self) -> i64 {
        (i64::from(self.midi_input) + i64::from(self.output) + i64::from(self.user_offset)).max(0)
    }
}

/// Timeline position of input frame `frame` of a device block whose output started at timeline
/// sample `output_block_timeline_start`, for a contiguous rolling timeline:
/// `output_block_timeline_start + frame - compensation`.
///
/// This is the closed form of what [`TimelineHistory`] computes in general.
pub const fn compensated_position(
    output_block_timeline_start: i64,
    frame: u32,
    compensation: i64,
) -> i64 {
    output_block_timeline_start + frame as i64 - compensation
}

/// What the transport was doing during a stretch of device time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PieceKind {
    /// The history no longer covers this device time (overwritten).
    Unknown,
    /// Stopped or counting in (or before the recorder started).
    Idle,
    /// Rolling; `recording` = the transport recorded there (armed, inside punch, after pre-roll).
    Rolling {
        /// Recording was enabled for this stretch.
        recording: bool,
    },
}

/// One contiguous part of a looked-up device range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Piece {
    /// First frame, relative to the start of the looked-up range.
    pub offset: u32,
    /// Number of frames.
    pub frames: u32,
    /// Transport state.
    pub kind: PieceKind,
    /// Timeline sample of the first frame (rolling pieces).
    pub timeline_start: i64,
    /// Contiguity epoch: changes whenever the rolling timeline jumps (start, locate, loop wrap).
    pub epoch: u64,
    /// Loop wraps since the recorder started.
    pub wraps: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    device_start: i64,
    frames: i64,
    timeline_start: i64,
    rolling: bool,
    recording: bool,
    epoch: u64,
    wraps: u64,
}

impl Span {
    const EMPTY: Self = Self {
        device_start: 0,
        frames: 0,
        timeline_start: 0,
        rolling: false,
        recording: false,
        epoch: 0,
        wraps: 0,
    };

    fn device_end(&self) -> i64 {
        self.device_start + self.frames
    }
}

/// Ring of recent device-time -> timeline spans. Allocates only in [`TimelineHistory::new`].
#[derive(Debug)]
pub(crate) struct TimelineHistory {
    spans: Box<[Span]>,
    /// Physical index of the oldest span.
    oldest: usize,
    len: usize,
    /// Device frame after the newest span.
    end: i64,
    epoch: u64,
    wraps: u64,
    /// Spans were overwritten: device time before the oldest span is unknown.
    evicted: bool,
}

impl TimelineHistory {
    /// History holding at most `capacity` spans (at least 2).
    pub fn new(capacity: usize) -> Self {
        Self {
            spans: vec![Span::EMPTY; capacity.max(2)].into_boxed_slice(),
            oldest: 0,
            len: 0,
            end: 0,
            epoch: 0,
            wraps: 0,
            evicted: false,
        }
    }

    /// Device frame after the newest recorded frame (frames pushed so far).
    pub fn end(&self) -> i64 {
        self.end
    }

    fn at(&self, logical: usize) -> &Span {
        &self.spans[(self.oldest + logical) % self.spans.len()]
    }

    fn at_mut(&mut self, logical: usize) -> &mut Span {
        let n = self.spans.len();
        &mut self.spans[(self.oldest + logical) % n]
    }

    /// Appends the next segment of the device timeline. Real-time safe.
    pub fn push(&mut self, segment: &Segment) {
        if segment.frames == 0 {
            return;
        }
        let rolling = segment.is_rolling();
        let recording = rolling && segment.recording;
        let last = (self.len > 0).then(|| *self.at(self.len - 1));
        let continuous = last.is_some_and(|l| {
            l.rolling
                && rolling
                && !segment.discontinuity
                && l.timeline_start + l.frames == segment.start
        });
        // A rolling -> rolling timeline jump without the discontinuity flag can only be a loop
        // wrap whose flags were lost (the transport drops `looped`/`discontinuity` when the wrap
        // falls exactly on a block boundary); count it as a wrap all the same.
        let unflagged_wrap =
            rolling && !continuous && !segment.discontinuity && last.is_some_and(|l| l.rolling);
        if rolling && (segment.looped || unflagged_wrap) {
            self.wraps += 1;
        }
        if rolling && !continuous {
            self.epoch += 1;
        }
        let frames = i64::from(segment.frames);
        let (epoch, wraps) = (self.epoch, self.wraps);
        if let Some(l) = last
            && l.rolling == rolling
            && l.recording == recording
            && l.epoch == epoch
            && l.wraps == wraps
            && (!rolling || continuous)
        {
            self.at_mut(self.len - 1).frames += frames;
        } else {
            let span = Span {
                device_start: self.end,
                frames,
                timeline_start: segment.start,
                rolling,
                recording,
                epoch,
                wraps,
            };
            if self.len == self.spans.len() {
                self.spans[self.oldest] = span;
                self.oldest = (self.oldest + 1) % self.spans.len();
                self.evicted = true;
            } else {
                let at = (self.oldest + self.len) % self.spans.len();
                self.spans[at] = span;
                self.len += 1;
            }
        }
        self.end += frames;
    }

    /// Pieces covering device frames `from..from + frames`. Real-time safe; the walk is bounded by
    /// the number of spans.
    pub fn pieces(&self, from: i64, frames: u32) -> Pieces<'_> {
        // Last span starting at or before `from` (scan from the newest: lookups are recent).
        let mut idx = None;
        for logical in (0..self.len).rev() {
            if self.at(logical).device_start <= from {
                idx = Some(logical);
                break;
            }
        }
        Pieces {
            history: self,
            start: from,
            pos: from,
            end: from + i64::from(frames),
            idx,
        }
    }
}

/// Iterator returned by [`TimelineHistory::pieces`].
#[derive(Debug)]
pub(crate) struct Pieces<'a> {
    history: &'a TimelineHistory,
    start: i64,
    pos: i64,
    end: i64,
    /// Logical span index containing `pos`, `None` = before the oldest span.
    idx: Option<usize>,
}

impl Pieces<'_> {
    fn piece(&self, until: i64, kind: PieceKind, span: Option<&Span>) -> Piece {
        let offset = u32::try_from(self.pos - self.start).unwrap_or(u32::MAX);
        let frames = u32::try_from(until - self.pos).unwrap_or(0);
        match span {
            Some(s) => Piece {
                offset,
                frames,
                kind,
                timeline_start: s.timeline_start + (self.pos - s.device_start),
                epoch: s.epoch,
                wraps: s.wraps,
            },
            None => Piece {
                offset,
                frames,
                kind,
                timeline_start: 0,
                epoch: 0,
                wraps: 0,
            },
        }
    }
}

impl Iterator for Pieces<'_> {
    type Item = Piece;

    fn next(&mut self) -> Option<Piece> {
        let h = self.history;
        while self.pos < self.end {
            let Some(i) = self.idx else {
                // Before the oldest span (or no history at all).
                let until = if h.len > 0 {
                    h.at(0).device_start.min(self.end)
                } else {
                    self.end
                };
                let kind = if h.evicted {
                    PieceKind::Unknown
                } else {
                    PieceKind::Idle
                };
                let piece = self.piece(until.max(self.pos + 1).min(self.end), kind, None);
                self.pos += i64::from(piece.frames);
                self.idx = (h.len > 0).then_some(0);
                return Some(piece);
            };
            if i >= h.len {
                // Past the newest span: never happens when reading the past.
                let piece = self.piece(self.end, PieceKind::Unknown, None);
                self.pos = self.end;
                return Some(piece);
            }
            let span = *h.at(i);
            if self.pos >= span.device_end() {
                self.idx = Some(i + 1);
                continue;
            }
            let until = span.device_end().min(self.end);
            let kind = if span.rolling {
                PieceKind::Rolling {
                    recording: span.recording,
                }
            } else {
                PieceKind::Idle
            };
            let piece = self.piece(until, kind, Some(&span));
            self.pos = until;
            return Some(piece);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::SegmentKind;

    fn rolling(start: i64, frames: u32) -> Segment {
        Segment {
            offset: 0,
            frames,
            start,
            kind: SegmentKind::Rolling,
            discontinuity: false,
            looped: false,
            recording: true,
        }
    }

    fn stopped(at: i64, frames: u32) -> Segment {
        Segment {
            kind: SegmentKind::Stopped,
            recording: false,
            ..rolling(at, frames)
        }
    }

    fn collect(h: &TimelineHistory, from: i64, frames: u32) -> Vec<Piece> {
        h.pieces(from, frames).collect()
    }

    #[test]
    fn compensation_clamps_at_zero() {
        let mut l = LatencyModel::new(100, 200);
        assert_eq!(l.audio_compensation(), 300);
        l.user_offset = -50;
        l.midi_input = 10;
        assert_eq!(l.audio_compensation(), 250);
        assert_eq!(l.midi_compensation(), 160);
        l.user_offset = -1000;
        assert_eq!(l.audio_compensation(), 0);
        assert_eq!(l.midi_compensation(), 0);
    }

    #[test]
    fn contiguous_rolling_matches_closed_form() {
        let mut h = TimelineHistory::new(8);
        let mut first = rolling(5_000, 64);
        first.discontinuity = true;
        h.push(&first);
        for k in 1..100 {
            h.push(&rolling(5_000 + 64 * k, 64));
        }
        // Contiguous blocks merge into one span.
        assert_eq!(h.len, 1);
        let comp = 300;
        for block in 10..99i64 {
            let device = block * 64;
            let pieces = collect(&h, device - comp, 64);
            assert_eq!(pieces.len(), 1);
            let p = pieces[0];
            assert_eq!(p.kind, PieceKind::Rolling { recording: true });
            let output_block_start = 5_000 + block * 64;
            assert_eq!(
                p.timeline_start,
                compensated_position(output_block_start, 0, comp)
            );
        }
    }

    #[test]
    fn loop_wrap_maps_tail_to_previous_pass() {
        let mut h = TimelineHistory::new(8);
        // Pass 0: timeline 1000..1100, then wrap to 1000.
        let mut a = rolling(1000, 100);
        a.discontinuity = true;
        h.push(&a);
        let mut b = rolling(1000, 100);
        b.discontinuity = true;
        b.looped = true;
        h.push(&b);
        // Device 100..150 delayed by 30 -> device 70..120: 30 frames of pass 0, 20 of pass 1.
        let pieces = collect(&h, 70, 50);
        assert_eq!(pieces.len(), 2);
        assert_eq!((pieces[0].offset, pieces[0].frames), (0, 30));
        assert_eq!(pieces[0].timeline_start, 1070);
        assert_eq!(pieces[0].wraps, 0);
        assert_eq!((pieces[1].offset, pieces[1].frames), (30, 20));
        assert_eq!(pieces[1].timeline_start, 1000);
        assert_eq!(pieces[1].wraps, 1);
        assert_ne!(pieces[0].epoch, pieces[1].epoch);
    }

    #[test]
    fn unflagged_wrap_at_a_block_boundary_is_a_new_pass() {
        let mut h = TimelineHistory::new(8);
        let mut a = rolling(1000, 100);
        a.discontinuity = true;
        h.push(&a);
        // Next block starts back at the loop start without `looped`/`discontinuity`.
        h.push(&rolling(1000, 100));
        let pieces = collect(&h, 50, 100);
        assert_eq!(pieces.len(), 2);
        assert_eq!((pieces[0].wraps, pieces[1].wraps), (0, 1));
        assert_ne!(pieces[0].epoch, pieces[1].epoch);
        assert_eq!(pieces[1].timeline_start, 1000);
    }

    #[test]
    fn before_start_is_idle_and_eviction_is_unknown() {
        let mut h = TimelineHistory::new(2);
        h.push(&stopped(0, 10));
        let pieces = collect(&h, -5, 10);
        assert_eq!(pieces.len(), 2);
        assert_eq!(pieces[0].kind, PieceKind::Idle);
        assert_eq!(pieces[0].frames, 5);
        assert_eq!(pieces[1].kind, PieceKind::Idle);
        // Alternate states so nothing merges; capacity 2 evicts.
        h.push(&rolling(0, 10));
        h.push(&stopped(10, 10));
        let pieces = collect(&h, 0, 30);
        assert_eq!(pieces[0].kind, PieceKind::Unknown);
        assert_eq!(pieces[0].frames, 10);
        assert_eq!(pieces[1].kind, PieceKind::Rolling { recording: true });
        assert_eq!(pieces[2].kind, PieceKind::Idle);
        let total: u32 = pieces.iter().map(|p| p.frames).sum();
        assert_eq!(total, 30);
    }

    #[test]
    fn punch_split_keeps_epoch() {
        let mut h = TimelineHistory::new(8);
        let mut a = rolling(0, 10);
        a.recording = false;
        a.discontinuity = true;
        h.push(&a);
        h.push(&rolling(10, 10));
        let pieces = collect(&h, 0, 20);
        assert_eq!(pieces.len(), 2);
        assert_eq!(pieces[0].kind, PieceKind::Rolling { recording: false });
        assert_eq!(pieces[1].kind, PieceKind::Rolling { recording: true });
        assert_eq!(pieces[0].epoch, pieces[1].epoch);
        assert_eq!(pieces[1].timeline_start, 10);
    }
}
