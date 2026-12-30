//! Take folders, comping and loop-recording passes (matches the 1.x take model
//! and loop conversion).
//!
//! A [`TakeFolder`] belongs to one track and one beat range. It keeps every take of that range
//! and the comp: the segments that say which take plays where. The comp is rendered into
//! ordinary clips ([`TakeFolder::audio_comp`], [`TakeFolder::midi_comp`]), so playback needs no
//! take-specific path on the audio thread.
//!
//! Loop recording is one linear take with the transport wrapping underneath it; afterwards it
//! is cut into one take per pass ([`split_loop_audio`], [`split_loop_midi`]) and the last pass
//! is comped ([`TakeFolder::from_passes`]).
//!
//! Everything here is plain data and pure functions for the control thread. A take is known by
//! its id and its span only; the application keeps the clip that belongs to the id.

use super::retro::RetroMidiEvent;

const EPSILON: f64 = 1.0e-7;
const BEAT_TOLERANCE: f64 = 1.0e-6;
/// A pass shorter than this fraction of the loop (a late stop) is dropped.
pub const SHORT_PASS_FRACTION: f64 = 0.25;
/// Shortest loop that is split into passes, in beats.
pub const MIN_LOOP_BEATS: f64 = 0.25;
/// Crossfade of audio comp boundaries when the folder does not say, in milliseconds.
pub const DEFAULT_CROSSFADE_MS: f64 = 10.0;
/// Fade at a comp edge that is neither joined nor the comp's outer edge, in milliseconds.
pub const INNER_EDGE_FADE_MS: f64 = 4.0;

/// Identity of a take inside its folder. Never 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TakeId(pub u64);

/// One take: its span on the absolute timeline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Take {
    /// Identity.
    pub id: TakeId,
    /// Start on the timeline, in beats.
    pub start_beat: f64,
    /// Length in beats.
    pub length_beat: f64,
    /// Loop pass it came from (0 = first).
    pub pass: u32,
    /// Left out of automatic comping by the user.
    pub excluded: bool,
    /// Last automatic comp score `0..=1`; `None` when not rated.
    pub score: Option<f32>,
}

impl Take {
    /// A take of a span, not rated.
    pub const fn new(id: TakeId, start_beat: f64, length_beat: f64, pass: u32) -> Self {
        Self {
            id,
            start_beat,
            length_beat,
            pass,
            excluded: false,
            score: None,
        }
    }

    /// End on the timeline, in beats.
    pub fn end_beat(&self) -> f64 {
        self.start_beat + self.length_beat
    }
}

/// One stretch of the comp: `take` plays in `start_beat..end_beat`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompSegment {
    /// Start, in beats.
    pub start_beat: f64,
    /// End, in beats.
    pub end_beat: f64,
    /// The take that plays.
    pub take: TakeId,
    /// Phrase score of an automatic choice; `None` for a user swipe.
    pub score: Option<f32>,
}

impl CompSegment {
    /// A user-chosen segment.
    pub const fn new(start_beat: f64, end_beat: f64, take: TakeId) -> Self {
        Self {
            start_beat,
            end_beat,
            take,
            score: None,
        }
    }

    /// Length in beats.
    pub fn length(&self) -> f64 {
        self.end_beat - self.start_beat
    }
}

/// The takes of one beat range of one track, and their comp.
#[derive(Debug, Clone, PartialEq)]
pub struct TakeFolder {
    /// Start of the range, in beats.
    pub start_beat: f64,
    /// End of the range, in beats.
    pub end_beat: f64,
    /// Oldest first; lanes draw the newest on top.
    pub takes: Vec<Take>,
    /// Sorted, non-overlapping, inside the range (after [`normalise_comp`](Self::normalise_comp)).
    pub comp: Vec<CompSegment>,
    /// Crossfade of audio comp boundaries, in milliseconds.
    pub crossfade_ms: f64,
}

/// One clip of a rendered audio comp.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioCompClip {
    /// The take it plays.
    pub take: TakeId,
    /// Clip start on the timeline, in beats.
    pub start_beat: f64,
    /// Clip length in beats.
    pub length_beat: f64,
    /// Where the clip starts inside the take, in beats from the take's start.
    pub take_offset_beats: f64,
    /// Equal-power fade-in length in beats.
    pub fade_in_beats: f64,
    /// Equal-power fade-out length in beats.
    pub fade_out_beats: f64,
    /// The fade-in is a crossfade with the previous clip.
    pub joined_left: bool,
    /// The fade-out is a crossfade with the next clip.
    pub joined_right: bool,
}

/// One clip of a rendered MIDI comp.
#[derive(Debug, Clone, PartialEq)]
pub struct MidiCompClip {
    /// The take it plays.
    pub take: TakeId,
    /// Clip start on the timeline, in beats.
    pub start_beat: f64,
    /// Clip length in beats.
    pub length_beat: f64,
    /// The notes it keeps.
    pub notes: Vec<CompNote>,
}

/// A note of a rendered MIDI comp or of a loop pass.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompNote {
    /// Index of the note in the take's (or the merged clip's) note list.
    pub index: usize,
    /// Start in beats from the clip (or pass) start.
    pub start_beat: f64,
    /// Length in beats, cut at the clip (or loop) end.
    pub length_beat: f64,
}

/// Beat length of `ms` at `bpm`.
pub fn ms_to_beats(ms: f64, bpm: f64) -> f64 {
    ms / 1000.0 * bpm.max(1.0) / 60.0
}

impl TakeFolder {
    /// An empty folder over a range.
    pub const fn new(start_beat: f64, end_beat: f64) -> Self {
        Self {
            start_beat,
            end_beat,
            takes: Vec::new(),
            comp: Vec::new(),
            crossfade_ms: DEFAULT_CROSSFADE_MS,
        }
    }

    /// The folder of a loop recording (legacy loop conversion): one take per pass over the loop
    /// range, numbered from `first_id`, and the last pass comped over the whole range. `None`
    /// for fewer than two passes: a recording that never wrapped stays an ordinary clip.
    pub fn from_passes(window: &LoopWindow, passes: &[LoopPass], first_id: u64) -> Option<Self> {
        if passes.len() < 2 || first_id == 0 {
            return None;
        }
        let mut folder = Self::new(window.start_beat, window.end_beat);
        for (pass, id) in passes.iter().zip(first_id..) {
            folder.takes.push(Take::new(
                TakeId(id),
                pass.start_beat,
                pass.length_beat,
                u32::try_from(folder.takes.len()).unwrap_or(u32::MAX),
            ));
        }
        let last = folder.takes.last()?.id;
        folder
            .comp
            .push(CompSegment::new(folder.start_beat, folder.end_beat, last));
        Some(folder)
    }

    /// Length of the range in beats.
    pub fn length(&self) -> f64 {
        self.end_beat - self.start_beat
    }

    /// The take with `id`.
    pub fn find(&self, id: TakeId) -> Option<&Take> {
        self.takes.iter().find(|t| t.id == id)
    }

    /// Lane of a take (0 = oldest).
    pub fn lane_of(&self, id: TakeId) -> Option<usize> {
        self.takes.iter().position(|t| t.id == id)
    }

    /// The take the comp plays at `beat`.
    pub fn take_at(&self, beat: f64) -> Option<TakeId> {
        self.comp
            .iter()
            .find(|s| beat >= s.start_beat && beat < s.end_beat)
            .map(|s| s.take)
    }

    /// Sorts the comp, clips it to the folder, drops empty segments and segments of unknown
    /// takes, trims overlaps (a later segment starts where the earlier one ends) and joins
    /// neighbours that play the same take back to back (the joined score is the lower one, or
    /// none when either was a user choice).
    pub fn normalise_comp(&mut self) {
        let (lo, hi) = (self.start_beat, self.end_beat.max(self.start_beat));
        let mut kept: Vec<CompSegment> = self
            .comp
            .iter()
            .map(|s| CompSegment {
                start_beat: s.start_beat.clamp(lo, hi),
                end_beat: s.end_beat.clamp(lo, hi),
                ..*s
            })
            .filter(|s| s.length() > EPSILON && self.find(s.take).is_some())
            .collect();
        kept.sort_by(|a, b| a.start_beat.total_cmp(&b.start_beat));
        let mut merged: Vec<CompSegment> = Vec::with_capacity(kept.len());
        for mut segment in kept {
            if let Some(last) = merged.last_mut() {
                if segment.start_beat < last.end_beat - EPSILON {
                    segment.start_beat = last.end_beat;
                }
                if segment.length() <= EPSILON {
                    continue;
                }
                if last.take == segment.take && (last.end_beat - segment.start_beat).abs() < EPSILON
                {
                    last.end_beat = segment.end_beat;
                    last.score = match (last.score, segment.score) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        _ => None,
                    };
                    continue;
                }
            }
            merged.push(segment);
        }
        self.comp = merged;
    }

    /// Swipe comping: `a..b` (either order) now plays `take`; segments under it are trimmed or
    /// split. Returns `true` when the comp changed.
    pub fn swipe(&mut self, take: TakeId, a: f64, b: f64) -> bool {
        if self.find(take).is_none() || !(a.is_finite() && b.is_finite()) {
            return false;
        }
        let (lo, hi) = (self.start_beat, self.end_beat.max(self.start_beat));
        let (from, to) = (a.min(b).clamp(lo, hi), a.max(b).clamp(lo, hi));
        if to - from < BEAT_TOLERANCE {
            return false;
        }
        let before = self.comp.clone();
        let mut next = Vec::with_capacity(before.len() + 2);
        for segment in &before {
            if segment.end_beat <= from || segment.start_beat >= to {
                next.push(*segment);
                continue;
            }
            if segment.start_beat < from {
                next.push(CompSegment {
                    end_beat: from,
                    ..*segment
                });
            }
            if segment.end_beat > to {
                next.push(CompSegment {
                    start_beat: to,
                    ..*segment
                });
            }
        }
        next.push(CompSegment::new(from, to, take));
        self.comp = next;
        self.normalise_comp();
        self.comp != before
    }

    /// The comp becomes one take over its whole span inside the folder. Returns `true` when the
    /// comp changed.
    pub fn use_whole_take(&mut self, take: TakeId) -> bool {
        let Some(found) = self.find(take).copied() else {
            return false;
        };
        let before = core::mem::take(&mut self.comp);
        self.comp.push(CompSegment::new(
            self.start_beat.max(found.start_beat),
            self.end_beat.min(found.end_beat()),
            take,
        ));
        self.normalise_comp();
        self.comp != before
    }

    /// Removes a take. Its comp segments fall back to the newest remaining take that covers
    /// them, so deleting never leaves an audible hole by surprise; a segment nothing covers
    /// goes. Returns `false` when the folder has no such take.
    pub fn remove_take(&mut self, take: TakeId) -> bool {
        let Some(lane) = self.lane_of(take) else {
            return false;
        };
        self.takes.remove(lane);
        for segment in self.comp.iter_mut().filter(|s| s.take == take) {
            let cover = self.takes.iter().rev().find(|t| {
                t.start_beat <= segment.start_beat + BEAT_TOLERANCE
                    && t.end_beat() >= segment.end_beat - BEAT_TOLERANCE
            });
            segment.score = None;
            // A segment without a cover keeps the removed id and is dropped by the normalise.
            if let Some(cover) = cover {
                segment.take = cover.id;
            }
        }
        self.normalise_comp();
        true
    }

    /// The comp boundary nearest to `beat` within `tolerance` beats, for dragging the edge
    /// between two segments: the index of the segment on its left.
    pub fn boundary_near(&self, beat: f64, tolerance: f64) -> Option<usize> {
        let mut best = None;
        let mut best_distance = tolerance;
        for (index, pair) in self.comp.windows(2).enumerate() {
            let [left, right] = pair else { continue };
            if (left.end_beat - right.start_beat).abs() > BEAT_TOLERANCE {
                continue;
            }
            let distance = (left.end_beat - beat).abs();
            if distance <= best_distance {
                best_distance = distance;
                best = Some(index);
            }
        }
        best
    }

    /// Moves the boundary between the segments `index` and `index + 1` to `beat`, keeping both
    /// at least `minimum_beats` long and inside their takes. Both become user choices. Returns
    /// `true` when the boundary moved.
    pub fn move_boundary(&mut self, index: usize, beat: f64, minimum_beats: f64) -> bool {
        let (Some(left), Some(right)) = (
            self.comp.get(index).copied(),
            self.comp.get(index + 1).copied(),
        ) else {
            return false;
        };
        let mut lo = left.start_beat + minimum_beats;
        let mut hi = right.end_beat - minimum_beats;
        if let Some(take) = self.find(left.take) {
            hi = hi.min(take.end_beat());
        }
        if let Some(take) = self.find(right.take) {
            lo = lo.max(take.start_beat);
        }
        if hi < lo || !beat.is_finite() {
            return false;
        }
        let target = beat.clamp(lo, hi);
        if (target - left.end_beat).abs() < 1.0e-9 {
            return false;
        }
        for (slot, start) in [(index, false), (index + 1, true)] {
            if let Some(segment) = self.comp.get_mut(slot) {
                if start {
                    segment.start_beat = target;
                } else {
                    segment.end_beat = target;
                }
                segment.score = None;
            }
        }
        true
    }

    /// The comp as audio clips. Every inner boundary overlaps both neighbours by half the
    /// crossfade and fades them equal-power over the overlap, so cuts are click-free. The
    /// comp's outer edges keep the take's own fades (`take_fades`: fade-in and fade-out beats
    /// of a take); an edge next to a gap gets [`INNER_EDGE_FADE_MS`]. A fade is never longer
    /// than half its clip.
    pub fn audio_comp(
        &self,
        bpm: f64,
        take_fades: impl Fn(TakeId) -> (f64, f64),
    ) -> Vec<AudioCompClip> {
        let crossfade = ms_to_beats(self.crossfade_ms, bpm).max(0.0);
        let edge = ms_to_beats(INNER_EDGE_FADE_MS, bpm);
        let joined = |a: Option<&CompSegment>, b: Option<&CompSegment>| match (a, b) {
            (Some(a), Some(b)) => (a.end_beat - b.start_beat).abs() < BEAT_TOLERANCE,
            _ => false,
        };
        let mut clips = Vec::with_capacity(self.comp.len());
        for (index, segment) in self.comp.iter().enumerate() {
            let Some(take) = self.find(segment.take) else {
                continue;
            };
            let previous = index.checked_sub(1).and_then(|i| self.comp.get(i));
            let next = self.comp.get(index + 1);
            let joined_left = joined(previous, Some(segment));
            let joined_right = joined(Some(segment), next);
            let start = (segment.start_beat - if joined_left { crossfade * 0.5 } else { 0.0 })
                .max(take.start_beat);
            let end = (segment.end_beat + if joined_right { crossfade * 0.5 } else { 0.0 })
                .min(take.end_beat());
            let length = end - start;
            if length < BEAT_TOLERANCE {
                continue;
            }
            let (own_in, own_out) = take_fades(take.id);
            let fade_in = if joined_left {
                crossfade
            } else if index == 0 {
                own_in
            } else {
                edge
            };
            let fade_out = if joined_right {
                crossfade
            } else if next.is_none() {
                own_out
            } else {
                edge
            };
            clips.push(AudioCompClip {
                take: take.id,
                start_beat: start,
                length_beat: length,
                take_offset_beats: start - take.start_beat,
                fade_in_beats: fade_in.clamp(0.0, length * 0.5),
                fade_out_beats: fade_out.clamp(0.0, length * 0.5),
                joined_left,
                joined_right,
            });
        }
        clips
    }

    /// The comp as MIDI clips: each segment keeps the notes of its take that start inside it,
    /// cut at the segment end (never shorter than 0.001 beat). `notes` yields a take's notes as
    /// `(start beat from the take's start, length in beats)`.
    pub fn midi_comp<N>(&self, notes: impl Fn(TakeId) -> N) -> Vec<MidiCompClip>
    where
        N: IntoIterator<Item = (f64, f64)>,
    {
        self.comp
            .iter()
            .filter_map(|segment| {
                let take = self.find(segment.take)?;
                let kept = notes(take.id)
                    .into_iter()
                    .enumerate()
                    .filter_map(|(index, (start, length))| {
                        let absolute = take.start_beat + start;
                        let inside = absolute >= segment.start_beat - 1.0e-9
                            && absolute < segment.end_beat - 1.0e-9;
                        inside.then(|| CompNote {
                            index,
                            start_beat: absolute - segment.start_beat,
                            length_beat: length.min(segment.end_beat - absolute).max(1.0e-3),
                        })
                    })
                    .collect();
                Some(MidiCompClip {
                    take: take.id,
                    start_beat: segment.start_beat,
                    length_beat: segment.length(),
                    notes: kept,
                })
            })
            .collect()
    }
}

/// The loop range a recording ran under.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoopWindow {
    /// Loop start, in beats.
    pub start_beat: f64,
    /// Loop end, in beats.
    pub end_beat: f64,
}

impl LoopWindow {
    /// Loop length in beats.
    pub fn length(&self) -> f64 {
        self.end_beat - self.start_beat
    }

    /// `true` for a finite loop of at least [`MIN_LOOP_BEATS`].
    pub fn valid(&self) -> bool {
        self.start_beat.is_finite() && self.end_beat.is_finite() && self.length() >= MIN_LOOP_BEATS
    }
}

/// One pass of a loop recording.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoopPass {
    /// Where the pass sits on the timeline, in beats.
    pub start_beat: f64,
    /// Its length in beats.
    pub length_beat: f64,
    /// Where it starts inside the linear recording, in beats from the recording's start.
    pub source_offset_beats: f64,
}

/// A linear loop recording cut into passes.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LoopSplit {
    /// Beats recorded before the loop start (0 when none); they stay an ordinary clip at the
    /// recording's start.
    pub pre_roll_beats: f64,
    /// The passes, oldest first. Empty when the recording never wrapped.
    pub passes: Vec<LoopPass>,
}

/// Cuts a linear loop recording (one file, the transport wrapping underneath it) that started
/// at `start_beat` and is `length_beat` long into one pass per loop round. A last pass shorter
/// than [`SHORT_PASS_FRACTION`] of the loop (a late stop) is dropped unless it is the only one.
/// A recording that never reached the loop end, or an invalid loop, has no passes.
pub fn split_loop_audio(start_beat: f64, length_beat: f64, window: &LoopWindow) -> LoopSplit {
    let mut split = LoopSplit::default();
    let never_wrapped = start_beat >= window.end_beat - BEAT_TOLERANCE
        || start_beat + length_beat <= window.end_beat + BEAT_TOLERANCE;
    if !window.valid() || !start_beat.is_finite() || !length_beat.is_finite() || never_wrapped {
        return split;
    }
    let mut consumed = 0.0;
    if start_beat < window.start_beat - BEAT_TOLERANCE {
        consumed = window.start_beat - start_beat;
        if consumed > 1.0e-3 {
            split.pre_roll_beats = consumed;
        }
    }
    while consumed < length_beat - BEAT_TOLERANCE {
        let timeline_start = if split.passes.is_empty() {
            start_beat.max(window.start_beat)
        } else {
            window.start_beat
        };
        let span = (window.end_beat - timeline_start).min(length_beat - consumed);
        if span <= BEAT_TOLERANCE {
            break;
        }
        split.passes.push(LoopPass {
            start_beat: timeline_start,
            length_beat: span,
            source_offset_beats: consumed,
        });
        consumed += span;
    }
    if split.passes.len() > 1
        && split
            .passes
            .last()
            .is_some_and(|p| p.length_beat < window.length() * SHORT_PASS_FRACTION)
    {
        split.passes.pop();
    }
    split
}

/// When and where a MIDI loop recording ran.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MidiLoopTiming {
    /// Transport beat when recording started.
    pub record_start_beat: f64,
    /// Wall clock when recording started, in milliseconds (the clock of
    /// [`RetroMidiEvent::wall_ms`]).
    pub record_start_wall_ms: f64,
    /// Wall clock when recording stopped.
    pub stop_wall_ms: f64,
    /// Tempo of the recording.
    pub bpm: f64,
}

/// A merged MIDI loop recording told apart into passes.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MidiLoopSplit {
    /// Per pass, oldest first: the notes with their start from the loop start.
    pub passes: Vec<Vec<CompNote>>,
    /// Indices of the notes played before the loop start; they stay an ordinary clip.
    pub pre_roll: Vec<usize>,
}

/// A note-on of the retrospective ring while a loop recording is told apart.
struct NoteOn {
    note: u8,
    beat: f64,
    /// `None`: played before the loop start.
    pass: Option<i64>,
    used: bool,
}

/// Tells the passes of a merged MIDI loop recording apart.
///
/// A MIDI loop recording merges every pass into one clip, so the notes themselves do not say
/// which pass they belong to. The retrospective ring does: each note is matched to the note-on
/// event that played it (same pitch, within half a beat, around the loop seam too), and the
/// event's wall-clock time gives the pass.
///
/// `notes` are the merged clip's notes as `(pitch, absolute start beat, length in beats)`;
/// `events` the ring's events since recording started. Notes of one pitch are in the order they
/// were played in, like the events: each takes the first note-on in reach that is still free. A
/// note without a matching event goes to the last pass. Notes are cut at the loop end; a note
/// left shorter than 0.0001 beat is dropped. A late stop that leaves a short, empty last pass
/// does not count. `None` for an invalid loop or fewer than two passes.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "pass numbers: small non-negative values, saturating casts"
)]
pub fn split_loop_midi(
    notes: &[(u8, f64, f64)],
    events: &[RetroMidiEvent],
    window: &LoopWindow,
    timing: &MidiLoopTiming,
) -> Option<MidiLoopSplit> {
    if !window.valid() {
        return None;
    }
    let length = window.length();
    let linear_at = |wall_ms: f64| {
        timing.record_start_beat + (wall_ms - timing.record_start_wall_ms) / 60_000.0 * timing.bpm
    };
    let linear_stop = linear_at(timing.stop_wall_ms);
    if !linear_stop.is_finite() || linear_stop <= window.start_beat {
        return None;
    }
    let pass_count = ((linear_stop - window.start_beat) / length).floor() as usize + 1;
    if pass_count < 2 {
        return None;
    }

    let mut ons: Vec<NoteOn> = events
        .iter()
        .filter(|e| e.is_note_on() && e.wall_ms >= timing.record_start_wall_ms - 50.0)
        .map(|e| NoteOn {
            note: e.note(),
            beat: e.beat,
            pass: (e.beat >= window.start_beat - BEAT_TOLERANCE)
                .then(|| (((linear_at(e.wall_ms) - e.beat) / length).round() as i64).max(0)),
            used: false,
        })
        .collect();

    let mut split = MidiLoopSplit {
        passes: vec![Vec::new(); pass_count],
        pre_roll: Vec::new(),
    };
    let last_pass = i64::try_from(pass_count - 1).unwrap_or(i64::MAX);
    for (index, &(pitch, beat, note_length)) in notes.iter().enumerate() {
        let matched = ons.iter_mut().find(|on| {
            if on.used || on.note != pitch {
                return false;
            }
            let mut distance = (beat - on.beat).abs();
            if beat >= window.start_beat && on.beat >= window.start_beat {
                distance = distance.min(length - distance);
            }
            distance <= 0.5
        });
        let mut pass = Some(last_pass);
        if let Some(on) = matched {
            on.used = true;
            // Heard position against arrival: latency compensation can move a note across
            // the loop seam.
            let delta = beat - on.beat;
            pass = on.pass.map(|p| {
                if delta > length * 0.5 {
                    p - 1
                } else if delta < -length * 0.5 {
                    p + 1
                } else {
                    p
                }
            });
        }
        let pass = match pass {
            Some(pass) if pass >= 0 && beat >= window.start_beat - BEAT_TOLERANCE => pass,
            _ => {
                split.pre_roll.push(index);
                continue;
            }
        };
        let start = beat - window.start_beat;
        let cut = note_length.min(length - start);
        if cut <= 1.0e-4 {
            continue;
        }
        let slot = usize::try_from(pass.min(last_pass)).unwrap_or(0);
        if let Some(pass_notes) = split.passes.get_mut(slot) {
            pass_notes.push(CompNote {
                index,
                start_beat: start,
                length_beat: cut,
            });
        }
    }
    // A late stop leaves a short, usually empty, last pass.
    let last_span = linear_stop - (window.start_beat + (pass_count - 1) as f64 * length);
    if last_span < length * SHORT_PASS_FRACTION && split.passes.last().is_some_and(Vec::is_empty) {
        split.passes.pop();
    }
    (split.passes.len() >= 2).then_some(split)
}

#[cfg(test)]
#[allow(
    clippy::float_cmp,
    reason = "beats in these tests are small dyadic numbers, compared exactly"
)]
mod tests {
    use super::*;

    const LOOP: LoopWindow = LoopWindow {
        start_beat: 4.0,
        end_beat: 8.0,
    };

    fn folder() -> TakeFolder {
        let mut folder = TakeFolder::new(4.0, 8.0);
        for id in 1..=3 {
            folder.takes.push(Take::new(
                TakeId(id),
                4.0,
                4.0,
                u32::try_from(id - 1).unwrap_or(0),
            ));
        }
        folder.comp.push(CompSegment::new(4.0, 8.0, TakeId(3)));
        folder
    }

    fn comp(folder: &TakeFolder) -> Vec<(f64, f64, u64)> {
        folder
            .comp
            .iter()
            .map(|s| (s.start_beat, s.end_beat, s.take.0))
            .collect()
    }

    #[test]
    fn normalise_sorts_clips_trims_and_joins() {
        let mut f = folder();
        f.comp = vec![
            CompSegment::new(6.0, 9.0, TakeId(2)),
            CompSegment::new(2.0, 5.0, TakeId(1)),
            CompSegment::new(5.0, 6.5, TakeId(1)),
            CompSegment::new(7.0, 7.0, TakeId(3)),
            CompSegment::new(4.0, 8.0, TakeId(9)),
        ];
        f.comp[1].score = Some(0.8);
        f.comp[2].score = Some(0.6);
        f.normalise_comp();
        // Take 1 is joined (lower score kept); take 2 starts where it ends; the empty and the
        // unknown segment are gone; everything is inside the folder.
        assert_eq!(comp(&f), [(4.0, 6.5, 1), (6.5, 8.0, 2)]);
        assert_eq!(f.comp[0].score, Some(0.6));
        assert_eq!(f.take_at(6.5), Some(TakeId(2)));
        assert_eq!(f.take_at(8.0), None);
        assert_eq!(f.lane_of(TakeId(2)), Some(1));
        // Joining a rated with a user segment is a user segment.
        f.comp = vec![
            CompSegment {
                score: Some(0.5),
                ..CompSegment::new(4.0, 5.0, TakeId(1))
            },
            CompSegment::new(5.0, 6.0, TakeId(1)),
        ];
        f.normalise_comp();
        assert_eq!(f.comp, [CompSegment::new(4.0, 6.0, TakeId(1))]);
    }

    #[test]
    fn swipe_splits_and_trims_the_segments_under_it() {
        let mut f = folder();
        // In the middle of take 3, in reverse order.
        assert!(f.swipe(TakeId(1), 6.0, 5.0));
        assert_eq!(comp(&f), [(4.0, 5.0, 3), (5.0, 6.0, 1), (6.0, 8.0, 3)]);
        // Over a boundary and beyond the folder end.
        assert!(f.swipe(TakeId(2), 5.5, 20.0));
        assert_eq!(comp(&f), [(4.0, 5.0, 3), (5.0, 5.5, 1), (5.5, 8.0, 2)]);
        // The same swipe again changes nothing; neither does an unknown take or an empty range.
        assert!(!f.swipe(TakeId(2), 5.5, 8.0));
        assert!(!f.swipe(TakeId(7), 4.0, 8.0));
        assert!(!f.swipe(TakeId(1), 5.0, 5.0));
        assert!(!f.swipe(TakeId(1), f64::NAN, 5.0));
        // Swiping the neighbour's take joins.
        assert!(f.swipe(TakeId(3), 5.0, 5.5));
        assert_eq!(comp(&f), [(4.0, 5.5, 3), (5.5, 8.0, 2)]);
        assert!(f.use_whole_take(TakeId(1)));
        assert_eq!(comp(&f), [(4.0, 8.0, 1)]);
        assert!(!f.use_whole_take(TakeId(1)));
        assert!(!f.use_whole_take(TakeId(7)));
    }

    #[test]
    fn removing_a_take_falls_back_to_the_newest_cover() {
        let mut f = folder();
        // Take 4 only covers the second half.
        f.takes.push(Take::new(TakeId(4), 6.0, 2.0, 3));
        f.comp = vec![
            CompSegment::new(4.0, 6.0, TakeId(2)),
            CompSegment {
                score: Some(0.9),
                ..CompSegment::new(6.0, 8.0, TakeId(2))
            },
        ];
        assert!(f.remove_take(TakeId(2)));
        assert!(!f.remove_take(TakeId(2)));
        // First half: take 3 (4 does not cover it); second half: take 4, the newest.
        assert_eq!(comp(&f), [(4.0, 6.0, 3), (6.0, 8.0, 4)]);
        assert_eq!(f.comp[1].score, None);
        // Nothing covers: the segment goes.
        let mut f = TakeFolder::new(0.0, 4.0);
        f.takes.push(Take::new(TakeId(1), 0.0, 4.0, 0));
        f.takes.push(Take::new(TakeId(2), 0.0, 1.0, 1));
        f.comp.push(CompSegment::new(0.0, 4.0, TakeId(1)));
        assert!(f.remove_take(TakeId(1)));
        assert!(f.comp.is_empty());
    }

    #[test]
    fn boundaries_are_found_and_moved_within_limits() {
        let mut f = folder();
        f.takes.push(Take::new(TakeId(4), 4.0, 2.5, 3));
        f.comp = vec![
            CompSegment::new(4.0, 5.0, TakeId(4)),
            CompSegment {
                score: Some(0.7),
                ..CompSegment::new(5.0, 7.0, TakeId(2))
            },
            // A gap before this one: no boundary to drag.
            CompSegment::new(7.5, 8.0, TakeId(3)),
        ];
        assert_eq!(f.boundary_near(5.1, 0.25), Some(0));
        assert_eq!(f.boundary_near(5.5, 0.25), None);
        assert_eq!(f.boundary_near(7.0, 0.25), None);
        assert!(f.move_boundary(0, 6.0, 0.25));
        assert_eq!(comp(&f)[..2], [(4.0, 6.0, 4), (6.0, 7.0, 2)]);
        assert_eq!(f.comp[1].score, None);
        // Take 4 ends at 6.5; the right segment keeps a quarter beat.
        assert!(f.move_boundary(0, 7.5, 0.25));
        assert_eq!(f.comp[0].end_beat, 6.5);
        assert!(!f.move_boundary(0, 6.5, 0.25), "already there");
        assert!(f.move_boundary(0, 0.0, 0.25));
        assert_eq!(f.comp[0].end_beat, 4.25);
        assert!(!f.move_boundary(2, 5.0, 0.25));
        assert!(!f.move_boundary(0, f64::NAN, 0.25));
    }

    #[test]
    fn audio_comp_crossfades_inner_boundaries() {
        let mut f = folder();
        f.comp = vec![
            CompSegment::new(4.0, 5.0, TakeId(1)),
            CompSegment::new(5.0, 6.0, TakeId(2)),
            // A gap, then the tail.
            CompSegment::new(7.0, 8.0, TakeId(3)),
        ];
        // 120 bpm: 10 ms is 0.02 beat, 4 ms 0.008.
        let clips = f.audio_comp(120.0, |_| (0.25, 0.125));
        assert_eq!(clips.len(), 3);
        let near = |a: f64, b: f64| (a - b).abs() < 1e-9;
        // First clip: own fade-in, crossfade out, extended by half the crossfade.
        assert_eq!(
            (clips[0].start_beat, clips[0].take_offset_beats),
            (4.0, 0.0)
        );
        assert!(near(clips[0].length_beat, 1.01));
        assert!(near(clips[0].fade_in_beats, 0.25) && near(clips[0].fade_out_beats, 0.02));
        assert!(!clips[0].joined_left && clips[0].joined_right);
        // Second: starts half a crossfade early inside its take; ends at a gap with 4 ms.
        assert!(near(clips[1].start_beat, 4.99) && near(clips[1].take_offset_beats, 0.99));
        assert!(near(clips[1].length_beat, 1.01));
        assert!(near(clips[1].fade_in_beats, 0.02) && near(clips[1].fade_out_beats, 0.008));
        // Third: after the gap 4 ms in, the take's own fade-out at the comp's end.
        assert!(near(clips[2].fade_in_beats, 0.008) && near(clips[2].fade_out_beats, 0.125));
        assert_eq!(clips[2].take_offset_beats, 3.0);
        // The two crossfading clips overlap by exactly the crossfade.
        let overlap = clips[0].start_beat + clips[0].length_beat - clips[1].start_beat;
        assert!(near(overlap, 0.02));

        // Fades never exceed half a clip; a take that ends at the boundary is not extended.
        let mut f = TakeFolder::new(0.0, 2.0);
        f.crossfade_ms = 2_000.0;
        f.takes.push(Take::new(TakeId(1), 0.0, 1.0, 0));
        f.takes.push(Take::new(TakeId(2), 0.0, 2.0, 1));
        f.comp = vec![
            CompSegment::new(0.0, 1.0, TakeId(1)),
            CompSegment::new(1.0, 2.0, TakeId(2)),
        ];
        let clips = f.audio_comp(60.0, |_| (0.0, 0.0));
        assert_eq!(clips[0].length_beat, 1.0);
        assert_eq!(clips[0].fade_out_beats, 0.5);
        assert_eq!((clips[1].start_beat, clips[1].length_beat), (0.0, 2.0));
        assert_eq!(clips[1].fade_in_beats, 1.0);
    }

    #[test]
    fn midi_comp_keeps_the_notes_that_start_in_a_segment() {
        let mut f = folder();
        f.comp = vec![
            CompSegment::new(4.0, 6.0, TakeId(1)),
            CompSegment::new(6.0, 8.0, TakeId(2)),
        ];
        // Both takes: notes at beats 4.5, 5.5 (long), 6.0 and 7.9 of the timeline.
        let notes = |_| vec![(0.5, 0.25), (1.5, 2.0), (2.0, 0.5), (3.9, 1.0)];
        let clips = f.midi_comp(notes);
        assert_eq!(clips.len(), 2);
        assert_eq!((clips[0].start_beat, clips[0].length_beat), (4.0, 2.0));
        assert_eq!(
            clips[0].notes,
            [
                CompNote {
                    index: 0,
                    start_beat: 0.5,
                    length_beat: 0.25
                },
                // Cut at the segment end.
                CompNote {
                    index: 1,
                    start_beat: 1.5,
                    length_beat: 0.5
                },
            ]
        );
        assert_eq!(clips[1].notes.len(), 2);
        assert_eq!(
            (clips[1].notes[0].index, clips[1].notes[0].start_beat),
            (2, 0.0)
        );
        assert!((clips[1].notes[1].length_beat - 0.1).abs() < 1e-9);
    }

    #[test]
    fn a_linear_loop_recording_is_cut_into_passes() {
        // Started a beat before the loop, ran three and a half rounds.
        let split = split_loop_audio(3.0, 15.0, &LOOP);
        assert_eq!(split.pre_roll_beats, 1.0);
        let spans: Vec<(f64, f64, f64)> = split
            .passes
            .iter()
            .map(|p| (p.start_beat, p.length_beat, p.source_offset_beats))
            .collect();
        assert_eq!(
            spans,
            [
                (4.0, 4.0, 1.0),
                (4.0, 4.0, 5.0),
                (4.0, 4.0, 9.0),
                (4.0, 2.0, 13.0)
            ]
        );
        // A late stop: the short last pass is dropped.
        assert_eq!(split_loop_audio(4.0, 8.5, &LOOP).passes.len(), 2);
        assert_eq!(split_loop_audio(4.0, 9.0, &LOOP).passes.len(), 3);
        // Started inside the loop: the first pass is the rest of the round.
        let split = split_loop_audio(6.0, 6.0, &LOOP);
        assert_eq!(split.pre_roll_beats, 0.0);
        assert_eq!(split.passes[0].start_beat, 6.0);
        assert_eq!(split.passes[0].length_beat, 2.0);
        assert_eq!(split.passes[1].source_offset_beats, 2.0);
        // Never wrapped, started after the loop, broken loop: no passes.
        assert!(split_loop_audio(4.0, 4.0, &LOOP).passes.is_empty());
        assert!(split_loop_audio(9.0, 20.0, &LOOP).passes.is_empty());
        let tiny = LoopWindow {
            start_beat: 4.0,
            end_beat: 4.1,
        };
        assert!(!tiny.valid());
        assert!(split_loop_audio(3.0, 15.0, &tiny).passes.is_empty());
        assert!(split_loop_audio(f64::NAN, 15.0, &LOOP).passes.is_empty());
    }

    #[test]
    fn the_last_pass_of_a_loop_recording_is_comped() {
        let split = split_loop_audio(3.0, 15.0, &LOOP);
        let folder = TakeFolder::from_passes(&LOOP, &split.passes, 10);
        let folder = folder.unwrap_or_else(|| TakeFolder::new(0.0, 0.0));
        assert_eq!(folder.takes.len(), 4);
        assert_eq!(folder.takes[0].id, TakeId(10));
        assert_eq!(folder.takes[3].pass, 3);
        assert_eq!(comp(&folder), [(4.0, 8.0, 13)]);
        // The last pass is short: normalising keeps it (the take is known) but its clip ends
        // with the take.
        let clips = folder.audio_comp(120.0, |_| (0.0, 0.0));
        assert_eq!((clips[0].start_beat, clips[0].length_beat), (4.0, 2.0));
        assert!(TakeFolder::from_passes(&LOOP, &split.passes[..1], 10).is_none());
        assert!(TakeFolder::from_passes(&LOOP, &split.passes, 0).is_none());
    }

    fn note_on(note: u8, wall_ms: f64, beat: f64) -> RetroMidiEvent {
        RetroMidiEvent {
            wall_ms,
            beat,
            bpm: 120.0,
            bytes: [0x90, note, 100],
            size: 3,
            flags: 0,
        }
    }

    #[test]
    fn merged_midi_notes_are_told_apart_by_the_retro_ring() {
        // 120 bpm: a beat is 500 ms. Recording starts at beat 3 (wall 10 000 ms), one beat
        // before the loop 4..8; a round takes 2000 ms. Stop after 2.5 rounds.
        let timing = MidiLoopTiming {
            record_start_beat: 3.0,
            record_start_wall_ms: 10_000.0,
            stop_wall_ms: 10_000.0 + 500.0 + 5_000.0,
            bpm: 120.0,
        };
        let events = [
            // Before the loop start.
            note_on(50, 10_250.0, 3.5),
            // Round 0 at beat 5, round 1 at beat 5 (same pitch), round 2 at beat 4.5.
            note_on(60, 11_000.0, 5.0),
            note_on(60, 13_000.0, 5.0),
            note_on(64, 14_750.0, 4.5),
            // Round 1, just before the seam; latency compensation recorded it just after.
            note_on(67, 14_480.0, 7.96),
            // Old history from before the recording.
            note_on(60, 2_000.0, 5.0),
            RetroMidiEvent {
                bytes: [0x80, 60, 0],
                ..note_on(60, 11_200.0, 5.4)
            },
        ];
        // The merged clip: (pitch, absolute beat, length).
        let notes = [
            (50, 3.5, 0.25),
            (60, 5.0, 0.5),
            (60, 5.0, 4.0),
            (64, 4.5, 0.25),
            (67, 4.01, 0.25),
            // No event for this one: it goes to the last pass.
            (72, 6.0, 0.25),
        ];
        let split = split_loop_midi(&notes, &events, &LOOP, &timing);
        let split = split.unwrap_or_default();
        assert_eq!(split.pre_roll, [0]);
        let indices =
            |pass: usize| -> Vec<usize> { split.passes[pass].iter().map(|n| n.index).collect() };
        assert_eq!(split.passes.len(), 3);
        assert_eq!(indices(0), [1]);
        assert_eq!(indices(1), [2]);
        // The seam note was played in round 1 but is heard at the start of round 2.
        assert_eq!(indices(2), [3, 4, 5]);
        // Starts are from the loop start; a long note is cut at the loop end.
        assert_eq!(split.passes[0][0].start_beat, 1.0);
        assert_eq!(split.passes[1][0].length_beat, 3.0);

        // A stop just after the second round began: the short empty pass does not count, and
        // a single pass is no loop recording.
        let short = MidiLoopTiming {
            stop_wall_ms: 10_000.0 + 500.0 + 2_100.0,
            ..timing
        };
        assert!(split_loop_midi(&notes[..2], &events[..2], &LOOP, &short).is_none());
        let never = MidiLoopTiming {
            stop_wall_ms: 10_300.0,
            ..timing
        };
        assert!(split_loop_midi(&notes, &events, &LOOP, &never).is_none());
    }

    /// 1.x: an empty folder renders nothing and
    /// cannot be swiped; two one-channel takes (one second at 120 bpm) comp into three clips
    /// (the comp model never looks at channels); a folder at beat 8000 swipes like one at 0.
    #[test]
    fn empty_mono_and_distant_folders_comp() {
        let mut empty = TakeFolder::new(0.0, 4.0);
        assert!(empty.audio_comp(120.0, |_| (0.0, 0.0)).is_empty());
        assert!(!empty.swipe(TakeId(1), 0.0, 1.0));
        assert!(empty.midi_comp(|_| Vec::<(f64, f64)>::new()).is_empty());
        assert_eq!(empty.take_at(1.0), None);

        let two = |start: f64| {
            let mut f = TakeFolder::new(start, start + 2.0);
            f.takes.push(Take::new(TakeId(1), start, 2.0, 0));
            f.takes.push(Take::new(TakeId(2), start, 2.0, 1));
            f.comp.push(CompSegment::new(start, start + 2.0, TakeId(2)));
            f
        };
        let mut mono = two(0.0);
        assert!(mono.swipe(TakeId(1), 0.5, 1.0));
        let clips = mono.audio_comp(120.0, |_| (0.0, 0.0));
        let takes: Vec<u64> = clips.iter().map(|c| c.take.0).collect();
        assert_eq!(takes, [2, 1, 2]);
        assert!(clips[0].joined_right && clips[1].joined_left && clips[1].joined_right);

        let mut distant = two(8000.0);
        assert!(distant.swipe(TakeId(1), 8000.5, 8001.0));
        assert_eq!(distant.take_at(8000.75), Some(TakeId(1)));
        assert_eq!(
            comp(&distant),
            [
                (8000.0, 8000.5, 2),
                (8000.5, 8001.0, 1),
                (8001.0, 8002.0, 2)
            ]
        );
        let clips = distant.audio_comp(120.0, |_| (0.0, 0.0));
        assert_eq!(clips.len(), 3);
        // Half the 10 ms crossfade (0.01 beat) in front of the cut, read from inside the take.
        assert!((clips[1].start_beat - 8000.49).abs() < 1e-9);
        assert!((clips[1].take_offset_beats - 0.49).abs() < 1e-9);
    }
}
