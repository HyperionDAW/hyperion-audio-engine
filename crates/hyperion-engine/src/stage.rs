//! Clip Stage session player: scene × track slots launched in time with the transport.
//!
//! The grid of the Clip Stage holds one *slot* per scene and track: a loop of audio or of
//! notes. A track ("column") plays one slot at a time. Launches, stops and scene changes are
//! requests; each lands on a beat (the slot's or the grid's quantize, the end of the playing
//! loop, or a beat grid the request names) and switches the column on the exact sample of that
//! beat. What a column plays joins its track in front of the inserts: audio as direct input,
//! notes as live MIDI of an instrument track.
//!
//! * Control thread: describe the grid ([`StageContentDesc`]), build a player
//!   ([`StageRt::new`]) and hand it to the engine
//!   ([`EngineHandle::set_stage`](crate::EngineHandle::set_stage)); a new player takes over what
//!   the old one plays. Requests go through
//!   [`EngineHandle::stage_request`](crate::EngineHandle::stage_request). [`StageView`] shows what
//!   every column plays and collects the launch log.
//! * Audio thread: [`StageRt`] runs once per transport segment. It allocates nothing and
//!   takes no lock.
//!
//! Timing follows the transport's beat position: a slot's phase is the distance between the
//! transport and the beat the slot was launched on. Audio keeps its bars: the slot is read at
//! its recorded tempo per beat, so a tempo change re-pitches it (no time-stretch). When the
//! transport jumps back while it rolls (a loop wrap, a locate), the columns go on in phase:
//! their launch beats and waiting launches move back with it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use hyperion_core::{AudioBuffer, AudioView, Event, EventBody};

use crate::audition::AuditionSource;
use crate::session::TrackId;

/// Tracks that can play slots at the same time.
pub const STAGE_COLUMNS: usize = 128;
/// Notes one column can hold at the same time; further notes are left out.
pub const STAGE_VOICES: usize = 128;
/// Requests taken per block; further ones are dropped.
pub const STAGE_REQUESTS: usize = 256;
/// Launch log entries kept until [`StageView::pop_launch`] collects them.
pub const STAGE_LOG: usize = 1024;

/// Frames a slot fades in over after every switch.
const FADE_IN_FRAMES: u32 = 128;
/// Frames in front of the loop seam over which the audio fades out.
const SEAM_FRAMES: f64 = 64.0;
/// Level decay per segment.
const LEVEL_DECAY: f32 = 0.85;
/// A track gain below this plays no notes.
const MIDI_MUTE: f32 = 0.01;
/// Start value of the follow action generator.
const SEED: u32 = 0x9E37_79B9;
/// "No follow action decided yet."
const NEVER: f64 = -1.0e9;
/// Free telemetry cell.
const NO_TRACK: u64 = u64::MAX;

/// What a slot does when its loop count is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FollowKind {
    /// Keeps looping.
    #[default]
    None,
    /// The column stops.
    Stop,
    /// The slot starts again.
    Again,
    /// The track's slot of the next scene (the first one behind the last).
    Next,
    /// The track's slot of the previous scene (the last one in front of the first).
    Previous,
    /// The track's slot of the first scene.
    First,
    /// The track's slot of the last scene.
    Last,
    /// One of the track's slots, this one included.
    Any,
    /// One of the track's other slots (this one when it is alone).
    Other,
}

/// Follow action of a slot: after `after_loops` loops `a` or `b` happens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FollowAction {
    /// First action.
    pub a: FollowKind,
    /// Second action; [`FollowKind::None`] always takes `a`.
    pub b: FollowKind,
    /// Chance of `a`, `0..=1`.
    pub chance_a: f32,
    /// Loops until the action, `1..=999`.
    pub after_loops: u32,
}

impl Default for FollowAction {
    fn default() -> Self {
        Self {
            a: FollowKind::None,
            b: FollowKind::None,
            chance_a: 1.0,
            after_loops: 1,
        }
    }
}

impl FollowAction {
    fn enabled(&self) -> bool {
        self.a != FollowKind::None || self.b != FollowKind::None
    }
}

/// How a slot answers its pad.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LaunchMode {
    /// Every press launches (again).
    #[default]
    Trigger,
    /// Plays while the pad is held ([`StageRequest::Release`] stops it).
    Gate,
    /// A press on the playing or waiting slot stops it.
    Toggle,
}

/// A note of a MIDI slot, in beats from the loop start.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StageNote {
    /// Start in beats; notes outside `0..loop_beats` are left out.
    pub start: f64,
    /// Length in beats; the loop end cuts it.
    pub length: f64,
    /// Key `0..=127`.
    pub key: u8,
    /// Velocity `0..=1` (the clip's gain applied by the caller).
    pub velocity: f32,
    /// MIDI channel `0..=15`.
    pub channel: u8,
}

/// What a slot plays.
#[derive(Debug, Clone)]
pub enum StageMaterial {
    /// Decoded audio, read at `recorded_bpm` per beat.
    Audio {
        /// The audio (shared; mono plays on both sides).
        source: Arc<AuditionSource>,
        /// Start inside the source, in seconds.
        offset_seconds: f64,
        /// Length of the material in beats; a longer loop is silent behind it.
        material_beats: f64,
        /// Linear gain.
        gain: f32,
    },
    /// Notes for the track's instrument.
    Midi {
        /// The notes, in any order.
        notes: Vec<StageNote>,
    },
}

/// One slot of the grid.
#[derive(Debug, Clone)]
pub struct StageSlotDesc {
    /// Identity, not `0`. A slot that keeps its uid keeps playing across a new player.
    pub uid: u64,
    /// Scene (row).
    pub scene: i32,
    /// Track (column).
    pub track: TrackId,
    /// Loop length in beats (at least a sixteenth).
    pub loop_beats: f64,
    /// Tempo the audio was recorded at.
    pub recorded_bpm: f64,
    /// What follows the slot.
    pub follow: FollowAction,
    /// How the slot answers its pad.
    pub launch_mode: LaunchMode,
    /// Launch quantize in beats; `Some(0.0)` launches at once, `None` uses the grid's.
    pub quantize_beats: Option<f64>,
    /// What it plays.
    pub material: StageMaterial,
}

/// The grid a player is built from.
#[derive(Debug, Clone)]
pub struct StageContentDesc {
    /// The slots.
    pub slots: Vec<StageSlotDesc>,
    /// Launch quantize of the grid in beats (`0`: at once).
    pub quantize_beats: f64,
    /// Level of a track's column, `0..=1`; tracks left out play at `1`.
    pub track_gains: Vec<(TrackId, f32)>,
    /// Time a column takes to follow its level, in seconds (`0.005..=10`).
    pub fade_seconds: f32,
}

impl Default for StageContentDesc {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            quantize_beats: 4.0,
            track_gains: Vec::new(),
            fade_seconds: 0.005,
        }
    }
}

/// The beat a request lands on.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum StageSync {
    /// The slot's quantize, else the grid's.
    #[default]
    Quantize,
    /// The end of the loop the column plays (the grid's quantize when it plays nothing).
    LoopEnd,
    /// The next multiple of this many beats (`0`: at once).
    Beats(f64),
}

/// A request to the player.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StageRequest {
    /// Press on a slot's pad.
    Launch {
        /// The slot.
        uid: u64,
        /// When it lands.
        sync: StageSync,
    },
    /// The pad of a [`LaunchMode::Gate`] slot was let go.
    Release {
        /// The slot.
        uid: u64,
        /// When it lands.
        sync: StageSync,
    },
    /// Stops what the track plays or waits for, on the grid's quantize.
    StopTrack(TrackId),
    /// Launches every slot of a scene on one beat.
    LaunchScene {
        /// The scene.
        scene: i32,
        /// When it lands; [`StageSync::LoopEnd`] is the loop end of the first playing column.
        sync: StageSync,
        /// Tracks without a slot in the scene stop on that beat.
        exclusive: bool,
    },
    /// Stops every column on the grid's quantize.
    StopAll,
    /// Switches the launch log on or off (recording a performance into the arrangement).
    Record(bool),
    /// Restarts the follow action generator.
    Seed(u32),
}

/// What a column plays, as seen by the UI.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ColumnView {
    /// Uid of the playing slot, `0` when silent.
    pub playing: u64,
    /// Uid of the slot that waits for its beat, `0` for none.
    pub pending: u64,
    /// The column waits to stop on [`pending_beat`](Self::pending_beat).
    pub stopping: bool,
    /// Beat the playing slot was launched on.
    pub launch_beat: f64,
    /// Beat the waiting launch or stop lands on.
    pub pending_beat: f64,
    /// Peak level of the column's audio (falls slowly; `0` for notes).
    pub level: f32,
}

/// An entry of the launch log.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StageLaunch {
    /// The track.
    pub track: TrackId,
    /// Uid of the slot that started, `0` when the column stopped.
    pub slot: u64,
    /// The beat.
    pub beat: f64,
}

#[derive(Debug)]
struct Cell {
    track: AtomicU64,
    playing: AtomicU64,
    pending: AtomicU64,
    stopping: AtomicBool,
    launch_beat: AtomicU64,
    pending_beat: AtomicU64,
    level: AtomicU32,
}

impl Cell {
    fn new() -> Self {
        Self {
            track: AtomicU64::new(NO_TRACK),
            playing: AtomicU64::new(0),
            pending: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
            launch_beat: AtomicU64::new(0),
            pending_beat: AtomicU64::new(0),
            level: AtomicU32::new(0),
        }
    }
}

#[derive(Debug)]
struct LogCell {
    track: AtomicU64,
    slot: AtomicU64,
    beat: AtomicU64,
}

#[derive(Debug)]
struct Shared {
    cells: Vec<Cell>,
    log: Vec<LogCell>,
    /// Entries written (audio thread).
    written: AtomicUsize,
    /// Entries collected (UI thread).
    collected: AtomicUsize,
}

impl Shared {
    /// Real-time safe; a full log drops the entry.
    fn log(&self, track: TrackId, slot: u64, beat: f64) {
        let written = self.written.load(Ordering::Relaxed);
        let collected = self.collected.load(Ordering::Acquire);
        if written.wrapping_sub(collected) >= self.log.len() {
            return;
        }
        if let Some(cell) = self.log.get(written % self.log.len()) {
            cell.track.store(track.0, Ordering::Relaxed);
            cell.slot.store(slot, Ordering::Relaxed);
            cell.beat.store(beat.to_bits(), Ordering::Relaxed);
            self.written
                .store(written.wrapping_add(1), Ordering::Release);
        }
    }
}

/// What the Clip Stage columns play, and the launch log. Clones share the state; every player
/// of one engine is built with the same view.
#[derive(Debug, Clone)]
pub struct StageView(Arc<Shared>);

impl Default for StageView {
    fn default() -> Self {
        Self::new()
    }
}

impl StageView {
    /// A view without columns.
    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(Shared {
            cells: (0..STAGE_COLUMNS).map(|_| Cell::new()).collect(),
            log: (0..STAGE_LOG)
                .map(|_| LogCell {
                    track: AtomicU64::new(0),
                    slot: AtomicU64::new(0),
                    beat: AtomicU64::new(0),
                })
                .collect(),
            written: AtomicUsize::new(0),
            collected: AtomicUsize::new(0),
        }))
    }

    fn cell_of(&self, track: TrackId) -> Option<usize> {
        self.0
            .cells
            .iter()
            .position(|cell| cell.track.load(Ordering::Acquire) == track.0)
    }

    /// The column of `track`, taking a free one for a new track. Control thread only.
    fn claim(&self, track: TrackId) -> Option<usize> {
        if track.0 == NO_TRACK {
            return None;
        }
        if let Some(index) = self.cell_of(track) {
            return Some(index);
        }
        let index = self
            .0
            .cells
            .iter()
            .position(|cell| cell.track.load(Ordering::Acquire) == NO_TRACK)?;
        self.0
            .cells
            .get(index)?
            .track
            .store(track.0, Ordering::Release);
        Some(index)
    }

    /// Columns in use.
    fn claimed(&self) -> usize {
        self.0
            .cells
            .iter()
            .rposition(|cell| cell.track.load(Ordering::Acquire) != NO_TRACK)
            .map_or(0, |last| last + 1)
    }

    /// What `track` plays (the state after the last processed block); all zero for a track
    /// that never had a slot.
    #[must_use]
    pub fn column(&self, track: TrackId) -> ColumnView {
        let Some(cell) = self
            .cell_of(track)
            .and_then(|index| self.0.cells.get(index))
        else {
            return ColumnView::default();
        };
        ColumnView {
            playing: cell.playing.load(Ordering::Acquire),
            pending: cell.pending.load(Ordering::Acquire),
            stopping: cell.stopping.load(Ordering::Acquire),
            launch_beat: f64::from_bits(cell.launch_beat.load(Ordering::Acquire)),
            pending_beat: f64::from_bits(cell.pending_beat.load(Ordering::Acquire)),
            level: f32::from_bits(cell.level.load(Ordering::Relaxed)),
        }
    }

    /// `true` while any column plays or waits to launch.
    #[must_use]
    pub fn any_playing(&self) -> bool {
        self.0.cells.iter().any(|cell| {
            cell.playing.load(Ordering::Acquire) != 0 || cell.pending.load(Ordering::Acquire) != 0
        })
    }

    /// The oldest entry of the launch log (written while [`StageRequest::Record`] is on).
    /// One thread collects.
    #[must_use]
    pub fn pop_launch(&self) -> Option<StageLaunch> {
        let collected = self.0.collected.load(Ordering::Relaxed);
        if collected == self.0.written.load(Ordering::Acquire) {
            return None;
        }
        let cell = self.0.log.get(collected % self.0.log.len())?;
        let entry = StageLaunch {
            track: TrackId(cell.track.load(Ordering::Relaxed)),
            slot: cell.slot.load(Ordering::Relaxed),
            beat: f64::from_bits(cell.beat.load(Ordering::Relaxed)),
        };
        self.0
            .collected
            .store(collected.wrapping_add(1), Ordering::Release);
        Some(entry)
    }
}

/// Where a column's sound goes: its track, in front of the inserts.
pub(crate) trait StageOutput {
    /// `audio` (stereo) joins the direct input of `track` from frame `offset` of the segment.
    fn audio(&mut self, track: TrackId, offset: usize, audio: &AudioView<'_>);
    /// `event` joins the live MIDI of `track`.
    fn midi(&mut self, track: TrackId, event: Event);
}

/// The output of a piece of a segment: frames count from the piece's start.
struct Shifted<'a> {
    inner: &'a mut dyn StageOutput,
    offset: usize,
}

impl StageOutput for Shifted<'_> {
    fn audio(&mut self, track: TrackId, offset: usize, audio: &AudioView<'_>) {
        self.inner.audio(track, self.offset + offset, audio);
    }

    fn midi(&mut self, track: TrackId, mut event: Event) {
        event.frame = event
            .frame
            .saturating_add(u32::try_from(self.offset).unwrap_or(u32::MAX));
        self.inner.midi(track, event);
    }
}

#[derive(Debug)]
enum Material {
    Audio {
        source: Arc<AuditionSource>,
        /// Source frame of the loop start.
        offset_frames: f64,
        /// Source frames per beat.
        frames_per_beat: f64,
        material_beats: f64,
        gain: f32,
    },
    Midi {
        /// Sorted by start.
        notes: Vec<StageNote>,
    },
}

#[derive(Debug)]
struct Slot {
    uid: u64,
    scene: i32,
    column: usize,
    loop_beats: f64,
    follow: FollowAction,
    launch_mode: LaunchMode,
    /// Negative: the grid's.
    quantize: f64,
    material: Material,
}

#[derive(Debug, Clone, Copy)]
struct Voice {
    key: u8,
    channel: u8,
    end_beat: f64,
    active: bool,
}

const IDLE_VOICE: Voice = Voice {
    key: 0,
    channel: 0,
    end_beat: 0.0,
    active: false,
};

#[derive(Debug)]
struct Column {
    track: TrackId,
    /// Slot index of what plays.
    playing: Option<usize>,
    playing_uid: u64,
    pending_uid: u64,
    pending_stop: bool,
    pending_beat: f64,
    launch_beat: f64,
    /// Beat of the last follow action decision.
    follow_done: f64,
    fade_in: u32,
    gain: f32,
    gain_target: f32,
    level: f32,
    /// The slot that held these notes is gone: they end with the next segment.
    orphaned: bool,
    voices: [Voice; STAGE_VOICES],
}

impl Column {
    fn new(track: TrackId, gain: f32) -> Self {
        Self {
            track,
            playing: None,
            playing_uid: 0,
            pending_uid: 0,
            pending_stop: false,
            pending_beat: 0.0,
            launch_beat: 0.0,
            follow_done: NEVER,
            fade_in: 0,
            gain,
            gain_target: gain,
            level: 0.0,
            orphaned: false,
            voices: [IDLE_VOICE; STAGE_VOICES],
        }
    }

    fn active(&self) -> bool {
        self.playing.is_some() || self.pending_uid != 0
    }

    fn schedule(&mut self, uid: u64, beat: f64) {
        self.pending_stop = false;
        self.pending_uid = uid;
        self.pending_beat = beat;
    }

    fn schedule_stop(&mut self, beat: f64) {
        self.pending_stop = true;
        self.pending_uid = 0;
        self.pending_beat = beat;
    }

    fn cancel(&mut self) {
        self.pending_stop = false;
        self.pending_uid = 0;
    }

    /// Ends every sounding note at `frame`.
    fn release(&mut self, frame: u32, out: &mut dyn StageOutput) {
        let track = self.track;
        for voice in self.voices.iter_mut().filter(|voice| voice.active) {
            voice.active = false;
            out.midi(track, note_off(frame, voice.channel, voice.key));
        }
    }
}

fn note_off(frame: u32, channel: u8, key: u8) -> Event {
    Event::new(
        frame,
        EventBody::NoteOff {
            channel,
            key,
            velocity: 0.0,
            note_id: -1,
        },
    )
}

/// The next multiple of `grid` at or behind `now` (`now` itself without a grid).
fn next_on_grid(grid: f64, now: f64) -> f64 {
    if grid <= 0.0 {
        return now;
    }
    ((now - 1.0e-9) / grid).ceil() * grid
}

fn finite_or(value: f64, fallback: f64) -> f64 {
    if value.is_finite() { value } else { fallback }
}

/// One segment of the transport, in beats.
#[derive(Debug, Clone, Copy)]
struct Span {
    /// Beat of the first frame.
    beat: f64,
    /// Beats per frame (positive).
    step: f64,
}

impl Span {
    fn beat_at(&self, frame: usize) -> f64 {
        #[allow(clippy::cast_precision_loss, reason = "a frame inside one block")]
        let frame = frame as f64;
        self.beat + frame * self.step
    }

    /// The frame of `beat`, kept inside `from..to`.
    fn frame_of(&self, beat: f64, from: usize, to: usize) -> u32 {
        let frame = ((beat - self.beat) / self.step).floor().max(0.0);
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "not negative; the clamp below keeps it inside the block"
        )]
        let frame = frame.min(4.0e9) as usize;
        u32::try_from(frame.clamp(from, to.saturating_sub(1).max(from))).unwrap_or(u32::MAX)
    }
}

/// The session player on the audio thread. Build it on the control thread and hand it to the
/// engine; see the [module docs](self).
#[derive(Debug)]
pub struct StageRt {
    slots: Vec<Slot>,
    /// `(uid, slot index)`, sorted by uid.
    by_uid: Vec<(u64, usize)>,
    columns: Vec<Column>,
    quantize: f64,
    /// One-pole coefficient of the column level.
    gain_step: f32,
    requests: Vec<StageRequest>,
    rng: u32,
    recording: bool,
    shared: Arc<Shared>,
    scratch: AudioBuffer,
    skipped: usize,
    /// Beat the last rolling segment ended on (`None`: the transport stood still).
    last_end: Option<f64>,
}

impl StageRt {
    /// Builds the player of `content` for an engine at `sample_rate` whose blocks hold at most
    /// `max_block_frames`. `view` is the engine's stage view (the same for every player).
    ///
    /// Out-of-range values are brought into range; slots without a uid, with a uid used
    /// before, or of a track beyond [`STAGE_COLUMNS`] tracks are left out
    /// ([`skipped`](Self::skipped)). Control thread (allocates).
    #[must_use]
    pub fn new(
        content: &StageContentDesc,
        view: &StageView,
        sample_rate: f64,
        max_block_frames: usize,
    ) -> Box<Self> {
        let mut slots: Vec<Slot> = Vec::with_capacity(content.slots.len());
        let mut skipped = 0usize;
        for desc in &content.slots {
            let known = slots.iter().any(|slot| slot.uid == desc.uid);
            let column = if desc.uid == 0 || known {
                None
            } else {
                view.claim(desc.track)
            };
            let Some(column) = column else {
                skipped += 1;
                continue;
            };
            let loop_beats = finite_or(desc.loop_beats, 4.0).max(0.25);
            let material = match &desc.material {
                StageMaterial::Audio {
                    source,
                    offset_seconds,
                    material_beats,
                    gain,
                } => {
                    let rate = source.sample_rate();
                    let bpm = finite_or(desc.recorded_bpm, 120.0).max(1.0);
                    Material::Audio {
                        source: Arc::clone(source),
                        offset_frames: finite_or(*offset_seconds, 0.0) * rate,
                        frames_per_beat: 60.0 / bpm * rate,
                        material_beats: finite_or(*material_beats, 0.0).max(0.0),
                        gain: if gain.is_finite() { *gain } else { 1.0 },
                    }
                }
                StageMaterial::Midi { notes } => {
                    let mut notes: Vec<StageNote> = notes
                        .iter()
                        .filter(|note| note.start >= 0.0 && note.start < loop_beats)
                        .map(|note| StageNote {
                            start: note.start,
                            length: finite_or(note.length, 0.001).max(0.001),
                            key: note.key.min(127),
                            velocity: if note.velocity.is_finite() {
                                note.velocity.clamp(1.0 / 127.0, 1.0)
                            } else {
                                1.0
                            },
                            channel: note.channel.min(15),
                        })
                        .collect();
                    notes.sort_by(|a, b| a.start.total_cmp(&b.start));
                    Material::Midi { notes }
                }
            };
            slots.push(Slot {
                uid: desc.uid,
                scene: desc.scene,
                column,
                loop_beats,
                follow: FollowAction {
                    a: desc.follow.a,
                    b: desc.follow.b,
                    chance_a: if desc.follow.chance_a.is_finite() {
                        desc.follow.chance_a.clamp(0.0, 1.0)
                    } else {
                        1.0
                    },
                    after_loops: desc.follow.after_loops.clamp(1, 999),
                },
                launch_mode: desc.launch_mode,
                quantize: match desc.quantize_beats {
                    Some(beats) if beats.is_finite() && beats >= 0.0 => beats,
                    _ => -1.0,
                },
                material,
            });
        }
        let mut by_uid: Vec<(u64, usize)> = slots
            .iter()
            .enumerate()
            .map(|(index, slot)| (slot.uid, index))
            .collect();
        by_uid.sort_unstable();

        let gain_of = |track: u64| {
            content
                .track_gains
                .iter()
                .find(|(id, _)| id.0 == track)
                .map_or(1.0, |(_, gain)| {
                    if gain.is_finite() {
                        gain.clamp(0.0, 1.0)
                    } else {
                        1.0
                    }
                })
        };
        // A column for every track that ever had a slot: what an older player plays there
        // is taken over (and ended when its slot is gone).
        let columns = view
            .0
            .cells
            .iter()
            .take(view.claimed())
            .map(|cell| {
                let track = cell.track.load(Ordering::Acquire);
                Column::new(TrackId(track), gain_of(track))
            })
            .collect();

        let fade = if content.fade_seconds.is_finite() {
            f64::from(content.fade_seconds.clamp(0.005, 10.0))
        } else {
            0.005
        };
        let rate = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        #[allow(
            clippy::cast_possible_truncation,
            reason = "a coefficient between 0 and 1"
        )]
        let gain_step = (1.0 - (-1.0 / (fade * rate)).exp()) as f32;
        Box::new(Self {
            slots,
            by_uid,
            columns,
            quantize: finite_or(content.quantize_beats, 4.0).max(0.0),
            gain_step,
            requests: Vec::with_capacity(STAGE_REQUESTS),
            rng: SEED,
            recording: false,
            shared: Arc::clone(&view.0),
            scratch: AudioBuffer::new(2, max_block_frames),
            skipped,
            last_end: None,
        })
    }

    /// Slots of the content that were left out.
    #[must_use]
    pub fn skipped(&self) -> usize {
        self.skipped
    }

    fn index_of(&self, uid: u64) -> Option<usize> {
        if uid == 0 {
            return None;
        }
        let at = self.by_uid.binary_search_by_key(&uid, |(id, _)| *id).ok()?;
        self.by_uid.get(at).map(|(_, index)| *index)
    }

    /// Takes over what `old` plays: a column keeps its slot (found by uid) with its launch
    /// beat, its waiting launch or stop, its level and its sounding notes. A slot that is not
    /// in this player any more stops; its notes end with the next segment. Real-time safe.
    pub(crate) fn adopt(&mut self, old: &Self) {
        for index in 0..self.columns.len().min(old.columns.len()) {
            let (Some(column), Some(prev)) = (self.columns.get(index), old.columns.get(index))
            else {
                continue;
            };
            if column.track != prev.track {
                continue;
            }
            let playing = self
                .index_of(prev.playing_uid)
                .filter(|slot| self.slots.get(*slot).is_some_and(|s| s.column == index));
            let pending = self
                .index_of(prev.pending_uid)
                .filter(|slot| self.slots.get(*slot).is_some_and(|s| s.column == index));
            let Some(column) = self.columns.get_mut(index) else {
                continue;
            };
            column.playing = playing;
            column.playing_uid = if playing.is_some() {
                prev.playing_uid
            } else {
                0
            };
            column.pending_uid = if pending.is_some() {
                prev.pending_uid
            } else {
                0
            };
            column.pending_stop = prev.pending_stop;
            column.pending_beat = prev.pending_beat;
            column.launch_beat = prev.launch_beat;
            column.follow_done = prev.follow_done;
            column.fade_in = prev.fade_in;
            column.gain = prev.gain;
            column.level = prev.level;
            column.voices = prev.voices;
            column.orphaned = prev.orphaned
                || (playing.is_none() && prev.voices.iter().any(|voice| voice.active));
        }
        self.rng = old.rng;
        self.recording = old.recording;
        self.last_end = old.last_end;
        for request in &old.requests {
            self.request(*request);
        }
    }

    /// Queues a request for the next block. Real-time safe; beyond [`STAGE_REQUESTS`] waiting
    /// requests it is dropped.
    pub(crate) fn request(&mut self, request: StageRequest) {
        if self.requests.len() < self.requests.capacity() {
            self.requests.push(request);
        }
    }

    fn next_random(&mut self) -> u32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 17;
        self.rng ^= self.rng << 5;
        self.rng
    }

    /// The end of the loop column `index` plays, else the next grid beat.
    fn loop_end(&self, index: usize, now: f64) -> f64 {
        let playing = self.columns.get(index).and_then(|column| {
            let slot = self.slots.get(column.playing?)?;
            Some((column.launch_beat, slot.loop_beats))
        });
        match playing {
            Some((launch, length)) => {
                launch + ((now - launch - 1.0e-9).max(0.0) / length).ceil() * length
            }
            None => next_on_grid(self.quantize, now),
        }
    }

    /// The beat a request for `slot` lands on.
    fn landing(&self, slot: usize, sync: StageSync, now: f64) -> f64 {
        let Some(s) = self.slots.get(slot) else {
            return now;
        };
        match sync {
            StageSync::LoopEnd => self.loop_end(s.column, now),
            StageSync::Beats(beats) if beats >= 0.0 => next_on_grid(beats, now),
            _ => next_on_grid(
                if s.quantize >= 0.0 {
                    s.quantize
                } else {
                    self.quantize
                },
                now,
            ),
        }
    }

    fn handle(&mut self, request: StageRequest, now: f64) {
        match request {
            StageRequest::Launch { uid, sync } => {
                let Some(index) = self.index_of(uid) else {
                    return;
                };
                let Some((column, mode)) = self.slots.get(index).map(|s| (s.column, s.launch_mode))
                else {
                    return;
                };
                let beat = self.landing(index, sync, now);
                let Some(column) = self.columns.get_mut(column) else {
                    return;
                };
                let waiting = column.pending_uid == uid;
                let playing = column.playing == Some(index);
                if mode == LaunchMode::Toggle && (playing || waiting) {
                    if waiting && !playing {
                        column.cancel();
                    } else {
                        column.schedule_stop(beat);
                    }
                } else {
                    column.schedule(uid, beat);
                }
            }
            StageRequest::Release { uid, sync } => {
                let Some(index) = self.index_of(uid) else {
                    return;
                };
                let Some((column, mode)) = self.slots.get(index).map(|s| (s.column, s.launch_mode))
                else {
                    return;
                };
                if mode != LaunchMode::Gate {
                    return;
                }
                let beat = self.landing(index, sync, now);
                let Some(column) = self.columns.get_mut(column) else {
                    return;
                };
                let playing = column.playing == Some(index);
                if column.pending_uid == uid && !playing {
                    column.cancel();
                } else if playing {
                    column.schedule_stop(beat);
                }
            }
            StageRequest::StopTrack(track) => {
                let beat = next_on_grid(self.quantize, now);
                for column in &mut self.columns {
                    if column.track == track && column.active() {
                        column.schedule_stop(beat);
                    }
                }
            }
            StageRequest::LaunchScene {
                scene,
                sync,
                exclusive,
            } => {
                let beat = match sync {
                    StageSync::LoopEnd => self
                        .columns
                        .iter()
                        .position(|column| column.playing.is_some())
                        .map_or_else(
                            || next_on_grid(self.quantize, now),
                            |first| self.loop_end(first, now),
                        ),
                    StageSync::Beats(beats) if beats >= 0.0 => next_on_grid(beats, now),
                    _ => next_on_grid(self.quantize, now),
                };
                // The scene's slots first; a column no slot claimed is then stopped.
                for slot in &self.slots {
                    if slot.scene == scene
                        && let Some(column) = self.columns.get_mut(slot.column)
                    {
                        column.schedule(slot.uid, beat);
                    }
                }
                if exclusive {
                    let Self { slots, columns, .. } = self;
                    for (index, column) in columns.iter_mut().enumerate() {
                        let in_scene = slots
                            .iter()
                            .any(|slot| slot.scene == scene && slot.column == index);
                        if !in_scene && column.active() {
                            column.schedule_stop(beat);
                        }
                    }
                }
            }
            StageRequest::StopAll => {
                let beat = next_on_grid(self.quantize, now);
                for column in &mut self.columns {
                    if column.active() {
                        column.schedule_stop(beat);
                    }
                }
            }
            StageRequest::Record(on) => self.recording = on,
            StageRequest::Seed(seed) => self.rng = seed.max(1),
        }
    }

    /// Decides the follow action of column `index` at `due`.
    fn follow_up(&mut self, index: usize, due: f64) {
        let Some((current, follow, scene)) = self.columns.get(index).and_then(|column| {
            let current = column.playing?;
            let slot = self.slots.get(current)?;
            Some((current, slot.follow, slot.scene))
        }) else {
            return;
        };
        let take_a = follow.b == FollowKind::None || {
            #[allow(clippy::cast_precision_loss, reason = "a number below 10000")]
            let roll = (self.next_random() % 10_000) as f32;
            roll < follow.chance_a * 10_000.0
        };
        let action = if take_a { follow.a } else { follow.b };
        // The column's slots by scene.
        let mut count = 0u32;
        let mut first: Option<(i32, usize)> = None;
        let mut last: Option<(i32, usize)> = None;
        let mut next: Option<(i32, usize)> = None;
        let mut previous: Option<(i32, usize)> = None;
        for (i, slot) in self.slots.iter().enumerate() {
            if slot.column != index {
                continue;
            }
            count += 1;
            if first.is_none_or(|(s, _)| slot.scene < s) {
                first = Some((slot.scene, i));
            }
            if last.is_none_or(|(s, _)| slot.scene > s) {
                last = Some((slot.scene, i));
            }
            if slot.scene > scene && next.is_none_or(|(s, _)| slot.scene < s) {
                next = Some((slot.scene, i));
            }
            if slot.scene < scene && previous.is_none_or(|(s, _)| slot.scene > s) {
                previous = Some((slot.scene, i));
            }
        }
        let target = match action {
            FollowKind::None => None,
            FollowKind::Stop | FollowKind::Again => Some(current),
            FollowKind::Next => next.or(first).map(|(_, i)| i),
            FollowKind::Previous => previous.or(last).map(|(_, i)| i),
            FollowKind::First => first.map(|(_, i)| i),
            FollowKind::Last => last.map(|(_, i)| i),
            FollowKind::Any | FollowKind::Other => {
                let others = action == FollowKind::Other && count > 1;
                let choices = if others { count - 1 } else { count }.max(1);
                let pick = self.next_random() % choices;
                self.slots
                    .iter()
                    .enumerate()
                    .filter(|(i, slot)| slot.column == index && !(others && *i == current))
                    .nth(pick as usize)
                    .map(|(i, _)| i)
            }
        };
        let uid = target.and_then(|i| self.slots.get(i)).map(|slot| slot.uid);
        let Some(column) = self.columns.get_mut(index) else {
            return;
        };
        column.follow_done = due;
        match (action, uid) {
            (FollowKind::None, _) | (_, None) => {}
            (FollowKind::Stop, _) => column.schedule_stop(due),
            (_, Some(uid)) => column.schedule(uid, due),
        }
    }

    /// Runs one transport segment: `beat` is the beat of its first frame, `step` the beats
    /// per frame, `playing` whether the timeline rolls (not stopped, not counting in). A
    /// segment longer than the block size the player was built for is rendered in pieces.
    /// Real-time safe.
    pub(crate) fn process(
        &mut self,
        beat: f64,
        step: f64,
        frames: usize,
        playing: bool,
        out: &mut dyn StageOutput,
    ) {
        let piece = self.scratch.capacity().max(1);
        let mut done = 0usize;
        loop {
            let n = (frames - done).min(piece);
            #[allow(clippy::cast_precision_loss, reason = "a frame inside one block")]
            let start = beat + done as f64 * step;
            let mut shifted = Shifted {
                inner: &mut *out,
                offset: done,
            };
            self.process_piece(start, step, n, playing, &mut shifted);
            done += n;
            if done >= frames {
                break;
            }
        }
    }

    /// [`process`](Self::process) for at most one buffer of frames.
    fn process_piece(
        &mut self,
        beat: f64,
        step: f64,
        frames: usize,
        playing: bool,
        out: &mut dyn StageOutput,
    ) {
        let frames = frames.min(self.scratch.capacity());
        let playing = playing && step > 0.0 && step.is_finite();
        // The transport jumped back (loop wrap, locate): what plays and what waits moves with
        // it, so a column goes on in phase instead of waiting for its old launch beat.
        if playing
            && let Some(last) = self.last_end
            && beat < last - 1.0e-6
        {
            let shift = beat - last;
            for column in &mut self.columns {
                column.launch_beat += shift;
                column.pending_beat += shift;
                if column.follow_done > NEVER / 2.0 {
                    column.follow_done += shift;
                }
                for voice in column.voices.iter_mut().filter(|voice| voice.active) {
                    voice.end_beat += shift;
                }
            }
        }
        // Requests land even while the transport stands still: their launch waits.
        for i in 0..self.requests.len() {
            if let Some(request) = self.requests.get(i).copied() {
                self.handle(request, beat);
            }
        }
        self.requests.clear();
        if frames == 0 {
            return;
        }
        let span = Span { beat, step };
        let end = span.beat_at(frames);
        self.last_end = playing.then_some(end);
        for index in 0..self.columns.len() {
            let Some(column) = self.columns.get_mut(index) else {
                continue;
            };
            if column.orphaned {
                column.orphaned = false;
                column.release(0, out);
            }
            if !playing {
                // The column stops with the transport; what waits keeps waiting.
                if column.playing.is_some() {
                    self.switch(index, None, beat, 0, out);
                }
                if let Some(column) = self.columns.get_mut(index) {
                    column.level = 0.0;
                }
                self.publish(index);
                continue;
            }
            // Follow action: once per loop count, on the loop boundary this segment reaches.
            let due = self.columns.get(index).and_then(|column| {
                if column.pending_uid != 0 || column.pending_stop {
                    return None;
                }
                let slot = self.slots.get(column.playing?)?;
                if !slot.follow.enabled() {
                    return None;
                }
                let period = f64::from(slot.follow.after_loops) * slot.loop_beats;
                let done = column.launch_beat.max(column.follow_done);
                let passed = ((done - column.launch_beat) / period + 1.0e-9).floor();
                Some(column.launch_beat + (passed + 1.0) * period)
            });
            if let Some(due) = due
                && due < end - 1.0e-12
            {
                self.follow_up(index, due);
            }

            let Some(column) = self.columns.get(index) else {
                continue;
            };
            let mut switch_at = frames;
            if (column.pending_uid != 0 || column.pending_stop)
                && column.pending_beat < end - 1.0e-12
            {
                let offset = ((column.pending_beat - beat) / step - 1.0e-9).ceil();
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "clamped to the segment"
                )]
                let offset = offset.clamp(0.0, 4.0e9) as usize;
                switch_at = offset.min(frames);
            }
            if column.playing.is_none() && switch_at == frames {
                // Silent, and nothing lands in this segment.
                if let Some(column) = self.columns.get_mut(index) {
                    column.level *= LEVEL_DECAY;
                }
                self.publish(index);
                continue;
            }
            self.scratch.set_frames(frames);
            self.scratch.clear();
            let mut peak = 0.0f32;
            let mut heard = false;
            if switch_at > 0 {
                let (p, h) = self.render(index, span, 0, switch_at, out);
                peak = peak.max(p);
                heard |= h;
            }
            if switch_at < frames {
                let (next, at) = self.columns.get(index).map_or((None, beat), |column| {
                    let next = if column.pending_stop {
                        None
                    } else {
                        self.index_of(column.pending_uid)
                    };
                    (next, column.pending_beat.max(beat))
                });
                let frame = u32::try_from(switch_at).unwrap_or(u32::MAX);
                self.switch(index, next, at, frame, out);
                let (p, h) = self.render(index, span, switch_at, frames, out);
                peak = peak.max(p);
                heard |= h;
            }
            if let Some(column) = self.columns.get_mut(index) {
                column.level = peak.max(column.level * LEVEL_DECAY);
                if heard {
                    out.audio(column.track, 0, &self.scratch.view());
                }
            }
            self.publish(index);
        }
    }

    /// Column `index` plays `next` from `beat` on (frame `frame` of the segment).
    fn switch(
        &mut self,
        index: usize,
        next: Option<usize>,
        beat: f64,
        frame: u32,
        out: &mut dyn StageOutput,
    ) {
        let uid = next
            .and_then(|slot| self.slots.get(slot))
            .map_or(0, |slot| slot.uid);
        let Some(column) = self.columns.get_mut(index) else {
            return;
        };
        column.release(frame, out);
        column.playing = next.filter(|_| uid != 0);
        column.playing_uid = uid;
        column.pending_stop = false;
        column.pending_uid = 0;
        column.fade_in = FADE_IN_FRAMES;
        column.follow_done = NEVER;
        column.launch_beat = beat;
        if self.recording {
            self.shared.log(column.track, uid, beat);
        }
    }

    /// Renders frames `from..to` of column `index`; the peak of its audio and whether it
    /// wrote any.
    fn render(
        &mut self,
        index: usize,
        span: Span,
        from: usize,
        to: usize,
        out: &mut dyn StageOutput,
    ) -> (f32, bool) {
        let Self {
            slots,
            columns,
            scratch,
            gain_step,
            ..
        } = self;
        let Some(column) = columns.get_mut(index) else {
            return (0.0, false);
        };
        let Some(slot) = column.playing.and_then(|playing| slots.get(playing)) else {
            return (0.0, false);
        };
        match &slot.material {
            Material::Midi { notes } => {
                render_notes(column, notes, slot.loop_beats, span, from, to, out);
                (0.0, false)
            }
            Material::Audio {
                source,
                offset_frames,
                frames_per_beat,
                material_beats,
                gain,
            } => {
                let mut view = scratch.view_mut();
                let (left, right) = view.channel_pair_mut(0, 1);
                #[allow(clippy::cast_precision_loss, reason = "a frame count far below 2^52")]
                let last = source.frames() as f64;
                let seam = slot.loop_beats.min(*material_beats);
                let mut peak = 0.0f32;
                for (i, (l, r)) in left
                    .iter_mut()
                    .zip(right.iter_mut())
                    .enumerate()
                    .take(to)
                    .skip(from)
                {
                    let local = span.beat_at(i) - column.launch_beat;
                    if local < 0.0 {
                        continue;
                    }
                    let in_loop = local % slot.loop_beats;
                    if in_loop >= *material_beats {
                        // The loop is longer than the material.
                        continue;
                    }
                    let position = offset_frames + in_loop * frames_per_beat;
                    if position < 0.0 || position + 1.0 >= last {
                        continue;
                    }
                    column.gain += (column.gain_target - column.gain) * *gain_step;
                    let mut g = gain * column.gain;
                    if column.fade_in > 0 {
                        #[allow(clippy::cast_precision_loss, reason = "at most 128")]
                        let remaining = column.fade_in as f32 / FADE_IN_FRAMES as f32;
                        g *= 1.0 - remaining;
                        column.fade_in -= 1;
                    }
                    let to_seam = (seam - in_loop) / span.step;
                    if to_seam < SEAM_FRAMES {
                        #[allow(
                            clippy::cast_possible_truncation,
                            reason = "a factor between 0 and 1"
                        )]
                        let fade = (to_seam / SEAM_FRAMES).max(0.0) as f32;
                        g *= fade;
                    }
                    let sl = source.sample(0, position) * g;
                    let sr = source.sample(1, position) * g;
                    *l += sl;
                    *r += sr;
                    peak = peak.max(sl.abs()).max(sr.abs());
                }
                (peak, true)
            }
        }
    }

    /// Shows column `index` to the UI.
    fn publish(&self, index: usize) {
        let (Some(column), Some(cell)) = (self.columns.get(index), self.shared.cells.get(index))
        else {
            return;
        };
        cell.playing.store(column.playing_uid, Ordering::Release);
        cell.pending.store(column.pending_uid, Ordering::Release);
        cell.stopping.store(column.pending_stop, Ordering::Release);
        cell.launch_beat
            .store(column.launch_beat.to_bits(), Ordering::Release);
        cell.pending_beat
            .store(column.pending_beat.to_bits(), Ordering::Release);
        cell.level.store(column.level.to_bits(), Ordering::Relaxed);
    }
}

/// The notes of a MIDI slot inside frames `from..to`.
fn render_notes(
    column: &mut Column,
    notes: &[StageNote],
    loop_beats: f64,
    span: Span,
    from: usize,
    to: usize,
    out: &mut dyn StageOutput,
) {
    if to <= from {
        return;
    }
    let track = column.track;
    column.gain = column.gain_target;
    if column.gain_target < MIDI_MUTE {
        // A silenced column plays no notes (there is no level to fade).
        column.release(u32::try_from(from).unwrap_or(u32::MAX), out);
        return;
    }
    let begin = span.beat_at(from);
    let end = span.beat_at(to);
    let launch = column.launch_beat;
    let local_end = end - launch;
    let mut cycle = ((begin - launch).max(0.0) / loop_beats).floor();
    while cycle * loop_beats < local_end {
        let base = launch + cycle * loop_beats;
        for note in notes {
            let at = base + note.start;
            if at < begin - 1.0e-12 {
                continue;
            }
            if at >= end {
                break;
            }
            let frame = span.frame_of(at, from, to);
            // Notes that end up to here, each on its own frame.
            end_notes(column, at, true, span, from, to, out);
            // The same note still sounds: it ends before it starts again.
            for voice in column.voices.iter_mut() {
                if voice.active && voice.key == note.key && voice.channel == note.channel {
                    voice.active = false;
                    out.midi(track, note_off(frame, voice.channel, voice.key));
                }
            }
            let Some(voice) = column.voices.iter_mut().find(|voice| !voice.active) else {
                continue;
            };
            *voice = Voice {
                key: note.key,
                channel: note.channel,
                end_beat: at + note.length.min(loop_beats - note.start),
                active: true,
            };
            out.midi(
                track,
                Event::new(
                    frame,
                    EventBody::NoteOn {
                        channel: note.channel,
                        key: note.key,
                        velocity: note.velocity,
                        note_id: -1,
                        tuning: 0.0,
                    },
                ),
            );
        }
        cycle += 1.0;
    }
    end_notes(column, end, false, span, from, to, out);
}

/// Ends the sounding notes of `column` whose end lies in front of `limit` (`inclusive`: or on
/// it), each on the frame of its end.
fn end_notes(
    column: &mut Column,
    limit: f64,
    inclusive: bool,
    span: Span,
    from: usize,
    to: usize,
    out: &mut dyn StageOutput,
) {
    let track = column.track;
    for voice in column.voices.iter_mut().filter(|voice| voice.active) {
        if voice.end_beat < limit || (inclusive && voice.end_beat <= limit) {
            voice.active = false;
            let frame = span.frame_of(voice.end_beat, from, to);
            out.midi(track, note_off(frame, voice.channel, voice.key));
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::float_cmp, reason = "tests")]

    use super::*;

    /// 1000 frames per beat: 60 bpm at 1 kHz.
    const STEP: f64 = 0.001;
    const RATE: f64 = 1000.0;

    #[derive(Default)]
    struct Sink {
        /// `(track, left channel)` of every piece handed over.
        audio: Vec<(u64, Vec<f32>)>,
        /// Segment frame each of those pieces starts at.
        offsets: Vec<usize>,
        /// `(track, frame, on, key)`.
        midi: Vec<(u64, u32, bool, u8)>,
    }

    impl StageOutput for Sink {
        fn audio(&mut self, track: TrackId, offset: usize, audio: &AudioView<'_>) {
            self.audio.push((track.0, audio.channel(0).to_vec()));
            self.offsets.push(offset);
        }

        fn midi(&mut self, track: TrackId, event: Event) {
            match event.body {
                EventBody::NoteOn { key, .. } => self.midi.push((track.0, event.frame, true, key)),
                EventBody::NoteOff { key, .. } => {
                    self.midi.push((track.0, event.frame, false, key));
                }
                _ => {}
            }
        }
    }

    /// A constant-level mono source of `beats` beats at 60 bpm.
    fn tone(beats: usize, level: f32) -> Arc<AuditionSource> {
        Arc::new(AuditionSource::new(vec![vec![level; beats * 1000 + 2]], RATE).unwrap())
    }

    fn audio_slot(uid: u64, scene: i32, track: u64, loop_beats: f64) -> StageSlotDesc {
        StageSlotDesc {
            uid,
            scene,
            track: TrackId(track),
            loop_beats,
            recorded_bpm: 60.0,
            follow: FollowAction::default(),
            launch_mode: LaunchMode::Trigger,
            quantize_beats: None,
            material: StageMaterial::Audio {
                source: tone(8, 0.5),
                offset_seconds: 0.0,
                material_beats: loop_beats,
                gain: 1.0,
            },
        }
    }

    fn midi_slot(uid: u64, scene: i32, track: u64, loop_beats: f64) -> StageSlotDesc {
        StageSlotDesc {
            material: StageMaterial::Midi {
                notes: vec![
                    StageNote {
                        start: 0.5,
                        length: 2.0,
                        key: 64,
                        velocity: 0.8,
                        channel: 0,
                    },
                    StageNote {
                        start: 0.0,
                        length: 0.25,
                        key: 60,
                        velocity: 0.8,
                        channel: 0,
                    },
                ],
            },
            ..audio_slot(uid, scene, track, loop_beats)
        }
    }

    fn player(slots: Vec<StageSlotDesc>, quantize: f64, view: &StageView) -> Box<StageRt> {
        StageRt::new(
            &StageContentDesc {
                slots,
                quantize_beats: quantize,
                ..StageContentDesc::default()
            },
            view,
            RATE,
            1000,
        )
    }

    fn launch(uid: u64) -> StageRequest {
        StageRequest::Launch {
            uid,
            sync: StageSync::Quantize,
        }
    }

    /// Runs `blocks` half-beat blocks from `beat` and returns the sink.
    fn run(stage: &mut StageRt, beat: f64, blocks: usize) -> Sink {
        let mut sink = Sink::default();
        for block in 0..blocks {
            #[allow(clippy::cast_precision_loss, reason = "a few blocks")]
            let start = beat + block as f64 * 0.5;
            stage.process(start, STEP, 500, true, &mut sink);
        }
        sink
    }

    #[test]
    fn a_launch_lands_on_the_grid_at_the_exact_frame() {
        let view = StageView::new();
        let mut stage = player(vec![audio_slot(1, 0, 7, 4.0)], 1.0, &view);
        stage.request(launch(1));
        // The block starts a quarter beat in front of the grid: frame 250 is beat 1.
        let mut sink = Sink::default();
        stage.process(0.75, STEP, 500, true, &mut sink);
        assert_eq!(view.column(TrackId(7)).playing, 1);
        assert_eq!(view.column(TrackId(7)).launch_beat, 1.0);
        let (track, left) = &sink.audio[0];
        assert_eq!(*track, 7);
        assert!(left[..250].iter().all(|s| *s == 0.0));
        // Fade-in over 128 frames, then the source level.
        assert_eq!(left[250], 0.0);
        assert!(left[300] > 0.0 && left[300] < 0.5);
        assert!((left[400] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn a_launch_waits_for_its_beat_and_for_the_transport() {
        let view = StageView::new();
        let mut stage = player(vec![audio_slot(1, 0, 7, 4.0)], 4.0, &view);
        stage.request(launch(1));
        let mut sink = Sink::default();
        // Stopped: the launch waits.
        stage.process(0.5, STEP, 500, false, &mut sink);
        let column = view.column(TrackId(7));
        assert_eq!((column.playing, column.pending), (0, 1));
        assert_eq!(column.pending_beat, 4.0);
        assert!(view.any_playing());
        // Rolling, in front of beat 4: still waiting.
        let sink = run(&mut stage, 0.5, 6);
        assert!(sink.audio.is_empty());
        assert_eq!(view.column(TrackId(7)).playing, 0);
        // Beat 4 arrives.
        let sink = run(&mut stage, 3.5, 2);
        assert_eq!(view.column(TrackId(7)).playing, 1);
        assert_eq!(sink.audio.len(), 1);
        // The transport stops: the column stops, a new launch would wait again.
        let mut sink = Sink::default();
        stage.process(4.5, STEP, 500, false, &mut sink);
        assert_eq!(
            view.column(TrackId(7)),
            ColumnView {
                launch_beat: 4.5,
                pending_beat: 4.0,
                ..ColumnView::default()
            }
        );
        assert!(!view.any_playing());
    }

    #[test]
    fn toggle_and_gate_slots_stop_on_their_pad() {
        let view = StageView::new();
        let mut toggle = audio_slot(1, 0, 7, 4.0);
        toggle.launch_mode = LaunchMode::Toggle;
        toggle.quantize_beats = Some(0.0);
        let mut gate = audio_slot(2, 1, 8, 4.0);
        gate.launch_mode = LaunchMode::Gate;
        gate.quantize_beats = Some(0.0);
        let mut stage = player(vec![toggle, gate], 4.0, &view);
        stage.request(launch(1));
        stage.request(launch(2));
        run(&mut stage, 0.0, 1);
        assert_eq!(view.column(TrackId(7)).playing, 1);
        assert_eq!(view.column(TrackId(8)).playing, 2);
        // A second press on the toggle slot and letting go of the gate slot stop them.
        stage.request(launch(1));
        stage.request(StageRequest::Release {
            uid: 2,
            sync: StageSync::Quantize,
        });
        // Letting go of a slot that is no gate slot does nothing.
        stage.request(StageRequest::Release {
            uid: 1,
            sync: StageSync::Quantize,
        });
        run(&mut stage, 0.5, 1);
        assert_eq!(view.column(TrackId(7)).playing, 0);
        assert_eq!(view.column(TrackId(8)).playing, 0);

        // A waiting toggle slot is cancelled by its second press.
        let mut waiting = audio_slot(3, 0, 9, 4.0);
        waiting.launch_mode = LaunchMode::Toggle;
        let mut stage = player(vec![waiting], 4.0, &view);
        stage.request(launch(3));
        run(&mut stage, 0.5, 1);
        assert_eq!(view.column(TrackId(9)).pending, 3);
        stage.request(launch(3));
        run(&mut stage, 1.0, 1);
        let column = view.column(TrackId(9));
        assert_eq!((column.pending, column.stopping), (0, false));
    }

    #[test]
    fn a_midi_slot_loops_its_notes_and_ends_them_on_a_switch() {
        let view = StageView::new();
        let mut slot = midi_slot(1, 0, 7, 1.0);
        slot.quantize_beats = Some(0.0);
        let mut stage = player(vec![slot], 4.0, &view);
        stage.request(launch(1));
        let sink = run(&mut stage, 0.0, 3);
        assert!(sink.audio.is_empty());
        assert_eq!(
            sink.midi,
            vec![
                // Block 1 (beats 0..0.5): key 60 at beat 0, off a quarter beat later.
                (7, 0, true, 60),
                (7, 250, false, 60),
                // Block 2 (beats 0.5..1): key 64, cut at the loop end (beat 1).
                (7, 0, true, 64),
                // Block 3 (beats 1..1.5): key 64 ends, the next cycle starts.
                (7, 0, false, 64),
                (7, 0, true, 60),
                (7, 250, false, 60),
            ]
        );
        // Stopping the track ends the note that sounds, on the switch frame.
        let sink = run(&mut stage, 1.5, 1);
        assert_eq!(sink.midi, vec![(7, 0, true, 64)]);
        stage.request(StageRequest::StopTrack(TrackId(7)));
        let mut sink = Sink::default();
        // Grid 4: the stop lands on beat 4, in the middle of the last block.
        for block in 0..3 {
            stage.process(2.0 + f64::from(block) * 0.5, STEP, 500, true, &mut sink);
        }
        stage.process(3.5, STEP, 250, true, &mut sink);
        sink.midi.clear();
        stage.process(3.75, STEP, 500, true, &mut sink);
        assert_eq!(view.column(TrackId(7)).playing, 0);
        assert_eq!(sink.midi, vec![(7, 250, false, 64)]);
    }

    #[test]
    fn a_follow_action_moves_to_the_next_scene_on_the_loop_end() {
        let view = StageView::new();
        let mut first = audio_slot(1, 0, 7, 1.0);
        first.quantize_beats = Some(0.0);
        first.follow = FollowAction {
            a: FollowKind::Next,
            after_loops: 2,
            ..FollowAction::default()
        };
        let mut second = audio_slot(2, 3, 7, 1.0);
        second.follow = FollowAction {
            a: FollowKind::Next,
            ..FollowAction::default()
        };
        let mut stage = player(vec![first, second], 4.0, &view);
        stage.request(StageRequest::Record(true));
        stage.request(launch(1));
        run(&mut stage, 0.25, 3);
        assert_eq!(view.column(TrackId(7)).playing, 1);
        // Two loops from beat 0.25: beat 2.25.
        run(&mut stage, 1.75, 2);
        let column = view.column(TrackId(7));
        assert_eq!((column.playing, column.launch_beat), (2, 2.25));
        // The second slot wraps around to the first one after one loop.
        run(&mut stage, 2.75, 2);
        let column = view.column(TrackId(7));
        assert_eq!((column.playing, column.launch_beat), (1, 3.25));
        let log: Vec<StageLaunch> = core::iter::from_fn(|| view.pop_launch()).collect();
        assert_eq!(
            log,
            vec![
                StageLaunch {
                    track: TrackId(7),
                    slot: 1,
                    beat: 0.25
                },
                StageLaunch {
                    track: TrackId(7),
                    slot: 2,
                    beat: 2.25
                },
                StageLaunch {
                    track: TrackId(7),
                    slot: 1,
                    beat: 3.25
                },
            ]
        );
    }

    #[test]
    fn a_scene_launch_can_stop_the_other_columns() {
        let view = StageView::new();
        let mut stage = player(
            vec![
                audio_slot(1, 0, 7, 4.0),
                audio_slot(2, 0, 8, 4.0),
                audio_slot(3, 1, 7, 4.0),
            ],
            1.0,
            &view,
        );
        stage.request(StageRequest::LaunchScene {
            scene: 0,
            sync: StageSync::Beats(0.0),
            exclusive: false,
        });
        run(&mut stage, 0.0, 1);
        assert_eq!(view.column(TrackId(7)).playing, 1);
        assert_eq!(view.column(TrackId(8)).playing, 2);
        // Scene 1 has a slot on track 7 only; exclusive stops track 8 on the same beat.
        stage.request(StageRequest::LaunchScene {
            scene: 1,
            sync: StageSync::Quantize,
            exclusive: true,
        });
        run(&mut stage, 0.5, 1);
        let column = view.column(TrackId(8));
        assert_eq!(
            (column.pending, column.stopping, column.pending_beat),
            (0, true, 1.0)
        );
        run(&mut stage, 1.0, 1);
        assert_eq!(view.column(TrackId(7)).playing, 3);
        assert_eq!(view.column(TrackId(8)).playing, 0);
        stage.request(StageRequest::StopAll);
        run(&mut stage, 1.5, 2);
        assert!(!view.any_playing());
    }

    #[test]
    fn a_new_player_takes_over_what_plays() {
        let view = StageView::new();
        let mut note = midi_slot(1, 0, 7, 4.0);
        note.quantize_beats = Some(0.0);
        let mut audio = audio_slot(2, 0, 8, 4.0);
        audio.quantize_beats = Some(0.0);
        let mut stage = player(vec![note, audio.clone()], 4.0, &view);
        stage.request(launch(1));
        stage.request(launch(2));
        // Key 60 has ended, key 64 sounds.
        run(&mut stage, 0.0, 2);
        // The new grid keeps the audio slot and drops the MIDI slot.
        let mut next = player(vec![audio], 4.0, &view);
        next.adopt(&stage);
        let sink = run(&mut next, 1.0, 1);
        let column = view.column(TrackId(8));
        assert_eq!((column.playing, column.launch_beat), (2, 0.0));
        assert_eq!(sink.audio.len(), 1);
        // No fade-in again: the slot continues.
        assert!((sink.audio[0].1[0] - 0.5).abs() < 1e-6);
        assert_eq!(view.column(TrackId(7)).playing, 0);
        assert_eq!(sink.midi, vec![(7, 0, false, 64)]);
    }

    #[test]
    fn a_column_goes_on_in_phase_when_the_transport_jumps_back() {
        let view = StageView::new();
        let mut slot = audio_slot(1, 0, 7, 4.0);
        slot.quantize_beats = Some(0.0);
        let mut stage = player(vec![slot], 4.0, &view);
        stage.request(launch(1));
        // Beats 0..2, then the transport loop wraps from beat 2 to beat 1.
        run(&mut stage, 0.0, 4);
        let sink = run(&mut stage, 1.0, 1);
        let column = view.column(TrackId(7));
        assert_eq!((column.playing, column.launch_beat), (1, -1.0));
        assert!(sink.audio[0].1.iter().all(|s| (*s - 0.5).abs() < 1e-6));
        // A launch that waited for beat 4 now lands on beat 3: two beats after the wrap, as
        // it was two beats ahead before.
        let mut slow = audio_slot(2, 1, 7, 4.0);
        slow.quantize_beats = Some(4.0);
        let mut stage = player(vec![audio_slot(1, 0, 7, 4.0), slow], 4.0, &view);
        stage.request(launch(2));
        run(&mut stage, 1.0, 2);
        assert_eq!(view.column(TrackId(7)).pending_beat, 4.0);
        run(&mut stage, 1.0, 1);
        assert_eq!(view.column(TrackId(7)).pending_beat, 3.0);
    }

    #[test]
    fn a_segment_longer_than_the_players_buffer_is_rendered_whole() {
        let view = StageView::new();
        let content = StageContentDesc {
            slots: vec![audio_slot(1, 0, 7, 4.0), midi_slot(2, 0, 8, 4.0)],
            quantize_beats: 1.0,
            ..StageContentDesc::default()
        };
        // Built for blocks of 100 frames, asked for 500 at once.
        let mut stage = StageRt::new(&content, &view, RATE, 100);
        stage.request(launch(1));
        stage.request(launch(2));
        let mut sink = Sink::default();
        stage.process(0.75, STEP, 500, true, &mut sink);
        // Both launch on beat 1 = frame 250, in the middle of the third piece.
        assert_eq!(sink.offsets, vec![200, 300, 400]);
        let mut left = vec![0.0f32; 500];
        for ((_, piece), offset) in sink.audio.iter().zip(&sink.offsets) {
            assert_eq!(piece.len(), 100);
            left[*offset..*offset + 100].copy_from_slice(piece);
        }
        assert!(left[..=250].iter().all(|s| *s == 0.0));
        assert!((left[499] - 0.5).abs() < 1e-6);
        assert_eq!(sink.midi, vec![(8, 250, true, 60)]);
        assert_eq!(view.column(TrackId(7)).launch_beat, 1.0);
    }

    #[test]
    fn slots_without_a_place_are_left_out() {
        let view = StageView::new();
        let mut slots = vec![audio_slot(0, 0, 1, 4.0), audio_slot(5, 0, 1, 4.0)];
        slots.push(audio_slot(5, 1, 1, 4.0));
        let stage = player(slots, 4.0, &view);
        assert_eq!(stage.skipped(), 2);
        let many: Vec<StageSlotDesc> = (0..u64::try_from(STAGE_COLUMNS).unwrap() + 3)
            .map(|i| audio_slot(100 + i, 0, 1000 + i, 4.0))
            .collect();
        let stage = player(many, 4.0, &view);
        // Track 1 holds a column already.
        assert_eq!(stage.skipped(), 4);
    }

    #[test]
    fn the_loop_seam_and_the_material_end_are_silent() {
        let view = StageView::new();
        let mut slot = audio_slot(1, 0, 7, 1.0);
        slot.quantize_beats = Some(0.0);
        if let StageMaterial::Audio { material_beats, .. } = &mut slot.material {
            *material_beats = 0.5;
        }
        let mut stage = player(vec![slot], 4.0, &view);
        stage.request(launch(1));
        let sink = run(&mut stage, 0.0, 2);
        // First half beat: material, fading out over the last 64 frames.
        let left = &sink.audio[0].1;
        assert!((left[300] - 0.5).abs() < 1e-6);
        assert!(left[499] < 0.02);
        // Second half beat: behind the material.
        assert!(sink.audio[1].1.iter().all(|s| *s == 0.0));
    }

    /// Follows one track while blocks of `frames` frames run from `*frame` up to `target`
    /// beats (frame `n` is beat `n / 1000`): every new `(uid, launch beat)` of the track is
    /// noted in `launches`, like the probe's column watcher.
    struct Watch {
        track: u64,
        frame: i64,
        launches: Vec<(u64, f64)>,
        last: (u64, f64),
        /// Left channel of the track in the last block (zeros when it wrote nothing).
        left: Vec<f32>,
    }

    impl Watch {
        fn new(track: u64, frame: i64) -> Self {
            Self {
                track,
                frame,
                launches: Vec::new(),
                last: (0, -1.0),
                left: Vec::new(),
            }
        }

        #[allow(clippy::cast_precision_loss, reason = "frame counts far below 2^52")]
        fn beat(&self) -> f64 {
            self.frame as f64 / RATE
        }

        fn run_to(&mut self, stage: &mut StageRt, view: &StageView, target: f64, frames: usize) {
            while self.beat() < target - 1.0e-9 {
                let mut sink = Sink::default();
                stage.process(self.beat(), STEP, frames, true, &mut sink);
                self.frame += i64::try_from(frames).unwrap();
                self.left = vec![0.0; frames];
                for ((track, piece), offset) in sink.audio.iter().zip(&sink.offsets) {
                    if *track == self.track {
                        for (i, s) in piece.iter().enumerate() {
                            self.left[offset + i] += s;
                        }
                    }
                }
                let column = view.column(TrackId(self.track));
                let now = (column.playing, column.launch_beat);
                if column.playing != 0 && now != self.last {
                    self.launches.push(now);
                }
                self.last = now;
            }
        }

        fn playing(view: &StageView, track: u64) -> u64 {
            view.column(TrackId(track)).playing
        }
    }

    fn with_follow(
        mut slot: StageSlotDesc,
        a: FollowKind,
        b: FollowKind,
        chance_a: f32,
    ) -> StageSlotDesc {
        slot.follow = FollowAction {
            a,
            b,
            chance_a,
            after_loops: 1,
        };
        slot
    }

    /// 1.x: a follow action switches on the exact frame of its beat.
    /// The old loop fades to its seam, the new one fades in from 0 on the switch frame.
    #[test]
    fn a_follow_action_switches_on_the_exact_frame() {
        let view = StageView::new();
        let first = with_follow(
            audio_slot(1, 0, 7, 2.0),
            FollowKind::Next,
            FollowKind::None,
            1.0,
        );
        let second = audio_slot(2, 1, 7, 2.0);
        let mut stage = player(vec![first, second], 1.0, &view);
        stage.request(launch(1));
        let mut watch = Watch::new(7, 750);
        // Blocks of 300 frames from beat 0.75: the one from beat 2.85 holds beat 3 at frame 150.
        watch.run_to(&mut stage, &view, 2.85, 300);
        assert_eq!(watch.launches, vec![(1, 1.0)]);
        watch.run_to(&mut stage, &view, 3.15, 300);
        assert_eq!(watch.launches, vec![(1, 1.0), (2, 3.0)]);
        // As the probe finds it: the switch is the frame after which the level rises again.
        let left = &watch.left;
        let switch = (1..left.len())
            .find(|i| left[*i] > left[i - 1] + 1.0e-6)
            .map(|i| i - 1)
            .unwrap();
        assert!(switch.abs_diff(150) <= 1, "switch at frame {switch}");
        assert!(left[switch].abs() < 1.0e-6);
        assert!(left[..80].iter().all(|s| (*s - 0.5).abs() < 1e-6));
    }

    /// 1.x: Again restarts the clip every loop (fading in
    /// again from 0); Stop ends the column on its loop end, silent from that frame on.
    #[test]
    fn follow_again_restarts_every_loop_and_follow_stop_ends_after_it() {
        let view = StageView::new();
        let again = with_follow(
            audio_slot(1, 0, 7, 2.0),
            FollowKind::Again,
            FollowKind::None,
            1.0,
        );
        let mut stage = player(vec![again], 4.0, &view);
        stage.request(launch(1));
        let mut watch = Watch::new(7, 500);
        watch.run_to(&mut stage, &view, 10.0, 250);
        // The block from beat 10.
        watch.run_to(&mut stage, &view, 10.25, 250);
        assert_eq!(
            watch.launches,
            vec![(1, 4.0), (1, 6.0), (1, 8.0), (1, 10.0)]
        );
        // The restart on beat 10 (frame 0 of the last block) fades in from 0.
        assert_eq!(watch.left[0], 0.0);
        assert!((watch.left[200] - 0.5).abs() < 1e-6);

        let view = StageView::new();
        let stopper = with_follow(
            audio_slot(2, 0, 8, 4.0),
            FollowKind::Stop,
            FollowKind::None,
            1.0,
        );
        let mut stage = player(vec![stopper], 4.0, &view);
        stage.request(launch(2));
        let mut watch = Watch::new(8, 500);
        watch.run_to(&mut stage, &view, 7.9, 100);
        assert_eq!(Watch::playing(&view, 8), 2);
        // The block from beat 7.9 holds beat 8 at frame 100.
        watch.run_to(&mut stage, &view, 8.1, 200);
        assert_eq!(Watch::playing(&view, 8), 0);
        assert_eq!(watch.launches, vec![(2, 4.0)]);
        assert!(watch.left[..100].iter().any(|s| *s > 0.0));
        assert!(watch.left[100..].iter().all(|s| *s == 0.0));
        watch.run_to(&mut stage, &view, 9.0, 200);
        assert!(watch.left.iter().all(|s| *s == 0.0));
    }

    /// 1.x: Other never picks the clip that plays, reaches
    /// the others, and the same seed gives the same sequence.
    #[test]
    fn follow_other_never_repeats_and_a_seed_repeats_the_sequence() {
        let other_run = |seed: u32| {
            let view = StageView::new();
            let slots = (0..4u32)
                .map(|s| {
                    with_follow(
                        audio_slot(10 + u64::from(s), s.try_into().unwrap(), 7, 1.0),
                        FollowKind::Other,
                        FollowKind::None,
                        1.0,
                    )
                })
                .collect();
            let mut stage = player(slots, 1.0, &view);
            stage.request(StageRequest::Seed(seed));
            stage.request(launch(10));
            let mut watch = Watch::new(7, 250);
            watch.run_to(&mut stage, &view, 26.25, 250);
            watch.launches
        };
        let first = other_run(7);
        let uids: Vec<u64> = first.iter().map(|(uid, _)| *uid).collect();
        assert!(uids.len() >= 20, "{} launches", uids.len());
        assert!(uids.windows(2).all(|pair| pair[0] != pair[1]), "{uids:?}");
        let mut visited = uids.clone();
        visited.sort_unstable();
        visited.dedup();
        assert!(visited.len() >= 3, "{visited:?}");
        // One switch per beat, on the beat.
        assert!(
            first
                .iter()
                .zip(1..)
                .all(|((_, at), beat)| *at == f64::from(beat))
        );
        assert_eq!(other_run(7), first);
        assert_ne!(other_run(8), first);
    }

    /// 1.x: with a chance of 0 % for A, B (Again) wins every time
    /// over A (Stop); at 100 % A always wins.
    #[test]
    fn a_chance_of_zero_for_a_always_takes_b() {
        let view = StageView::new();
        let slot = with_follow(
            audio_slot(1, 0, 7, 1.0),
            FollowKind::Stop,
            FollowKind::Again,
            0.0,
        );
        let mut stage = player(vec![slot], 1.0, &view);
        stage.request(launch(1));
        let mut watch = Watch::new(7, 250);
        watch.run_to(&mut stage, &view, 13.25, 250);
        assert_eq!(Watch::playing(&view, 7), 1);
        assert_eq!(watch.launches.len(), 13);

        let view = StageView::new();
        let slot = with_follow(
            audio_slot(2, 0, 8, 1.0),
            FollowKind::Stop,
            FollowKind::Again,
            1.0,
        );
        let mut stage = player(vec![slot], 1.0, &view);
        stage.request(launch(2));
        let mut watch = Watch::new(8, 250);
        watch.run_to(&mut stage, &view, 4.0, 250);
        assert_eq!(Watch::playing(&view, 8), 0);
        assert_eq!(watch.launches, vec![(2, 1.0)]);
    }

    /// 1.x: letting go of a gate pad before its launch beat
    /// cancels it; held, it lands on its own quantize (1 beat, not the grid's 4) and stops on
    /// the next beat after the release.
    #[test]
    fn a_gate_pad_cancels_before_its_beat_and_follows_its_own_quantize() {
        let view = StageView::new();
        let mut gate = audio_slot(1, 0, 7, 4.0);
        gate.launch_mode = LaunchMode::Gate;
        gate.quantize_beats = Some(1.0);
        let mut stage = player(vec![gate], 4.0, &view);
        let release = StageRequest::Release {
            uid: 1,
            sync: StageSync::Quantize,
        };
        let mut watch = Watch::new(7, 1300);
        stage.request(launch(1));
        watch.run_to(&mut stage, &view, 1.4, 50);
        assert_eq!(view.column(TrackId(7)).pending, 1);
        stage.request(release);
        watch.run_to(&mut stage, &view, 3.4, 50);
        let column = view.column(TrackId(7));
        assert!(watch.launches.is_empty());
        assert_eq!((column.playing, column.pending), (0, 0));

        // Beat 4.3: its own quantize lands on 5, the grid's would be 8.
        watch.run_to(&mut stage, &view, 4.3, 50);
        stage.request(launch(1));
        watch.run_to(&mut stage, &view, 6.6, 50);
        assert_eq!(watch.launches, vec![(1, 5.0)]);
        assert_eq!(Watch::playing(&view, 7), 1);
        stage.request(release);
        watch.run_to(&mut stage, &view, 6.95, 50);
        let column = view.column(TrackId(7));
        assert_eq!(
            (column.playing, column.stopping, column.pending_beat),
            (1, true, 7.0)
        );
        watch.run_to(&mut stage, &view, 7.1, 50);
        assert_eq!(Watch::playing(&view, 7), 0);
    }

    /// 1.x: an exclusive scene launched at the loop end lands on the
    /// loop end of the first playing column (A's 8-beat loop, not B's 4-beat one) for every
    /// column; B has no slot in the scene and stops on that beat.
    #[test]
    fn an_exclusive_scene_at_the_loop_end_lands_on_one_beat_for_every_column() {
        let view = StageView::new();
        let mut a0 = audio_slot(1, 0, 7, 8.0);
        a0.material = StageMaterial::Audio {
            source: tone(8, 0.2),
            offset_seconds: 0.0,
            material_beats: 8.0,
            gain: 1.0,
        };
        let slots = vec![a0, audio_slot(2, 0, 8, 4.0), audio_slot(3, 1, 7, 4.0)];
        let mut stage = player(slots, 4.0, &view);
        stage.request(StageRequest::LaunchScene {
            scene: 0,
            sync: StageSync::Quantize,
            exclusive: false,
        });
        let mut watch = Watch::new(7, 500);
        watch.run_to(&mut stage, &view, 6.5, 250);
        assert_eq!(view.column(TrackId(7)).launch_beat, 4.0);
        assert_eq!(view.column(TrackId(8)).launch_beat, 4.0);
        stage.request(StageRequest::LaunchScene {
            scene: 1,
            sync: StageSync::LoopEnd,
            exclusive: true,
        });
        watch.run_to(&mut stage, &view, 6.75, 250);
        let (a, b) = (view.column(TrackId(7)), view.column(TrackId(8)));
        assert_eq!((a.pending, a.pending_beat), (3, 12.0));
        assert_eq!((b.stopping, b.pending_beat), (true, 12.0));
        // B's own loop ends on beat 8: it keeps playing through it.
        watch.run_to(&mut stage, &view, 11.75, 250);
        assert_eq!(Watch::playing(&view, 8), 2);
        watch.run_to(&mut stage, &view, 12.25, 250);
        let (a, b) = (view.column(TrackId(7)), view.column(TrackId(8)));
        assert_eq!((a.playing, a.launch_beat), (3, 12.0));
        assert_eq!(b.playing, 0);
    }

    /// 1.x (and the engine half of the Game Music layers):
    /// a new player with a column level of 0 fades the playing audio out over the
    /// fade time (0.5 s), a level of 1 brings it back; measured on the audio.
    #[test]
    fn a_layer_level_fades_the_audio_out_and_back_in() {
        let view = StageView::new();
        let mut pad = audio_slot(1, 0, 7, 64.0);
        pad.quantize_beats = Some(0.0);
        pad.material = StageMaterial::Audio {
            source: tone(64, 0.5),
            offset_seconds: 0.0,
            material_beats: 64.0,
            gain: 1.0,
        };
        let content = |gain: f32| StageContentDesc {
            slots: vec![pad.clone()],
            quantize_beats: 1.0,
            track_gains: vec![(TrackId(7), gain)],
            fade_seconds: 0.5,
        };
        let mut stage = StageRt::new(&content(1.0), &view, RATE, 1000);
        stage.request(launch(1));
        let mut watch = Watch::new(7, 0);
        watch.run_to(&mut stage, &view, 2.0, 250);
        let level = |watch: &Watch| *watch.left.last().unwrap();
        let full = level(&watch);
        // 1 kHz: 0.25 s is 250 frames, a quarter beat.
        let mut down = StageRt::new(&content(0.0), &view, RATE, 1000);
        down.adopt(&stage);
        watch.run_to(&mut down, &view, 2.25, 250);
        let mid = level(&watch);
        watch.run_to(&mut down, &view, 5.25, 250);
        let low = level(&watch);
        let mut up = StageRt::new(&content(1.0), &view, RATE, 1000);
        up.adopt(&down);
        watch.run_to(&mut up, &view, 8.25, 250);
        let back = level(&watch);
        assert!((full - 0.5).abs() < 1e-3, "{full}");
        // One pole of 0.5 s: e^-0.5 of the level after 0.25 s.
        assert!(mid > 0.15 && mid < 0.45, "{mid}");
        assert!((mid - 0.5 * (-0.5f32).exp()).abs() < 0.01, "{mid}");
        assert!(low < 0.01, "{low}");
        assert!((back - 0.5).abs() < 0.01, "{back}");
        // The slot played on throughout: no relaunch.
        assert_eq!(watch.launches, vec![(1, 0.0)]);
    }
}
