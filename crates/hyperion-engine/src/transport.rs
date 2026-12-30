//! Transport: play/stop, locate, loop, punch in/out, pre-roll, count-in and per-block
//! segmentation.
//!
//! The transport is owned by the audio thread (single writer) and driven by
//! [`TransportCommand`]s applied at block start. For every device block it produces a
//! [`BlockPlan`]: up to [`MAX_SEGMENTS`] contiguous [`Segment`]s, split exactly where the timeline
//! jumps (loop wrap), where the transport state changes (count-in end) and where recording turns
//! on or off (punch in/out, pre-roll end). Inside a segment the timeline advances one sample per
//! frame, so everything downstream can compute per-sample positions as `segment.start + i`.
//!
//! The playhead is an integer sample counter: playback never drifts, whatever the block sizes.
//!
//! Legacy behaviour kept:
//! * the loop wraps only if the block started before the loop end (a playhead placed after the
//!   loop plays on); minimum loop length 0.25 beat; loop points are converted with
//!   [`TempoMap::beats_to_samples`] (nearest sample);
//! * locate clamps to sample 0; stop keeps the playhead where it is;
//! * count-in length is `trunc(samples_per_beat * beats)` at the tempo of the play position;
//! * every start, locate and tempo-map swap while rolling is a discontinuity (notes are chased).
//!
//! New (not in the legacy engine): sample-accurate count-in end (legacy switched at the next
//! block), punch in/out and pre-roll.

use hyperion_core::{SampleTime, TransportInfo};

use crate::tempo::TempoMap;

/// Maximum number of segments in one block plan. Very short loops in long blocks fold the
/// remaining wraps into the last segment's bookkeeping (see [`Transport::plan_block`]).
pub const MAX_SEGMENTS: usize = 16;

/// Minimum loop length in beats (legacy).
pub const MIN_LOOP_BEATS: f64 = 0.25;

/// The furthest timeline sample the transport can be set to.
const MAX_POSITION: i64 = 1 << 53;

/// Coarse transport state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PlayState {
    /// Not rolling.
    #[default]
    Stopped,
    /// Counting in: only the metronome sounds; the timeline does not move.
    CountIn,
    /// Rolling (including pre-roll).
    Playing,
}

/// What the timeline plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PlayMode {
    /// The arrangement: its audio, MIDI and pattern clips play (the default).
    #[default]
    Song,
    /// The selected pattern: the arrangement's clips are silent.
    Pattern,
}

/// What a segment represents.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SegmentKind {
    /// Transport stopped; `start` is the (frozen) playhead.
    Stopped,
    /// Count-in; `start` is the (frozen) playhead where playback will begin.
    CountIn {
        /// Count-in samples elapsed at the segment's first frame.
        elapsed: i64,
        /// Total count-in length in samples.
        total: i64,
        /// Samples per beat used for the clicks.
        samples_per_beat: f64,
    },
    /// Timeline rolling from `start`.
    Rolling,
}

/// A contiguous run of frames with one transport state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Segment {
    /// First frame of the segment inside the device block.
    pub offset: u32,
    /// Number of frames.
    pub frames: u32,
    /// Timeline sample of the first frame (rolling) or the frozen playhead.
    pub start: i64,
    /// Segment kind.
    pub kind: SegmentKind,
    /// The timeline does not continue from the previous rolling segment (start, locate, loop
    /// wrap, tempo-map swap). Note renderers chase sounding notes; PDC rings are reset on locate.
    pub discontinuity: bool,
    /// The segment starts at a loop wrap (natural loop; PDC rings are kept).
    pub looped: bool,
    /// Recording captures this whole segment (armed, inside punch range, after pre-roll).
    pub recording: bool,
}

impl Segment {
    /// `true` while the timeline is rolling.
    pub fn is_rolling(&self) -> bool {
        matches!(self.kind, SegmentKind::Rolling)
    }

    /// Timeline sample one past the last frame (rolling segments).
    pub fn end(&self) -> i64 {
        self.start + i64::from(self.frames)
    }

    /// The pieces of this segment cut where the timeline crosses a multiple of `grid` samples
    /// (a rolling segment only; any other, or `grid` 0, comes back whole). The cuts sit on the
    /// timeline, not on the device block, so a piece never spans a grid line whatever the block
    /// size: what is evaluated once per grid cell (the modulation, see
    /// [`MODULATION_GRID`]) is the same in playback and in an export. Only the first piece keeps `discontinuity` and `looped`. Real-time safe: no allocation.
    #[must_use]
    pub fn on_grid(self, grid: u32) -> GridPieces {
        GridPieces {
            rest: self,
            grid: i64::from(grid),
            split: grid > 0 && self.is_rolling(),
        }
    }
}

/// Timeline grid (samples) the engine cuts rolling segments on while modulation runs:
/// sources are evaluated once per grid cell (a cell a device block cuts in two keeps the
/// values it started with), so the grid is their time resolution (1.3 ms at 48 kHz). 64
/// rather than 32: half the graph runs (4 instead of 8 per 256-frame block), and modulation
/// that moves faster than every 1.3 ms is not heard as steps.
pub const MODULATION_GRID: u32 = 64;

/// Iterator over [`Segment::on_grid`].
#[derive(Debug, Clone, Copy)]
pub struct GridPieces {
    rest: Segment,
    grid: i64,
    split: bool,
}

impl Iterator for GridPieces {
    type Item = Segment;

    fn next(&mut self) -> Option<Segment> {
        if self.rest.frames == 0 {
            return None;
        }
        let mut piece = self.rest;
        if self.split {
            let to_cut = self.grid - self.rest.start.rem_euclid(self.grid);
            let frames = u32::try_from(to_cut).unwrap_or(u32::MAX);
            piece.frames = self.rest.frames.min(frames);
        }
        self.rest.offset += piece.frames;
        self.rest.frames -= piece.frames;
        self.rest.start += i64::from(piece.frames);
        self.rest.discontinuity = false;
        self.rest.looped = false;
        Some(piece)
    }
}

/// Transport events that happened at the start of a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct BlockFlags {
    /// The transport stopped since the previous block (flush notes, reset PDC rings).
    pub stopped: bool,
    /// The transport started rolling or counting in since the previous block.
    pub started: bool,
    /// The playhead was moved by a command.
    pub located: bool,
}

/// Segments of one device block, in order, covering every frame exactly once.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BlockPlan {
    segments: [Segment; MAX_SEGMENTS],
    len: usize,
    /// Block-level transport events.
    pub flags: BlockFlags,
}

impl BlockPlan {
    const EMPTY_SEGMENT: Segment = Segment {
        offset: 0,
        frames: 0,
        start: 0,
        kind: SegmentKind::Stopped,
        discontinuity: false,
        looped: false,
        recording: false,
    };

    fn new() -> Self {
        Self {
            segments: [Self::EMPTY_SEGMENT; MAX_SEGMENTS],
            len: 0,
            flags: BlockFlags::default(),
        }
    }

    /// The segments.
    pub fn segments(&self) -> &[Segment] {
        &self.segments[..self.len]
    }

    /// Number of segments.
    pub fn len(&self) -> usize {
        self.len
    }

    /// `true` if the plan has no segments (zero-frame block).
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn push(&mut self, segment: Segment) {
        if segment.frames == 0 {
            return;
        }
        if self.len < MAX_SEGMENTS {
            self.segments[self.len] = segment;
            self.len += 1;
        } else if let Some(last) = self.segments.last_mut() {
            // Out of segment slots (pathologically short loop): extend the last segment. Frames
            // stay covered; only the timeline mapping of the folded frames is approximate.
            last.frames += segment.frames;
        }
    }
}

/// Commands applied at block start.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum TransportCommand {
    /// Start playback (with count-in and pre-roll when enabled). No-op while rolling.
    Play,
    /// Stop playback or count-in.
    Stop,
    /// Stop the sound and keep the playhead where it is, also with
    /// [`TransportCommand::SetReturnToStart`] on (new in 2.0, no 1.x counterpart). The next
    /// [`TransportCommand::Play`] continues from there without a pre-roll (a count-in still
    /// plays), and a later Stop with return-to-start goes back to where playback first started.
    /// A take being recorded ends as on Stop. A pause during a count-in is a Stop (nothing has
    /// played). No-op while stopped.
    Pause,
    /// Toggle between [`TransportCommand::Play`] and [`TransportCommand::Stop`].
    TogglePlay,
    /// Move the playhead to a timeline sample (clamped to 0).
    Locate(i64),
    /// Move the playhead to a beat position.
    LocateBeats(f64),
    /// Set the loop range in beats (swapped if reversed, start clamped to 0, length >= 0.25).
    SetLoop {
        /// Loop start.
        start_beats: f64,
        /// Loop end.
        end_beats: f64,
    },
    /// Enable or disable looping.
    SetLoopEnabled(bool),
    /// Arm or disarm recording.
    SetRecord(bool),
    /// Set the punch range in beats (swapped if reversed).
    SetPunch {
        /// Punch-in position.
        in_beats: f64,
        /// Punch-out position.
        out_beats: f64,
    },
    /// Enable or disable punch in/out (recording only inside the punch range).
    SetPunchEnabled(bool),
    /// Count-in length in beats before playback starts (0 disables).
    SetCountIn(f64),
    /// New in 2.0: `true` limits the count-in to starts with recording armed; a
    /// plain Play then starts at once. `false` (the default, as 1.x) counts in on every start.
    SetCountInRecordOnly(bool),
    /// Pre-roll length in beats: playback starts this far before the play position and recording
    /// is held until the play position is reached (0 disables).
    SetPreRoll(f64),
    /// Return to the position where playback started when stopping.
    SetReturnToStart(bool),
}

/// Snapshot of the transport for telemetry and the UI.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransportState {
    /// Coarse state.
    pub play_state: PlayState,
    /// Playhead (timeline sample).
    pub position: i64,
    /// Recording armed.
    pub record_armed: bool,
    /// Loop enabled.
    pub loop_enabled: bool,
    /// Loop start in beats.
    pub loop_start_beats: f64,
    /// Loop end in beats.
    pub loop_end_beats: f64,
    /// Remaining count-in samples (0 when not counting in).
    pub count_in_remaining: i64,
    /// Discontinuity revision (start, locate, tempo-map swap).
    pub discontinuity_revision: u64,
}

/// The transport state machine. See the module documentation.
#[derive(Debug, Clone)]
pub struct Transport {
    state: PlayState,
    position: i64,
    play_origin: i64,
    loop_enabled: bool,
    loop_start_beats: f64,
    loop_end_beats: f64,
    record_armed: bool,
    punch_enabled: bool,
    punch_in_beats: f64,
    punch_out_beats: f64,
    count_in_beats: f64,
    /// The count-in plays only when recording is armed ([`TransportCommand::SetCountInRecordOnly`]).
    count_in_record_only: bool,
    pre_roll_beats: f64,
    return_to_start: bool,
    /// Position when Play was pressed (before the pre-roll moved it back).
    pressed_at: i64,
    /// The next Play resumes after a [`TransportCommand::Pause`].
    paused: bool,
    /// The current run is a resume after a pause.
    resumed: bool,
    count_in_elapsed: i64,
    count_in_total: i64,
    count_in_spb: f64,
    /// Recording is held until the timeline reaches this sample (pre-roll); `i64::MIN` = none.
    record_gate: i64,
    pending_discontinuity: bool,
    /// A loop wrap landed exactly on the block boundary: the next block's first segment is the
    /// wrapped one.
    pending_looped: bool,
    /// Pattern mode: the song playhead holds while rolling ([`Self::set_pattern_mode`]).
    pattern_mode: bool,
    pending: BlockFlags,
    discontinuity_revision: u64,
}

impl Default for Transport {
    fn default() -> Self {
        Self::new()
    }
}

impl Transport {
    /// Stopped at sample 0, loop 0..4 beats disabled, no count-in, no pre-roll.
    pub fn new() -> Self {
        Self {
            state: PlayState::Stopped,
            position: 0,
            play_origin: 0,
            loop_enabled: false,
            loop_start_beats: 0.0,
            loop_end_beats: 4.0,
            record_armed: false,
            punch_enabled: false,
            punch_in_beats: 0.0,
            punch_out_beats: 0.0,
            count_in_beats: 0.0,
            count_in_record_only: false,
            pre_roll_beats: 0.0,
            return_to_start: false,
            pressed_at: 0,
            paused: false,
            resumed: false,
            count_in_elapsed: 0,
            count_in_total: 0,
            count_in_spb: 0.0,
            record_gate: i64::MIN,
            pending_discontinuity: false,
            pending_looped: false,
            pattern_mode: false,
            pending: BlockFlags::default(),
            discontinuity_revision: 0,
        }
    }

    /// Coarse state.
    pub fn play_state(&self) -> PlayState {
        self.state
    }

    /// Pattern mode: while rolling, the song playhead holds where
    /// it is (the pattern has a cursor of its own), the song loop does not wrap, nothing is
    /// recorded and Play has no pre-roll. Segments still say [`SegmentKind::Rolling`] with
    /// `start` at the held playhead. Switching while rolling marks a discontinuity. Real-time
    /// safe.
    pub fn set_pattern_mode(&mut self, pattern: bool) {
        if self.pattern_mode == pattern {
            return;
        }
        self.pattern_mode = pattern;
        if self.state == PlayState::Playing {
            self.pending_looped = false;
            self.mark_discontinuity();
        }
    }

    /// Pattern mode ([`Self::set_pattern_mode`]).
    pub fn pattern_mode(&self) -> bool {
        self.pattern_mode
    }

    /// `true` while rolling.
    pub fn is_playing(&self) -> bool {
        self.state == PlayState::Playing
    }

    /// Current playhead (timeline sample of the next frame to render).
    pub fn position(&self) -> i64 {
        self.position
    }

    /// Timeline sample of the first frame a [`TransportCommand::Play`] would render now: the
    /// playhead, or the pre-roll start before it. `None` while the transport is not stopped
    /// and when a count-in comes first (the playhead stands still during it).
    pub fn play_start(&self, map: &TempoMap) -> Option<i64> {
        if self.state != PlayState::Stopped || self.counts_in() {
            return None;
        }
        if self.pre_roll_beats > 0.0 {
            let origin_beats = map.samples_to_beats(self.position);
            Some(map.beats_to_samples(origin_beats - self.pre_roll_beats))
        } else {
            Some(self.position)
        }
    }

    /// Recording armed.
    pub fn is_record_armed(&self) -> bool {
        self.record_armed
    }

    /// Increments on every start, locate and tempo-map swap while rolling.
    pub fn discontinuity_revision(&self) -> u64 {
        self.discontinuity_revision
    }

    /// Applies a command (block start, audio thread). Real-time safe.
    pub fn apply(&mut self, command: TransportCommand, map: &TempoMap) {
        match command {
            TransportCommand::Play => self.play(map),
            TransportCommand::Stop => self.stop(false),
            TransportCommand::Pause => self.stop(true),
            TransportCommand::TogglePlay => {
                if self.state == PlayState::Stopped {
                    self.play(map);
                } else {
                    self.stop(false);
                }
            }
            TransportCommand::Locate(sample) => self.locate(sample),
            TransportCommand::LocateBeats(beats) => {
                if beats.is_finite() {
                    self.locate(map.beats_to_samples(beats));
                }
            }
            TransportCommand::SetLoop {
                start_beats,
                end_beats,
            } => {
                if start_beats.is_finite() && end_beats.is_finite() {
                    let (mut start, mut end) = (start_beats, end_beats);
                    if end < start {
                        core::mem::swap(&mut start, &mut end);
                    }
                    self.loop_start_beats = start.max(0.0);
                    self.loop_end_beats = end.max(start + MIN_LOOP_BEATS);
                }
            }
            TransportCommand::SetLoopEnabled(enabled) => self.loop_enabled = enabled,
            TransportCommand::SetRecord(armed) => self.record_armed = armed,
            TransportCommand::SetPunch {
                in_beats,
                out_beats,
            } => {
                if in_beats.is_finite() && out_beats.is_finite() {
                    self.punch_in_beats = in_beats.min(out_beats);
                    self.punch_out_beats = in_beats.max(out_beats);
                }
            }
            TransportCommand::SetPunchEnabled(enabled) => self.punch_enabled = enabled,
            TransportCommand::SetCountIn(beats) => {
                self.count_in_beats = if beats.is_finite() {
                    beats.max(0.0)
                } else {
                    0.0
                };
            }
            TransportCommand::SetCountInRecordOnly(only) => self.count_in_record_only = only,
            TransportCommand::SetPreRoll(beats) => {
                self.pre_roll_beats = if beats.is_finite() {
                    beats.max(0.0)
                } else {
                    0.0
                };
            }
            TransportCommand::SetReturnToStart(enabled) => self.return_to_start = enabled,
        }
    }

    /// A start counts in now: a count-in is set and, with
    /// [`TransportCommand::SetCountInRecordOnly`], recording is armed.
    fn counts_in(&self) -> bool {
        self.count_in_beats > 0.0 && (!self.count_in_record_only || self.record_armed)
    }

    /// The count-in is limited to starts with recording armed.
    pub fn count_in_record_only(&self) -> bool {
        self.count_in_record_only
    }

    fn play(&mut self, map: &TempoMap) {
        if self.state != PlayState::Stopped {
            return;
        }
        let resume = core::mem::take(&mut self.paused);
        self.resumed = resume;
        self.pressed_at = self.position;
        if resume {
            // Continues from the paused playhead: the run keeps its first origin, and a record
            // gate a pause left ahead of the playhead (paused in the pre-roll) still holds.
            if self.record_gate <= self.position {
                self.record_gate = i64::MIN;
            }
        } else if self.pre_roll_beats > 0.0 && !self.pattern_mode {
            self.play_origin = self.position;
            let origin_beats = map.samples_to_beats(self.position);
            let start = map.beats_to_samples(origin_beats - self.pre_roll_beats);
            self.record_gate = self.position;
            self.position = start;
        } else {
            self.play_origin = self.position;
            self.record_gate = i64::MIN;
        }
        if self.counts_in() {
            let bpm = map.bpm_at_sample(self.position.max(0));
            let spb = map.sample_rate() * 60.0 / bpm.max(1.0);
            #[allow(
                clippy::cast_possible_truncation,
                reason = "legacy truncation; count-in lengths are far below i64::MAX"
            )]
            let total = (spb * self.count_in_beats.max(1.0)) as i64;
            self.count_in_spb = spb;
            self.count_in_total = total;
            self.count_in_elapsed = 0;
            self.state = PlayState::CountIn;
        } else {
            self.state = PlayState::Playing;
            self.mark_discontinuity();
        }
        self.pending.started = true;
    }

    /// Stop (`pause` false) or [`TransportCommand::Pause`] (`pause` true).
    fn stop(&mut self, pause: bool) {
        if self.state == PlayState::Stopped {
            return;
        }
        let was_rolling = self.state == PlayState::Playing;
        let resumed = core::mem::take(&mut self.resumed);
        self.state = PlayState::Stopped;
        self.count_in_elapsed = 0;
        self.count_in_total = 0;
        if !was_rolling {
            // Stopped during count-in (or pre-roll set-up): back to where play was pressed. A
            // pause there keeps a pending resume, nothing else.
            self.position = self.pressed_at;
            self.paused = pause && resumed;
            if !self.paused {
                self.record_gate = i64::MIN;
            }
        } else if pause {
            // The playhead stays; a pre-roll gate still ahead of it is kept for the resume.
            self.paused = true;
        } else {
            self.paused = false;
            self.record_gate = i64::MIN;
            if self.return_to_start {
                self.position = self.play_origin;
            }
        }
        self.pending.stopped = true;
    }

    fn locate(&mut self, sample: i64) {
        // Past any song, and far enough from the end of the range for block arithmetic.
        let sample = sample.clamp(0, MAX_POSITION);
        self.position = sample;
        self.play_origin = sample;
        self.paused = false;
        self.record_gate = i64::MIN;
        self.pending.located = true;
        self.pending_looped = false;
        if self.state == PlayState::Playing {
            self.mark_discontinuity();
        }
    }

    fn mark_discontinuity(&mut self) {
        self.pending_discontinuity = true;
        self.discontinuity_revision = self.discontinuity_revision.wrapping_add(1);
    }

    /// Re-expresses the playhead for a new tempo map so the musical position is preserved
    /// (legacy tempo change / map swap). Marks a discontinuity while rolling.
    pub fn rebase(&mut self, old: &TempoMap, new: &TempoMap) {
        let beats = old.samples_to_beats(self.position);
        self.position = new.beats_to_samples(beats);
        let origin = old.samples_to_beats(self.play_origin);
        self.play_origin = new.beats_to_samples(origin);
        let pressed = old.samples_to_beats(self.pressed_at);
        self.pressed_at = new.beats_to_samples(pressed);
        if self.record_gate != i64::MIN {
            let gate = old.samples_to_beats(self.record_gate);
            self.record_gate = new.beats_to_samples(gate);
        }
        if self.state == PlayState::Playing {
            self.mark_discontinuity();
        }
    }

    /// [`rebase`](Self::rebase) that keeps time instead of beats (a project tempo change with
    /// "Keep positions" on): the playhead keeps its sample, and the loop and punch range are
    /// re-expressed in beats of `new` so that they keep their samples (with one tempo, their
    /// beats scale by `new / old` bpm). Marks a discontinuity while rolling: the musical
    /// content under the playhead moved. Real-time safe.
    pub fn rebase_keeping_time(&mut self, old: &TempoMap, new: &TempoMap) {
        let keep = |beats: f64| new.samples_to_beats(old.beats_to_samples(beats));
        let (start, end) = (keep(self.loop_start_beats), keep(self.loop_end_beats));
        if start.is_finite() && end.is_finite() {
            self.loop_start_beats = start.max(0.0);
            self.loop_end_beats = end.max(self.loop_start_beats + MIN_LOOP_BEATS);
        }
        let (pin, pout) = (keep(self.punch_in_beats), keep(self.punch_out_beats));
        if pin.is_finite() && pout.is_finite() {
            self.punch_in_beats = pin;
            self.punch_out_beats = pout;
        }
        if self.state == PlayState::Playing {
            self.mark_discontinuity();
        }
    }

    /// Rescales sample positions after a sample-rate change.
    pub fn rescale_sample_rate(&mut self, old_rate: f64, new_rate: f64) {
        if !(old_rate > 0.0 && new_rate > 0.0) || (old_rate - new_rate).abs() < f64::EPSILON {
            return;
        }
        let ratio = new_rate / old_rate;
        let scale = |v: i64| -> i64 {
            #[allow(
                clippy::cast_possible_truncation,
                reason = "rounded positions stay far below i64::MAX"
            )]
            let r = (v as f64 * ratio).round() as i64;
            r
        };
        self.position = scale(self.position);
        self.play_origin = scale(self.play_origin);
        self.pressed_at = scale(self.pressed_at);
        if self.record_gate != i64::MIN {
            self.record_gate = scale(self.record_gate);
        }
        if self.state == PlayState::CountIn {
            self.count_in_elapsed = scale(self.count_in_elapsed);
            self.count_in_total = scale(self.count_in_total);
            self.count_in_spb *= ratio;
        }
    }

    /// Loop range in timeline samples (`None` when disabled or degenerate).
    pub fn loop_range(&self, map: &TempoMap) -> Option<(i64, i64)> {
        if !self.loop_enabled {
            return None;
        }
        let start = map.beats_to_samples(self.loop_start_beats);
        let end = map.beats_to_samples(self.loop_end_beats);
        (end > start).then_some((start, end))
    }

    fn punch_range(&self, map: &TempoMap) -> Option<(i64, i64)> {
        if !self.punch_enabled {
            return None;
        }
        let start = map.beats_to_samples(self.punch_in_beats);
        let end = map.beats_to_samples(self.punch_out_beats);
        Some((start, end))
    }

    /// Recording state at timeline sample `t` and the next sample where it may change.
    fn record_state_at(&self, t: i64, punch: Option<(i64, i64)>) -> (bool, i64) {
        if !self.record_armed {
            return (false, i64::MAX);
        }
        let mut next = i64::MAX;
        let mut on = true;
        if self.record_gate != i64::MIN && t < self.record_gate {
            on = false;
            next = next.min(self.record_gate);
        }
        if let Some((pin, pout)) = punch {
            if t < pin {
                on = false;
                next = next.min(pin);
            } else if t < pout {
                next = next.min(pout);
            } else {
                on = false;
            }
        }
        (on, next)
    }

    /// Plans the next `frames` frames and advances the transport. Real-time safe.
    pub fn plan_block(&mut self, frames: u32, map: &TempoMap) -> BlockPlan {
        let mut plan = BlockPlan::new();
        plan.flags = core::mem::take(&mut self.pending);
        let mut offset = 0u32;

        if self.state == PlayState::CountIn {
            let remaining = (self.count_in_total - self.count_in_elapsed).max(0);
            let take = u32::try_from(remaining.min(i64::from(frames))).unwrap_or(frames);
            plan.push(Segment {
                offset,
                frames: take,
                start: self.position,
                kind: SegmentKind::CountIn {
                    elapsed: self.count_in_elapsed,
                    total: self.count_in_total,
                    samples_per_beat: self.count_in_spb,
                },
                discontinuity: false,
                looped: false,
                recording: false,
            });
            self.count_in_elapsed += i64::from(take);
            offset += take;
            if self.count_in_elapsed >= self.count_in_total {
                self.state = PlayState::Playing;
                self.count_in_elapsed = 0;
                self.count_in_total = 0;
                self.mark_discontinuity();
            }
        }

        if self.state == PlayState::Stopped {
            self.pending_looped = false;
            if offset < frames {
                plan.push(Segment {
                    offset,
                    frames: frames - offset,
                    start: self.position,
                    kind: SegmentKind::Stopped,
                    discontinuity: false,
                    looped: false,
                    recording: false,
                });
            }
            return plan;
        }

        if offset >= frames {
            // Count-in filled the block; the pending discontinuity belongs to the next block.
            return plan;
        }
        let mut discontinuity = core::mem::take(&mut self.pending_discontinuity);
        let mut looped = core::mem::take(&mut self.pending_looped);
        if self.pattern_mode {
            // The song playhead holds; the pattern cursor is the engine's.
            plan.push(Segment {
                offset,
                frames: frames - offset,
                start: self.position,
                kind: SegmentKind::Rolling,
                discontinuity,
                looped: false,
                recording: false,
            });
            return plan;
        }
        let loop_range = self.loop_range(map);
        let punch = self.punch_range(map);
        while offset < frames {
            let remaining = i64::from(frames - offset);
            let t = self.position;
            let mut limit = t + remaining;
            let mut wraps = false;
            // A pre-roll (or count-in) towards a record start at or behind the loop end plays on
            // to it.
            if let Some((_, le)) = loop_range
                && t < le
                && limit >= le
                && self.record_gate < le
            {
                limit = le;
                wraps = true;
            }
            let (recording, change) = self.record_state_at(t, punch);
            if change > t && change < limit {
                limit = change;
                wraps = false;
            }
            let take = u32::try_from(limit - t)
                .unwrap_or(0)
                .max(1)
                .min(frames - offset);
            plan.push(Segment {
                offset,
                frames: take,
                start: t,
                kind: SegmentKind::Rolling,
                discontinuity,
                looped,
                recording,
            });
            offset += take;
            self.position = t + i64::from(take);
            discontinuity = false;
            looped = false;
            if wraps
                && let Some((ls, le)) = loop_range
                && self.position >= le
            {
                self.position = ls + (self.position - le);
                looped = true;
                discontinuity = true;
            }
        }
        if looped {
            // The wrap fell on the block boundary: flag the next block's first segment.
            self.pending_looped = true;
            self.pending_discontinuity = true;
        }
        plan
    }

    /// Transport snapshot handed to processors for a segment.
    pub fn info(&self, segment: &Segment, map: &TempoMap) -> TransportInfo {
        let position_beats = map.samples_to_beats(segment.start);
        let bar = map.bar_at_beats(position_beats);
        TransportInfo {
            sample_rate: map.sample_rate(),
            playing: segment.is_rolling(),
            recording: segment.recording,
            looping: self.loop_enabled,
            position: SampleTime(segment.start),
            position_beats,
            bar_start_beats: bar.bar_start_beats,
            bar_index: bar.bar,
            tempo_bpm: map.bpm_at_beats(position_beats),
            time_signature: bar.time_signature,
            loop_start_beats: self.loop_start_beats,
            loop_end_beats: self.loop_end_beats,
            continuous_frames: 0,
            host_time_ns: 0,
            deadline_ns: 0,
        }
    }

    /// Snapshot for telemetry.
    pub fn state(&self) -> TransportState {
        TransportState {
            play_state: self.state,
            position: self.position,
            record_armed: self.record_armed,
            loop_enabled: self.loop_enabled,
            loop_start_beats: self.loop_start_beats,
            loop_end_beats: self.loop_end_beats,
            count_in_remaining: if self.state == PlayState::CountIn {
                self.count_in_total - self.count_in_elapsed
            } else {
                0
            },
            discontinuity_revision: self.discontinuity_revision,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperion_core::TimeSignature;

    fn rolling(offset: u32, frames: u32, start: i64) -> Segment {
        Segment {
            offset,
            frames,
            start,
            kind: SegmentKind::Rolling,
            discontinuity: true,
            looped: true,
            recording: true,
        }
    }

    #[test]
    fn rolling_segments_are_cut_on_the_timeline_grid_whatever_the_block() {
        // 480-frame blocks from timeline 0: the cuts fall on multiples of 64 of the timeline.
        let mut cuts = Vec::new();
        for block in 0..4i64 {
            for piece in rolling(0, 480, block * 480).on_grid(64) {
                cuts.push(piece.start);
            }
        }
        let mut whole = Vec::new();
        for piece in rolling(0, 1920, 0).on_grid(64) {
            whole.push(piece.start);
        }
        let grid: Vec<i64> = (0..30).map(|i| i * 64).collect();
        // Every grid point is a piece start in both; the blocks add their own starts only.
        assert_eq!(whole, grid);
        assert!(grid.iter().all(|g| cuts.contains(g)));
        assert!(cuts.iter().all(|c| c % 64 == 0 || c % 480 == 0));
        // Pieces of a segment that starts off the grid, inside a device block.
        let pieces: Vec<Segment> = rolling(100, 200, 1000).on_grid(64).collect();
        let shape: Vec<(u32, u32, i64)> = pieces
            .iter()
            .map(|p| (p.offset, p.frames, p.start))
            .collect();
        assert_eq!(
            shape,
            [
                (100, 24, 1000),
                (124, 64, 1024),
                (188, 64, 1088),
                (252, 48, 1152)
            ]
        );
        assert!(pieces[0].discontinuity && pieces[0].looped);
        assert!(
            pieces[1..]
                .iter()
                .all(|p| !p.discontinuity && !p.looped && p.recording)
        );
        // A negative timeline (pre-roll) is cut on the same grid.
        let pre: Vec<i64> = rolling(0, 100, -70).on_grid(64).map(|p| p.start).collect();
        assert_eq!(pre, [-70, -64, 0]);
    }

    #[test]
    fn other_segments_and_a_zero_grid_come_back_whole() {
        let stopped = Segment {
            kind: SegmentKind::Stopped,
            ..rolling(0, 256, 1000)
        };
        assert_eq!(stopped.on_grid(64).collect::<Vec<_>>(), [stopped]);
        assert_eq!(rolling(0, 256, 1000).on_grid(0).count(), 1);
        assert_eq!(rolling(0, 0, 1000).on_grid(64).count(), 0);
    }

    fn map() -> TempoMap {
        // 120 bpm at 48 kHz: 24_000 samples per beat.
        TempoMap::constant(48_000.0, 120.0, TimeSignature::COMMON)
    }

    fn check_cover(plan: &BlockPlan, frames: u32) {
        let mut offset = 0;
        for s in plan.segments() {
            assert_eq!(s.offset, offset);
            assert!(s.frames > 0);
            offset += s.frames;
        }
        assert_eq!(offset, frames);
    }

    /// Small deterministic generator for block sizes.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, max: u32) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            u32::try_from((self.0 >> 33) % u64::from(max)).unwrap() + 1
        }
    }

    #[test]
    fn stopped_transport_does_not_move() {
        let m = map();
        let mut t = Transport::new();
        let plan = t.plan_block(64, &m);
        check_cover(&plan, 64);
        assert_eq!(plan.segments()[0].kind, SegmentKind::Stopped);
        assert_eq!(t.position(), 0);
    }

    /// Legacy Pattern mode: the song playhead holds while the pattern plays; no loop wrap, no
    /// recording, no pre-roll. Back in Song mode it rolls on from where it held.
    #[test]
    fn pattern_mode_holds_the_song_playhead() {
        let m = map();
        let mut t = Transport::new();
        t.apply(TransportCommand::Locate(1_000), &m);
        t.apply(TransportCommand::SetPreRoll(1.0), &m);
        t.apply(
            TransportCommand::SetLoop {
                start_beats: 0.0,
                end_beats: 0.05,
            },
            &m,
        );
        t.apply(TransportCommand::SetLoopEnabled(true), &m);
        t.apply(TransportCommand::SetRecord(true), &m);
        t.set_pattern_mode(true);
        t.apply(TransportCommand::Play, &m);
        for block in 0..4 {
            let plan = t.plan_block(512, &m);
            check_cover(&plan, 512);
            let segments = plan.segments();
            assert_eq!(segments.len(), 1);
            let s = segments[0];
            assert!(s.is_rolling());
            assert_eq!(s.start, 1_000, "no pre-roll, no movement");
            assert!(!s.recording && !s.looped);
            assert_eq!(s.discontinuity, block == 0);
        }
        assert_eq!(t.position(), 1_000);

        // Song mode while rolling: the playhead moves on from there, after a discontinuity.
        t.apply(TransportCommand::SetLoopEnabled(false), &m);
        t.set_pattern_mode(false);
        let plan = t.plan_block(512, &m);
        assert!(plan.segments()[0].discontinuity);
        assert_eq!(plan.segments()[0].start, 1_000);
        assert_eq!(t.position(), 1_512);
    }

    #[test]
    fn one_hour_of_random_blocks_has_zero_drift() {
        let m = map();
        let mut t = Transport::new();
        t.apply(TransportCommand::Play, &m);
        let total: i64 = 48_000 * 3600;
        let mut rendered: i64 = 0;
        let mut rng = Lcg(7);
        let mut first = true;
        while rendered < total {
            let frames = rng.next(2048).min(u32::try_from(total - rendered).unwrap());
            let plan = t.plan_block(frames, &m);
            check_cover(&plan, frames);
            for s in plan.segments() {
                assert_eq!(s.start, rendered + i64::from(s.offset));
                assert_eq!(s.discontinuity, first && s.offset == 0);
            }
            first = false;
            rendered += i64::from(frames);
        }
        assert_eq!(t.position(), total);
        assert!((m.samples_to_beats(t.position()) - 7200.0).abs() < 1e-9);
    }

    #[test]
    fn loop_wrap_on_a_block_boundary_is_flagged() {
        let m = map();
        let mut t = Transport::new();
        t.apply(
            TransportCommand::SetLoop {
                start_beats: 0.0,
                end_beats: 1.0,
            },
            &m,
        );
        t.apply(TransportCommand::SetLoopEnabled(true), &m);
        t.apply(TransportCommand::Play, &m);
        // 24 000 samples per beat: 300-frame blocks wrap exactly on block boundaries.
        let mut previous_end = None;
        let mut wraps = 0;
        for _ in 0..400 {
            let plan = t.plan_block(300, &m);
            check_cover(&plan, 300);
            for s in plan.segments() {
                if previous_end == Some(24_000) {
                    assert_eq!(s.start, 0);
                    assert!(s.looped && s.discontinuity, "wrap not flagged: {s:?}");
                    wraps += 1;
                } else if previous_end.is_some() {
                    assert!(!s.looped && !s.discontinuity);
                }
                previous_end = Some(s.end());
            }
        }
        assert_eq!(wraps, 4);
        // A locate right after a boundary wrap is a plain discontinuity, not a loop pass.
        while t.position() != 0 {
            let _ = t.plan_block(300, &m);
        }
        t.apply(TransportCommand::Locate(1200), &m);
        let plan = t.plan_block(300, &m);
        let first = plan.segments()[0];
        assert!(first.discontinuity && !first.looped);
    }

    #[test]
    fn loop_splits_exactly_at_loop_end() {
        let m = map();
        let mut t = Transport::new();
        t.apply(
            TransportCommand::SetLoop {
                start_beats: 1.0,
                end_beats: 2.5,
            },
            &m,
        );
        t.apply(TransportCommand::SetLoopEnabled(true), &m);
        t.apply(TransportCommand::Locate(24_000), &m);
        t.apply(TransportCommand::Play, &m);
        let (ls, le) = (24_000i64, 60_000i64);
        let mut expected = ls;
        let mut rng = Lcg(3);
        let mut wraps = 0;
        for _ in 0..20_000 {
            let frames = rng.next(1024);
            let plan = t.plan_block(frames, &m);
            check_cover(&plan, frames);
            for s in plan.segments() {
                assert_eq!(s.start, expected, "timeline continuity");
                assert!(s.end() <= le);
                if s.looped {
                    wraps += 1;
                    assert_eq!(s.start, ls);
                    assert!(s.discontinuity);
                }
                expected = s.end();
                if expected == le {
                    expected = ls;
                }
            }
        }
        assert!(wraps > 100);
    }

    #[test]
    fn playhead_after_loop_plays_on() {
        let m = map();
        let mut t = Transport::new();
        t.apply(
            TransportCommand::SetLoop {
                start_beats: 0.0,
                end_beats: 1.0,
            },
            &m,
        );
        t.apply(TransportCommand::SetLoopEnabled(true), &m);
        t.apply(TransportCommand::Locate(30_000), &m);
        t.apply(TransportCommand::Play, &m);
        for _ in 0..100 {
            t.plan_block(512, &m);
        }
        assert_eq!(t.position(), 30_000 + 51_200);
    }

    // ("Play from a click outside the time selection"):
    // loop 4..8 beats on; Play from a clicked beat, 8 blocks of 512, read the playhead, Stop.
    #[test]
    fn play_from_a_click_before_after_or_inside_the_loop_like_legacy() {
        let m = map();
        let mut t = Transport::new();
        t.apply(
            TransportCommand::SetLoop {
                start_beats: 4.0,
                end_beats: 8.0,
            },
            &m,
        );
        t.apply(TransportCommand::SetLoopEnabled(true), &m);
        let mut play_from = |beat: f64| {
            t.apply(TransportCommand::Locate(m.beats_to_samples(beat)), &m);
            t.apply(TransportCommand::Play, &m);
            for _ in 0..8 {
                t.plan_block(512, &m);
            }
            let at = m.samples_to_beats(t.position());
            t.apply(TransportCommand::Stop, &m);
            at
        };
        let after = play_from(16.0);
        assert!(after > 16.0 && after < 17.0, "after the loop: {after}");
        let before = play_from(1.0);
        assert!(before > 1.0 && before < 2.0, "before the loop: {before}");
        let inside = play_from(7.9);
        assert!((4.0..5.0).contains(&inside), "inside the loop: {inside}");
        // 8 x 512 samples = 4096 = 0.170_666 beats: exact positions, no jump.
        let blocks = 4096.0 / 24_000.0;
        assert!((after - (16.0 + blocks)).abs() < 1e-9);
        assert!((before - (1.0 + blocks)).abs() < 1e-9);
        assert!((inside - (4.0 + (7.9 + blocks - 8.0))).abs() < 1e-6);
    }

    #[test]
    fn loop_minimum_length_and_swap() {
        let m = map();
        let mut t = Transport::new();
        t.apply(
            TransportCommand::SetLoop {
                start_beats: 3.0,
                end_beats: 2.9,
            },
            &m,
        );
        t.apply(TransportCommand::SetLoopEnabled(true), &m);
        let (s, e) = t.loop_range(&m).unwrap();
        assert_eq!(s, m.beats_to_samples(2.9));
        assert_eq!(e, m.beats_to_samples(3.15));
    }

    /// With the record-only flag a plain Play starts at once and a start with
    /// recording armed counts in; without the flag (the default) every start counts in.
    #[test]
    fn count_in_flag_record_only() {
        let m = map();
        let mut t = Transport::new();
        assert!(!t.count_in_record_only());
        t.apply(TransportCommand::SetCountIn(4.0), &m);
        t.apply(TransportCommand::Play, &m);
        assert_eq!(
            t.play_state(),
            PlayState::CountIn,
            "default: Play counts in"
        );
        t.apply(TransportCommand::Stop, &m);

        t.apply(TransportCommand::SetCountInRecordOnly(true), &m);
        assert!(t.count_in_record_only());
        assert_eq!(
            t.play_start(&m),
            Some(0),
            "Play would start at the playhead"
        );
        t.apply(TransportCommand::Play, &m);
        assert_eq!(
            t.play_state(),
            PlayState::Playing,
            "record-only: Play starts at once"
        );
        t.apply(TransportCommand::Stop, &m);

        t.apply(TransportCommand::SetRecord(true), &m);
        assert_eq!(t.play_start(&m), None, "a count-in comes first");
        t.apply(TransportCommand::Play, &m);
        assert_eq!(t.play_state(), PlayState::CountIn, "Record counts in");
        let mut counted = 0i64;
        while t.play_state() == PlayState::CountIn {
            let _ = t.plan_block(1000, &m);
            counted += 1000;
        }
        assert_eq!(counted, 96_000, "four beats at 120 BPM, 48 kHz");
        t.apply(TransportCommand::Stop, &m);

        t.apply(TransportCommand::SetCountInRecordOnly(false), &m);
        t.apply(TransportCommand::SetRecord(false), &m);
        t.apply(TransportCommand::Play, &m);
        assert_eq!(t.play_state(), PlayState::CountIn, "flag off again");
    }

    #[test]
    fn count_in_ends_sample_accurately() {
        let m = map();
        let mut t = Transport::new();
        t.apply(TransportCommand::SetCountIn(4.0), &m);
        t.apply(TransportCommand::Locate(1000), &m);
        t.apply(TransportCommand::Play, &m);
        assert_eq!(t.play_state(), PlayState::CountIn);
        let total = 96_000i64;
        let mut elapsed = 0i64;
        let mut rolled = None;
        while rolled.is_none() {
            let plan = t.plan_block(500, &m);
            check_cover(&plan, 500);
            for s in plan.segments() {
                match s.kind {
                    SegmentKind::CountIn { elapsed: e, .. } => {
                        assert_eq!(e, elapsed);
                        assert_eq!(s.start, 1000);
                        elapsed += i64::from(s.frames);
                    }
                    SegmentKind::Rolling => {
                        assert!(s.discontinuity);
                        rolled = Some((s.offset, s.start));
                    }
                    SegmentKind::Stopped => panic!("unexpected stopped segment"),
                }
            }
        }
        assert_eq!(elapsed, total);
        // 96_000 = 192 * 500: count-in fills exactly 192 blocks, rolling starts at a block start.
        assert_eq!(rolled, Some((0, 1000)));
    }

    #[test]
    fn count_in_split_inside_block() {
        let m = map();
        let mut t = Transport::new();
        t.apply(TransportCommand::SetCountIn(1.0), &m);
        t.apply(TransportCommand::Play, &m);
        let plan = t.plan_block(24_064, &m);
        check_cover(&plan, 24_064);
        assert_eq!(plan.len(), 2);
        assert_eq!(plan.segments()[1].offset, 24_000);
        assert_eq!(plan.segments()[1].start, 0);
        assert_eq!(t.position(), 64);
    }

    #[test]
    fn stop_during_count_in_returns_to_origin() {
        let m = map();
        let mut t = Transport::new();
        t.apply(TransportCommand::SetCountIn(4.0), &m);
        t.apply(TransportCommand::Locate(5000), &m);
        t.apply(TransportCommand::Play, &m);
        t.plan_block(256, &m);
        t.apply(TransportCommand::Stop, &m);
        let plan = t.plan_block(256, &m);
        assert!(plan.flags.stopped);
        assert_eq!(t.position(), 5000);
        assert_eq!(t.play_state(), PlayState::Stopped);
    }

    #[test]
    fn punch_and_pre_roll_gate_recording() {
        let m = map();
        let mut t = Transport::new();
        t.apply(TransportCommand::SetRecord(true), &m);
        t.apply(
            TransportCommand::SetPunch {
                in_beats: 2.0,
                out_beats: 3.0,
            },
            &m,
        );
        t.apply(TransportCommand::SetPunchEnabled(true), &m);
        t.apply(TransportCommand::SetPreRoll(1.0), &m);
        t.apply(TransportCommand::LocateBeats(1.5), &m);
        t.apply(TransportCommand::Play, &m);
        assert_eq!(t.position(), 12_000, "pre-roll starts one beat earlier");
        let mut on_ranges = Vec::new();
        let mut current: Option<(i64, i64)> = None;
        for _ in 0..200 {
            let plan = t.plan_block(777, &m);
            check_cover(&plan, 777);
            for s in plan.segments() {
                if s.recording {
                    current = Some(match current {
                        Some((a, b)) if b == s.start => (a, s.end()),
                        _ => (s.start, s.end()),
                    });
                } else if let Some(r) = current.take() {
                    on_ranges.push(r);
                }
            }
        }
        if let Some(r) = current.take() {
            on_ranges.push(r);
        }
        assert_eq!(on_ranges, vec![(48_000, 72_000)]);
    }

    #[test]
    fn pre_roll_without_punch_records_from_play_position() {
        let m = map();
        let mut t = Transport::new();
        t.apply(TransportCommand::SetRecord(true), &m);
        t.apply(TransportCommand::SetPreRoll(2.0), &m);
        t.apply(TransportCommand::LocateBeats(4.0), &m);
        t.apply(TransportCommand::Play, &m);
        let mut first_rec = None;
        for _ in 0..300 {
            let plan = t.plan_block(333, &m);
            for s in plan.segments() {
                if s.recording && first_rec.is_none() {
                    first_rec = Some(s.start);
                }
            }
        }
        assert_eq!(first_rec, Some(96_000));
    }

    /// With the loop on and the playhead at or past its end, the pre-roll plays through the
    /// loop end to the place recording starts at, instead of going round before it.
    #[test]
    fn a_pre_roll_reaches_a_record_start_at_or_past_the_loop_end() {
        let m = map();
        for record_at in [4.0, 5.0] {
            let mut t = Transport::new();
            t.apply(
                TransportCommand::SetLoop {
                    start_beats: 0.0,
                    end_beats: 4.0,
                },
                &m,
            );
            t.apply(TransportCommand::SetLoopEnabled(true), &m);
            t.apply(TransportCommand::SetRecord(true), &m);
            t.apply(TransportCommand::SetPreRoll(2.0), &m);
            t.apply(TransportCommand::LocateBeats(record_at), &m);
            t.apply(TransportCommand::Play, &m);
            let gate = m.beats_to_samples(record_at);
            let mut at = m.beats_to_samples(record_at - 2.0);
            let mut first_rec = None;
            for _ in 0..500 {
                for s in t.plan_block(333, &m).segments() {
                    assert_eq!(s.start, at, "played through, record start {record_at}");
                    assert!(!s.looped);
                    at = s.end();
                    if s.recording && first_rec.is_none() {
                        first_rec = Some(s.start);
                    }
                }
            }
            assert_eq!(first_rec, Some(gate));
        }
    }

    /// A record start inside the loop is as before: the loop goes round behind it.
    #[test]
    fn a_pre_roll_to_a_record_start_inside_the_loop_still_loops() {
        let m = map();
        let mut t = Transport::new();
        t.apply(
            TransportCommand::SetLoop {
                start_beats: 0.0,
                end_beats: 4.0,
            },
            &m,
        );
        t.apply(TransportCommand::SetLoopEnabled(true), &m);
        t.apply(TransportCommand::SetRecord(true), &m);
        t.apply(TransportCommand::SetPreRoll(1.0), &m);
        t.apply(TransportCommand::LocateBeats(3.0), &m);
        t.apply(TransportCommand::Play, &m);
        let mut wraps = 0;
        for _ in 0..500 {
            for s in t.plan_block(333, &m).segments() {
                wraps += u32::from(s.looped);
                assert!(s.end() <= m.beats_to_samples(4.0));
            }
        }
        assert!(wraps >= 1);
    }

    #[test]
    fn locate_while_playing_marks_discontinuity() {
        let m = map();
        let mut t = Transport::new();
        t.apply(TransportCommand::Play, &m);
        t.plan_block(64, &m);
        let rev = t.discontinuity_revision();
        t.apply(TransportCommand::Locate(10_000), &m);
        let plan = t.plan_block(64, &m);
        assert!(plan.flags.located);
        assert!(plan.segments()[0].discontinuity);
        assert_eq!(plan.segments()[0].start, 10_000);
        assert_eq!(t.discontinuity_revision(), rev + 1);
        t.apply(TransportCommand::Locate(-5), &m);
        assert_eq!(t.position(), 0);
    }

    #[test]
    fn a_locate_past_every_song_plays_on() {
        let m = map();
        let mut t = Transport::new();
        t.apply(TransportCommand::Play, &m);
        for far in [
            TransportCommand::Locate(i64::MAX),
            TransportCommand::LocateBeats(1.0e300),
        ] {
            t.apply(far, &m);
            let plan = t.plan_block(64, &m);
            let start = plan.segments()[0].start;
            assert_eq!(start, MAX_POSITION);
            assert_eq!(t.position(), start + 64);
        }
    }

    #[test]
    fn return_to_start_on_stop() {
        let m = map();
        let mut t = Transport::new();
        t.apply(TransportCommand::SetReturnToStart(true), &m);
        t.apply(TransportCommand::Locate(1234), &m);
        t.apply(TransportCommand::Play, &m);
        t.plan_block(4096, &m);
        t.apply(TransportCommand::Stop, &m);
        assert_eq!(t.position(), 1234);
        let mut legacy = Transport::new();
        legacy.apply(TransportCommand::Play, &m);
        legacy.plan_block(4096, &m);
        legacy.apply(TransportCommand::Stop, &m);
        assert_eq!(legacy.position(), 4096);
    }

    #[test]
    fn pause_keeps_the_playhead_and_play_resumes_there() {
        let m = map();
        let mut t = Transport::new();
        t.apply(TransportCommand::SetRecord(true), &m);
        t.apply(TransportCommand::SetReturnToStart(true), &m);
        t.apply(TransportCommand::SetPreRoll(1.0), &m);
        t.apply(TransportCommand::Locate(48_000), &m);
        t.apply(TransportCommand::Play, &m);
        // Pre-roll: rolling from one beat (24_000 at 120 bpm) before the play position.
        assert_eq!(t.position(), 24_000);
        t.plan_block(30_000, &m);
        t.apply(TransportCommand::Pause, &m);
        assert_eq!(t.play_state(), PlayState::Stopped);
        assert_eq!(
            t.position(),
            54_000,
            "the playhead stays despite return-to-start"
        );
        assert!(t.plan_block(64, &m).flags.stopped);
        // Pause while stopped: nothing.
        t.apply(TransportCommand::Pause, &m);
        assert_eq!(t.position(), 54_000);
        // Play continues from there, without a second pre-roll.
        t.apply(TransportCommand::Play, &m);
        assert_eq!(t.position(), 54_000);
        let plan = t.plan_block(1_000, &m);
        assert_eq!(plan.segments()[0].start, 54_000);
        assert!(plan.segments()[0].recording);
        // Stop with return-to-start goes back to where playback first started.
        t.apply(TransportCommand::Stop, &m);
        assert_eq!(t.position(), 48_000);
        // The next Play is a fresh start again (pre-roll applies).
        t.apply(TransportCommand::Play, &m);
        assert_eq!(t.position(), 24_000);
        t.apply(TransportCommand::Stop, &m);
    }

    #[test]
    fn pause_in_the_pre_roll_keeps_the_record_gate_and_a_locate_ends_the_pause() {
        let m = map();
        let mut t = Transport::new();
        t.apply(TransportCommand::SetRecord(true), &m);
        t.apply(TransportCommand::SetPreRoll(2.0), &m);
        t.apply(TransportCommand::Locate(48_000), &m);
        t.apply(TransportCommand::Play, &m);
        t.plan_block(12_000, &m);
        t.apply(TransportCommand::Pause, &m);
        assert_eq!(t.position(), 12_000);
        t.apply(TransportCommand::Play, &m);
        let plan = t.plan_block(48_000, &m);
        // Still not recording before the play position, recording from it.
        let segs = plan.segments();
        assert!(segs.iter().any(|s| s.start == 12_000 && !s.recording));
        assert!(segs.iter().any(|s| s.start == 48_000 && s.recording));
        t.apply(TransportCommand::Pause, &m);
        assert_eq!(t.position(), 60_000);
        // A locate while paused: the next Play is a fresh start from the new place.
        t.apply(TransportCommand::Locate(96_000), &m);
        t.apply(TransportCommand::Play, &m);
        assert_eq!(t.position(), 48_000, "pre-roll from the located position");
    }

    #[test]
    fn pause_during_a_count_in_is_a_stop() {
        let m = map();
        let mut t = Transport::new();
        t.apply(TransportCommand::SetCountIn(4.0), &m);
        t.apply(TransportCommand::Locate(10_000), &m);
        t.apply(TransportCommand::Play, &m);
        t.plan_block(1_000, &m);
        assert_eq!(t.play_state(), PlayState::CountIn);
        t.apply(TransportCommand::Pause, &m);
        assert_eq!(t.play_state(), PlayState::Stopped);
        assert_eq!(t.position(), 10_000);
        // Not a resume: Play counts in again from the same place.
        t.apply(TransportCommand::Play, &m);
        assert_eq!(t.play_state(), PlayState::CountIn);
        assert_eq!(t.position(), 10_000);
    }

    #[test]
    fn rebase_keeps_musical_position() {
        let a = map();
        let b = TempoMap::constant(48_000.0, 60.0, TimeSignature::COMMON);
        let mut t = Transport::new();
        t.apply(TransportCommand::LocateBeats(10.0), &a);
        t.rebase(&a, &b);
        assert_eq!(t.position(), 480_000);
        t.rescale_sample_rate(48_000.0, 96_000.0);
        assert_eq!(t.position(), 960_000);
    }

    #[test]
    fn transport_info_reports_bars_and_tempo() {
        let m = map();
        let mut t = Transport::new();
        t.apply(TransportCommand::LocateBeats(9.0), &m);
        t.apply(TransportCommand::Play, &m);
        let plan = t.plan_block(16, &m);
        let info = t.info(&plan.segments()[0], &m);
        assert!(info.playing);
        assert_eq!(info.bar_index, 2);
        assert!((info.position_beats - 9.0).abs() < 1e-12);
        assert!((info.bar_start_beats - 8.0).abs() < 1e-12);
        assert!((info.tempo_bpm - 120.0).abs() < 1e-12);
    }

    /// Every field of the legacy host position: tempo,
    /// playing, recording, position in beats, time signature, time in samples and seconds,
    /// looping with its loop points in beats, and the beat of the last bar start under a meter
    /// map.
    #[test]
    fn transport_info_carries_every_legacy_playhead_field() {
        use crate::tempo::{MeterPoint, TempoPoint, TempoShape};
        // 120 bpm, 90 bpm from beat 8; 4/4, 3/4 from bar 2 (beat 8): bars start at 0, 4, 8,
        // 11, 14, ...
        let m = TempoMap::build(
            48_000.0,
            120.0,
            TimeSignature::COMMON,
            &[
                TempoPoint {
                    beat: 0.0,
                    bpm: 120.0,
                    shape: TempoShape::Step,
                },
                TempoPoint {
                    beat: 8.0,
                    bpm: 90.0,
                    shape: TempoShape::Step,
                },
            ],
            &[MeterPoint {
                bar: 2,
                numerator: 3,
                denominator: 4,
            }],
        );
        let mut t = Transport::new();
        t.apply(
            TransportCommand::SetLoop {
                start_beats: 4.0,
                end_beats: 20.0,
            },
            &m,
        );
        t.apply(TransportCommand::SetLoopEnabled(true), &m);
        t.apply(TransportCommand::SetRecord(true), &m);
        t.apply(TransportCommand::LocateBeats(12.5), &m);

        // Stopped: not playing, not recording, the position is still reported.
        let plan = t.plan_block(64, &m);
        let info = t.info(&plan.segments()[0], &m);
        assert!(!info.playing);
        assert!(!info.recording);
        assert!((info.position_beats - 12.5).abs() < 1e-9);

        t.apply(TransportCommand::Play, &m);
        let plan = t.plan_block(64, &m);
        let info = t.info(&plan.segments()[0], &m);
        // bpm, isPlaying, isRecording.
        assert!((info.tempo_bpm - 90.0).abs() < 1e-12);
        assert!(info.playing);
        assert!(info.recording);
        // Beat position and sample time: 8 beats at 120 bpm (4 s) + 4.5 beats at 90 bpm (3 s).
        assert!((info.position_beats - 12.5).abs() < 1e-9);
        assert_eq!(info.position, SampleTime(7 * 48_000));
        // Time in seconds is the sample position over the sample rate.
        #[allow(clippy::cast_precision_loss, reason = "a small sample position")]
        let seconds = info.position.0 as f64 / info.sample_rate;
        assert!((seconds - 7.0).abs() < 1e-12);
        assert!((m.beats_to_seconds(info.position_beats) - seconds).abs() < 1e-9);
        // Time signature and the beat of the last bar start follow the meter map.
        assert_eq!(
            info.time_signature,
            TimeSignature {
                numerator: 3,
                denominator: 4
            }
        );
        assert!((info.bar_start_beats - 11.0).abs() < 1e-12);
        assert_eq!(info.bar_index, 3);
        // Looping and the loop points, in beats.
        assert!(info.looping);
        assert!((info.loop_start_beats - 4.0).abs() < 1e-12);
        assert!((info.loop_end_beats - 20.0).abs() < 1e-12);

        // Before the changes: base tempo and meter.
        t.apply(TransportCommand::LocateBeats(5.0), &m);
        t.apply(TransportCommand::SetLoopEnabled(false), &m);
        let plan = t.plan_block(64, &m);
        let info = t.info(&plan.segments()[0], &m);
        assert!((info.tempo_bpm - 120.0).abs() < 1e-12);
        assert_eq!(info.time_signature, TimeSignature::COMMON);
        assert!((info.bar_start_beats - 4.0).abs() < 1e-12);
        assert_eq!(info.position, SampleTime(5 * 24_000));
        assert!(!info.looping);
    }

    #[test]
    fn very_short_loop_in_long_block_covers_all_frames() {
        let m = TempoMap::constant(8_000.0, 999.0, TimeSignature::COMMON);
        let mut t = Transport::new();
        t.apply(
            TransportCommand::SetLoop {
                start_beats: 0.0,
                end_beats: 0.25,
            },
            &m,
        );
        t.apply(TransportCommand::SetLoopEnabled(true), &m);
        t.apply(TransportCommand::Play, &m);
        let plan = t.plan_block(4096, &m);
        check_cover(&plan, 4096);
        assert_eq!(plan.len(), MAX_SEGMENTS);
    }
}
