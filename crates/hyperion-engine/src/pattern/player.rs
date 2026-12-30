//! The real-time pattern player: Song-mode clips and the Pattern-mode loop.
//!
//! Per call (internally split into chunks of at most `max_block` frames):
//!
//! 1. Instances are built from the clips (Song) or the current pattern (Pattern). Each instance
//!    has an [`InstanceClock`] that maps its pattern occurrences to absolute times, and an owner
//!    id that tags its voices and held MIDI notes.
//! 2. Discontinuity, transport stop (`rolling == false`) and retired instances are handled at
//!    frame 0; lane banks are checked against the snapshot.
//! 3. For every pattern with something to play, every lane walks its note events in time order.
//!    Sample/synth lanes render their voices up to each event and apply it at its exact sample;
//!    plug-in lanes write MIDI. Then the pattern mixer runs and its master is added into `out`.
//!
//! Every event time is a pure function of the absolute position and the snapshot, voices only
//! count samples, and the summation order is fixed (lane, then voice slot), so the output is
//! bit-identical for any block partition.

use hyperion_core::{AudioViewMut, EventBody, EventBuffer, TransportInfo};

use super::host::LaneHost;
use super::midi::{
    ExprInit, HeldEdit, LedgerEntry, LegatoTarget, MAX_GLIDES, MidiState, NO_DUE, SlideBend,
    note_velocity,
};
use super::mixer::{
    Bridge, ChannelInserts, InsertCall, MixScratch, NoInserts, PatternMixerState, mix_pattern_with,
};
use super::model::{
    LaneSnapshot, LaneSource, MIXER_CHANNELS, NoteEvent, PATTERN_COUNT, PatternSetSnapshot,
    PatternSnapshot,
};
use super::timing::{ClockKind, InstanceClock, LoopSamples, PatternLoop, bridge_samples};
use super::voice::{Bank, BankKey, LaneCtx, NoteStart, RateConsts, begin_release};
use crate::tempo::TempoMap;

/// A pattern clip on the Song timeline (sorted by start in the slice handed to the player).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PatternClipRef {
    /// Stable clip identity: owns the clip's voices and held MIDI notes (two clips of one pattern
    /// play independently).
    pub clip_id: u64,
    /// Pattern index (`< 64`).
    pub pattern: u8,
    /// Clip start on the timeline (song beats).
    pub start_beats: f64,
    /// Clip length (beats).
    pub length_beats: f64,
    /// Left trim: pattern beats skipped at the clip start (advances the source, never restarts).
    pub source_offset_beats: f64,
    /// Muted clips are skipped.
    pub muted: bool,
    /// Linear clip gain (1 = unchanged). Multiplies each sample and synth voice the clip starts,
    /// after the voice gain clamp, and the output of the lane instruments the clip's pattern
    /// plays (when clips of one pattern overlap, an instrument takes the gain of the last of
    /// them). Not finite or negative counts as 0.
    pub gain: f32,
}

/// Fixed capacities and options of a [`PatternPlayer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayerConfig {
    /// Lanes that can sound at the same time (each owns 32 voices).
    pub lane_banks: usize,
    /// Held plug-in lane notes (legacy 512).
    pub ledger_capacity: usize,
    /// Concurrent native slides on plug-in lanes.
    pub max_slides: usize,
    /// MIDI events generated per chunk.
    pub max_midi_events: usize,
    /// Note events of one lane per chunk.
    pub max_lane_events: usize,
    /// Pattern instances (overlapping clips) per chunk.
    pub max_instances: usize,
    /// Pattern-mode wrap bridge (on for parity).
    pub loop_bridge: bool,
}

impl Default for PlayerConfig {
    fn default() -> Self {
        Self {
            lane_banks: 64,
            ledger_capacity: 512,
            max_slides: 64,
            max_midi_events: 4096,
            max_lane_events: 8192,
            max_instances: 64,
            loop_bridge: true,
        }
    }
}

/// Counters of repaired or dropped work (cumulative until [`PatternPlayer::reset_stats`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PlayerStats {
    /// Voices ended because their output was not finite.
    pub voice_repairs: u64,
    /// Mixer channel blocks that contained non-finite samples.
    pub channel_repairs: u64,
    /// Voices stolen because a lane hit its voice limit.
    pub voices_stolen: u64,
    /// Notes not played because no lane bank was free.
    pub voices_dropped: u64,
    /// Clips ignored because too many overlapped one chunk.
    pub instances_dropped: u64,
    /// Lane events dropped because a chunk had too many.
    pub events_dropped: u64,
    /// MIDI events dropped (queue or output buffer full).
    pub midi_dropped: u64,
    /// Plug-in notes not started because the ledger was full.
    pub ledger_full: u64,
    /// Native slides on plug-in lanes not sent because the slide table was full.
    pub slides_dropped: u64,
}

/// Owner id of the Pattern-mode instance of `pattern`.
pub const fn pattern_mode_owner(pattern: u8) -> u64 {
    u64::MAX - pattern as u64
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Instance {
    owner: u64,
    pattern: u8,
    clock: InstanceClock,
    /// `[start, end)` on the instance time axis.
    region: (i64, i64),
    /// Chase (resume sounding notes) at this time, in the first piece only.
    chase_at: Option<i64>,
    /// Clip gain (1 in Pattern mode).
    gain: f32,
}

/// A continuous stretch of the chunk: times `[t0, t1)` at frames `frame..`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Piece {
    t0: i64,
    t1: i64,
    frame: usize,
}

impl Piece {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "times inside the piece map to frames of the chunk"
    )]
    fn frame_of(&self, t: i64) -> usize {
        self.frame + (t - self.t0) as usize
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "piece lengths are chunk frame counts"
    )]
    fn end_frame(&self) -> usize {
        self.frame + (self.t1 - self.t0) as usize
    }
}

/// End time of the occurrence of a slide's source note that sounds at the slide onset `onset`
/// (the latest source slice starting at or before it); `onset` when there is none.
fn slide_source_end(
    events: &[NoteEvent],
    source: Option<u32>,
    clock: &InstanceClock,
    tempo: &TempoMap,
    onset: i64,
) -> i64 {
    let Some(source) = source else {
        return onset;
    };
    let mut best: Option<(i64, i64)> = None;
    for s in events.iter().filter(|s| s.note_id == source && !s.slide) {
        let (k, start) = clock.latest_before(tempo, s.beat, onset + 1);
        if start <= onset && best.is_none_or(|(b, _)| start > b) {
            best = Some((start, clock.time(tempo, k, s.beat + s.length)));
        }
    }
    best.map_or(onset, |(_, end)| end)
}

const CLASS_CHASE: u8 = 0;

/// Owner of the preview notes ([`PatternPlayer::preview_note`]); no clip has it.
pub(crate) const PREVIEW_OWNER: u64 = u64::MAX - 1;

/// Preview notes queued between two renders.
const MAX_PREVIEWS: usize = 32;

/// A queued preview note: a note-on (`velocity > 0`, `0..=1`) or a note-off.
#[derive(Debug, Clone, Copy, Default)]
struct PreviewNote {
    pattern: u8,
    lane: u32,
    key: u8,
    velocity: f32,
    /// Frame of the render it plays at (0 for an editor preview).
    frame: u32,
}
/// Another lane of the choke group starts a note. In front of the lane's own onsets of the
/// same frame: what starts together is not choked.
const CLASS_GROUP: u8 = 1;
const CLASS_ONSET: u8 = 2;
const CLASS_CHOKE: u8 = 3;

/// One note event of a lane inside a piece.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LaneEvent {
    frame: usize,
    class: u8,
    inst: u16,
    /// Onset time for chase events (they apply in onset order), 0 otherwise.
    aux: i64,
    seq: u32,
    idx: u32,
    k: i64,
    /// Time the event applies at.
    time: i64,
    /// Onset time of the occurrence.
    onset: i64,
}

/// A note start of a lane that is in a choke group, inside one piece of the chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GroupOnset {
    piece: usize,
    lane: usize,
    group: u8,
    frame: usize,
    inst: u16,
    k: i64,
    time: i64,
}

/// Mode of a render call.
#[derive(Debug, Clone, Copy)]
enum Mode<'a> {
    Song(&'a [PatternClipRef]),
    Pattern {
        pattern: u8,
        loop_range: Option<PatternLoop>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CursorState {
    pattern: u8,
    next: i64,
    ended_at_wrap: bool,
}

/// Renders pattern clips and the Pattern-mode loop: sample and synth lanes into audio, plug-in
/// lanes into MIDI, through each pattern's mixer. All memory is allocated by the constructor;
/// [`render_clips`](Self::render_clips), [`render_pattern`](Self::render_pattern),
/// [`stop`](Self::stop) and [`reset`](Self::reset) are real-time safe.
#[derive(Debug)]
pub struct PatternPlayer {
    consts: RateConsts,
    max_block: usize,
    config: PlayerConfig,
    banks: Box<[Bank]>,
    mixers: Box<[PatternMixerState]>,
    scratch: MixScratch,
    midi: MidiState,
    bridge: Bridge,
    /// MIDI of the current chunk when lane instruments are hosted (frames from the chunk start).
    chunk_midi: EventBuffer,
    instances: Vec<Instance>,
    clocks: Vec<(u64, InstanceClock)>,
    prev_owners: Vec<u64>,
    pieces: Vec<Piece>,
    wraps: Vec<usize>,
    events: Vec<LaneEvent>,
    /// Note starts of the choke-group lanes of the pattern being rendered, all pieces.
    group_onsets: Vec<GroupOnset>,
    render_clock: i64,
    flush_pending: bool,
    /// The pattern set changed since the last render ([`PatternPlayer::pattern_set_changed`]).
    set_changed: bool,
    /// This chunk applies an edit of the pattern set: it chases the notes under the playhead
    /// that do not sound yet.
    edit_chase: bool,
    /// Preview notes for the next render ([`PatternPlayer::preview_note`]).
    previews: [PreviewNote; MAX_PREVIEWS],
    preview_count: usize,
    cursor: Option<CursorState>,
    /// The chunk being rendered is Song mode: lanes play the notes their view shows
    /// ([`LaneSnapshot::song_events`]).
    song: bool,
    stats: PlayerStats,
    /// Block peaks of the mixer channels since [`PatternPlayer::take_mixer_peaks`].
    mixer_peaks: [[f32; 2]; MIXER_CHANNELS],
    /// Sums of squares of the mixer channels since [`PatternPlayer::take_mixer_energy`].
    mixer_energy: [[f64; 2]; MIXER_CHANNELS],
    /// The user drags the playhead ([`PatternPlayer::set_scrubbing`]): no note starts.
    scrubbing: bool,
    /// A drag ended: the next rolling chunk chases the notes under the playhead.
    chase_after_scrub: bool,
    /// The patterns the player renders, one bit each ([`PatternPlayer::set_patterns_mask`]).
    patterns_mask: u64,
}

impl Default for PatternPlayer {
    fn default() -> Self {
        Self::new(48_000.0, 512)
    }
}

impl PatternPlayer {
    /// A player for `sample_rate` and blocks of up to `max_block` frames (longer calls are split
    /// internally). Allocates everything up front.
    pub fn new(sample_rate: f64, max_block: usize) -> Self {
        Self::with_config(sample_rate, max_block, PlayerConfig::default())
    }

    /// [`PatternPlayer::new`] with explicit capacities.
    pub fn with_config(sample_rate: f64, max_block: usize, config: PlayerConfig) -> Self {
        let sr = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        let max_block = max_block.max(1);
        let lanes = config.lane_banks.max(1);
        Self {
            consts: RateConsts::new(sr),
            max_block,
            config,
            banks: (0..lanes).map(|_| Bank::default()).collect(),
            mixers: (0..PATTERN_COUNT)
                .map(|_| PatternMixerState::default())
                .collect(),
            scratch: MixScratch::new(max_block),
            midi: MidiState::new(
                config.ledger_capacity,
                config.max_slides,
                config.max_midi_events,
            ),
            bridge: Bridge::default(),
            chunk_midi: EventBuffer::with_capacity(config.max_midi_events.max(16)),
            instances: Vec::with_capacity(config.max_instances.max(1)),
            clocks: Vec::with_capacity(config.max_instances.max(1)),
            prev_owners: Vec::with_capacity(config.max_instances.max(1)),
            pieces: Vec::with_capacity(max_block + 2),
            wraps: Vec::with_capacity(max_block + 2),
            events: Vec::with_capacity(config.max_lane_events.max(16)),
            group_onsets: Vec::with_capacity(config.max_lane_events.max(16)),
            render_clock: 0,
            flush_pending: false,
            set_changed: false,
            edit_chase: false,
            previews: [PreviewNote::default(); MAX_PREVIEWS],
            preview_count: 0,
            cursor: None,
            song: true,
            stats: PlayerStats::default(),
            mixer_peaks: [[0.0; 2]; MIXER_CHANNELS],
            mixer_energy: [[0.0; 2]; MIXER_CHANNELS],
            scrubbing: false,
            chase_after_scrub: false,
            patterns_mask: u64::MAX,
        }
    }

    /// Restricts the player to the patterns whose bit is set in `mask` (all by default). Set
    /// before the first render: a pattern that takes part in connections across the mixers
    /// renders in a player of its own, and the track's player leaves it out.
    pub(crate) fn set_patterns_mask(&mut self, mask: u64) {
        self.patterns_mask = mask;
    }

    /// Takes over everything that sounds of `pattern` from `from`: its voices, held plug-in
    /// notes, slides, mixer state and, when Pattern mode plays it, its cursor. For a pattern that changes the
    /// player it renders in while it plays; the pattern then continues as if nothing happened.
    /// What does not fit is left behind and counted. Real-time safe.
    pub(crate) fn take_pattern(&mut self, from: &mut Self, pattern: u8) {
        if !self.is_sounding() {
            // Nothing here refers to this player's own clock yet.
            self.render_clock = from.render_clock;
        }
        let shift = self.render_clock - from.render_clock;
        for old in from
            .banks
            .iter_mut()
            .filter(|b| b.key.is_some_and(|k| k.pattern == pattern))
        {
            if let Some(free) = self.banks.iter_mut().find(|b| b.key.is_none()) {
                core::mem::swap(free, old);
            } else {
                old.kill_all();
                old.key = None;
                self.stats.voices_dropped += 1;
            }
        }
        self.midi
            .take_pattern(&mut from.midi, pattern, shift, &mut self.stats);
        if let (Some(mine), Some(old)) = (
            self.mixers.get_mut(usize::from(pattern)),
            from.mixers.get_mut(usize::from(pattern)),
        ) {
            core::mem::swap(mine, old);
            old.reset();
        }
        for &owner in &from.prev_owners {
            if !self.prev_owners.contains(&owner)
                && self.prev_owners.len() < self.prev_owners.capacity()
            {
                self.prev_owners.push(owner);
            }
        }
        if from.cursor.is_some_and(|c| c.pattern == pattern) {
            self.cursor = from.cursor;
            self.bridge = from.bridge;
        }
        self.flush_pending |= from.flush_pending;
        self.chase_after_scrub |= from.chase_after_scrub;
        self.scrubbing = from.scrubbing;
    }

    /// Some voice, held note or slide of the player is running.
    fn is_sounding(&self) -> bool {
        self.banks.iter().any(|b| b.key.is_some()) || self.midi.is_active()
    }

    /// While `scrubbing` (the user drags the playhead) no
    /// lane note starts: sample and synth lanes trigger no voice, plug-in lanes send no
    /// note-on, nothing is chased and no choke group cuts; what sounds rings out and held
    /// plug-in notes are still released. When it ends, the next rolling render chases the
    /// notes under the playhead, as after a locate (legacy: the play start revision moves).
    /// Real-time safe.
    pub fn set_scrubbing(&mut self, scrubbing: bool) {
        if self.scrubbing && !scrubbing {
            self.chase_after_scrub = true;
        }
        self.scrubbing = scrubbing;
    }

    /// Sample rate.
    pub fn sample_rate(&self) -> f64 {
        self.consts.sr
    }

    /// Largest chunk rendered at once.
    pub fn max_block(&self) -> usize {
        self.max_block
    }

    /// Counters since construction or [`PatternPlayer::reset_stats`].
    pub fn stats(&self) -> PlayerStats {
        self.stats
    }

    /// Sample peaks (linear, left and right) of the pattern mixer channels, index 0 the master,
    /// over everything rendered since the last call; the peaks are reset. A channel is measured
    /// behind its inserts, EQ, fader and pan, and reads zero while it is muted or silent. All
    /// patterns the player renders share the channels (the highest peak counts), as the legacy
    /// pattern mixer meters do. Real-time safe.
    pub fn take_mixer_peaks(&mut self) -> [[f32; 2]; MIXER_CHANNELS] {
        core::mem::replace(&mut self.mixer_peaks, [[0.0; 2]; MIXER_CHANNELS])
    }

    /// Sums of squares (left and right) of the pattern mixer channels, index 0 the master,
    /// over everything rendered since the last call, measured where
    /// [`take_mixer_peaks`](Self::take_mixer_peaks) measures; reset by the call. Patterns
    /// rendered together add their energy. Real-time safe.
    pub fn take_mixer_energy(&mut self) -> [[f64; 2]; MIXER_CHANNELS] {
        core::mem::replace(&mut self.mixer_energy, [[0.0; 2]; MIXER_CHANNELS])
    }

    /// Clears the counters.
    pub fn reset_stats(&mut self) {
        self.stats = PlayerStats::default();
    }

    /// Sounding sample/synth voices (layers included).
    pub fn active_voices(&self) -> usize {
        self.banks.iter().map(Bank::active_count).sum()
    }

    /// Plug-in lane notes currently held (note-on sent, note-off pending).
    pub fn held_midi_notes(&self) -> usize {
        self.midi.held_notes()
    }

    /// Active voices (tests).
    #[cfg(test)]
    pub(crate) fn voices(&self) -> impl Iterator<Item = &super::voice::Voice> + '_ {
        self.banks
            .iter()
            .flat_map(|b| b.voices.iter())
            .filter(|v| v.active)
    }

    /// Hard stop: every voice is cut now and the next render call
    /// sends note-offs at frame 0 for every held plug-in note. Mixer tails are cleared.
    pub fn stop(&mut self) {
        for b in self.banks.iter_mut() {
            b.kill_all();
            b.key = None;
        }
        for m in self.mixers.iter_mut() {
            m.reset();
        }
        self.midi.stop_slides(|_| true);
        self.flush_pending = self.midi.held_notes() > 0;
        self.prev_owners.clear();
        self.bridge.invalidate();
        self.cursor = None;
        // Queued previews belong to before the stop: none may start after it (1.x "panic
        // revived a queued sampler preview").
        self.preview_count = 0;
    }

    /// The pattern set the player renders was replaced while it may be playing (an edit). The
    /// next render that continues playback compares what sounds with the new set: a held note
    /// or voice whose note is gone or moved (other onset or key) ends at once, a note whose
    /// length changed gets its new end, and a note of the new set under the playhead that
    /// does not sound yet starts. Real-time safe.
    pub(crate) fn pattern_set_changed(&mut self) {
        self.set_changed = true;
    }

    /// Queues a preview note for lane `lane` of pattern `pattern` (legacy pattern-editor
    /// audition): a note-on starts a voice of the lane's sampler or synth (its envelope, filter
    /// and pitch) or sends the note to the lane's plug-in, held until the matching note-off.
    /// Previews play whether the transport runs or not, beside the pattern's own notes; a
    /// locate or a transport stop leaves them alone, a hard [`stop`](Self::stop) ends them.
    /// `false` for other events and when the queue of 32 is full of note-ons and this is a
    /// note-on. A note-off is never lost to a full queue: it takes the place of the newest
    /// queued note-on (that start is dropped and counted), so no voice is left held (1.x "full
    /// pad queue dropped a necessary note release"). Real-time safe.
    ///
    /// `frame` is the frame of the next render it plays at (0 for an editor preview; a live
    /// lane note's time stamp): a voice starts there, a plug-in lane gets the note at that
    /// frame, and a note-off closes the gate there. A frame past the render plays on its last
    /// frame.
    pub(crate) fn preview_note_at(
        &mut self,
        pattern: u8,
        lane: u32,
        body: EventBody,
        frame: u32,
    ) -> bool {
        let (key, velocity) = match body {
            EventBody::NoteOn { key, velocity, .. } if velocity > 0.0 => (key, velocity.min(1.0)),
            EventBody::NoteOn { key, .. } | EventBody::NoteOff { key, .. } => (key, 0.0),
            _ => return false,
        };
        let index = if self.preview_count < MAX_PREVIEWS {
            self.preview_count
        } else if velocity > 0.0 {
            self.stats.events_dropped += 1;
            return false;
        } else {
            // Full: the release replaces the newest queued start; the rest keep their order.
            let Some(start) = self.previews[..self.preview_count]
                .iter()
                .rposition(|p| p.velocity > 0.0)
            else {
                self.stats.events_dropped += 1;
                return false;
            };
            self.previews
                .copy_within(start + 1..self.preview_count, start);
            self.preview_count -= 1;
            self.stats.events_dropped += 1;
            self.preview_count
        };
        let slot = &mut self.previews[index];
        *slot = PreviewNote {
            pattern,
            lane,
            key: key & 0x7f,
            velocity,
            frame,
        };
        self.preview_count += 1;
        true
    }

    /// Plays the queued preview notes at their frames of this chunk of `n` frames.
    fn play_previews(&mut self, set: &PatternSetSnapshot, n: usize) {
        let count = core::mem::take(&mut self.preview_count);
        let last = i64::try_from(n.saturating_sub(1)).unwrap_or(0);
        for i in 0..count.min(MAX_PREVIEWS) {
            let note = self.previews[i];
            let frame = i64::from(note.frame).min(last);
            let Some(lane) = lane_of(set, note.pattern, note.lane) else {
                continue;
            };
            if let LaneSource::Plugin { generator } = lane.source {
                if note.velocity > 0.0 {
                    let entry = LedgerEntry {
                        active: true,
                        owner: PREVIEW_OWNER,
                        pattern: note.pattern,
                        lane: note.lane,
                        note_id: u32::from(note.key),
                        sub_id: u64::from(note.key),
                        channel: lane.midi_channel,
                        key: note.key,
                        port: generator,
                        due: NO_DUE,
                        beat: f64::NAN,
                        clip_due: NO_DUE,
                        ..LedgerEntry::default()
                    };
                    let velocity = note_velocity(lane.velocity, note.velocity * 127.0);
                    self.midi.note_on(entry, velocity, frame, &mut self.stats);
                } else {
                    self.midi.release_where(frame, &mut self.stats, |e| {
                        e.owner == PREVIEW_OWNER
                            && e.pattern == note.pattern
                            && e.lane == note.lane
                            && e.key == note.key
                    });
                }
                continue;
            }
            let key = BankKey {
                pattern: note.pattern,
                lane: note.lane,
                kind: lane.kind_code(),
                sample: lane.sample_key(),
            };
            let mut bank = self.banks.iter().position(|b| b.key == Some(key));
            if note.velocity <= 0.0 {
                if let Some(b) = bank {
                    let sr = self.consts.sr;
                    for v in self.banks[b].voices.iter_mut() {
                        if v.active
                            && !v.releasing
                            && v.owner == Some(PREVIEW_OWNER)
                            && v.note_midi == i32::from(note.key)
                        {
                            if frame > 0 {
                                // The gate closes at `frame` (it counts down from now).
                                if v.release_in < 0 || frame < v.release_in {
                                    v.release_in = frame;
                                }
                            } else {
                                begin_release(v, lane, sr);
                            }
                        }
                    }
                }
                continue;
            }
            if lane.is_muted() {
                continue;
            }
            if bank.is_none() {
                bank = self.banks.iter().position(|b| b.key.is_none());
                match bank {
                    Some(b) => self.banks[b].key = Some(key),
                    None => {
                        self.stats.voices_dropped += 1;
                        continue;
                    }
                }
            }
            let start = NoteStart {
                owner: PREVIEW_OWNER,
                note_id: u32::MAX,
                repeat: 0,
                midi: i32::from(note.key),
                velocity: note.velocity * 127.0,
                pan: 0.0,
                elapsed: 0,
                release_in: -1,
                clip_end_in: -1,
                vibrato: None,
                note_seconds: 1.0,
                seconds_per_beat: 0.5,
                has_curve: false,
                gain: 1.0,
                beat: f64::NAN,
                length: 0.0,
                start_delay: frame,
            };
            if let Some(b) = bank {
                self.banks[b].trigger(lane, &self.consts, &start, &mut self.stats);
            }
        }
    }

    /// Forgets everything (voices, held notes without note-offs, mixer state, render clock).
    pub fn reset(&mut self) {
        self.stop();
        self.midi.reset();
        self.flush_pending = false;
        self.render_clock = 0;
    }

    /// Song mode: renders `frames` samples of the timeline from `segment_start` (samples), adding
    /// pattern audio into `out` and plug-in lane MIDI into `midi_out` (frames relative to the
    /// call). `clips` are the pattern clips of the song sorted by start. `discontinuity` marks a
    /// seek or a transport start at `segment_start`: sounding notes are faded out (8 ms) and
    /// notes covering the position are chased. With `rolling == false` no notes start, voices
    /// release (ring out per their envelope) and held MIDI notes end at frame 0.
    #[allow(
        clippy::too_many_arguments,
        reason = "the engine-facing call carries the block context"
    )]
    pub fn render_clips(
        &mut self,
        set: &PatternSetSnapshot,
        clips: &[PatternClipRef],
        segment_start: i64,
        frames: usize,
        discontinuity: bool,
        rolling: bool,
        tempo: &TempoMap,
        out: &mut AudioViewMut<'_>,
        midi_out: &mut EventBuffer,
    ) {
        self.render_clips_hosted(
            set,
            clips,
            segment_start,
            frames,
            discontinuity,
            rolling,
            tempo,
            out,
            midi_out,
            &mut [],
            &TransportInfo::default(),
        );
    }

    /// [`render_clips`](Self::render_clips) with hosted lane instruments: a plug-in lane whose
    /// generator has a running [`LaneHost`] in `hosts` plays that instrument into its channel
    /// of the pattern mixer, and its MIDI does not reach `midi_out`. `transport` is what the
    /// instruments are told about the block.
    #[allow(
        clippy::too_many_arguments,
        reason = "the engine-facing call carries the block context"
    )]
    pub fn render_clips_hosted(
        &mut self,
        set: &PatternSetSnapshot,
        clips: &[PatternClipRef],
        segment_start: i64,
        frames: usize,
        discontinuity: bool,
        rolling: bool,
        tempo: &TempoMap,
        out: &mut AudioViewMut<'_>,
        midi_out: &mut EventBuffer,
        hosts: &mut [LaneHost],
        transport: &TransportInfo,
    ) {
        self.render_clips_with_inserts(
            set,
            clips,
            segment_start,
            frames,
            discontinuity,
            rolling,
            tempo,
            out,
            midi_out,
            hosts,
            &mut NoInserts,
            transport,
        );
    }

    /// [`render_clips_hosted`](Self::render_clips_hosted) with the insert effects of the
    /// pattern mixer channels ([`ChannelInserts`]).
    #[allow(
        clippy::too_many_arguments,
        reason = "the engine-facing call carries the block context"
    )]
    pub fn render_clips_with_inserts(
        &mut self,
        set: &PatternSetSnapshot,
        clips: &[PatternClipRef],
        segment_start: i64,
        frames: usize,
        discontinuity: bool,
        rolling: bool,
        tempo: &TempoMap,
        out: &mut AudioViewMut<'_>,
        midi_out: &mut EventBuffer,
        hosts: &mut [LaneHost],
        inserts: &mut dyn ChannelInserts,
        transport: &TransportInfo,
    ) {
        let frames = frames.min(out.frames());
        let mut done = 0usize;
        while done < frames {
            let n = (frames - done).min(self.max_block);
            let t0 = segment_start + i64::try_from(done).unwrap_or(0);
            inserts.chunk_at(rolling.then_some(t0), discontinuity && done == 0);
            self.render_chunk(
                Mode::Song(clips),
                set,
                t0,
                n,
                discontinuity && done == 0,
                rolling,
                tempo,
                out,
                done,
                midi_out,
                hosts,
                inserts,
                transport,
            );
            done += n;
        }
    }

    /// Pattern mode: renders `frames` samples of `pattern` looping from cursor position `cursor`
    /// (samples from the pattern start), wrapping at the pattern end or at the end of
    /// `loop_range` exactly where [`advance_pattern_cursor`](super::advance_pattern_cursor) does.
    /// Returns the cursor after the call. Other arguments as in
    /// [`render_clips`](Self::render_clips).
    #[allow(
        clippy::too_many_arguments,
        reason = "the engine-facing call carries the block context"
    )]
    pub fn render_pattern(
        &mut self,
        set: &PatternSetSnapshot,
        pattern: u8,
        loop_range: Option<PatternLoop>,
        cursor: i64,
        frames: usize,
        discontinuity: bool,
        rolling: bool,
        tempo: &TempoMap,
        out: &mut AudioViewMut<'_>,
        midi_out: &mut EventBuffer,
    ) -> i64 {
        self.render_pattern_with_inserts(
            set,
            pattern,
            loop_range,
            cursor,
            frames,
            discontinuity,
            rolling,
            tempo,
            out,
            midi_out,
            &mut [],
            &mut NoInserts,
            &TransportInfo::default(),
        )
    }

    /// [`render_pattern`](Self::render_pattern) with hosted lane instruments and the insert
    /// effects of the pattern mixer channels, as
    /// [`render_clips_with_inserts`](Self::render_clips_with_inserts) has them.
    #[allow(
        clippy::too_many_arguments,
        reason = "the engine-facing call carries the block context"
    )]
    pub fn render_pattern_with_inserts(
        &mut self,
        set: &PatternSetSnapshot,
        pattern: u8,
        loop_range: Option<PatternLoop>,
        cursor: i64,
        frames: usize,
        discontinuity: bool,
        rolling: bool,
        tempo: &TempoMap,
        out: &mut AudioViewMut<'_>,
        midi_out: &mut EventBuffer,
        hosts: &mut [LaneHost],
        inserts: &mut dyn ChannelInserts,
        transport: &TransportInfo,
    ) -> i64 {
        let frames = frames.min(out.frames());
        let mut done = 0usize;
        let mut pos = cursor;
        while done < frames {
            let n = (frames - done).min(self.max_block);
            inserts.chunk_at(None, false);
            pos = self.render_chunk(
                Mode::Pattern {
                    pattern,
                    loop_range,
                },
                set,
                pos,
                n,
                discontinuity && done == 0,
                rolling,
                tempo,
                out,
                done,
                midi_out,
                hosts,
                inserts,
                transport,
            );
            done += n;
        }
        pos
    }

    /// Builds this chunk's instances and pieces; returns the Pattern-mode cursor after the chunk.
    #[allow(clippy::too_many_arguments, reason = "chunk context")]
    fn prepare(
        &mut self,
        mode: Mode<'_>,
        set: &PatternSetSnapshot,
        t0: i64,
        n: usize,
        discontinuity: bool,
        rolling: bool,
        tempo: &TempoMap,
    ) -> i64 {
        let n_i = i64::try_from(n).unwrap_or(i64::MAX);
        self.instances.clear();
        self.pieces.clear();
        self.wraps.clear();
        match mode {
            Mode::Song(clips) => {
                self.bridge.invalidate();
                self.cursor = None;
                self.pieces.push(Piece {
                    t0,
                    t1: t0 + n_i,
                    frame: 0,
                });
                if !rolling {
                    return t0 + n_i;
                }
                let t1 = t0 + n_i;
                let constant = !tempo.has_tempo_changes();
                for clip in clips {
                    let Some(pat) = set.pattern(usize::from(clip.pattern)) else {
                        continue;
                    };
                    if clip.muted
                        || !(clip.start_beats.is_finite()
                            && clip.length_beats.is_finite()
                            && clip.length_beats > 0.0)
                    {
                        continue;
                    }
                    let rs = tempo.beats_to_samples(clip.start_beats);
                    let re = tempo.beats_to_samples(clip.start_beats + clip.length_beats);
                    if !(re > t0 && rs < t1) || re <= rs {
                        continue;
                    }
                    if self.instances.len() == self.instances.capacity() {
                        self.stats.instances_dropped += 1;
                        continue;
                    }
                    let offset = if clip.source_offset_beats.is_finite() {
                        clip.source_offset_beats.max(0.0)
                    } else {
                        0.0
                    };
                    let beats = pat.pattern_beats();
                    let kind = if constant {
                        ClockKind::Periodic {
                            origin: rs - tempo.beats_to_samples(offset),
                            loop_len: tempo.beats_to_samples(beats).max(1),
                        }
                    } else {
                        ClockKind::Mapped {
                            base: clip.start_beats - offset,
                        }
                    };
                    let chase_at = if rs >= t0 {
                        Some(rs)
                    } else if discontinuity || self.edit_chase {
                        Some(t0)
                    } else {
                        None
                    };
                    self.instances.push(Instance {
                        owner: clip.clip_id,
                        pattern: clip.pattern,
                        clock: InstanceClock {
                            kind,
                            pattern_beats: beats,
                        },
                        region: (rs, re),
                        chase_at,
                        gain: if clip.gain.is_finite() {
                            clip.gain.max(0.0)
                        } else {
                            0.0
                        },
                    });
                }
                t0 + n_i
            }
            Mode::Pattern {
                pattern,
                loop_range,
            } => {
                let Some(pat) = set.pattern(usize::from(pattern)) else {
                    self.pieces.push(Piece {
                        t0,
                        t1: t0 + n_i,
                        frame: 0,
                    });
                    self.cursor = None;
                    return t0 + n_i;
                };
                let beats = pat.pattern_beats();
                let loops = LoopSamples::resolve(tempo, beats, loop_range);
                if !rolling {
                    let start = t0.rem_euclid(loops.pattern);
                    self.pieces.push(Piece {
                        t0: start,
                        t1: start + n_i,
                        frame: 0,
                    });
                    self.cursor = None;
                    self.bridge.invalidate();
                    return start;
                }
                let start = t0.rem_euclid(loops.pattern);
                let continuing = !discontinuity
                    && self
                        .cursor
                        .is_some_and(|c| c.pattern == pattern && c.next == start);
                if !continuing {
                    self.bridge.invalidate();
                } else if self.cursor.is_some_and(|c| c.ended_at_wrap) {
                    self.wraps.push(0);
                }
                let pieces = &mut self.pieces;
                let wraps = &mut self.wraps;
                let mut last_t1 = start;
                let next = loops.split(start, n_i, |a, b, frame, after_wrap| {
                    #[allow(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "frame offsets inside the chunk"
                    )]
                    let frame = frame as usize;
                    if pieces.len() < pieces.capacity() {
                        pieces.push(Piece {
                            t0: a,
                            t1: b,
                            frame,
                        });
                    }
                    if after_wrap && wraps.len() < wraps.capacity() {
                        wraps.push(frame);
                    }
                    last_t1 = b;
                });
                self.cursor = Some(CursorState {
                    pattern,
                    next,
                    ended_at_wrap: next != last_t1,
                });
                let first = self.pieces.first().map_or(start, |p| p.t0);
                self.instances.push(Instance {
                    owner: pattern_mode_owner(pattern),
                    pattern,
                    clock: InstanceClock {
                        kind: ClockKind::Periodic {
                            origin: 0,
                            loop_len: loops.pattern,
                        },
                        pattern_beats: beats,
                    },
                    region: (i64::MIN, i64::MAX),
                    chase_at: (discontinuity || self.edit_chase).then_some(first),
                    gain: 1.0,
                });
                next
            }
        }
    }

    /// An edit of the pattern set while playing, at frame 0: held plug-in notes and lane voices
    /// whose note is gone or moved end, a changed length moves their end (the chase of the
    /// chunk starts the new notes under the playhead).
    fn apply_edit(&mut self, set: &PatternSetSnapshot) {
        let r0 = self.render_clock;
        let song = self.song;
        self.midi.edit_held(0, &mut self.stats, |e| {
            if e.owner == PREVIEW_OWNER {
                return HeldEdit::Keep;
            }
            let Some(lane) = lane_of(set, e.pattern, e.lane) else {
                return HeldEdit::Keep;
            };
            if e.beat.is_nan() {
                // A legato chain: the entry sounds another key; the target has to be there.
                return if lane.note(e.note_id).is_some() {
                    HeldEdit::Keep
                } else {
                    HeldEdit::Release
                };
            }
            let repeat = u8::try_from(e.sub_id % 100).unwrap_or(0);
            let Some(ev) = find_event(lane.events_for(song), e.beat, e.note_id, repeat) else {
                return HeldEdit::Release;
            };
            if ev.midi != e.key {
                return HeldEdit::Release;
            }
            if e.per_beat <= 0.0 || e.open || ev.legato_out {
                return HeldEdit::Keep;
            }
            let due = own_end(e, ev.length);
            if due <= r0 {
                HeldEdit::Release
            } else if due == e.due {
                HeldEdit::Keep
            } else {
                HeldEdit::Due(due)
            }
        });
        let sr = self.consts.sr;
        for b in self.banks.iter_mut() {
            let Some(key) = b.key else {
                continue;
            };
            let Some(lane) = lane_of(set, key.pattern, key.lane) else {
                continue;
            };
            b.edit_notes(lane, sr, |v| {
                if v.owner == Some(PREVIEW_OWNER) {
                    // A preview holds its gate until its note-off.
                    return Some((v.length, true));
                }
                find_event(lane.events_for(song), v.beat, v.note_id, v.repeat)
                    .filter(|ev| v.layer || i32::from(ev.midi) == v.note_midi)
                    .map(|ev| (ev.length, ev.legato_out))
            });
        }
    }

    /// A held note that only a legato connection would end gets the end of its own length when
    /// that connection can no longer do it: the lane is muted, the connection or the note is
    /// gone. Every other held note has an end of its own.
    fn close_open_notes(&mut self, set: &PatternSetSnapshot) {
        let r0 = self.render_clock;
        let song = self.song;
        self.midi.edit_held(0, &mut self.stats, |e| {
            if !e.open {
                return HeldEdit::Keep;
            }
            let Some(lane) = lane_of(set, e.pattern, e.lane) else {
                return HeldEdit::Release;
            };
            let beat = if e.beat.is_nan() {
                // A legato chain: the note it has reached.
                let beats = set
                    .pattern(usize::from(e.pattern))
                    .map_or(f64::NAN, PatternSnapshot::pattern_beats);
                lane.note(e.note_id)
                    .map_or(f64::NAN, |info| info.beat.rem_euclid(beats))
            } else {
                e.beat
            };
            let repeat = u8::try_from(e.sub_id % 100).unwrap_or(0);
            let Some(ev) = find_event(lane.events_for(song), beat, e.note_id, repeat) else {
                return HeldEdit::Release;
            };
            if ev.legato_out && !lane.is_muted() {
                return HeldEdit::Keep;
            }
            let due = own_end(e, ev.length);
            if due <= r0 {
                HeldEdit::Release
            } else {
                HeldEdit::Due(due)
            }
        });
    }

    /// Discontinuity, stop and retirement at frame 0; bank validation; clip-end re-arm.
    fn housekeeping(
        &mut self,
        set: &PatternSetSnapshot,
        t0: i64,
        discontinuity: bool,
        rolling: bool,
    ) {
        let sr = self.consts.sr;
        let stats = &mut self.stats;
        if self.flush_pending {
            self.midi.release_where(0, stats, |_| true);
            self.midi.forget_zones();
            self.flush_pending = false;
        }
        // Lane identity checks: removed, muted or changed lanes cut their voices (legacy mute is
        // a hard cut every block).
        for b in self.banks.iter_mut() {
            let Some(key) = b.key else {
                continue;
            };
            let lane = set.pattern(usize::from(key.pattern)).and_then(|p| {
                p.lanes()
                    .get(usize::try_from(key.lane).unwrap_or(usize::MAX))
            });
            let valid = lane.is_some_and(|l| {
                !l.is_muted() && l.kind_code() == key.kind && l.sample_key() == key.sample
            });
            if !valid {
                b.kill_all();
                b.key = None;
            }
        }
        // Held notes of lanes that are no longer the same plug-in lane end now.
        self.midi.release_where(0, stats, |e| {
            let lane = set
                .pattern(usize::from(e.pattern))
                .and_then(|p| p.lanes().get(usize::try_from(e.lane).unwrap_or(usize::MAX)));
            !matches!(lane.map(|l| &l.source), Some(LaneSource::Plugin { generator }) if *generator == e.port)
        });

        self.close_open_notes(set);
        let stats = &mut self.stats;

        if discontinuity || !rolling {
            for b in self.banks.iter_mut() {
                let Some(key) = b.key else {
                    continue;
                };
                let lane = set.pattern(usize::from(key.pattern)).and_then(|p| {
                    p.lanes()
                        .get(usize::try_from(key.lane).unwrap_or(usize::MAX))
                });
                // A sample voice without an envelope has no release to ring out with: it would
                // play on to the end of the sample, or forever when the sample loops. On a
                // stop it fades out like a choke instead (legacy cut such voices on stop).
                let no_release = lane.is_some_and(
                    |l| matches!(&l.source, LaneSource::Sample(s) if !s.params.envelope_enabled),
                );
                for v in b
                    .voices
                    .iter_mut()
                    .filter(|v| v.active && v.owner != Some(PREVIEW_OWNER))
                {
                    if discontinuity {
                        v.choke_now(self.consts.choke);
                    } else if v.start_delay > 0 {
                        // A layer that has not started yet stays silent after a stop.
                        v.active = false;
                    } else if no_release {
                        v.choke_now(self.consts.choke);
                    } else if !v.releasing
                        && let Some(lane) = lane
                    {
                        begin_release(v, lane, sr);
                    }
                    v.owner = None;
                }
            }
            self.midi
                .release_where(0, stats, |e| e.owner != PREVIEW_OWNER);
            self.midi.stop_slides(|_| true);
            self.midi.forget_zones();
        } else {
            for &owner in &self.prev_owners {
                if self.instances.iter().any(|i| i.owner == owner) {
                    continue;
                }
                for b in self.banks.iter_mut() {
                    let Some(key) = b.key else {
                        continue;
                    };
                    let lane = set.pattern(usize::from(key.pattern)).and_then(|p| {
                        p.lanes()
                            .get(usize::try_from(key.lane).unwrap_or(usize::MAX))
                    });
                    for v in b
                        .voices
                        .iter_mut()
                        .filter(|v| v.active && v.owner == Some(owner))
                    {
                        if !v.releasing
                            && let Some(lane) = lane
                        {
                            begin_release(v, lane, sr);
                        }
                        v.owner = None;
                    }
                }
                self.midi.release_where(0, stats, |e| e.owner == owner);
                self.midi.stop_slides(|s| s.owner == owner);
            }
        }
        self.prev_owners.clear();
        for inst in &self.instances {
            if self.prev_owners.len() < self.prev_owners.capacity() {
                self.prev_owners.push(inst.owner);
            }
        }
        // Clip ends follow clip edits: re-arm from the region end.
        for inst in &self.instances {
            if inst.region.1 == i64::MAX {
                continue;
            }
            let remaining = (inst.region.1 - t0).max(0);
            for b in self.banks.iter_mut() {
                if b.key.is_none_or(|k| k.pattern != inst.pattern) {
                    continue;
                }
                for v in b
                    .voices
                    .iter_mut()
                    .filter(|v| v.active && !v.releasing && v.owner == Some(inst.owner))
                {
                    v.clip_end_in = remaining;
                }
            }
        }
        self.clocks.clear();
        for inst in &self.instances {
            self.clocks.push((inst.owner, inst.clock));
        }
    }

    #[allow(clippy::too_many_arguments, reason = "chunk context")]
    fn render_chunk(
        &mut self,
        mode: Mode<'_>,
        set: &PatternSetSnapshot,
        t0: i64,
        n: usize,
        discontinuity: bool,
        rolling: bool,
        tempo: &TempoMap,
        out: &mut AudioViewMut<'_>,
        out_offset: usize,
        midi_out: &mut EventBuffer,
        hosts: &mut [LaneHost],
        inserts: &mut dyn ChannelInserts,
        transport: &TransportInfo,
    ) -> i64 {
        // The first rolling chunk after a drag of the playhead chases, as a locate does.
        let after_scrub = rolling && !self.scrubbing && self.chase_after_scrub;
        if after_scrub {
            self.chase_after_scrub = false;
        }
        let discontinuity = discontinuity || after_scrub;
        inserts.chunk_frames(out_offset, n);
        self.edit_chase = core::mem::take(&mut self.set_changed) && !discontinuity && rolling;
        self.song = matches!(mode, Mode::Song(_));
        let next = self.prepare(mode, set, t0, n, discontinuity, rolling, tempo);
        if rolling && matches!(mode, Mode::Pattern { .. }) {
            for piece in &self.pieces {
                inserts.stretch_at(piece.frame, piece.t0);
            }
        }
        let t_first = self.pieces.first().map_or(t0, |p| p.t0);
        let region_t0 = match mode {
            Mode::Song(_) => t0,
            Mode::Pattern { .. } => t_first,
        };
        self.housekeeping(set, region_t0, discontinuity, rolling);
        if self.edit_chase {
            self.apply_edit(set);
        }
        if self.preview_count > 0 {
            self.play_previews(set, n);
        }

        // Patterns with something to do.
        let mut todo = 0u64;
        for inst in &self.instances {
            todo |= 1u64 << inst.pattern.min(63);
        }
        for b in self.banks.iter() {
            if let Some(k) = b.key {
                todo |= 1u64 << k.pattern.min(63);
            }
        }
        for (p, m) in self.mixers.iter().enumerate() {
            if m.live || inserts.any_ringing(p) {
                todo |= 1u64 << p;
            }
        }
        // Patterns whose plug-in lanes hold a preview note.
        todo |= self.midi.patterns_held_by(PREVIEW_OWNER);
        let current = match mode {
            Mode::Pattern { pattern, .. } if pattern < 64 => Some(pattern),
            _ => None,
        };
        if let Some(p) = current
            && self.bridge.ramp_pending()
        {
            todo |= 1u64 << p;
        }
        for p in 0..PATTERN_COUNT {
            if (inserts.receives(p) | inserts.listening(p)) != 0 {
                todo |= 1u64 << p;
            }
        }

        // Patterns whose hosted instruments still sound (a tail after the last clip) or were
        // woken by their editor.
        for host in hosts.iter_mut() {
            host.poll_wake();
        }
        if hosts.iter().any(LaneHost::is_awake) {
            for p in 0..PATTERN_COUNT {
                let Some(pat) = set.pattern(p) else {
                    continue;
                };
                let sounding = pat.lanes().iter().any(|lane| {
                    matches!(lane.source, LaneSource::Plugin { generator }
                        if hosts.iter().any(|h| h.generator() == generator && h.is_awake()))
                });
                if sounding {
                    todo |= 1u64 << p;
                }
            }
        }

        todo &= self.patterns_mask;

        let r0 = self.render_clock;
        let n_i = i64::try_from(n).unwrap_or(i64::MAX);
        let r_end = r0 + n_i;
        // Plug-in lanes first: the chunk's MIDI has to be complete before a hosted instrument
        // renders into its mixer channel.
        for p in 0..PATTERN_COUNT {
            if todo & (1u64 << p) == 0 {
                continue;
            }
            let Some(pat) = set.pattern(p) else {
                continue;
            };
            let p8 = u8::try_from(p).unwrap_or(0);
            for (l, lane) in pat.lanes().iter().enumerate() {
                if let LaneSource::Plugin { generator } = lane.source {
                    let l32 = u32::try_from(l).unwrap_or(u32::MAX);
                    // A member channel must not land on a channel another lane plays the
                    // same plug-in on.
                    let ordinary = if lane.has_mpe {
                        ordinary_channels(set, todo, generator)
                    } else {
                        0
                    };
                    self.midi_lane(p8, l32, lane, (generator, ordinary), tempo, (r0, r_end));
                }
            }
        }
        self.midi.release_due(r_end, r0, &mut self.stats);
        self.midi.emit_slides(r0, r_end, &mut self.stats);
        if hosts.is_empty() {
            self.midi.flush(midi_out, out_offset, &mut self.stats);
        } else {
            self.chunk_midi.clear();
            self.midi.flush(&mut self.chunk_midi, 0, &mut self.stats);
        }

        for p in 0..PATTERN_COUNT {
            if todo & (1u64 << p) == 0 {
                continue;
            }
            let Some(pat) = set.pattern(p) else {
                continue;
            };
            let p8 = u8::try_from(p).unwrap_or(0);
            self.scratch.clear();
            self.collect_group_onsets(p8, pat.lanes(), tempo);
            for (l, lane) in pat.lanes().iter().enumerate() {
                let l32 = u32::try_from(l).unwrap_or(u32::MAX);
                match lane.source {
                    LaneSource::Sample(_) | LaneSource::Synth => {
                        self.audio_lane(p8, l32, lane, tempo, n);
                    }
                    LaneSource::Plugin { generator } => {
                        // An instrument several lanes play (MIDI-out lanes share their source
                        // lane's instrument) renders once, with the last of them.
                        let shared_later = pat.lanes().get(l + 1..).is_some_and(|rest| {
                            rest.iter().any(|other| {
                                matches!(other.source, LaneSource::Plugin { generator: g }
                                    if g == generator)
                            })
                        });
                        if shared_later {
                            continue;
                        }
                        if let Some(host) = hosts.iter_mut().find(|h| h.generator() == generator) {
                            let channel = lane.mixer_channel().min(MIXER_CHANNELS - 1);
                            let (left, right) = self.scratch.pair_mut(channel, n);
                            // The clip gain of the pattern's last clip in this chunk; a tail
                            // ringing after its clips keeps the gain it had.
                            if let Some(inst) =
                                self.instances.iter().rev().find(|i| i.pattern == p8)
                            {
                                host.set_clip_gain(inst.gain);
                            }
                            if host.render(self.chunk_midi.as_slice(), n, left, right, transport) {
                                self.scratch.touched[channel] = true;
                            }
                        }
                    }
                    LaneSource::Silent => {}
                }
            }
            mix_pattern_with(
                pat.mixer(),
                &mut self.mixers[p],
                &mut self.scratch,
                n,
                self.consts.sr,
                &mut self.stats,
                &mut InsertCall {
                    inserts: &mut *inserts,
                    pattern: p,
                    transport,
                },
            );
            // The channel meters read every channel behind its whole stage (inserts, EQ, fader,
            // pan; 1.x); the patterns share them.
            for (c, (held, energy)) in self
                .mixer_peaks
                .iter_mut()
                .zip(self.mixer_energy.iter_mut())
                .enumerate()
            {
                let (peak, block) = self.scratch.peak_energy(c, n);
                // Patterns rendered together add their energy (RMS / VU meters).
                energy[0] += block[0];
                energy[1] += block[1];
                held[0] = held[0].max(peak[0]);
                held[1] = held[1].max(peak[1]);
            }
            let (ml, mr) = self.scratch.pair_mut(0, n);
            if current == Some(p8) && self.config.loop_bridge {
                self.bridge
                    .apply(ml, mr, &self.wraps, bridge_samples(self.consts.sr));
            }
            for ch in 0..out.num_channels() {
                let src: &[f32] = if ch == 0 { ml } else { mr };
                let dst = out.channel_mut(ch);
                if let Some(dst) = dst.get_mut(out_offset..out_offset + n) {
                    for (y, x) in dst.iter_mut().zip(src) {
                        *y += *x;
                    }
                }
            }
        }

        // MIDI of lanes without a running host leaves the player as before.
        if !hosts.is_empty() {
            let offset = u32::try_from(out_offset).unwrap_or(u32::MAX);
            let was_empty = midi_out.is_empty();
            let mut pushed = false;
            for event in self.chunk_midi.as_slice() {
                if hosts
                    .iter()
                    .any(|h| h.generator() == event.port && h.is_running())
                {
                    continue;
                }
                let mut event = *event;
                event.frame = event.frame.saturating_add(offset);
                if midi_out.push(event).is_err() {
                    self.stats.midi_dropped += 1;
                }
                pushed = true;
            }
            if pushed && !was_empty {
                midi_out.sort_by_frame();
            }
        }
        for b in self.banks.iter_mut() {
            if b.key.is_some() && b.is_idle() {
                b.key = None;
            }
        }
        self.render_clock = r_end;
        next
    }

    /// Collects the events of `lane` of pattern `p` inside piece `pi` into `self.events`.
    #[allow(
        clippy::too_many_lines,
        clippy::cast_possible_truncation,
        reason = "one merged walk over every instance's occurrence stream"
    )]
    fn collect(
        &mut self,
        p: u8,
        lane: &LaneSnapshot,
        tempo: &TempoMap,
        pi: usize,
        mono_choke: bool,
    ) {
        self.events.clear();
        if self.scrubbing {
            // No note starts while the playhead is dragged.
            return;
        }
        let Some(&piece) = self.pieces.get(pi) else {
            return;
        };
        let evs = lane.events_for(self.song);
        if evs.is_empty() {
            return;
        }
        let ext = if mono_choke { self.consts.choke } else { 0 };
        let mut seq = 0u32;
        let mut dropped = 0u64;
        for (ii, inst) in self.instances.iter().enumerate() {
            if inst.pattern != p {
                continue;
            }
            let lo = piece.t0.max(inst.region.0);
            let hi = piece.t1.min(inst.region.1);
            if lo >= hi {
                continue;
            }
            let clock = &inst.clock;
            let inst16 = u16::try_from(ii).unwrap_or(u16::MAX);
            if pi == 0
                && let Some(c) = inst.chase_at
                && c >= lo
                && c < hi
            {
                for (idx, e) in evs.iter().enumerate() {
                    let (k, on) = clock.latest_before(tempo, e.beat, c);
                    if on >= c {
                        continue;
                    }
                    // A slide is chased while its source note still sounds (the voice or the
                    // pitch wheel must sit at the slide target); a note while it lasts.
                    let end = if e.slide {
                        slide_source_end(evs, e.slide_source, clock, tempo, on)
                    } else {
                        clock.time(tempo, k, e.beat + e.length)
                    };
                    if c >= end {
                        continue;
                    }
                    if self.events.len() == self.events.capacity() {
                        dropped += 1;
                        continue;
                    }
                    self.events.push(LaneEvent {
                        frame: piece.frame_of(c),
                        class: CLASS_CHASE,
                        inst: inst16,
                        aux: on,
                        seq,
                        idx: u32::try_from(idx).unwrap_or(u32::MAX),
                        k,
                        time: c,
                        onset: on,
                    });
                    seq = seq.wrapping_add(1);
                }
            }
            let k_lo = clock.iteration_hint(tempo, lo) - 1;
            let k_hi = clock.iteration_hint(tempo, hi - 1 + ext) + 1;
            for k in k_lo..=k_hi {
                let first = evs.partition_point(|e| clock.time(tempo, k, e.beat) < lo);
                for (idx, e) in evs.iter().enumerate().skip(first) {
                    let t = clock.time(tempo, k, e.beat);
                    if t >= hi + ext {
                        break;
                    }
                    let idx32 = u32::try_from(idx).unwrap_or(u32::MAX);
                    if t < hi {
                        if self.events.len() == self.events.capacity() {
                            dropped += 1;
                        } else {
                            self.events.push(LaneEvent {
                                frame: piece.frame_of(t),
                                class: CLASS_ONSET,
                                inst: inst16,
                                aux: 0,
                                seq,
                                idx: idx32,
                                k,
                                time: t,
                                onset: t,
                            });
                            seq = seq.wrapping_add(1);
                        }
                    }
                    if ext > 0 && !e.slide && e.legato_in.is_none() && t < inst.region.1 {
                        let tc = t - ext;
                        if tc >= lo && tc < hi {
                            if self.events.len() == self.events.capacity() {
                                dropped += 1;
                            } else {
                                self.events.push(LaneEvent {
                                    frame: piece.frame_of(tc),
                                    class: CLASS_CHOKE,
                                    inst: inst16,
                                    aux: 0,
                                    seq,
                                    idx: idx32,
                                    k,
                                    time: tc,
                                    onset: t,
                                });
                                seq = seq.wrapping_add(1);
                            }
                        }
                    }
                }
            }
        }
        self.stats.events_dropped += dropped;
        self.events
            .sort_unstable_by_key(|e| (e.frame, e.class, e.inst, e.aux, e.seq));
    }

    /// Finds the note starts of every lane of pattern `p` that is in a choke group, in all
    /// pieces of the chunk, once for the pattern (`self.group_onsets`): each lane of a group
    /// then takes the starts of the others from there
    /// ([`add_group_events`](Self::add_group_events)) instead of walking their notes itself.
    fn collect_group_onsets(&mut self, p: u8, lanes: &[LaneSnapshot], tempo: &TempoMap) {
        self.group_onsets.clear();
        if !lanes.iter().any(|lane| lane.choke_group() != 0) {
            return;
        }
        let mut dropped = 0u64;
        for (pi, piece) in self.pieces.iter().enumerate() {
            for (ii, inst) in self.instances.iter().enumerate() {
                if inst.pattern != p {
                    continue;
                }
                let lo = piece.t0.max(inst.region.0);
                let hi = piece.t1.min(inst.region.1);
                if lo >= hi {
                    continue;
                }
                let clock = &inst.clock;
                let inst16 = u16::try_from(ii).unwrap_or(u16::MAX);
                let k_lo = clock.iteration_hint(tempo, lo) - 1;
                let k_hi = clock.iteration_hint(tempo, hi - 1) + 1;
                for (index, lane) in lanes.iter().enumerate() {
                    let group = lane.choke_group();
                    if group == 0 || lane.is_muted() {
                        continue;
                    }
                    let evs = lane.events_for(self.song);
                    for k in k_lo..=k_hi {
                        let first = evs.partition_point(|e| clock.time(tempo, k, e.beat) < lo);
                        for e in evs.iter().skip(first) {
                            let t = clock.time(tempo, k, e.beat);
                            if t >= hi {
                                break;
                            }
                            if e.slide {
                                // A slide bends a sounding note; nothing starts.
                                continue;
                            }
                            if self.group_onsets.len() == self.group_onsets.capacity() {
                                dropped += 1;
                                continue;
                            }
                            self.group_onsets.push(GroupOnset {
                                piece: pi,
                                lane: index,
                                group,
                                frame: piece.frame_of(t),
                                inst: inst16,
                                k,
                                time: t,
                            });
                        }
                    }
                }
            }
        }
        self.stats.events_dropped += dropped;
    }

    /// Adds the note starts of the other lanes of choke group `group` inside piece `pi` to
    /// `self.events` (lane `l` is the one being rendered).
    fn add_group_events(&mut self, l: u32, group: u8, pi: usize) {
        if self.scrubbing {
            return;
        }
        let own = usize::try_from(l).unwrap_or(usize::MAX);
        let mut seq = u32::try_from(self.events.len()).unwrap_or(u32::MAX);
        let before = self.events.len();
        let mut dropped = 0u64;
        for on in &self.group_onsets {
            if on.piece != pi || on.group != group || on.lane == own {
                continue;
            }
            if self.events.len() == self.events.capacity() {
                dropped += 1;
                continue;
            }
            self.events.push(LaneEvent {
                frame: on.frame,
                class: CLASS_GROUP,
                inst: on.inst,
                aux: 0,
                seq,
                idx: 0,
                k: on.k,
                time: on.time,
                onset: on.time,
            });
            seq = seq.wrapping_add(1);
        }
        self.stats.events_dropped += dropped;
        if self.events.len() > before {
            self.events
                .sort_unstable_by_key(|e| (e.frame, e.class, e.inst, e.aux, e.seq));
        }
    }

    /// Sample/synth lane: walks the events and renders the lane's voices between them.
    #[allow(
        clippy::too_many_lines,
        clippy::cast_precision_loss,
        reason = "event application and lazy rendering in one walk"
    )]
    fn audio_lane(&mut self, p: u8, l: u32, lane: &LaneSnapshot, tempo: &TempoMap, n: usize) {
        if lane.is_muted() {
            return;
        }
        let key = BankKey {
            pattern: p,
            lane: l,
            kind: lane.kind_code(),
            sample: lane.sample_key(),
        };
        let mut bank = self.banks.iter().position(|b| b.key == Some(key));
        let has_instances = self.instances.iter().any(|i| i.pattern == p);
        if bank.is_none() && !has_instances {
            return;
        }
        let mono_choke = match &lane.source {
            LaneSource::Sample(s) => s.params.mono && !s.params.portamento,
            _ => false,
        };
        let (fade_in, fade_out) = LaneCtx::fades(lane, &self.consts);
        let channel = lane.mixer_channel().min(MIXER_CHANNELS - 1);
        let sr = self.consts.sr;
        let mut touched = false;
        for pi in 0..self.pieces.len() {
            let piece = self.pieces[pi];
            if has_instances {
                self.collect(p, lane, tempo, pi, mono_choke);
                if lane.choke_group() != 0 {
                    self.add_group_events(l, lane.choke_group(), pi);
                }
            } else {
                self.events.clear();
            }
            let ctx = LaneCtx {
                consts: &self.consts,
                tempo,
                lane,
                fade_in,
                fade_out,
                clocks: &self.clocks,
                time0: piece.t0,
                frame_offset: piece.frame,
            };
            let (left, right) = self.scratch.pair_mut(channel, n);
            let mut cursor = piece.frame;
            for ev in &self.events {
                if ev.frame > cursor {
                    if let Some(b) = bank {
                        touched |= self.banks[b].render(
                            &ctx,
                            cursor..ev.frame,
                            left,
                            right,
                            &mut self.stats,
                        );
                    }
                    cursor = ev.frame;
                }
                if ev.class == CLASS_GROUP {
                    // Another lane of the choke group plays: what sounds here ends.
                    if let Some(b) = bank {
                        self.banks[b].choke_all(self.consts.choke);
                    }
                    continue;
                }
                let Some(inst) = self.instances.get(usize::from(ev.inst)) else {
                    continue;
                };
                let Some(e) = lane
                    .events_for(self.song)
                    .get(usize::try_from(ev.idx).unwrap_or(usize::MAX))
                else {
                    continue;
                };
                if ev.class == CLASS_CHOKE {
                    if let Some(b) = bank {
                        self.banks[b].pre_onset_choke(self.consts.choke);
                    }
                    continue;
                }
                // After an edit only the notes that do not sound yet are chased; a slide
                // keeps its glide.
                if ev.class == CLASS_CHASE
                    && self.edit_chase
                    && (e.slide
                        || bank
                            .is_some_and(|b| self.banks[b].holds(inst.owner, e.note_id, e.repeat)))
                {
                    continue;
                }
                let elapsed = ev.time - ev.onset;
                if e.slide {
                    if let (Some(src), Some(b)) = (e.slide_source, bank) {
                        let total =
                            inst.clock.time(tempo, ev.k, e.beat + e.length.max(0.01)) - ev.onset;
                        self.banks[b].slide(
                            lane,
                            inst.owner,
                            src,
                            i32::from(e.midi),
                            total,
                            elapsed,
                        );
                    }
                    continue;
                }
                let end = inst.clock.time(tempo, ev.k, e.beat + e.length);
                let note = lane.note_at(e.note);
                let note_seconds = (end - ev.onset).max(1) as f64 / sr;
                let start = NoteStart {
                    owner: inst.owner,
                    note_id: e.note_id,
                    repeat: e.repeat,
                    midi: i32::from(e.midi),
                    velocity: e.velocity,
                    pan: e.pan,
                    elapsed,
                    release_in: if e.legato_out {
                        -1
                    } else {
                        (end - ev.time).max(1)
                    },
                    clip_end_in: if inst.region.1 == i64::MAX {
                        -1
                    } else {
                        (inst.region.1 - ev.time).max(0)
                    },
                    vibrato: note.and_then(|x| x.vibrato),
                    note_seconds,
                    seconds_per_beat: note_seconds / e.length.max(1.0e-9),
                    has_curve: note.is_some_and(|x| x.curve.is_some()),
                    gain: inst.gain,
                    beat: e.beat,
                    length: e.length,
                    start_delay: 0,
                };
                if let (Some(from), Some(b)) = (e.legato_in, bank)
                    && self.banks[b].transfer(lane, &self.consts, from, &start)
                {
                    continue;
                }
                if bank.is_none() {
                    bank = self.banks.iter().position(|b| b.key.is_none());
                    match bank {
                        Some(b) => self.banks[b].key = Some(key),
                        None => {
                            self.stats.voices_dropped += 1;
                            continue;
                        }
                    }
                }
                if let Some(b) = bank {
                    self.banks[b].trigger(lane, &self.consts, &start, &mut self.stats);
                }
            }
            let end = piece.end_frame().min(n);
            if end > cursor
                && let Some(b) = bank
            {
                touched |= self.banks[b].render(&ctx, cursor..end, left, right, &mut self.stats);
            }
        }
        if touched {
            self.scratch.touched[channel] = true;
        }
    }

    /// Plug-in lane: note-ons and note-offs through the ledger, native slides as pitch bend,
    /// expressive notes on member channels with their expression (`port` is the plug-in and
    /// the ordinary channels played on it; `span` the chunk on the render clock).
    #[allow(
        clippy::too_many_lines,
        clippy::cast_precision_loss,
        reason = "event application in one walk; sample counts far below 2^52"
    )]
    fn midi_lane(
        &mut self,
        p: u8,
        l: u32,
        lane: &LaneSnapshot,
        port: (u16, u32),
        tempo: &TempoMap,
        span: (i64, i64),
    ) {
        let (generator, ordinary) = port;
        let r0 = span.0;
        if lane.is_muted() || !self.instances.iter().any(|i| i.pattern == p) {
            return;
        }
        let channel = lane.midi_channel;
        for pi in 0..self.pieces.len() {
            self.collect(p, lane, tempo, pi, false);
            for i in 0..self.events.len() {
                let ev = self.events[i];
                let Some(inst) = self.instances.get(usize::from(ev.inst)).copied() else {
                    continue;
                };
                let Some(e) = lane
                    .events_for(self.song)
                    .get(usize::try_from(ev.idx).unwrap_or(usize::MAX))
                else {
                    continue;
                };
                let frame = i64::try_from(ev.frame).unwrap_or(0);
                let r = r0 + frame;
                if lane.has_mpe {
                    // The streams of the notes this event may end or re-key, up to here.
                    self.midi
                        .emit_expression(p, l, lane, (r0, r), self.consts.sr, &mut self.stats);
                }
                self.midi.release_due_lane(p, l, r, r0, &mut self.stats);
                let elapsed = ev.time - ev.onset;
                // After an edit a held note is not restarted (the ledger skips a held sub-note)
                // and a slide keeps its bend.
                if e.slide && ev.class == CLASS_CHASE && self.edit_chase {
                    continue;
                }
                if e.slide {
                    if e.slide_source.is_some() {
                        let total = (inst.clock.time(tempo, ev.k, e.beat + e.length.max(0.01))
                            - ev.onset)
                            .max(1);
                        self.midi.start_slide(
                            SlideBend {
                                active: true,
                                owner: inst.owner,
                                pattern: p,
                                lane: l,
                                channel,
                                port: generator,
                                start: r - elapsed,
                                length: total,
                                delta: f32::from(e.midi) - f32::from(e.slide_source_midi)
                                    + lane.key_shift(i32::from(e.midi))
                                    - lane.key_shift(i32::from(e.slide_source_midi)),
                                rpn_at: r,
                            },
                            &mut self.stats,
                        );
                    }
                    continue;
                }
                let end = inst.clock.time(tempo, ev.k, e.beat + e.length);
                let note_due = if e.legato_out {
                    NO_DUE
                } else {
                    r + (end - ev.time).max(1)
                };
                let clip_due = if inst.region.1 == i64::MAX {
                    NO_DUE
                } else {
                    r + (inst.region.1 - ev.time).max(0)
                };
                let due = note_due.min(clip_due);
                let per_beat = if e.length > 0.0 {
                    (end - ev.onset) as f64 / e.length
                } else {
                    0.0
                };
                let sub = u64::from(e.note_id) * 100 + u64::from(e.repeat);
                // Expression of a note the pattern gave a member channel.
                let info = lane.note_at(e.note).filter(|info| info.mpe_channel > 0);
                let length = (end - ev.onset).max(1);
                let init = info.map(|info| {
                    let after =
                        |beats: f64| inst.clock.time(tempo, ev.k, e.beat + beats) - ev.onset;
                    let mut glides = [(0, 0); MAX_GLIDES];
                    for (slot, g) in glides.iter_mut().zip(info.glides.iter()) {
                        let start = r - elapsed;
                        *slot = (
                            start + after(g.start - info.beat),
                            start + after(g.end - info.beat),
                        );
                    }
                    ExprInit {
                        start: r - elapsed,
                        from: r + 1,
                        length,
                        vibrato_end: after(info.vibrato_end),
                        seconds_per_beat: length as f64 / self.consts.sr / e.length.max(1.0e-9),
                        offset: 0.0,
                        glides,
                    }
                });
                if let Some(from) = e.legato_in
                    && self.midi.legato_rekey(
                        inst.owner,
                        p,
                        l,
                        from,
                        LegatoTarget {
                            note_id: e.note_id,
                            sub_id: sub,
                            due,
                            open: e.legato_out,
                            start: r - elapsed,
                            per_beat,
                        },
                        e.feeds_slide,
                        init.map(|init| (init, e.midi)),
                        lane,
                    )
                {
                    continue;
                }
                let entry = LedgerEntry {
                    active: true,
                    owner: inst.owner,
                    pattern: p,
                    lane: l,
                    note_id: e.note_id,
                    sub_id: sub,
                    channel,
                    key: e.midi,
                    port: generator,
                    member: 0,
                    due,
                    bend_reset: e.feeds_slide,
                    beat: e.beat,
                    start: r - elapsed,
                    per_beat,
                    clip_due,
                    open: e.legato_out,
                };
                let velocity = note_velocity(lane.velocity, e.velocity);
                // No free member channel: the note sounds on the lane's channel without its
                // expression rather than bending another voice.
                let member = info.map_or(0, |info| {
                    self.midi
                        .claim(generator, (inst.owner, p, l), info.mpe_channel, ordinary, r)
                });
                match (info, init) {
                    (Some(info), Some(init)) if member > 0 => {
                        let seed = info.curve.as_ref().map(|curve| {
                            let t = (elapsed as f64 / length as f64).clamp(0.0, 1.0);
                            // A point may drive another target than the note's own.
                            (curve.target_at(t).unwrap_or(info.target), curve.value_at(t))
                        });
                        self.midi.note_on_member(
                            LedgerEntry {
                                channel: member - 1,
                                member: info.mpe_channel,
                                ..entry
                            },
                            velocity,
                            frame,
                            (init, seed),
                            &mut self.stats,
                        );
                    }
                    _ => self.midi.note_on(entry, velocity, frame, &mut self.stats),
                }
            }
        }
        if lane.has_mpe {
            self.midi
                .emit_expression(p, l, lane, span, self.consts.sr, &mut self.stats);
        }
    }
}

/// Lane `lane` of pattern `pattern` in `set`.
fn lane_of(set: &PatternSetSnapshot, pattern: u8, lane: u32) -> Option<&LaneSnapshot> {
    set.pattern(usize::from(pattern))?
        .lanes()
        .get(usize::try_from(lane).ok()?)
}

/// Render-clock time at which held note `e` ends by a length of `length` beats, or its clip ends.
#[allow(
    clippy::cast_possible_truncation,
    reason = "note lengths in samples stay far below 2^63"
)]
fn own_end(e: &LedgerEntry, length: f64) -> i64 {
    let length = ((length * e.per_beat).round() as i64).max(1);
    e.start.saturating_add(length).min(e.clip_due)
}

/// The occurrence of sub-note (`note_id`, `repeat`) with onset `beat` in `events` (sorted by
/// onset); slides are not notes.
fn find_event(events: &[NoteEvent], beat: f64, note_id: u32, repeat: u8) -> Option<&NoteEvent> {
    let first = events.partition_point(|e| e.beat < beat);
    events
        .get(first..)?
        .iter()
        .take_while(|e| e.beat.to_bits() == beat.to_bits())
        .find(|e| !e.slide && e.note_id == note_id && e.repeat == repeat)
}

/// Bit per 1-based MIDI channel that an unmuted plug-in lane of the patterns in `todo` plays
/// plug-in `generator` on.
fn ordinary_channels(set: &PatternSetSnapshot, todo: u64, generator: u16) -> u32 {
    let mut used = 0u32;
    for p in 0..PATTERN_COUNT {
        if todo & (1u64 << p) == 0 {
            continue;
        }
        let Some(pattern) = set.pattern(p) else {
            continue;
        };
        for lane in pattern.lanes() {
            if !lane.is_muted()
                && matches!(lane.source, LaneSource::Plugin { generator: g } if g == generator)
            {
                used |= 1 << (u32::from(lane.midi_channel.min(15)) + 1);
            }
        }
    }
    used
}
